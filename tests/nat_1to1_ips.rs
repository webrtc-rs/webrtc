//! `SettingEngineBuilder::with_nat_1to1_ips` changes the candidates a peer connection gathers
//! (#985).

use anyhow::Result;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::shared::ifaces::ifaces;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use webrtc::peer_connection::transport::udp_mux::{UdpMux, UdpMuxDefault};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceCandidate,
    RTCIceCandidateType, RTCIceGatheringState, RTCIceProtocol, RTCIceTcpCandidateType,
    RTCPeerConnectionIceEvent, SettingEngineBuilder,
};
use webrtc::runtime::{Mutex, Receiver, Sender, channel};

mod common;
use common::{block_on, runtime, timeout};

const EXTERNAL_IP: &str = "203.0.113.1";

struct Gathering {
    candidates: Arc<Mutex<Vec<RTCIceCandidate>>>,
    complete_tx: Sender<()>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Gathering {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        self.candidates.lock().await.push(event.candidate);
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.complete_tx.try_send(());
        }
    }
}

struct Gatherer<P> {
    pc: P,
    candidates: Arc<Mutex<Vec<RTCIceCandidate>>>,
    complete_rx: Receiver<()>,
}

async fn build_peer(builder: PeerConnectionBuilder) -> Result<Gatherer<impl PeerConnection>> {
    let candidates = Arc::new(Mutex::new(vec![]));
    let (complete_tx, complete_rx) = channel(1);
    let pc = builder
        .with_handler(Arc::new(Gathering {
            candidates: candidates.clone(),
            complete_tx,
        }))
        .with_runtime(runtime())
        .build()
        .await?;
    pc.create_data_channel("nat", None).await?;
    Ok(Gatherer {
        pc,
        candidates,
        complete_rx,
    })
}

impl<P: PeerConnection> Gatherer<P> {
    async fn offer(&mut self) -> Result<(Vec<RTCIceCandidate>, String)> {
        let offer = self.pc.create_offer(None).await?;
        self.pc.set_local_description(offer).await?;
        timeout(Duration::from_secs(10), self.complete_rx.recv())
            .await?
            .expect("gathering never completed");
        let sdp = self
            .pc
            .local_description()
            .await
            .expect("a local description")
            .sdp;
        let candidates = std::mem::take(&mut *self.candidates.lock().await);
        Ok((candidates, sdp))
    }
}

/// The host candidate of the one UDP socket, next to which there is one for active TCP, and nothing
/// else but `others`.
fn udp_host(candidates: &[RTCIceCandidate], others: usize) -> &RTCIceCandidate {
    let hosts = |protocol| {
        candidates
            .iter()
            .filter(move |c| c.typ == RTCIceCandidateType::Host && c.protocol == protocol)
            .collect::<Vec<_>>()
    };
    let (udp, tcp) = (hosts(RTCIceProtocol::Udp), hosts(RTCIceProtocol::Tcp));
    assert_eq!((udp.len(), tcp.len()), (1, 1), "{candidates:?}");
    assert_eq!(candidates.len(), 2 + others, "{candidates:?}");
    assert_eq!(tcp[0].tcp_type, RTCIceTcpCandidateType::Active);
    assert_eq!(tcp[0].address, udp[0].address);
    udp[0]
}

fn mapping(ip: &str, kind: RTCIceCandidateType) -> SettingEngineBuilder {
    SettingEngineBuilder::new().with_nat_1to1_ips(vec![ip.into()], kind)
}

async fn gather(
    addr: &str,
    settings: SettingEngineBuilder,
) -> Result<(Vec<RTCIceCandidate>, String)> {
    let mut peer = build_peer(
        PeerConnectionBuilder::new()
            .with_setting_engine(settings.build())
            .with_udp_addrs(vec![addr.to_string()]),
    )
    .await?;
    let result = peer.offer().await?;
    peer.pc.close().await?;
    Ok(result)
}

