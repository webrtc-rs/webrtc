//! The padding size of an RTP packet survives a connection
//! ([rtc#327](https://github.com/webrtc-rs/rtc/issues/327)).
//!
//! One peer writes media and padding-only packets, as a bandwidth prober does, and the other reads
//! them off its remote track with the padding they were written with.

#![cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;

use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_VP8, MediaEngine};
use rtc::rtp;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState,
};
use webrtc::runtime::{Runtime, Sender, channel};

mod common;
use common::{block_on, interval, runtime, timeout};

const VIDEO_SSRC: u32 = 0x5EED_0327;
const VIDEO_PAYLOAD_TYPE: u8 = 96;
const PACKETS: u16 = 60;

/// Payload length, and padding size. A padding size of 0 is a packet without padding.
const SHAPES: [(usize, u8); 6] = [(120, 0), (0, 255), (120, 1), (0, 1), (119, 4), (120, 255)];

fn shape(sequence_number: u16) -> (usize, u8) {
    SHAPES[sequence_number as usize % SHAPES.len()]
}

struct Handler {
    gather_tx: Sender<()>,
    connected_tx: Sender<()>,
    packet_tx: Sender<rtp::Packet>,
    runtime: Arc<dyn Runtime>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_tx.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            let _ = self.connected_tx.try_send(());
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let packet_tx = self.packet_tx.clone();
        self.runtime.spawn(Box::pin(async move {
            while let Some(event) = track.poll().await {
                match event {
                    TrackRemoteEvent::OnRtpPacket(packet) => {
                        let _ = packet_tx.try_send(packet);
                    }
                    TrackRemoteEvent::OnEnded => break,
                    _ => {}
                }
            }
        }));
    }
}

fn vp8() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_VP8.to_owned(),
        clock_rate: 90000,
        channels: 0,
        sdp_fmtp_line: "".to_owned(),
        rtcp_feedback: vec![],
    }
}

fn media_engine() -> Result<MediaEngine> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: vp8(),
            payload_type: VIDEO_PAYLOAD_TYPE,
        },
        RtpCodecKind::Video,
    )?;
    Ok(media_engine)
}

#[test]
fn padding_size_is_kept_end_to_end() -> Result<()> {
    block_on(run())
}

async fn run() -> Result<()> {
    let runtime = runtime();
    let (off_gather_tx, mut off_gather_rx) = channel::<()>(1);
    let (off_conn_tx, mut off_conn_rx) = channel::<()>(1);
    let (ans_gather_tx, mut ans_gather_rx) = channel::<()>(1);
    let (ans_conn_tx, mut ans_conn_rx) = channel::<()>(1);
    let (packet_tx, mut packet_rx) = channel::<rtp::Packet>(PACKETS as usize);

    let offerer_pc = PeerConnectionBuilder::new()
        .with_handler(Arc::new(Handler {
            gather_tx: off_gather_tx,
            connected_tx: off_conn_tx,
            packet_tx: packet_tx.clone(),
            runtime: runtime.clone(),
        }))
        .with_runtime(runtime.clone())
        .with_media_engine(media_engine()?)
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await?;

    let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "padding-stream".to_owned(),
        "padding-video".to_owned(),
        "padding-label".to_owned(),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(VIDEO_SSRC),
                ..Default::default()
            },
            codec: vp8(),
            ..Default::default()
        }],
    )));
    offerer_pc
        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
        .await?;

    let answerer_pc = PeerConnectionBuilder::new()
        .with_handler(Arc::new(Handler {
            gather_tx: ans_gather_tx,
            connected_tx: ans_conn_tx,
            packet_tx,
            runtime: runtime.clone(),
        }))
        .with_runtime(runtime.clone())
        .with_media_engine(media_engine()?)
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await?;

    let offer = offerer_pc.create_offer(None).await?;
    offerer_pc.set_local_description(offer).await?;
    let _ = timeout(Duration::from_secs(5), off_gather_rx.recv()).await;
    let offer = offerer_pc.local_description().await.expect("offer");

    answerer_pc.set_remote_description(offer).await?;
    let answer = answerer_pc.create_answer(None).await?;
    answerer_pc.set_local_description(answer).await?;
    let _ = timeout(Duration::from_secs(5), ans_gather_rx.recv()).await;
    let answer = answerer_pc.local_description().await.expect("answer");
    offerer_pc.set_remote_description(answer).await?;

    timeout(Duration::from_secs(20), off_conn_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("offerer never connected"))?;
    timeout(Duration::from_secs(10), ans_conn_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("answerer never connected"))?;

    let mut ticker = interval(Duration::from_millis(5));
    for sequence_number in 0..PACKETS {
        let (payload_len, padding_size) = shape(sequence_number);
        track
            .write_rtp(rtp::Packet {
                header: rtp::Header {
                    version: 2,
                    padding: padding_size != 0,
                    padding_size,
                    payload_type: VIDEO_PAYLOAD_TYPE,
                    sequence_number,
                    timestamp: u32::from(sequence_number).wrapping_mul(3000),
                    ssrc: VIDEO_SSRC,
                    ..Default::default()
                },
                payload: Bytes::from(vec![0xAB; payload_len]),
            })
            .await?;
        let _ = ticker.tick().await;
    }

    // Every shape has to arrive, though not every packet: UDP may drop some.
    let mut seen = [false; SHAPES.len()];
    while seen.contains(&false) {
        let packet = timeout(Duration::from_secs(10), packet_rx.recv())
            .await
            .map_err(|_| anyhow::anyhow!("not every shape arrived: {seen:?} of {SHAPES:?}"))?
            .ok_or_else(|| anyhow::anyhow!("packet channel closed"))?;
        let sequence_number = packet.header.sequence_number;
        let (payload_len, padding_size) = shape(sequence_number);
        assert_eq!(
            packet.header.padding,
            padding_size != 0,
            "{sequence_number}"
        );
        assert_eq!(
            packet.header.padding_size, padding_size,
            "{sequence_number}"
        );
        assert_eq!(packet.payload, vec![0xAB; payload_len], "{sequence_number}");
        seen[sequence_number as usize % SHAPES.len()] = true;
    }

    offerer_pc.close().await?;
    answerer_pc.close().await?;
    Ok(())
}
