//! `RtpSender::replace_track` binds the replacement track (webrtc#1006).
//!
//! Two async webrtc peers: the offerer sends a VP8 track to the answerer, which asks for key frames
//! every 200 ms. After the offerer replaces its track with another on the same SSRC, without
//! renegotiating, the replacement must write the sender's media and read the feedback about it,
//! the replaced track must stop writing and its event stream must end, and the answerer must keep
//! the one remote track it has. A track that cannot be sent without renegotiation is refused and
//! changes nothing.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use rtc::interceptor::{
    Attribute, Interceptor, Packet, Slot, StreamInfo, TaggedInterceptorEvent, TaggedPacket,
};
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::interceptor_registry::{
    Registry, register_default_interceptors,
};
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_RTX, MIME_TYPE_VP8, MediaEngine,
};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use rtc::sansio;
use rtc::shared::error::Error;
use std::collections::VecDeque;

use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::media_stream::track_local::{TrackLocal, TrackLocalEvent};
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState,
};
use webrtc::runtime::{Runtime, Sender, channel};

mod common;
use common::{block_on, interval, runtime, timeout};

const VIDEO_SSRC: u32 = 0x00C0_FFEE;
const FIRST: u8 = 0xAA;
const REPLACEMENT: u8 = 0xBB;

/// Hands every inbound RTCP packet to the application, so the sender's track can read the key
/// frame requests about it.
#[derive(Default)]
struct DeliverAllRtcp {
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl sansio::Protocol<TaggedPacket, TaggedPacket, TaggedInterceptorEvent> for DeliverAllRtcp {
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

struct Handler {
    runtime: Arc<dyn Runtime>,
    gather_complete_tx: Sender<()>,
    connected_tx: Sender<()>,
    /// Remote tracks opened, and RTP packets received carrying each payload byte.
    tracks: Arc<AtomicU32>,
    first: Arc<AtomicU32>,
    replacement: Arc<AtomicU32>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            let _ = self.connected_tx.try_send(());
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        self.tracks.fetch_add(1, Ordering::SeqCst);
        let (first, replacement) = (Arc::clone(&self.first), Arc::clone(&self.replacement));
        let reader = Arc::clone(&track);
        self.runtime.spawn(Box::pin(async move {
            while let Some(evt) = reader.poll().await {
                if let TrackRemoteEvent::OnRtpPacket(packet) = evt {
                    match packet.payload.first() {
                        Some(&FIRST) => first.fetch_add(1, Ordering::SeqCst),
                        Some(&REPLACEMENT) => replacement.fetch_add(1, Ordering::SeqCst),
                        _ => 0,
                    };
                }
            }
        }));

        // Ask the sender for a key frame every 200 ms, so there is always feedback about the
        // sender's stream for whichever of its tracks is bound.
        self.runtime.spawn(Box::pin(async move {
            let mut ticker = interval(Duration::from_millis(200));
            loop {
                let _ = ticker.tick().await;
                let pli = PictureLossIndication::default()
                    .with_sender_ssrc(0)
                    .with_media_ssrc(VIDEO_SSRC);
                if track.write_rtcp(vec![Box::new(pli)]).await.is_err() {
                    break;
                }
            }
        }));
    }
}

fn vp8() -> RTCRtpCodec {
    RTCRtpCodec::default()
        .with_mime_type(MIME_TYPE_VP8.to_owned())
        .with_clock_rate(90000)
        .with_channels(0)
}

fn video_track(id: &str, ssrc: u32) -> Arc<TrackLocalStaticRTP> {
    Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "replace-track-stream".to_owned(),
        id.to_owned(),
        id.to_owned(),
        RtpCodecKind::Video,
        vec![
            RTCRtpEncodingParameters::default()
                .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(ssrc))
                .with_codec(vp8()),
        ],
    )))
}

fn packet(sequence_number: u16, payload: u8) -> rtc::rtp::packet::Packet {
    rtc::rtp::packet::Packet::new(
        rtc::rtp::header::Header::default()
            .with_version(2)
            .with_payload_type(96)
            .with_sequence_number(sequence_number)
            .with_timestamp((sequence_number as u32).wrapping_mul(3000))
            .with_ssrc(VIDEO_SSRC),
        bytes::Bytes::from(vec![payload; 100]),
    )
}

