//! Sockets the application makes itself (`with_udp_sockets`) carry a connection on their own.
//!
//! The case they exist for: a transport the operating system does not know about — a userspace
//! network stack, a tunnel, an overlay network — whose addresses no OS socket can bind. Here the
//! overlay is a few lines of in-memory routing between two addresses in `fd00::/8`, and neither
//! peer binds an OS socket at all. The connection comes up, and the overlay addresses are what
//! the peers offer as host candidates. They give host candidates only: a STUN server
//! configured on the connection is never asked through them, and gathering does not wait on it.

use anyhow::Result;
use std::collections::{HashMap, VecDeque};
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, RTCIceServer,
};
use webrtc::runtime::{AsyncUdpSocket, RecvMeta, Sender, Transmit, channel};

mod common;
use common::{block_on, runtime, timeout};

/// The overlay: sockets by address. Datagrams to an address it has no socket for (a STUN
/// server, say) are dropped, as an overlay that only routes its own addresses would.
#[derive(Default)]
struct Overlay {
    sockets: Mutex<HashMap<SocketAddr, Weak<OverlaySocket>>>,
    /// Datagrams sent to an address the overlay does not route.
    stray: Mutex<Vec<SocketAddr>>,
}

#[derive(Debug, Default)]
struct Inbox {
    datagrams: VecDeque<(SocketAddr, Vec<u8>)>,
    waker: Option<Waker>,
}

#[derive(Debug)]
struct OverlaySocket {
    addr: SocketAddr,
    overlay: Weak<Overlay>,
    inbox: Mutex<Inbox>,
}

impl std::fmt::Debug for Overlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Overlay")
    }
}

impl Overlay {
    fn socket(self: &Arc<Self>, addr: &str) -> Arc<OverlaySocket> {
        let addr: SocketAddr = addr.parse().unwrap();
        let socket = Arc::new(OverlaySocket {
            addr,
            overlay: Arc::downgrade(self),
            inbox: Mutex::new(Inbox::default()),
        });
        self.sockets
            .lock()
            .unwrap()
            .insert(addr, Arc::downgrade(&socket));
        socket
    }

    fn deliver(&self, from: SocketAddr, to: SocketAddr, payload: &[u8]) {
        let Some(socket) = self
            .sockets
            .lock()
            .unwrap()
            .get(&to)
            .and_then(Weak::upgrade)
        else {
            self.stray.lock().unwrap().push(to);
            return;
        };
        let waker = {
            let mut inbox = socket.inbox.lock().unwrap();
            inbox.datagrams.push_back((from, payload.to_vec()));
            inbox.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl AsyncUdpSocket for OverlaySocket {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.addr)
    }

    fn poll_send(&self, _cx: &mut Context<'_>, transmit: &Transmit<'_>) -> Poll<io::Result<usize>> {
        if let Some(overlay) = self.overlay.upgrade() {
            match transmit.segment_size {
                Some(size) if size > 0 => {
                    for chunk in transmit.contents.chunks(size) {
                        overlay.deliver(self.addr, transmit.destination, chunk);
                    }
                }
                _ => overlay.deliver(self.addr, transmit.destination, transmit.contents),
            }
        }
        Poll::Ready(Ok(transmit.contents.len()))
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        if bufs.is_empty() || meta.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut inbox = self.inbox.lock().unwrap();
        let Some((from, payload)) = inbox.datagrams.pop_front() else {
            inbox.waker = Some(cx.waker().clone());
            return Poll::Pending;
        };
        let len = payload.len().min(bufs[0].len());
        bufs[0][..len].copy_from_slice(&payload[..len]);
        let mut m = RecvMeta::default();
        m.addr = from;
        m.len = len;
        m.stride = len.max(1);
        m.dst_ip = Some(self.addr.ip());
        meta[0] = m;
        Poll::Ready(Ok(1))
    }
}

struct Handler {
    gathered: Sender<()>,
    channels: Sender<Arc<dyn DataChannel>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        let _ = self.channels.try_send(channel);
    }
}

/// The distinct addresses of the host candidates in a description.
fn host_addresses(sdp: &str) -> Vec<String> {
    let mut out: Vec<String> = sdp
        .lines()
        .filter_map(|l| l.trim().strip_prefix("a=candidate:"))
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.get(6) == Some(&"typ") && f.get(7) == Some(&"host")).then(|| f[4].to_string())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Wait for a data channel to open, then return its first message.
async fn open_then_message(channel: Arc<dyn DataChannel>, opened: Sender<()>) -> Option<Vec<u8>> {
    while let Some(event) = channel.poll().await {
        match event {
            DataChannelEvent::OnOpen => {
                let _ = opened.try_send(());
            }
            DataChannelEvent::OnMessage(message) => return Some(message.data.to_vec()),
            DataChannelEvent::OnClose => return None,
            _ => {}
        }
    }
    None
}

