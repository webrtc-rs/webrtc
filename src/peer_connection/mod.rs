//! PeerConnection API
//!
//! This module provides the core [`PeerConnection`] trait and its builder [`PeerConnectionBuilder`],
//! which are used to establish peer-to-peer connections for media and data streaming.
//!
//! # Architecture
//!
//! A `PeerConnection` consists of two main parts:
//! 1. **`PeerConnection`**: The user-facing API handle. All operations (e.g., `create_offer`,
//!    `add_track`, `create_data_channel`) are asynchronous and communicate with a background driver.
//! 2. **`PeerConnectionDriver`**: A background event loop spawned automatically when building a
//!    connection. It drives the underlying Sans-I/O `rtc` protocol core, manages network sockets
//!    (UDP/TCP), handles timeouts, and dispatches events.
//!
//! # Examples
//!
//! ## Creating a Peer Connection
//!
//! ```no_run
//! use webrtc::peer_connection::{
//!     PeerConnectionBuilder, PeerConnectionEventHandler,
//!     RTCConfigurationBuilder, RTCIceServer,
//! };
//! use std::sync::Arc;
//!
//! #[derive(Clone)]
//! struct MyHandler;
//!
//! #[async_trait::async_trait]
//! impl PeerConnectionEventHandler for MyHandler {
//!     // Implement event handlers...
//! }
//!
//! # async fn example() -> webrtc::error::Result<()> {
//! let pc = PeerConnectionBuilder::new()
//!     .with_configuration(
//!         RTCConfigurationBuilder::default()
//!             .with_ice_servers(vec![RTCIceServer::default()
//!                 .with_urls(vec!["stun:stun.l.google.com:19302".to_owned()])])
//!             .build(),
//!     )
//!     .with_handler(Arc::new(MyHandler))
//!     .with_udp_addrs(vec!["0.0.0.0:0"])
//!     .build()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! ## DTLS versions
//!
//! A connection uses DTLS 1.3 (RFC 9147) if the peer has it, and DTLS 1.2 otherwise. This allows DTLS
//! 1.2 only:
//!
//! ```
//! use webrtc::peer_connection::{DtlsVersion, SettingEngineBuilder};
//!
//! let setting_engine = SettingEngineBuilder::new()
//!     .with_dtls_version_range(DtlsVersion::V1_2, DtlsVersion::V1_2)
//!     .build();
//! ```
//!
//! Pass it to [`PeerConnectionBuilder::with_setting_engine`]. See the
//! [crate documentation](crate#dtls-13) for the key exchange, and for how to tell which version a
//! connection uses.

pub(crate) mod driver;
pub(crate) mod track_events;
pub mod transport;

use crate::peer_connection::transport::{SctpTransport, SctpTransportImpl};
use log::{error, warn};
use std::collections::{HashMap, HashSet};
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::time::Duration;

use crate::data_channel::{DataChannel, DataChannelEvent, DataChannelImpl};
use crate::media_stream::{track_local::TrackLocal, track_remote::TrackRemote};
use crate::rtp_transceiver::{RtpReceiver, RtpSender, RtpTransceiver, RtpTransceiverImpl};
use crate::runtime::{JoinHandle, Runtime, default_runtime};
use crate::runtime::{Mutex, Sender, channel};
use std::sync::atomic::{AtomicBool, Ordering};

use driver::{
    APPLICATION_TO_DRIVER_EVENT_CHANNEL_CAPACITY, ConfiguredAddrs,
    DRIVER_TO_DATA_CHANNEL_EVENT_CHANNEL_CAPACITY, DriverTask, PeerConnectionDriver,
    is_polling_driver,
};
use track_events::TrackEvents;

use rtc::data_channel::{RTCDataChannelId, RTCDataChannelInit};
use rtc::ice::candidate::Candidate;
use rtc::ice::tcp_type::TcpType;
use rtc::peer_connection::RTCPeerConnectionBuilder;
use rtc::peer_connection::configuration::setting_engine::{IceCandidateFilters, MulticastDNS};
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use rtc::rtp_transceiver::{RTCRtpSenderId, RTCRtpTransceiverId, RTCRtpTransceiverInit};
use rtc::sansio::Protocol;
use rtc::sdp::description::media::MediaDescription;
use rtc::sdp::description::session::SessionDescription;
use rtc::shared::error::{Error, Result};
pub use rtc::statistics::StatsSelector;
pub use rtc::statistics::report::{RTCStatsReport, RTCStatsReportEntry};

use crate::media_stream::track_local::TrackLocalEvent;
use crate::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use crate::media_stream::track_remote::TrackRemoteEvent;
use crate::peer_connection::driver::PeerConnectionDriverEvent;
use crate::peer_connection::transport::{tcp_mux, udp_mux};
use crate::rtp_transceiver::rtp_sender::RtpSenderImpl;
// The types that this module's API and the setters of its builders take or return. The rest of the
// core is in `webrtc::rtc`.
pub use rtc::crypto;
pub use rtc::dtls::cipher_suite::CipherSuiteId;
pub use rtc::dtls::config::{DtlsVersion, SrtpProfileSelection};
pub use rtc::dtls::curve::named_curve::NamedCurve;
pub use rtc::dtls::extension::extension_use_srtp::SrtpProtectionProfile;
pub use rtc::ice::mdns::MulticastDnsMode;
pub use rtc::ice::network_type::NetworkType;
pub use rtc::interceptor::{Place, Registry, Slot};
use rtc::media_stream::MediaStreamTrackId;
use rtc::peer_connection::RTCPeerConnection;
pub use rtc::peer_connection::{
    certificate::{CertificateDer, CertificateParams, RTCCertificate},
    configuration::{
        RTCAnswerOptions, RTCBundlePolicy, RTCConfiguration, RTCConfigurationBuilder, RTCIceServer,
        RTCIceTransportPolicy, RTCOfferOptions, RTCRtcpMuxPolicy,
        interceptor_registry::{
            CongestionFeedback, configure_congestion_control, configure_nack,
            configure_rtcp_reports, configure_simulcast_extension_headers, configure_twcc,
            configure_twcc_receiver_only, configure_twcc_sender_only,
            register_default_interceptors,
        },
        media_engine::{
            MIME_TYPE_AV1, MIME_TYPE_FLEX_FEC, MIME_TYPE_FLEX_FEC03, MIME_TYPE_G722,
            MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS, MIME_TYPE_PCMA, MIME_TYPE_PCMU,
            MIME_TYPE_RTX, MIME_TYPE_SMPTE336M, MIME_TYPE_TELEPHONE_EVENT, MIME_TYPE_ULP_FEC,
            MIME_TYPE_VP8, MIME_TYPE_VP9, MediaEngine, NegotiatedHeaderExtension,
        },
        setting_engine::{
            IceSpedMode, SctpMaxMessageSize, SctpSnapMode, SettingEngine, SettingEngineBuilder,
        },
    },
    event::{
        RTCDataChannelErrorEvent, RTCError, RTCErrorDetailType, RTCIceCandidateErrorCause,
        RTCPeerConnectionIceErrorEvent, RTCPeerConnectionIceEvent, RTCTrackEventInit,
    },
    sdp::{RTCSdpType, RTCSessionDescription},
    state::{
        RTCIceConnectionState, RTCIceGatheringState, RTCPeerConnectionState, RTCSignalingState,
    },
    transport::{
        RTCDtlsRole, RTCDtlsTransportState, RTCIceCandidate, RTCIceCandidateInit,
        RTCIceCandidatePair, RTCIceCandidateType, RTCIceComponent, RTCIceParameters,
        RTCIceProtocol, RTCIceRole, RTCIceServerTransportProtocol, RTCIceTcpCandidateType,
        RTCIceTransportState, RTCSctpTransportState,
    },
};
/// The TURN over TLS configuration types `SettingEngineBuilder::with_turn_tls` takes, the certificates
/// of `TurnTlsTrust::Roots`, and the `rustls` that names a `TurnTlsTrust`'s verifier.
///
/// The types of `rustls` are not covered by the semver promise of this crate: a minor release may move to
/// a new version of it.
///
/// `default_provider` is the crypto provider of `TurnTlsConfig::new`, for a verifier that needs one. The
/// features `crypto-ring` and `crypto-aws-lc-rs` bring it.
pub mod turn_tls {
    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    pub use rtc::turn::tls::default_provider;
    pub use rtc::turn::tls::{
        CertificateDer, PemObject, TurnTlsConfig, TurnTlsConfigError, TurnTlsTrust, rustls,
    };
}

/// Trait for handling peer connection events asynchronously
///
/// This trait defines callbacks that are invoked when various WebRTC events occur.
/// All methods are async and have default no-op implementations.
///
/// # Examples
///
/// ```no_run
/// use webrtc::peer_connection::{PeerConnectionEventHandler, RTCPeerConnectionIceEvent};
///
/// #[derive(Clone)]
/// struct MyHandler;
///
/// #[async_trait::async_trait]
/// impl PeerConnectionEventHandler for MyHandler {
///     async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
///         println!("New ICE candidate: {:?}", event.candidate);
///         // Send to remote peer via signaling
///     }
/// }
/// ```
#[async_trait::async_trait]
pub trait PeerConnectionEventHandler: Send + Sync + 'static {
    /// Called when negotiation is needed
    async fn on_negotiation_needed(&self) {}

    /// Called when a new ICE candidate is available
    async fn on_ice_candidate(&self, _event: RTCPeerConnectionIceEvent) {}

    /// Called when an ICE candidate error occurs
    async fn on_ice_candidate_error(&self, _event: RTCPeerConnectionIceErrorEvent) {}

    /// Called when the signaling state changes
    async fn on_signaling_state_change(&self, _state: RTCSignalingState) {}

    /// Called when the ICE connection state changes
    async fn on_ice_connection_state_change(&self, _state: RTCIceConnectionState) {}

    /// Called when the ICE gathering state changes
    async fn on_ice_gathering_state_change(&self, _state: RTCIceGatheringState) {}

    /// Called when the peer connection state changes
    async fn on_connection_state_change(&self, _state: RTCPeerConnectionState) {}

    /// Called when a remote peer creates a data channel
    async fn on_data_channel(&self, _data_channel: Arc<dyn DataChannel>) {}

    /// Called when a remote track is received
    async fn on_track(&self, _track: Arc<dyn TrackRemote>) {}
}

/// Builder for constructing a [`PeerConnection`].
///
/// Configures the configuration, media engine, setting engine, interceptor registry,
/// event handler, async runtime, and local socket addresses.
pub struct PeerConnectionBuilder {
    builder: RTCPeerConnectionBuilder,
    runtime: Option<Arc<dyn Runtime>>,
    handler: Option<Arc<dyn PeerConnectionEventHandler>>,
    udp_addrs: ConfiguredAddrs,
    tcp_addrs: ConfiguredAddrs,
    udp_mux: Option<Arc<dyn udp_mux::UdpMux>>,
    tcp_mux: Option<Arc<dyn tcp_mux::TcpMux>>,
    dedicated_reactor_pool_size: usize,
    data_channel_send_buffer_limit: usize,
    /// Held rather than forwarded immediately, so [`build`](Self::build) can resolve the crypto
    /// provider and inject it before the core connection is constructed — see there for why.
    setting_engine: SettingEngine,
}

impl Default for PeerConnectionBuilder {
    fn default() -> Self {
        Self {
            builder: RTCPeerConnectionBuilder::new(),
            runtime: None,
            handler: None,
            udp_addrs: ConfiguredAddrs::default(),
            tcp_addrs: ConfiguredAddrs::default(),
            udp_mux: None,
            tcp_mux: None,
            dedicated_reactor_pool_size: 0,
            setting_engine: SettingEngine::default(),
            // `usize::MAX` = unbounded: no send back-pressure unless the application
            // opts in via `with_data_channel_send_buffer_limit`. This keeps `send`/
            // `send_text` non-blocking by default (zero behaviour change).
            data_channel_send_buffer_limit: usize::MAX,
        }
    }
}

impl PeerConnectionBuilder {
    /// Creates a new `PeerConnectionBuilder`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures the builder with the specified WebRTC [`RTCConfiguration`].
    pub fn with_configuration(mut self, configuration: RTCConfiguration) -> Self {
        self.builder = self.builder.with_configuration(configuration);
        self
    }

    /// Configures the builder with the specified [`MediaEngine`].
    pub fn with_media_engine(mut self, media_engine: MediaEngine) -> Self {
        self.builder = self.builder.with_media_engine(media_engine);
        self
    }

    /// Configures the builder with the specified [`SettingEngine`].
    pub fn with_setting_engine(mut self, setting_engine: SettingEngine) -> Self {
        self.setting_engine = setting_engine;
        self
    }

    /// Configures the builder with the specified interceptor [`Registry`].
    ///
    /// The chain is assembled by [`Self::build`].
    pub fn with_interceptor_registry(mut self, interceptor_registry: Registry) -> Self {
        self.builder = self.builder.with_interceptor_registry(interceptor_registry);
        self
    }

    /// Configures the builder with the specified async [`Runtime`].
    pub fn with_runtime(mut self, runtime: Arc<dyn Runtime>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Configures the builder with the specified [`PeerConnectionEventHandler`].
    pub fn with_handler(mut self, handler: Arc<dyn PeerConnectionEventHandler>) -> Self {
        self.handler = Some(handler);
        self
    }

    /// Configures the builder with the local UDP socket addresses to bind.
    ///
    /// The addresses are kept as given and resolved each time the sockets are bound — at startup
    /// and again on every ICE-restart rebind — so a host name follows its DNS record and a
    /// wildcard follows the machine's interfaces. [`build`](Self::build) returns the error of a
    /// failed first lookup.
    ///
    /// Any type that implements [`ToSocketAddrs`] will do, such as `String`, `SocketAddr` or
    /// `(String, u16)`. The addresses live as long as the connection, so a `&str` borrowed from a
    /// local has to be passed owned.
    ///
    /// A wildcard address (`0.0.0.0:port`, `[::]:port`) is not bound verbatim: it means *every
    /// local interface of that family*, and one socket is bound per interface address that
    /// exists at bind time, skipping link-local, and loopback unless the setting engine has
    /// `with_include_loopback_candidate(true)`. This is what produces usable host
    /// candidates — a wildcard socket's local address is `0.0.0.0`, which no peer can dial — and
    /// what lets an ICE restart after a network handover pick up the interfaces the device has
    /// *now* rather than the ones it had when the connection was built. Pass a concrete address
    /// to bind exactly one address. Without filters, if no usable interface exists,
    /// the wildcard is bound as given so the connection can still use a relay.
    ///
    /// The setting engine's IP and interface filters apply to wildcard, explicit
    /// and DNS-resolved addresses on each bind. A name filter requires a matching
    /// local interface. With either filter set, an empty selection never falls
    /// back to an unrestricted wildcard. Building fails if no transport remains.
    /// For shared muxes the filters restrict candidate addresses per connection.
    /// They cannot change an existing listener or the OS routing table.
    ///
    /// Port `0` picks an ephemeral port per socket, freshly on every rebind.
    pub fn with_udp_addrs<A: ToSocketAddrs + Send + 'static>(mut self, udp_addrs: Vec<A>) -> Self {
        self.udp_addrs = ConfiguredAddrs::new(udp_addrs);
        self
    }

