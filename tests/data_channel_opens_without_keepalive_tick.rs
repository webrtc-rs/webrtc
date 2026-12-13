//! Regression test for webrtc#986: DataChannel opens must not wait for the next ICE keep-alive tick.
//!
//! When a handshake completes, `core.poll_event()` dispatches `DTLSHandshakeComplete` (which
//! initiates the SCTP association) and `SCTPHandshakeComplete` (which emits DCEP
//! `DATA_CHANNEL_OPEN`). If `poll_writes()` only runs before `poll_events()` / `poll_reads()`,
//! those newly queued packets stay buffered inside the core until the next timer wakeup — on an
//! idle connected link, the ICE keep-alive interval.
//!
//! With a long keep-alive interval (10 s), a stalled flush waits for whatever wakes the driver
//! next — a retransmission timer, from about 1 s, or a stray packet. A healthy driver opens the
//! channel within a millisecond or two of `Connected`, so the offerer's open is bounded at
//! 500 ms: below the retransmission timers, with wide headroom for a loaded machine.
//!
//! The driver awaits application callbacks, so it must also send what the protocol already
//! queued before running them: the slow-callback variants hold the answerer's
//! `on_data_channel()` for 3 s, and the offerer's channel must still open within that bound,
//! because its `DATA_CHANNEL_ACK` was queued before the callback ran.

use anyhow::Result;
use futures::FutureExt;
use rtc::stun::attributes::{ATTR_NONCE, ATTR_REALM, ATTR_USERNAME};
use rtc::stun::error_code::CODE_UNAUTHORIZED;
use rtc::stun::integrity::MessageIntegrity;
use rtc::stun::message::{
    CLASS_ERROR_RESPONSE, CLASS_INDICATION, CLASS_SUCCESS_RESPONSE, Getter, METHOD_ALLOCATE,
    METHOD_CHANNEL_BIND, METHOD_CREATE_PERMISSION, METHOD_DATA, METHOD_REFRESH, METHOD_SEND,
    Message as StunMessage, MessageType, Setter, TransactionId,
};
use rtc::stun::textattrs::{Nonce, Realm, Username};
use rtc::turn::proto::chandata::ChannelData;
use rtc::turn::proto::channum::ChannelNumber;
use rtc::turn::proto::data::Data;
use rtc::turn::proto::lifetime::Lifetime;
use rtc::turn::proto::peeraddr::PeerAddress;
use rtc::turn::proto::relayaddr::RelayedAddress;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, RTCIceServer, RTCIceTransportPolicy, RTCPeerConnectionState,
    RTCSessionDescription, SettingEngineBuilder,
};
use webrtc::runtime::{Receiver, Runtime, Sender, channel};

mod common;
use common::{block_on, runtime, timeout};

const LONG_KEEP_ALIVE: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const OPEN_TIMEOUT: Duration = Duration::from_secs(2);
/// The bound under test: the offerer's channel opening, counted from `Connected`.
const PROMPT_OPEN: Duration = Duration::from_millis(500);
/// How long the slow-callback variants hold the answerer's `on_data_channel()`.
const SLOW_CALLBACK: Duration = Duration::from_secs(3);
const TURN_USER: &str = "user";
const TURN_PASS: &str = "pass";
const TURN_REALM: &str = "webrtc.rs";

fn sign_turn_response(response: &mut StunMessage, request: &StunMessage) {
    let mut username = Username::new(ATTR_USERNAME, String::new());
    username.get_from(request).expect("authenticated request");
    let provider = rtc::crypto::default_provider().expect("built-in crypto provider");
    MessageIntegrity::new_long_term_integrity_with_provider(
        username.text,
        TURN_REALM.to_owned(),
        TURN_PASS.to_owned(),
        provider.crypto(),
    )
    .expect("derive TURN key")
    .add_to(response)
    .expect("sign TURN response");
}

