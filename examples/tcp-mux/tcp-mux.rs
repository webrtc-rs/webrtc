//! Run `cargo run --example tcp-mux` and open http://127.0.0.1:8080 in
//! several tabs of a browser that supports ICE-TCP. Each tab creates a
//! separate data channel. Send a message and check the session ID in the log.
//! If your environment suppresses info logs, run with `RUST_LOG=tcp_mux=info`.
//!
//! All sessions share the passive TCP listener on port 9002. Active checks
//! use outbound connections. ICE candidates are restricted to IPv4 TCP.

use anyhow::Result;
use rtc::ice::network_type::NetworkType;
use std::net::TcpListener;
use webrtc::peer_connection::SettingEngineBuilder;
use webrtc::peer_connection::transport::tcp_mux::{TCPMux, TCPMuxDefault};

#[path = "../common/mod.rs"]
mod common;
#[path = "../common/mux.rs"]
mod signaling;

const DEMO_HTML: &str = include_str!("demo.html");
const GREETING: &str = "Hello from the shared TCP port!";
const MUX_TCP_PORT: u16 = 9002;

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    common::block_on(async {
        // Bind once, outside the per-offer builder.
        let listener = TcpListener::bind(("0.0.0.0", MUX_TCP_PORT))?;
        let mux = TCPMuxDefault::new(common::runtime(), listener)?;
        log::info!("TCP mux: all sessions share {}", mux.local_addr()?);

        let result = signaling::serve(format!("TCP/{MUX_TCP_PORT}"), |builder| {
            builder
                .with_setting_engine(
                    SettingEngineBuilder::new()
                        .with_network_types(vec![NetworkType::Tcp4])
                        .build(),
                )
                .with_tcp_mux(mux.clone())
        })
        .await;
        mux.close();
        result
    })
}
