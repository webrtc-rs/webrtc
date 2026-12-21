//! Transceiver stop, hold/resume, MID recycling, reverse stop and BUNDLE-tag
//! migration regressions against headless Chrome (async counterparts of rtc#416).
use crate::peer::{Peer, browser, js, sdp};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_OPUS, MIME_TYPE_VP8};
use rtc::rtp;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use webrtc::media_stream::track_local::{TrackLocal, static_rtp::TrackLocalStaticRTP};
use webrtc::peer_connection::RTCSessionDescription;
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit, RtpTransceiver};

// A single red 64x48 VP8 keyframe with the RTP payload descriptor (from rtc#416).
const VP8: &[u8] = &[
    0x10, 0x90, 0x3, 0x0, 0x9d, 0x1, 0x2a, 0x40, 0x0, 0x30, 0x0, 0x0, 0x47, 0x8, 0x85, 0x85, 0x88,
    0x85, 0x84, 0x88, 0x2, 0x2, 0x2, 0x75, 0xaa, 0x3, 0xf8, 0x3, 0xfa, 0x2, 0x7, 0x3b, 0x79, 0xe2,
    0xcf, 0x33, 0x1e, 0x5e, 0x0, 0xfe, 0xfd, 0x6e, 0xf3, 0xff, 0xe3, 0x99, 0x37, 0x30, 0xc4, 0xff,
    0x8e, 0x6d, 0xff, 0xf1, 0x61, 0x3c, 0xe, 0x28, 0xc8, 0xff, 0xf1, 0x51, 0x0,
];
const OPUS_SILENCE: &[u8] = &[0xf8, 0xff, 0xfe];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Before,
    Single,
    Hold,
    Recycle,
    Reverse,
    Tag,
    TagReverse,
}

impl Mode {
    fn is_tag(self) -> bool {
        matches!(self, Self::Tag | Self::TagReverse)
    }

    fn is_reverse(self) -> bool {
        matches!(self, Self::Reverse | Self::TagReverse)
    }
}

fn make_track(video: bool, ssrc: u32) -> Arc<TrackLocalStaticRTP> {
    let (kind, codec, id) = if video {
        (
            RtpCodecKind::Video,
            RTCRtpCodec {
                mime_type: MIME_TYPE_VP8.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: String::new(),
                rtcp_feedback: vec![],
            },
            format!("video-{ssrc}"),
        )
    } else {
        (
            RtpCodecKind::Audio,
            RTCRtpCodec {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                rtcp_feedback: vec![],
            },
            format!("audio-{ssrc}"),
        )
    };
    let track = MediaStreamTrack::new(
        "stream".to_owned(),
        id.clone(),
        id,
        kind,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec,
            ..Default::default()
        }],
    );
    Arc::new(TrackLocalStaticRTP::new(track))
}

async fn add_media(
    peer: &Peer,
    video: bool,
    ssrc: u32,
) -> Result<(Arc<dyn RtpTransceiver>, Arc<TrackLocalStaticRTP>)> {
    let track = make_track(video, ssrc);
    let tr = peer
        .pc
        .add_transceiver_from_track(
            track.clone(),
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Sendrecv,
                ..Default::default()
            }),
        )
        .await?;
    Ok((tr, track))
}

fn spawn_media_pump(
    track: Arc<TrackLocalStaticRTP>,
    video: bool,
    ssrc: u32,
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(if video { 100 } else { 20 }));
        let mut seq = 0u32;
        while !stop.load(Ordering::Relaxed) {
            tick.tick().await;
            let mut pkt = rtp::Packet::default();
            pkt.header.version = 2;
            pkt.header.ssrc = ssrc;
            pkt.header.payload_type = if video { 96 } else { 111 };
            pkt.header.sequence_number = seq as u16;
            pkt.header.timestamp = seq * if video { 9000 } else { 960 };
            pkt.header.marker = video;
            pkt.payload = Bytes::from_static(if video { VP8 } else { OPUS_SILENCE });
            seq = seq.wrapping_add(1);
            let _ = track.write_rtp(pkt).await;
        }
    })
}