    /// Configures the builder with the local TCP socket addresses to bind.
    ///
    /// Resolved and expanded exactly like [`with_udp_addrs`](Self::with_udp_addrs). Their type may
    /// be another one.
    ///
    /// Only a peer that is to be connected to over TCP needs them, such as a server. Without them,
    /// the connection still opens TCP connections to the remote's passive candidates, from the IP
    /// addresses that UDP is bound to (active candidates, RFC 6544). It does so unless the setting
    /// engine's `with_network_types` leaves out TCP, ICE is lite, or only relays may be used.
    pub fn with_tcp_addrs<A: ToSocketAddrs + Send + 'static>(mut self, tcp_addrs: Vec<A>) -> Self {
        self.tcp_addrs = ConfiguredAddrs::new(tcp_addrs);
        self
    }

    /// Shares one UDP socket across connections instead of binding per connection.
    ///
    /// The mux owns the socket; this connection registers on it under its ICE ufrag and
    /// receives the datagrams routed to that ufrag. This is the deployment shape of servers
    /// like SRS or mediamtx: exactly one UDP port to open or forward, however many
    /// connections the process serves. See [`udp_mux`] for how routing works and the
    /// constraints (host candidates only).
    ///
    /// Mutually exclusive with [`with_udp_addrs`](Self::with_udp_addrs): the mux owns the
    /// socket, so there is nothing left for a per-connection bind. ICE credentials are not
    /// pinned by the mux — the driver registers the pair the local description carries at
    /// each gathering phase, and re-registers under the rotated pair on an ICE restart.
    /// Leave both ICE credentials unset to support restarts. When either value is pinned,
    /// the core reuses it, so muxed connections reject local and remote ICE restarts
    /// before changing the active session (RFC 8445 §9).
    pub fn with_udp_mux(mut self, udp_mux: Arc<dyn udp_mux::UdpMux>) -> Self {
        self.udp_mux = Some(udp_mux);
        self
    }

    /// Shares one ICE-TCP listener across connections instead of binding per connection.
    ///
    /// The TCP sibling of [`with_udp_mux`](Self::with_udp_mux), for networks that block UDP:
    /// the mux owns the listener and dispatches each accepted stream to its connection by the
    /// ufrag in its first STUN frame. Only the passive side is multiplexed — active ICE-TCP
    /// connects are outbound dials and work with or without a mux. See [`tcp_mux`].
    ///
    /// Mutually exclusive with [`with_tcp_addrs`](Self::with_tcp_addrs), and combinable with
    /// [`with_udp_mux`](Self::with_udp_mux): one connection may ride both muxes, and the same
    /// credentials (pinned or agent-generated) are registered on both.
    pub fn with_tcp_mux(mut self, tcp_mux: Arc<dyn tcp_mux::TcpMux>) -> Self {
        self.tcp_mux = Some(tcp_mux);
        self
    }

    /// Set the size of the dedicated reactor pool used. Defaults to `0`, means disabled.
    /// Values above `1024` are clamped down to it.
    ///
    /// The value is handed to
    /// [`Runtime::spawn_reactor`] when this
    /// connection's driver is spawned, but each built-in runtime builds its pool **once**,
    /// lazily, on first use. Only the first dedicated-reactor connection's value therefore
    /// takes effect for the process — set it consistently across connections, or set it on
    /// whichever you build first.
    ///
    /// Setting this to `0` disables the dedicated reactor pool; any non-zero value enables it.
    ///
    /// Smaller pools use fewer threads and less memory (fewer per-thread allocator
    /// arenas) at the cost of more drivers sharing each thread; size it to trade
    /// resident memory against per-connection isolation for your workload.
    pub fn with_dedicated_reactor_pool_size(mut self, dedicated_reactor_pool_size: usize) -> Self {
        self.dedicated_reactor_pool_size = dedicated_reactor_pool_size;
        self
    }

    /// Sets the per-channel data-channel send-buffer limit, in bytes, opting into send
    /// back-pressure.
    ///
    /// Once set, a channel's outstanding send bytes (handed to `send`/`send_text` but
    /// not yet acknowledged or abandoned by SCTP) are bounded by this limit:
    ///
    /// - [`DataChannel::send`] / [`DataChannel::send_text`] **block** until the buffer
    ///   is below the limit, then enqueue — mirroring `tokio::mpsc::Sender::send`.
    /// - [`DataChannel::try_send`] / [`DataChannel::try_send_text`] instead **fail fast**
    ///   with [`Error::ErrSendBufferFull`] — mirroring `tokio::mpsc::Sender::try_send`.
    /// - [`DataChannel::writable`] resolves once the buffer is below the limit.
    ///
    /// The limit is applied to **each data channel independently**, so a connection with
    /// `N` channels can hold up to `N × limit` outstanding across all of them — size it
    /// for a per-channel budget, not a whole-connection cap.
    ///
    /// **Default: `usize::MAX` (unbounded)** — no back-pressure, and `send`/`send_text`
    /// never block, matching the historical behaviour and Safari/Firefox (which impose no
    /// send-queue cap). Passing `0` is also treated as unbounded. As a reference point,
    /// Chromium caps its `RTCDataChannel` send queue at 16 MiB
    /// (`webrtc::DataChannelInterface::MaxSendQueueSize`); `16 * 1024 * 1024` is a
    /// reasonable browser-like value, well above the ~1 MiB SCTP receive window so a
    /// sender pacing on `OnBufferedAmountLow` never hits it.
    pub fn with_data_channel_send_buffer_limit(mut self, bytes: usize) -> Self {
        self.data_channel_send_buffer_limit = bytes;
        self
    }

    /// Builds the [`PeerConnection`] and starts the background event loop driver.
    pub async fn build(mut self) -> Result<impl PeerConnection> {
        let runtime = if let Some(runtime) = self.runtime {
            runtime
        } else {
            default_runtime().ok_or_else(|| std::io::Error::other("no async runtime found"))?
        };

        // Resolve the crypto provider here, once, and hand the *same* `Arc` to both the core
        // connection and the async layer's TURN client. `crypto::default_provider()` allocates a
        // fresh provider per call, so resolving independently on each side would leave the
        // connection using two — hence: read what the caller configured, fall back to the
        // built-in, then inject it so `rtc` construction adopts it rather than resolving again.
        let crypto_provider = match self.setting_engine.crypto_provider() {
            Some(provider) => provider.clone(),
            None => crypto::default_provider().map_err(|error| {
                Error::Crypto(format!(
                    "failed to resolve a default crypto provider: {error}"
                ))
            })?,
        };
        self.setting_engine
            .set_crypto_provider(crypto_provider.clone());

        // A muxed connection registers its ICE credentials with the mux once they are
        // observable: the agent-generated pair is read from the local description at each
        // gathering phase (see `PeerConnectionDriver::sync_mux_credentials`), so an ICE
        // restart rotates the mux's routing key per RFC 8445. Credentials the application
        // pinned on the setting engine are known before any SDP exists, so they are handed to
        // the driver here and registered eagerly at the first bind — a duplicate pinned ufrag
        // then fails this `build` the way a failed bind does.
        // A partial pair is completed by the agent and registered from SDP. One pinned pair
        // covers both muxes.
        let muxed = self.udp_mux.is_some() || self.tcp_mux.is_some();
        let mux_pinned_credentials = if muxed {
            let (ufrag, pwd) = self.setting_engine.ice_credentials();
            if !ufrag.is_empty() || !pwd.is_empty() {
                Some((ufrag.to_owned(), pwd.to_owned()))
            } else {
                None
            }
        } else {
            None
        };
        if self.udp_mux.is_some() && !self.udp_addrs.is_empty() {
            return Err(Error::Other(
                "`with_udp_addrs` and `with_udp_mux` are mutually exclusive: the mux owns \
                 the socket, there is nothing left to bind"
                    .to_owned(),
            ));
        }
        if self.tcp_mux.is_some() && !self.tcp_addrs.is_empty() {
            return Err(Error::Other(
                "`with_tcp_addrs` and `with_tcp_mux` are mutually exclusive: the mux owns \
                 the listener, there is nothing left to bind"
                    .to_owned(),
            ));
        }
        let udp_mux = self.udp_mux;
        let tcp_mux = self.tcp_mux;

        let filters = self.setting_engine.ice_candidate_filters().clone();
        let active_tcp = transport::tcp_transport::ActiveTcp::from_settings(&self.setting_engine);
        let mdns = self.setting_engine.multicast_dns().clone();
        let turn_allocation_refresh_interval_cap =
            self.setting_engine.turn_allocation_refresh_interval_cap();
        let turn_tls = transport::turn_stream::turn_tls_setting(&self.setting_engine);
        // One switch, two halves (webrtc#868). The core reads this to drop the previous
        // generation's local candidates on restart; this layer reads the same flag to replace the
        // sockets those candidates named. Exposing a second builder knob here would let the two
        // disagree, and every disagreement is a broken ICE restart.
        let discard_local_candidates_during_ice_restart = self
            .setting_engine
            .discard_local_candidates_during_ice_restart();

        // The core is told the time from here on; this is the seed every construction-time
        // instant inside it derives from, and under a `MockRuntime` it is the virtual clock's.
        let core = self
            .builder
            .with_setting_engine(self.setting_engine)
            .build(runtime.now())?;

        // `0` = unbounded (same as the `usize::MAX` default); normalise it to `usize::MAX`
        // so the send-buffer gate (and `writable()`) short-circuits to a no-op.
        let data_channel_send_buffer_limit = if self.data_channel_send_buffer_limit == 0 {
            usize::MAX
        } else {
            self.data_channel_send_buffer_limit
        };

        PeerConnectionImpl::new(
            core,
            runtime,
            self.handler
                .ok_or_else(|| std::io::Error::other("no event handler found"))?,
            mdns,
            filters,
            active_tcp,
            discard_local_candidates_during_ice_restart,
            self.udp_addrs,
            self.tcp_addrs,
            udp_mux,
            tcp_mux,
            mux_pinned_credentials,
            self.dedicated_reactor_pool_size,
            data_channel_send_buffer_limit,
            turn_allocation_refresh_interval_cap,
            turn_tls,
            crypto_provider,
        )
        .await
    }
}

