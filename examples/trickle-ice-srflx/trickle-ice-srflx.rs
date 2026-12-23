use anyhow::Result;
use clap::Parser;
use webrtc::peer_connection::{RTCIceServer, RTCIceTransportPolicy};

#[path = "../trickle_ice_common/mod.rs"]
mod trickle_ice_common;

use trickle_ice_common::{TrickleCli, TrickleExampleConfig, init_logging, run_example};

#[path = "../common/mod.rs"]
mod common;
use common::block_on;

#[derive(Parser)]
#[command(name = "trickle-ice-srflx")]
#[command(author = "Rain Liu <yliu@webrtc.rs>")]
#[command(version = "0.1.0")]
#[command(about = "Async trickle ICE example with STUN server reflexive local candidates")]
struct Cli {
    #[arg(short, long)]
    debug: bool,
    #[arg(short, long, default_value_t = format!("INFO"))]
    log_level: String,
    #[arg(short, long, default_value_t = format!(""))]
    output_log_file: String,
    /// The STUN server that reports the server reflexive address.
    #[arg(long, default_value_t = format!("stun.l.google.com:19302"))]
    stun_server: String,
    /// The versions of DTLS to allow.
    #[arg(long, value_enum, default_value_t)]
    dtls: signal::DtlsVersions,
}

fn main() -> Result<()> {
    block_on(async_main())
}

async fn async_main() -> Result<()> {
    let cli = Cli::parse();
    let shared = TrickleCli {
        debug: cli.debug,
        log_level: cli.log_level,
        output_log_file: cli.output_log_file,
        dtls: cli.dtls,
    };
    init_logging(&shared)?;
    run_example(
        shared,
        TrickleExampleConfig {
            name: "trickle-ice-srflx",
            ice_servers: vec![
                RTCIceServer::default().with_urls(vec![format!("stun:{}", cli.stun_server)]),
            ],
            ice_transport_policy: RTCIceTransportPolicy::All,
        },
    )
    .await
}
