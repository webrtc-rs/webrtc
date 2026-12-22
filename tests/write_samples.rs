//! The RTP packets that `TrackLocalStaticSample` sends for samples, as another peer receives them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_AV1, MIME_TYPE_OPUS, MediaEngine,
};
use rtc::rtp::Packet;
use rtc::rtp_transceiver::PayloadType;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState,
};
use webrtc::runtime::{Receiver, Runtime, Sender, channel};

mod common;
use common::{block_on, runtime, timeout};

const SSRC: u32 = 0x0B00_5E55;
const RATE: u32 = 48000;

struct Handler {
    runtime: Arc<dyn Runtime>,
    gathered: Sender<()>,
    connected: Sender<()>,
    packets: Sender<Packet>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            let _ = self.connected.try_send(());
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let packets = self.packets.clone();
        self.runtime.spawn(Box::pin(async move {
            while let Some(event) = track.poll().await {
                if let TrackRemoteEvent::OnRtpPacket(packet) = event {
                    let _ = packets.try_send(packet);
                }
            }
        }));
    }
}

struct Peer {
    pc: Arc<dyn PeerConnection>,
    gathered: Receiver<()>,
    connected: Receiver<()>,
    packets: Receiver<Packet>,
}

async fn peer() -> Peer {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
    let (gathered_tx, gathered) = channel(8);
    let (connected_tx, connected) = channel(8);
    let (packets_tx, packets) = channel(64);
    let pc = PeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .with_handler(Arc::new(Handler {
            runtime: runtime(),
            gathered: gathered_tx,
            connected: connected_tx,
            packets: packets_tx,
        }))
        .with_runtime(runtime())
        .with_udp_addrs(vec!["127.0.0.1:0".to_owned()])
        .build()
        .await
        .unwrap();
    Peer {
        pc: Arc::new(pc),
        gathered,
        connected,
        packets,
    }
}

async fn soon<T>(rx: &mut Receiver<T>) -> T {
    let next = timeout(Duration::from_secs(10), rx.recv()).await;
    next.expect("nothing within 10 s").expect("sender gone")
}

fn opus_track() -> Arc<TrackLocalStaticSample> {
    let codec = RTCRtpCodec {
        mime_type: MIME_TYPE_OPUS.to_owned(),
        clock_rate: RATE,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
        rtcp_feedback: vec![],
    };
    track_of(RtpCodecKind::Audio, codec)
}

fn track_of(kind: RtpCodecKind, codec: RTCRtpCodec) -> Arc<TrackLocalStaticSample> {
    let track = MediaStreamTrack::new(
        "stream".to_owned(),
        "track".to_owned(),
        "track".to_owned(),
        kind,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(SSRC),
                ..Default::default()
            },
            codec,
            ..Default::default()
        }],
    );
    Arc::new(TrackLocalStaticSample::new(Instant::now(), track).unwrap())
}

/// Two connected peers, the track the first sends, and its payload type.
async fn connect() -> (Peer, Peer, Arc<TrackLocalStaticSample>, PayloadType) {
    let (mut offerer, mut answerer) = (peer().await, peer().await);
    let track = opus_track();
    let sender = offerer
        .pc
        .add_track(track.clone() as Arc<dyn TrackLocal>)
        .await
        .unwrap();

    let offer = offerer.pc.create_offer(None).await.unwrap();
    offerer.pc.set_local_description(offer).await.unwrap();
    soon(&mut offerer.gathered).await;
    let offer = offerer.pc.local_description().await.unwrap();
    answerer.pc.set_remote_description(offer).await.unwrap();
    let answer = answerer.pc.create_answer(None).await.unwrap();
    answerer.pc.set_local_description(answer).await.unwrap();
    soon(&mut answerer.gathered).await;
    let answer = answerer.pc.local_description().await.unwrap();
    offerer.pc.set_remote_description(answer).await.unwrap();
    soon(&mut offerer.connected).await;
    soon(&mut answerer.connected).await;

    let parameters = sender.get_parameters().await.unwrap().rtp_parameters;
    let payload_type = parameters.codecs[0].payload_type;
    (offerer, answerer, track, payload_type)
}

/// A sample of `units` of the RTP clock.
fn sample(byte: u8, units: u32) -> Sample {
    Sample {
        data: vec![byte; 20].into(),
        duration: Duration::from_secs_f64(f64::from(units) / f64::from(RATE)),
        ..Sample::new(Instant::now())
    }
}