/// Object-safe trait exposing all public PeerConnection operations.
///
/// [`PeerConnectionBuilder::build`] returns an opaque `impl PeerConnection`, hiding the
/// generic interceptor type. Because this trait is object safe, wrap that value in
/// `Arc<dyn PeerConnection>` when you need to store the connection in your own type or
/// share it across tasks:
///
/// ```ignore
/// let pc: Arc<dyn PeerConnection> = Arc::new(builder.build().await?);
/// ```
///
/// # Examples
///
/// ```no_run
/// use webrtc::peer_connection::{RTCConfigurationBuilder, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler};
/// use std::sync::Arc;
///
/// #[derive(Clone)]
/// struct MyHandler;
/// #[async_trait::async_trait]
/// impl PeerConnectionEventHandler for MyHandler {}
///
/// # async fn example() -> webrtc::error::Result<()> {
/// let pc = PeerConnectionBuilder::new()
///     .with_handler(Arc::new(MyHandler))
///     .with_udp_addrs(vec!["127.0.0.1:0"])
///     .build()
///     .await?;
///
/// let offer = pc.create_offer(None).await?;
/// # Ok(())
/// # }
/// ```
#[async_trait::async_trait]
pub trait PeerConnection: crate::sealed::Sealed + Send + Sync + 'static {
    /// Closes the peer connection and stops its background driver.
    ///
    /// Idempotent: closing an already-closed connection succeeds. Pending
    /// [`DataChannel::send`] calls blocked awaiting
    /// capacity are woken with [`Error::ErrDataChannelClosed`], and every event stream ends:
    /// [`DataChannel::poll`], [`TrackRemote::poll`] and [`TrackLocal::poll`] return `None` once the
    /// events already queued have been read.
    ///
    /// TURN allocations are released on a best-effort basis: a Refresh with LIFETIME 0 is sent
    /// for each one before this returns, so the server frees them now rather than when their
    /// lifetime expires. `close()` waits at most about 100 ms for that; if the connection's
    /// driver cannot send them in time, it is stopped anyway and the allocations expire on the
    /// server. Called from an event-handler callback, which runs on the driver itself, it returns
    /// without waiting and the releases are sent as soon as the callback returns.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying `rtc` peer connection fails to close. Failing to reach
    /// the driver is not an error: `close()` stops it either way.
    ///
    /// # Specification
    ///
    /// See [close](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-close)
    async fn close(&self) -> Result<()>;

    /// Creates an SDP offer describing this connection's media and data channels.
    ///
    /// Free of side effects on the connection's state, except that a pending
    /// [`restart_ice`](Self::restart_ice) request is consumed here: the *next* offer restarts
    /// ICE, and the one after it does not. The offer is not applied until it is passed to
    /// [`set_local_description`](Self::set_local_description).
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed, or if the SDP cannot be generated.
    ///
    /// # Specification
    ///
    /// See [createOffer](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-createoffer)
    async fn create_offer(&self, options: Option<RTCOfferOptions>)
    -> Result<RTCSessionDescription>;

    /// Creates an SDP answer to a remote offer.
    ///
    /// Requires that [`set_remote_description`](Self::set_remote_description) has already been
    /// called with an offer. `options` is accepted for forward compatibility and currently
    /// unused.
    ///
    /// # Errors
    ///
    /// Returns an error if no remote description has been set, if the connection is closed, if
    /// the signaling state is neither `have-remote-offer` nor `have-local-pranswer`, or if the
    /// SDP cannot be generated.
    ///
    /// # Specification
    ///
    /// See [createAnswer](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-createanswer)
    async fn create_answer(
        &self,
        options: Option<RTCAnswerOptions>,
    ) -> Result<RTCSessionDescription>;

    /// Applies a local description, advancing the signaling state.
    ///
    /// `Offer` moves `stable` → `have-local-offer`; `Answer` moves `have-remote-offer` →
    /// `stable`; `Pranswer` moves `have-remote-offer` → `have-local-pranswer`. Applying a local
    /// answer is what activates the transceivers and starts SCTP. An empty SDP string re-uses
    /// the last offer or answer this connection generated (RFC 9429 §5.4).
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed, if the description's type is wrong for the
    /// current signaling state, or if its SDP cannot be parsed or applied.
    ///
    /// # Specification
    ///
    /// See [setLocalDescription](https://www.w3.org/TR/webrtc/#dom-peerconnection-setlocaldescription)
    async fn set_local_description(&self, desc: RTCSessionDescription) -> Result<()>;

    /// Returns the description currently in effect locally: the pending one if a negotiation is
    /// in progress, otherwise the current one.
    async fn local_description(&self) -> Option<RTCSessionDescription>;

    /// Returns the last local description that was successfully negotiated, ignoring any
    /// in-progress negotiation.
    async fn current_local_description(&self) -> Option<RTCSessionDescription>;

    /// Returns the local description of an in-progress negotiation, or `None` when none is in
    /// progress.
    async fn pending_local_description(&self) -> Option<RTCSessionDescription>;

    /// Returns whether the remote peer supports trickle ICE.
    ///
    /// Read from the remote description's `ice-options` attribute (RFC 8838, RFC 9429 §4.1.17).
    /// `None` until a remote description has been set — that is "unknown", not "unsupported".
    async fn can_trickle_ice_candidates(&self) -> Option<bool>;

    /// Applies a remote description received over your signaling channel.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed, if the SDP cannot be parsed, or if the
    /// media engine cannot be updated from it.
    ///
    /// # Specification
    ///
    /// See [setRemoteDescription](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-setremotedescription!overload-1)
    async fn set_remote_description(&self, desc: RTCSessionDescription) -> Result<()>;

    /// Returns the description currently in effect for the remote peer: the pending one if a
    /// negotiation is in progress, otherwise the current one.
    async fn remote_description(&self) -> Option<RTCSessionDescription>;

    /// Returns the last remote description that was successfully negotiated, ignoring any
    /// in-progress negotiation.
    async fn current_remote_description(&self) -> Option<RTCSessionDescription>;

    /// Returns the remote description of an in-progress negotiation, or `None` when none is in
    /// progress.
    async fn pending_remote_description(&self) -> Option<RTCSessionDescription>;

    /// Adds a remote ICE candidate received over your signaling channel.
    ///
    /// # Errors
    ///
    /// Returns an error if no remote description has been set yet, or if the candidate string
    /// cannot be parsed.
    ///
    /// # Specification
    ///
    /// See [addIceCandidate](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-addicecandidate!overload-1)
    async fn add_ice_candidate(&self, candidate: RTCIceCandidateInit) -> Result<()>;

    /// Requests that the next offer restart ICE.
    ///
    /// Takes effect on the next [`create_offer`](Self::create_offer), which advertises fresh ICE
    /// credentials; the restart itself is applied by
    /// [`set_local_description`](Self::set_local_description). Unlike the Sans-I/O core, local
    /// candidates are then re-gathered automatically by the driver, and not before.
    ///
    /// # Errors
    ///
    /// Returns an error if the driver could not be reached.
    ///
    /// # Specification
    ///
    /// See [restartIce](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-restartice)
    async fn restart_ice(&self) -> Result<()>;

    /// Returns the configuration currently in effect for this connection.
    async fn get_configuration(&self) -> RTCConfiguration;

    /// Updates the configuration of this connection.
    ///
    /// Only the fields the W3C algorithm permits changing after construction are applied.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed, or if the new configuration changes the
    /// peer identity or the number of certificates.
    ///
    /// # Specification
    ///
    /// See [setConfiguration](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-setconfiguration)
    async fn set_configuration(&self, configuration: RTCConfiguration) -> Result<()>;

    /// Creates a data channel.
    ///
    /// The channel is not usable immediately: unless it was negotiated out-of-band, its SCTP
    /// stream is established by the in-band DCEP handshake. Wait for
    /// [`DataChannelEvent::OnOpen`], or use
    /// [`DataChannel::writable`], before sending.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed, or if the label or sub-protocol is longer
    /// than the DCEP OPEN message can carry.
    ///
    /// # Specification
    ///
    /// See [createDataChannel](https://www.w3.org/TR/webrtc/#dom-peerconnection-createdatachannel)
    async fn create_data_channel(
        &self,
        label: &str,
        options: Option<RTCDataChannelInit>,
    ) -> Result<Arc<dyn DataChannel>>;

    /// Returns this connection's RTP senders, in the order of their transceivers.
    /// Empty if the connection is gone.
    async fn get_senders(&self) -> Vec<Arc<dyn RtpSender>>;

    /// Returns this connection's RTP receivers, in the order of their transceivers.
    /// Empty if the connection is gone.
    async fn get_receivers(&self) -> Vec<Arc<dyn RtpReceiver>>;

    /// Returns this connection's RTP transceivers, in the order they were added. Empty
    /// if the connection is gone.
    async fn get_transceivers(&self) -> Vec<Arc<dyn RtpTransceiver>>;

    /// Adds a local track, re-using a compatible transceiver if one exists and creating one
    /// otherwise. Triggers renegotiation.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed.
    ///
    /// # Specification
    ///
    /// See [addTrack](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-addtrack)
    async fn add_track(&self, track: Arc<dyn TrackLocal>) -> Result<Arc<dyn RtpSender>>;

    /// Stops a sender from sending and marks its transceiver as no longer sending. Triggers
    /// renegotiation.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed, or if the sender does not belong to it.
    ///
    /// # Specification
    ///
    /// See [removeTrack](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-removetrack)
    async fn remove_track(&self, sender: &Arc<dyn RtpSender>) -> Result<()>;

    /// Creates a `SendRecv` or `SendOnly` transceiver around `track` and adds it to the set of
    /// transceivers.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed, if `init` requests a direction that is not
    /// valid for a track-backed transceiver, or if no codec matching the track is registered.
    ///
    /// # Specification
    ///
    /// See [addTransceiver](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-addtransceiver)
    async fn add_transceiver_from_track(
        &self,
        track: Arc<dyn TrackLocal>,
        init: Option<RTCRtpTransceiverInit>,
    ) -> Result<Arc<dyn RtpTransceiver>>;

    /// Creates a transceiver for the given media kind and adds it to the set of transceivers.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed, if `init` requests an unsupported
    /// direction, or if no codec is registered for `kind`.
    ///
    /// # Specification
    ///
    /// See [addTransceiver](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-addtransceiver)
    async fn add_transceiver_from_kind(
        &self,
        kind: RtpCodecKind,
        init: Option<RTCRtpTransceiverInit>,
    ) -> Result<Arc<dyn RtpTransceiver>>;

    /// Returns a snapshot of accumulated statistics.
    ///
    /// The time of the snapshot is that of the runtime's clock, [`Runtime::now`]. `selector`
    /// narrows the report to a single sender or receiver and everything it references.
    ///
    /// # Specification
    ///
    /// See [getStats](https://www.w3.org/TR/webrtc/#widl-RTCPeerConnection-getStats-Promise-RTCStatsReport--MediaStreamTrack-selector)
    async fn get_stats(&self, selector: StatsSelector) -> Result<RTCStatsReport>;
    /// The SCTP transport carrying this connection's data channels.
    ///
    /// `None` until SCTP has been negotiated; a connection carrying only media never has one.
    /// This is the only transport accessor here, matching the W3C interface — the DTLS and ICE
    /// transports are reached by walking from it, or from a sender or receiver:
    ///
    /// ```text
    /// pc.sctp().await.expect("SCTP negotiated").transport().ice_transport()
    /// ```
    ///
    /// # Specification
    ///
    /// * [W3C](https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-sctp)
    async fn sctp(&self) -> Option<Arc<dyn SctpTransport>>;
}

/// Concrete async peer connection implementation (generic over interceptor type).
///
/// Not exposed directly — obtained as an opaque `impl PeerConnection` from
/// [`PeerConnectionBuilder::build`].
/// How long `close()` waits for the driver to finish its exit path before aborting it.
///
/// The exit path is local work: queue the TURN releases and hand them to the socket, with no
/// round trip, so it normally completes in a few milliseconds. This only caps the case of a driver
/// that cannot get there promptly — one blocked in an application callback, say — where releasing
/// the allocations is best effort and `close()` must not be held up for it.
const DRIVER_STOP_TIMEOUT: Duration = Duration::from_millis(100);

pub(crate) struct PeerConnectionImpl {
    inner: Arc<PeerConnectionRef>,
    driver_handle: Mutex<Option<Box<dyn JoinHandle>>>,
    /// Ends (`recv` returns `None`) once the driver future is gone, whether it ran to completion
    /// or was aborted: its sender lives in that future. `close()` waits on it.
    driver_stopped: Mutex<Option<crate::runtime::Receiver<()>>>,
    /// Whether the driver runs on the shared bounded reactor pool (a task pinned to
    /// one pool thread) rather than the general async runtime. When true, `Drop`
    /// signals it to stop (via [`PeerConnectionRef::closing`]) so a driver task is not
    /// left running on a pool thread if the connection is dropped without an explicit
    /// `close()`. (`close()` itself treats both runtimes alike.)
    dedicated_reactor: bool,
    /// Whether this connection shares a UDP mux. A mux gathers host candidates only, so a
    /// relay-only ICE policy is rejected at `set_configuration` instead of silently gathering
    /// nothing.
    is_muxed: bool,
}

pub(crate) struct PeerConnectionRef {
    /// The sans-I/O peer connection core, holding whatever chain the registry built
    pub(crate) core: Mutex<RTCPeerConnection>,
    /// Runtime for async operations
    pub(crate) runtime: Arc<dyn Runtime>,
    /// Event handler
    pub(crate) handler: Arc<dyn PeerConnectionEventHandler>,
    /// RTP Transceivers
    pub(crate) rtp_transceivers: Mutex<HashMap<RTCRtpTransceiverId, Arc<RtpTransceiverImpl>>>,
    /// Unified channel for all outgoing driver events
    pub(crate) driver_event_tx: Sender<PeerConnectionDriverEvent>,
    /// Coalescing write-flush gate (pion `awakeWriteLoop` equivalent).
    ///
    /// Hot-path senders (`dc.send`, etc.) set this flag and, only on the
    /// `false -> true` transition, drop a single non-blocking `WriteNotify` onto
    /// `driver_event_tx`. The driver clears the flag at the top of every loop
    /// iteration before draining core writes, so a burst of N sends produces at
    /// most one driver wake — replacing the old per-message
    /// `driver_event_tx.send(WriteNotify).await` (one blocking send per message).
    pub(crate) write_pending: AtomicBool,
    /// Counts coalesced sends (driver already behind) to drive a periodic
    /// cooperative yield — see [`PeerConnectionRef::wake_writes`].
    pub(crate) write_backpressure: std::sync::atomic::AtomicUsize,
    /// Shutdown flag set by `close()`/`Drop`. The driver checks it at the top of
    /// every loop iteration, so the event loop — and thus a dedicated reactor
    /// thread — terminates even when the accompanying best-effort `Close` wake
    /// could not be enqueued (a momentarily full channel). This is the guarantee
    /// that closes the reactor-thread leak window; the `Close` event is only the
    /// fast wake.
    pub(crate) closing: AtomicBool,
    /// Per-channel data-channel send-buffer limit in bytes (`usize::MAX` = unbounded,
    /// the default). When a limit is configured, [`DataChannel::send`]/[`send_text`](DataChannel::send_text)
    /// block until a channel's `outstanding_bytes` drops below it, and
    /// [`DataChannel::try_send`]/[`try_send_text`](DataChannel::try_send_text) fail fast with
    /// `ErrSendBufferFull` — an opt-in bound on send-side memory. Set once at build time via
    /// [`PeerConnectionBuilder::with_data_channel_send_buffer_limit`].
    pub(crate) data_channel_send_buffer_limit: usize,
    /// Woken by the driver once per event-loop iteration after it applies SCTP buffer
    /// releases (acknowledged/abandoned bytes) to each channel's `outstanding_bytes`,
    /// and by `close()`/`Drop`. A [`DataChannel::writable`] future blocked on the
    /// send-buffer limit waits on this and re-checks, so it unblocks as soon as the
    /// peer acknowledges data (or the connection closes). Dormant unless a
    /// `data_channel_send_buffer_limit` is configured — a `usize::MAX` (default) limit
    /// never parks on it.
    pub(crate) data_channel_backpressure: crate::runtime::Notify,
    /// Channels for incoming data channel events
    pub(crate) data_channel_events_tx: Mutex<HashMap<RTCDataChannelId, Sender<DataChannelEvent>>>,
    /// Channels for incoming track remote events
    #[allow(clippy::type_complexity)]
    pub(crate) track_remote_events_tx:
        Mutex<HashMap<MediaStreamTrackId, (TrackEvents<TrackRemoteEvent>, Arc<dyn TrackRemote>)>>,
    /// Channels for delivering RTCP feedback to local (sent) tracks, keyed by track id, with the
    /// sender that the track is bound to.
    pub(crate) track_local_events_tx:
        Mutex<HashMap<MediaStreamTrackId, (RTCRtpSenderId, TrackEvents<TrackLocalEvent>)>>,
    /// Set while the driver is holding data-channel events the application's queue had no room
    /// for. Read by [`DataChannel::poll`] to decide whether draining is worth a wake.
    ///
    /// The inbound mirror of `write_pending`: one relaxed load per received message, so the
    /// common case (nothing retained) costs an atomic and no lock.
    pub(crate) data_channel_delivery_blocked: AtomicBool,
    /// Woken by [`DataChannel::poll`] when it frees a slot on a channel the driver is blocked
    /// on, so retained events are handed over at once rather than at the next backstop tick.
    ///
    /// The inbound counterpart of `data_channel_backpressure`, which does the same job in the
    /// send direction.
    pub(crate) data_channel_consumed: crate::runtime::Notify,
    /// mirroring `SettingEngine::discard_local_candidates_during_ice_restart` — one switch, because
    /// discarding the old candidates and replacing the sockets they name are two halves of the
    /// same decision (webrtc#868).
    pub(crate) discard_local_candidates_during_ice_restart: bool,
    /// Set when an ICE restart is detected, cleared by the driver when it has rebound.
    ///
    /// A flag rather than a driver event so the rebind cannot be ordered after the gathering it
    /// must precede: the driver checks it while handling `IceGathering`, which is the message
    /// that starts the restarted generation's gathering.
    pub(crate) ice_restart_rebind_pending: AtomicBool,
    /// Set by `restart_ice()` until the next offer, which is the one that restarts ICE.
    ice_restart_requested: AtomicBool,
}

/// Whether a section is disabled. One with port 0 and `a=bundle-only` is not (RFC 9143 section 6).
fn is_disabled(media: &MediaDescription) -> bool {
    media.media_name.port.value == 0 && media.attribute("bundle-only").is_none()
}

/// The ICE credentials of a section, or else of the session (RFC 8839 section 5.4).
fn section_ice_credentials(
    desc: &SessionDescription,
    media: &MediaDescription,
) -> Option<(String, String)> {
    let get = |key| {
        let own = media.attribute(key).flatten();
        own.or_else(|| desc.attribute(key).map(String::as_str))
    };
    Some((get("ice-ufrag")?.to_owned(), get("ice-pwd")?.to_owned()))
}

/// The ICE credentials that a description has for the one transport of the connection: those of the
/// tagged section of its BUNDLE group (RFC 9143 section 7.1.3), or else of the first section.
///
/// For a remote description this is a forecast. Which sections are accepted is up to the core, and
/// [`applied_ice_credentials`] tells afterwards. Values are compared exactly, never normalised, as
/// the core does.
fn ice_credentials(desc: &RTCSessionDescription) -> Option<(String, String)> {
    let parsed = desc.unmarshal().ok()?;
    let sections = || {
        parsed.media_descriptions.iter().filter(|media| {
            let kind = media.media_name.media.as_str();
            !is_disabled(media) && matches!(kind, "audio" | "video" | "application")
        })
    };
    let group = parsed
        .attribute("group")
        .and_then(|group| group.strip_prefix("BUNDLE "))
        .unwrap_or_default();
    group
        .split_whitespace()
        .filter_map(|tag| sections().find(|m| m.attribute("mid").flatten() == Some(tag)))
        .chain(sections())
        .find_map(|media| section_ice_credentials(&parsed, media))
}

