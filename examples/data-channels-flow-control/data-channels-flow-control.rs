//! Data Channels Flow Control Example
//!
//! Demonstrates flow control via `OnBufferedAmountHigh` / `OnBufferedAmountLow` events.
//! Two in-process peer connections are created: a requester that sends data as fast as
//! possible and a responder that measures throughput.
//!
//! When the send buffer exceeds MAX_BUFFERED_AMOUNT the sender pauses; it resumes once
//! the buffer drains below BUFFERED_AMOUNT_LOW_THRESHOLD.
//!
//! `--role requester` or `--role responder` runs only that side and exchanges its SDP as
//! base64 through stdin and stdout, so another peer, such as a browser, takes the other side.

use bytes::BytesMut;
use clap::Parser;
use env_logger::Target;
use futures::FutureExt;
use std::fs::OpenOptions;
use std::io::Write;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit};
use webrtc::peer_connection::{
    MediaEngine, RTCConfigurationBuilder, RTCIceGatheringState, RTCPeerConnectionState,
    RTCSessionDescription, Registry, register_default_interceptors,
};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, SettingEngineBuilder,
};
use webrtc::runtime::{Receiver, Runtime, Sender, channel};

#[path = "../common/mod.rs"]
mod common;
use common::block_on;
use common::runtime;

// Match pion's data-channels-flow-control example so throughput is comparable:
// pause the sender once ~1 MB is buffered, resume below 512 KB. (The previous
// 100 MB high-water mark let a fast sender flood the SCTP send buffer and starve
// the driver on cooperatively-scheduled runtimes such as smol.)
const BUFFERED_AMOUNT_LOW_THRESHOLD: u32 = 512 * 1024; // 512 KB
const BUFFERED_AMOUNT_HIGH_THRESHOLD: u32 = 1024 * 1024; // 1 MB

// ── Requester handler ────────────────────────────────────────────────────────

#[derive(Clone)]
struct RequesterHandler {
    gather_complete_tx: Sender<()>,
    done_tx: Sender<()>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for RequesterHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        println!("[requester] Connection state: {state}");
        if state == RTCPeerConnectionState::Failed {
            let _ = self.done_tx.try_send(());
        }
    }
}

// ── Responder handler ────────────────────────────────────────────────────────

#[derive(Clone)]
struct ResponderHandler {
    runtime: Arc<dyn Runtime>,
    gather_complete_tx: Sender<()>,
    done_tx: Sender<()>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for ResponderHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        println!("[responder] Connection state: {state}");
        if state == RTCPeerConnectionState::Failed {
            let _ = self.done_tx.try_send(());
        }
    }

    async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
        let done_tx = self.done_tx.clone();
        // Must spawn: returning from on_data_channel unblocks the driver;
        // awaiting poll() here would stall it.
        self.runtime.spawn(Box::pin(async move {
            // ── perf harness (env-controlled, off by default) ─────────────────
            // FLOW_WARMUP_MB: don't start the clock until N MB have arrived (skip ramp).
            // FLOW_STOP_MB:   after N measured MB, print a FINAL line and exit so
            //                 `perf stat` gets a clean, deterministic, bounded run.
            let warmup_bytes = std::env::var("FLOW_WARMUP_MB")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .map(|mb| mb * 1024 * 1024);
            let stop_bytes = std::env::var("FLOW_STOP_MB")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .map(|mb| mb * 1024 * 1024);
            let mut measure_start: Option<Instant> = None;
            let mut measure_start_bytes: usize = 0;
            // ──────────────────────────────────────────────────────────────────

            let mut total_bytes: usize = 0;
            let mut last_bytes: usize = 0;
            let mut period_start = Instant::now();

            while let Some(event) = data_channel.poll().await {
                match event {
                    DataChannelEvent::OnOpen => {
                        println!("[responder] Data channel open — measuring throughput...");
                        period_start = Instant::now();
                    }
                    DataChannelEvent::OnMessage(msg) => {
                        total_bytes += msg.data.len();

                        // Start the measurement clock once past the warmup threshold.
                        if measure_start.is_none() && warmup_bytes.is_none_or(|w| total_bytes >= w)
                        {
                            let now = Instant::now();
                            measure_start = Some(now);
                            measure_start_bytes = total_bytes;
                            last_bytes = total_bytes;
                            period_start = now;
                        }

                        // Deterministic stop for `perf stat`: exit after N measured MB.
                        if let (Some(start), Some(stop)) = (measure_start, stop_bytes)
                            && total_bytes - measure_start_bytes >= stop
                        {
                            let secs = start.elapsed().as_secs_f64();
                            let measured = total_bytes - measure_start_bytes;
                            let mbps = (measured * 8) as f64 / secs / (1024.0 * 1024.0);
                            println!(
                                "FINAL {:.3} Mbps over {} MB in {:.3}s",
                                mbps,
                                measured / (1024 * 1024),
                                secs
                            );
                            let _ = done_tx.try_send(());
                            break;
                        }

                        // Print once per second (only while measuring).
                        if measure_start.is_some() {
                            let now = Instant::now();
                            if now.duration_since(period_start) >= Duration::from_secs(1) {
                                let elapsed = now.duration_since(period_start);
                                let bps =
                                    ((total_bytes - last_bytes) * 8) as f64 / elapsed.as_secs_f64();
                                println!(
                                    "Throughput is about {:.03} Mbps",
                                    bps / (1024.0 * 1024.0)
                                );
                                last_bytes = total_bytes;
                                period_start = now;
                            }
                        }
                    }
                    DataChannelEvent::OnClose => {
                        let _ = done_tx.try_send(());
                        break;
                    }
                    _ => {}
                }
            }
        }));
    }
}

