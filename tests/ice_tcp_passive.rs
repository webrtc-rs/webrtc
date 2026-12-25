//! Which of the remote's passive ICE-TCP candidates are dialed, and when (webrtc#920), also by a
//! peer without a TCP listener (webrtc#1038).
//!
//! The candidates under test point at a plain TCP listener that counts what it accepts, spliced
//! into the SDP of an otherwise ordinary peer.

use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use rtc::ice::network_type::NetworkType;
use rtc::peer_connection::configuration::media_engine::MediaEngine;
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::transport::RTCIceCandidateInit;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfiguration,
    RTCConfigurationBuilder, RTCIceGatheringState, RTCIceServer, RTCIceTransportPolicy,
    RTCPeerConnectionState, RTCSessionDescription,
};
use webrtc::runtime::{Receiver, Sender, channel};

mod common;
use common::{block_on, runtime, sleep, timeout};

/// Long enough for a loopback dial to have been made, if it was going to be.
const SETTLE: Duration = Duration::from_millis(300);

struct Handler {
    gathered: Sender<()>,
    connected: Sender<()>,
    data_channels: Sender<Arc<dyn DataChannel>>,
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

    async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
        let _ = self.data_channels.try_send(data_channel);
    }
}

struct Peer {
    pc: Arc<dyn PeerConnection>,
    gathered: Receiver<()>,
    connected: Receiver<()>,
    data_channels: Receiver<Arc<dyn DataChannel>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Udp,
    Tcp,
}

fn configuration(policy: RTCIceTransportPolicy) -> RTCConfiguration {
    // A relay-only connection must have a TURN server. Nothing answers at this one.
    let ice_servers = match policy {
        RTCIceTransportPolicy::Relay => vec![
            RTCIceServer::default()
                .with_urls(vec!["turn:127.0.0.1:9?transport=udp".to_owned()])
                .with_username("user".to_owned())
                .with_credential("password".to_owned()),
        ],
        _ => vec![],
    };
    RTCConfigurationBuilder::new()
        .with_ice_transport_policy(policy)
        .with_ice_servers(ice_servers)
        .build()
}

async fn build(
    transport: Transport,
    settings: SettingEngineBuilder,
    policy: RTCIceTransportPolicy,
    handler: Arc<dyn PeerConnectionEventHandler>,
) -> Arc<dyn PeerConnection> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
    let builder = PeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .with_setting_engine(settings.build())
        .with_configuration(configuration(policy))
        .with_handler(handler)
        .with_runtime(runtime());
    let (udp, tcp): (Vec<&str>, Vec<&str>) = match transport {
        Transport::Udp => (vec!["127.0.0.1:0"], vec![]),
        Transport::Tcp => (vec![], vec!["127.0.0.1:0"]),
    };
    Arc::new(
        builder
            .with_udp_addrs(udp)
            .with_tcp_addrs(tcp)
            .build()
            .await
            .unwrap(),
    )
}

async fn peer(transport: Transport, rebind_on_restart: bool) -> Peer {
    let settings = SettingEngineBuilder::new()
        .with_discard_local_candidates_during_ice_restart(rebind_on_restart);
    peer_with(transport, settings, RTCIceTransportPolicy::All).await
}

async fn peer_with(
    transport: Transport,
    settings: SettingEngineBuilder,
    policy: RTCIceTransportPolicy,
) -> Peer {
    let (gathered_tx, gathered) = channel(8);
    let (connected_tx, connected) = channel(8);
    let (data_channels_tx, data_channels) = channel(8);
    let handler = Arc::new(Handler {
        gathered: gathered_tx,
        connected: connected_tx,
        data_channels: data_channels_tx,
    });
    Peer {
        pc: build(transport, settings, policy, handler).await,
        gathered,
        connected,
        data_channels,
    }
}

