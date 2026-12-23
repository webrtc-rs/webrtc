//! TURN over TLS (`turns:`) against a real TURN server.
//!
//! Two relay-only peers connect through one TURN server, the offerer given only a `turns:` URL
//! and the answerer a plain `turn:` URL over UDP on the same host's port 3478, and a
//! data-channel message crosses. That proves data crosses a relay configured only by a `turns:`
//! URL, and the offerer's stats report that relay as reached over TLS. The certificate tests
//! prove a TLS handshake is attempted on that URL and the server's certificate verified: a CA
//! that did not issue it, or a host it does not name, is rejected. They do not prove the server
//! refuses plain TCP on its TLS port; coturn, for one, accepts both there.
//!
//! It needs a CA, a server certificate it signed for the host the test dials, and a TURN server
//! that listens for TLS and lets two loopback relays reach each other:
//!
//! ```shell
//! openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj /CN=webrtc-rs-test-ca \
//!     -keyout ca.key -out ca.pem
//! openssl req -newkey rsa:2048 -nodes -subj /CN=localhost -keyout turn.key -out turn.csr
//! chmod 644 turn.key
//! printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\n' > turn.ext
//! openssl x509 -req -in turn.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 30 \
//!     -extfile turn.ext -out turn.pem
//! docker run --rm -d --name turn-tls --network host -v "$PWD:/certs:ro" coturn/coturn:4.6 \
//!     -n --listening-port=3478 --tls-listening-port=5349 --listening-ip=127.0.0.1 \
//!     --relay-ip=127.0.0.1 --cert=/certs/turn.pem --pkey=/certs/turn.key \
//!     --lt-cred-mech --user=user:pass --realm=webrtc.rs --allow-loopback-peers \
//!     --min-port=49160 --max-port=49200 --no-cli
//! WEBRTC_TURN_TLS_SERVER=localhost:5349 WEBRTC_TURN_TLS_CA="$PWD/ca.pem" \
//!     cargo test --features turn-tls-test-support --test turn_over_tls -- --nocapture
//! ```
//!
//! The host in `WEBRTC_TURN_TLS_SERVER` is the name the certificate is checked against, and
//! `WEBRTC_TURN_TLS_CA` names the PEM file of the CA that signed it.
//! `WEBRTC_TURN_CREDENTIALS=user:pass` overrides the credentials. Without
//! `WEBRTC_TURN_TLS_SERVER` every test skips, so none breaks a CI run that has no TURN server.
//!
//! `WEBRTC_TURN_TLS_UNCERTIFIED_HOST` optionally names another host that reaches the same
//! server but is not on its certificate (`localhost.localdomain` for the one above, where it
//! resolves to 127.0.0.1); without it the name-mismatch test skips.
#![cfg(all(
    feature = "turn-tls-test-support",
    any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")
))]

use anyhow::{Context, Result};
use rtc::statistics::stats::ice_candidate_pair::RTCStatsIceCandidatePairState;
use rtc::stun::error_code::ErrorCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::turn_tls::rustls::RootCertStore;
use webrtc::peer_connection::turn_tls::rustls::pki_types::CertificateDer;
use webrtc::peer_connection::turn_tls::rustls::pki_types::pem::PemObject;
use webrtc::peer_connection::turn_tls::{TurnTlsConfig, TurnTlsTrust};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceCandidateErrorCause, RTCIceCandidateType, RTCIceGatheringState, RTCIceServer,
    RTCIceServerTransportProtocol, RTCIceTransportPolicy, RTCPeerConnectionIceErrorEvent,
    RTCPeerConnectionState, RTCStatsReportEntry, SettingEngineBuilder, StatsSelector,
};
use webrtc::runtime::{Runtime, Sender, channel};

mod common;
use common::{block_on, runtime, timeout};

const MESSAGE: &str = "over a relay reached by TLS";

struct Handler {
    /// Told, when gathering completes, how many candidate errors had been reported by then.
    gather_tx: Sender<usize>,
    connected_tx: Sender<()>,
    /// Set on the answerer: where a received message is reported.
    message_tx: Option<Sender<String>>,
    /// Every candidate error reported, in order.
    errors: Arc<Mutex<Vec<RTCPeerConnectionIceErrorEvent>>>,
    runtime: Arc<dyn Runtime>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_tx.try_send(self.errors.lock().unwrap().len());
        }
    }

    async fn on_ice_candidate_error(&self, event: RTCPeerConnectionIceErrorEvent) {
        self.errors.lock().unwrap().push(event);
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        eprintln!("connection state: {state:?}");
        if state == RTCPeerConnectionState::Connected {
            let _ = self.connected_tx.try_send(());
        }
    }

    /// Forwards the channel's messages from a spawned task, since the driver waits for this
    /// method to return.
    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let Some(message_tx) = self.message_tx.clone() else {
            return;
        };
        self.runtime.spawn(Box::pin(async move {
            while let Some(event) = dc.poll().await {
                match event {
                    DataChannelEvent::OnMessage(msg) => {
                        let text = String::from_utf8_lossy(&msg.data).into_owned();
                        let _ = message_tx.try_send(text);
                    }
                    DataChannelEvent::OnClose | DataChannelEvent::OnError(_) => break,
                    _ => {}
                }
            }
        }));
    }
}

