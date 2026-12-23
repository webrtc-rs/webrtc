//! `RtpSender::replace_track` against headless Chrome (webrtc#1006).
//!
//! webrtc sends Chrome a VP8 track, "camera" in stream "stream", with the default codecs, so the
//! sender also mints an RTX SSRC the tracks do not name. Media is written to whichever track the
//! sender currently sends. Replacing it with "screen" on the same SSRC, without renegotiating,
//! must keep Chrome decoding on the same track in the same stream, and so must a later
//! renegotiation. The replacement must read Chrome's key frame requests while the replaced track's
//! event stream ends. A track on another SSRC, or of another kind, is refused and changes
//! nothing.
use crate::peer::{Peer, browser, js, sdp};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use rtc::interceptor::{
    Attribute, Interceptor, Packet, Registry, Slot, StreamInfo, TaggedInterceptorEvent,
    TaggedPacket,
};
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_OPUS, MIME_TYPE_VP8, MediaEngine,
};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtc::shared::error::Error;
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use webrtc::media_stream::track_local::{
    TrackLocal, TrackLocalEvent, static_rtp::TrackLocalStaticRTP,
};

// A single red 64x48 VP8 keyframe with the RTP payload descriptor (from rtc#416).
const VP8: &[u8] = &[
    0x10, 0x90, 0x3, 0x0, 0x9d, 0x1, 0x2a, 0x40, 0x0, 0x30, 0x0, 0x0, 0x47, 0x8, 0x85, 0x85, 0x88,
    0x85, 0x84, 0x88, 0x2, 0x2, 0x2, 0x75, 0xaa, 0x3, 0xf8, 0x3, 0xfa, 0x2, 0x7, 0x3b, 0x79, 0xe2,
    0xcf, 0x33, 0x1e, 0x5e, 0x0, 0xfe, 0xfd, 0x6e, 0xf3, 0xff, 0xe3, 0x99, 0x37, 0x30, 0xc4, 0xff,
    0x8e, 0x6d, 0xff, 0xf1, 0x61, 0x3c, 0xe, 0x28, 0xc8, 0xff, 0xf1, 0x51, 0x0,
];
const SSRC: u32 = 1001;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Replace,
    Renegotiate,
    Feedback,
    Refused,
}

/// Hands every inbound RTCP packet to the application, so a local track can read Chrome's key
/// frame requests about it.
#[derive(Default)]
struct DeliverAllRtcp {
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl rtc::sansio::Protocol<TaggedPacket, TaggedPacket, TaggedInterceptorEvent> for DeliverAllRtcp {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = TaggedInterceptorEvent;
    type Error = Error;
    type Time = std::time::Instant;

    fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), Self::Error> {
        if matches!(msg.message.packet, Packet::Rtcp(_)) {
            msg.message.add(Attribute::DeliverToApplication);
        }
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write_queue.pop_front()
    }
}

impl Interceptor for DeliverAllRtcp {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

fn track(id: &str, video: bool, ssrc: u32) -> Arc<TrackLocalStaticRTP> {
    let (kind, codec) = if video {
        (
            RtpCodecKind::Video,
            RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_VP8.to_owned())
                .with_clock_rate(90_000)
                .with_channels(0),
        )
    } else {
        (
            RtpCodecKind::Audio,
            RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_OPUS.to_owned())
                .with_clock_rate(48_000)
                .with_channels(2)
                .with_sdp_fmtp_line("minptime=10;useinbandfec=1".to_owned()),
        )
    };
    Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "stream".to_owned(),
        id.to_owned(),
        id.to_owned(),
        kind,
        vec![
            RTCRtpEncodingParameters::default()
                .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(ssrc))
                .with_codec(codec),
        ],
    )))
}

fn packet(sequence_number: u16) -> rtp::Packet {
    let mut packet = rtp::Packet::default();
    packet.header.version = 2;
    packet.header.ssrc = SSRC;
    packet.header.payload_type = 96;
    packet.header.sequence_number = sequence_number;
    packet.header.timestamp = u32::from(sequence_number) * 9000;
    packet.header.marker = true;
    packet.payload = Bytes::from_static(VP8);
    packet
}

