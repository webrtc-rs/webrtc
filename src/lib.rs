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
//! webrtc = { version = "0.22.0-alpha.1", default-features = false, features = ["runtime-smol"] }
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
//! Beyond the Quick Start below, the repository ships [41 runnable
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
//!         .with_ice_servers(vec![RTCIceServer::default().with_urls(vec!["stun:stun.l.google.com:19302".to_owned()])])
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
//! ## DTLS 1.3
//!
//! DTLS 1.2 (RFC 6347) and DTLS 1.3 (RFC 9147) are both allowed by default. A connection uses DTLS
//! 1.3 if the peer has it, as current versions of Chrome, Firefox and Safari do, and DTLS 1.2
//! otherwise. DTLS 1.3 works with each crypto provider and needs no Cargo feature. The setting engine
//! changes the versions and the key exchange:
//!
//! ```
//! use webrtc::peer_connection::{DtlsVersion, NamedCurve, SettingEngineBuilder};
//!
//! let setting_engine = SettingEngineBuilder::new()
//!     // Do not fall back to DTLS 1.2.
//!     .with_dtls_version_range(DtlsVersion::V1_3, DtlsVersion::V1_3)
//!     // Prefer the post-quantum key exchange.
//!     .with_dtls_named_curves(vec![
//!         NamedCurve::X25519MlKem768,
//!         NamedCurve::X25519,
//!         NamedCurve::P256,
//!     ])
//!     .build();
//! ```
//!
//! Pass it to
//! [`PeerConnectionBuilder::with_setting_engine`](crate::peer_connection::PeerConnectionBuilder::with_setting_engine).
//!
//! `X25519MlKem768` is a post-quantum key exchange, a hybrid of X25519 and ML-KEM-768. It protects
//! traffic recorded today from quantum computers of the future, and only DTLS 1.3 has it. Without
//! `with_dtls_named_curves` it is used if the peer has sent a key for it. Certificates and
//! signatures are not post-quantum. Resumption and 0-RTT are not supported.
//!
//! `tls_version` of the transport in
//! [`get_stats`](crate::peer_connection::PeerConnection::get_stats) tells which version a connection
//! uses: `FEFD` is DTLS 1.2, and `FEFC` is DTLS 1.3. Peers without a version in common do not
//! connect: the connection goes to
//! [`Failed`](crate::peer_connection::RTCPeerConnectionState::Failed).
//!
//! ## TURN over TLS
//!
//! A `turns:` URL (RFC 7065) reaches a TURN server over TLS on TCP, usually port 5349 or 443,
//! which gets a relay through networks that pass only TLS. Support is behind the `turn-tls`
//! Cargo feature, off by default:
//!
//! ```toml
//! [dependencies]
//! webrtc = { version = "0.22.0-alpha.1", features = ["turn-tls"] }
//! ```
//!
//! Without the feature no TURN TLS client is compiled in (rustls stays, for DTLS), and each
//! `turns:` URL is reported as a candidate error whose cause is
//! [`UnsupportedServerUrl`](crate::peer_connection::RTCIceCandidateErrorCause::UnsupportedServerUrl);
//! gathering continues with the other servers.
//!
//! Nothing is trusted by default. The application builds a `TurnTlsConfig` from trust anchors
//! (`TurnTlsTrust::Roots`, an empty list is rejected) or from its own certificate verifier
//! (`TurnTlsTrust::Verifier`), and passes it to the setting engine. The server's certificate is
//! checked against the host in the URL. `TurnTlsConfig::new` uses the built-in rustls backend,
//! so it exists only with `crypto-ring` or `crypto-aws-lc-rs`;
//! `TurnTlsConfig::with_crypto_provider` takes the application's own rustls `CryptoProvider`
//! and works without either. `TurnTlsConfig::with_stun_turn_alpn` offers the `stun.turn` ALPN
//! label (RFC 7443), for a server that shares its port, such as 443, with other protocols; it
//! is not offered by default, as a server that knows ALPN but not that label refuses the
//! handshake. With `turn-tls` on, a `turns:` URL over a transport other than TCP is reported
//! with cause `UnsupportedServerUrl`. With no configuration given, one over TCP is reported
//! with cause
//! [`TlsNotConfigured`](crate::peer_connection::RTCIceCandidateErrorCause::TlsNotConfigured),
//! whatever its host; with one given, a host that is not a valid server name gets
//! `UnsupportedServerUrl`.
//!
//! With `turn-tls` on, the TLS types are in `webrtc::peer_connection::turn_tls`, and the rustls
//! types they take (the verifier trait, the crypto provider) are in
//! `webrtc::peer_connection::turn_tls::rustls`, the rustls the TURN client itself uses. A minor
//! release may move to a new version of rustls, so its types are not covered by semver. The
//! application needs neither an `rtc` nor a `rustls` dependency to configure TURN over TLS:
//!
//! ```no_run
//! # #[cfg(all(
//! #     feature = "turn-tls",
//! #     feature = "runtime-tokio",
//! #     any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")
//! # ))]
//! # #[tokio::main]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use webrtc::peer_connection::turn_tls::{
//!     CertificateDer, PemObject, TurnTlsConfig, TurnTlsTrust,
//! };
//! use webrtc::peer_connection::{
//!     PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
//!     RTCIceServer, SettingEngineBuilder,
//! };
//!
//! #[derive(Clone)]
//! struct MyHandler;
//! #[async_trait::async_trait]
//! impl PeerConnectionEventHandler for MyHandler {}
//!
//! let roots = CertificateDer::pem_file_iter("turn-ca.pem")?.collect::<Result<Vec<_>, _>>()?;
//! let tls = TurnTlsConfig::new(TurnTlsTrust::Roots(roots))?;
//!
//! let config = RTCConfigurationBuilder::default()
//!     .with_ice_servers(vec![RTCIceServer::default()
//!         .with_urls(vec!["turns:turn.example.com:5349?transport=tcp".to_owned()])
//!         .with_username("user".to_owned())
//!         .with_credential("secret".to_owned())])
//!     .build();
//!
//! let pc = PeerConnectionBuilder::new()
//!     .with_configuration(config)
//!     .with_setting_engine(SettingEngineBuilder::new().with_turn_tls(tls).build())
//!     .with_handler(Arc::new(MyHandler))
//!     .with_udp_addrs(vec!["0.0.0.0:0"])
//!     .build()
//!     .await?;
//! # drop(pc);
//! # Ok(())
//! # }
//! # #[cfg(not(all(
//! #     feature = "turn-tls",
//! #     feature = "runtime-tokio",
//! #     any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")
//! # )))]
//! # fn main() {}
//! ```
//!
//! A relay reached over TLS reports `relay_protocol` as
//! [`Tls`](crate::peer_connection::RTCIceServerTransportProtocol::Tls) in its local
//! candidate stats. Relays rank by how their server is reached: over UDP first, then over TCP,
//! then over TLS, so ICE prefers the cheaper path when more than one works. Each relay
//! candidate has its own local preference (RFC 8445 §5.1.2.1), so two relays reached the same
//! way never tie.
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
//! a URL this build does not gather from, name resolution, the connection, the TLS handshake
//! (`TlsNotConfigured`, `TlsCertificateRejected`, `TlsHandshakeFailed`,
//! `TlsHandshakeTimedOut`), or the allocation, where `AllocationRejected` carries the server's
//! STUN error code, such as 401 for bad credentials, or `Internal` for a failure inside this
//! library. The `url` is the normalized URL, with the port and `?transport=` filled in
//! (`turn:turn.example.com` becomes `turn:turn.example.com:3478?transport=udp`); a server entry
//! whose URLs fail to parse or validate reports each `turn:`/`turns:` URL as configured. The
//! W3C fields follow from the cause: `error_code` is that STUN code for a rejected allocation
//! and 701 otherwise, and `error_text` is the server's reason phrase for a rejected allocation
//! (the cause's fixed description when the server gave none) and that description otherwise.
//! `cause()` reads the cause back from them, and returns `None` for an event this library did
//! not build. The enum is `#[non_exhaustive]`, so match it with a catch-all arm:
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
//!             Some(RTCIceCandidateErrorCause::TlsCertificateRejected) => {
//!                 eprintln!("{} presented a certificate that is not trusted", event.url)
//!             }
//!             Some(cause) => eprintln!("{}: {cause:?}", event.url),
//!             None => eprintln!("{}: {}", event.url, event.error_text),
//!         }
//!     }
//! }
//! ```
//!
//! Tests that run against a real TURN server (`tests/turn_over_tcp.rs` and
//! `tests/turn_over_tls.rs`, the latter with `turn-tls-test-support`) skip unless environment
//! variables name the server; their module docs give a coturn setup. CI does not run a TURN
//! server, so they are run by hand.