async fn spawn_mock_turn_relay(runtime: &Arc<dyn Runtime>) -> Result<(SocketAddr, Sender<()>)> {
    let client_std = std::net::UdpSocket::bind("127.0.0.1:0")?;
    client_std.set_nonblocking(true)?;
    let turn_addr = client_std.local_addr()?;
    let client_sock = runtime.wrap_udp_socket(client_std)?;

    let relay_std = std::net::UdpSocket::bind("127.0.0.1:0")?;
    relay_std.set_nonblocking(true)?;
    let relay_addr = relay_std.local_addr()?;
    let relay_sock = runtime.wrap_udp_socket(relay_std)?;

    let (stop_tx, mut stop_rx) = channel::<()>(1);
    runtime.spawn(Box::pin(async move {
        let mut client_buf = vec![0u8; 4096];
        let mut relay_buf = vec![0u8; 4096];
        let mut client_addr: Option<SocketAddr> = None;
        let mut peer_to_chan: HashMap<SocketAddr, ChannelNumber> = HashMap::new();
        let mut chan_to_peer: HashMap<ChannelNumber, SocketAddr> = HashMap::new();

        loop {
            futures::select! {
                _ = stop_rx.recv().fuse() => break,
                res = client_sock.recv_from(&mut client_buf).fuse() => {
                    let Ok((n, from)) = res else { break; };
                    client_addr = Some(from);
                    let pkt = &client_buf[..n];

                    if ChannelData::is_channel_data(pkt) {
                        let mut cd = ChannelData { raw: pkt.to_vec(), ..Default::default() };
                        if cd.decode().is_ok() && let Some(&peer) = chan_to_peer.get(&cd.number) {
                            let _ = relay_sock.send_to(&cd.data, peer).await;
                        }
                        continue;
                    }

                    let mut msg = StunMessage::new();
                    msg.raw = pkt.to_vec();
                    if msg.decode().is_err() {
                        continue;
                    }

                    if msg.typ.method == METHOD_SEND && msg.typ.class == CLASS_INDICATION {
                        let mut peer = PeerAddress::default();
                        let mut data = Data::default();
                        if peer.get_from(&msg).is_ok() && data.get_from(&msg).is_ok() {
                            let _ = relay_sock.send_to(&data.0, SocketAddr::new(peer.ip, peer.port)).await;
                        }
                        continue;
                    }

                    let mut response = StunMessage::new();
                    let ok = match msg.typ.method {
                        METHOD_ALLOCATE if msg.get(ATTR_NONCE).is_err() => {
                            let built = response.build(&[
                                Box::new(msg.transaction_id),
                                Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
                                Box::new(CODE_UNAUTHORIZED),
                                Box::new(Realm::new(ATTR_REALM, TURN_REALM.to_owned())),
                                Box::new(Nonce::new(ATTR_NONCE, "nonce".to_owned())),
                            ]);
                            built.is_ok()
                        }
                        METHOD_ALLOCATE => response.build(&[
                            Box::new(msg.transaction_id),
                            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_SUCCESS_RESPONSE)),
                            Box::new(RelayedAddress { ip: relay_addr.ip(), port: relay_addr.port() }),
                            Box::new(Lifetime(Duration::from_secs(600))),
                        ]).is_ok(),
                        METHOD_CREATE_PERMISSION => response.build(&[
                            Box::new(msg.transaction_id),
                            Box::new(MessageType::new(METHOD_CREATE_PERMISSION, CLASS_SUCCESS_RESPONSE)),
                        ]).is_ok(),
                        METHOD_CHANNEL_BIND => {
                            let mut num = ChannelNumber::default();
                            let mut peer = PeerAddress::default();
                            if num.get_from(&msg).is_ok() && peer.get_from(&msg).is_ok() {
                                let addr = SocketAddr::new(peer.ip, peer.port);
                                chan_to_peer.insert(num, addr);
                                peer_to_chan.insert(addr, num);
                            }
                            response.build(&[
                                Box::new(msg.transaction_id),
                                Box::new(MessageType::new(METHOD_CHANNEL_BIND, CLASS_SUCCESS_RESPONSE)),
                            ]).is_ok()
                        }
                        METHOD_REFRESH => response.build(&[
                            Box::new(msg.transaction_id),
                            Box::new(MessageType::new(METHOD_REFRESH, CLASS_SUCCESS_RESPONSE)),
                            Box::new(Lifetime(Duration::from_secs(600))),
                        ]).is_ok(),
                        _ => false,
                    };

                    if ok {
                        if msg.get(ATTR_USERNAME).is_ok() {
                            sign_turn_response(&mut response, &msg);
                        }
                        let _ = client_sock.send_to(&response.raw, from).await;
                    }
                }
                res = relay_sock.recv_from(&mut relay_buf).fuse() => {
                    let Ok((n, peer)) = res else { break; };
                    let Some(c_addr) = client_addr else { continue; };
                    if let Some(&num) = peer_to_chan.get(&peer) {
                        let mut cd = ChannelData {
                            number: num,
                            data: relay_buf[..n].to_vec(),
                            ..Default::default()
                        };
                        cd.encode();
                        let _ = client_sock.send_to(&cd.raw, c_addr).await;
                    } else {
                        let mut ind = StunMessage::new();
                        if ind.build(&[
                            Box::new(TransactionId::new()),
                            Box::new(MessageType::new(METHOD_DATA, CLASS_INDICATION)),
                            Box::new(PeerAddress { ip: peer.ip(), port: peer.port() }),
                            Box::new(Data(relay_buf[..n].to_vec())),
                        ]).is_ok() {
                            let _ = client_sock.send_to(&ind.raw, c_addr).await;
                        }
                    }
                }
            }
        }
    }));

    Ok((turn_addr, stop_tx))
}

