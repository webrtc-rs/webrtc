//! `SettingEngineBuilder::with_nat_1to1_ips` changes the candidates a peer connection gathers
//! (#985).

use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceCandidate,
    RTCIceCandidateType, RTCIceGatheringState, RTCPeerConnectionIceEvent, SettingEngineBuilder,
};
use webrtc::runtime::{Mutex, Sender, channel};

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

/// Gathers on a loopback socket with `ips` mapped as `candidate_type`, and returns the
/// candidates announced and the local description.
async fn gather(
    ips: &[&str],
    candidate_type: RTCIceCandidateType,
) -> Result<(Vec<RTCIceCandidate>, String)> {
    let candidates = Arc::new(Mutex::new(vec![]));
    let (complete_tx, mut complete_rx) = channel(1);
    let pc = PeerConnectionBuilder::new()
        .with_handler(Arc::new(Gathering {
            candidates: candidates.clone(),
            complete_tx,
        }))
        .with_setting_engine(
            SettingEngineBuilder::new()
                .with_nat_1to1_ips(
                    ips.iter().map(|ip| ip.to_string()).collect(),
                    candidate_type,
                )
                .build(),
        )
        .with_runtime(runtime())
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await?;
    let _dc = pc.create_data_channel("nat", None).await?;
    let offer = pc.create_offer(None).await?;
    pc.set_local_description(offer).await?;
    timeout(Duration::from_secs(10), complete_rx.recv())
        .await?
        .expect("gathering never completed");
    let sdp = pc
        .local_description()
        .await
        .expect("a local description")
        .sdp;
    pc.close().await?;
    let candidates = candidates.lock().await.clone();
    Ok((candidates, sdp))
}

#[test]
fn host_candidates_are_advertised_at_the_external_ip() -> Result<()> {
    block_on(async {
        let (candidates, sdp) = gather(&[EXTERNAL_IP], RTCIceCandidateType::Host).await?;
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
        let (candidates, _) = gather(&[EXTERNAL_IP], RTCIceCandidateType::Srflx).await?;
        let host = candidates
            .iter()
            .find(|c| c.typ == RTCIceCandidateType::Host)
            .expect("a host candidate");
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