/// The sans-I/O core this crate is built on, in the version this crate uses.
///
/// The modules of this crate re-export the types that their API takes and returns. For anything
/// else of the core, such as the readers and writers of media files in `rtc::media`, use this
/// instead of a second dependency on `rtc`, whose version could differ.
pub use rtc;
pub use rtc::{interceptor, rtcp, rtp};

pub mod data_channel;
pub mod media_stream;
pub mod peer_connection;
pub mod rtp_transceiver;
pub mod runtime;

/// Private supertrait used to seal the traits this library alone implements.
///
/// [`PeerConnection`](peer_connection::PeerConnection),
/// [`DataChannel`](data_channel::DataChannel), [`RtpSender`](rtp_transceiver::RtpSender),
/// [`RtpReceiver`](rtp_transceiver::RtpReceiver),
/// [`RtpTransceiver`](rtp_transceiver::RtpTransceiver) and the transports describe objects that
/// only `webrtc` can construct, so downstream implementations would be meaningless. The track
/// traits ([`Track`](media_stream::Track) and, through it, `TrackLocal` and `TrackRemote`) are
/// sealed because a track has to be bound to the connection to send or receive, which only this
/// crate's tracks can do. Sealing them lets us add methods in a minor release instead of a major
/// one — see `docs/semver.md`.
///
/// Extension points deliberately left open — [`Runtime`](runtime::Runtime), the socket and
/// timer traits, the UDP and TCP mux traits, and
/// [`PeerConnectionEventHandler`](peer_connection::PeerConnectionEventHandler) — do not have
/// this supertrait.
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