// ── Entry point ──────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(name = "data-channels")]
#[command(author = "Rusty Rain <y@liu.mx>")]
#[command(version = "0.0.0")]
#[command(about = "An example of Data-Channels", long_about = None)]
struct Cli {
    #[arg(short, long)]
    debug: bool,
    #[arg(short, long, default_value_t = format!("INFO"))]
    log_level: String,
    #[arg(short, long, default_value_t = format!(""))]
    output_log_file: String,
    /// Run only one side and exchange its SDP as base64 through stdin and
    /// stdout, so another peer can take the other side. Both sides run in
    /// this process by default.
    #[arg(long, value_parser = ["requester", "responder"])]
    role: Option<String>,
    /// The versions of DTLS to allow.
    #[arg(long, value_enum, default_value_t)]
    dtls: signal::DtlsVersions,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let output_log_file = cli.output_log_file;
    let log_level = log::LevelFilter::from_str(&cli.log_level)?;
    if cli.debug {
        env_logger::Builder::new()
            .target(if !output_log_file.is_empty() {
                Target::Pipe(Box::new(
                    OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(output_log_file)?,
                ))
            } else {
                Target::Stdout
            })
            .format(|buf, record| {
                writeln!(
                    buf,
                    "{}:{} [{}] {} - {}",
                    record.file().unwrap_or("unknown"),
                    record.line().unwrap_or(0),
                    record.level(),
                    chrono::Local::now().format("%H:%M:%S.%6f"),
                    record.args()
                )
            })
            .filter(None, log_level)
            .init();
    }

    block_on(async_main(cli.role, cli.dtls))
}

/// Print a local description as one base64 line.
fn print_description(desc: &RTCSessionDescription) -> anyhow::Result<()> {
    println!("{}", signal::encode(&serde_json::to_string(desc)?));
    Ok(())
}

/// Read a base64 remote description from stdin.
fn read_description() -> anyhow::Result<RTCSessionDescription> {
    let line = signal::must_read_stdin()?;
    Ok(serde_json::from_str(&signal::decode(&line)?)?)
}

