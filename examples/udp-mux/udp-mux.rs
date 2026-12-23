//! udp-mux serves any number of browser data-channel sessions over **one** UDP port.
//!
//! This example demonstrates:
//! - `UDPMuxDefault` sharing one UDP socket across every peer connection
//! - HTTP signaling (offer → answer, trickle ICE), one browser tab per connection
//! - Why: with per-connection binds (`with_udp_addrs`), pinning one port fails the second
//!   connection with `EADDRINUSE`; with a mux, only the mux binds, so one firewall/forward
//!   rule covers every session — the deployment shape of servers like SRS or mediamtx.
//!
//! Run it, open http://127.0.0.1:8080 in several browser tabs, and connect them all:
//! every session's media arrives on UDP port 9002.

use anyhow::Result;
use clap::Parser;
use std::net::SocketAddr;
use webrtc::peer_connection::SettingEngineBuilder;
use webrtc::peer_connection::transport::udp_mux::{UDPMux, UDPMuxDefault};

#[path = "../common/mod.rs"]
mod common;
#[path = "../common/mux.rs"]
mod signaling;

const DEMO_HTML: &str = include_str!("demo.html");
const GREETING: &str = "Hello from the shared UDP port!";
const MUX_UDP_PORT: u16 = 9002;

#[derive(Parser)]
#[command(name = "udp-mux")]
#[command(about = "Many data channel sessions over one UDP port")]
struct Cli {
    /// The versions of DTLS to allow.
    #[arg(long, value_enum, default_value_t)]
    dtls: signal::DtlsVersions,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    common::block_on(async {
        let runtime = common::runtime();
        // The one socket every session shares. Open or forward exactly this UDP port.
        let mux_socket = std::net::UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], MUX_UDP_PORT)))?;
        // The mux verifies STUN checks with the same provider the sessions use: the built-in default.
        let crypto_provider = webrtc::peer_connection::crypto::default_provider()
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        let mux = UDPMuxDefault::new(runtime.clone(), mux_socket, crypto_provider)?;
        log::info!("UDP mux: all sessions share {}", mux.local_addr()?);

        let result = signaling::serve(format!("UDP/{MUX_UDP_PORT}"), |builder| {
            builder
                .with_setting_engine(
                    SettingEngineBuilder::new()
                        .with_dtls_version_range(cli.dtls.min_version(), cli.dtls.max_version())
                        .build(),
                )
                .with_udp_mux(mux.clone())
        })
        .await;
        mux.close();
        result
    })
}