/// The remote ICE credentials in use, by `RTCIceTransport.getRemoteParameters()`.
///
/// `None` before there are any, and also while there is nothing to reach the transport by: that
/// takes a data channel section, or a sender or receiver that is not inactive.
fn applied_ice_credentials(core: &mut RTCPeerConnection) -> Option<(String, String)> {
    let credentials = |transport: rtc::peer_connection::transport::RTCDtlsTransport<'_>| {
        let parameters = transport.ice_transport().get_remote_parameters()?;
        Some((parameters.username_fragment, parameters.password))
    };
    if let Some(sctp) = core.sctp() {
        return credentials(sctp.transport());
    }
    let receivers: Vec<_> = core.get_receivers().collect();
    let senders: Vec<_> = core.get_senders().collect();
    for id in receivers {
        let receiver = core.rtp_receiver(id);
        if let Some(found) = receiver.and_then(|r| r.transport().and_then(credentials)) {
            return Some(found);
        }
    }
    for id in senders {
        let sender = core.rtp_sender(id);
        if let Some(found) = sender.and_then(|s| s.transport().and_then(credentials)) {
            return Some(found);
        }
    }
    None
}

/// Whether `c` is a passive ICE-TCP candidate, the only kind this side dials.
fn is_tcp_passive(c: &Candidate) -> bool {
    c.network_type().is_tcp() && c.tcp_type() == TcpType::Passive
}

/// The passive ICE-TCP candidates carried in a remote description's `a=candidate` lines.
///
/// The core learns these candidates while applying the description but never reports them
/// back, and the driver only dials what it is told about — so without this, a peer that puts
/// its candidates in the SDP instead of trickling them is never dialed over TCP (webrtc#920).
///
/// Only those of the transport with these `credentials` count: not the ones of a disabled section,
/// or of one with a transport of its own that is not used. Anything that does not parse is skipped
/// rather than reported, because by the time this runs the core has already accepted the
/// description.
fn remote_tcp_passive_candidates(
    desc: &RTCSessionDescription,
    credentials: &Option<(String, String)>,
) -> Vec<Candidate> {
    let Ok(parsed) = desc.unmarshal() else {
        return Vec::new();
    };
    parsed
        .media_descriptions
        .iter()
        .filter(|m| !is_disabled(m))
        .filter(|m| {
            let own = section_ice_credentials(&parsed, m);
            own.is_none() || own == *credentials
        })
        .flat_map(|m| m.attributes.iter())
        .filter(|a| a.is_ice_candidate())
        .filter_map(|a| a.value.as_deref())
        .filter_map(|value| rtc::ice::candidate::unmarshal_candidate(value).ok())
        .filter(is_tcp_passive)
        .collect()
}

/// Number of coalesced (driver-behind) sends between cooperative yields in
/// [`PeerConnectionRef::wake_writes`]. Roughly the batch the sender stuffs into
/// the SCTP buffer per driver wake; sized to amortise the wake without letting
/// the send buffer run far ahead of the ~1 MB SCTP window.
const WRITE_YIELD_INTERVAL: usize = 128;

impl PeerConnectionRef {
    /// Whether `close()`, `Drop` or a driver exit has begun shutting the connection down.
    #[inline]
    pub(crate) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// Ends every application-facing event stream, so a [`DataChannel::poll`],
    /// [`TrackRemote::poll`](crate::media_stream::track_remote::TrackRemote::poll) or
    /// [`TrackLocal::poll`](crate::media_stream::track_local::TrackLocal::poll) blocked on one
    /// returns `None` once the events already queued have been read, instead of waiting forever
    /// for events a stopped driver will never deliver.
    ///
    /// Call only after `closing` is set. Every sender is inserted under its map's lock after
    /// checking [`is_closing`](Self::is_closing), so once this has run no new sender can
    /// appear: an insert that took the lock first is cleared here, and one that takes it later
    /// sees `closing` and skips.
    pub(crate) async fn end_event_streams(&self) {
        self.data_channel_events_tx.lock().await.clear();
        // Closing the connection ends every remote track (W3C webrtc-pc, "stop sending and
        // receiving", which fires an event); the driver stops before it would relay the core's
        // `OnClose`, so say it here. Best effort, as for the driver's own lifecycle sends.
        for (events, _) in self
            .track_remote_events_tx
            .lock()
            .await
            .drain()
            .map(|(_, v)| v)
        {
            // overflow: DROPS — best effort on the way out; the stream ends either way.
            let _ = events.tx.try_send(TrackRemoteEvent::OnEnded);
        }
        self.track_local_events_tx.lock().await.clear();
    }

    /// Unbinds the tracks of the transceivers that a description has stopped by rejecting their
    /// media section, so that their writes fail and their event streams end.
    pub(crate) async fn unbind_stopped_tracks(&self) {
        let rtp_transceivers = self.rtp_transceivers.lock().await;
        for rtp_transceiver in rtp_transceivers.values() {
            rtp_transceiver.unbind_if_stopped(self).await;
        }
    }

    /// Marks that the next gathering pass must rebind the UDP sockets.
    ///
    /// A no-op unless the application asked for it through
    /// `SettingEngine::discard_local_candidates_during_ice_restart`, so a connection that keeps
    /// its transport across restarts pays nothing.
    #[inline]
    pub(crate) fn mark_ice_restart_rebind_pending(&self) {
        if self.discard_local_candidates_during_ice_restart {
            self.ice_restart_rebind_pending
                .store(true, Ordering::Release);
        }
    }

    /// Coalescing driver wake for pending writes — the pion `awakeWriteLoop`
    /// equivalent. Marks a flush as pending and pokes the driver only on the
    /// `false -> true` transition, so a burst of sends yields at most one wake.
    ///
    /// The poke is a non-blocking `try_send`: if the channel is momentarily full
    /// a `WriteNotify` is already queued (or the driver is already draining), so
    /// dropping it is safe — the driver drains the core unconditionally each loop.
    ///
    /// When the flag is *already* set the driver has not caught up yet. We then
    /// cooperatively yield once every [`WRITE_YIELD_INTERVAL`] such sends. This
    /// mimics tokio's per-task poll budget (which the old per-message
    /// `send().await` leaned on implicitly): it lets the sender stuff a full
    /// batch into the SCTP buffer before handing the CPU to the driver, so the
    /// driver drains many packets per wake instead of ping-ponging one at a time.
    /// Without it a hot sender either starves the driver (no yield) or forces a
    /// 1:1 wake per message (yield every time) on cooperatively-scheduled
    /// runtimes such as smol — both collapse throughput.
    #[inline]
    pub(crate) async fn wake_writes(&self) {
        if !self.write_pending.swap(true, Ordering::AcqRel) {
            // overflow: nudge — `write_pending` is the durable signal and the driver clears
            // it every iteration, so a dropped wake loses nothing. Deliberately not an
            // await: see this function's doc comment for why that collapses throughput.
            let _ = self
                .driver_event_tx
                .try_send(PeerConnectionDriverEvent::WriteNotify);
        } else if self.write_backpressure.fetch_add(1, Ordering::Relaxed) % WRITE_YIELD_INTERVAL
            == WRITE_YIELD_INTERVAL - 1
        {
            self.runtime.yield_now().await;
        }
    }
}

impl PeerConnectionImpl {
    /// Create a new peer connection with a custom runtime
    #[allow(clippy::too_many_arguments)] // private constructor fanned out from the builder
    async fn new(
        core: RTCPeerConnection,
        runtime: Arc<dyn Runtime>,
        handler: Arc<dyn PeerConnectionEventHandler>,
        mdns: MulticastDNS,
        filters: IceCandidateFilters,
        active_tcp: transport::tcp_transport::ActiveTcp,
        discard_local_candidates_during_ice_restart: bool,
        udp_addrs: ConfiguredAddrs,
        tcp_addrs: ConfiguredAddrs,
        udp_mux: Option<Arc<dyn udp_mux::UdpMux>>,
        tcp_mux: Option<Arc<dyn tcp_mux::TcpMux>>,
        mux_pinned_credentials: Option<(String, String)>,
        dedicated_reactor_pool_size: usize,
        data_channel_send_buffer_limit: usize,
        turn_allocation_refresh_interval_cap: Option<Duration>,
        turn_tls: transport::turn_stream::TurnTlsSetting,
        crypto_provider: Arc<dyn crypto::RTCCryptoProvider>,
    ) -> Result<Self> {
        let configuration = core.get_configuration();
        let ice_servers = configuration.ice_servers().to_vec();
        let ice_gather_policy = configuration.ice_transport_policy();

        let (driver_event_tx, driver_event_rx) =
            channel(APPLICATION_TO_DRIVER_EVENT_CHANNEL_CAPACITY);
        let peer_connection = Self {
            inner: Arc::new(PeerConnectionRef {
                core: Mutex::new(core),
                runtime: runtime.clone(),
                data_channel_events_tx: Mutex::new(HashMap::new()),
                track_remote_events_tx: Mutex::new(HashMap::new()),
                track_local_events_tx: Mutex::new(HashMap::new()),
                rtp_transceivers: Mutex::new(HashMap::new()),
                handler,
                driver_event_tx,
                write_pending: AtomicBool::new(false),
                write_backpressure: std::sync::atomic::AtomicUsize::new(0),
                closing: AtomicBool::new(false),
                data_channel_send_buffer_limit,
                data_channel_backpressure: crate::runtime::Notify::new(),
                data_channel_delivery_blocked: AtomicBool::new(false),
                data_channel_consumed: crate::runtime::Notify::new(),
                discard_local_candidates_during_ice_restart,
                ice_restart_rebind_pending: AtomicBool::new(false),
                ice_restart_requested: AtomicBool::new(false),
            }),
            driver_handle: Mutex::new(None),
            driver_stopped: Mutex::new(None),
            dedicated_reactor: dedicated_reactor_pool_size > 0,
            is_muxed: udp_mux.is_some(),
        };

        // Init-result oneshot. `new()` awaits this so that socket wrapping and
        // driver construction errors propagate out of `build()`, instead of being
        // silently logged on the driver thread — which would otherwise leave a
        // healthy-looking `PeerConnection` in front of a dead driver (e.g. a
        // `wrap_udp_socket` failure under an exhausted fd limit). Init is fast
        // (socket wrapping + driver construction); the event loop then runs
        // fire-and-forget.
        let (init_tx, mut init_rx) = channel::<Result<()>>(1);

        // The reactor body: wrap the bound sockets on the runtime that runs this
        // future, build the driver, report the init outcome, then run the event
        // loop to completion.
        let inner = peer_connection.inner.clone();
        let (driver_stopped_tx, driver_stopped_rx) = channel::<()>(1);
        let run_driver = async move {
            // Dropped with this future, which is what `close()` waits for.
            let _driver_stopped = driver_stopped_tx;
            let stopped_inner = Arc::clone(&inner);
            let mut driver = PeerConnectionDriver::new(
                inner,
                udp_addrs,
                tcp_addrs,
                udp_mux,
                tcp_mux,
                mux_pinned_credentials,
                mdns,
                filters,
                active_tcp,
                ice_servers,
                ice_gather_policy,
                crypto_provider,
                discard_local_candidates_during_ice_restart,
                turn_allocation_refresh_interval_cap,
                turn_tls,
            );

            if let Err(e) = driver.event_loop(driver_event_rx, init_tx).await {
                error!("I/O error: {}", e);
            }
            // The driver has stopped for good (clean shutdown OR an abnormal error exit).
            // Mark closing and wake any sender parked in send back-pressure, so a blocking
            // send() cannot hang waiting for a drain that will never come — the driver no
            // longer drains outstanding_bytes. Idempotent when close()/Drop already set it.
            driver.signal_stopped();
            // No more events will be delivered, so end every stream an application task may be
            // blocked on. This covers the stops that do not go through `close()`: `Drop` on a
            // dedicated reactor, and an abnormal driver exit.
            drop(driver);
            stopped_inner.end_event_streams().await;
        };

        let run_driver = DriverTask::new(&peer_connection.inner, run_driver);
        let driver_handle = if dedicated_reactor_pool_size > 0 {
            runtime.spawn_reactor(dedicated_reactor_pool_size, Box::pin(run_driver))
        } else {
            runtime.spawn(Box::pin(run_driver))
        };
        *peer_connection.driver_handle.lock().await = Some(driver_handle);
        *peer_connection.driver_stopped.lock().await = Some(driver_stopped_rx);

        // Surface init errors here rather than swallowing them on the driver
        // thread. The driver reports its init outcome exactly once; a closed
        // channel means the driver future was dropped before initialising.
        match init_rx.recv().await {
            Some(Ok(())) => Ok(peer_connection),
            Some(Err(e)) => Err(e),
            None => Err(Error::Other(
                "peer connection driver stopped before initialization".to_owned(),
            )),
        }
    }
}

impl Drop for PeerConnectionImpl {
    fn drop(&mut self) {
        // A reactor-pool driver task only exits when its event loop returns, so a
        // connection dropped without an explicit `close()` would leave that task
        // running on a shared pool thread — pinning a scarce reactor thread and
        // holding the connection's buffers alive (the RSS this pool exists to
        // bound). Dropping the join handle merely detaches the task. So set the
        // shutdown flag (infallible) so the driver stops at the top of its next
        // loop iteration, then best-effort wake it so it stops promptly rather
        // than after its next timer/socket event. Crucially the flag — not the
        // wake — is the guarantee: a full channel drops the wake but cannot leak
        // the task. (Drivers on the general runtime detach harmlessly onto the
        // application's own worker pool, so this is limited to the pooled-reactor
        // case to avoid changing the default lifecycle.)
        if self.dedicated_reactor {
            self.inner.closing.store(true, Ordering::Release);
            // Wake a sender blocked in `DataChannel::writable()` so it returns promptly
            // instead of waiting out its 50 ms backstop past teardown (mirrors `close`).
            self.inner.data_channel_backpressure.notify_waiters();
            // overflow: nudge — `closing` is the durable signal, checked at the top of the
            // driver loop. `Drop` cannot await, and does not need to.
            let _ = self
                .inner
                .driver_event_tx
                .try_send(PeerConnectionDriverEvent::Close);
        }
    }
}

impl crate::sealed::Sealed for PeerConnectionImpl {}