async fn async_main(role: Option<String>, dtls: signal::DtlsVersions) -> anyhow::Result<()> {
    let (done_tx, done_rx) = channel::<()>(1);
    let (ctrlc_tx, ctrlc_rx) = channel::<()>(1);
    ctrlc::set_handler(move || {
        let _ = ctrlc_tx.try_send(());
    })?;

    let runtime = runtime();

    // Opt into the dedicated per-connection reactor thread (issue #101) via env.
    let dedicated_reactor = std::env::var("FLOW_DEDICATED_REACTOR").is_ok();
    let dedicated_reactor_pool_size = if dedicated_reactor { 1 } else { 0 };

    // In-process peers talk over loopback; a single side must be reachable by its remote peer.
    let udp_addrs = vec![
        if role.is_some() {
            "0.0.0.0:0"
        } else {
            "127.0.0.1:0"
        }
        .to_string(),
    ];
    let mut peers = vec![];

    if role.as_deref() == Some("responder") {
        let (resp_gather_tx, mut resp_gather_rx) = channel::<()>(1);
        let responder = build_responder(
            runtime.clone(),
            resp_gather_tx,
            done_tx.clone(),
            udp_addrs,
            dedicated_reactor_pool_size,
            dtls,
        )
        .await?;
        responder
            .set_remote_description(read_description()?)
            .await?;
        let answer = responder.create_answer(None).await?;
        responder.set_local_description(answer).await?;
        resp_gather_rx.recv().await;
        let answer_sdp = responder
            .local_description()
            .await
            .ok_or_else(|| anyhow::anyhow!("responder has no local description"))?;
        print_description(&answer_sdp)?;
        peers.push(Box::new(responder) as Box<dyn PeerConnection>);
        return wait_and_close(done_rx, ctrlc_rx, peers).await;
    }

    // ── Build requester peer connection ──────────────────────────────────────
    let (req_gather_tx, mut req_gather_rx) = channel::<()>(1);
    let mut req_media = MediaEngine::default();
    req_media.register_default_codecs()?;
    let req_registry = register_default_interceptors(Registry::new(), &mut req_media)?;

    let requester = PeerConnectionBuilder::new()
        .with_setting_engine(
            SettingEngineBuilder::new()
                .with_dtls_version_range(dtls.min_version(), dtls.max_version())
                .build(),
        )
        .with_configuration(RTCConfigurationBuilder::new().build())
        .with_media_engine(req_media)
        .with_interceptor_registry(req_registry)
        .with_handler(Arc::new(RequesterHandler {
            gather_complete_tx: req_gather_tx,
            done_tx: done_tx.clone(),
        }))
        .with_runtime(runtime.clone())
        .with_udp_addrs(udp_addrs.clone())
        .with_dedicated_reactor_pool_size(dedicated_reactor_pool_size)
        .build()
        .await?;

    // Create data channel (unordered, no retransmits — maximises raw throughput)
    let dc = requester
        .create_data_channel(
            "data",
            Some(
                RTCDataChannelInit::default()
                    .with_ordered(false)
                    .with_max_retransmits(0),
            ),
        )
        .await?;

    // Configure flow-control thresholds
    dc.set_buffered_amount_low_threshold(BUFFERED_AMOUNT_LOW_THRESHOLD)
        .await?;
    dc.set_buffered_amount_high_threshold(BUFFERED_AMOUNT_HIGH_THRESHOLD)
        .await?;

    // Single-task flow-control loop.
    //
    // Both event-polling and sending live in the same spawned task, so flow-control
    // state is a plain local `bool` — no cross-task AtomicBool or Notify needed.
    //
    //  • not open yet  → block on poll(), waiting for OnOpen
    //  • open, running → select! { event from poll() | send one 32 KB chunk }
    //  • open, paused  → block on poll(), waiting for OnBufferedAmountLow
    {
        runtime.spawn(Box::pin(async move {
            let buf = BytesMut::from(vec![0u8; 1024].as_slice());
            let mut dc_open = false;
            let mut paused = false;

            loop {
                if dc_open && !paused {
                    futures::select! {
                        maybe_event = dc.poll().fuse() => {
                            match maybe_event {
                                Some(DataChannelEvent::OnBufferedAmountHigh) => {
                                    println!("[requester] Data channel 1 OnBufferedAmountHigh...");
                                    paused = true;
                                }
                                Some(DataChannelEvent::OnBufferedAmountLow) => {
                                    if paused {
                                        println!("[requester] Data channel 1 OnBufferedAmountLow...");
                                    }
                                    paused = false;
                                }
                                Some(DataChannelEvent::OnClose) | None => break,
                                _ => {}
                            }
                        }
                        result = dc.send(buf.clone()).fuse() => {
                            if result.is_err() {
                                // skip error Err(Other("Full(WriteNotify)"))
                            }
                        }
                    }
                } else {
                    match dc.poll().await {
                        Some(DataChannelEvent::OnOpen) => {
                            println!("[requester] Data channel open — sending at full speed...");
                            dc_open = true;
                        }
                        Some(DataChannelEvent::OnBufferedAmountHigh) => {
                            println!("[requester] Data channel 2 OnBufferedAmountHigh...");
                            paused = true;
                        }
                        Some(DataChannelEvent::OnBufferedAmountLow) => {
                            if paused {
                                println!("[requester] Data channel 2 OnBufferedAmountLow...");
                            }
                            paused = false;
                        }
                        Some(DataChannelEvent::OnClose) | None => break,
                        _ => {}
                    }
                }
            }
        }));
    }

    // Create offer and wait for ICE gathering to complete
    let offer = requester.create_offer(None).await?;
    requester.set_local_description(offer).await?;
    req_gather_rx.recv().await;
    let offer_sdp = requester
        .local_description()
        .await
        .ok_or_else(|| anyhow::anyhow!("requester has no local description"))?;

    if role.is_some() {
        print_description(&offer_sdp)?;
        requester
            .set_remote_description(read_description()?)
            .await?;
        peers.push(Box::new(requester) as Box<dyn PeerConnection>);
        return wait_and_close(done_rx, ctrlc_rx, peers).await;
    }

    // ── Build responder peer connection ──────────────────────────────────────
    let (resp_gather_tx, mut resp_gather_rx) = channel::<()>(1);
    let responder = build_responder(
        runtime.clone(),
        resp_gather_tx,
        done_tx.clone(),
        udp_addrs,
        dedicated_reactor_pool_size,
        dtls,
    )
    .await?;

    // In-process signaling: set the offer, create an answer, wait for ICE
    responder.set_remote_description(offer_sdp).await?;
    let answer = responder.create_answer(None).await?;
    responder.set_local_description(answer).await?;
    resp_gather_rx.recv().await;
    let answer_sdp = responder
        .local_description()
        .await
        .ok_or_else(|| anyhow::anyhow!("responder has no local description"))?;

    // Complete the offer/answer exchange
    requester.set_remote_description(answer_sdp).await?;
    peers.push(Box::new(requester));
    peers.push(Box::new(responder));
    wait_and_close(done_rx, ctrlc_rx, peers).await
}

