//! An ICE server whose hostname never resolves must not hold up the peer connection.
//!
//! Gathering resolves every STUN/TURN hostname before it can start the server transactions.
//! Each lookup is bounded by a 5 s timeout, but it used to be awaited inside the driver's event
//! loop, the same loop that delivers candidates, media, consent checks and DTLS/SCTP timers. A
//! black-holed resolver therefore froze the whole peer for the timeout: once for the STUN
//! servers, then again for the TURN servers. Even the host candidates, which need no network at
//! all, came out only after it.
//!
//! The offerer here runs on a runtime that never answers for `blackhole.test` and is configured
//! with both a STUN and a TURN server there. Its host candidate has to arrive at once, and its
//! gathering still has to complete when the timeout ends the stuck lookups, once rather than
//! once per gatherer.

use anyhow::Result;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceCandidateType, RTCIceGatheringState, RTCIceServer, RTCPeerConnectionIceEvent,
};
use webrtc::runtime::{
    AsyncInterval, AsyncTcpListener, AsyncTcpStream, AsyncUdpSocket, JoinHandle, Runtime, Sender,
    channel,
};

mod common;
use common::{block_on, runtime, timeout};

const BLACKHOLE: &str = "blackhole.test";

/// The runtime under test, except that lookups of [`BLACKHOLE`] never answer.
#[derive(Debug)]
struct StuckDnsRuntime(Arc<dyn Runtime>);

impl Runtime for StuckDnsRuntime {
    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) -> Box<dyn JoinHandle> {
        self.0.spawn(future)
    }

    fn spawn_reactor(
        &self,
        reactor_pool_size: usize,
        future: Pin<Box<dyn Future<Output = ()> + Send>>,
    ) -> Box<dyn JoinHandle> {
        self.0.spawn_reactor(reactor_pool_size, future)
    }

    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        self.0.wrap_udp_socket(socket)
    }

    fn wrap_tcp_listener(
        &self,
        listener: std::net::TcpListener,
    ) -> io::Result<Arc<dyn AsyncTcpListener>> {
        self.0.wrap_tcp_listener(listener)
    }

    fn connect_tcp<'a>(
        &'a self,
        remote_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<Arc<dyn AsyncTcpStream>>> + Send + 'a>> {
        self.0.connect_tcp(remote_addr)
    }

    fn resolve_host<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>> {
        if host.starts_with(BLACKHOLE) {
            Box::pin(futures::future::pending())
        } else {
            self.0.resolve_host(host)
        }
    }

    fn now(&self) -> Instant {
        self.0.now()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.0.sleep(duration)
    }

    fn interval(&self, period: Duration) -> Box<dyn AsyncInterval> {
        self.0.interval(period)
    }

    fn block_on(&self, future: Pin<Box<dyn Future<Output = ()> + '_>>) {
        self.0.block_on(future)
    }

    fn yield_now(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.0.yield_now()
    }

    fn name(&self) -> &'static str {
        "stuck-dns"
    }
}

struct Handler {
    host_candidate_tx: Sender<Instant>,
    gathering_complete_tx: Sender<Instant>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if event.candidate.typ == RTCIceCandidateType::Host {
            let _ = self.host_candidate_tx.try_send(Instant::now());
        }
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathering_complete_tx.try_send(Instant::now());
        }
    }
}

#[test]
fn an_unresolvable_ice_server_does_not_stall_the_peer() {
    block_on(run()).unwrap();
}

async fn run() -> Result<()> {
    let (host_candidate_tx, mut host_candidate_rx) = channel::<Instant>(8);
    let (gathering_complete_tx, mut gathering_complete_rx) = channel::<Instant>(1);

    let config = RTCConfigurationBuilder::new()
        .with_ice_servers(vec![
            RTCIceServer {
                urls: vec![format!("stun:{BLACKHOLE}:3478")],
                ..Default::default()
            },
            RTCIceServer {
                urls: vec![format!("turn:{BLACKHOLE}:3478?transport=udp")],
                username: "user".to_owned(),
                credential: "pass".to_owned(),
            },
        ])
        .build();

    let pc = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_handler(Arc::new(Handler {
            host_candidate_tx,
            gathering_complete_tx,
        }))
        .with_runtime(Arc::new(StuckDnsRuntime(runtime())))
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await?;

    pc.create_data_channel("data", None).await?;
    let offer = pc.create_offer(None).await?;
    let started = Instant::now();
    pc.set_local_description(offer).await?;

    let host_at = timeout(Duration::from_secs(10), host_candidate_rx.recv())
        .await
        .expect("a host candidate")
        .expect("handler alive");
    assert!(
        host_at.duration_since(started) < Duration::from_secs(2),
        "the host candidate waited {:?} on the stuck lookups",
        host_at.duration_since(started)
    );

    let complete_at = timeout(Duration::from_secs(15), gathering_complete_rx.recv())
        .await
        .expect("gathering completes once the stuck lookups time out")
        .expect("handler alive");
    let took = complete_at.duration_since(started);
    assert!(
        took < Duration::from_secs(8),
        "STUN and TURN lookups time out together, not one after the other: {took:?}"
    );

    pc.close().await?;
    Ok(())
}
