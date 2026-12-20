#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webrtc-rs/webrtc-rs.github.io/master/res/webrtc.rs.png"
)]
#![warn(rust_2018_idioms)]
#![warn(missing_docs)]
#![allow(dead_code)]

//! # Async WebRTC
//!
//! `webrtc` is an async-friendly, runtime-agnostic WebRTC implementation in Rust.
//! It is built as a thin async layer on top of the battle-tested Sans-I/O [`rtc`](https://docs.rs/rtc) protocol core.
//!
//! ## Architecture
//!
//! The crate separates protocol state from I/O using a driver-based architecture:
//!
//! *   **`PeerConnection`**: The user-facing API handle. All operations (e.g., creating offers, adding tracks,
//!     creating data channels) are asynchronous and communicate with a background driver.
//! *   **`PeerConnectionDriver`**: An internal background event loop spawned automatically. It coordinates network
//!     sockets (UDP/TCP), handles timeouts, drives the underlying Sans-I/O `rtc` core, and dispatches events.
//! *   **`Runtime`**: A trait abstracting async operations (timers, spawning, sockets). This allows the crate to
//!     be completely runtime-agnostic.
//!
//! ## Async Runtime Support
//!
//! The library supports multiple async runtimes through Cargo features:
//!
//! | Feature | Default | Description |
//! |---------|---------|-------------|
//! | `runtime-tokio` | ✅ | Timers, task spawning and sockets via Tokio |
//! | `runtime-smol` | | The same, via smol |
//!
//! The two are mutually exclusive in practice, so selecting smol means turning the default
//! off — otherwise both runtimes are compiled in:
//!
//! ```toml
//! [dependencies]
//! webrtc = { version = "0.21", default-features = false, features = ["runtime-smol"] }
//! ```
//!
//! Additional runtimes (async-std, embassy) are on the roadmap behind the same
//! [`Runtime`](crate::runtime::Runtime) abstraction.
//!
//! ## Where to Start
//!
//! | Module | What lives there |
//! |--------|------------------|
//! | [`peer_connection`] | [`PeerConnectionBuilder`](crate::peer_connection::PeerConnectionBuilder), the [`PeerConnection`](crate::peer_connection::PeerConnection) trait, and the [`PeerConnectionEventHandler`](crate::peer_connection::PeerConnectionEventHandler) you implement — start here |
//! | [`data_channel`] | The [`DataChannel`](crate::data_channel::DataChannel) trait: `send`, `try_send`, and send-buffer back-pressure |
//! | [`media_stream`] | Local and remote tracks. Sending encoded frames? [`TrackLocalStaticSample`](crate::media_stream::track_local::static_sample::TrackLocalStaticSample). Forwarding RTP? [`TrackLocalStaticRTP`](crate::media_stream::track_local::static_rtp::TrackLocalStaticRTP) |
//! | [`rtp_transceiver`] | The [`RtpSender`](crate::rtp_transceiver::RtpSender) / [`RtpReceiver`](crate::rtp_transceiver::RtpReceiver) traits and per-stream statistics |
//! | [`runtime`] | The [`Runtime`](crate::runtime::Runtime) trait, for supplying your own executor |
//! | [`error`] | [`Error`](crate::error::Error) and [`Result`](crate::error::Result), re-exported so you never import from `rtc-shared` directly |
//!
//! Beyond the Quick Start below, the repository ships [39 runnable
//! examples](https://github.com/webrtc-rs/webrtc/tree/master/examples) covering data
//! channels, media playback and recording, simulcast, ICE restart, and insertable streams.
//!
//! ## Quick Start
//!
//! Below is a simple example showing how to build a [`PeerConnection`](crate::peer_connection::PeerConnection)
//! and initiate an SDP offer.
//!
//! ```no_run
//! use webrtc::peer_connection::{
//!     PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
//!     RTCConfigurationBuilder, RTCIceServer, RTCPeerConnectionIceEvent,
//! };
//! use std::sync::Arc;
//!
//! // 1. Implement the PeerConnectionEventHandler trait to handle events
//! #[derive(Clone)]
//! struct MyHandler;
//!
//! #[async_trait::async_trait]
//! impl PeerConnectionEventHandler for MyHandler {
//!     async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
//!         println!("New local ICE candidate gathered: {}", event.candidate);
//!     }
//! }
//!
//! # #[cfg(feature = "runtime-tokio")]
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // 2. Configure the peer connection
//!     let config = RTCConfigurationBuilder::default()
//!         .with_ice_servers(vec![RTCIceServer {
//!             urls: vec!["stun:stun.l.google.com:19302".to_owned()],
//!             ..Default::default()
//!         }])
//!         .build();
//!
//!     // 3. Build the PeerConnection
//!     let pc = PeerConnectionBuilder::new()
//!         .with_configuration(config)
//!         .with_handler(Arc::new(MyHandler))
//!         .with_udp_addrs(vec!["0.0.0.0:0"])
//!         .build()
//!         .await?;
//!
//!     // 4. Create an SDP offer and set it as local description
//!     let offer = pc.create_offer(None).await?;
//!     pc.set_local_description(offer).await?;
//!     
//!     println!("Local description set successfully!");
//!     Ok(())
//! }
//! # #[cfg(not(feature = "runtime-tokio"))]
//! # fn main() {}
//! ```
//!
//! ## Candidate errors
//!
//! Each failure to gather from a TURN server, over any transport, reaches
//! [`PeerConnectionEventHandler::on_ice_candidate_error`](crate::peer_connection::PeerConnectionEventHandler::on_ice_candidate_error)
//! as one [`RTCPeerConnectionIceErrorEvent`](crate::peer_connection::RTCPeerConnectionIceErrorEvent),
//! and gathering continues with the other servers. Its `url` names the server, `address` and
//! `port` the local end, but only if a local candidate already showed that address (empty and
//! 0 otherwise, as W3C requires, so the `relay` policy hides it), and
//! [`cause()`](crate::peer_connection::RTCPeerConnectionIceErrorEvent::cause) says what went
//! wrong, as an [`RTCIceCandidateErrorCause`](crate::peer_connection::RTCIceCandidateErrorCause):
//! a URL this build does not gather from, name resolution, the connection, or the allocation,
//! where `AllocationRejected` carries the server's STUN error code, such as 401 for bad
//! credentials, or `Internal` for a failure inside this library. The `url` is the normalized
//! URL, with the port and `?transport=` filled in (`turn:turn.example.com` becomes
//! `turn:turn.example.com:3478?transport=udp`); a server entry whose URLs fail to parse or
//! validate reports each `turn:`/`turns:` URL as configured. The W3C fields follow from the
//! cause: `error_code` is that STUN code for a rejected allocation and 701 otherwise, and
//! `error_text` is the server's reason phrase for a rejected allocation (the cause's fixed
//! description when the server gave none) and that description otherwise. `cause()` reads the
//! cause back from them, and returns `None` for an event this library did not build. The enum
//! is `#[non_exhaustive]`, so match it with a catch-all arm:
//!
//! ```
//! use webrtc::peer_connection::{
//!     PeerConnectionEventHandler, RTCIceCandidateErrorCause, RTCPeerConnectionIceErrorEvent,
//! };
//!
//! #[derive(Clone)]
//! struct MyHandler;
//!
//! #[async_trait::async_trait]
//! impl PeerConnectionEventHandler for MyHandler {
//!     async fn on_ice_candidate_error(&self, event: RTCPeerConnectionIceErrorEvent) {
//!         match event.cause() {
//!             Some(RTCIceCandidateErrorCause::AllocationRejected(code)) => {
//!                 eprintln!("{} rejected the allocation with {}", event.url, code.0)
//!             }
//!             Some(cause) => eprintln!("{}: {cause:?}", event.url),
//!             None => eprintln!("{}: {}", event.url, event.error_text),
//!         }
//!     }
//! }
//! ```