#[test]
fn host_candidates_are_advertised_at_the_external_ip() -> Result<()> {
    block_on(async {
        let (candidates, sdp) = gather(
            "127.0.0.1:0",
            mapping(EXTERNAL_IP, RTCIceCandidateType::Host),
        )
        .await?;
        assert!(!candidates.is_empty());
        for candidate in &candidates {
            assert_eq!(candidate.typ, RTCIceCandidateType::Host, "{candidate:?}");
            assert_eq!(candidate.address, EXTERNAL_IP, "{candidate:?}");
        }
        assert!(sdp.contains(&format!("{EXTERNAL_IP} ")), "{sdp}");
        assert!(!sdp.contains("127.0.0.1"), "{sdp}");
        Ok(())
    })
}

#[test]
fn a_srflx_mapping_adds_a_candidate_related_to_the_host() -> Result<()> {
    block_on(async {
        let (candidates, _) = gather(
            "127.0.0.1:0",
            mapping(EXTERNAL_IP, RTCIceCandidateType::Srflx),
        )
        .await?;
        let host = udp_host(&candidates, 1);
        assert_eq!(host.address, "127.0.0.1");
        let srflx = candidates
            .iter()
            .find(|c| c.typ == RTCIceCandidateType::Srflx)
            .expect("a srflx candidate");
        assert_eq!(srflx.address, EXTERNAL_IP);
        assert_eq!(srflx.port, host.port);
        assert_eq!(srflx.related_address, "127.0.0.1");
        assert_eq!(srflx.related_port, host.port);
        Ok(())
    })
}

struct Quiet;

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Quiet {}

#[test]
fn an_invalid_mapping_fails_construction() {
    block_on(async {
        let built = PeerConnectionBuilder::new()
            .with_handler(Arc::new(Quiet))
            .with_setting_engine(
                SettingEngineBuilder::new()
                    .with_nat_1to1_ips(vec!["not-an-ip".to_string()], RTCIceCandidateType::Host)
                    .build(),
            )
            .with_runtime(runtime())
            .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
            .build()
            .await;
        match built {
            Ok(_) => panic!("built with an invalid 1:1 NAT mapping"),
            Err(err) => assert!(
                err.to_string().contains("invalid 1:1 NAT IP mapping"),
                "{err}"
            ),
        }
    })
}

/// Whether a `0.0.0.0` bind has an interface to expand into on this machine.
fn has_usable_ipv4_interface() -> bool {
    ifaces()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|interface| interface.addr.map(|addr| addr.ip()))
        .any(|ip| {
            matches!(ip, IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() && !v4.is_link_local())
        })
}

/// Reproduce #985 with the wildcard bind used by the reporter.
#[test]
fn wildcard_mapping_replaces_every_ipv4_host() -> Result<()> {
    if !has_usable_ipv4_interface() {
        eprintln!("skipping: no usable IPv4 interface on this host");
        return Ok(());
    }
    block_on(async {
        let (candidates, sdp) =
            gather("0.0.0.0:0", mapping(EXTERNAL_IP, RTCIceCandidateType::Host)).await?;
        assert!(!candidates.is_empty());
        for c in candidates {
            assert_eq!(c.typ, RTCIceCandidateType::Host);
            assert_eq!(c.address, EXTERNAL_IP);
            assert!(sdp.contains(&format!("{EXTERNAL_IP} {} typ host", c.port)));
        }
        for line in sdp.lines().filter(|l| l.starts_with("a=candidate:")) {
            assert_eq!(line.split_whitespace().nth(4), Some(EXTERNAL_IP), "{line}");
        }
        Ok(())
    })
}

