//! A data channel without an SCTP stream fails, and the error says so (W3C webrtc-pc, "announcing a
//! data channel as open" and section 11).
//!
//! `tests/dtls_versions.rs` has the other error of a data channel: that of a failed transport.

use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use std::time::Duration;
use webrtc::data_channel::{DataChannelEvent, RTCDataChannelInit, RTCDataChannelState};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCErrorDetailType,
    RTCIceGatheringState, SettingEngineBuilder,
};
use webrtc::runtime::{Receiver, Sender, channel};

mod common;
use common::{block_on, runtime, timeout};

const LIMIT: Duration = Duration::from_secs(15);

struct Handler(Sender<()>);

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.0.try_send(());
        }
    }
}

/// A peer that takes four streams.
async fn peer() -> Result<(impl PeerConnection, Receiver<()>)> {
    let (gathered_tx, gathered) = channel(1);
    let settings = SettingEngineBuilder::new().with_sctp_max_inbound_streams(4);
    let pc = PeerConnectionBuilder::new()
        .with_handler(Arc::new(Handler(gathered_tx)))
        .with_runtime(runtime())
        .with_setting_engine(settings.build())
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await?;
    Ok((pc, gathered))
}

#[test]
fn a_channel_without_a_stream_fails() {
    block_on(run()).unwrap();
}

async fn run() -> Result<()> {
    let (offerer, mut offerer_gathered) = peer().await?;
    let (answerer, mut answerer_gathered) = peer().await?;
    let open = offerer.create_data_channel("open", None).await?;
    let mut options = RTCDataChannelInit::default();
    options.negotiated = Some(100);
    let failed = offerer.create_data_channel("failed", Some(options)).await?;

    let offer = offerer.create_offer(None).await?;
    offerer.set_local_description(offer).await?;
    timeout(LIMIT, offerer_gathered.recv()).await?;
    let offer = offerer.local_description().await.context("no offer")?;
    answerer.set_remote_description(offer).await?;
    let answer = answerer.create_answer(None).await?;
    answerer.set_local_description(answer).await?;
    timeout(LIMIT, answerer_gathered.recv()).await?;
    let answer = answerer.local_description().await.context("no answer")?;
    offerer.set_remote_description(answer).await?;

    let event = timeout(LIMIT, failed.poll()).await?;
    let Some(DataChannelEvent::OnError(error)) = event else {
        anyhow::bail!("got {event:?}");
    };
    ensure!(
        error.error_detail == RTCErrorDetailType::DataChannelFailure,
        "{error}"
    );
    ensure!(!error.message.is_empty());
    let event = timeout(LIMIT, failed.poll()).await?;
    ensure!(
        matches!(event, Some(DataChannelEvent::OnClose)),
        "got {event:?}"
    );

    // The other channel opens all the same.
    let event = timeout(LIMIT, open.poll()).await?;
    ensure!(
        matches!(event, Some(DataChannelEvent::OnOpen)),
        "got {event:?}"
    );
    ensure!(open.ready_state().await? == RTCDataChannelState::Open);

    offerer.close().await?;
    answerer.close().await?;
    Ok(())
}
