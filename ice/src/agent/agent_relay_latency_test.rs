//! Two relay-only agents whose TURN server (`turn`'s own, on 127.0.0.1) answers late: everything it sends is held back
//! for the whole round trip, what it receives is not delayed.

use std::net::SocketAddr;

use async_trait::async_trait;
use tokio::net::UdpSocket;
use util::Conn;

use super::agent_gather_turn_stream_test::{turn_server_on, turn_url};
use super::agent_vnet_test::gather_and_exchange_candidates;
use super::*;
use crate::url::{ProtoType, SchemeType};

/// How long `dial()` and `accept()` may take together.
const CONNECT_LIMIT: Duration = Duration::from_secs(20);

/// Holds back every datagram sent through it for the round trip, in order.
struct DelayConn {
    inner: Arc<dyn Conn + Send + Sync>,
    round_trip: Duration,
    queue: mpsc::UnboundedSender<(Instant, Vec<u8>, SocketAddr)>,
}

impl DelayConn {
    fn new(inner: Arc<dyn Conn + Send + Sync>, round_trip: Duration) -> Self {
        let (queue, mut queued) = mpsc::unbounded_channel::<(Instant, Vec<u8>, SocketAddr)>();
        let socket = Arc::clone(&inner);
        tokio::spawn(async move {
            while let Some((due, datagram, target)) = queued.recv().await {
                tokio::time::sleep_until(due).await;
                let _ = socket.send_to(&datagram, target).await;
            }
        });
        Self {
            inner,
            round_trip,
            queue,
        }
    }
}

#[async_trait]
impl Conn for DelayConn {
    async fn connect(&self, addr: SocketAddr) -> std::result::Result<(), util::Error> {
        self.inner.connect(addr).await
    }

    async fn recv(&self, buf: &mut [u8]) -> std::result::Result<usize, util::Error> {
        self.inner.recv(buf).await
    }

    async fn recv_from(
        &self,
        buf: &mut [u8],
    ) -> std::result::Result<(usize, SocketAddr), util::Error> {
        self.inner.recv_from(buf).await
    }

    async fn send(&self, buf: &[u8]) -> std::result::Result<usize, util::Error> {
        self.inner.send(buf).await
    }

    async fn send_to(
        &self,
        buf: &[u8],
        target: SocketAddr,
    ) -> std::result::Result<usize, util::Error> {
        let due = Instant::now() + self.round_trip;
        let _ = self.queue.send((due, buf.to_vec(), target));
        Ok(buf.len())
    }

    fn local_addr(&self) -> std::result::Result<SocketAddr, util::Error> {
        self.inner.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> std::result::Result<(), util::Error> {
        self.inner.close().await
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

async fn receive(conn: &Arc<impl Conn>) -> Vec<u8> {
    let mut buf = vec![0; 1500];
    let n = tokio::time::timeout(Duration::from_secs(5), conn.recv(&mut buf))
        .await
        .expect("no message within 5 s")
        .unwrap();
    buf.truncate(n);
    buf
}

async fn relay_only_agents_connect(round_trip: Duration) -> Result<()> {
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let port = socket.local_addr()?.port();
    let conn = DelayConn::new(Arc::new(socket), round_trip);
    let _server = turn_server_on(Arc::new(conn), &Arc::default()).await;
    let agent = || {
        Agent::new(AgentConfig {
            urls: vec![turn_url(
                SchemeType::Turn,
                "127.0.0.1",
                port,
                ProtoType::Udp,
            )],
            network_types: vec![NetworkType::Udp4],
            candidate_types: vec![CandidateType::Relay],
            multicast_dns_mode: MulticastDnsMode::Disabled,
            ..Default::default()
        })
    };
    let (a, b) = (Arc::new(agent().await?), Arc::new(agent().await?));
    gather_and_exchange_candidates(&a, &b).await?;

    let (a_ufrag, a_pwd) = a.get_local_user_credentials().await;
    let (b_ufrag, b_pwd) = b.get_local_user_credentials().await;
    let (_a_cancel, a_cancelled) = mpsc::channel(1);
    let (_b_cancel, b_cancelled) = mpsc::channel(1);
    let (a_conn, b_conn) = tokio::time::timeout(CONNECT_LIMIT, async {
        tokio::try_join!(
            a.dial(a_cancelled, b_ufrag, b_pwd),
            b.accept(b_cancelled, a_ufrag, a_pwd),
        )
    })
    .await
    .expect("not connected through the relay")?;

    a_conn.send(&[0xA1; 100]).await?;
    assert_eq!(receive(&b_conn).await, [0xA1; 100]);
    b_conn.send(&[0xB2; 100]).await?;
    assert_eq!(receive(&a_conn).await, [0xB2; 100]);

    a.close().await?;
    b.close().await
}

#[tokio::test]
async fn test_relay_connects_at_a_round_trip_of_50ms() -> Result<()> {
    relay_only_agents_connect(Duration::from_millis(50)).await
}

#[tokio::test]
async fn test_relay_connects_at_a_round_trip_of_150ms() -> Result<()> {
    relay_only_agents_connect(Duration::from_millis(150)).await
}

#[tokio::test]
async fn test_relay_connects_at_a_round_trip_of_300ms() -> Result<()> {
    relay_only_agents_connect(Duration::from_millis(300)).await
}
