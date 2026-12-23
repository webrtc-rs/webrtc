//! Which DTLS version two async peers use, by `SettingEngineBuilder::with_dtls_*`, and what the
//! application sees if the handshake fails.
//!
//! Only names of `webrtc` are used, so this also checks that an application needs no `rtc`
//! dependency to choose the versions and the key exchange.

#![cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]

use anyhow::{Context, Result, ensure};
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit};
use webrtc::peer_connection::DtlsVersion::{self, V1_2, V1_3};
use webrtc::peer_connection::NamedCurve::{self, P256, X25519, X25519MlKem768};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCErrorDetailType,
    RTCIceGatheringState, RTCPeerConnectionState, RTCSessionDescription, RTCStatsReportEntry,
    SettingEngineBuilder, StatsSelector,
};
use webrtc::runtime::{Receiver, Sender, channel};

mod common;
use common::{block_on, runtime, timeout};

type Range = Option<(DtlsVersion, DtlsVersion)>;
const DEFAULT: Range = None;
const ONLY_12: Range = Some((V1_2, V1_2));
const ONLY_13: Range = Some((V1_3, V1_3));
const BOTH: Range = Some((V1_2, V1_3));

/// What the statistics report as `tlsVersion`.
const DTLS12: &str = "FEFD";
const DTLS13: &str = "FEFC";

const LIMIT: Duration = Duration::from_secs(20);

struct Handler {
    gathered: Sender<()>,
    states: Sender<RTCPeerConnectionState>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.states.try_send(state);
    }
}

struct Peer {
    pc: Box<dyn PeerConnection>,
    dc: Arc<dyn DataChannel>,
    gathered: Receiver<()>,
    states: Receiver<RTCPeerConnectionState>,
}

impl Peer {
    async fn new(range: Range, groups: &[NamedCurve]) -> Result<Self> {
        let mut settings = SettingEngineBuilder::new()
            .with_dtls_named_curves(groups.to_vec())
            // Only a handshake that loses datagrams gets to the second one.
            .with_dtls_flight_interval(Duration::from_millis(200))
            .with_dtls_maximum_retransmit_number(2);
        if let Some((min, max)) = range {
            settings = settings.with_dtls_version_range(min, max);
        }
        let (gathered_tx, gathered) = channel(1);
        let (states_tx, states) = channel(16);
        let pc = PeerConnectionBuilder::new()
            .with_setting_engine(settings.build())
            .with_handler(Arc::new(Handler {
                gathered: gathered_tx,
                states: states_tx,
            }))
            .with_runtime(runtime())
            .with_udp_addrs(vec!["127.0.0.1:0".to_owned()])
            .build()
            .await?;
        let negotiated = RTCDataChannelInit::default().with_negotiated(0);
        let dc = pc.create_data_channel("data", Some(negotiated)).await?;
        Ok(Self {
            pc: Box::new(pc),
            dc,
            gathered,
            states,
        })
    }

    /// Sets the description and gives it with the candidates.
    async fn set_local(&mut self, description: RTCSessionDescription) -> Result<String> {
        self.pc.set_local_description(description).await?;
        timeout(LIMIT, self.gathered.recv()).await?;
        let description = self.pc.local_description().await;
        Ok(description.context("no local description")?.sdp)
    }

    async fn reach(&mut self, expected: RTCPeerConnectionState) -> Result<()> {
        timeout(LIMIT, async {
            while let Some(state) = self.states.recv().await {
                if state == expected {
                    return Ok(());
                }
            }
            anyhow::bail!("no more states")
        })
        .await
        .with_context(|| format!("not {expected} in time"))?
    }

    async fn tls_version(&self) -> Option<String> {
        let report = self.pc.get_stats(Instant::now(), StatsSelector::None).await;
        report.iter().find_map(|entry| match entry {
            RTCStatsReportEntry::Transport(transport) => transport.tls_version.clone(),
            _ => None,
        })
    }

    /// The next event of the data channel.
    async fn event(&self) -> Result<DataChannelEvent> {
        timeout(LIMIT, self.dc.poll())
            .await?
            .context("no more events")
    }

    /// Checks that the application is told that the connection has failed.
    async fn assert_failed(&mut self) -> Result<()> {
        self.reach(RTCPeerConnectionState::Failed).await?;
        let sctp = self.pc.sctp().await.context("no SCTP transport")?;
        let state = sctp.transport().state().await?;
        ensure!(state.to_string() == "failed", "the transport is {state}");
        let event = self.event().await?;
        let DataChannelEvent::OnError(error) = event else {
            anyhow::bail!("got {event:?}");
        };
        // The transport of the channel was closed with an error.
        ensure!(
            error.error_detail == RTCErrorDetailType::SctpFailure,
            "{error}"
        );
        let event = self.event().await?;
        ensure!(matches!(event, DataChannelEvent::OnClose), "got {event:?}");
        Ok(())
    }
}

/// Exchanges the descriptions, after `change` has had them.
async fn signal(
    offerer: &mut Peer,
    answerer: &mut Peer,
    change: impl Fn(String) -> String,
) -> Result<()> {
    let offer = offerer.pc.create_offer(None).await?;
    let offer = change(offerer.set_local(offer).await?);
    let offer = RTCSessionDescription::offer(offer)?;
    answerer.pc.set_remote_description(offer).await?;
    let answer = answerer.pc.create_answer(None).await?;
    let answer = change(answerer.set_local(answer).await?);
    let answer = RTCSessionDescription::answer(answer)?;
    offerer.pc.set_remote_description(answer).await?;
    Ok(())
}