#[async_trait::async_trait]
impl PeerConnection for PeerConnectionImpl {
    async fn close(&self) -> Result<()> {
        {
            let mut core = self.inner.core.lock().await;
            core.close(self.inner.runtime.now())?;
        }
        // Mark closing before waking the driver, so it stops even if the wake is
        // ever dropped (mirrors `Drop`; see `PeerConnectionRef::closing`).
        self.inner.closing.store(true, Ordering::Release);
        // Wake any sender blocked in `DataChannel::writable()` so it observes `closing`
        // and returns `ErrDataChannelClosed` at once, rather than waiting out its 50 ms
        // liveness backstop — the driver has stopped draining `outstanding_bytes`.
        self.inner.data_channel_backpressure.notify_waiters();
        // Best-effort wake. A send failure here is benign, not an error:
        // `closing` already guarantees the driver terminates, and it may already
        // have observed the flag and dropped the receiver via its independent
        // top-of-loop exit path — in which case the channel is closed. Treating
        // that as an error would make a perfectly clean shutdown return `Err`.
        // overflow: awaited — `close()` is called by the application, so blocking it is
        // correct. (The result is discarded for an unrelated reason, explained above.)
        let _ = self
            .inner
            .driver_event_tx
            .send(PeerConnectionDriverEvent::Close)
            .await;

        let driver_handle = self.driver_handle.lock().await.take();
        let driver_stopped = self.driver_stopped.lock().await.take();
        if let Some(driver_handle) = driver_handle {
            if is_polling_driver(&self.inner) {
                // Called from an application callback, which runs on the driver task itself.
                // Waiting for the driver cannot succeed until this callback returns, and aborting
                // it would cut off the TURN allocation releases it sends on its way out. Neither is
                // needed: `closing` is set, so the driver releases the allocations and exits on
                // its own as soon as the callback returns.
                driver_handle.detach();
            } else {
                // Give the driver a brief chance to finish its exit path before `close()` returns:
                // it hands the TURN releases to the socket (webrtc#903) and, on a dedicated
                // reactor, frees its pool thread. Without this the abort below usually wins the
                // race and the releases are never sent. The wait is capped at
                // `DRIVER_STOP_TIMEOUT`: a driver that cannot get there in time is aborted, and
                // its releases are lost, since they are best effort and `close()` must return
                // promptly.
                if let Some(mut driver_stopped) = driver_stopped {
                    let _ = crate::runtime::timeout(
                        &*self.inner.runtime,
                        DRIVER_STOP_TIMEOUT,
                        driver_stopped.recv(),
                    )
                    .await;
                }
                driver_handle.abort();
            }
        }

        // The driver will deliver no more events, so end every stream an application task may
        // be blocked on. `closing` is already set above, which `end_event_streams` requires.
        self.inner.end_event_streams().await;

        Ok(())
    }

    async fn create_offer(
        &self,
        options: Option<RTCOfferOptions>,
    ) -> Result<RTCSessionDescription> {
        // An application can restart either way — `restart_ice()` or the offer option — and both
        // have to reach the socket rebind.
        let ice_restart = options.as_ref().is_some_and(|options| options.ice_restart);
        let mut core = self.inner.core.lock().await;
        let offer = core.create_offer(options)?;
        if self
            .inner
            .ice_restart_requested
            .swap(false, Ordering::AcqRel)
            || ice_restart
        {
            self.inner.mark_ice_restart_rebind_pending();
        }
        Ok(offer)
    }

    async fn create_answer(
        &self,
        options: Option<RTCAnswerOptions>,
    ) -> Result<RTCSessionDescription> {
        let mut core = self.inner.core.lock().await;
        core.create_answer(options)
    }

    async fn set_local_description(&self, desc: RTCSessionDescription) -> Result<()> {
        {
            let mut core = self.inner.core.lock().await;
            // A restart that the remote side asks for is one the core makes implicitly, while it
            // applies the offer. The answer shows it: ICE restarted exactly if its credentials
            // differ from the ones before (RFC 8445 section 9). For an offer of ours, the restart
            // is already marked by `create_offer()`.
            let is_answer = matches!(desc.sdp_type, RTCSdpType::Answer | RTCSdpType::Pranswer);
            let before = core.local_description().as_ref().and_then(ice_credentials);
            core.set_local_description(self.inner.runtime.now(), desc)?;
            let after = core.local_description().as_ref().and_then(ice_credentials);
            if is_answer && before.is_some() && after.is_some() && before != after {
                self.inner.mark_ice_restart_rebind_pending();
            }
        }

        self.inner.unbind_stopped_tracks().await;

        // Wake the driver with MessageInner::IceGathering. Without this
        // notify the driver would sleep until its previous (possibly 1-day default)
        // timer expired and never send STUN binding requests.
        // overflow: awaited — producer is the application in `set_local_description`.
        self.inner
            .driver_event_tx
            .send(PeerConnectionDriverEvent::IceGathering)
            .await
            .map_err(|e| Error::Other(format!("{:?}", e)))
    }

