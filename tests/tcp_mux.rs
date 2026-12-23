/// Integration tests for ICE-TCP multiplexing: several peer connections share one TCP
/// listener, dispatched by the ufrag in each accepted stream's first STUN frame.
///
/// The headline property: two connections on the **same fixed TCP port** coexist, which is
/// impossible with per-connection listener binds (`with_tcp_addrs` on one port fails the
/// second bind with `EADDRINUSE`).
use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;

use rtc::ice::network_type::NetworkType;
use rtc::peer_connection::configuration::RTCOfferOptions;
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::transport::tcp_mux::{TcpMux, TcpMuxDefault};
use webrtc::peer_connection::transport::udp_mux::{UdpMux, UdpMuxDefault};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState,
};
use webrtc::runtime::{Runtime, Sender, channel};

mod common;
use common::{block_on, runtime, sleep, timeout};

const TEST_MESSAGE: &str = "Hello over the shared TCP port!";
const ECHO_MESSAGE: &str = "Echo over the shared TCP port!";

struct PeerHandler {
    gather_complete_tx: Sender<()>,
    connected_tx: Sender<()>,
    msg_tx: Sender<String>,
    echo: bool,
    runtime: Arc<dyn Runtime>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for PeerHandler {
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

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let msg_tx = self.msg_tx.clone();
        let echo = self.echo;
        self.runtime.spawn(Box::pin(async move {
            while let Some(event) = dc.poll().await {
                match event {
                    DataChannelEvent::OnMessage(msg) => {
                        let data = String::from_utf8(msg.data.to_vec()).unwrap_or_default();
                        msg_tx.try_send(data).ok();
                        if echo && let Err(e) = dc.send_text(ECHO_MESSAGE).await {
                            log::error!("failed to echo: {e}");
                        }
                    }
                    DataChannelEvent::OnClose => break,
                    _ => {}
                }
            }
        }));
    }
}

struct TestPeer {
    pc: Arc<dyn PeerConnection>,
    connected_rx: webrtc::runtime::Receiver<()>,
    gather_rx: webrtc::runtime::Receiver<()>,
    msg_rx: webrtc::runtime::Receiver<String>,
    dc_open_rx: webrtc::runtime::Receiver<()>,
    dc: Option<Arc<dyn DataChannel>>,
}

/// Build an ICE-TCP-only peer with a shared or dedicated listener.
/// Both configurations can dial a remote passive candidate.
async fn build_peer(
    mux: Option<&Arc<TcpMuxDefault>>,
    echo: bool,
    create_dc: bool,
) -> Result<TestPeer> {
    build_peer_with(mux, None, &[NetworkType::Tcp4], echo, create_dc).await
}

/// [`build_peer`] with a choice of muxes and network types. Without a mux for a transport the
/// peer binds a per-connection one on loopback.
async fn build_peer_with(
    tcp_mux: Option<&Arc<TcpMuxDefault>>,
    udp_mux: Option<&Arc<UdpMuxDefault>>,
    network_types: &[NetworkType],
    echo: bool,
    create_dc: bool,
) -> Result<TestPeer> {
    build_peer_with_rebind(tcp_mux, udp_mux, network_types, echo, create_dc, false).await
}

async fn build_peer_with_rebind(
    tcp_mux: Option<&Arc<TcpMuxDefault>>,
    udp_mux: Option<&Arc<UdpMuxDefault>>,
    network_types: &[NetworkType],
    echo: bool,
    create_dc: bool,
    rebind: bool,
) -> Result<TestPeer> {
    let runtime = runtime();
    let (gather_complete_tx, gather_rx) = channel::<()>(1);
    let (connected_tx, connected_rx) = channel::<()>(1);
    let (msg_tx, msg_rx) = channel::<String>(8);
    let (dc_open_tx, dc_open_rx) = channel::<()>(1);

    let builder = PeerConnectionBuilder::<String>::new()
        .with_handler(Arc::new(PeerHandler {
            gather_complete_tx,
            connected_tx,
            msg_tx: msg_tx.clone(),
            echo,
            runtime: runtime.clone(),
        }))
        .with_runtime(runtime.clone())
        .with_setting_engine(
            SettingEngineBuilder::new()
                .with_network_types(network_types.to_vec())
                .with_discard_local_candidates_during_ice_restart(rebind)
                .build(),
        );
    let builder = match tcp_mux {
        Some(mux) => builder.with_tcp_mux(mux.clone()),
        None => builder.with_tcp_addrs(vec!["127.0.0.1:0".to_string()]),
    };
    let builder = match udp_mux {
        Some(mux) => builder.with_udp_mux(mux.clone()),
        None => builder.with_udp_addrs(vec!["127.0.0.1:0".to_string()]),
    };
    let pc = builder.build().await?;
    let pc: Arc<dyn PeerConnection> = Arc::new(pc);

    let dc = if create_dc {
        let dc = pc.create_data_channel("test-channel", None).await?;
        {
            let dc = dc.clone();
            runtime.spawn(Box::pin(async move {
                while let Some(event) = dc.poll().await {
                    match event {
                        DataChannelEvent::OnOpen => {
                            dc_open_tx.try_send(()).ok();
                        }
                        DataChannelEvent::OnMessage(msg) => {
                            let data = String::from_utf8(msg.data.to_vec()).unwrap_or_default();
                            msg_tx.try_send(data).ok();
                        }
                        _ => {}
                    }
                }
            }));
        }
        Some(dc)
    } else {
        None
    };

    Ok(TestPeer {
        pc,
        connected_rx,
        gather_rx,
        msg_rx,
        dc_open_rx,
        dc,
    })
}