/// Connects two peers, sends a message each way, and checks the version that both report.
async fn assert_uses(version: &str, ranges: [Range; 2], groups: [&[NamedCurve]; 2]) -> Result<()> {
    let mut offerer = Peer::new(ranges[0], groups[0]).await?;
    let mut answerer = Peer::new(ranges[1], groups[1]).await?;
    signal(&mut offerer, &mut answerer, |sdp| sdp).await?;
    for peer in [&mut offerer, &mut answerer] {
        peer.reach(RTCPeerConnectionState::Connected).await?;
        let event = peer.event().await?;
        ensure!(matches!(event, DataChannelEvent::OnOpen), "got {event:?}");
        peer.dc.send_text("hello").await?;
    }
    for peer in [&offerer, &answerer] {
        let DataChannelEvent::OnMessage(message) = peer.event().await? else {
            anyhow::bail!("not a message");
        };
        ensure!(&message.data[..] == b"hello", "got {message:?}");
        let used = peer.tls_version().await;
        ensure!(used.as_deref() == Some(version), "uses {used:?}");
    }
    offerer.pc.close().await?;
    answerer.pc.close().await?;
    Ok(())
}

#[test]
fn peers_use_the_highest_version_in_common() -> Result<()> {
    block_on(async {
        for (ranges, version) in [
            ([DEFAULT, DEFAULT], DTLS13),
            ([DEFAULT, ONLY_12], DTLS12),
            ([ONLY_12, DEFAULT], DTLS12),
            ([ONLY_12, ONLY_12], DTLS12),
            ([BOTH, BOTH], DTLS13),
            ([ONLY_13, BOTH], DTLS13),
            ([BOTH, ONLY_13], DTLS13),
            ([ONLY_13, ONLY_13], DTLS13),
        ] {
            assert_uses(version, ranges, [&[], &[]])
                .await
                .with_context(|| format!("{ranges:?}"))?;
        }
        Ok(())
    })
}

/// If a peer allows nothing else, a connection proves that it uses the post-quantum key exchange.
#[test]
fn peers_use_the_post_quantum_key_exchange() -> Result<()> {
    const ONLY_HYBRID: &[NamedCurve] = &[X25519MlKem768];
    const PREFERS_HYBRID: &[NamedCurve] = &[X25519MlKem768, X25519, P256];
    block_on(async {
        for groups in [
            [ONLY_HYBRID, ONLY_HYBRID],
            [ONLY_HYBRID, PREFERS_HYBRID],
            [ONLY_HYBRID, &[]],
            [&[], ONLY_HYBRID],
        ] {
            assert_uses(DTLS13, [BOTH, BOTH], groups)
                .await
                .with_context(|| format!("{groups:?}"))?;
        }
        // DTLS 1.2 leaves it out.
        assert_uses(DTLS12, [BOTH, ONLY_12], [PREFERS_HYBRID, PREFERS_HYBRID]).await
    })
}

#[test]
fn peers_without_a_common_version_fail() -> Result<()> {
    block_on(async {
        for ranges in [[ONLY_12, ONLY_13], [ONLY_13, ONLY_12]] {
            let mut offerer = Peer::new(ranges[0], &[]).await?;
            let mut answerer = Peer::new(ranges[1], &[]).await?;
            signal(&mut offerer, &mut answerer, |sdp| sdp).await?;
            for peer in [&mut offerer, &mut answerer] {
                peer.assert_failed()
                    .await
                    .with_context(|| format!("{ranges:?}"))?;
                peer.pc.close().await?;
            }
        }
        Ok(())
    })
}

/// The driver has to outlive a handshake that times out, to say so and to close the connection.
#[test]
fn a_handshake_without_an_answer_fails() -> Result<()> {
    block_on(async {
        for range in [ONLY_12, BOTH] {
            let mut offerer = Peer::new(range, &[]).await?;
            let mut answerer = Peer::new(range, &[]).await?;
            let relay = UdpSocket::bind("127.0.0.1:0")?;
            let port = relay.local_addr()?.port();
            std::thread::spawn(move || forward_all_but_dtls(&relay));
            signal(&mut offerer, &mut answerer, |sdp| {
                with_candidate_port(&sdp, port)
            })
            .await?;
            // The answerer is the client, so it is the one that waits for an answer.
            answerer
                .assert_failed()
                .await
                .with_context(|| format!("{range:?}"))?;
            answerer.pc.close().await?;
            offerer.pc.close().await?;
        }
        Ok(())
    })
}

/// Forwards between the first two peers that send something, except for DTLS (RFC 7983 §7).
fn forward_all_but_dtls(relay: &UdpSocket) {
    let mut peers: Vec<SocketAddr> = vec![];
    let mut buffer = [0; 2048];
    while let Ok((len, from)) = relay.recv_from(&mut buffer) {
        if !peers.contains(&from) {
            peers.push(from);
        }
        if (20..=63).contains(&buffer[0]) {
            continue;
        }
        if let Some(to) = peers.iter().find(|peer| **peer != from) {
            let _ = relay.send_to(&buffer[..len], to);
        }
    }
}

/// Puts this port in all candidates.
fn with_candidate_port(sdp: &str, port: u16) -> String {
    sdp.lines()
        .map(|line| {
            let mut fields: Vec<_> = line.split(' ').map(str::to_owned).collect();
            if line.starts_with("a=candidate:") {
                fields[5] = port.to_string();
            }
            fields.join(" ") + "\r\n"
        })
        .collect()
}