fn relay_only(url: String, username: &str, credential: &str) -> RTCConfigurationBuilder {
    RTCConfigurationBuilder::new()
        .with_ice_servers(vec![
            RTCIceServer::default()
                .with_urls(vec![url])
                .with_username(username.to_owned())
                .with_credential(credential.to_owned()),
        ])
        .with_ice_transport_policy(RTCIceTransportPolicy::Relay)
}

/// Trusts only the CA in the PEM file at `path`.
fn trusting_ca(path: &str) -> Result<TurnTlsConfig> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(path).with_context(|| format!("reading {path}"))? {
        roots.add(cert.with_context(|| format!("parsing {path}"))?)?;
    }
    Ok(TurnTlsConfig::new(TurnTlsTrust::Roots(Arc::new(roots)))?)
}

/// The TURN server under test, as the environment names it.
struct TlsServer {
    /// `host:port` of the server's TLS listener; the host is the name its certificate is
    /// checked against.
    server: String,
    /// Path to the PEM file of the CA that signed the server's certificate.
    ca: String,
    username: String,
    credential: String,
}

impl TlsServer {
    /// Reads the server from the environment, or returns `None` (after saying so) when
    /// `WEBRTC_TURN_TLS_SERVER` is unset and the calling test should skip.
    fn from_env() -> Option<Self> {
        let Ok(server) = std::env::var("WEBRTC_TURN_TLS_SERVER") else {
            eprintln!("skipping: set WEBRTC_TURN_TLS_SERVER=host:port (see the module docs)");
            return None;
        };
        let ca = std::env::var("WEBRTC_TURN_TLS_CA").expect(
            "WEBRTC_TURN_TLS_CA=<path to the CA PEM> must accompany WEBRTC_TURN_TLS_SERVER",
        );
        let credentials =
            std::env::var("WEBRTC_TURN_CREDENTIALS").unwrap_or_else(|_| "user:pass".to_owned());
        let (username, credential) = credentials
            .split_once(':')
            .expect("WEBRTC_TURN_CREDENTIALS=user:pass");
        Some(Self {
            server,
            ca,
            username: username.to_owned(),
            credential: credential.to_owned(),
        })
    }

    /// The `turns:` URL of the server reached as `host`, on the configured port.
    fn turns_url_for(&self, host: &str) -> String {
        let (_, port) = self
            .server
            .rsplit_once(':')
            .expect("WEBRTC_TURN_TLS_SERVER=host:port");
        format!("turns:{host}:{port}?transport=tcp")
    }
}

#[test]
fn test_data_crosses_a_relay_reached_over_tls() {
    let Some(server) = TlsServer::from_env() else {
        return;
    };
    block_on(run(
        &server.server,
        &server.ca,
        &server.username,
        &server.credential,
    ))
    .unwrap();
}

/// What a relay-only peer given only `url` reports by the time its gathering completes.
struct Gathered {
    errors: Vec<RTCPeerConnectionIceErrorEvent>,
    /// How many of `errors` had been reported when gathering completed.
    errors_at_complete: usize,
    sdp: String,
}

/// Gathers on a relay-only peer whose one server is `url`, trusting `tls`.
async fn gather_only(
    url: String,
    tls: TurnTlsConfig,
    username: &str,
    credential: &str,
) -> Result<Gathered> {
    let runtime = runtime();
    let (gather_tx, mut gather_rx) = channel::<usize>(1);
    let (connected_tx, _connected_rx) = channel::<()>(1);
    let errors = Arc::new(Mutex::new(Vec::new()));
    let peer = PeerConnectionBuilder::new()
        .with_configuration(relay_only(url, username, credential).build())
        .with_setting_engine(SettingEngineBuilder::new().with_turn_tls(tls).build())
        .with_handler(Arc::new(Handler {
            gather_tx,
            connected_tx,
            message_tx: None,
            errors: errors.clone(),
            runtime: runtime.clone(),
        }))
        .with_runtime(runtime.clone())
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await?;
    peer.create_data_channel("gather", None).await?;
    let offer = peer.create_offer(None).await?;
    peer.set_local_description(offer).await?;
    let errors_at_complete = timeout(Duration::from_secs(10), gather_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("gathering never completed"))?
        .expect("the handler outlives gathering");
    let sdp = peer.local_description().await.expect("offer").sdp;
    peer.close().await?;
    let errors = errors.lock().unwrap().clone();
    Ok(Gathered {
        errors,
        errors_at_complete,
        sdp,
    })
}