#[test]
fn restart_reapplies_mapping_to_regathered_hosts() -> Result<()> {
    block_on(async {
        let mut peer = build_peer(
            PeerConnectionBuilder::new()
                .with_udp_addrs(vec!["127.0.0.1:0".to_owned()])
                .with_setting_engine(
                    mapping("203.0.113.1/127.0.0.1", RTCIceCandidateType::Host)
                        .with_discard_local_candidates_during_ice_restart(true)
                        .build(),
                ),
        )
        .await?;
        let other = PeerConnectionBuilder::new()
            .with_handler(Arc::new(Quiet))
            .with_runtime(runtime())
            .with_udp_addrs(vec!["127.0.0.1:0"])
            .build()
            .await?;
        let (first, before) = peer.offer().await?;
        // Complete signaling so a new offer starts a new ICE generation.
        other
            .set_remote_description(peer.pc.local_description().await.unwrap())
            .await?;
        let answer = other.create_answer(None).await?;
        other.set_local_description(answer.clone()).await?;
        peer.pc.set_remote_description(answer).await?;
        peer.pc.restart_ice().await?;
        let (second, after) = peer.offer().await?;
        let ufrag = |s: &str| {
            s.lines()
                .find_map(|l| l.strip_prefix("a=ice-ufrag:"))
                .unwrap()
                .to_owned()
        };
        assert_ne!(ufrag(&before), ufrag(&after));
        for (candidates, sdp) in [(first, before), (second, after)] {
            let host = udp_host(&candidates, 0);
            assert_eq!(host.address, EXTERNAL_IP);
            assert!(sdp.contains(&format!("{EXTERNAL_IP} {} typ host", host.port)));
            assert!(!sdp.contains("127.0.0.1"));
        }
        peer.pc.close().await?;
        other.close().await?;
        Ok(())
    })
}

#[test]
fn shared_udp_mux_keeps_mappings_per_connection() -> Result<()> {
    block_on(async {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0")?;
        let port = socket.local_addr()?.port();
        let mux = UdpMuxDefault::new(runtime(), socket, rtc::crypto::default_provider()?)?;
        let builder = |ip| {
            PeerConnectionBuilder::new()
                .with_udp_mux(mux.clone())
                .with_setting_engine(mapping(ip, RTCIceCandidateType::Host).build())
        };
        let mut first = build_peer(builder(EXTERNAL_IP)).await?;
        let mut second = build_peer(builder("203.0.113.2")).await?;
        for (peer, ip) in [(&mut first, EXTERNAL_IP), (&mut second, "203.0.113.2")] {
            let (candidates, sdp) = peer.offer().await?;
            let host = udp_host(&candidates, 0);
            assert_eq!(host.address, ip);
            assert_eq!(host.port, port);
            assert!(sdp.contains(&format!("{ip} {port} typ host")));
            assert!(!sdp.contains("127.0.0.1"));
        }
        first.pc.close().await?;
        second.pc.close().await?;
        mux.close();
        Ok(())
    })
}

#[test]
fn mdns_and_srflx_do_not_expose_the_local_ip() -> Result<()> {
    block_on(async {
        let settings = mapping(EXTERNAL_IP, RTCIceCandidateType::Srflx)
            .with_multicast_dns_mode(MulticastDnsMode::QueryAndGather)
            .with_multicast_dns_local_ip(Some("127.0.0.1".parse()?));
        let (candidates, sdp) = gather("127.0.0.1:0", settings).await?;
        let host = udp_host(&candidates, 1);
        assert!(host.address.ends_with(".local"));
        let mapped = candidates
            .iter()
            .find(|c| c.typ == RTCIceCandidateType::Srflx)
            .unwrap();
        assert_eq!(mapped.address, EXTERNAL_IP);
        assert_eq!(mapped.port, host.port);
        assert_eq!(mapped.related_address, "0.0.0.0");
        assert_eq!(mapped.related_port, 9);
        assert!(!sdp.contains("127.0.0.1"), "{sdp}");
        assert!(sdp.contains("typ srflx raddr 0.0.0.0 rport 9"), "{sdp}");
        // Chrome rejects a description with a `tcptype` in a candidate that is not for TCP.
        let active = sdp.lines().find(|l| l.contains("tcptype active")).unwrap();
        assert!(
            active.contains(" tcp ") && active.contains(".local 9 "),
            "{active}"
        );
        Ok(())
    })
}