struct TestHandler {
    gather_tx: Sender<()>,
    connected_tx: Sender<()>,
    channel_tx: Option<Sender<Arc<dyn DataChannel>>>,
    runtime: Arc<dyn Runtime>,
    on_data_channel_delay: Option<Duration>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for TestHandler {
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

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        if let Some(tx) = &self.channel_tx {
            let _ = tx.try_send(dc);
        }
        if let Some(delay) = self.on_data_channel_delay {
            self.runtime.sleep(delay).await;
        }
    }
}

async fn build_peer(
    runtime: Arc<dyn Runtime>,
    with_channel_rx: bool,
    turn_addr: Option<SocketAddr>,
    on_data_channel_delay: Option<Duration>,
) -> Result<(
    Box<dyn PeerConnection>,
    Receiver<()>,
    Receiver<()>,
    Option<Receiver<Arc<dyn DataChannel>>>,
)> {
    let (gather_tx, gather_rx) = channel(1);
    let (connected_tx, connected_rx) = channel(1);
    let (channel_tx, channel_rx) = if with_channel_rx {
        let (tx, rx) = channel(1);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let setting_engine = SettingEngineBuilder::new()
        .with_ice_timeouts(None, None, Some(LONG_KEEP_ALIVE))
        .build();

    let mut cfg_builder = RTCConfigurationBuilder::new();
    if let Some(addr) = turn_addr {
        cfg_builder = cfg_builder
            .with_ice_servers(vec![RTCIceServer {
                urls: vec![format!("turn:{addr}?transport=udp")],
                username: TURN_USER.to_owned(),
                credential: TURN_PASS.to_owned(),
            }])
            .with_ice_transport_policy(RTCIceTransportPolicy::Relay);
    }

    let pc = PeerConnectionBuilder::new()
        .with_configuration(cfg_builder.build())
        .with_setting_engine(setting_engine)
        .with_handler(Arc::new(TestHandler {
            gather_tx,
            connected_tx,
            channel_tx,
            runtime: runtime.clone(),
            on_data_channel_delay,
        }))
        .with_runtime(runtime)
        .with_udp_addrs(vec!["127.0.0.1:0".to_owned()])
        .build()
        .await?;

    Ok((Box::new(pc), gather_rx, connected_rx, channel_rx))
}

async fn wait_open(dc: &Arc<dyn DataChannel>, side: &str) -> Result<()> {
    while let Some(event) = dc.poll().await {
        if matches!(event, DataChannelEvent::OnOpen) {
            return Ok(());
        }
    }
    anyhow::bail!("{side} data channel closed before OnOpen")
}

#[test]
fn test_data_channel_opens_promptly_with_long_ice_keepalive() {
    block_on(run_test(false, false)).unwrap();
}

#[test]
fn test_data_channel_opens_promptly_through_turn_with_long_ice_keepalive() {
    block_on(run_test(true, false)).unwrap();
}

#[test]
fn test_data_channel_opens_promptly_with_a_slow_on_data_channel() {
    block_on(run_test(false, true)).unwrap();
}

#[test]
fn test_data_channel_opens_promptly_through_turn_with_a_slow_on_data_channel() {
    block_on(run_test(true, true)).unwrap();
}

async fn run_test(use_turn: bool, slow_callback: bool) -> Result<()> {
    env_logger::builder().is_test(true).try_init().ok();
    let runtime = runtime();
    let (turn_addr, turn_stop) = if use_turn {
        let (addr, stop) = spawn_mock_turn_relay(&runtime).await?;
        (Some(addr), Some(stop))
    } else {
        (None, None)
    };

    // Loopback for both scenarios: a wildcard bind gathers every host interface, which makes
    // the time to `Connected` depend on the machine running the test.
    let (offerer, mut offerer_gathered, mut offerer_connected, _) =
        build_peer(runtime.clone(), false, turn_addr, None).await?;
    let delay = slow_callback.then_some(SLOW_CALLBACK);
    let (answerer, mut answerer_gathered, mut answerer_connected, answerer_channels) =
        build_peer(runtime, true, None, delay).await?;
    let mut answerer_channels = answerer_channels.expect("answerer channel receiver");

    let offerer_dc = offerer.create_data_channel("data", None).await?;

    let offer = offerer.create_offer(None).await?;
    offerer.set_local_description(offer).await?;
    timeout(Duration::from_secs(5), offerer_gathered.recv())
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for offerer ICE gathering"))?;
    let offer_sdp = offerer.local_description().await.unwrap().sdp;

    answerer
        .set_remote_description(RTCSessionDescription::offer(offer_sdp)?)
        .await?;
    let answer = answerer.create_answer(None).await?;
    answerer.set_local_description(answer).await?;
    timeout(Duration::from_secs(5), answerer_gathered.recv())
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for answerer ICE gathering"))?;
    let answer_sdp = answerer.local_description().await.unwrap().sdp;

    offerer
        .set_remote_description(RTCSessionDescription::answer(answer_sdp)?)
        .await?;

    let connect_timeout = if use_turn {
        CONNECT_TIMEOUT
    } else {
        OPEN_TIMEOUT
    };
    timeout(connect_timeout, offerer_connected.recv())
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for offerer Connected"))?;
    timeout(connect_timeout, answerer_connected.recv())
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for answerer Connected"))?;

    timeout(PROMPT_OPEN, wait_open(&offerer_dc, "offerer"))
        .await
        .map_err(|_| {
            anyhow::anyhow!("offerer DataChannel did not open within {PROMPT_OPEN:?} of Connected")
        })??;

    // The answerer's own events are delivered by the driver that is inside the slow callback,
    // so its side may take that long on top. The offerer's bound above is the one under test.
    let answerer_timeout = OPEN_TIMEOUT + delay.unwrap_or_default();
    let answerer_dc = timeout(answerer_timeout, answerer_channels.recv())
        .await
        .map_err(|_| {
            anyhow::anyhow!("answerer did not receive DataChannel within {answerer_timeout:?}")
        })?
        .ok_or_else(|| anyhow::anyhow!("answerer channel sender dropped"))?;
    timeout(answerer_timeout, wait_open(&answerer_dc, "answerer"))
        .await
        .map_err(|_| {
            anyhow::anyhow!("answerer DataChannel did not open within {answerer_timeout:?}")
        })??;

    offerer_dc.send_text("ping").await?;
    let msg = timeout(answerer_timeout, async {
        while let Some(event) = answerer_dc.poll().await {
            if let DataChannelEvent::OnMessage(msg) = event {
                return Ok::<_, anyhow::Error>(msg);
            }
        }
        anyhow::bail!("answerer closed before receiving message")
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for data channel message"))??;
    assert_eq!(&msg.data[..], b"ping");

    offerer.close().await?;
    answerer.close().await?;
    if let Some(stop) = turn_stop {
        let _ = stop.try_send(());
    }
    Ok(())
}