/// Asserts `gathered` holds exactly one candidate error, reported before gathering completed,
/// for `url` and without a local address, and no relay candidate; returns the error.
fn the_one_error(gathered: Gathered, url: &str) -> RTCPeerConnectionIceErrorEvent {
    assert!(
        !gathered.sdp.contains("typ relay"),
        "no relay may be gathered:\n{}",
        gathered.sdp
    );
    assert_eq!(
        (gathered.errors_at_complete, gathered.errors.len()),
        (1, 1),
        "one candidate error, reported before gathering completed: {:?}",
        gathered.errors
    );
    let [error] = <[RTCPeerConnectionIceErrorEvent; 1]>::try_from(gathered.errors)
        .unwrap_or_else(|errors| panic!("expected exactly one candidate error, got {errors:?}"));
    assert_eq!(error.url, url);
    // The local end of the TCP connection to the server is in no local candidate, so W3C
    // sets address and port to null: "If the local IP address value is not already exposed as
    // part of a local candidate, the address attribute will be set to null".
    assert_eq!(
        (error.address.as_str(), error.port),
        ("", 0),
        "an unexposed local address must be withheld: {error:?}"
    );
    error
}

#[test]
fn test_a_certificate_from_another_ca_is_rejected() {
    let Some(server) = TlsServer::from_env() else {
        return;
    };
    let url = format!("turns:{}?transport=tcp", server.server);
    let other_ca = rtc::turn::tls::test_support::TestCa::generate().config();
    let gathered = block_on(gather_only(
        url.clone(),
        other_ca,
        &server.username,
        &server.credential,
    ))
    .unwrap();
    let error = the_one_error(gathered, &url);
    assert_eq!(
        error.cause(),
        Some(RTCIceCandidateErrorCause::TlsCertificateRejected)
    );
}

#[test]
fn test_a_host_not_on_the_certificate_is_rejected() {
    let Some(server) = TlsServer::from_env() else {
        return;
    };
    let Ok(host) = std::env::var("WEBRTC_TURN_TLS_UNCERTIFIED_HOST") else {
        eprintln!("skipping: set WEBRTC_TURN_TLS_UNCERTIFIED_HOST (see the module docs)");
        return;
    };
    let url = server.turns_url_for(&host);
    let gathered = block_on(gather_only(
        url.clone(),
        trusting_ca(&server.ca).unwrap(),
        &server.username,
        &server.credential,
    ))
    .unwrap();
    let error = the_one_error(gathered, &url);
    assert_eq!(
        error.cause(),
        Some(RTCIceCandidateErrorCause::TlsCertificateRejected)
    );
}

#[test]
fn test_a_wrong_password_is_rejected_inside_the_tls_session() {
    let Some(server) = TlsServer::from_env() else {
        return;
    };
    let url = format!("turns:{}?transport=tcp", server.server);
    let gathered = block_on(gather_only(
        url.clone(),
        trusting_ca(&server.ca).unwrap(),
        &server.username,
        &format!("not-{}", server.credential),
    ))
    .unwrap();
    let error = the_one_error(gathered, &url);
    assert_eq!(
        error.cause(),
        Some(RTCIceCandidateErrorCause::AllocationRejected(
            ErrorCode::new(401)
        ))
    );
    assert_eq!(error.error_code, 401);
}

/// Asserts the offerer has a selected (nominated, succeeded) candidate pair and that every
/// local candidate in its report, of which there is at least one, is a relay reached over TLS.
async fn assert_selected_local_relay_is_tls(offerer: &impl PeerConnection) {
    let report = offerer.get_stats(Instant::now(), StatsSelector::None).await;
    let pair_id = report
        .transport()
        .expect("transport stats")
        .selected_candidate_pair_id
        .as_deref()
        .expect("selected candidate pair");
    let Some(RTCStatsReportEntry::IceCandidatePair(pair)) = report.get(pair_id) else {
        panic!("no selected candidate pair {pair_id:?}");
    };
    assert_eq!(pair.nominated, Some(true), "{pair:?}");
    assert_eq!(pair.state, RTCStatsIceCandidatePairState::Succeeded);
    let locals: Vec<_> = report
        .iter()
        .filter_map(|entry| match entry {
            RTCStatsReportEntry::LocalCandidate(local) => Some(local),
            _ => None,
        })
        .collect();
    assert!(!locals.is_empty(), "the offerer reports no local candidate");
    for local in locals {
        assert_eq!(
            local.candidate_type,
            RTCIceCandidateType::Relay,
            "{local:?}"
        );
        assert_eq!(
            local.relay_protocol,
            Some(RTCIceServerTransportProtocol::Tls),
            "{local:?}"
        );
    }
}