/// Writes a VP8 frame every 100 ms on whichever track `current` holds, as an application that
/// switches sources would.
fn pump(
    current: Arc<Mutex<Arc<TrackLocalStaticRTP>>>,
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        let mut sequence_number = 0u16;
        while !stop.load(Ordering::Relaxed) {
            tick.tick().await;
            let track = current.lock().unwrap().clone();
            let _ = track.write_rtp(packet(sequence_number)).await;
            sequence_number = sequence_number.wrapping_add(1);
        }
    })
}

/// A peer with the default codecs and interceptors, plus one that hands inbound RTCP to the
/// application.
async fn delivering_peer() -> Result<Peer> {
    let mut media = MediaEngine::default();
    media.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut media)?
        .with(Slot::App.wire_side(1), DeliverAllRtcp::default());
    Peer::with(media, registry).await
}

/// Waits for Chrome's next key frame request on `track`.
async fn key_frame_request(track: &TrackLocalStaticRTP) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = track.poll().await {
            if let TrackLocalEvent::OnRtcpPacket(packets) = event
                && packets
                    .iter()
                    .any(|packet| packet.as_any().is::<PictureLossIndication>())
            {
                return Ok(());
            }
        }
        anyhow::bail!("the track's event stream ended before a key frame request")
    })
    .await
    .context("no key frame request from Chrome")?
}

/// The `a=msid` lines of `sdp`.
fn msid(sdp: &str) -> Vec<&str> {
    sdp.lines().filter(|l| l.starts_with("a=msid:")).collect()
}

/// Waits for Chrome to decode three more frames.
async fn decoding(page: &crate::cdp::Page, what: &str) -> Result<()> {
    let before = page
        .eval("__received('video', 'framesDecoded')")
        .await?
        .as_u64()
        .unwrap_or(0);
    page.wait(
        &format!("__received('video', 'framesDecoded').then(n => n >= {before} + 3)"),
        what,
        20,
    )
    .await
}

/// Chrome still has the one track it opened, live and in stream "stream".
async fn unchanged(page: &crate::cdp::Page, what: &str) -> Result<()> {
    let ok = page.eval("__unchanged()").await?;
    ensure!(ok == serde_json::json!(true), "{what}");
    Ok(())
}

/// webrtc offers on the existing ICE session and Chrome answers.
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