    async fn local_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.local_description()
    }

    async fn current_local_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.current_local_description()
    }

    async fn pending_local_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.pending_local_description()
    }

    async fn can_trickle_ice_candidates(&self) -> Option<bool> {
        let core = self.inner.core.lock().await;
        core.can_trickle_ice_candidates()
    }

    async fn set_remote_description(&self, desc: RTCSessionDescription) -> Result<()> {
        let (tcp_passive, remote_restarted);
        let to_be_answered = desc.sdp_type == RTCSdpType::Offer;
        {
            let mut core = self.inner.core.lock().await;
            let new = ice_credentials(&desc);
            let expects_new = core
                .remote_description()
                .and_then(ice_credentials)
                .is_some_and(|current| new.as_ref().is_some_and(|new| current != *new));
            let before = applied_ice_credentials(&mut core);
            core.set_remote_description(self.inner.runtime.now(), desc.clone())?;
            // Which of its sections count was up to the core, so go by the result if it can be seen.
            let after = applied_ice_credentials(&mut core);
            remote_restarted = match (&before, &after) {
                (Some(before), Some(after)) => before != after,
                _ => expects_new,
            };
            tcp_passive = remote_tcp_passive_candidates(&desc, &after.or(new));
        }
        self.inner.unbind_stopped_tracks().await;
        if remote_restarted || !tcp_passive.is_empty() {
            // overflow: awaited — producer is the application in `set_remote_description`. One
            // event per description; see `RemoteIceTcpPassiveCandidates`.
            if let Err(err) = self
                .inner
                .driver_event_tx
                .send(PeerConnectionDriverEvent::RemoteIceTcpPassiveCandidates {
                    candidates: tcp_passive,
                    remote_restarted,
                    to_be_answered,
                })
                .await
            {
                // The driver is gone, so the connection is closed; the description itself is
                // already applied, which is what the caller asked for.
                warn!("Failed to hand remote TCP passive candidates to the driver: {err:?}");
            }
        }
        // Wake the driver so it re-polls its timeout. When both local and remote
        // descriptions are set, set_remote_description triggers start_transports
        // internally, which arms the ICE connectivity-check timer. Without this
        // notify the driver would sleep until its previous (possibly 1-day default)
        // timer expired and never send the initial STUN binding requests. The
        // coalescing wake re-runs the whole loop (incl. poll_timeout), so this is
        // sufficient here just as the old WriteNotify was.
        self.inner.wake_writes().await;
        Ok(())
    }

    async fn remote_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.remote_description().cloned()
    }

    async fn current_remote_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.current_remote_description().cloned()
    }

    async fn pending_remote_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.pending_remote_description().cloned()
    }

    async fn add_ice_candidate(&self, candidate: RTCIceCandidateInit) -> Result<()> {
        let to_be_answered = {
            let mut core = self.inner.core.lock().await;
            core.add_remote_candidate(candidate.clone())?;
            core.pending_remote_description()
                .is_some_and(|desc| desc.sdp_type == RTCSdpType::Offer)
        };

        let candidate_str = match candidate.candidate.strip_prefix("candidate:") {
            Some(s) => s,
            None => candidate.candidate.as_str(),
        };
        if let Ok(c) = rtc::ice::candidate::unmarshal_candidate(candidate_str)
            && is_tcp_passive(&c)
        {
            // overflow: awaited — producer is the application in `add_ice_candidate`.
            self.inner
                .driver_event_tx
                .send(PeerConnectionDriverEvent::RemoteIceTcpPassiveCandidates {
                    candidates: vec![c],
                    remote_restarted: false,
                    to_be_answered,
                })
                .await
                .map_err(|e| Error::Other(format!("{:?}", e)))
        } else {
            // Wake the driver so it re-polls its timeout: the agent wants the new pairs checked
            // now, and an mDNS name queried. Without this they wait for its next timer, up to the
            // ICE check interval of 200 ms.
            self.inner.wake_writes().await;
            Ok(())
        }
    }

    async fn restart_ice(&self) -> Result<()> {
        {
            let mut core = self.inner.core.lock().await;
            core.restart_ice();
            self.inner
                .ice_restart_requested
                .store(true, Ordering::Release);
        }

        // Not `IceGathering`: a gathering starts with the new credentials in the local description
        // (RFC 9429 section 3.5.1), so with `set_local_description`.
        // overflow: awaited — producer is the application in `restart_ice`.
        self.inner
            .driver_event_tx
            .send(PeerConnectionDriverEvent::WriteNotify)
            .await
            .map_err(|e| Error::Other(format!("{:?}", e)))
    }

    async fn get_configuration(&self) -> RTCConfiguration {
        let core = self.inner.core.lock().await;
        core.get_configuration().clone()
    }

    async fn set_configuration(&self, configuration: RTCConfiguration) -> Result<()> {
        // A mux gathers host candidates only and drops ICE servers, so relay-only would gather
        // nothing. Fail at the API boundary rather than killing the driver after the call has
        // already reported success.
        if self.is_muxed
            && configuration.ice_transport_policy()
                == rtc::peer_connection::configuration::RTCIceTransportPolicy::Relay
        {
            return Err(Error::Other(
                "a muxed connection gathers host candidates only and cannot use a relay-only \
                 ICE transport policy"
                    .to_owned(),
            ));
        }
        let (ice_servers, ice_transport_policy) = {
            let mut core = self.inner.core.lock().await;
            core.set_configuration(configuration)?;
            let configuration = core.get_configuration();
            (
                configuration.ice_servers().to_vec(),
                configuration.ice_transport_policy(),
            )
        };

        // overflow: awaited — producer is the application in `set_configuration`.
        self.inner
            .driver_event_tx
            .send(PeerConnectionDriverEvent::UpdateIceConfiguration {
                ice_servers,
                ice_transport_policy,
            })
            .await
            .map_err(|_| Error::Other("peer connection driver stopped".to_owned()))
    }

    async fn create_data_channel(
        &self,
        label: &str,
        options: Option<RTCDataChannelInit>,
    ) -> Result<Arc<dyn DataChannel>> {
        let (evt_tx, evt_rx) = channel(DRIVER_TO_DATA_CHANNEL_EVENT_CHANNEL_CAPACITY);
        // Take both locks before mutating the core: cancellation while registration is
        // blocked must not leave an orphan, and the driver must not announce OnOpen
        // before the local caller's recipient is registered. Driver dispatch releases
        // the core lock before acquiring the event registry.
        let channel_id = {
            let mut data_channels = self.inner.data_channel_events_tx.lock().await;
            let mut core = self.inner.core.lock().await;
            let rtc_dc = core.create_data_channel(label, options)?;
            let channel_id = rtc_dc.id();
            // Racing a `close()` that has already ended the streams: leave this one ended too.
            if !self.inner.is_closing() {
                data_channels.insert(channel_id, evt_tx);
            }
            channel_id
        };

        self.inner.wake_writes().await;

        Ok(Arc::new(DataChannelImpl::new(
            channel_id,
            self.inner.clone(),
            evt_rx,
        )))
    }

    /// Get the list of rtp sender
    async fn get_senders(&self) -> Vec<Arc<dyn RtpSender>> {
        let mut rtp_senders = vec![];
        for rtp_transceiver in self.get_transceivers().await {
            if let Ok(sender) = rtp_transceiver.sender().await
                && let Some(rtp_sender) = sender
            {
                rtp_senders.push(rtp_sender);
            }
        }
        rtp_senders
    }

    /// Get the list of rtp receiver
    async fn get_receivers(&self) -> Vec<Arc<dyn RtpReceiver>> {
        let mut rtp_receivers = vec![];
        for rtp_transceiver in self.get_transceivers().await {
            if let Ok(receiver) = rtp_transceiver.receiver().await
                && let Some(rtp_receiver) = receiver
            {
                rtp_receivers.push(rtp_receiver);
            }
        }
        rtp_receivers
    }

    /// Get the list of rtp transceiver
    async fn get_transceivers(&self) -> Vec<Arc<dyn RtpTransceiver>> {
        // In insertion order, which the map below does not have.
        let ids: Vec<RTCRtpTransceiverId> = {
            let core = self.inner.core.lock().await;
            core.get_transceivers().collect()
        };
        let current_ids: HashSet<_> = ids.iter().copied().collect();

        let mut rtp_transceivers = self.inner.rtp_transceivers.lock().await;
        // A description may have stopped one just now, without its track being unbound yet. And one
        // that is not stopped has been added since the ids were read.
        let mut stopped_ids = vec![];
        for (id, rtp_transceiver) in rtp_transceivers.iter() {
            if !current_ids.contains(id) && rtp_transceiver.unbind_if_stopped(&self.inner).await {
                stopped_ids.push(*id);
            }
        }
        for id in stopped_ids {
            rtp_transceivers.remove(&id);
        }
        ids.into_iter()
            .map(|id| {
                let rtp_transceiver = rtp_transceivers.entry(id).or_insert_with(|| {
                    Arc::new(RtpTransceiverImpl::new(id, Arc::clone(&self.inner)))
                });
                Arc::clone(rtp_transceiver) as Arc<dyn RtpTransceiver>
            })
            .collect()
    }

    /// Add a Track to the PeerConnection
    async fn add_track(&self, track: Arc<dyn TrackLocal>) -> Result<Arc<dyn RtpSender>> {
        let id: RTCRtpTransceiverId = {
            let mut core = self.inner.core.lock().await;
            core.add_track(track.track().await)?.into()
        };

        let mut rtp_transceivers = self.inner.rtp_transceivers.lock().await;
        rtp_transceivers
            .entry(id)
            .or_insert_with(|| Arc::new(RtpTransceiverImpl::new(id, Arc::clone(&self.inner))));

        let rtp_transceiver = rtp_transceivers
            .get(&id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?;

        let sender = Arc::new(RtpSenderImpl::new(
            id.into(),
            Arc::clone(&self.inner),
            track,
        ));
        rtp_transceiver
            .set_sender(Some(Arc::clone(&sender)))
            .await?;

        Ok(sender as Arc<dyn RtpSender>)
    }

    /// Remove a Track from the PeerConnection
    async fn remove_track(&self, sender: &Arc<dyn RtpSender>) -> Result<()> {
        {
            let mut core = self.inner.core.lock().await;
            core.remove_track(sender.id())?;
        }

        let rtp_transceivers = self.inner.rtp_transceivers.lock().await;
        // Without one the transceiver has stopped, which leaves nothing to do (W3C webrtc-pc,
        // `removeTrack`). The core knows the sender.
        if let Some(rtp_transceiver) = rtp_transceivers.get(&sender.id().into()) {
            rtp_transceiver.set_sender(None).await?;
        }

        Ok(())
    }

    /// Create a new RtpTransceiver(SendRecv or SendOnly) and add it to the set of transceivers
    async fn add_transceiver_from_track(
        &self,
        track: Arc<dyn TrackLocal>,
        init: Option<RTCRtpTransceiverInit>,
    ) -> Result<Arc<dyn RtpTransceiver>> {
        let id: RTCRtpTransceiverId = {
            let mut core = self.inner.core.lock().await;
            core.add_transceiver_from_track(track.track().await, init)?
        };

        let mut rtp_transceivers = self.inner.rtp_transceivers.lock().await;
        rtp_transceivers
            .entry(id)
            .or_insert_with(|| Arc::new(RtpTransceiverImpl::new(id, Arc::clone(&self.inner))));

        let rtp_transceiver = rtp_transceivers
            .get(&id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?;

        let sender = Arc::new(RtpSenderImpl::new(
            id.into(),
            Arc::clone(&self.inner),
            track,
        ));
        rtp_transceiver.set_sender(Some(sender)).await?;

        Ok(rtp_transceiver.clone() as Arc<dyn RtpTransceiver>)
    }

    /// Create a new RtpTransceiver and adds it to the set of transceivers
    async fn add_transceiver_from_kind(
        &self,
        kind: RtpCodecKind,
        init: Option<RTCRtpTransceiverInit>,
    ) -> Result<Arc<dyn RtpTransceiver>> {
        let (id, track) = {
            let mut core = self.inner.core.lock().await;
            let id = core.add_transceiver_from_kind(kind, init)?;
            (
                id,
                core.rtp_sender(id.into())
                    .map(|sender| sender.track().clone()),
            )
        };

        let mut rtp_transceivers = self.inner.rtp_transceivers.lock().await;
        rtp_transceivers
            .entry(id)
            .or_insert_with(|| Arc::new(RtpTransceiverImpl::new(id, Arc::clone(&self.inner))));

        let rtp_transceiver = rtp_transceivers
            .get(&id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?;

        if let Some(track) = track {
            let sender = Arc::new(RtpSenderImpl::new(
                id.into(),
                Arc::clone(&self.inner),
                Arc::new(TrackLocalStaticRTP::new(track)),
            ));
            rtp_transceiver.set_sender(Some(sender)).await?;
        }

        Ok(rtp_transceiver.clone() as Arc<dyn RtpTransceiver>)
    }

    /// Get a snapshot of accumulated statistics.
    async fn get_stats(&self, selector: StatsSelector) -> Result<RTCStatsReport> {
        let mut core = self.inner.core.lock().await;
        Ok(core.get_stats(self.inner.runtime.now(), selector))
    }

    async fn sctp(&self) -> Option<Arc<dyn SctpTransport>> {
        let core = self.inner.core.lock().await;

        // Walk the core's graph once, under the lock, and keep only the ids. A borrowed view
        // cannot cross an await, so the handle re-walks per call — and carries the ids so that
        // `id()` can stay synchronous.
        let (id, dtls_id, ice_id) = {
            let sctp = core.sctp()?;
            let dtls = sctp.transport();
            (sctp.id(), dtls.id(), dtls.ice_transport().id())
        };

        Some(Arc::new(SctpTransportImpl::new(
            id,
            dtls_id,
            ice_id,
            Arc::clone(&self.inner),
        )))
    }
}

#[cfg(all(test, any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")))]
pub(crate) use tests::{new_test_peer_connection, new_test_peer_connection_with_handler};

// A built-in provider is required: these construct real peer connections, and construction
// resolves a provider. The no-built-in configuration is exercised by the provider tests in
// `tests/`, which supply their own.
#[cfg(all(test, any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")))]
mod tests {
    use super::*;
    use crate::runtime::{channel, default_runtime, timeout};
    use rtc::peer_connection::RTCPeerConnectionBuilder;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::time::{Duration, Instant};

    #[derive(Clone)]
    struct DummyHandler;

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for DummyHandler {}

    pub(crate) async fn new_test_peer_connection() -> (
        Arc<PeerConnectionRef>,
        crate::runtime::Receiver<PeerConnectionDriverEvent>,
    ) {
        new_test_peer_connection_with_rebind(false).await
    }

    pub(crate) async fn new_test_peer_connection_with_rebind(
        discard_local_candidates_during_ice_restart: bool,
    ) -> (
        Arc<PeerConnectionRef>,
        crate::runtime::Receiver<PeerConnectionDriverEvent>,
    ) {
        build_test_peer_connection(
            Arc::new(DummyHandler),
            discard_local_candidates_during_ice_restart,
        )
    }

    /// A test connection whose events go to `handler`.
    pub(crate) async fn new_test_peer_connection_with_handler(
        handler: Arc<dyn PeerConnectionEventHandler>,
    ) -> (
        Arc<PeerConnectionRef>,
        crate::runtime::Receiver<PeerConnectionDriverEvent>,
    ) {
        build_test_peer_connection(handler, false)
    }

    /// A test connection whose events go to `handler`, with the ICE-restart rebind setting given.
    fn build_test_peer_connection(
        handler: Arc<dyn PeerConnectionEventHandler>,
        discard_local_candidates_during_ice_restart: bool,
    ) -> (
        Arc<PeerConnectionRef>,
        crate::runtime::Receiver<PeerConnectionDriverEvent>,
    ) {
        let core = RTCPeerConnectionBuilder::new()
            .build(Instant::now())
            .unwrap();
        let runtime = default_runtime().expect("test requires a runtime feature");
        let (driver_event_tx, driver_event_rx) = channel::<PeerConnectionDriverEvent>(1);

        let inner = Arc::new(PeerConnectionRef {
            core: Mutex::new(core),
            runtime,
            handler,
            driver_event_tx,
            write_pending: AtomicBool::new(false),
            write_backpressure: AtomicUsize::new(0),
            closing: AtomicBool::new(false),
            data_channel_send_buffer_limit: usize::MAX,
            data_channel_backpressure: crate::runtime::Notify::new(),
            data_channel_delivery_blocked: AtomicBool::new(false),
            data_channel_consumed: crate::runtime::Notify::new(),
            data_channel_events_tx: Mutex::new(HashMap::new()),
            track_remote_events_tx: Mutex::new(HashMap::new()),
            track_local_events_tx: Mutex::new(HashMap::new()),
            rtp_transceivers: Mutex::new(HashMap::new()),
            discard_local_candidates_during_ice_restart,
            ice_restart_rebind_pending: AtomicBool::new(false),
            ice_restart_requested: AtomicBool::new(false),
        });

        (inner, driver_event_rx)
    }

    /// `get_transceivers` may be the first to find that a description has stopped a transceiver, while
    /// the task that applies the description has yet to unbind the track.
    #[test]
    fn get_transceivers_unbinds_the_track_of_a_stopped_one() {
        use rtc::media_stream::MediaStreamTrack;
        use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpEncodingParameters};
        let rt = default_runtime().expect("test requires a runtime feature");
        rt.block_on(Box::pin(async {
            let core = || {
                let mut media_engine = MediaEngine::default();
                media_engine.register_default_codecs().unwrap();
                RTCPeerConnectionBuilder::new()
                    .with_media_engine(media_engine)
                    .build(Instant::now())
                    .unwrap()
            };
            let (inner, _driver_event_rx) = new_test_peer_connection().await;
            *inner.core.lock().await = core();
            let pc = PeerConnectionImpl {
                inner,
                driver_handle: Mutex::new(None),
                driver_stopped: Mutex::new(None),
                dedicated_reactor: false,
                is_muxed: false,
            };
            let codec = RTCRtpCodec::default()
                .with_mime_type("video/VP8".to_owned())
                .with_clock_rate(90000);
            let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
                "stream".to_owned(),
                "track".to_owned(),
                "label".to_owned(),
                RtpCodecKind::Video,
                vec![RTCRtpEncodingParameters::default().with_codec(codec)],
            )));
            pc.add_track(track.clone()).await.unwrap();
            assert_eq!(pc.get_transceivers().await.len(), 1);
            assert!(track.ctx.lock().await.is_some());

            // Only the core has the answer, which rejects the section.
            let now = Instant::now();
            {
                let mut local = pc.inner.core.lock().await;
                let mut remote = core();
                let offer = local.create_offer(None).unwrap();
                local.set_local_description(now, offer.clone()).unwrap();
                remote.set_remote_description(now, offer).unwrap();
                let answer = remote.create_answer(None).unwrap().sdp;
                assert!(answer.contains("m=video 9 "));
                let answer = answer.replace("m=video 9 ", "m=video 0 ");
                let answer = RTCSessionDescription::answer(answer).unwrap();
                local.set_remote_description(now, answer).unwrap();
            }
            assert!(pc.get_transceivers().await.is_empty());
            assert!(track.ctx.lock().await.is_none());
            assert!(pc.inner.track_local_events_tx.lock().await.is_empty());
            assert!(pc.inner.rtp_transceivers.lock().await.is_empty());
        }));
    }

    // The flag is one switch with two halves: the core discards the stale candidates, this layer
    // replaces the sockets those candidates named. A connection that did not ask for it must not
    // arm the rebind at all — otherwise every restart pays for a rebind nobody wanted.
    #[test]
    fn mark_ice_restart_rebind_pending_is_gated_on_the_setting() {
        let rt = default_runtime().expect("test requires a runtime feature");
        rt.block_on(Box::pin(async move {
            for enabled in [false, true] {
                let (inner, _rx) = new_test_peer_connection_with_rebind(enabled).await;
                assert!(
                    !inner.ice_restart_rebind_pending.load(Ordering::Acquire),
                    "nothing is armed before a restart"
                );

                inner.mark_ice_restart_rebind_pending();

                assert_eq!(
                    enabled,
                    inner.ice_restart_rebind_pending.load(Ordering::Acquire),
                    "rebind armed only when the setting asked for it"
                );
            }
        }));
    }

    // Transports are built inside the driver's own future, on the runtime that will poll them.
    // That makes bind and wrap failures happen *after* `build()` has spawned the driver, so the
    // init channel is what carries them back. Without it `build()` would hand back a healthy
    // -looking connection in front of a dead driver — which looks exactly like the stall this
    // work is fixing.
    #[test]
    fn build_reports_a_bind_failure_instead_of_returning_a_dead_connection() {
        let rt = default_runtime().expect("test requires a runtime feature");
        rt.clone().block_on(Box::pin(async move {
            // Not an address on this host: `EADDRNOTAVAIL`.
            let result = PeerConnectionBuilder::new()
                .with_handler(Arc::new(DummyHandler))
                .with_runtime(rt)
                .with_udp_addrs(vec!["1.2.3.4:5"])
                .build()
                .await;

            assert!(
                result.is_err(),
                "build() must surface the driver's bind failure"
            );
        }));
    }

    /// A connection that has applied a remote offer and has no driver, with its event queue (which
    /// holds one event) drained as a driver iteration would leave it.
    async fn connection_with_remote_offer() -> (
        PeerConnectionImpl,
        crate::runtime::Receiver<PeerConnectionDriverEvent>,
    ) {
        let connection = |inner| PeerConnectionImpl {
            inner,
            driver_handle: Mutex::new(None),
            driver_stopped: Mutex::new(None),
            dedicated_reactor: false,
            is_muxed: false,
        };
        let (remote, _remote_events) = new_test_peer_connection().await;
        let remote = connection(remote);
        let _dc = remote.create_data_channel("test", None).await.unwrap();
        let offer = remote.create_offer(None).await.unwrap();

        let (inner, mut driver_event_rx) = new_test_peer_connection().await;
        let pc = connection(inner);
        pc.set_remote_description(offer).await.unwrap();
        assert!(matches!(
            driver_event_rx.try_recv(),
            Ok(PeerConnectionDriverEvent::WriteNotify)
        ));
        pc.inner.write_pending.store(false, Ordering::Release);
        (pc, driver_event_rx)
    }

    fn remote_candidate(candidate: &str) -> RTCIceCandidateInit {
        RTCIceCandidateInit::default()
            .with_candidate(candidate.to_owned())
            .with_sdp_mid("0".to_owned())
            .with_sdp_mline_index(0)
    }

    // The agent wants the pairs of a trickled candidate checked at once, and an mDNS name queried.
    // The driver only sees that if it is woken to poll the core again. Several candidates that
    // arrive before it runs need one wake.
    #[test]
    fn add_ice_candidate_wakes_driver() {
        let rt = default_runtime().expect("test requires a runtime feature");
        rt.block_on(Box::pin(async {
            for address in ["127.0.0.1", "5b3e4a1c-2f0d-4c57-9a55-0d6c1f2e7a90.local"] {
                let (pc, mut driver_event_rx) = connection_with_remote_offer().await;
                for port in 50000..50010 {
                    let candidate =
                        format!("candidate:1 1 udp 2130706431 {address} {port} typ host");
                    pc.add_ice_candidate(remote_candidate(&candidate))
                        .await
                        .unwrap();
                }
                assert!(
                    matches!(
                        driver_event_rx.try_recv(),
                        Ok(PeerConnectionDriverEvent::WriteNotify)
                    ),
                    "no wake for a candidate with address {address}"
                );
                assert!(driver_event_rx.try_recv().is_err(), "one wake is enough");
            }
        }));
    }

    // The event that has the driver dial a passive TCP candidate wakes it as well.
    #[test]
    fn add_ice_candidate_sends_one_event_for_a_tcp_passive_candidate() {
        let rt = default_runtime().expect("test requires a runtime feature");
        rt.block_on(Box::pin(async {
            let (pc, mut driver_event_rx) = connection_with_remote_offer().await;
            pc.add_ice_candidate(remote_candidate(
                "candidate:1 1 tcp 2105458943 127.0.0.1 50000 typ host tcptype passive",
            ))
            .await
            .unwrap();
            assert!(matches!(
                driver_event_rx.try_recv(),
                Ok(PeerConnectionDriverEvent::RemoteIceTcpPassiveCandidates { .. })
            ));
            assert!(driver_event_rx.try_recv().is_err());
        }));
    }

    #[test]
    fn create_data_channel_wakes_driver() {
        // Drive on the runtime under test rather than a bare executor: `timeout` below arms
        // a real timer, which needs that runtime's reactor.
        let rt = default_runtime().expect("test requires a runtime feature");
        rt.block_on(Box::pin(async {
            let (inner, mut driver_event_rx) = new_test_peer_connection().await;

            let pc = PeerConnectionImpl {
                inner,
                driver_handle: Mutex::new(None),
                driver_stopped: Mutex::new(None),
                dedicated_reactor: false,
                is_muxed: false,
            };

            let _dc = pc.create_data_channel("test", None).await.unwrap();

            let event = timeout(&*rt, Duration::from_secs(1), driver_event_rx.recv())
                .await
                .expect("driver should be woken within 1s")
                .expect("driver event channel should not be closed");
            assert!(matches!(event, PeerConnectionDriverEvent::WriteNotify));
        }));
    }

    #[test]
    fn cancelling_channel_creation_cannot_leave_an_unregistered_core_channel() {
        use futures::FutureExt;

        let runtime = default_runtime().expect("test requires a runtime feature");
        runtime.block_on(Box::pin(async {
            let (inner, _events) = new_test_peer_connection().await;
            let connection = PeerConnectionImpl {
                inner: inner.clone(),
                driver_handle: Mutex::new(None),
                driver_stopped: Mutex::new(None),
                dedicated_reactor: false,
                is_muxed: false,
            };
            let registration = inner.data_channel_events_tx.lock().await;
            let mut creating = Box::pin(connection.create_data_channel("cancelled", None));
            assert!(creating.as_mut().now_or_never().is_none());
            drop(creating);
            drop(registration);

            assert!(
                inner
                    .core
                    .lock()
                    .await
                    .data_channel(RTCDataChannelId::default())
                    .is_none(),
                "a cancelled caller must not leave a channel the driver can announce as incoming"
            );
        }));
    }

    fn tcp_passive_of(desc: &RTCSessionDescription) -> Vec<Candidate> {
        remote_tcp_passive_candidates(desc, &ice_credentials(desc))
    }

    fn remote_offer(media: &str) -> RTCSessionDescription {
        let sdp = format!(
            "v=0\r\n\
             o=- 0 0 IN IP4 127.0.0.1\r\n\
             s=-\r\n\
             t=0 0\r\n\
             {media}"
        );
        RTCSessionDescription::offer(sdp).unwrap()
    }

    const APP_M_LINE: &str = "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=ice-ufrag:abcd\r\n\
         a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
         a=mid:0\r\n";

    // webrtc#920: a peer that puts its candidates in the SDP instead of trickling them must
    // still be dialed, and only its passive TCP candidates are dialable.
    #[test]
    fn remote_tcp_passive_candidates_keeps_only_passive_tcp() {
        let desc = remote_offer(&format!(
            "{APP_M_LINE}\
             a=candidate:1 1 udp 2130706431 10.0.0.1 5000 typ host\r\n\
             a=candidate:2 1 tcp 1671430143 10.0.0.1 9 typ host tcptype active\r\n\
             a=candidate:3 1 tcp 1671430143 10.0.0.1 5001 typ host tcptype passive\r\n\
             a=candidate:4 1 tcp 1671430143 10.0.0.1 5002 typ host tcptype so\r\n"
        ));

        let found = tcp_passive_of(&desc);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].address(), "10.0.0.1");
        assert_eq!(found[0].port(), 5001);
        assert_eq!(found[0].tcp_type(), TcpType::Passive);
    }

    // Nobody listens on a transport that is not used.
    #[test]
    fn remote_tcp_passive_candidates_ignores_other_transports() {
        let candidate = "a=candidate:1 1 tcp 1671430143 10.0.0.1 5001 typ host tcptype passive";
        for section in [
            format!("m=audio 0 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\n{candidate}\r\n"),
            format!(
                "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\na=ice-ufrag:other\r\n\
                 a=ice-pwd:otherotherotherotherother\r\n{candidate}\r\n"
            ),
        ] {
            let desc = remote_offer(&format!("{APP_M_LINE}{section}"));
            assert!(tcp_passive_of(&desc).is_empty(), "{section}");
        }
    }

    #[test]
    fn ice_credentials_are_those_of_the_transport() {
        let section = |port: u16, mid: &str, ufrag: &str| {
            format!(
                "m=audio {port} UDP/TLS/RTP/SAVPF 111\r\na=mid:{mid}\r\na=ice-ufrag:{ufrag}\r\n\
                 a=ice-pwd:{}\r\n",
                ufrag.repeat(24)
            )
        };
        let (a, b) = (section(9, "0", "a"), section(9, "1", "b"));
        let session = "a=ice-ufrag:s\r\na=ice-pwd:ssssssssssssssssssssssss\r\n";
        for (sdp, expected) in [
            (a.clone() + &b, "a"),
            (section(0, "0", "a") + &b, "b"),
            (a.replace("m=audio", "m=text") + &b, "b"),
            (format!("a=group:BUNDLE 1 0\r\n{a}{b}"), "b"),
            (
                format!("a=group:BUNDLE 0 1\r\n{}{b}", section(0, "0", "a")),
                "b",
            ),
            (format!("{session}{a}"), "a"),
            (
                format!("{session}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\n"),
                "s",
            ),
        ] {
            let (ufrag, _) = ice_credentials(&remote_offer(&sdp)).unwrap();
            assert_eq!(ufrag, expected, "{sdp}");
        }
    }

    #[test]
    fn remote_tcp_passive_candidates_skips_malformed_candidate() {
        let desc = remote_offer(&format!(
            "{APP_M_LINE}\
             a=candidate:garbage\r\n\
             a=candidate:3 1 tcp 1671430143 10.0.0.1 5001 typ host tcptype passive\r\n"
        ));

        let found = tcp_passive_of(&desc);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].port(), 5001);
    }

    #[test]
    fn remote_tcp_passive_candidates_empty_without_candidates() {
        assert!(tcp_passive_of(&remote_offer(APP_M_LINE)).is_empty());
    }
}