/// Offer/answer between a muxed server and its client, then a data-channel round-trip.
async fn exercise_pair(server: &mut TestPeer, client: &mut TestPeer, mux_port: u16) -> Result<()> {
    let offer = client.pc.create_offer(None).await?;
    client.pc.set_local_description(offer).await?;
    timeout(Duration::from_secs(5), client.gather_rx.recv()).await?;
    let offer_sdp = client
        .pc
        .local_description()
        .await
        .expect("client local description");

    server.pc.set_remote_description(offer_sdp).await?;
    let answer = server.pc.create_answer(None).await?;
    server.pc.set_local_description(answer).await?;
    timeout(Duration::from_secs(5), server.gather_rx.recv()).await?;
    let answer_sdp = server
        .pc
        .local_description()
        .await
        .expect("server local description");

    // The muxed side advertises the one shared TCP port for its passive host candidate.
    assert!(
        answer_sdp
            .sdp
            .contains(&format!(" 127.0.0.1 {mux_port} typ host tcptype passive")),
        "server SDP should advertise the mux port as a passive TCP candidate:\n{}",
        answer_sdp.sdp
    );

    // The client dials the passive candidate straight from the answer's SDP.
    client.pc.set_remote_description(answer_sdp).await?;

    timeout(Duration::from_secs(15), client.connected_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("client did not connect"))?;
    timeout(Duration::from_secs(5), server.connected_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("server did not connect"))?;

    timeout(Duration::from_secs(10), client.dc_open_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("data channel did not open"))?;

    client
        .dc
        .as_ref()
        .expect("client data channel")
        .send_text(TEST_MESSAGE)
        .await?;

    let received = timeout(Duration::from_secs(10), server.msg_rx.recv())
        .await?
        .expect("server message");
    assert_eq!(received, TEST_MESSAGE);

    let echo = timeout(Duration::from_secs(10), client.msg_rx.recv())
        .await?
        .expect("client echo");
    assert_eq!(echo, ECHO_MESSAGE);

    Ok(())
}

/// The headline case: two connections share one fixed-port listener and each serves its own
/// client over ICE-TCP.
#[test]
fn test_tcp_mux_two_connections_share_one_fixed_port() {
    block_on(async {
        env_logger::builder()
            .filter_level(log::LevelFilter::Info)
            .is_test(true)
            .try_init()
            .ok();

        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mux = TcpMuxDefault::new(runtime(), listener)?;
        let mux_port = mux.local_addr()?.port();
        log::info!("TCP mux listening on port {mux_port}");

        // Two server-side connections on the one listener; per-connection binds of the same
        // port would fail the second one with EADDRINUSE.
        let mut server_a = build_peer(Some(&mux), true, false).await?;
        let mut server_b = build_peer(Some(&mux), true, false).await?;
        let mut client_a = build_peer(None, false, true).await?;
        let mut client_b = build_peer(None, false, true).await?;

        exercise_pair(&mut server_a, &mut client_a, mux_port).await?;
        log::info!("pair A connected and exchanged messages");
        exercise_pair(&mut server_b, &mut client_b, mux_port).await?;
        log::info!("pair B connected and exchanged messages");

        // Both pairs are live at once: pair A still answers after pair B connected.
        client_a
            .dc
            .as_ref()
            .expect("client a data channel")
            .send_text(TEST_MESSAGE)
            .await?;
        let received = timeout(Duration::from_secs(10), server_a.msg_rx.recv())
            .await?
            .expect("server a still receives");
        assert_eq!(received, TEST_MESSAGE);

        sleep(Duration::from_millis(100)).await;
        server_a.pc.close().await?;
        server_b.pc.close().await?;
        client_a.pc.close().await?;
        client_b.pc.close().await?;
        mux.close();

        Ok::<(), anyhow::Error>(())
    })
    .unwrap();
}