async fn build_peer(
    runtime: Arc<dyn Runtime>,
    handler: Arc<dyn PeerConnectionEventHandler>,
) -> Arc<dyn PeerConnection> {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_codec(
            RTCRtpCodecParameters::default()
                .with_rtp_codec(vp8())
                .with_payload_type(96),
            RtpCodecKind::Video,
        )
        .expect("register VP8");
    // With RTX the sender mints an RTX SSRC the tracks do not name, as with the default codecs.
    media_engine
        .register_codec(
            RTCRtpCodecParameters::default()
                .with_rtp_codec(
                    RTCRtpCodec::default()
                        .with_mime_type(MIME_TYPE_RTX.to_owned())
                        .with_clock_rate(90000)
                        .with_channels(0)
                        .with_sdp_fmtp_line("apt=96".to_owned()),
                )
                .with_payload_type(97),
            RtpCodecKind::Video,
        )
        .expect("register RTX");
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)
        .expect("default interceptors")
        .with(Slot::App.wire_side(1), DeliverAllRtcp::default());
    let pc = PeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_handler(handler)
        .with_runtime(runtime)
        .with_udp_addrs(vec!["127.0.0.1:0".to_owned()])
        .build()
        .await
        .expect("build peer connection");
    Arc::new(pc) as Arc<dyn PeerConnection>
}

/// Writes `payload` RTP on `track` every 20 ms until `count` reaches `target`, then returns.
async fn send_until(
    track: &TrackLocalStaticRTP,
    payload: u8,
    sequence_number: &mut u16,
    count: &AtomicU32,
    target: u32,
) {
    let mut ticker = interval(Duration::from_millis(20));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while count.load(Ordering::SeqCst) < target {
        assert!(
            std::time::Instant::now() < deadline,
            "the answerer received {} of {target} packets of {payload:#x}",
            count.load(Ordering::SeqCst)
        );
        *sequence_number = sequence_number.wrapping_add(1);
        track
            .write_rtp(packet(*sequence_number, payload))
            .await
            .expect("the bound track writes");
        let _ = ticker.tick().await;
    }
}

/// Waits for `track`'s next key frame request.
async fn key_frame_request(track: &TrackLocalStaticRTP) {
    timeout(Duration::from_secs(5), async {
        while let Some(evt) = track.poll().await {
            if let TrackLocalEvent::OnRtcpPacket(packets) = evt
                && packets
                    .iter()
                    .any(|packet| packet.as_any().is::<PictureLossIndication>())
            {
                return;
            }
        }
        panic!("the track's event stream ended before a key frame request");
    })
    .await
    .expect("a key frame request");
}