/// Renegotiate with webrtc offering on an existing ICE session.
/// Does not wait for `gathered(pc)`: when the last media section is stopped
/// (`Mode::Single`), there is no active transport left to gather for.
async fn renegotiate(peer: &Peer, page: &crate::cdp::Page) -> Result<String> {
    let offer = peer.pc.create_offer(None).await?;
    peer.pc.set_local_description(offer).await?;
    let offer_sdp = peer
        .pc
        .local_description()
        .await
        .context("no local description")?
        .sdp;
    let answer = sdp(
        page,
        &format!(
            "(async () => {{ \
                await pc.setRemoteDescription({{type: 'offer', sdp: {}}}); \
                await pc.setLocalDescription(await pc.createAnswer()); \
                return pc.localDescription.sdp; \
            }})()",
            js(&offer_sdp)
        ),
    )
    .await?;
    peer.accept(&answer).await?;
    Ok(offer_sdp)
}

async fn run_stop_case(case: &str, mode: Mode) -> Result<()> {
    let (_chrome, page) = browser(case).await?;
    page.eval(
        r#"
        window.__videos = [];
        window.__ended = 0;
        pc.ontrack = ({track}) => {
            if (track.kind !== "video") return;
            track.onended = () => ++window.__ended;
            const video = document.createElement("video");
            video.autoplay = video.muted = true;
            video.srcObject = new MediaStream([track]);
            window.__videos.push(video);
            document.body.append(video);
        };
        window.__received = async (kind, field) => [...(await pc.getStats()).values()]
            .filter(s => s.type === "inbound-rtp" && s.kind === kind)
            .reduce((n, s) => n + (s[field] || 0), 0);
        true
        "#,
    )
    .await?;

    let mut peer = Peer::new().await?;
    let stop_pumps = Arc::new(AtomicBool::new(false));
    let mut pumps = Vec::new();

    if !mode.is_tag() && mode != Mode::Single {
        let (_, audio) = add_media(&peer, false, 1002).await?;
        pumps.push(spawn_media_pump(audio, false, 1002, stop_pumps.clone()));
    }
    let (video_tr, video_track) = add_media(&peer, true, 1001).await?;
    pumps.push(spawn_media_pump(
        video_track,
        true,
        1001,
        stop_pumps.clone(),
    ));
    if mode.is_tag() {
        let (_, audio) = add_media(&peer, false, 1002).await?;
        pumps.push(spawn_media_pump(audio, false, 1002, stop_pumps.clone()));
    }
    if mode == Mode::Before {
        video_tr.stop().await?;
    }

    let initial = peer.offer(false).await?;
    let answer = sdp(&page, &format!("answer({})", js(&initial))).await?;
    peer.accept(&answer).await?;

    if mode == Mode::Before {
        ensure!(
            !initial.contains("m=video"),
            "stopped channel offered:\n{initial}"
        );
        stop_pumps.store(true, Ordering::Relaxed);
        for h in pumps {
            h.abort();
        }
        peer.pc.close().await?;
        return page.check_clean(&[]);
    }

    peer.connected().await?;
    page.wait(
        "__received('video', 'framesDecoded').then(n => n >= 2)",
        "initial VP8 decode",
        20,
    )
    .await?;
    if mode != Mode::Single {
        page.wait(
            "__received('audio', 'packetsReceived').then(n => n > 0)",
            "initial audio",
            20,
        )
        .await?;
    }

    if mode == Mode::Hold {
        video_tr
            .set_direction(RTCRtpTransceiverDirection::Inactive)
            .await?;
        renegotiate(&peer, &page).await?;
        let ok = page
            .eval(
                "__videos[0].srcObject.getVideoTracks()[0].readyState === 'live' && __ended === 0",
            )
            .await?;
        ensure!(ok == serde_json::json!(true), "hold ended video");

        let before = page
            .eval("__received('video', 'framesDecoded')")
            .await?
            .as_u64()
            .unwrap_or(0);
        video_tr
            .set_direction(RTCRtpTransceiverDirection::Sendrecv)
            .await?;
        renegotiate(&peer, &page).await?;
        page.wait(
            &format!("__received('video', 'framesDecoded').then(n => n > {before} + 2)"),
            "resume video decode",
            20,
        )
        .await?;
        let ok = page
            .eval(
                "__videos[0].srcObject.getVideoTracks()[0].readyState === 'live' && __ended === 0",
            )
            .await?;
        ensure!(ok == serde_json::json!(true), "track replaced on resume");

        stop_pumps.store(true, Ordering::Relaxed);
        for h in pumps {
            h.abort();
        }
        peer.pc.close().await?;
        return page.check_clean(&[]);
    }

    if mode.is_reverse() {
        let offer = sdp(
            &page,
            "(async () => { \
                pc.getTransceivers().find(t => t.receiver.track.kind === 'video').stop(); \
                await pc.setLocalDescription(await pc.createOffer()); \
                return pc.localDescription.sdp; \
            })()",
        )
        .await?;
        peer.pc
            .set_remote_description(RTCSessionDescription::offer(offer)?)
            .await?;
        let answer = peer.pc.create_answer(None).await?;
        peer.pc.set_local_description(answer).await?;
        let answer_sdp = peer
            .pc
            .local_description()
            .await
            .context("no local answer")?
            .sdp;
        page.eval(&format!("accept({})", js(&answer_sdp))).await?;
    } else {
        video_tr.stop().await?;
        renegotiate(&peer, &page).await?;
    }

    page.wait(
        "__videos[0].srcObject.getVideoTracks()[0].readyState === 'ended' && __ended === 1",
        "video ended once",
        15,
    )
    .await?;
    let retained = page
        .eval("pc.getTransceivers().some(t => t.receiver.track.kind === 'video')")
        .await?;
    ensure!(
        retained == serde_json::json!(false),
        "video transceiver retained after stop"
    );

    if mode != Mode::Single {
        let before = page
            .eval("__received('audio', 'packetsReceived')")
            .await?
            .as_u64()
            .unwrap_or(0);
        page.wait(
            &format!(
                "pc.connectionState === 'connected' && \
                 __received('audio', 'packetsReceived').then(n => n > {before} + 15)"
            ),
            "audio continuing after stop",
            20,
        )
        .await?;

        if mode == Mode::Recycle {
            let (_, next_video) = add_media(&peer, true, 1003).await?;
            pumps.push(spawn_media_pump(next_video, true, 1003, stop_pumps.clone()));
            let next_sdp = renegotiate(&peer, &page).await?;
            ensure!(
                !next_sdp.contains("a=mid:1\r\n"),
                "old MID 1 reused:\n{next_sdp}"
            );
            page.wait(
                "__videos.length === 2 && __videos[1].videoWidth > 0",
                "recycled video decode",
                20,
            )
            .await?;
        }
    }

    stop_pumps.store(true, Ordering::Relaxed);
    for h in pumps {
        h.abort();
    }
    peer.pc.close().await?;
    page.check_clean(&[])
}

chrome_test!(before, 60, run_stop_case("stop_before", Mode::Before));
chrome_test!(single, 60, run_stop_case("stop_single", Mode::Single));
chrome_test!(hold, 60, run_stop_case("stop_hold", Mode::Hold));
chrome_test!(recycle, 60, run_stop_case("stop_recycle", Mode::Recycle));
chrome_test!(reverse, 60, run_stop_case("stop_reverse", Mode::Reverse));
chrome_test!(tag, 60, run_stop_case("stop_tag", Mode::Tag));
chrome_test!(
    tag_reverse,
    60,
    run_stop_case("stop_tag_reverse", Mode::TagReverse)
);