async fn run(case: &str, mode: Mode) -> Result<()> {
    let (_chrome, page) = browser(case).await?;
    page.eval(&format!(
        r#"
        window.__tracks = [];
        window.__removed = 0;
        pc.ontrack = ({{track, streams, receiver}}) => {{
            __tracks.push({{track, streams: streams.map(s => s.id)}});
            for (const s of streams) s.onremovetrack = () => ++__removed;
            const video = document.createElement("video");
            video.autoplay = video.muted = true;
            video.srcObject = new MediaStream([track]);
            document.body.append(video);
            if ({feedback}) {{
                // Ask the sender for a key frame every 500 ms.
                const script = new Blob([`
                    self.onrtctransform = ({{transformer}}) => {{
                        transformer.readable.pipeTo(transformer.writable);
                        setInterval(() => transformer.sendKeyFrameRequest(), 500);
                    }};
                `], {{type: "text/javascript"}});
                receiver.transform = new RTCRtpScriptTransform(
                    new Worker(URL.createObjectURL(script)));
            }}
        }};
        window.__unchanged = () => __tracks.length === 1 &&
            __tracks[0].track.readyState === "live" &&
            __tracks[0].streams.join() === "stream" && __removed === 0;
        window.__received = async (kind, field) => [...(await pc.getStats()).values()]
            .filter(s => s.type === "inbound-rtp" && s.kind === kind)
            .reduce((n, s) => n + (s[field] || 0), 0);
        true
        "#,
        feedback = mode == Mode::Feedback,
    ))
    .await?;

    let mut peer = if mode == Mode::Feedback {
        delivering_peer().await?
    } else {
        Peer::new().await?
    };
    let camera = track("camera", true, SSRC);
    let sender = peer
        .pc
        .add_track(camera.clone() as Arc<dyn TrackLocal>)
        .await?;
    let current = Arc::new(Mutex::new(camera.clone()));
    let stop = Arc::new(AtomicBool::new(false));
    let pumping = pump(current.clone(), stop.clone());

    let offer = peer.offer(false).await?;
    ensure!(
        msid(&offer) == ["a=msid:stream camera"],
        "initial offer:\n{offer}"
    );
    let answer = sdp(&page, &format!("answer({})", js(&offer))).await?;
    peer.accept(&answer).await?;
    peer.connected().await?;
    page.wait(
        "__received('video', 'framesDecoded').then(n => n >= 2)",
        "initial VP8 decode",
        20,
    )
    .await?;
    if mode == Mode::Feedback {
        key_frame_request(&camera).await?;
    }

    if mode == Mode::Refused {
        let other = track("other", true, SSRC + 2);
        let result = sender
            .replace_track(other.clone() as Arc<dyn TrackLocal>)
            .await;
        ensure!(
            matches!(result, Err(Error::ErrRTPSenderNewTrackHasIncorrectEnvelope)),
            "a track on another SSRC: {result:?}"
        );
        ensure!(
            other.write_rtp(packet(0)).await.is_err(),
            "a refused track was bound"
        );
        let mic = track("mic", false, SSRC);
        let result = sender.replace_track(mic as Arc<dyn TrackLocal>).await;
        ensure!(
            matches!(result, Err(Error::ErrRTPSenderNewTrackHasIncorrectKind)),
            "an audio track: {result:?}"
        );
        let kept = camera.clone() as Arc<dyn TrackLocal>;
        ensure!(
            Arc::ptr_eq(&sender.track().await, &kept),
            "a refused track changed track()"
        );
        // The current track is still bound and Chrome still decodes it.
        decoding(&page, "a refused replacement stopped the video").await?;
        unchanged(&page, "a refused replacement changed Chrome's track").await?;
    } else {
        let screen = track("screen", true, SSRC);
        ensure!(
            screen.write_rtp(packet(0)).await.is_err(),
            "a track wrote before replacing the sender's"
        );
        sender
            .replace_track(screen.clone() as Arc<dyn TrackLocal>)
            .await?;
        *current.lock().unwrap() = screen.clone();
        ensure!(
            camera.write_rtp(packet(0)).await.is_err(),
            "the replaced track still writes"
        );
        let replacement = screen.clone() as Arc<dyn TrackLocal>;
        ensure!(
            Arc::ptr_eq(&sender.track().await, &replacement),
            "track() does not return the replacement"
        );

        decoding(&page, "no video after the replacement").await?;
        unchanged(&page, "the replacement changed Chrome's track").await?;

        if mode == Mode::Feedback {
            key_frame_request(&screen).await?;
            let ended = tokio::time::timeout(Duration::from_secs(5), camera.poll())
                .await
                .context("the replaced track's event stream did not end")?;
            ensure!(ended.is_none(), "the replaced track still gets events");
        }
        if mode == Mode::Renegotiate {
            let next = renegotiate(&peer, &page).await?;
            decoding(&page, "no video after renegotiating").await?;
            unchanged(
                &page,
                "renegotiating after the replacement changed Chrome's track or stream",
            )
            .await?;
            ensure!(
                msid(&next) == ["a=msid:stream camera"],
                "the replacement changed the msid:\n{next}"
            );
        }
    }

    stop.store(true, Ordering::Relaxed);
    pumping.abort();
    peer.pc.close().await?;
    page.check_clean(&[])
}

chrome_test!(replace, 60, run("replace_track", Mode::Replace));
chrome_test!(
    replace_then_renegotiate,
    60,
    run("replace_track_renegotiate", Mode::Renegotiate)
);
chrome_test!(
    replacement_receives_feedback,
    60,
    run("replace_track_feedback", Mode::Feedback)
);
chrome_test!(
    refused_replacement_keeps_sending,
    60,
    run("replace_track_refused", Mode::Refused)
);