#[test]
fn replace_track_binds_the_new_track() {
    block_on(async {
        let runtime = runtime();
        let (first, replacement) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let tracks = Arc::new(AtomicU32::new(0));

        let (off_gather_tx, mut off_gather_rx) = channel::<()>(1);
        let (off_conn_tx, mut off_conn_rx) = channel::<()>(1);
        let offerer = build_peer(
            runtime.clone(),
            Arc::new(Handler {
                runtime: runtime.clone(),
                gather_complete_tx: off_gather_tx,
                connected_tx: off_conn_tx,
                tracks: Arc::new(AtomicU32::new(0)),
                first: Arc::new(AtomicU32::new(0)),
                replacement: Arc::new(AtomicU32::new(0)),
            }),
        )
        .await;
        let (ans_gather_tx, mut ans_gather_rx) = channel::<()>(1);
        let (ans_conn_tx, mut ans_conn_rx) = channel::<()>(1);
        let answerer = build_peer(
            runtime.clone(),
            Arc::new(Handler {
                runtime: runtime.clone(),
                gather_complete_tx: ans_gather_tx,
                connected_tx: ans_conn_tx,
                tracks: Arc::clone(&tracks),
                first: Arc::clone(&first),
                replacement: Arc::clone(&replacement),
            }),
        )
        .await;

        let camera = video_track("camera", VIDEO_SSRC);
        let sender = offerer
            .add_track(Arc::clone(&camera) as Arc<dyn TrackLocal>)
            .await
            .expect("add track");

        let offer = offerer.create_offer(None).await.unwrap();
        offerer.set_local_description(offer).await.unwrap();
        timeout(Duration::from_secs(5), off_gather_rx.recv())
            .await
            .expect("offerer gather");
        answerer
            .set_remote_description(offerer.local_description().await.unwrap())
            .await
            .unwrap();
        let answer = answerer.create_answer(None).await.unwrap();
        answerer.set_local_description(answer).await.unwrap();
        timeout(Duration::from_secs(5), ans_gather_rx.recv())
            .await
            .expect("answerer gather");
        offerer
            .set_remote_description(answerer.local_description().await.unwrap())
            .await
            .unwrap();
        timeout(Duration::from_secs(5), off_conn_rx.recv())
            .await
            .expect("offerer connect");
        timeout(Duration::from_secs(5), ans_conn_rx.recv())
            .await
            .expect("answerer connect");

        let mut sequence_number = 0u16;
        send_until(&camera, FIRST, &mut sequence_number, &first, 10).await;
        key_frame_request(&camera).await;

        // Not bound until it replaces the sender's track.
        let screen = video_track("screen", VIDEO_SSRC);
        assert!(screen.write_rtp(packet(0, REPLACEMENT)).await.is_err());

        sender
            .replace_track(Arc::clone(&screen) as Arc<dyn TrackLocal>)
            .await
            .expect("a track on the sender's SSRC replaces it");

        // The replacement writes the sender's media and reads the feedback about it.
        send_until(&screen, REPLACEMENT, &mut sequence_number, &replacement, 10).await;
        key_frame_request(&screen).await;

        // The replaced track can no longer write, and its event stream has ended.
        assert!(camera.write_rtp(packet(0, FIRST)).await.is_err());
        assert!(
            timeout(Duration::from_secs(5), camera.poll())
                .await
                .expect("the replaced track's event stream ends")
                .is_none()
        );

        // The sender reports the track it sends now, whichever handle asks (webrtc#1039).
        let current = Arc::clone(&screen) as Arc<dyn TrackLocal>;
        assert!(Arc::ptr_eq(&sender.track().await, &current));
        let senders = offerer.get_senders().await;
        assert_eq!(senders.len(), 1);
        assert!(Arc::ptr_eq(&senders[0].track().await, &current));

        // A track on another SSRC cannot be sent without renegotiation, and changes nothing.
        let other = video_track("other", VIDEO_SSRC + 1);
        let err = sender
            .replace_track(Arc::clone(&other) as Arc<dyn TrackLocal>)
            .await
            .expect_err("a track on another SSRC is refused");
        assert_eq!(err, Error::ErrRTPSenderNewTrackHasIncorrectEnvelope);
        assert!(other.write_rtp(packet(0, REPLACEMENT)).await.is_err());
        assert!(Arc::ptr_eq(&sender.track().await, &current));

        // Nor can a track of another kind.
        let mic = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            "stream".to_owned(),
            "mic".to_owned(),
            "mic".to_owned(),
            RtpCodecKind::Audio,
            vec![],
        )));
        let err = sender
            .replace_track(mic as Arc<dyn TrackLocal>)
            .await
            .expect_err("an audio track is refused");
        assert_eq!(err, Error::ErrRTPSenderNewTrackHasIncorrectKind);
        assert!(Arc::ptr_eq(&sender.track().await, &current));
        let target = replacement.load(Ordering::SeqCst) + 10;
        send_until(
            &screen,
            REPLACEMENT,
            &mut sequence_number,
            &replacement,
            target,
        )
        .await;

        assert_eq!(
            tracks.load(Ordering::SeqCst),
            1,
            "the answerer keeps the one remote track"
        );

        offerer.close().await.ok();
        answerer.close().await.ok();

        // The handle keeps its track: it needs no connection to tell it.
        drop(offerer);
        assert!(Arc::ptr_eq(&sender.track().await, &current));
    });
}
