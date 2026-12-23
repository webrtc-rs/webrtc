//! A third-party async runtime plugged into `webrtc`.
//!
//! This example implements [`webrtc::runtime::Runtime`] over `async-executor` +
//! `async-io` — neither tokio nor smol — to demonstrate that the runtime abstraction is
//! genuinely pluggable. It is the acceptance test for that design:
//!
//! ```text
//! cargo run --no-default-features --example custom-runtime
//! ```
//!
//! Building with **neither** `runtime-tokio` nor `runtime-smol` proves nothing in the
//! library is hard-wired to a built-in runtime. All that is required is:
//!
//! * one `impl Runtime` (8 methods), plus
//! * the three socket traits, then
//! * `PeerConnectionBuilder::with_runtime(Arc::new(MyRuntime::new()))`
//!
//! No `#[cfg]` edits, no fork, and no changes to library internals. Because the runtime is
//! injected per connection, a process can run some connections on this runtime and others
//! on a different one.
//!
//! With `--answer`, the example then answers a base64 offer read from stdin with a peer
//! connection on the custom runtime, prints its base64 answer, and echoes every data channel
//! message back until the remote peer closes the connection. The connection needs a crypto
//! provider, so this mode needs one of the `crypto-*` features (the default build has one).
//! `--dtls dtls12|dtls13|both` sets the versions of DTLS to allow, DTLS 1.2 by default.

mod my_runtime;

use clap::Parser;
use std::sync::Arc;
use std::time::Duration;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState, RTCSessionDescription, SettingEngineBuilder,
};
use webrtc::runtime::{Runtime, Sender, channel};

// ── Answering a remote peer ───────────────────────────────────────────────────

struct EchoHandler {
    runtime: Arc<dyn Runtime>,
    gather_tx: Sender<()>,
    done_tx: Sender<()>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for EchoHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_tx.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        println!("peer connection state: {state}");
        if matches!(
            state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            let _ = self.done_tx.try_send(());
        }
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let name = self.runtime.name();
        // Echo on the custom runtime, like everything else this connection does.
        self.runtime.spawn(Box::pin(async move {
            let label = dc.label().await.unwrap_or_default();
            while let Some(event) = dc.poll().await {
                match event {
                    DataChannelEvent::OnOpen => {
                        println!("data channel '{label}' open on {name}");
                    }
                    DataChannelEvent::OnMessage(msg) => {
                        let text = String::from_utf8_lossy(&msg.data).into_owned();
                        println!("data channel '{label}' got '{text}'");
                        let echo = format!("echo from {name}: {text}");
                        if let Err(err) = dc.send_text(&echo).await {
                            println!("data channel '{label}' echo failed: {err}");
                        }
                    }
                    DataChannelEvent::OnClose => break,
                    _ => {}
                }
            }
            println!("data channel '{label}' closed");
        }));
    }
}

/// Answer the offer on stdin with a peer connection on `runtime`, and run until it ends.
async fn answer(runtime: Arc<dyn Runtime>, dtls: signal::DtlsVersions) -> anyhow::Result<()> {
    let (gather_tx, mut gather_rx) = channel::<()>(1);
    let (done_tx, mut done_rx) = channel::<()>(1);
    let pc = PeerConnectionBuilder::new()
        .with_setting_engine(
            SettingEngineBuilder::new()
                .with_dtls_version_range(dtls.min_version(), dtls.max_version())
                .build(),
        )
        .with_handler(Arc::new(EchoHandler {
            runtime: runtime.clone(),
            gather_tx,
            done_tx,
        }))
        .with_runtime(runtime)
        .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
        .build()
        .await?;

    let line = signal::must_read_stdin()?;
    let offer: RTCSessionDescription = serde_json::from_str(&signal::decode(&line)?)?;
    pc.set_remote_description(offer).await?;
    let answer = pc.create_answer(None).await?;
    pc.set_local_description(answer).await?;
    gather_rx.recv().await;
    let local = pc
        .local_description()
        .await
        .ok_or_else(|| anyhow::anyhow!("no local description"))?;
    println!("{}", signal::encode(&serde_json::to_string(&local)?));

    done_rx.recv().await;
    pc.close().await?;
    println!("answer done");
    Ok(())
}

