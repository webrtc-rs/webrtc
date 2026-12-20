//! Relay candidates through TURN servers reached over TCP, over TLS and over UDP6, on the real network (a vnet has no
//! streams). The test server is `turn`'s own, one per accepted stream over `turn::stream`'s framing, relaying on
//! 127.0.0.1.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::net::{TcpListener, UdpSocket};

use super::*;
use crate::candidate::candidate_base::{unmarshal_candidate, CandidateBaseConfig};
use crate::candidate::candidate_relay::CandidateRelayConfig;

/// Long-term credentials `user`/`pass` in realm `webrtc.rs`, each request's source address noted.
struct RecordingAuthHandler {
    sources: Arc<std::sync::Mutex<Vec<SocketAddr>>>,
}

impl turn::auth::AuthHandler for RecordingAuthHandler {
    fn auth_handle(
        &self,
        username: &str,
        _realm: &str,
        src_addr: SocketAddr,
    ) -> std::result::Result<Vec<u8>, turn::Error> {
        self.sources.lock().unwrap().push(src_addr);
        if username == "user" {
            Ok(turn::auth::generate_auth_key("user", "webrtc.rs", "pass"))
        } else {
            Err(turn::Error::ErrFakeErr)
        }
    }
}

/// A test TURN server: its port, the client addresses it authenticated, and the TLS handshakes that failed.
struct TestTurnServer {
    port: u16,
    sources: Arc<std::sync::Mutex<Vec<SocketAddr>>>,
    tls_failures: Arc<AtomicUsize>,
    _servers: Arc<Mutex<Vec<turn::server::Server>>>,
}

pub(super) async fn turn_server_on(
    conn: Arc<dyn util::Conn + Send + Sync>,
    sources: &Arc<std::sync::Mutex<Vec<SocketAddr>>>,
) -> turn::server::Server {
    turn::server::Server::new(turn::server::config::ServerConfig {
        conn_configs: vec![turn::server::config::ConnConfig {
            conn,
            relay_addr_generator: Box::new(
                turn::relay::relay_static::RelayAddressGeneratorStatic {
                    relay_address: IpAddr::from([127, 0, 0, 1]),
                    address: "127.0.0.1".to_owned(),
                    net: Arc::new(Net::new(None)),
                },
            ),
        }],
        realm: "webrtc.rs".to_owned(),
        auth_handler: Arc::new(RecordingAuthHandler {
            sources: Arc::clone(sources),
        }),
        channel_bind_timeout: Duration::from_secs(0),
        alloc_close_notify: None,
    })
    .await
    .unwrap()
}