/// `with_tcp_addrs` and `with_tcp_mux` are mutually exclusive: the mux owns the listener, so
/// there is nothing left for a per-connection bind. `build` must say so.
#[test]
fn test_tcp_mux_conflicts_with_tcp_addrs() {
    block_on(async {
        struct NoopHandler;
        #[async_trait::async_trait]
        impl PeerConnectionEventHandler for NoopHandler {}

        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mux = TcpMuxDefault::new(runtime(), listener)?;

        let result = PeerConnectionBuilder::new()
            .with_handler(Arc::new(NoopHandler))
            .with_runtime(runtime())
            .with_tcp_addrs(vec!["127.0.0.1:0".to_string()])
            .with_tcp_mux(mux.clone())
            .build()
            .await;

        assert!(result.is_err(), "tcp_addrs + tcp_mux must fail to build");
        mux.close();
        Ok::<(), anyhow::Error>(())
    })
    .unwrap();
}

/// Application-pinned ICE credentials are honoured on a TCP mux, but they must be unique per
/// connection: a second registration under the same ufrag fails `build`, and closing the
/// first connection frees the ufrag for reuse.
#[test]
fn test_tcp_mux_pinned_credentials_are_unique_and_freed_on_close() {
    block_on(async {
        struct NoopHandler;
        #[async_trait::async_trait]
        impl PeerConnectionEventHandler for NoopHandler {}

        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mux = TcpMuxDefault::new(runtime(), listener)?;

        let pinned_engine = || {
            SettingEngineBuilder::new()
                .with_ice_credentials(
                    "pinnedufrag".to_owned(),
                    "pinned-password-32bytes-padded".to_owned(),
                )
                .build()
        };

        let build = |mux: Arc<TcpMuxDefault>| {
            let engine = pinned_engine();
            async move {
                PeerConnectionBuilder::<String>::new()
                    .with_handler(Arc::new(NoopHandler))
                    .with_runtime(runtime())
                    .with_setting_engine(engine)
                    .with_tcp_mux(mux)
                    .build()
                    .await
            }
        };

        let first = match build(mux.clone()).await {
            Ok(pc) => pc,
            Err(e) => panic!("first registration should succeed: {e}"),
        };

        let second = build(mux.clone()).await;
        assert!(
            second.is_err(),
            "the same pinned ufrag twice must be refused"
        );

        first.close().await?;

        let third = match build(mux.clone()).await {
            Ok(pc) => pc,
            Err(e) => panic!("closing the first connection frees its ufrag: {e}"),
        };
        third.close().await?;
        mux.close();

        Ok::<(), anyhow::Error>(())
    })
    .unwrap();
}

fn ice_ufrag(sdp: &str) -> String {
    sdp.lines()
        .find_map(|line| line.strip_prefix("a=ice-ufrag:"))
        .expect("an ice-ufrag line")
        .to_owned()
}

/// The client restarts ICE: the muxed server answers with rotated credentials, which its mux
/// must route, and the data channel keeps working.
async fn restart_and_exchange(server: &mut TestPeer, client: &mut TestPeer) -> Result<()> {
    restart_with_check(server, client, || {}).await
}

async fn restart_with_check(
    server: &mut TestPeer,
    client: &mut TestPeer,
    before_answer: impl FnOnce(),
) -> Result<()> {
    let before = ice_ufrag(&server.pc.local_description().await.expect("answer").sdp);
    let offer = client
        .pc
        .create_offer(Some(RTCOfferOptions::default().with_ice_restart(true)))
        .await?;
    client.pc.set_local_description(offer).await?;
    timeout(Duration::from_secs(5), client.gather_rx.recv()).await?;
    let offer = client.pc.local_description().await.expect("restart offer");

    server.pc.set_remote_description(offer).await?;
    let answer = server.pc.create_answer(None).await?;
    server.pc.set_local_description(answer).await?;
    timeout(Duration::from_secs(5), server.gather_rx.recv()).await?;
    let answer = server.pc.local_description().await.expect("restart answer");
    assert_ne!(
        ice_ufrag(&answer.sdp),
        before,
        "an ICE restart rotates the server's ufrag (RFC 8445 §9)"
    );
    before_answer();
    client.pc.set_remote_description(answer).await?;

    client
        .dc
        .as_ref()
        .expect("client data channel")
        .send_text(TEST_MESSAGE)
        .await?;
    let received = timeout(Duration::from_secs(10), server.msg_rx.recv())
        .await?
        .expect("server message after the restart");
    assert_eq!(received, TEST_MESSAGE);
    Ok(())
}