/// End-to-end tests that the sans-I/O core's timing-dependent behaviour is driven by the
/// runtime's clock rather than the wall clock.
///
/// These are the acceptance criteria for the deterministic-time work: the pluggable-runtime
/// post claims `MockRuntime` makes ICE timeouts, DTLS retransmits and SCTP RTO testable
/// instantly, and until the driver read `Runtime::now()` that was not true.
#[cfg(all(test, feature = "runtime-mock"))]
mod virtual_clock_tests {
    use super::*;
    use crate::runtime::mock::{MockRuntime, MockUDPNetwork};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    /// Records the ICE connection states a peer reports, so a test can assert a transition
    /// without polling internal state.
    #[derive(Debug, Default)]
    struct StateRecorder {
        ice: StdMutex<Vec<RTCIceConnectionState>>,
        /// Locally gathered candidates not yet handed to the peer.
        pending_candidates: StdMutex<Vec<RTCIceCandidateInit>>,
        conn: StdMutex<Vec<RTCPeerConnectionState>>,
    }

    impl StateRecorder {
        fn ice_states(&self) -> Vec<RTCIceConnectionState> {
            self.ice.lock().expect("recorder poisoned").clone()
        }

        fn saw_ice(&self, state: RTCIceConnectionState) -> bool {
            self.ice_states().contains(&state)
        }

        fn saw_conn(&self, state: RTCPeerConnectionState) -> bool {
            self.conn
                .lock()
                .expect("recorder poisoned")
                .contains(&state)
        }

        fn conn_states(&self) -> Vec<RTCPeerConnectionState> {
            self.conn.lock().expect("recorder poisoned").clone()
        }

        fn take_candidates(&self) -> Vec<RTCIceCandidateInit> {
            std::mem::take(&mut *self.pending_candidates.lock().expect("recorder poisoned"))
        }
    }

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for StateRecorder {
        async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
            self.ice.lock().expect("recorder poisoned").push(state);
        }

        async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
            self.conn.lock().expect("recorder poisoned").push(state);
        }

        async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
            if let Ok(init) = event.candidate.to_json() {
                self.pending_candidates
                    .lock()
                    .expect("recorder poisoned")
                    .push(init);
            }
        }
    }

    /// Let the driver threads run. `MockRuntime::spawn` gives each task its own OS thread, so
    /// the test thread has to yield for them to make progress — but it yields, it does not
    /// wait on a protocol deadline. Every *protocol* timeout is reached by advancing the
    /// virtual clock, never by sleeping.
    fn settle() {
        std::thread::yield_now();
        std::thread::sleep(Duration::from_millis(2));
    }

    /// Advance both peers' clocks together and let their drivers run.
    fn advance_both(a: &MockRuntime, b: &MockRuntime, delta: Duration) {
        a.clock().advance(delta);
        b.clock().advance(delta);
        settle();
    }

    struct Peer {
        pc: Box<dyn PeerConnection>,
        rt: Arc<MockRuntime>,
        rec: Arc<StateRecorder>,
    }

    /// How far the virtual clock is pushed ahead of the wall clock before anything is built.
    ///
    /// This is what makes these tests *falsifiable*. Both clocks start at roughly the same
    /// instant, so a driver reading the wall clock behaves almost identically to one reading a
    /// virtual clock that has barely moved — the bug hides. Offsetting the virtual clock by an
    /// hour first means a wall-clock read is an hour in the past relative to every deadline the
    /// core computes, and nothing works at all.
    const CLOCK_OFFSET: Duration = Duration::from_secs(3600);

    async fn build_peer(network: &Arc<MockUDPNetwork>) -> Peer {
        let rt = Arc::new(MockRuntime::with_network(Arc::clone(network)));
        rt.clock().advance(CLOCK_OFFSET);
        let rec = Arc::new(StateRecorder::default());
        // mDNS binds the fixed port 5353, which two peers on one mock network would collide
        // on (a real stack shares it via SO_REUSEADDR). Resolving `.local` candidates is not
        // what these tests are about, so turn it off rather than model port sharing.
        let setting_engine = SettingEngineBuilder::new()
            .with_multicast_dns_mode(rtc::ice::mdns::MulticastDnsMode::Disabled)
            .build();
        let pc = PeerConnectionBuilder::new()
            .with_setting_engine(setting_engine)
            .with_runtime(Arc::clone(&rt) as Arc<dyn Runtime>)
            .with_handler(Arc::clone(&rec) as Arc<dyn PeerConnectionEventHandler>)
            .with_udp_addrs(vec!["127.0.0.1:0"])
            .build()
            .await
            .expect("a peer connection builds on the mock runtime");
        Peer {
            pc: Box::new(pc),
            rt,
            rec,
        }
    }

    /// Two peers, ICE-connected, entirely on the mock network under virtual clocks.
    ///
    /// Returns once both report `Connected`, or panics with what they did report.
    async fn connect_pair(network: &Arc<MockUDPNetwork>) -> (Peer, Peer) {
        let offerer = build_peer(network).await;
        let answerer = build_peer(network).await;

        offerer
            .pc
            .create_data_channel("probe", None)
            .await
            .expect("create data channel");

        let offer = offerer.pc.create_offer(None).await.expect("create offer");
        offerer
            .pc
            .set_local_description(offer.clone())
            .await
            .expect("set local description");
        answerer
            .pc
            .set_remote_description(offer)
            .await
            .expect("set remote description");
        let answer = answerer
            .pc
            .create_answer(None)
            .await
            .expect("create answer");
        answerer
            .pc
            .set_local_description(answer.clone())
            .await
            .expect("set local description");
        offerer
            .pc
            .set_remote_description(answer)
            .await
            .expect("set remote description");

        // Drive the connectivity checks by advancing time, not by waiting for it, trickling
        // each peer's gathered candidates to the other as they appear.
        for _ in 0..200 {
            for c in offerer.rec.take_candidates() {
                answerer.pc.add_ice_candidate(c).await.ok();
            }
            for c in answerer.rec.take_candidates() {
                offerer.pc.add_ice_candidate(c).await.ok();
            }
            if offerer.rec.saw_ice(RTCIceConnectionState::Connected)
                && answerer.rec.saw_ice(RTCIceConnectionState::Connected)
            {
                return (offerer, answerer);
            }
            advance_both(&offerer.rt, &answerer.rt, Duration::from_millis(50));
        }

        panic!(
            "ICE did not connect under the virtual clock; offerer saw {:?}, answerer saw {:?}",
            offerer.rec.ice_states(),
            answerer.rec.ice_states()
        );
    }

    /// DTLS and SCTP are the other two behaviours the pluggable-runtime post names. Both sit
    /// *behind* ICE: the handshake only starts once a candidate pair is selected, and SCTP's
    /// association only once DTLS completes. So a data channel opening at all is the
    /// end-to-end proof that both of their timers ran on the virtual clock — the DTLS
    /// handshake's retransmit timer and SCTP's INIT/RTO are the only things that can drive
    /// them, and no wall-clock time is available for either.
    #[test]
    fn dtls_and_sctp_complete_under_a_virtual_clock() {
        let network = Arc::new(MockUDPNetwork::new());
        let driver = MockRuntime::new();
        let wall_clock_start = std::time::Instant::now();

        driver.block_on(Box::pin(async {
            let (offerer, answerer) = connect_pair(&network).await;

            // The data channel created during `connect_pair` can only open once DTLS has
            // handshaken and SCTP has established its association.
            let mut opened = false;
            for _ in 0..400 {
                if offerer.rec.saw_conn(RTCPeerConnectionState::Connected)
                    && answerer.rec.saw_conn(RTCPeerConnectionState::Connected)
                {
                    opened = true;
                    break;
                }
                advance_both(&offerer.rt, &answerer.rt, Duration::from_millis(25));
            }

            assert!(
                opened,
                "DTLS + SCTP must complete on the virtual clock; offerer {:?}, answerer {:?}",
                offerer.rec.conn_states(),
                answerer.rec.conn_states()
            );
        }));

        assert!(
            wall_clock_start.elapsed() < Duration::from_secs(5),
            "a virtual-clock test must not spend real time: took {:?}",
            wall_clock_start.elapsed()
        );
    }

    /// **The headline claim.** ICE consent freshness (RFC 7675) fails when a peer stops
    /// answering; advancing only the virtual clock must produce that transition, with no
    /// wall-clock time spent waiting for it.
    ///
    /// The answerer's clock is deliberately left frozen: it stops responding to consent
    /// checks not because it is gone but because, from the offerer's point of view, no
    /// answers arrive within the window.
    #[test]
    fn ice_consent_expires_when_only_the_virtual_clock_advances() {
        let network = Arc::new(MockUDPNetwork::new());
        let driver = MockRuntime::new();
        let wall_clock_start = std::time::Instant::now();

        driver.block_on(Box::pin(async {
            let (offerer, answerer) = connect_pair(&network).await;

            // Stop the answerer answering: it can no longer confirm consent.
            answerer.pc.close().await.expect("close answerer");
            settle();

            // Consent has not expired yet: the transition below is produced by advancing the
            // clock, not by closing the peer.
            settle();
            assert!(
                !offerer.rec.saw_ice(RTCIceConnectionState::Disconnected),
                "closing the peer must not by itself disconnect the offerer"
            );

            // Thirty seconds of protocol time, none of it real.
            for _ in 0..120 {
                if offerer.rec.saw_ice(RTCIceConnectionState::Disconnected)
                    || offerer.rec.saw_ice(RTCIceConnectionState::Failed)
                {
                    break;
                }
                offerer.rt.clock().advance(Duration::from_secs(1));
                settle();
            }

            let states = offerer.rec.ice_states();
            assert!(
                states.contains(&RTCIceConnectionState::Disconnected)
                    || states.contains(&RTCIceConnectionState::Failed),
                "consent should have expired once the virtual clock passed the window; saw {states:?}"
            );
        }));

        // The negative half: the whole scenario covered ~2 minutes of protocol time. If any
        // of it had been spent on the wall clock, this would fail — which is exactly how a
        // regression that reintroduced `Instant::now()` in the driver would surface.
        assert!(
            wall_clock_start.elapsed() < Duration::from_secs(5),
            "a virtual-clock test must not spend real time: took {:?}",
            wall_clock_start.elapsed()
        );
    }

    /// Advancing a mock clock moves the instant the core is told, and moves the wall clock
    /// not at all. Removing `Runtime::now()` from the driver breaks the first assertion.
    #[test]
    fn advancing_the_mock_clock_does_not_advance_the_wall_clock() {
        let rt = MockRuntime::new();
        let clock = rt.clock();

        let virtual_before = rt.now();
        let wall_before = std::time::Instant::now();

        clock.advance(Duration::from_secs(30));

        assert_eq!(
            rt.now().duration_since(virtual_before),
            Duration::from_secs(30),
            "the runtime's clock must report exactly what was advanced"
        );
        assert!(
            wall_before.elapsed() < Duration::from_millis(500),
            "advancing virtual time must not sleep: {:?} of real time passed",
            wall_before.elapsed()
        );
    }

    /// Each `MockRuntime` owns its clock, so advancing one leaves the other where it was.
    /// That independence is what lets these tests run in parallel without interfering.
    #[test]
    fn clocks_are_independent_across_runtimes() {
        let a = MockRuntime::new();
        let b = MockRuntime::new();

        let b_before = b.now();
        a.clock().advance(Duration::from_secs(60));

        assert_eq!(
            b.now(),
            b_before,
            "advancing one clock must not move another"
        );
        assert!(a.now() > b.now());
    }

    #[test]
    fn statistics_have_the_time_of_the_runtime() {
        let network = Arc::new(MockUDPNetwork::new());
        let driver = MockRuntime::new();
        driver.block_on(Box::pin(async {
            let peer = build_peer(&network).await;
            for _ in 0..2 {
                let report = peer.pc.get_stats(StatsSelector::None).await.unwrap();
                let stats = &report.peer_connection().expect("its statistics").stats;
                let unix = stats.timestamp.duration_since_unix_epoch();
                assert_eq!(stats.timestamp.instant(unix), peer.rt.now());
                peer.rt.clock().advance(Duration::from_secs(30));
            }
        }));
    }

    #[test]
    fn ice_connects_under_a_virtual_clock() {
        let network = Arc::new(MockUDPNetwork::new());
        let driver = MockRuntime::new();
        driver.block_on(Box::pin(async {
            let (offerer, answerer) = connect_pair(&network).await;
            assert!(offerer.rec.saw_ice(RTCIceConnectionState::Connected));
            assert!(answerer.rec.saw_ice(RTCIceConnectionState::Connected));
        }));
    }
}