/// A TURN server for streams on `listen`, over TLS with `tls`.
async fn stream_turn_server(
    listen: &str,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> TestTurnServer {
    let listener = TcpListener::bind(listen).await.unwrap();
    let server = TestTurnServer {
        port: listener.local_addr().unwrap().port(),
        sources: Arc::default(),
        tls_failures: Arc::default(),
        _servers: Arc::default(),
    };
    let (sources, failures, servers) = (
        Arc::clone(&server.sources),
        Arc::clone(&server.tls_failures),
        Arc::clone(&server._servers),
    );
    tokio::spawn(async move {
        while let Ok((tcp, peer)) = listener.accept().await {
            let local = tcp.local_addr().unwrap();
            let conn = match &tls {
                None => turn::stream::stream_conn(tcp, local, peer),
                Some(config) => match tokio_rustls::TlsAcceptor::from(Arc::clone(config))
                    .accept(tcp)
                    .await
                {
                    Ok(stream) => turn::stream::stream_conn(stream, local, peer),
                    Err(_) => {
                        failures.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                },
            };
            let server = turn_server_on(conn, &sources).await;
            servers.lock().await.push(server);
        }
    });
    server
}

/// A test CA and a leaf for `localhost` only: the server's configuration, and a client's that trusts the CA.
fn tls_configs() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let mut leaf = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_cert = leaf.signed_by(&leaf_key, &ca_cert, &ca_key).unwrap();

    // rustls 0.23.48 deprecates ring's provider for its lack of post-quantum key exchange; a TLS 1.3 test needs none.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf_cert.der().clone(), ca_cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca_cert.der().clone()).unwrap();
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (Arc::new(server), Arc::new(client))
}

pub(super) fn turn_url(scheme: SchemeType, host: &str, port: u16, proto: ProtoType) -> Url {
    Url {
        scheme,
        host: host.to_owned(),
        port,
        username: "user".to_owned(),
        password: "pass".to_owned(),
        proto,
    }
}

/// The relay candidates an agent gathers through `url` alone.
async fn relay_candidates(
    url: Url,
    turn_tls: Option<Arc<rustls::ClientConfig>>,
) -> Result<Vec<Arc<dyn Candidate + Send + Sync>>> {
    let a = Agent::new(AgentConfig {
        urls: vec![url.clone()],
        network_types: vec![NetworkType::Udp4, NetworkType::Udp6],
        candidate_types: vec![CandidateType::Relay],
        multicast_dns_mode: MulticastDnsMode::Disabled,
        ..Default::default()
    })
    .await?;
    a.set_turn_tls_config(turn_tls);
    Agent::gather_candidates_relay(vec![url], Arc::clone(&a.net), Arc::clone(&a.internal)).await;
    let candidates = a.get_local_candidates().await?;
    a.close().await?;
    Ok(candidates)
}

#[tokio::test]
async fn test_gather_relay_over_tcp() -> Result<()> {
    let server = stream_turn_server("127.0.0.1:0", None).await;
    let url = turn_url(SchemeType::Turn, "127.0.0.1", server.port, ProtoType::Tcp);
    let candidates = relay_candidates(url, None).await?;
    assert_eq!(candidates.len(), 1, "one relay candidate");
    let c = &candidates[0];
    assert_eq!(c.candidate_type(), CandidateType::Relay);
    assert_eq!(c.relay_protocol(), "tcp");
    assert_eq!(
        c.network_type(),
        NetworkType::Udp4,
        "the relayed address is UDP"
    );
    assert!(!server.sources.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn test_gather_relay_over_tls() -> Result<()> {
    let (server_tls, client_tls) = tls_configs();
    let server = stream_turn_server("127.0.0.1:0", Some(server_tls)).await;
    let url = turn_url(SchemeType::Turns, "localhost", server.port, ProtoType::Tcp);
    let candidates = relay_candidates(url, Some(client_tls)).await?;
    assert_eq!(candidates.len(), 1, "one relay candidate");
    assert_eq!(candidates[0].relay_protocol(), "tls");
    assert_eq!(server.tls_failures.load(Ordering::SeqCst), 0);
    Ok(())
}

/// The certificate names `localhost` only, so `turns:127.0.0.1` fails verification and gives no candidate.
#[tokio::test]
async fn test_gather_relay_over_tls_checks_the_server_name() -> Result<()> {
    let (server_tls, client_tls) = tls_configs();
    let server = stream_turn_server("127.0.0.1:0", Some(server_tls)).await;
    let url = turn_url(SchemeType::Turns, "127.0.0.1", server.port, ProtoType::Tcp);
    let candidates = relay_candidates(url, Some(client_tls)).await?;
    assert!(
        candidates.is_empty(),
        "no candidate without a verified server"
    );
    assert!(
        server.sources.lock().unwrap().is_empty(),
        "no TURN request got through"
    );
    Ok(())
}

/// Without a TLS configuration, `turns:` is skipped.
#[tokio::test]
async fn test_gather_relay_over_tls_needs_a_config() -> Result<()> {
    let (server_tls, _) = tls_configs();
    let server = stream_turn_server("127.0.0.1:0", Some(server_tls)).await;
    let url = turn_url(SchemeType::Turns, "localhost", server.port, ProtoType::Tcp);
    assert!(relay_candidates(url, None).await?.is_empty());
    Ok(())
}

/// A TURN server on an IPv6 address is reached from an IPv6 socket.
#[tokio::test]
async fn test_gather_relay_from_an_ipv6_udp_socket() -> Result<()> {
    let socket = match UdpSocket::bind("[::1]:0").await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            log::warn!("no IPv6 loopback, skipped: {e}");
            return Ok(());
        }
    };
    let port = socket.local_addr()?.port();
    let sources = Arc::default();
    let _server = turn_server_on(socket, &sources).await;
    let url = turn_url(SchemeType::Turn, "::1", port, ProtoType::Udp);
    let candidates = relay_candidates(url, None).await?;
    assert_eq!(candidates.len(), 1, "one relay candidate");
    assert_eq!(candidates[0].relay_protocol(), "udp");
    let sources = sources.lock().unwrap().clone();
    assert!(
        !sources.is_empty() && sources.iter().all(SocketAddr::is_ipv6),
        "the client's leg was IPv6: {sources:?}"
    );
    Ok(())
}

/// A name with both an IPv6 and an IPv4 address (`localhost`) reaches a server that listens on IPv4 only: the socket
/// is IPv6 only for a server with no IPv4 address.
#[tokio::test]
async fn test_gather_relay_through_a_name_with_both_families() -> Result<()> {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let port = socket.local_addr()?.port();
    let sources = Arc::default();
    let _server = turn_server_on(socket, &sources).await;
    let url = turn_url(SchemeType::Turn, "localhost", port, ProtoType::Udp);
    let candidates = tokio::time::timeout(Duration::from_secs(3), relay_candidates(url, None))
        .await
        .expect("gathering took too long")?;
    assert_eq!(candidates.len(), 1, "one relay candidate");
    assert_eq!(candidates[0].relay_protocol(), "udp");
    Ok(())
}

/// The same over TCP, from a name that resolves to IPv6 first.
#[tokio::test]
async fn test_gather_relay_over_tcp_through_a_name_with_both_families() -> Result<()> {
    let server = stream_turn_server("127.0.0.1:0", None).await;
    let url = turn_url(SchemeType::Turn, "localhost", server.port, ProtoType::Tcp);
    let candidates = tokio::time::timeout(Duration::from_secs(3), relay_candidates(url, None))
        .await
        .expect("gathering took too long")?;
    assert_eq!(candidates.len(), 1, "one relay candidate");
    assert_eq!(candidates[0].relay_protocol(), "tcp");
    Ok(())
}

/// A remote relay candidate, as parsed from SDP, has no relay protocol: W3C's `relayProtocol` is for local candidates.
#[test]
fn test_remote_relay_candidate_has_no_relay_protocol() -> Result<()> {
    let c = unmarshal_candidate("1 1 udp 16777215 10.0.0.1 5000 typ relay raddr 0.0.0.0 rport 0")?;
    assert_eq!(c.candidate_type(), CandidateType::Relay);
    assert_eq!(c.relay_protocol(), "");
    Ok(())
}

/// Relays reached over UDP rank above TCP, and TCP above TLS.
#[test]
fn test_relay_priority_follows_its_protocol() -> Result<()> {
    let priority = |relay_protocol: &str| -> Result<u32> {
        let c = CandidateRelayConfig {
            base_config: CandidateBaseConfig {
                network: "udp".to_owned(),
                address: "127.0.0.1".to_owned(),
                port: 5000,
                component: COMPONENT_RTP,
                ..Default::default()
            },
            rel_addr: "0.0.0.0".to_owned(),
            rel_port: 0,
            ..Default::default()
        }
        .new_candidate_relay_over(relay_protocol)?;
        Ok(c.priority())
    };
    assert_eq!(priority("")?, priority("udp")?, "UDP when unsaid");
    assert!(priority("udp")? > priority("tcp")?);
    assert!(priority("tcp")? > priority("tls")?);
    Ok(())
}
