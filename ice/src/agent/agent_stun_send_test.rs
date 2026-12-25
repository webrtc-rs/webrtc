//! A STUN write on one local socket that never completes must not stall the agent. Without the
//! bound in `AgentInternal::send_stun`, the connectivity-check loop awaited that write forever, so
//! the controlling agent never nominated and the peer stayed in `checking`.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use stun::attributes::ATTR_USERNAME;
use stun::fingerprint::FINGERPRINT;
use stun::integrity::MessageIntegrity;
use stun::message::*;
use stun::textattrs::Username;
use tokio::net::UdpSocket;
use util::Conn;

use super::*;
use crate::candidate::candidate_base::*;
use crate::candidate::candidate_host::*;
use crate::control::{AttrControlled, AttrControlling};
use crate::priority::PriorityAttr;

/// A UDP conn whose writes never complete, like a socket that stopped reporting writable.
struct NeverWritableConn {
    local: SocketAddr,
}

#[async_trait]
impl Conn for NeverWritableConn {
    async fn connect(&self, _addr: SocketAddr) -> util::Result<()> {
        Ok(())
    }
    async fn recv(&self, _buf: &mut [u8]) -> util::Result<usize> {
        std::future::pending().await
    }
    async fn recv_from(&self, _buf: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        std::future::pending().await
    }
    async fn send(&self, _buf: &[u8]) -> util::Result<usize> {
        std::future::pending().await
    }
    async fn send_to(&self, _buf: &[u8], _target: SocketAddr) -> util::Result<usize> {
        std::future::pending().await
    }
    fn local_addr(&self) -> util::Result<SocketAddr> {
        Ok(self.local)
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }
    async fn close(&self) -> util::Result<()> {
        Ok(())
    }
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

fn host_candidate(
    addr: SocketAddr,
    conn: Option<Arc<dyn Conn + Send + Sync>>,
) -> Arc<dyn Candidate + Send + Sync> {
    Arc::new(
        CandidateHostConfig {
            base_config: CandidateBaseConfig {
                network: "udp".to_owned(),
                address: addr.ip().to_string(),
                port: addr.port(),
                component: 1,
                conn,
                ..Default::default()
            },
            ..Default::default()
        }
        .new_candidate_host()
        .unwrap(),
    )
}

fn binding_request() -> Message {
    let mut msg = Message::new();
    msg.build(&[Box::new(BINDING_REQUEST), Box::new(TransactionId::new())])
        .unwrap();
    msg
}

/// A connectivity check that `agent` accepts from its peer.
async fn inbound_check(agent: &Agent) -> Message {
    let role: Box<dyn Setter> = if agent.internal.is_controlling.load(Ordering::SeqCst) {
        Box::new(AttrControlled(1))
    } else {
        Box::new(AttrControlling(1))
    };
    let (username, local_pwd) = {
        let mut ufrag_pwd = agent.internal.ufrag_pwd.lock().await;
        ufrag_pwd.remote_ufrag = "remote".to_owned();
        ufrag_pwd.remote_pwd = "remotepassword".to_owned();
        (
            format!("{}:remote", ufrag_pwd.local_ufrag),
            ufrag_pwd.local_pwd.clone(),
        )
    };
    let mut message = Message::new();
    message
        .build(&[
            Box::new(BINDING_REQUEST),
            Box::new(TransactionId::new()),
            Box::new(Username::new(ATTR_USERNAME, username)),
            role,
            Box::new(PriorityAttr(1)),
            Box::new(MessageIntegrity::new_short_term_integrity(local_pwd)),
            Box::new(FINGERPRINT),
        ])
        .unwrap();
    message
}

#[tokio::test]
async fn test_send_stun_on_a_socket_that_never_becomes_writable_returns_within_the_bound(
) -> Result<()> {
    let a = Agent::new(AgentConfig::default()).await?;
    let stuck = host_candidate(
        "127.0.0.1:9".parse().unwrap(),
        Some(Arc::new(NeverWritableConn {
            local: "127.0.0.1:9".parse().unwrap(),
        })),
    );
    let remote = host_candidate("127.0.0.1:10".parse().unwrap(), None);

    let started = Instant::now();
    let sent = tokio::time::timeout(
        Duration::from_secs(2),
        a.internal.send_stun(&binding_request(), &stuck, &remote),
    )
    .await;
    assert!(sent.is_ok(), "send_stun never returned");
    assert!(
        started.elapsed() < STUN_SEND_TIMEOUT * 5,
        "send_stun took {:?}",
        started.elapsed()
    );

    a.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_never_writable_local_socket_does_not_stop_checks_on_other_pairs() -> Result<()> {
    let a = Agent::new(AgentConfig::default()).await?;

    // Pair 1 (pinged first): a local socket whose writes never complete.
    let stuck = host_candidate(
        "127.0.0.1:9".parse().unwrap(),
        Some(Arc::new(NeverWritableConn {
            local: "127.0.0.1:9".parse().unwrap(),
        })),
    );
    // Pair 2: a working local socket and a remote that records what it receives.
    let ok_sock: Arc<dyn Conn + Send + Sync> = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let ok_local = host_candidate(ok_sock.local_addr()?, Some(ok_sock));
    let receiver = UdpSocket::bind("127.0.0.1:0").await?;
    let remote_ok = host_candidate(receiver.local_addr()?, None);
    let remote_stuck = host_candidate("127.0.0.1:10".parse().unwrap(), None);

    a.internal.add_pair(stuck, remote_stuck).await;
    a.internal.add_pair(ok_local, remote_ok).await;

    // Runs on its own task, like the agent's connectivity-check loop.
    let ai = Arc::clone(&a.internal);
    let pinging = tokio::spawn(async move { ai.ping_all_candidates().await });

    let mut buf = [0u8; 1500];
    let received = tokio::time::timeout(Duration::from_secs(2), receiver.recv_from(&mut buf)).await;
    assert!(
        received.is_ok(),
        "the working pair was never checked while the first pair's write hung"
    );
    let finished = tokio::time::timeout(Duration::from_secs(2), pinging).await;
    assert!(finished.is_ok(), "ping_all_candidates never returned");

    a.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_shared_address_pair_stats() -> Result<()> {
    use crate::candidate::candidate_peer_reflexive::CandidatePeerReflexiveConfig;

    let a = Agent::new(AgentConfig::default()).await?;
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let local = host_candidate(socket.local_addr()?, Some(Arc::new(socket)));
    let receiver = UdpSocket::bind("127.0.0.1:0").await?;
    let addr = receiver.local_addr()?;
    let prflx: Arc<dyn Candidate + Send + Sync> = Arc::new(
        CandidatePeerReflexiveConfig {
            base_config: CandidateBaseConfig {
                network: "udp".to_owned(),
                address: addr.ip().to_string(),
                port: addr.port(),
                component: 1,
                ..Default::default()
            },
            rel_addr: String::new(),
            rel_port: 0,
        }
        .new_candidate_peer_reflexive()?,
    );
    a.internal.add_remote_candidate(&prflx).await;
    a.internal.add_pair(local.clone(), prflx.clone()).await;
    let selected = a.internal.find_pair(&local, &prflx).await.unwrap();
    a.internal.set_selected_pair(Some(selected)).await;
    // Everything below happens after the timestamps the pairs were created with.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let started = tokio::time::Instant::now();

    let request = binding_request();
    a.internal
        .send_binding_request(&request, &local, &prflx)
        .await;
    let host = host_candidate(addr, None);
    a.internal.add_remote_candidate(&host).await;
    a.internal.add_pair(local.clone(), host.clone()).await;
    let mut response = Message::new();
    response.build(&[Box::new(request), Box::new(BINDING_SUCCESS)])?;
    a.internal
        .handle_success_response(&response, &local, &host, addr)
        .await;
    assert!(a.internal.validate_non_stun_traffic(&local, addr, 13).await);

    let mut check = inbound_check(&a).await;
    // One check while the peer-reflexive pair is selected, and two once no pair is.
    a.internal.handle_inbound(&mut check, &local, addr).await;
    a.internal.set_selected_pair(None).await;
    assert!(a.internal.validate_non_stun_traffic(&local, addr, 7).await);
    for _ in 0..2 {
        a.internal.handle_inbound(&mut check, &local, addr).await;
    }

    let pairs = a.get_candidate_pairs_stats().await;
    assert_eq!(pairs.len(), 2);
    let first = pairs
        .iter()
        .find(|p| p.remote_candidate_id == prflx.id())
        .unwrap();
    let second = pairs
        .iter()
        .find(|p| p.remote_candidate_id == host.id())
        .unwrap();
    assert_eq!((first.packets_received, first.bytes_received), (1, 13));
    assert_eq!((second.packets_received, second.bytes_received), (1, 7));
    assert_eq!((first.requests_sent, first.responses_received), (1, 1));
    assert_eq!(second.responses_received, 0);
    assert_eq!((first.requests_received, first.responses_sent), (1, 1));
    assert_eq!((second.requests_received, second.responses_sent), (2, 2));
    assert!(first.first_request_timestamp >= started);
    assert!(first.last_request_timestamp >= first.first_request_timestamp);
    assert!(first.last_response_timestamp >= first.last_request_timestamp);
    assert!(first.last_packet_received_timestamp >= started);
    assert!(second.last_packet_received_timestamp >= first.last_packet_received_timestamp);
    assert!(first.last_packet_sent_timestamp < started);
    a.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_consent_request_stats() -> Result<()> {
    let a = Agent::new(AgentConfig::default()).await?;
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let local = host_candidate(socket.local_addr()?, Some(Arc::new(socket)));
    let receiver = UdpSocket::bind("127.0.0.1:0").await?;
    let remote = host_candidate(receiver.local_addr()?, None);
    // A local candidate without a socket sends nothing.
    let unsent_local = host_candidate("127.0.0.1:9".parse().unwrap(), None);

    let mut counts = vec![];
    for local in [local, unsent_local] {
        a.internal.add_pair(local.clone(), remote.clone()).await;
        // An ordinary check is not a consent request.
        a.internal.ping_candidate(&local, &remote).await;
        let pair = a.internal.find_pair(&local, &remote).await.unwrap();
        a.internal.set_selected_pair(Some(pair.clone())).await;
        a.internal.last_consent_ping.store(0, Ordering::SeqCst);
        a.internal.check_keepalive().await;
        // The keepalive interval has not passed, so this sends nothing.
        a.internal.check_keepalive().await;
        let stats = pair.stats.lock();
        counts.push((stats.requests_sent, stats.consent_requests_sent));
    }
    assert_eq!(counts, [(2, 1), (0, 0)]);
    a.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_first_check_from_an_unknown_address_is_counted_with_its_response() -> Result<()> {
    for controlling in [true, false] {
        let a = Agent::new(AgentConfig::default()).await?;
        a.internal
            .is_controlling
            .store(controlling, Ordering::SeqCst);
        let socket = UdpSocket::bind("127.0.0.1:0").await?;
        let local = host_candidate(socket.local_addr()?, Some(Arc::new(socket)));
        let receiver = UdpSocket::bind("127.0.0.1:0").await?;

        let mut check = inbound_check(&a).await;
        a.internal
            .handle_inbound(&mut check, &local, receiver.local_addr()?)
            .await;

        let pairs = a.get_candidate_pairs_stats().await;
        assert_eq!(pairs.len(), 1);
        assert_eq!(
            (pairs[0].requests_received, pairs[0].responses_sent),
            (1, 1)
        );
        a.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn test_write_without_a_socket_is_not_counted() -> Result<()> {
    let local = host_candidate("127.0.0.1:9".parse().unwrap(), None);
    let remote = host_candidate("127.0.0.1:10".parse().unwrap(), None);
    let pair = CandidatePair::new(local, remote, true);
    assert_eq!(pair.write(&[0u8; 10]).await?, 0);
    let stats = pair.stats.lock();
    assert_eq!((stats.packets_sent, stats.bytes_sent), (0, 0));
    Ok(())
}