/// An ICE restart on a TCP-muxed connection: the rotated ufrag is registered on the mux and
/// the connection keeps carrying data.
#[test]
fn test_tcp_mux_ice_restart() {
    block_on(async {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mux = TcpMuxDefault::new(runtime(), listener)?;
        let mux_port = mux.local_addr()?.port();

        let mut server = build_peer(Some(&mux), true, false).await?;
        let mut client = build_peer(None, false, true).await?;
        exercise_pair(&mut server, &mut client, mux_port).await?;
        restart_and_exchange(&mut server, &mut client).await?;

        server.pc.close().await?;
        client.pc.close().await?;
        mux.close();
        Ok::<(), anyhow::Error>(())
    })
    .unwrap();
}

/// One connection on both muxes: the credential pair is registered on each, so a TCP-only
/// client reaches it through the TCP mux and a UDP-only client through the UDP mux, including
/// after an ICE restart rotates the pair on both.
#[test]
fn test_one_connection_on_both_muxes() {
    block_on(async {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let tcp_mux = TcpMuxDefault::new(runtime(), listener)?;
        let tcp_port = tcp_mux.local_addr()?.port();
        let crypto_provider = webrtc::peer_connection::crypto::default_provider()
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        let udp_mux = UdpMuxDefault::new(
            runtime(),
            std::net::UdpSocket::bind("127.0.0.1:0")?,
            crypto_provider,
        )?;
        let both = [NetworkType::Tcp4, NetworkType::Udp4];

        for client_network in [NetworkType::Tcp4, NetworkType::Udp4] {
            let mut server =
                build_peer_with(Some(&tcp_mux), Some(&udp_mux), &both, true, false).await?;
            let mut client = build_peer_with(None, None, &[client_network], false, true).await?;
            exercise_pair(&mut server, &mut client, tcp_port).await?;
            if client_network == NetworkType::Udp4 {
                // The UDP session must survive the shared TCP listener going away.
                tcp_mux.close();
            }
            restart_and_exchange(&mut server, &mut client).await?;
            server.pc.close().await?;
            client.pc.close().await?;
        }

        tcp_mux.close();
        udp_mux.close();
        Ok::<(), anyhow::Error>(())
    })
    .unwrap();
}