// ── Demonstration ─────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(name = "custom-runtime")]
#[command(about = "A third-party async runtime plugged into webrtc")]
struct Cli {
    /// Answer an offer from stdin on the custom runtime.
    #[arg(long)]
    answer: bool,
    /// The versions of DTLS to allow.
    #[arg(long, value_enum, default_value_t)]
    dtls: signal::DtlsVersions,
}

fn main() {
    let cli = Cli::parse();
    env_logger::init();

    let runtime: Arc<dyn Runtime> = Arc::new(my_runtime::MyRuntime::new());
    println!("running on a custom runtime: {}", runtime.name());

    // Every capability the WebRTC stack needs now comes from `runtime`.
    runtime.block_on(Box::pin(async {
        // Timers.
        let started = std::time::Instant::now();
        runtime.sleep(Duration::from_millis(50)).await;
        println!("sleep(50ms) took {:?}", started.elapsed());

        // Repeating timer.
        let mut ticker = runtime.interval(Duration::from_millis(20));
        for n in 0..3 {
            ticker.tick().await;
            println!("tick {n}");
        }

        // Timeout, derived generically from `Runtime::sleep`.
        let timed_out = webrtc::runtime::timeout(
            &*runtime,
            Duration::from_millis(30),
            std::future::pending::<()>(),
        )
        .await;
        println!("timeout on a pending future => {timed_out:?}");

        // Task spawning.
        let (tx, rx) = async_channel::bounded::<&str>(1);
        let handle = runtime.spawn(Box::pin(async move {
            let _ = tx.send("hello from a spawned task").await;
        }));
        println!("{}", rx.recv().await.expect("task sent a value"));
        drop(handle);

        // UDP round-trip through the custom socket wrapper. Binding can be denied by a
        // sandbox, so treat failure as "skipped" rather than aborting the demo.
        match (
            std::net::UdpSocket::bind("127.0.0.1:0"),
            std::net::UdpSocket::bind("127.0.0.1:0"),
        ) {
            (Ok(sa), Ok(sb)) => {
                let a = runtime.wrap_udp_socket(sa).expect("wrap a");
                let b = runtime.wrap_udp_socket(sb).expect("wrap b");
                let b_addr = b.local_addr().expect("b addr");

                a.send_to(b"ping", b_addr).await.expect("send");
                let mut buf = [0u8; 16];
                let (n, from) = b.recv_from(&mut buf).await.expect("recv");
                println!(
                    "udp: received {:?} from {from}",
                    std::str::from_utf8(&buf[..n]).unwrap_or("<invalid utf8>")
                );
            }
            _ => println!("udp: skipped (socket binding not permitted in this environment)"),
        }

        // DNS.
        match runtime.resolve_host("localhost:3478").await {
            Ok(addrs) => println!("resolved localhost:3478 -> {addrs:?}"),
            Err(err) => println!("resolve failed (may be sandboxed): {err}"),
        }
    }));

    println!(
        "\nAll runtime capabilities exercised without tokio or smol.\n\
         To use it for a connection:\n\
         \n    PeerConnectionBuilder::new()\n\
         \x20       .with_runtime(runtime.clone())\n\
         \x20       .with_udp_addrs(vec![\"0.0.0.0:0\"])\n\
         \x20       .build()\n\
         \x20       .await?;\n"
    );

    if cli.answer {
        let rt = runtime.clone();
        runtime.block_on(Box::pin(async move {
            if let Err(err) = answer(rt, cli.dtls).await {
                eprintln!("answer failed: {err}");
                std::process::exit(1);
            }
        }));
    }
}