async fn connects_over_application_sockets_alone() -> Result<()> {
    let overlay = Arc::new(Overlay::default());
    let a_socket = overlay.socket("[fd00::a]:5000");
    let b_socket = overlay.socket("[fd00::b]:5000");

    let (a_gathered, mut a_gathered_rx) = channel::<()>(1);
    let (a_channels, _a_channels_rx) = channel::<Arc<dyn DataChannel>>(1);
    let (b_gathered, mut b_gathered_rx) = channel::<()>(1);
    let (b_channels, mut b_channels_rx) = channel::<Arc<dyn DataChannel>>(1);

    // A STUN server that never answers: the overlay sockets must not wait on it, nor send it
    // anything. They give host candidates only.
    let config = || {
        RTCConfigurationBuilder::new()
            .with_ice_servers(vec![RTCIceServer {
                urls: vec!["stun:192.0.2.1:3478".to_string()],
                ..Default::default()
            }])
            .build()
    };

    // No `with_udp_addrs`: these peers have no OS socket at all.
    let a = PeerConnectionBuilder::<String>::new()
        .with_configuration(config())
        .with_handler(Arc::new(Handler {
            gathered: a_gathered,
            channels: a_channels,
        }))
        .with_runtime(runtime())
        .with_udp_sockets(vec![a_socket.clone() as Arc<dyn AsyncUdpSocket>])
        .build()
        .await?;
    let b = PeerConnectionBuilder::<String>::new()
        .with_configuration(config())
        .with_handler(Arc::new(Handler {
            gathered: b_gathered,
            channels: b_channels,
        }))
        .with_runtime(runtime())
        .with_udp_sockets(vec![b_socket.clone() as Arc<dyn AsyncUdpSocket>])
        .build()
        .await?;

    let a_channel = a
        .create_data_channel("overlay", Some(RTCDataChannelInit::default()))
        .await?;
    let offer = a.create_offer(None).await?;
    a.set_local_description(offer).await?;
    timeout(Duration::from_secs(1), a_gathered_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("gathering waited on STUN through an overlay socket"))?;
    let offer = a.local_description().await.expect("offer");
    assert_eq!(
        host_addresses(&offer.sdp),
        vec!["fd00::a".to_string()],
        "the overlay address is the host candidate"
    );

    b.set_remote_description(offer).await?;
    let answer = b.create_answer(None).await?;
    b.set_local_description(answer).await?;
    timeout(Duration::from_secs(10), b_gathered_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("answerer did not finish gathering"))?;
    let answer = b.local_description().await.expect("answer");
    assert_eq!(host_addresses(&answer.sdp), vec!["fd00::b".to_string()]);
    a.set_remote_description(answer).await?;

    let (opened, mut opened_rx) = channel::<()>(2);
    let a_task = {
        let opened = opened.clone();
        let channel = a_channel.clone();
        runtime().spawn(Box::pin(async move {
            let _ = open_then_message(channel, opened).await;
        }))
    };
    let b_channel = timeout(Duration::from_secs(10), b_channels_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("no data channel reached the answerer"))?
        .expect("channel");
    let (got_tx, mut got_rx) = channel::<Vec<u8>>(1);
    let b_task = runtime().spawn(Box::pin(async move {
        if let Some(message) = open_then_message(b_channel, opened).await {
            let _ = got_tx.try_send(message);
        }
    }));
    timeout(Duration::from_secs(10), opened_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("the channel did not open over the overlay"))?;

    a_channel.send_text("over the overlay").await?;
    let got = timeout(Duration::from_secs(10), got_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("no message arrived"))?
        .expect("message");
    assert_eq!(got, b"over the overlay");
    assert!(
        overlay.stray.lock().unwrap().is_empty(),
        "nothing went to the STUN server through the overlay: {:?}",
        overlay.stray.lock().unwrap()
    );

    a_task.abort();
    b_task.abort();
    a.close().await?;
    b.close().await?;
    Ok(())
}

#[test]
fn test_connects_over_application_sockets_alone() {
    block_on(connects_over_application_sockets_alone()).unwrap();
}