#[test]
fn closing_tcp_mux_before_gathering_keeps_only_udp_candidates() {
    block_on(async {
        for pinned in [true, false] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let mux = TcpMuxDefault::new(runtime(), listener)?;
            let (gather_complete_tx, mut gathered) = channel(1);
            let mut engine = SettingEngineBuilder::new()
                .with_network_types(vec![NetworkType::Tcp4, NetworkType::Udp4]);
            if pinned {
                engine = engine.with_ice_credentials(
                    "pinnedufrag".to_owned(),
                    "pinned-password-32bytes-padded".to_owned(),
                );
            }
            let pc = PeerConnectionBuilder::<String>::new()
                .with_runtime(runtime())
                .with_handler(Arc::new(PeerHandler {
                    gather_complete_tx,
                    connected_tx: channel(1).0,
                    msg_tx: channel(1).0,
                    echo: false,
                    runtime: runtime(),
                }))
                .with_setting_engine(engine.build())
                .with_tcp_mux(mux.clone())
                .with_udp_addrs(vec!["127.0.0.1:0".to_owned()])
                .build()
                .await?;
            let _dc = pc.create_data_channel("test", None).await?;
            mux.close();
            let offer = pc.create_offer(None).await?;
            pc.set_local_description(offer).await?;
            timeout(Duration::from_secs(5), gathered.recv())
                .await?
                .expect("UDP gathering");
            let sdp = pc.local_description().await.unwrap().sdp;
            assert!(
                !sdp.contains(" tcptype passive"),
                "advertised a closed listener"
            );
            assert!(sdp.contains(" udp "), "lost UDP after TCP mux closure");
            pc.close().await?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .unwrap();
}

#[test]
fn closing_the_only_tcp_mux_stops_the_driver() {
    block_on(async {
        struct Handler;
        #[async_trait::async_trait]
        impl PeerConnectionEventHandler for Handler {}
        let mux = TcpMuxDefault::new(runtime(), std::net::TcpListener::bind("127.0.0.1:0")?)?;
        let pc = PeerConnectionBuilder::<String>::new()
            .with_runtime(runtime())
            .with_handler(Arc::new(Handler))
            .with_tcp_mux(mux.clone())
            .build()
            .await?;
        let dc = pc.create_data_channel("test", None).await?;
        mux.close();
        timeout(Duration::from_secs(3), async {
            while dc.poll().await.is_some() {}
        })
        .await?;
        pc.close().await?;
        Ok::<(), anyhow::Error>(())
    })
    .unwrap();
}

#[test]
fn restart_preserves_the_selected_stream_while_rebinding() {
    use std::io;
    use std::net::SocketAddr;
    use std::sync::{Mutex, Weak};
    use webrtc::runtime::{AsyncTcpListener, AsyncTcpStream};

    #[derive(Debug)]
    struct RecordingListener {
        inner: Arc<dyn AsyncTcpListener>,
        accepted: Mutex<Vec<Weak<dyn AsyncTcpStream>>>,
    }
    impl AsyncTcpListener for RecordingListener {
        fn accept(
            &self,
        ) -> futures::future::BoxFuture<'_, io::Result<(Arc<dyn AsyncTcpStream>, SocketAddr)>>
        {
            Box::pin(async {
                let (stream, addr) = self.inner.accept().await?;
                self.accepted.lock().unwrap().push(Arc::downgrade(&stream));
                Ok((stream, addr))
            })
        }
        fn local_addr(&self) -> io::Result<SocketAddr> {
            self.inner.local_addr()
        }
    }

    block_on(async {
        let listener = Arc::new(RecordingListener {
            inner: runtime().wrap_tcp_listener(std::net::TcpListener::bind("127.0.0.1:0")?)?,
            accepted: Mutex::new(Vec::new()),
        });
        let mux = TcpMuxDefault::from_listener(runtime(), listener.clone())?;
        let mut server =
            build_peer_with_rebind(Some(&mux), None, &[NetworkType::Tcp4], true, false, true)
                .await?;
        let mut client = build_peer(None, false, true).await?;
        exercise_pair(&mut server, &mut client, mux.local_addr()?.port()).await?;
        let original = {
            let streams = listener.accepted.lock().unwrap();
            assert_eq!(streams.len(), 1);
            streams[0].clone()
        };
        restart_with_check(&mut server, &mut client, || {
            // The client has not yet received the answer.
            assert!(
                original.upgrade().is_some(),
                "rebind dropped the selected TCP stream"
            );
        })
        .await?;
        server.pc.close().await?;
        client.pc.close().await?;
        mux.close();
        Ok::<(), anyhow::Error>(())
    })
    .unwrap();
}

/// With no per-peer listener on either side, at least one muxed peer must dial.
#[test]
fn both_peers_mux_tcp_only() {
    block_on(async {
        let server_mux =
            TcpMuxDefault::new(runtime(), std::net::TcpListener::bind("127.0.0.1:0")?)?;
        let client_mux =
            TcpMuxDefault::new(runtime(), std::net::TcpListener::bind("127.0.0.1:0")?)?;
        let mut server = build_peer(Some(&server_mux), true, false).await?;
        let mut client = build_peer(Some(&client_mux), false, true).await?;
        exercise_pair(&mut server, &mut client, server_mux.local_addr()?.port()).await?;
        server.pc.close().await?;
        client.pc.close().await?;
        Ok::<(), anyhow::Error>(())
    })
    .unwrap();
}

#[test]
fn test_tcp_mux_honors_interface_filter() {
    block_on(async {
        struct NoopHandler;
        #[async_trait::async_trait]
        impl PeerConnectionEventHandler for NoopHandler {}

        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mux = TcpMuxDefault::new(runtime(), listener)?;

        let result = PeerConnectionBuilder::<String>::new()
            .with_handler(Arc::new(NoopHandler))
            .with_runtime(runtime())
            .with_setting_engine(
                rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder::new()
                    .with_interface_filter(|_| false)
                    .build(),
            )
            .with_tcp_mux(mux.clone())
            .build()
            .await;

        assert!(
            result.is_err(),
            "excluded mux must not count as a transport"
        );
        mux.close();
        Ok::<(), anyhow::Error>(())
    })
    .unwrap();
}