async fn build_responder(
    runtime: Arc<dyn Runtime>,
    gather_complete_tx: Sender<()>,
    done_tx: Sender<()>,
    udp_addrs: Vec<String>,
    dedicated_reactor_pool_size: usize,
    dtls: signal::DtlsVersions,
) -> anyhow::Result<impl PeerConnection> {
    let mut resp_media = MediaEngine::default();
    resp_media.register_default_codecs()?;
    let resp_registry = register_default_interceptors(Registry::new(), &mut resp_media)?;

    Ok(PeerConnectionBuilder::new()
        .with_setting_engine(
            SettingEngineBuilder::new()
                .with_dtls_version_range(dtls.min_version(), dtls.max_version())
                .build(),
        )
        .with_configuration(RTCConfigurationBuilder::new().build())
        .with_media_engine(resp_media)
        .with_interceptor_registry(resp_registry)
        .with_handler(Arc::new(ResponderHandler {
            runtime: runtime.clone(),
            gather_complete_tx,
            done_tx,
        }))
        .with_runtime(runtime)
        .with_udp_addrs(udp_addrs)
        .with_dedicated_reactor_pool_size(dedicated_reactor_pool_size)
        .build()
        .await?)
}

async fn wait_and_close(
    mut done_rx: Receiver<()>,
    mut ctrlc_rx: Receiver<()>,
    peers: Vec<Box<dyn PeerConnection>>,
) -> anyhow::Result<()> {
    println!("Press ctrl-c to stop");
    futures::select! {
        _ = done_rx.recv().fuse() => {
            println!("Peer connection failed or data channel closed.");
        }
        _ = ctrlc_rx.recv().fuse() => {
            println!();
        }
    }

    for peer in peers {
        peer.close().await?;
    }

    Ok(())
}
