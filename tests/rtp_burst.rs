//! The driver sends the RTP packets that are queued together, with UDP GSO if there are enough.

use anyhow::Result;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_VP8;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceGatheringState, RTCPeerConnectionState,
};
use webrtc::runtime::{
    AsyncInterval, AsyncTcpListener, AsyncTcpStream, AsyncUdpSocket, JoinHandle, RecvMeta, Runtime,
    Sender, Transmit, channel,
};

mod common;
use common::{block_on, runtime, timeout};

const SSRC: u32 = 1234;
const PAYLOAD_TYPE: u8 = 96;

// Everything delegates to the runtime under test, but the UDP sockets have GSO. They report the
// sequence numbers of the RTP packets in each send, and don't send those.

#[derive(Debug)]
struct RecordingRuntime {
    inner: Arc<dyn Runtime>,
    sent: Sender<Vec<u16>>,
}

impl Runtime for RecordingRuntime {
    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) -> Box<dyn JoinHandle> {
        self.inner.spawn(future)
    }

    fn spawn_reactor(
        &self,
        reactor_pool_size: usize,
        future: Pin<Box<dyn Future<Output = ()> + Send>>,
    ) -> Box<dyn JoinHandle> {
        self.inner.spawn_reactor(reactor_pool_size, future)
    }

    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        Ok(Arc::new(RecordingSocket {
            inner: self.inner.wrap_udp_socket(socket)?,
            sent: self.sent.clone(),
        }))
    }

    fn wrap_tcp_listener(
        &self,
        listener: std::net::TcpListener,
    ) -> io::Result<Arc<dyn AsyncTcpListener>> {
        self.inner.wrap_tcp_listener(listener)
    }

    fn connect_tcp<'a>(
        &'a self,
        remote_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<Arc<dyn AsyncTcpStream>>> + Send + 'a>> {
        self.inner.connect_tcp(remote_addr)
    }

    fn resolve_host<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>> {
        self.inner.resolve_host(host)
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.inner.sleep(duration)
    }

    fn interval(&self, period: Duration) -> Box<dyn AsyncInterval> {
        self.inner.interval(period)
    }

    fn block_on(&self, future: Pin<Box<dyn Future<Output = ()> + '_>>) {
        self.inner.block_on(future)
    }

    fn name(&self) -> &'static str {
        "recording"
    }
}

#[derive(Debug)]
struct RecordingSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    sent: Sender<Vec<u16>>,
}

impl AsyncUdpSocket for RecordingSocket {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn poll_send(&self, cx: &mut Context<'_>, transmit: &Transmit<'_>) -> Poll<io::Result<usize>> {
        let len = transmit.contents.len();
        let sequence_numbers: Vec<u16> = transmit
            .contents
            .chunks(transmit.segment_size.unwrap_or(len))
            .filter(|datagram| datagram[0] >> 6 == 2 && datagram[1] & 0x7f == PAYLOAD_TYPE)
            .map(|datagram| u16::from_be_bytes([datagram[2], datagram[3]]))
            .collect();
        if !sequence_numbers.is_empty() {
            let _ = self.sent.try_send(sequence_numbers);
            return Poll::Ready(Ok(len));
        }
        self.inner.poll_send(cx, transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_recv(cx, bufs, meta)
    }

    fn max_gso_segments(&self) -> usize {
        64
    }

    fn max_gro_segments(&self) -> usize {
        self.inner.max_gro_segments()
    }
}

fn packet(sequence_number: u16, size: usize) -> rtc::rtp::Packet {
    let header = rtc::rtp::Header::default()
        .with_version(2)
        .with_payload_type(PAYLOAD_TYPE)
        .with_sequence_number(sequence_number)
        .with_ssrc(SSRC);
    rtc::rtp::Packet::new(header, bytes::Bytes::from(vec![0; size]))
}

type PeerSlot = Arc<OnceLock<Weak<dyn PeerConnection>>>;

struct Handler {
    gathered: Sender<()>,
    /// What to write from the callback once connected.
    sender: Option<(Arc<TrackLocalStaticRTP>, PeerSlot)>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    // The driver runs this itself, so all that is written here is queued when it goes on.
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state != RTCPeerConnectionState::Connected {
            return;
        }
        if let Some((track, pc)) = &self.sender {
            for sequence_number in 0..80 {
                let size = if sequence_number < 40 { 100 } else { 200 };
                let packet = packet(sequence_number, size);
                track.write_rtp(packet).await.unwrap();
            }
            let pc = pc.get().unwrap().upgrade().unwrap();
            let configuration = RTCConfigurationBuilder::new().build();
            pc.set_configuration(configuration).await.unwrap();
            for sequence_number in 80..100 {
                let packet = packet(sequence_number, 200);
                track.write_rtp(packet).await.unwrap();
            }
        }
    }
}

async fn peer(runtime: Arc<dyn Runtime>, handler: Handler) -> Result<Arc<dyn PeerConnection>> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let pc = PeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .with_handler(Arc::new(handler))
        .with_runtime(runtime)
        .with_udp_addrs(vec!["127.0.0.1:0"])
        .build()
        .await?;
    Ok(Arc::new(pc))
}

async fn run() -> Result<()> {
    let (sent_tx, mut sent_rx) = channel(256);
    let recording = Arc::new(RecordingRuntime {
        inner: runtime(),
        sent: sent_tx,
    });
    let codec = RTCRtpCodec::default()
        .with_mime_type(MIME_TYPE_VP8.to_owned())
        .with_clock_rate(90000);
    let encoding = RTCRtpEncodingParameters::default()
        .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(SSRC))
        .with_codec(codec);
    let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "stream".to_owned(),
        "track".to_owned(),
        "label".to_owned(),
        RtpCodecKind::Video,
        vec![encoding],
    )));

    let slot = Arc::new(OnceLock::new());
    let (gathered, mut a_gathered) = channel(1);
    let sender = Some((track.clone(), slot.clone()));
    let a = peer(recording, Handler { gathered, sender }).await?;
    slot.set(Arc::downgrade(&a)).ok();
    let (gathered, mut b_gathered) = channel(1);
    let sender = None;
    let b = peer(runtime(), Handler { gathered, sender }).await?;

    a.add_track(track.clone()).await?;
    a.set_local_description(a.create_offer(None).await?).await?;
    timeout(Duration::from_secs(5), a_gathered.recv()).await?;
    b.set_remote_description(a.local_description().await.unwrap())
        .await?;
    b.set_local_description(b.create_answer(None).await?)
        .await?;
    timeout(Duration::from_secs(5), b_gathered.recv()).await?;
    a.set_remote_description(b.local_description().await.unwrap())
        .await?;

    // Larger packets need a GSO send of their own, as from the 41st. At most 64 go together, and an
    // event other than media ends the burst, as after the 80th.
    for expected in [0..40, 40..64, 64..80, 80..100] {
        let sent = timeout(Duration::from_secs(15), sent_rx.recv()).await?;
        assert_eq!(sent, Some(expected.collect()));
    }

    // One packet does not wait for more.
    track.write_rtp(packet(100, 200)).await?;
    let sent = timeout(Duration::from_secs(1), sent_rx.recv()).await?;
    assert_eq!(sent, Some(vec![100]));

    a.close().await?;
    b.close().await?;
    Ok(())
}

#[test]
fn queued_rtp_packets_are_sent_together() {
    block_on(run()).unwrap();
}