pub mod data_channel;
pub mod media_stream;
pub mod peer_connection;
pub mod rtp_transceiver;
pub mod runtime;

/// Private supertrait used to seal the traits this library alone implements.
///
/// [`PeerConnection`](peer_connection::PeerConnection),
/// [`DataChannel`](data_channel::DataChannel), [`RtpSender`](rtp_transceiver::RtpSender),
/// [`RtpReceiver`](rtp_transceiver::RtpReceiver) and
/// [`RtpTransceiver`](rtp_transceiver::RtpTransceiver) describe objects that only `webrtc`
/// can construct, so downstream implementations would be meaningless. Sealing them lets us
/// add methods in a minor release instead of a major one — see `docs/semver.md`.
///
/// Extension points deliberately left open — [`Runtime`](runtime::Runtime), the socket and
/// timer traits, [`PeerConnectionEventHandler`](peer_connection::PeerConnectionEventHandler)
/// and the application-provided track traits — do not have this supertrait.
pub(crate) mod sealed {
    /// Implemented only by this crate's concrete types.
    pub trait Sealed {}
}

/// Error and Result types
///
/// Re-exports [`error::Error`] and [`error::Result`] from `rtc-shared` so that
/// callers only need to import from `webrtc::error` rather than reaching into
/// the lower-level crate directly.
pub mod error {
    pub use rtc::shared::error::{Error, Result};
}