/// The first payload byte of each packet, and the steps of sequence number and timestamp to it.
fn steps(packets: &[Packet]) -> Vec<(u8, u16, u32)> {
    let row = |pair: &[Packet]| {
        let (a, b) = (&pair[0].header, &pair[1].header);
        let sequence_number = b.sequence_number.wrapping_sub(a.sequence_number);
        let timestamp = b.timestamp.wrapping_sub(a.timestamp);
        (pair[1].payload[0], sequence_number, timestamp)
    };
    packets.windows(2).map(row).collect()
}

/// 1024 units at 48 kHz, an AAC frame, aren't a whole number of nanoseconds.
#[test]
fn timestamps_do_not_fall_behind() {
    block_on(async {
        let (offerer, mut answerer, track, payload_type) = connect().await;
        let mut packets = vec![];
        for byte in 0..4 {
            let sample = sample(byte, 1024);
            let sent = track.write_sample(SSRC, payload_type, &sample, &[]).await;
            sent.unwrap();
            packets.push(soon(&mut answerer.packets).await);
        }
        assert_eq!(steps(&packets), [(1, 1, 1024), (2, 1, 1024), (3, 1, 1024)]);
        offerer.pc.close().await.unwrap();
        answerer.pc.close().await.unwrap();
    });
}

/// Opus has one frame per packet, so samples written together are the packets of the samples
/// written one by one. Those before a sample are skipped if it says that they were dropped.
#[test]
fn samples_written_together() {
    block_on(async {
        let (offerer, mut answerer, track, payload_type) = connect().await;
        let mut samples = vec![
            sample(0, 960),
            sample(1, 480),
            sample(2, 960),
            sample(3, 960),
        ];
        samples[2].prev_dropped_packets = 2;
        let writer = track.sample_writer(SSRC, payload_type);
        writer.write_samples(&samples).await.unwrap();
        let writer = track.sample_writer(SSRC, payload_type);
        writer.write_samples(&[]).await.unwrap();
        let writer = track.sample_writer(SSRC, payload_type);
        writer.write_sample(&sample(4, 960)).await.unwrap();

        let mut packets = vec![];
        while packets.len() < 5 {
            packets.push(soon(&mut answerer.packets).await);
        }
        assert_eq!(
            steps(&packets),
            [(1, 1, 960), (2, 3, 480 + 2 * 960), (3, 1, 960), (4, 1, 960)]
        );

        let unknown = track.write_samples(SSRC + 1, payload_type, &samples, &[]);
        assert!(unknown.await.is_err());
        offerer.pc.close().await.unwrap();
        answerer.pc.close().await.unwrap();
    });
}

/// The timestamp wraps around if much was dropped.
#[test]
fn many_dropped_packets_wrap_the_timestamp() {
    block_on(async {
        let (offerer, mut answerer, track, payload_type) = connect().await;
        let mut late = sample(1, 3 * RATE);
        late.prev_dropped_packets = 30_000;
        let writer = track.sample_writer(SSRC, payload_type);
        let samples = [sample(0, 960), late];
        writer.write_samples(&samples).await.unwrap();
        let packets = [
            soon(&mut answerer.packets).await,
            soon(&mut answerer.packets).await,
        ];
        let skipped = (3 * RATE).wrapping_mul(30_000);
        assert_eq!(steps(&packets), [(1, 30_001, 960 + skipped)]);
        offerer.pc.close().await.unwrap();
        answerer.pc.close().await.unwrap();
    });
}

/// Packets made before a sample that can't be packetized are still written, and what went wrong
/// with them is reported too. This track isn't bound, so no packet can be written.
#[test]
fn all_errors_are_reported() {
    block_on(async {
        let codec = RTCRtpCodec {
            mime_type: MIME_TYPE_AV1.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: String::new(),
            rtcp_feedback: vec![],
        };
        let track = track_of(RtpCodecKind::Video, codec);
        let writer = || track.sample_writer(SSRC, 45);
        let av1 = |data: &'static [u8], dropped| Sample {
            data: data.into(),
            prev_dropped_packets: dropped,
            ..Sample::new(Instant::now())
        };
        // A frame OBU, then one without the size that its header announces.
        let (good, bad) = (av1(&[0x32, 0x01, 0xAA], 0), av1(&[0x32], 1));
        let unbound = writer().write_sample(&good).await.unwrap_err();
        let malformed = writer().write_sample(&bad).await.unwrap_err();
        assert_ne!(unbound.to_string(), malformed.to_string());

        let both = writer().write_samples(&[good, bad]).await.unwrap_err();
        assert_eq!(both.to_string(), format!("{unbound}\n{malformed}"));
    });
}