/// Accepts connections, and keeps or closes them.
fn server(listener: TcpListener, keep: bool) -> Arc<AtomicUsize> {
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    std::thread::spawn(move || {
        let mut streams = vec![];
        while let Ok((stream, _)) = listener.accept() {
            if keep {
                streams.push(stream);
            }
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    accepted
}

fn passive_candidate(addr: SocketAddr) -> String {
    format!(
        "candidate:3 1 tcp 1671430143 {} {} typ host tcptype passive",
        addr.ip(),
        addr.port()
    )
}

fn attribute(addr: SocketAddr) -> String {
    format!("a={}\r\n", passive_candidate(addr))
}

/// Full-SDP offer and answer, with `extra` in the offer, and `answer` applied to the answer.
async fn negotiate(
    offerer: &mut Peer,
    answerer: &mut Peer,
    extra: &str,
    answer: impl Fn(String) -> String,
) {
    let offer = offerer.pc.create_offer(None).await.unwrap();
    offerer.pc.set_local_description(offer).await.unwrap();
    let _ = timeout(SETTLE, offerer.gathered.recv()).await;
    let offer = offerer.pc.local_description().await.unwrap().sdp + extra;
    answerer
        .pc
        .set_remote_description(RTCSessionDescription::offer(offer).unwrap())
        .await
        .unwrap();
    sleep(SETTLE).await;
    let local = answerer.pc.create_answer(None).await.unwrap();
    answerer.pc.set_local_description(local).await.unwrap();
    let _ = timeout(SETTLE, answerer.gathered.recv()).await;
    let sdp = answer(answerer.pc.local_description().await.unwrap().sdp);
    offerer
        .pc
        .set_remote_description(RTCSessionDescription::answer(sdp).unwrap())
        .await
        .unwrap();
    sleep(SETTLE).await;
}

/// An offerer over UDP, and the answerer whose dials are being counted.
async fn pair(answerer: Transport) -> (Peer, Peer) {
    let offerer = peer(Transport::Udp, false).await;
    let _ = offerer.pc.create_data_channel("x", None).await.unwrap();
    (offerer, peer(answerer, false).await)
}

async fn trickle(peer: &Peer, addr: SocketAddr) {
    peer.pc
        .add_ice_candidate(
            RTCIceCandidateInit::default()
                .with_candidate(passive_candidate(addr))
                .with_sdp_mid("0".to_owned()),
        )
        .await
        .unwrap();
    sleep(SETTLE).await;
}

#[test]
fn a_connected_address_is_not_dialed_again() {
    block_on(async {
        let (mut offerer, mut answerer) = pair(Transport::Tcp).await;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = server(listener, true);

        for _ in 0..3 {
            negotiate(&mut offerer, &mut answerer, &attribute(addr), |a| a).await;
        }
        trickle(&answerer, addr).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        offerer.pc.close().await.unwrap();
        answerer.pc.close().await.unwrap();
    });
}

#[test]
fn an_address_is_dialed_again_once_its_stream_has_closed() {
    block_on(async {
        let (mut offerer, mut answerer) = pair(Transport::Tcp).await;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = server(listener, false);

        negotiate(&mut offerer, &mut answerer, &attribute(addr), |a| a).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        negotiate(&mut offerer, &mut answerer, &attribute(addr), |a| a).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        trickle(&answerer, addr).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 3);

        offerer.pc.close().await.unwrap();
        answerer.pc.close().await.unwrap();
    });
}

#[test]
fn an_address_is_dialed_again_after_the_dial_failed() {
    block_on(async {
        let (mut offerer, mut answerer) = pair(Transport::Tcp).await;
        // A port nothing is listening on yet.
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        negotiate(&mut offerer, &mut answerer, &attribute(addr), |a| a).await;

        let accepted = server(TcpListener::bind(addr).unwrap(), true);
        trickle(&answerer, addr).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        offerer.pc.close().await.unwrap();
        answerer.pc.close().await.unwrap();
    });
}

/// How often an answerer without a TCP listener dials a passive candidate, and its answer.
async fn dials_without_a_listener(
    settings: SettingEngineBuilder,
    policy: RTCIceTransportPolicy,
) -> (usize, String) {
    let mut offerer = peer(Transport::Udp, false).await;
    let _ = offerer.pc.create_data_channel("x", None).await.unwrap();
    let mut answerer = peer_with(Transport::Udp, settings, policy).await;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = server(listener, true);

    negotiate(&mut offerer, &mut answerer, &attribute(addr), |a| a).await;
    trickle(&answerer, addr).await;
    let answer = answerer.pc.local_description().await.unwrap().sdp;

    offerer.pc.close().await.unwrap();
    answerer.pc.close().await.unwrap();
    (accepted.load(Ordering::SeqCst), answer)
}

/// An active candidate needs no listener: nobody connects to it (RFC 6544 section 4.1).
#[test]
fn a_peer_without_a_tcp_listener_dials_too() {
    block_on(async {
        let (dials, answer) =
            dials_without_a_listener(SettingEngineBuilder::new(), RTCIceTransportPolicy::All).await;
        assert_eq!(dials, 1);
        assert!(answer.contains(" 127.0.0.1 9 typ host tcptype active"));
        assert!(!answer.contains("tcptype passive"));
    });
}

#[test]
fn a_peer_that_may_not_use_active_tcp_dials_nothing() {
    block_on(async {
        for (settings, policy) in [
            (
                SettingEngineBuilder::new()
                    .with_network_types(vec![NetworkType::Udp4, NetworkType::Tcp6]),
                RTCIceTransportPolicy::All,
            ),
            (
                SettingEngineBuilder::new().with_lite(true),
                RTCIceTransportPolicy::All,
            ),
            (SettingEngineBuilder::new(), RTCIceTransportPolicy::Relay),
        ] {
            let (dials, answer) = dials_without_a_listener(settings, policy).await;
            assert_eq!(dials, 0);
            assert!(!answer.contains("tcptype"));
        }
    });
}

/// A switch to relay-only counts from the next gathering, which is before anything is dialed for the
/// new ICE session, on either side of it.
#[test]
fn a_restart_after_a_switch_to_relay_only_dials_nothing() {
    block_on(async {
        for remote_restarts in [false, true] {
            let mut remote = peer(Transport::Udp, true).await;
            let _ = remote.pc.create_data_channel("x", None).await.unwrap();
            let mut local = peer(Transport::Udp, true).await;
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            // The streams are closed, so that a permitted address would be dialed again.
            let accepted = server(listener, false);
            negotiate(&mut remote, &mut local, &attribute(addr), |a| a).await;
            assert_eq!(accepted.load(Ordering::SeqCst), 1);

            local
                .pc
                .set_configuration(configuration(RTCIceTransportPolicy::Relay))
                .await
                .unwrap();
            if remote_restarts {
                remote.pc.restart_ice().await.unwrap();
                negotiate(&mut remote, &mut local, &attribute(addr), |a| a).await;
            } else {
                local.pc.restart_ice().await.unwrap();
                negotiate(&mut local, &mut remote, "", |a| a + &attribute(addr)).await;
            }
            trickle(&local, addr).await;
            assert_eq!(
                accepted.load(Ordering::SeqCst),
                1,
                "remote restarts: {remote_restarts}"
            );

            remote.pc.close().await.unwrap();
            local.pc.close().await.unwrap();
        }
    });
}

/// The offer went out before the switch, so its answer still belongs to the old policy.
#[test]
fn a_switch_to_relay_only_does_not_break_the_offer_before_it() {
    block_on(async {
        let mut local = peer(Transport::Udp, false).await;
        let _ = local.pc.create_data_channel("x", None).await.unwrap();
        let remote = peer(Transport::Udp, false).await;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = server(listener, true);

        let offer = local.pc.create_offer(None).await.unwrap();
        local.pc.set_local_description(offer).await.unwrap();
        let _ = timeout(SETTLE, local.gathered.recv()).await;
        let offer = local.pc.local_description().await.unwrap();
        local
            .pc
            .set_configuration(configuration(RTCIceTransportPolicy::Relay))
            .await
            .unwrap();
        remote.pc.set_remote_description(offer).await.unwrap();
        let answer = remote.pc.create_answer(None).await.unwrap();
        let answer = RTCSessionDescription::answer(answer.sdp + &attribute(addr)).unwrap();
        local.pc.set_remote_description(answer).await.unwrap();
        sleep(SETTLE).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        local.pc.close().await.unwrap();
        remote.pc.close().await.unwrap();
    });
}

/// Sends a message, and waits for the other side to receive it.
async fn message_arrives(from: &Arc<dyn DataChannel>, to: &Arc<dyn DataChannel>) {
    from.send_text("hello").await.unwrap();
    timeout(Duration::from_secs(15), async {
        loop {
            match to.poll().await {
                Some(DataChannelEvent::OnMessage(_)) => break,
                Some(_) => {}
                None => panic!("the data channel ended"),
            }
        }
    })
    .await
    .expect("the message must arrive");
}

/// UDP is blocked, and only one side can be connected to, as with a client of a public server
/// (webrtc#1038). The connection survives an ICE restart that replaces the sockets.
#[test]
fn a_peer_without_a_tcp_listener_connects_over_tcp() {
    block_on(async {
        let settings = SettingEngineBuilder::new()
            .with_network_types(vec![NetworkType::Tcp4])
            .with_discard_local_candidates_during_ice_restart(true);
        let mut client = peer_with(Transport::Udp, settings, RTCIceTransportPolicy::All).await;
        let mut server = peer(Transport::Tcp, true).await;
        let sending = client.pc.create_data_channel("x", None).await.unwrap();

        negotiate(&mut client, &mut server, "", |a| a).await;
        let offer = client.pc.local_description().await.unwrap().sdp;
        assert!(offer.contains("tcptype active"));
        assert!(!offer.contains("tcptype passive") && !offer.contains(" udp "));
        timeout(Duration::from_secs(10), client.connected.recv())
            .await
            .expect("connected");
        let receiving = timeout(Duration::from_secs(10), server.data_channels.recv())
            .await
            .expect("data channel")
            .unwrap();
        message_arrives(&sending, &receiving).await;

        client.pc.restart_ice().await.unwrap();
        negotiate(&mut client, &mut server, "", |a| a).await;
        message_arrives(&sending, &receiving).await;

        client.pc.close().await.unwrap();
        server.pc.close().await.unwrap();
    });
}

/// Applies the answer from a handler, as a WHIP client may. The driver runs handlers, so nothing
/// drains its event channel meanwhile.
struct AnswerInHandler {
    pc: OnceLock<(Weak<dyn PeerConnection>, String)>,
    applied: Sender<bool>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for AnswerInHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete
            && let Some((pc, sdp)) = self.pc.get()
            && let Some(pc) = pc.upgrade()
        {
            let answer = RTCSessionDescription::answer(sdp.clone()).unwrap();
            let applied = pc.set_remote_description(answer).await.is_ok();
            let _ = self.applied.try_send(applied);
        }
    }
}

#[test]
fn a_description_with_many_candidates_does_not_hang_a_handler() {
    block_on(async {
        let (applied_tx, mut applied) = channel(1);
        let handler = Arc::new(AnswerInHandler {
            pc: OnceLock::new(),
            applied: applied_tx,
        });
        let offerer = build(
            Transport::Tcp,
            SettingEngineBuilder::new(),
            RTCIceTransportPolicy::All,
            handler.clone(),
        )
        .await;
        let _ = offerer.create_data_channel("x", None).await.unwrap();
        let answerer = peer(Transport::Udp, false).await;

        let offer = offerer.create_offer(None).await.unwrap();
        answerer
            .pc
            .set_remote_description(offer.clone())
            .await
            .unwrap();
        let mut sdp = answerer.pc.create_answer(None).await.unwrap().sdp;
        for port in 1..=600 {
            sdp += &attribute(SocketAddr::from(([127, 0, 0, 1], port)));
        }
        assert!(handler.pc.set((Arc::downgrade(&offerer), sdp)).is_ok());
        offerer.set_local_description(offer).await.unwrap();

        let applied = timeout(Duration::from_secs(5), applied.recv())
            .await
            .expect("set_remote_description must return");
        assert_eq!(applied, Some(true));
    });
}

/// The offer that restarts ICE reaches an answerer before its transports are rebound, which is
/// when it answers. An answerer that cannot itself be dialed depends on the dial surviving that.
#[test]
fn a_restarted_offer_is_dialed_after_the_answerer_rebinds() {
    block_on(async {
        let mut offerer = peer(Transport::Tcp, true).await;
        let mut answerer = peer(Transport::Tcp, true).await;
        let data_channel = offerer.pc.create_data_channel("x", None).await.unwrap();
        let undialable = |sdp: String| {
            sdp.split("\r\n")
                .filter(|line| !line.contains("tcptype passive"))
                .collect::<Vec<_>>()
                .join("\r\n")
        };

        negotiate(&mut offerer, &mut answerer, "", undialable).await;
        timeout(Duration::from_secs(10), offerer.connected.recv())
            .await
            .expect("connected");
        let received = timeout(Duration::from_secs(10), answerer.data_channels.recv())
            .await
            .expect("data channel")
            .unwrap();
        sleep(SETTLE).await;

        offerer.pc.restart_ice().await.unwrap();
        negotiate(&mut offerer, &mut answerer, "", undialable).await;

        message_arrives(&data_channel, &received).await;

        offerer.pc.close().await.unwrap();
        answerer.pc.close().await.unwrap();
    });
}

/// The remote may offer only so many addresses, until it restarts ICE and they no longer count.
#[test]
fn an_ice_restart_makes_room_for_new_addresses() {
    block_on(async {
        let (mut offerer, mut answerer) = pair(Transport::Tcp).await;
        let many: String = (1..=100)
            .map(|port| attribute(SocketAddr::from(([127, 0, 0, 1], port))))
            .collect();
        negotiate(&mut offerer, &mut answerer, &many, |a| a).await;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = server(listener, true);
        negotiate(&mut offerer, &mut answerer, &attribute(addr), |a| a).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 0, "no room yet");

        offerer.pc.restart_ice().await.unwrap();
        negotiate(&mut offerer, &mut answerer, &attribute(addr), |a| a).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        offerer.pc.close().await.unwrap();
        answerer.pc.close().await.unwrap();
    });
}