/// Closing a connection whose selected pair runs through a TURN relay.
///
/// Every peer and the TURN server share one [`MockRuntime`], and time moves only when all of
/// its tasks are parked, straight to the next timer. Nothing here depends on how fast the task
/// threads run, so each outcome is the one the protocol produces, not a race.
#[cfg(all(test, feature = "runtime-mock"))]
mod relayed_close_tests {
    use super::*;
    use crate::runtime::mock::MockRuntime;
    use rtc::shared::{TransportContext, TransportProtocol};
    use rtc::stun::message::{
        CLASS_INDICATION, CLASS_REQUEST, Getter, METHOD_REFRESH, METHOD_SEND,
        Message as StunMessage,
    };
    use rtc::turn::proto::lifetime::Lifetime;
    use rtc::turn::server::{AllocationId, Authenticator, Event, Server, ServerConfig};
    use std::net::SocketAddr;
    use std::sync::Mutex as StdMutex;

    const PASSWORD: &str = "pass";

    /// What a TURN client sent the server on its control connection.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ControlDatagram {
        /// Application data for a peer: ChannelData or a Send indication.
        Data,
        /// A Refresh request with this LIFETIME; zero releases the allocation.
        Refresh(Duration),
        /// Any other TURN message.
        Other,
    }

    impl ControlDatagram {
        fn classify(datagram: &[u8]) -> Self {
            if datagram.first().is_some_and(|byte| byte & 0xc0 == 0x40) {
                return Self::Data;
            }
            let mut message = StunMessage::new();
            message.raw = datagram.to_vec();
            if message.decode().is_err() {
                return Self::Other;
            }
            if message.typ.method == METHOD_SEND && message.typ.class == CLASS_INDICATION {
                return Self::Data;
            }
            if message.typ.method == METHOD_REFRESH && message.typ.class == CLASS_REQUEST {
                let mut lifetime = Lifetime::default();
                return match lifetime.get_from(&message) {
                    Ok(()) => Self::Refresh(lifetime.0),
                    Err(_) => Self::Other,
                };
            }
            Self::Other
        }
    }

    struct AnyUser;

    impl Authenticator for AnyUser {
        fn credential_key(&self, username: &str, realm: &str) -> Option<Vec<u8>> {
            rtc::stun::integrity::MessageIntegrity::long_term_integrity_key(
                username.into(),
                realm.into(),
                PASSWORD.into(),
                rtc::crypto::default_provider().ok()?.crypto(),
            )
            .ok()
        }

        fn allow_peer(&self, _username: &str, _peer: SocketAddr) -> bool {
            true
        }
    }

    /// rtc's sans-I/O UDP TURN server, hosted on the mock network, recording what each client
    /// sends on its control connection.
    struct MockTurnServer {
        addr: SocketAddr,
        server: StdMutex<Server>,
        control: Arc<dyn crate::runtime::AsyncUdpSocket>,
        relays: StdMutex<HashMap<AllocationId, Arc<dyn crate::runtime::AsyncUdpSocket>>>,
        next_port: StdMutex<u16>,
        received: StdMutex<Vec<(SocketAddr, ControlDatagram)>>,
        runtime: Arc<MockRuntime>,
    }

    impl MockTurnServer {
        fn start(runtime: &Arc<MockRuntime>) -> Arc<Self> {
            let addr: SocketAddr = "127.0.0.2:3478".parse().unwrap();
            let server = Server::new(
                ServerConfig::default(),
                Arc::new(AnyUser),
                rtc::crypto::default_provider().unwrap(),
                runtime.now(),
            )
            .unwrap();
            let host = Arc::new(Self {
                addr,
                server: StdMutex::new(server),
                control: runtime.network().bind(addr).unwrap(),
                relays: StdMutex::new(HashMap::new()),
                next_port: StdMutex::new(40000),
                received: StdMutex::new(Vec::new()),
                runtime: Arc::clone(runtime),
            });
            let serving = Arc::clone(&host);
            runtime.spawn(Box::pin(async move {
                let mut buf = vec![0u8; 2048];
                while let Ok((n, from)) = serving.control.recv_from(&mut buf).await {
                    serving
                        .received
                        .lock()
                        .unwrap()
                        .push((from, ControlDatagram::classify(&buf[..n])));
                    let transport =
                        TransportContext::new(serving.addr, from, TransportProtocol::UDP);
                    let now = serving.runtime.now();
                    let _ =
                        serving
                            .server
                            .lock()
                            .unwrap()
                            .handle_datagram(now, transport, &buf[..n]);
                    serving.pump();
                }
            }));
            host
        }

        fn url(&self) -> String {
            format!("turn:{}?transport=udp", self.addr)
        }

        fn allocation_count(&self) -> usize {
            self.server.lock().unwrap().allocation_count()
        }

        /// What `client` sent on its control connection, oldest first.
        fn received_from(&self, client: SocketAddr) -> Vec<ControlDatagram> {
            self.received
                .lock()
                .unwrap()
                .iter()
                .filter(|(from, _)| *from == client)
                .map(|(_, datagram)| *datagram)
                .collect()
        }

        /// The client whose control connection released an allocation.
        fn releasing_client(&self) -> Option<SocketAddr> {
            self.received
                .lock()
                .unwrap()
                .iter()
                .find(|(_, datagram)| *datagram == ControlDatagram::Refresh(Duration::ZERO))
                .map(|(from, _)| *from)
        }

        /// Carries out every network action the server has queued.
        fn pump(self: &Arc<Self>) {
            loop {
                let event = self.server.lock().unwrap().poll_event();
                let Some(event) = event else {
                    return;
                };
                match event {
                    Event::AllocateRelay { allocation_id, .. } => self.bind_relay(allocation_id),
                    Event::ReleaseRelay { allocation_id, .. } => {
                        self.relays.lock().unwrap().remove(&allocation_id);
                    }
                    Event::SendToClient {
                        transport, data, ..
                    } => {
                        let _ = futures::FutureExt::now_or_never(
                            self.control.send_to(&data, transport.peer_addr),
                        );
                    }
                    Event::SendToPeer {
                        allocation_id,
                        peer,
                        data,
                        ..
                    } => {
                        let relay = self.relays.lock().unwrap().get(&allocation_id).cloned();
                        if let Some(relay) = relay {
                            let _ = futures::FutureExt::now_or_never(relay.send_to(&data, peer));
                        }
                    }
                    _ => {}
                }
            }
        }

        fn bind_relay(self: &Arc<Self>, allocation_id: AllocationId) {
            let port = {
                let mut next_port = self.next_port.lock().unwrap();
                *next_port += 1;
                *next_port
            };
            let relay_addr = SocketAddr::new(self.addr.ip(), port);
            let relay: Arc<dyn crate::runtime::AsyncUdpSocket> =
                self.runtime.network().bind(relay_addr).unwrap();
            self.relays
                .lock()
                .unwrap()
                .insert(allocation_id, Arc::clone(&relay));
            let now = self.runtime.now();
            let _ =
                self.server
                    .lock()
                    .unwrap()
                    .complete_allocate(now, allocation_id, Ok(relay_addr));
            let serving = Arc::clone(self);
            self.runtime.spawn(Box::pin(async move {
                let mut buf = vec![0u8; 2048];
                while let Ok((n, from)) = relay.recv_from(&mut buf).await {
                    if !serving.relays.lock().unwrap().contains_key(&allocation_id) {
                        return;
                    }
                    let now = serving.runtime.now();
                    let _ = serving.server.lock().unwrap().handle_peer_data(
                        now,
                        allocation_id,
                        from,
                        &buf[..n],
                    );
                    serving.pump();
                }
            }));
        }
    }

    /// What one peer has reported through its handler.
    #[derive(Default)]
    struct Observed {
        connection: StdMutex<Vec<RTCPeerConnectionState>>,
        candidates: StdMutex<Vec<RTCIceCandidateInit>>,
        channel_opened: AtomicBool,
        channel_closed: Arc<AtomicBool>,
        runtime: StdMutex<Option<Arc<MockRuntime>>>,
    }

    impl Observed {
        fn saw(&self, state: RTCPeerConnectionState) -> bool {
            self.connection.lock().unwrap().contains(&state)
        }
    }

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for Observed {
        async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
            self.connection.lock().unwrap().push(state);
        }

        async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
            if let Ok(init) = event.candidate.to_json() {
                self.candidates.lock().unwrap().push(init);
            }
        }

        async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
            self.channel_opened.store(true, Ordering::SeqCst);
            let closed = Arc::clone(&self.channel_closed);
            let runtime = self.runtime.lock().unwrap().clone().unwrap();
            runtime.spawn(Box::pin(async move {
                while let Some(event) = data_channel.poll().await {
                    if matches!(event, DataChannelEvent::OnClose) {
                        break;
                    }
                }
                closed.store(true, Ordering::SeqCst);
            }));
        }
    }

    struct RelayedPeer {
        pc: Box<dyn PeerConnection>,
        observed: Arc<Observed>,
    }

    /// A peer that may only use relay candidates from `turn`.
    async fn relayed_peer(runtime: &Arc<MockRuntime>, turn: &MockTurnServer) -> RelayedPeer {
        let observed = Arc::new(Observed::default());
        *observed.runtime.lock().unwrap() = Some(Arc::clone(runtime));
        let configuration = RTCConfigurationBuilder::new()
            .with_ice_servers(vec![
                RTCIceServer::default()
                    .with_urls(vec![turn.url()])
                    .with_username("user".into())
                    .with_credential(PASSWORD.into()),
            ])
            .with_ice_transport_policy(RTCIceTransportPolicy::Relay)
            .build();
        let setting_engine = SettingEngineBuilder::new()
            .with_multicast_dns_mode(rtc::ice::mdns::MulticastDnsMode::Disabled)
            .build();
        let pc = PeerConnectionBuilder::new()
            .with_configuration(configuration)
            .with_setting_engine(setting_engine)
            .with_runtime(Arc::clone(runtime) as Arc<dyn Runtime>)
            .with_handler(Arc::clone(&observed) as Arc<dyn PeerConnectionEventHandler>)
            .with_udp_addrs(vec!["127.0.0.1:0"])
            .build()
            .await
            .expect("a relay-only peer connection builds on the mock runtime");
        RelayedPeer {
            pc: Box::new(pc),
            observed,
        }
    }

    /// Lets every task run to a standstill, then moves time to the next timer. Returns `false`
    /// when no timer is pending, since nothing else can happen then.
    fn step(runtime: &MockRuntime) -> bool {
        runtime.run_until_idle();
        let Some(delay) = runtime.clock().next_deadline() else {
            return false;
        };
        runtime.clock().advance(delay);
        true
    }

    /// Negotiates, trickling candidates, until the offerer is connected and the answerer has
    /// its data channel.
    async fn connect(runtime: &MockRuntime, offerer: &RelayedPeer, answerer: &RelayedPeer) {
        offerer.pc.create_data_channel("probe", None).await.unwrap();
        let offer = offerer.pc.create_offer(None).await.unwrap();
        offerer
            .pc
            .set_local_description(offer.clone())
            .await
            .unwrap();
        answerer.pc.set_remote_description(offer).await.unwrap();
        let answer = answerer.pc.create_answer(None).await.unwrap();
        answerer
            .pc
            .set_local_description(answer.clone())
            .await
            .unwrap();
        offerer.pc.set_remote_description(answer).await.unwrap();
        let deadline = runtime.clock().elapsed() + Duration::from_secs(30);
        while runtime.clock().elapsed() < deadline {
            runtime.run_until_idle();
            let offered = std::mem::take(&mut *offerer.observed.candidates.lock().unwrap());
            for candidate in offered {
                answerer.pc.add_ice_candidate(candidate).await.unwrap();
            }
            let answered = std::mem::take(&mut *answerer.observed.candidates.lock().unwrap());
            for candidate in answered {
                offerer.pc.add_ice_candidate(candidate).await.unwrap();
            }
            runtime.run_until_idle();
            if offerer.observed.saw(RTCPeerConnectionState::Connected)
                && answerer.observed.channel_opened.load(Ordering::SeqCst)
            {
                return;
            }
            assert!(step(runtime), "stalled before connecting");
        }
        panic!(
            "no relayed connection within 30 s of virtual time; offerer {:?}, answerer {:?}",
            offerer.observed.connection.lock().unwrap(),
            answerer.observed.connection.lock().unwrap()
        );
    }

    /// `close()` on a relayed connection sends its SCTP ABORT and DTLS `close_notify` through
    /// the relay before it releases the allocation, so the remote peer's data channel closes
    /// at once instead of the remote waiting out ICE consent, and the allocation is released.
    #[test]
    fn closing_a_relayed_connection_reaches_the_peer_before_the_release() {
        let runtime = Arc::new(MockRuntime::new());
        runtime.clock().advance(Duration::from_secs(3600));
        runtime.block_on(Box::pin(async {
            let turn = MockTurnServer::start(&runtime);
            let offerer = relayed_peer(&runtime, &turn).await;
            let answerer = relayed_peer(&runtime, &turn).await;
            connect(&runtime, &offerer, &answerer).await;
            assert_eq!(turn.allocation_count(), 2);
            let sent_before_close = turn.received.lock().unwrap().len();

            offerer.pc.close().await.unwrap();
            runtime.run_until_idle();

            assert!(
                answerer.observed.channel_closed.load(Ordering::SeqCst),
                "the answerer's data channel is still open after the offerer closed"
            );
            assert_eq!(turn.allocation_count(), 1);
            let offerer_control = turn.releasing_client().expect("a release");
            let after_close: Vec<ControlDatagram> = turn
                .received_from(offerer_control)
                .into_iter()
                .skip(
                    turn.received.lock().unwrap()[..sent_before_close]
                        .iter()
                        .filter(|(from, _)| *from == offerer_control)
                        .count(),
                )
                .collect();
            assert_eq!(
                after_close,
                vec![
                    ControlDatagram::Data,
                    ControlDatagram::Data,
                    ControlDatagram::Refresh(Duration::ZERO),
                ]
            );
        }));
    }
}