async fn run(server: &str, ca: &str, username: &str, credential: &str) -> Result<()> {
    let (host, _) = server
        .rsplit_once(':')
        .expect("WEBRTC_TURN_TLS_SERVER=host:port");
    let setting_engine = SettingEngineBuilder::new()
        .with_turn_tls(trusting_ca(ca)?)
        .build();
    let runtime = runtime();
    let (off_gather_tx, mut off_gather_rx) = channel::<usize>(1);
    let (off_conn_tx, mut off_conn_rx) = channel::<()>(1);
    let (ans_gather_tx, mut ans_gather_rx) = channel::<usize>(1);
    let (ans_conn_tx, mut ans_conn_rx) = channel::<()>(1);
    let (message_tx, mut message_rx) = channel::<String>(4);

    let offerer_errors = Arc::new(Mutex::new(Vec::new()));
    let offerer = PeerConnectionBuilder::new()
        .with_configuration(
            relay_only(
                format!("turns:{server}?transport=tcp"),
                username,
                credential,
            )
            .build(),
        )
        .with_setting_engine(setting_engine)
        .with_handler(Arc::new(Handler {
            gather_tx: off_gather_tx,
            connected_tx: off_conn_tx,
            message_tx: None,
            errors: offerer_errors.clone(),
            runtime: runtime.clone(),
        }))
        .with_runtime(runtime.clone())
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await?;
    let dc = offerer.create_data_channel("tls-relay", None).await?;
    let (open_tx, mut open_rx) = channel::<()>(1);
    {
        let dc = dc.clone();
        runtime.spawn(Box::pin(async move {
            while let Some(event) = dc.poll().await {
                match event {
                    DataChannelEvent::OnOpen => {
                        let _ = open_tx.try_send(());
                    }
                    DataChannelEvent::OnClose => break,
                    _ => {}
                }
            }
        }));
    }

    let answerer = PeerConnectionBuilder::new()
        .with_configuration(
            relay_only(
                format!("turn:{host}:3478?transport=udp"),
                username,
                credential,
            )
            .build(),
        )
        .with_handler(Arc::new(Handler {
            gather_tx: ans_gather_tx,
            connected_tx: ans_conn_tx,
            message_tx: Some(message_tx),
            errors: Arc::default(),
            runtime: runtime.clone(),
        }))
        .with_runtime(runtime.clone())
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await?;

    let offer = offerer.create_offer(None).await?;
    offerer.set_local_description(offer).await?;
    timeout(Duration::from_secs(10), off_gather_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("the offerer never finished gathering"))?;
    let offer_sdp = offerer.local_description().await.expect("offer");
    assert!(
        offer_sdp.sdp.contains("typ relay"),
        "the offerer gathered no relay over TLS:\n{}",
        offer_sdp.sdp
    );

    answerer.set_remote_description(offer_sdp).await?;
    let answer = answerer.create_answer(None).await?;
    answerer.set_local_description(answer).await?;
    timeout(Duration::from_secs(10), ans_gather_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("the answerer never finished gathering"))?;
    let answer_sdp = answerer.local_description().await.expect("answer");
    assert!(
        answer_sdp.sdp.contains("typ relay"),
        "the answerer gathered no relay over UDP:\n{}",
        answer_sdp.sdp
    );
    offerer.set_remote_description(answer_sdp).await?;

    timeout(Duration::from_secs(20), off_conn_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("the offerer never connected through the relays"))?;
    timeout(Duration::from_secs(10), ans_conn_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("the answerer never connected through the relays"))?;
    timeout(Duration::from_secs(10), open_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("the data channel never opened"))?;

    dc.send_text(MESSAGE).await?;
    let received = timeout(Duration::from_secs(10), message_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("the message never arrived"))?
        .expect("a message");
    assert_eq!(received, MESSAGE);
    assert_selected_local_relay_is_tls(&offerer).await;
    assert!(
        offerer_errors.lock().unwrap().is_empty(),
        "the offerer reported candidate errors: {:?}",
        offerer_errors.lock().unwrap()
    );

    offerer.close().await?;
    answerer.close().await?;
    Ok(())
}
