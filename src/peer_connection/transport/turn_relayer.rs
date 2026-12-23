//! TURN relayer for async peer connections.

use super::turn_stream::{
    PendingServer, RelayServerTransport, TurnStreamConnectError, TurnStreamConnectId,
    TurnStreamProtection,
};
use super::{Resolution, ResolutionRequest};
use crate::runtime::Runtime;
use log::{debug, error, trace, warn};
use rtc::crypto::RTCCryptoProvider;
use rtc::ice::url::{SchemeType, Url as IceUrl};
use rtc::peer_connection::configuration::{RTCIceServer, RTCIceTransportPolicy};
use rtc::peer_connection::event::{RTCIceCandidateErrorCause, RTCPeerConnectionIceErrorEvent};
use rtc::peer_connection::state::RTCIceGatheringState;
use rtc::peer_connection::transport::{
    CandidateConfig, CandidateRelayConfig, RTCIceCandidate, RTCIceCandidateInit,
};
use rtc::sansio::Protocol;
use rtc::shared::error::{Error, Result};
use rtc::shared::{FiveTuple, FourTuple, TaggedBytesMut, TransportContext, TransportProtocol};
use rtc::stun::error_code::ErrorCode;
use rtc::stun::message::{
    CLASS_ERROR_RESPONSE, CLASS_INDICATION, CLASS_SUCCESS_RESPONSE, Message as StunMessage,
    TransactionId, is_stun_message,
};
use rtc::turn::client::{
    Client as TurnClient, ClientConfig as TurnClientConfig, Event as TurnEvent,
};
use rtc::turn::proto::chandata::ChannelData;
#[cfg(feature = "turn-tls")]
use rtc::turn::tls::{TurnTlsConfig, TurnTlsServerName};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_PENDING_PACKETS_PER_PEER: usize = 64;

/// How many local preferences each link's relay candidates have to themselves: a link's
/// relays take them one each from the top of its band down, so up to this many stay unique
/// and none ranks with another link's.
const RELAY_PREFERENCE_BAND: u16 = 1000;

/// How a TURN client reaches its server, which ranks its relay candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServerLink {
    /// Over UDP.
    Udp,
    /// Over plain TCP.
    Tcp,
    /// Over TLS on TCP.
    #[cfg(feature = "turn-tls")]
    Tls,
}

impl ServerLink {
    /// Returns the link a TURN stream with `protection` gives its client.
    fn of(protection: &TurnStreamProtection) -> Self {
        match protection {
            TurnStreamProtection::Plain => Self::Tcp,
            #[cfg(feature = "turn-tls")]
            TurnStreamProtection::Tls { .. } => Self::Tls,
        }
    }

    /// The link's place in [`RelayRanks`]: UDP first, then TCP, which adds head-of-line
    /// blocking, then TLS, which adds a handshake as well.
    fn rank(self) -> u16 {
        match self {
            Self::Udp => 0,
            Self::Tcp => 1,
            #[cfg(feature = "turn-tls")]
            Self::Tls => 2,
        }
    }
}

/// Hands out relay candidate priorities. RFC 8445 §5.1.2.1 leaves the local preference to the
/// agent but makes it unique among candidates of one type for a component, so each relay
/// candidate takes its own, the next one down in its link's band: a single UDP relay keeps the
/// 65535 the formula gives, and a relay over TCP or TLS ranks below every one over UDP.
#[derive(Debug, Default)]
struct RelayRanks {
    /// How many relay candidates each link has ranked, by [`ServerLink::rank`].
    taken: [u16; 3],
}

impl RelayRanks {
    /// Returns the priority of `link`'s next relay candidate: type preference 0 for a relayed
    /// candidate, its local preference, and component 1. Past [`RELAY_PREFERENCE_BAND`]
    /// candidates a link's last preference repeats rather than reach the next link's band.
    fn next_priority(&mut self, link: ServerLink) -> u32 {
        let taken = &mut self.taken[usize::from(link.rank())];
        let local_preference = u16::MAX
            - link.rank() * RELAY_PREFERENCE_BAND
            - (*taken).min(RELAY_PREFERENCE_BAND - 1);
        *taken = taken.saturating_add(1);
        (u32::from(local_preference) << 8) + (256 - 1)
    }
}

/// A TCP connection the host has been asked to open, and what to do once it is.
struct PendingTcpConnect {
    url: String,
    username: String,
    password: String,
    link: ServerLink,
}

/// Prints `[REDACTED]` for the password, so that it does not end up in a log.
impl fmt::Debug for PendingTcpConnect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            url,
            username,
            password,
            link,
        } = self;
        let password = if password.is_empty() {
            ""
        } else {
            "[REDACTED]"
        };
        f.debug_struct("PendingTcpConnect")
            .field("url", url)
            .field("username", username)
            .field("password", &password)
            .field("link", link)
            .finish()
    }
}

#[derive(Debug)]
pub(crate) enum RTCTurnRelayEventIn {
    /// A write to the TURN server on this five-tuple failed.
    SocketWriteFailure(FiveTuple),
    /// The stream to the TURN server on this five-tuple has ended.
    StreamClosed(FiveTuple),
}

#[derive(Debug)]
pub(crate) enum RTCTurnRelayEventOut {
    LocalIceCandidate(RTCIceCandidateInit),
    /// Gathering from a TURN server failed; reported at most once per URL per gathering.
    IceCandidateError(RTCPeerConnectionIceErrorEvent),
    TurnGatheringComplete,
    /// Open a stream to a TURN server, secure it as `protection` says, and report it
    /// with [`on_tcp_connected`](RTCTurnRelayer::on_tcp_connected) under `id`.
    ConnectTcp {
        id: TurnStreamConnectId,
        server: SocketAddr,
        protection: TurnStreamProtection,
    },
}

#[derive(Debug)]
struct PendingPermission {
    relay_addr: SocketAddr,
    peer_addr: SocketAddr,
}

/// Where a TURN client's allocation stands. `mapped` is the server-reflexive address the
/// Allocate response reported, if it was read and not withheld.
enum Allocation {
    /// The Allocate request `allocate_tid` is awaiting its answer.
    Pending {
        allocate_tid: TransactionId,
        mapped: Option<SocketAddr>,
    },
    /// The server allocated `relay`, whose candidate has `priority`.
    Ready {
        relay: SocketAddr,
        mapped: Option<SocketAddr>,
        priority: u32,
    },
}

impl Allocation {
    /// Whether the allocation is still waiting on the Allocate transaction `tid`.
    fn is_pending_on(&self, tid: &TransactionId) -> bool {
        matches!(self, Self::Pending { allocate_tid, .. } if allocate_tid == tid)
    }
}

struct ManagedTurnClient {
    client: TurnClient,
    url: String,
    link: ServerLink,
    allocation: Allocation,
}

pub(crate) struct RTCTurnRelayer {
    local_addrs: Vec<SocketAddr>,
    ice_servers: Vec<RTCIceServer>,
    ice_gather_policy: RTCIceTransportPolicy,
    state: RTCIceGatheringState,
    /// Host runtime, used to resolve TURN server hostnames.
    runtime: Arc<dyn Runtime>,
    /// Taken from the peer connection rather than resolved here: the whole connection shares one
    /// provider, and no async-layer code selects crypto on its own.
    crypto_provider: Arc<dyn RTCCryptoProvider>,
    allocation_refresh_interval_cap: Option<Duration>,
    /// The TLS configuration for `turns:` servers; without one they are not gathered.
    #[cfg(feature = "turn-tls")]
    turn_tls: Option<TurnTlsConfig>,
    // RFC 8656 §3.2: TCP and UDP can share both endpoints.
    clients: HashMap<FiveTuple, ManagedTurnClient>,
    /// The priorities given to relay candidates, each unique while this relayer lives.
    relay_ranks: RelayRanks,
    relay_addrs: HashMap<SocketAddr, FiveTuple>,
    pending_permissions: HashMap<rtc::stun::message::TransactionId, PendingPermission>,
    pending_permission_pairs: HashMap<(SocketAddr, SocketAddr), rtc::stun::message::TransactionId>,
    pending_packets: HashMap<(SocketAddr, SocketAddr), VecDeque<TaggedBytesMut>>,
    /// Refresh(LIFETIME=0) requests queued while retiring a TURN client. They must survive a
    /// configuration reset (which clears `wouts`) and go out on the socket that owns the
    /// allocation, so they are kept apart and sent first.
    retirement_wouts: VecDeque<TaggedBytesMut>,
    /// TCP connects the host is working on, by id.
    pending_tcp: HashMap<TurnStreamConnectId, PendingTcpConnect>,
    /// TCP connections whose client is gone, for the host to close.
    released_tcp: Vec<FourTuple>,
    wouts: VecDeque<TaggedBytesMut>,
    routs: VecDeque<TaggedBytesMut>,
    events: VecDeque<RTCTurnRelayEventOut>,
    /// The resolution `begin_gather` handed out and `finish_gather` has yet to finish, with
    /// the TURN URLs it covers, in the same order.
    pending_resolution: Option<(u64, Vec<PendingServer>)>,
    /// The candidate errors the last gathering reported, in order, at most one per URL.
    reported_errors: Vec<RTCPeerConnectionIceErrorEvent>,
    /// The ICE generation (local ufrag) the host last gathered for; see
    /// [`set_ice_generation`](Self::set_ice_generation).
    ice_generation: Option<String>,
    /// The ICE generation `reported_errors` were last reported to the application for.
    errors_generation: Option<String>,
}

impl RTCTurnRelayer {
    pub(crate) fn new(
        local_addrs: Vec<SocketAddr>,
        ice_servers: Vec<RTCIceServer>,
        ice_gather_policy: RTCIceTransportPolicy,
        allocation_refresh_interval_cap: Option<Duration>,
        runtime: Arc<dyn Runtime>,
        crypto_provider: Arc<dyn RTCCryptoProvider>,
    ) -> Self {
        Self {
            local_addrs,
            ice_servers,
            ice_gather_policy,
            state: RTCIceGatheringState::New,
            runtime,
            crypto_provider,
            allocation_refresh_interval_cap,
            #[cfg(feature = "turn-tls")]
            turn_tls: None,
            clients: HashMap::new(),
            relay_ranks: RelayRanks::default(),
            relay_addrs: HashMap::new(),
            pending_permissions: HashMap::new(),
            pending_permission_pairs: HashMap::new(),
            pending_packets: HashMap::new(),
            retirement_wouts: VecDeque::new(),
            pending_tcp: HashMap::new(),
            released_tcp: Vec::new(),
            wouts: VecDeque::new(),
            routs: VecDeque::new(),
            events: VecDeque::new(),
            pending_resolution: None,
            reported_errors: Vec::new(),
            ice_generation: None,
            errors_generation: None,
        }
    }

    /// Sets the TLS configuration used to reach `turns:` servers.
    #[cfg(feature = "turn-tls")]
    pub(crate) fn with_turn_tls(mut self, config: Option<TurnTlsConfig>) -> Self {
        self.turn_tls = config;
        self
    }

    pub(crate) fn state(&self) -> RTCIceGatheringState {
        self.state
    }

    pub(crate) fn update_configuration(
        &mut self,
        ice_servers: Vec<RTCIceServer>,
        ice_gather_policy: RTCIceTransportPolicy,
    ) {
        // RFC 8656 section 5 binds subsequent requests to the allocation's
        // original username. Keep established clients and their keys intact;
        // the updated configuration supplies credentials for future allocations.
        if self.is_credential_only_change(&ice_servers, ice_gather_policy) {
            self.ice_servers = ice_servers;
            return;
        }

        let now = self.runtime.now();
        let keys: Vec<FiveTuple> = self.clients.keys().copied().collect();
        for key in keys {
            self.remove_client(now, key, true);
        }
        self.relay_addrs.clear();
        self.pending_permissions.clear();
        self.pending_permission_pairs.clear();
        self.pending_packets.clear();
        // A connect still in flight answers to an id nobody holds any more, and its
        // stream is dropped when it arrives.
        self.pending_tcp.clear();
        self.wouts.clear();
        self.routs.clear();
        self.events.clear();
        self.pending_resolution = None;
        self.ice_servers = ice_servers;
        self.ice_gather_policy = ice_gather_policy;
        self.state = RTCIceGatheringState::New;
    }

    /// True when `ice_servers` names exactly the same TURN URLs as the running
    /// configuration under the same policy, differing only in credentials.
    ///
    /// URLs are compared after parsing, so formatting differences do not matter. Any change
    /// to the server set, their order, or the transport policy falls through to the full
    /// teardown path — those genuinely need re-gathering, and only the credential-rotation
    /// case can reuse an allocation.
    fn is_credential_only_change(
        &self,
        ice_servers: &[RTCIceServer],
        ice_gather_policy: RTCIceTransportPolicy,
    ) -> bool {
        if ice_gather_policy != self.ice_gather_policy || self.clients.is_empty() {
            return false;
        }

        // Only established allocations can retain their original credentials; a client still
        // mid-Allocate has no allocation to keep. A TCP connect still in flight is one of
        // those too — its client does not exist yet, and would come up on the old password.
        if !self.pending_tcp.is_empty()
            || self
                .clients
                .values()
                .any(|managed| matches!(managed.allocation, Allocation::Pending { .. }))
        {
            return false;
        }

        let urls_of = |servers: &[RTCIceServer]| -> Option<Vec<String>> {
            let mut out = Vec::new();
            for server in servers {
                for url in server.urls().ok()? {
                    out.push(url.to_string());
                }
            }
            Some(out)
        };

        match (urls_of(ice_servers), urls_of(&self.ice_servers)) {
            (Some(new_urls), Some(old_urls)) => !new_urls.is_empty() && new_urls == old_urls,
            _ => false,
        }
    }

    /// The outcome of a [`ConnectTcp`](RTCTurnRelayEventOut::ConnectTcp). Returns the
    /// four-tuple to register as a TURN stream, or `None` when there is nothing to keep.
    pub(crate) fn on_tcp_connected(
        &mut self,
        id: TurnStreamConnectId,
        result: std::result::Result<FourTuple, TurnStreamConnectError>,
    ) -> Result<Option<FourTuple>> {
        let Some(pending) = self.pending_tcp.remove(&id) else {
            // Asked for before a restart or a reconfiguration: not ours any more.
            return Ok(None);
        };
        let four_tuple = match result {
            Ok(four_tuple) => four_tuple,
            Err(err) => {
                warn!(
                    "TCP connection to TURN server {} failed: {}",
                    pending.url, err
                );
                self.fail_server(&pending.url, err.local(), err.cause());
                return Ok(None);
            }
        };
        let key = FiveTuple::new(
            four_tuple.local_addr,
            four_tuple.peer_addr,
            TransportProtocol::TCP,
        );
        if self.clients.contains_key(&key) {
            warn!(
                "TCP connection {:?} to {} collides with an existing TURN client",
                four_tuple, pending.url
            );
            self.fail_server(
                &pending.url,
                Some(four_tuple.local_addr),
                RTCIceCandidateErrorCause::Internal,
            );
            return Ok(None);
        }

        // Everything from here on is a way out of this function, and the pending entry is
        // already gone: an early `?` would leave gathering waiting for a candidate that is
        // never coming. Each failure settles it first.
        let mut config = TurnClientConfig::default()
            .with_stun_serv_addr(four_tuple.peer_addr.to_string())
            .with_turn_serv_addr(four_tuple.peer_addr.to_string())
            .with_local_addr(four_tuple.local_addr)
            // The connection is TCP; rtc-turn still asks for a UDP relay (RFC 8656 §7.1).
            .with_transport_protocol(TransportProtocol::TCP)
            .with_username(pending.username)
            .with_password(pending.password)
            .with_realm(String::new())
            .with_software(String::new())
            .with_rto_in_ms(0);
        config.allocation_refresh_interval_cap = self.allocation_refresh_interval_cap;
        let mut client = match TurnClient::new(config, Arc::clone(&self.crypto_provider)) {
            Ok(client) => client,
            Err(err) => {
                warn!(
                    "TURN client for the connection to {} could not be built: {}",
                    pending.url, err
                );
                self.fail_server(
                    &pending.url,
                    Some(four_tuple.local_addr),
                    RTCIceCandidateErrorCause::Internal,
                );
                return Err(err);
            }
        };
        let allocate_tid = match client.allocate(self.runtime.now()) {
            Ok(allocate_tid) => allocate_tid,
            Err(err) => {
                warn!(
                    "TURN allocation over TCP to {} could not be started: {}",
                    pending.url, err
                );
                self.fail_server(
                    &pending.url,
                    Some(four_tuple.local_addr),
                    RTCIceCandidateErrorCause::Internal,
                );
                return Err(err);
            }
        };
        debug!(
            "TURN allocation started over TCP from {} to {} via {}",
            four_tuple.local_addr, four_tuple.peer_addr, pending.url
        );
        self.clients.insert(
            key,
            ManagedTurnClient {
                client,
                url: pending.url,
                link: pending.link,
                allocation: Allocation::Pending {
                    allocate_tid,
                    mapped: None,
                },
            },
        );
        Ok(Some(four_tuple))
    }

    /// TCP connections whose client this relayer has let go of, for the host to close.
    ///
    /// A connection that still carries a queued Refresh(LIFETIME=0) is held back until that
    /// release has been written: the host stops writing to a connection the moment it is
    /// handed over, so closing it first would leave the allocation on the server until its
    /// lifetime runs out.
    pub(crate) fn take_released_tcp_streams(&mut self) -> Vec<FourTuple> {
        let retiring: HashSet<FourTuple> = self
            .retirement_wouts
            .iter()
            .filter(|msg| msg.transport.transport_protocol == TransportProtocol::TCP)
            .map(|msg| FourTuple::from(&msg.transport))
            .collect();
        let (held, ready): (Vec<_>, Vec<_>) = std::mem::take(&mut self.released_tcp)
            .into_iter()
            .partition(|four_tuple| retiring.contains(four_tuple));
        self.released_tcp = held;
        ready
    }

    pub(crate) fn is_turn_message(&self, msg: &TaggedBytesMut) -> bool {
        self.matching_client_key(msg).is_some()
    }

    /// Whether any TURN client exists, established or still allocating.
    pub(crate) fn has_clients(&self) -> bool {
        !self.clients.is_empty()
    }

    pub(crate) fn contains_local_addr(&self, local_addr: SocketAddr) -> bool {
        self.relay_addrs.contains_key(&local_addr)
    }

    /// Returns how to reach the server `url` names, or (logged) why this relayer cannot.
    fn relay_server_transport(
        &self,
        url: &IceUrl,
    ) -> std::result::Result<RelayServerTransport, RTCIceCandidateErrorCause> {
        if url.is_secure() {
            return self.secure_relay_server_transport(url);
        }
        match url.proto.to_string().as_str() {
            "udp" => Ok(RelayServerTransport::Udp),
            "tcp" => Ok(RelayServerTransport::Tcp(TurnStreamProtection::Plain)),
            other => {
                warn!(
                    "Skipping TURN url {} with unsupported transport {}",
                    url, other
                );
                Err(RTCIceCandidateErrorCause::UnsupportedServerUrl)
            }
        }
    }

    /// Returns `UnsupportedServerUrl` (logged): this build has no TURN over TLS.
    #[cfg(not(feature = "turn-tls"))]
    fn secure_relay_server_transport(
        &self,
        url: &IceUrl,
    ) -> std::result::Result<RelayServerTransport, RTCIceCandidateErrorCause> {
        warn!("Skipping unsupported secure TURN url {}", url);
        Err(RTCIceCandidateErrorCause::UnsupportedServerUrl)
    }

    /// Returns a TLS transport verified against the URL's host under this relayer's TLS
    /// configuration, or (logged) `TlsNotConfigured`
    /// when no TLS configuration was given and `UnsupportedServerUrl` when the URL is not over
    /// TCP or the host is not a valid server name.
    #[cfg(feature = "turn-tls")]
    fn secure_relay_server_transport(
        &self,
        url: &IceUrl,
    ) -> std::result::Result<RelayServerTransport, RTCIceCandidateErrorCause> {
        if url.proto.to_string() != "tcp" {
            warn!("Skipping secure TURN url {} not over TCP", url);
            return Err(RTCIceCandidateErrorCause::UnsupportedServerUrl);
        }
        let Some(config) = self.turn_tls.clone() else {
            warn!("Skipping secure TURN url {}: no TLS configuration", url);
            return Err(RTCIceCandidateErrorCause::TlsNotConfigured);
        };
        match TurnTlsServerName::parse(&url.host) {
            Ok(server_name) => Ok(RelayServerTransport::Tcp(TurnStreamProtection::Tls {
                server_name,
                config,
            })),
            Err(err) => {
                warn!("Skipping secure TURN url {}: {}", url, err);
                Err(RTCIceCandidateErrorCause::UnsupportedServerUrl)
            }
        }
    }

    /// Tells the relayer which ICE generation, named by the local ufrag, the next
    /// [`begin_gather`](Self::begin_gather) gathers for. A gathering replayed from `Complete`
    /// reports the last gathering's candidate errors again only for a generation that has not
    /// heard them: an ICE restart, not a renegotiation.
    pub(crate) fn set_ice_generation(&mut self, ufrag: Option<String>) {
        self.ice_generation = ufrag;
    }

    /// Start gathering and return the TURN servers that must be resolved before any
    /// allocation can start, if there are any.
    ///
    /// Performs no I/O. The caller resolves the request (off the driver loop) and hands the
    /// outcomes to [`finish_gather`](Self::finish_gather); until then the relayer stays in
    /// `Gathering`. URLs that cannot be gathered report their candidate errors before the
    /// relayer enters `Gathering`.
    pub(crate) fn begin_gather(&mut self) -> Result<Option<ResolutionRequest>> {
        if self.state == RTCIceGatheringState::Gathering {
            return Ok(None);
        }

        if self.state == RTCIceGatheringState::Complete {
            // W3C fires a candidate error "only once per server URL while in the
            // RTCIceGatheringState of gathering". A renegotiation gathers nothing, so the
            // application already has these; an ICE restart starts a new gathering, which
            // would fail the same way, so its generation hears them once more.
            if self.errors_generation != self.ice_generation {
                self.events.extend(
                    self.reported_errors
                        .iter()
                        .cloned()
                        .map(RTCTurnRelayEventOut::IceCandidateError),
                );
                self.errors_generation = self.ice_generation.clone();
            }
            self.emit_existing_candidates()?;
            self.events
                .push_back(RTCTurnRelayEventOut::TurnGatheringComplete);
            return Ok(None);
        }

        self.pending_resolution = None;
        self.reported_errors.clear();
        self.errors_generation = self.ice_generation.clone();

        // Parse and filter every TURN URL before resolving anything, so the lookups run
        // concurrently: one slow or hung resolver bounds the phase by DNS_RESOLUTION_TIMEOUT
        // once instead of stalling it per server. A server entry whose URLs do not validate
        // (e.g. a `turn:` URL without credentials) skips that entry — it must not abort
        // gathering for the remaining servers.
        let mut servers: Vec<PendingServer> = vec![];
        let mut unusable: Vec<(String, RTCIceCandidateErrorCause)> = vec![];
        for ice_server in &self.ice_servers {
            let urls = match ice_server.urls() {
                Ok(urls) => urls,
                Err(err) => {
                    warn!(
                        "Skipping ICE server with invalid urls {:?}: {}",
                        ice_server.urls, err
                    );
                    unusable.extend(
                        Self::turn_urls_of_invalid_server(ice_server)
                            .map(|url| (url, RTCIceCandidateErrorCause::UnsupportedServerUrl)),
                    );
                    continue;
                }
            };

            for url in urls {
                if !matches!(url.scheme, SchemeType::Turn | SchemeType::Turns) {
                    continue;
                }

                let transport = match self.relay_server_transport(&url) {
                    Ok(transport) => transport,
                    Err(cause) => {
                        unusable.push((url.to_string(), cause));
                        continue;
                    }
                };

                let server_addr = format!("{}:{}", url.host, url.port);
                servers.push(PendingServer {
                    url,
                    address: server_addr,
                    transport,
                });
            }
        }

        for (url, cause) in unusable {
            self.fail_server(&url, None, cause);
        }
        self.state = RTCIceGatheringState::Gathering;

        if servers.is_empty() {
            self.maybe_emit_gathering_complete();
            return Ok(None);
        }
        let request = ResolutionRequest::new(
            servers
                .iter()
                .map(|server| server.address.clone())
                .collect(),
        );
        self.pending_resolution = Some((request.id, servers));
        Ok(Some(request))
    }

    /// The URLs of `server`, whose URLs did not validate, whose scheme is `turn` or `turns`,
    /// compared case-insensitively as the URL parser does.
    fn turn_urls_of_invalid_server(server: &RTCIceServer) -> impl Iterator<Item = String> + '_ {
        server
            .urls
            .iter()
            .filter(|raw| {
                raw.split_once(':').is_some_and(|(scheme, _)| {
                    matches!(
                        SchemeType::from(scheme.to_ascii_lowercase().as_str()),
                        SchemeType::Turn | SchemeType::Turns
                    )
                })
            })
            .cloned()
    }

    /// Finish gathering with the outcomes of the request `begin_gather` returned, in its order:
    /// start an allocation from every local address to each server that resolved. Outcomes for
    /// any other request — one made before a reset — are ignored.
    ///
    /// The request stays pending until every server in it has started or failed, so gathering
    /// cannot complete partway through.
    pub(crate) fn finish_gather(&mut self, id: u64, resolutions: Vec<Resolution>) -> Result<()> {
        let servers = match self.pending_resolution.as_mut() {
            Some((pending_id, servers)) if *pending_id == id => std::mem::take(servers),
            _ => {
                debug!("Ignoring a stale TURN server resolution");
                return Ok(());
            }
        };

        for (
            PendingServer {
                url,
                address: turn_server_addr,
                transport,
            },
            resolution,
        ) in servers.into_iter().zip(resolutions)
        {
            let url_text = url.to_string();
            let resolved_addrs = match resolution {
                Resolution::Resolved(addrs) => addrs,
                Resolution::Failed(err) => {
                    error!(
                        "Failed to resolve TURN server {}: {}",
                        turn_server_addr, err
                    );
                    self.fail_server(&url_text, None, RTCIceCandidateErrorCause::ResolveFailed);
                    continue;
                }
                Resolution::TimedOut => {
                    warn!(
                        "Timed out resolving TURN server {} after {:?}",
                        turn_server_addr,
                        super::DNS_RESOLUTION_TIMEOUT
                    );
                    self.fail_server(&url_text, None, RTCIceCandidateErrorCause::ResolveTimedOut);
                    continue;
                }
            };

            if let RelayServerTransport::Tcp(protection) = &transport {
                // One connection per server and address family: its source address is
                // the kernel's choice and has nothing to do with the UDP sockets. They
                // still say which families this host has, so dial those — unless there
                // are none, as on a peer built with `with_tcp_addrs` alone, and then
                // the server's own addresses are the only word on what to try.
                let mut families: Vec<bool> = if self.local_addrs.is_empty() {
                    resolved_addrs.iter().map(SocketAddr::is_ipv4).collect()
                } else {
                    self.local_addrs.iter().map(SocketAddr::is_ipv4).collect()
                };
                families.sort_unstable();
                families.dedup();
                let mut connecting = false;
                for is_ipv4 in families {
                    let Some(server) = resolved_addrs
                        .iter()
                        .copied()
                        .find(|addr| addr.is_ipv4() == is_ipv4)
                    else {
                        continue;
                    };
                    let id = TurnStreamConnectId::next();
                    self.pending_tcp.insert(
                        id,
                        PendingTcpConnect {
                            url: url_text.clone(),
                            username: url.username.clone(),
                            password: url.password.clone(),
                            link: ServerLink::of(protection),
                        },
                    );
                    self.events.push_back(RTCTurnRelayEventOut::ConnectTcp {
                        id,
                        server,
                        protection: protection.clone(),
                    });
                    connecting = true;
                }
                if !connecting {
                    warn!(
                        "TURN server {} has no address in a family this peer can reach",
                        turn_server_addr
                    );
                    self.fail_server(&url_text, None, RTCIceCandidateErrorCause::ResolveFailed);
                }
                continue;
            }

            if self.local_addrs.is_empty() {
                warn!(
                    "Skipping TURN url {}: it is reached over UDP and this peer has no UDP socket",
                    url
                );
                self.fail_server(
                    &url_text,
                    None,
                    RTCIceCandidateErrorCause::UnsupportedServerUrl,
                );
                continue;
            }
            if !self.local_addrs.iter().any(|local_addr| {
                resolved_addrs
                    .iter()
                    .any(|addr| addr.is_ipv4() == local_addr.is_ipv4())
            }) {
                warn!(
                    "TURN server {} has no address in a family of this peer's UDP sockets",
                    turn_server_addr
                );
                self.fail_server(&url_text, None, RTCIceCandidateErrorCause::ResolveFailed);
                continue;
            }

            for local_addr in self.local_addrs.clone() {
                let Some(peer_addr) = resolved_addrs
                    .iter()
                    .copied()
                    .find(|addr| addr.is_ipv4() == local_addr.is_ipv4())
                else {
                    debug!(
                        "TURN server {} has no address matching {}'s family, skipping",
                        turn_server_addr, local_addr
                    );
                    continue;
                };

                let key = FiveTuple::new(local_addr, peer_addr, TransportProtocol::UDP);
                if self.clients.contains_key(&key) {
                    continue;
                }

                let mut config = TurnClientConfig::default()
                    .with_stun_serv_addr(peer_addr.to_string())
                    .with_turn_serv_addr(peer_addr.to_string())
                    .with_local_addr(local_addr)
                    .with_transport_protocol(TransportProtocol::UDP)
                    .with_username(url.username.clone())
                    .with_password(url.password.clone())
                    .with_realm(String::new())
                    .with_software(String::new())
                    .with_rto_in_ms(0);
                config.allocation_refresh_interval_cap = self.allocation_refresh_interval_cap;
                let client = TurnClient::new(config, Arc::clone(&self.crypto_provider)).and_then(
                    |mut client| {
                        let allocate_tid = client.allocate(self.runtime.now())?;
                        Ok((client, allocate_tid))
                    },
                );
                let (client, allocate_tid) = match client {
                    Ok(started) => started,
                    Err(err) => {
                        warn!(
                            "TURN allocation from {} to {} via {} could not be started: {}",
                            local_addr, peer_addr, url, err
                        );
                        self.fail_server(
                            &url_text,
                            Some(local_addr),
                            RTCIceCandidateErrorCause::Internal,
                        );
                        continue;
                    }
                };
                debug!(
                    "TURN allocation started from {} to {} via {}",
                    local_addr, peer_addr, url
                );

                self.clients.insert(
                    key,
                    ManagedTurnClient {
                        client,
                        url: url_text.clone(),
                        link: ServerLink::Udp,
                        allocation: Allocation::Pending {
                            allocate_tid,
                            mapped: None,
                        },
                    },
                );
            }
        }

        self.pending_resolution = None;
        self.maybe_emit_gathering_complete();
        Ok(())
    }

    /// Run a whole gather, resolving inline. For tests, which drive a relayer on its own.
    #[cfg(test)]
    pub(crate) async fn gather(&mut self) -> Result<()> {
        if let Some(request) = self.begin_gather()? {
            let resolutions =
                super::resolve_ice_servers(&self.runtime, &request.server_addrs).await;
            self.finish_gather(request.id, resolutions)?;
        }
        Ok(())
    }

    /// Reports that gathering from the server `url` failed, reached from `local` if a socket
    /// was involved, then completes gathering if nothing else is under way. Each URL reports
    /// at most one candidate error per gathering; a gathering that replays from `Complete` for
    /// a new ICE generation replays the errors recorded here.
    fn fail_server(
        &mut self,
        url: &str,
        local: Option<SocketAddr>,
        cause: RTCIceCandidateErrorCause,
    ) {
        self.fail_server_with_text(url, local, cause, None);
    }

    /// [`fail_server`](Self::fail_server), with the server's reason phrase as the error text
    /// when it gave one: W3C's `errorText` is "the STUN reason text returned by the STUN or
    /// TURN server", and [`cause`](RTCPeerConnectionIceErrorEvent::cause) still reads a
    /// rejection from its STUN code whatever the text.
    fn fail_server_with_text(
        &mut self,
        url: &str,
        local: Option<SocketAddr>,
        cause: RTCIceCandidateErrorCause,
        server_text: Option<String>,
    ) {
        if !self.reported_errors.iter().any(|error| error.url == url) {
            let mut error = RTCPeerConnectionIceErrorEvent::new(url.to_owned(), local, cause);
            if let Some(text) = server_text.filter(|text| !text.is_empty()) {
                error.error_text = text;
            }
            self.reported_errors.push(error.clone());
            self.events
                .push_back(RTCTurnRelayEventOut::IceCandidateError(error));
        }
        self.maybe_emit_gathering_complete();
    }

    fn emit_existing_candidates(&mut self) -> Result<()> {
        for managed_client in self.clients.values() {
            if let Allocation::Ready {
                relay,
                mapped,
                priority,
            } = managed_client.allocation
            {
                self.events
                    .push_back(RTCTurnRelayEventOut::LocalIceCandidate(
                        Self::build_local_candidate(relay, mapped, &managed_client.url, priority)?,
                    ));
            }
        }

        Ok(())
    }

    fn build_local_candidate(
        relay_addr: SocketAddr,
        mapped_addr: Option<SocketAddr>,
        url: &str,
        priority: u32,
    ) -> Result<RTCIceCandidateInit> {
        // RFC 8839 §5.1: a relay's related address is the TURN mapping.
        // Withhold it using the family-specific placeholder when private or unavailable.
        let related = mapped_addr.unwrap_or_else(|| {
            if relay_addr.is_ipv4() {
                SocketAddr::from(([0; 4], 9))
            } else {
                SocketAddr::from(([0; 8], 9))
            }
        });
        let candidate = CandidateRelayConfig::default()
            .with_base_config(
                CandidateConfig::default()
                    .with_network("udp".to_owned())
                    .with_address(relay_addr.ip().to_string())
                    .with_port(relay_addr.port())
                    .with_component(1)
                    .with_priority(priority),
            )
            .with_rel_addr(related.ip().to_string())
            .with_rel_port(related.port())
            .with_url(url.to_owned())
            .new_candidate_relay()?;

        let mut candidate_init = RTCIceCandidate::from(&candidate).to_json()?;
        candidate_init.url = Some(url.to_owned());
        Ok(candidate_init)
    }

    /// Completes gathering once no resolution, connection or allocation is under way.
    fn maybe_emit_gathering_complete(&mut self) {
        if self.state == RTCIceGatheringState::Gathering
            && self.pending_resolution.is_none()
            && self.pending_tcp.is_empty()
            && self
                .clients
                .values()
                .all(|client| matches!(client.allocation, Allocation::Ready { .. }))
        {
            self.state = RTCIceGatheringState::Complete;
            self.events
                .push_back(RTCTurnRelayEventOut::TurnGatheringComplete);
        }
    }

    /// Which TURN client, if any, this inbound packet belongs to.
    ///
    /// These sockets are shared with [`RTCStunGatherer`](super::stun_gatherer::RTCStunGatherer),
    /// and when the configuration points `stun:` and `turn:` URLs at one `host:port` — the standard
    /// single-listener coturn deployment — the four-tuple is *identical* for both users. So the
    /// message is inspected before the four-tuple is trusted, because in that deployment an address
    /// match cannot say whose the packet is: a response is matched by transaction id, and only the
    /// framings that carry none fall back to addresses. See [webrtc#890].
    ///
    /// [webrtc#890]: https://github.com/webrtc-rs/webrtc/issues/890
    fn matching_client_key(&self, msg: &TaggedBytesMut) -> Option<FiveTuple> {
        // ChannelData is not STUN-framed and carries no transaction id, so addresses are all there
        // is — and they suffice, because the gatherer neither sends nor receives it.
        if ChannelData::is_channel_data(&msg.message) {
            return self.match_by_local_addr(msg);
        }

        if !is_stun_message(&msg.message) {
            return None;
        }

        let mut stun_message = StunMessage::new();
        stun_message.raw = msg.message.to_vec();
        if stun_message.decode().is_err() {
            return None;
        }

        match stun_message.typ.class {
            // Data and Send indications are not transaction-matched, so they route by address for
            // the same reason ChannelData does.
            CLASS_INDICATION => self.match_by_local_addr(msg),

            // RFC 5389 section 7.3.3: a response belongs to whoever sent the request, identified by
            // transaction id and by nothing else. Every TURN request registers one, so a response
            // no client is waiting on is not ours — most often a Binding response for the gatherer,
            // arriving from the address we share with it.
            CLASS_SUCCESS_RESPONSE | CLASS_ERROR_RESPONSE => self.match_by_transaction(
                &stun_message.transaction_id,
                FiveTuple::from(&msg.transport),
            ),

            // An inbound request on these sockets is an ICE connectivity check, which belongs to
            // neither this relayer nor the gatherer.
            _ => None,
        }
    }

    /// The client waiting on `transaction_id`.
    ///
    /// For UDP, search clients on the same transport because a multi-homed
    /// server may answer from an address other than the one we sent to — the case
    /// [`match_same_local_client`](Self::match_same_local_client) exists for. A transaction id
    /// identifies the client outright, so that heuristic is not needed here.
    fn match_by_transaction(
        &self,
        transaction_id: &TransactionId,
        source: FiveTuple,
    ) -> Option<FiveTuple> {
        if source.transport_protocol == TransportProtocol::TCP {
            return self
                .clients
                .get(&source)
                .filter(|managed| managed.client.has_transaction(transaction_id))
                .map(|_| source);
        }
        self.clients.iter().find_map(|(key, managed)| {
            (key.transport_protocol == source.transport_protocol
                && managed.client.has_transaction(transaction_id))
            .then_some(*key)
        })
    }

    /// The client on this packet's local socket, disambiguated by peer address.
    ///
    /// For the framings that carry no transaction id. Prefers an exact five-tuple, then falls back
    /// to clients sharing the local socket.
    fn match_by_local_addr(&self, msg: &TaggedBytesMut) -> Option<FiveTuple> {
        // A datagram never belongs to a stream's client, nor the other way round, even when
        // a TCP source port happens to equal a UDP socket's.
        let transport = msg.transport.transport_protocol;
        let exact = FiveTuple::from(&msg.transport);
        if self.clients.contains_key(&exact) {
            return Some(exact);
        }
        // A TCP stream is bound to one server. Only UDP can share a local socket.
        if transport != TransportProtocol::UDP {
            return None;
        }
        let same_local: Vec<FiveTuple> = self
            .clients
            .keys()
            .filter(|key| key.transport_protocol == transport && key.local_addr == exact.local_addr)
            .copied()
            .collect();

        Self::match_same_local_client(&same_local, msg.transport.peer_addr)
    }

    fn match_same_local_client(
        candidates: &[FiveTuple],
        peer_addr: SocketAddr,
    ) -> Option<FiveTuple> {
        if candidates.len() == 1 {
            return Some(candidates[0]);
        }

        if let Some(exact) = candidates
            .iter()
            .copied()
            .find(|key| key.peer_addr == peer_addr)
        {
            return Some(exact);
        }

        let mut matching_port = candidates
            .iter()
            .copied()
            .filter(|key| key.peer_addr.port() == peer_addr.port());
        let first = matching_port.next()?;
        if matching_port.next().is_none() {
            Some(first)
        } else {
            None
        }
    }

    /// Drops a TURN client. With `release_allocation`, a live allocation is released first
    /// (RFC 8656 §7: a Refresh with LIFETIME 0) instead of being left on the server until its
    /// lifetime expires.
    fn remove_client(&mut self, now: Instant, key: FiveTuple, release_allocation: bool) {
        if let Some(mut managed_client) = self.clients.remove(&key) {
            // `Client::close` only clears transaction state; the release is `Relay::close`,
            // which queues an authenticated Refresh(LIFETIME=0). Clear the old transactions
            // first, then create and drain the release so the driver sends it on the socket
            // that owns the allocation.
            let _ = managed_client.client.close(now);
            if let Allocation::Ready {
                relay: relay_addr, ..
            } = managed_client.allocation
            {
                if release_allocation {
                    if let Ok(mut relay) = managed_client.client.relay(relay_addr) {
                        let _ = relay.close(now);
                    }
                    while let Some(msg) = managed_client.client.poll_write() {
                        self.retirement_wouts.push_back(msg);
                    }
                }
                self.relay_addrs.remove(&relay_addr);
                self.pending_packets
                    .retain(|(addr, _), _| *addr != relay_addr);
                self.pending_permissions
                    .retain(|_, pending| pending.relay_addr != relay_addr);
                self.pending_permission_pairs
                    .retain(|(addr, _), _| *addr != relay_addr);
            }
            if key.transport_protocol == TransportProtocol::TCP {
                self.released_tcp
                    .push(FourTuple::new(key.local_addr, key.peer_addr));
            }
        }
    }

    fn buffer_packet(
        &mut self,
        relay_addr: SocketAddr,
        peer_addr: SocketAddr,
        packet: TaggedBytesMut,
    ) {
        let queue = self
            .pending_packets
            .entry((relay_addr, peer_addr))
            .or_default();
        if queue.len() >= MAX_PENDING_PACKETS_PER_PEER {
            let _ = queue.pop_front();
        }
        queue.push_back(packet);
    }

    fn flush_pending_packets(&mut self, relay_addr: SocketAddr, peer_addr: SocketAddr) {
        let Some(key) = self.relay_addrs.get(&relay_addr).copied() else {
            return;
        };
        let Some(mut packets) = self.pending_packets.remove(&(relay_addr, peer_addr)) else {
            return;
        };
        let Some(managed_client) = self.clients.get_mut(&key) else {
            return;
        };

        while let Some(packet) = packets.pop_front() {
            match managed_client
                .client
                .relay(relay_addr)
                .and_then(|mut relay| relay.send_to(packet.now, &packet.message, peer_addr))
            {
                Ok(()) => {}
                Err(Error::ErrNoPermission) => {
                    self.pending_packets
                        .entry((relay_addr, peer_addr))
                        .or_default()
                        .push_front(packet);
                    break;
                }
                Err(err) => {
                    error!(
                        "Failed to flush buffered relay packet to {} via {}: {}",
                        peer_addr, relay_addr, err
                    );
                }
            }
        }
    }
}

/// The candidate-error cause for losing a TURN server's socket before its allocation is ready:
/// a closed stream, or a failed write on a stream, is `ConnectionClosed`; a failed UDP write is
/// `ConnectFailed`.
fn lost_server_cause(evt: &RTCTurnRelayEventIn) -> RTCIceCandidateErrorCause {
    match evt {
        RTCTurnRelayEventIn::SocketWriteFailure(key)
            if key.transport_protocol == TransportProtocol::UDP =>
        {
            RTCIceCandidateErrorCause::ConnectFailed
        }
        RTCTurnRelayEventIn::SocketWriteFailure(_) | RTCTurnRelayEventIn::StreamClosed(_) => {
            RTCIceCandidateErrorCause::ConnectionClosed
        }
    }
}

/// The transaction an Allocate success or error response in `raw` answers, if it is one.
fn allocate_answer_tid(raw: &[u8]) -> Option<TransactionId> {
    use rtc::stun::message::METHOD_ALLOCATE;

    let mut response = StunMessage::new();
    response.raw = raw.to_vec();
    response.decode().ok()?;
    (response.typ.method == METHOD_ALLOCATE
        && (response.typ.class == CLASS_SUCCESS_RESPONSE
            || response.typ.class == CLASS_ERROR_RESPONSE))
        .then_some(response.transaction_id)
}

// rtc-turn's AllocateResponse event carries only the relayed address. Read the
// mapping from the same response, excluding unsigned attributes (RFC 8489 §14.5).
fn allocate_mapping(raw: &[u8]) -> Option<(TransactionId, SocketAddr)> {
    use rtc::stun::attributes::ATTR_MESSAGE_INTEGRITY;
    use rtc::stun::message::{Getter, METHOD_ALLOCATE};
    use rtc::stun::xoraddr::XorMappedAddress;

    let mut response = StunMessage::new();
    response.raw = raw.to_vec();
    response.decode().ok()?;
    if response.typ.method != METHOD_ALLOCATE || response.typ.class != CLASS_SUCCESS_RESPONSE {
        return None;
    }
    let integrity = response
        .attributes
        .0
        .iter()
        .position(|a| a.typ == ATTR_MESSAGE_INTEGRITY)?;
    response.attributes.0.truncate(integrity);
    let mut mapped = XorMappedAddress::default();
    mapped.get_from(&response).ok()?;
    Some((
        response.transaction_id,
        SocketAddr::new(mapped.ip, mapped.port),
    ))
}

impl Protocol<TaggedBytesMut, TaggedBytesMut, RTCTurnRelayEventIn> for RTCTurnRelayer {
    type Rout = TaggedBytesMut;
    type Wout = TaggedBytesMut;
    type Eout = RTCTurnRelayEventOut;
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedBytesMut) -> Result<()> {
        if let Some(client_key) = self.matching_client_key(&msg)
            && let Some(managed_client) = self.clients.get_mut(&client_key)
        {
            let mapping = if self.ice_gather_policy == RTCIceTransportPolicy::All
                && matches!(managed_client.allocation, Allocation::Pending { .. })
            {
                allocate_mapping(&msg.message)
            } else {
                None
            };
            let answered = matches!(managed_client.allocation, Allocation::Pending { .. })
                .then(|| allocate_answer_tid(&msg.message))
                .flatten();
            if let Err(err) = managed_client.client.handle_read(msg) {
                if let Some(tid) = answered
                    && !managed_client.client.has_transaction(&tid)
                {
                    let url = managed_client.url.clone();
                    warn!(
                        "TURN client from {} to {} could not read its Allocate answer: {}",
                        client_key.local_addr, client_key.peer_addr, err
                    );
                    self.remove_client(self.runtime.now(), client_key, false);
                    self.fail_server(
                        &url,
                        Some(client_key.local_addr),
                        RTCIceCandidateErrorCause::Internal,
                    );
                }
                return Err(err);
            }
            // rtc-turn silently ignores invalid signatures and keeps the transaction
            // pending. Only retain a mapping when the matched transaction was consumed.
            if let Some((tid, addr)) = mapping
                && let Allocation::Pending {
                    allocate_tid,
                    mapped,
                } = &mut managed_client.allocation
                // Only the authenticated retry has an integrity key.
                && tid != *allocate_tid
                && !managed_client.client.has_transaction(&tid)
            {
                *mapped = Some(addr);
            }
        }
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.routs.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedBytesMut) -> Result<()> {
        let relay_addr = msg.transport.local_addr;
        let peer_addr = msg.transport.peer_addr;

        let Some(key) = self.relay_addrs.get(&relay_addr).copied() else {
            return Err(Error::Other(format!(
                "unknown relay local address {} for outbound packet",
                relay_addr
            )));
        };
        let Some(managed_client) = self.clients.get_mut(&key) else {
            return Err(Error::Other(format!(
                "missing TURN client for relay local address {}",
                relay_addr
            )));
        };

        match managed_client
            .client
            .relay(relay_addr)
            .and_then(|mut relay| relay.send_to(msg.now, &msg.message, peer_addr))
        {
            Ok(()) => Ok(()),
            Err(Error::ErrNoPermission) => {
                if !self
                    .pending_permission_pairs
                    .contains_key(&(relay_addr, peer_addr))
                    && let Some(tid) = managed_client
                        .client
                        .relay(relay_addr)?
                        .create_permission(msg.now, peer_addr)?
                {
                    self.pending_permissions.insert(
                        tid,
                        PendingPermission {
                            relay_addr,
                            peer_addr,
                        },
                    );
                    self.pending_permission_pairs
                        .insert((relay_addr, peer_addr), tid);
                }

                self.buffer_packet(relay_addr, peer_addr, msg);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        if let Some(msg) = self.retirement_wouts.pop_front() {
            return Some(msg);
        }
        for managed_client in self.clients.values_mut() {
            while let Some(msg) = managed_client.client.poll_write() {
                self.wouts.push_back(msg);
            }
        }
        self.wouts.pop_front()
    }

    fn handle_event(&mut self, evt: RTCTurnRelayEventIn) -> Result<()> {
        match &evt {
            &RTCTurnRelayEventIn::SocketWriteFailure(key)
            | &RTCTurnRelayEventIn::StreamClosed(key) => {
                let lost_url = self
                    .clients
                    .get(&key)
                    .filter(|client| matches!(client.allocation, Allocation::Pending { .. }))
                    .map(|client| client.url.clone());
                // The socket is already unusable, so a Refresh(0) could not be delivered; the
                // server reclaims this allocation when its lifetime expires.
                self.remove_client(self.runtime.now(), key, false);
                match lost_url {
                    Some(url) => {
                        self.fail_server(&url, Some(key.local_addr), lost_server_cause(&evt))
                    }
                    None => self.maybe_emit_gathering_complete(),
                }
            }
        }
        Ok(())
    }

    fn poll_event(&mut self) -> Option<Self::Eout> {
        let keys: Vec<FiveTuple> = self.clients.keys().copied().collect();
        for key in keys {
            let mut allocation_outcome = None;
            let mut local_candidate = None;
            let mut pending_flush: Vec<(SocketAddr, SocketAddr)> = vec![];
            let mut pending_drop: Vec<(SocketAddr, SocketAddr)> = vec![];
            let mut read_msgs: Vec<TaggedBytesMut> = vec![];

            if let Some(managed_client) = self.clients.get_mut(&key) {
                while let Some(event) = managed_client.client.poll_event() {
                    match event {
                        TurnEvent::AllocateResponse(tid, relay_addr)
                            if managed_client.allocation.is_pending_on(&tid) =>
                        {
                            let (Allocation::Pending { mapped, .. }
                            | Allocation::Ready { mapped, .. }) = managed_client.allocation;
                            // A new relay address is a new candidate, so it ranks anew.
                            let priority = self.relay_ranks.next_priority(managed_client.link);
                            managed_client.allocation = Allocation::Ready {
                                relay: relay_addr,
                                mapped,
                                priority,
                            };
                            self.relay_addrs.insert(relay_addr, key);
                            local_candidate = Some(Self::build_local_candidate(
                                relay_addr,
                                mapped,
                                &managed_client.url,
                                priority,
                            ));
                        }
                        TurnEvent::AllocateError(tid, err)
                            if managed_client.allocation.is_pending_on(&tid) =>
                        {
                            error!(
                                "TURN allocation failed from {} to {}: {}",
                                key.local_addr, key.peer_addr, err
                            );
                            allocation_outcome = Some(match err {
                                Error::ErrTurnAllocateRejected { code, reason } => (
                                    RTCIceCandidateErrorCause::AllocationRejected(ErrorCode::new(
                                        code,
                                    )),
                                    Some(reason),
                                ),
                                _ => (RTCIceCandidateErrorCause::Internal, None),
                            });
                        }
                        TurnEvent::CreatePermissionResponse(tid, peer_addr) => {
                            if let Some(pending) = self.pending_permissions.remove(&tid) {
                                self.pending_permission_pairs
                                    .remove(&(pending.relay_addr, pending.peer_addr));
                                pending_flush.push((pending.relay_addr, peer_addr));
                            }
                        }
                        TurnEvent::CreatePermissionError(tid, err) => {
                            error!("TURN permission request failed: {}", err);
                            if let Some(pending) = self.pending_permissions.remove(&tid) {
                                self.pending_permission_pairs
                                    .remove(&(pending.relay_addr, pending.peer_addr));
                                pending_drop.push((pending.relay_addr, pending.peer_addr));
                            }
                        }
                        TurnEvent::DataIndicationOrChannelData(_, peer_addr, data) => {
                            if let Allocation::Ready {
                                relay: relay_addr, ..
                            } = managed_client.allocation
                            {
                                read_msgs.push(TaggedBytesMut::new(
                                    self.runtime.now(),
                                    TransportContext::new(
                                        relay_addr,
                                        peer_addr,
                                        TransportProtocol::UDP,
                                    ),
                                    data,
                                ));
                            }
                        }
                        TurnEvent::TransactionTimeout(tid) => {
                            error!("TURN transaction timed out: {:?}", tid);
                            if let Some(pending) = self.pending_permissions.remove(&tid) {
                                self.pending_permission_pairs
                                    .remove(&(pending.relay_addr, pending.peer_addr));
                                pending_drop.push((pending.relay_addr, pending.peer_addr));
                            } else if managed_client.allocation.is_pending_on(&tid) {
                                allocation_outcome =
                                    Some((RTCIceCandidateErrorCause::AllocationTimedOut, None));
                            }
                        }
                        TurnEvent::BindingResponse(_, _) | TurnEvent::BindingError(_, _) => {}
                        TurnEvent::AllocateResponse(tid, _) | TurnEvent::AllocateError(tid, _) => {
                            warn!(
                                "Ignoring a late Allocate response {:?} from {}: no allocation is pending on it",
                                tid, key.peer_addr
                            );
                        }
                        _ => {
                            warn!("Ignoring unknown TurnEvent variant");
                        }
                    }
                }
            }

            for (relay_addr, peer_addr) in pending_flush {
                self.flush_pending_packets(relay_addr, peer_addr);
            }
            for (relay_addr, peer_addr) in pending_drop {
                self.pending_packets.remove(&(relay_addr, peer_addr));
            }
            for msg in read_msgs {
                self.routs.push_back(msg);
            }
            match local_candidate {
                Some(Ok(candidate)) => {
                    trace!("LocalRelayCandidate {:?}", candidate);
                    self.events
                        .push_back(RTCTurnRelayEventOut::LocalIceCandidate(candidate));
                    self.maybe_emit_gathering_complete();
                }
                Some(Err(err)) => {
                    error!("failed to build relay candidate after allocation: {}", err);
                    allocation_outcome = Some((RTCIceCandidateErrorCause::Internal, None));
                }
                None => {}
            }
            if let Some((cause, server_text)) = allocation_outcome
                && let Some(url) = self.clients.get(&key).map(|client| client.url.clone())
            {
                // The client handles authentication challenges internally. A terminal
                // error or timeout leaves no allocation to refresh or release; an
                // allocation whose candidate could not be built is released.
                self.remove_client(self.runtime.now(), key, true);
                self.fail_server_with_text(&url, Some(key.local_addr), cause, server_text);
            }
        }

        self.events.pop_front()
    }

    fn handle_timeout(&mut self, now: Self::Time) -> Result<()> {
        for managed_client in self.clients.values_mut() {
            managed_client.client.handle_timeout(now)?;
        }
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Self::Time> {
        let mut eto = None;
        for managed_client in self.clients.values_mut() {
            if let Some(next) = managed_client.client.poll_timeout() {
                eto = Some(eto.map_or(next, |current| std::cmp::min(current, next)));
            }
        }
        eto
    }

    fn close(&mut self, now: Self::Time) -> Result<()> {
        let keys: Vec<FiveTuple> = self.clients.keys().copied().collect();
        for key in keys {
            self.remove_client(now, key, true);
        }
        Ok(())
    }
}

// A built-in provider is required: these construct real peer connections, and construction
// resolves a provider. The no-built-in configuration is exercised by the provider tests in
// `tests/`, which supply their own.
#[cfg(all(test, any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")))]
pub(crate) mod tests {
    use super::*;
    use bytes::BytesMut;
    use rtc::peer_connection::configuration::RTCIceServer;
    use rtc::stun::attributes::{ATTR_NONCE, ATTR_REALM};
    use rtc::stun::error_code::CODE_UNAUTHORIZED;
    use rtc::stun::message::{
        CLASS_ERROR_RESPONSE, CLASS_SUCCESS_RESPONSE, MessageType, TransactionId,
    };
    use rtc::stun::textattrs::{Nonce, Realm};
    use rtc::stun::xoraddr::XorMappedAddress;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn debug_of_a_pending_connection_does_not_print_the_password() {
        let pending = PendingTcpConnect {
            url: "turn:example.org:3478?transport=tcp".to_owned(),
            username: "alice".to_owned(),
            password: "wonderland".to_owned(),
            link: ServerLink::of(&TurnStreamProtection::Plain),
        };
        let text = format!("{pending:?}");
        assert!(!text.contains("wonderland"), "{text}");
        assert!(text.contains("alice") && text.contains("[REDACTED]"));
    }

    fn build_binding_success(transaction_id: TransactionId) -> StunMessage {
        let mut msg = StunMessage::new();
        msg.build(&[
            Box::new(transaction_id),
            Box::new(MessageType::new(
                rtc::stun::message::METHOD_BINDING,
                CLASS_SUCCESS_RESPONSE,
            )),
            Box::new(
                XorMappedAddress::default()
                    .with_ip(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)))
                    .with_port(51234),
            ),
        ])
        .expect("failed to build Binding success response");
        msg
    }

    fn tagged(local_addr: SocketAddr, peer_addr: SocketAddr, raw: &[u8]) -> TaggedBytesMut {
        TaggedBytesMut::new(
            Instant::now(), // Exemption: usage in #test code
            TransportContext::new(local_addr, peer_addr, TransportProtocol::UDP),
            BytesMut::from(raw),
        )
    }

    fn build_turn_allocate_unauthorized(transaction_id: TransactionId) -> StunMessage {
        let mut msg = StunMessage::new();
        msg.build(&[
            Box::new(transaction_id),
            Box::new(MessageType::new(
                rtc::stun::message::METHOD_ALLOCATE,
                CLASS_ERROR_RESPONSE,
            )),
            Box::new(CODE_UNAUTHORIZED),
            Box::new(Realm::new(ATTR_REALM, "webrtc.rs".to_owned())),
            Box::new(Nonce::new(ATTR_NONCE, "nonce".to_owned())),
        ])
        .expect("failed to build TURN unauthorized response");
        msg
    }

    #[test]
    fn routes_turn_allocate_response_by_local_addr_and_port() {
        futures::executor::block_on(async {
            let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
            let turn_peer_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3478);
            let mut relayer = RTCTurnRelayer::new(
                vec![local_addr],
                vec![
                    RTCIceServer::default()
                        .with_urls(vec![format!("turn:{}?transport=udp", turn_peer_addr)])
                        .with_username("user".to_owned())
                        .with_credential("pass".to_owned()),
                ],
                RTCIceTransportPolicy::Relay,
                None,
                crate::runtime::default_runtime().expect("test requires a runtime feature"),
                rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
            );

            relayer.gather().await.expect("TURN gather should start");
            let initial_request = relayer.poll_write().expect("initial Allocate request");
            assert_eq!(initial_request.transport.peer_addr, turn_peer_addr);

            let mut initial_request_msg = StunMessage::new();
            initial_request_msg.raw = initial_request.message.to_vec();
            initial_request_msg
                .decode()
                .expect("decode initial Allocate request");

            let response = build_turn_allocate_unauthorized(initial_request_msg.transaction_id);
            let msg = TaggedBytesMut::new(
                Instant::now(), // Exemption: usage in #test code
                TransportContext::new(
                    local_addr,
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 3478),
                    TransportProtocol::UDP,
                ),
                BytesMut::from(&response.raw[..]),
            );

            assert!(
                relayer.is_turn_message(&msg),
                "TURN error response on the same local socket and TURN port should route to the relayer"
            );

            relayer
                .handle_read(msg)
                .expect("relayer should accept TURN unauthorized response");

            let retry_request = relayer
                .poll_write()
                .expect("authenticated Allocate retry after unauthorized response");
            assert_eq!(retry_request.transport.peer_addr.port(), 3478);
            assert!(
                retry_request.message.len() > initial_request.message.len(),
                "authenticated retry should be larger than the unauthenticated Allocate request"
            );
        });
    }

    /// webrtc#890: with `stun:` and `turn:` on one address, the Binding response the gatherer is
    /// waiting for arrives on the TURN client's exact four-tuple. Claimed here, it is discarded for
    /// having no matching transaction and no server-reflexive candidate is ever gathered.
    #[test]
    fn binding_response_from_turn_server_addr_is_not_turn_traffic() {
        futures::executor::block_on(async {
            let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
            let shared_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3478);
            let mut relayer = RTCTurnRelayer::new(
                vec![local_addr],
                vec![
                    RTCIceServer::default()
                        .with_urls(vec![format!("turn:{}?transport=udp", shared_addr)])
                        .with_username("user".to_owned())
                        .with_credential("pass".to_owned()),
                ],
                RTCIceTransportPolicy::Relay,
                None,
                crate::runtime::default_runtime().expect("test requires a runtime feature"),
                rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
            );

            relayer.gather().await.expect("TURN gather should start");
            relayer.poll_write().expect("initial Allocate request");

            // The gatherer's transaction, not the relayer's, on the shared four-tuple.
            let response = build_binding_success(TransactionId::new());
            let msg = tagged(local_addr, shared_addr, &response.raw);

            assert!(
                !relayer.is_turn_message(&msg),
                "a Binding response is the STUN gatherer's even on the TURN client's four-tuple"
            );
        });
    }

    /// The guard must not cost the relayer its own traffic on the same four-tuple.
    #[test]
    fn allocate_response_on_exact_four_tuple_still_routes_to_turn() {
        futures::executor::block_on(async {
            let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
            let shared_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3478);
            let mut relayer = RTCTurnRelayer::new(
                vec![local_addr],
                vec![
                    RTCIceServer::default()
                        .with_urls(vec![format!("turn:{}?transport=udp", shared_addr)])
                        .with_username("user".to_owned())
                        .with_credential("pass".to_owned()),
                ],
                RTCIceTransportPolicy::Relay,
                None,
                crate::runtime::default_runtime().expect("test requires a runtime feature"),
                rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
            );

            relayer.gather().await.expect("TURN gather should start");
            let request = relayer.poll_write().expect("initial Allocate request");
            let mut request_msg = StunMessage::new();
            request_msg.raw = request.message.to_vec();
            request_msg.decode().expect("decode Allocate request");

            let response = build_turn_allocate_unauthorized(request_msg.transaction_id);
            let msg = tagged(local_addr, shared_addr, &response.raw);

            assert!(
                relayer.is_turn_message(&msg),
                "an Allocate response on the TURN client's four-tuple is TURN traffic"
            );
        });
    }

    /// The property a method-based guard could not have. A Binding response *is* TURN traffic when
    /// this client sent the request — as it would if the relayer ever gained STUN keepalives or
    /// consent freshness. Ownership follows the transaction id, so that stays correct without
    /// anyone remembering to revisit this function.
    #[test]
    fn binding_response_matching_an_outstanding_turn_transaction_routes_to_turn() {
        futures::executor::block_on(async {
            let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
            let shared_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3478);
            let mut relayer = RTCTurnRelayer::new(
                vec![local_addr],
                vec![
                    RTCIceServer::default()
                        .with_urls(vec![format!("turn:{}?transport=udp", shared_addr)])
                        .with_username("user".to_owned())
                        .with_credential("pass".to_owned()),
                ],
                RTCIceTransportPolicy::Relay,
                None,
                crate::runtime::default_runtime().expect("test requires a runtime feature"),
                rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
            );

            relayer.gather().await.expect("TURN gather should start");
            relayer.poll_write().expect("initial Allocate request");

            let four_tuple = *relayer.clients.keys().next().expect("one TURN client");
            let tid = relayer
                .clients
                .get_mut(&four_tuple)
                .expect("the TURN client")
                .client
                .send_binding_request_to(
                    Instant::now(), // Exemption: usage in #test code
                    shared_addr,
                )
                .expect("TURN client sends its own Binding request");

            let response = build_binding_success(tid);
            let msg = tagged(local_addr, shared_addr, &response.raw);

            assert!(
                relayer.is_turn_message(&msg),
                "a Binding response the TURN client is waiting on is its own"
            );
        });
    }

    /// ChannelData carries no transaction id, so it must still be claimed on addresses alone.
    #[test]
    fn channel_data_on_exact_four_tuple_still_routes_to_turn() {
        futures::executor::block_on(async {
            let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
            let shared_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3478);
            let mut relayer = RTCTurnRelayer::new(
                vec![local_addr],
                vec![
                    RTCIceServer::default()
                        .with_urls(vec![format!("turn:{}?transport=udp", shared_addr)])
                        .with_username("user".to_owned())
                        .with_credential("pass".to_owned()),
                ],
                RTCIceTransportPolicy::Relay,
                None,
                crate::runtime::default_runtime().expect("test requires a runtime feature"),
                rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
            );

            relayer.gather().await.expect("TURN gather should start");
            relayer.poll_write().expect("initial Allocate request");

            // Channel 0x4000, four payload bytes, padded to a 4-byte boundary.
            let channel_data = [0x40u8, 0x00, 0x00, 0x04, 0xde, 0xad, 0xbe, 0xef];
            assert!(
                ChannelData::is_channel_data(&channel_data),
                "test fixture must be valid ChannelData"
            );
            let msg = tagged(local_addr, shared_addr, &channel_data);

            assert!(
                relayer.is_turn_message(&msg),
                "ChannelData has no transaction id and must route by address"
            );
        });
    }

    #[test]
    fn credential_rotation_preserves_existing_allocation_authentication() {
        futures::executor::block_on(async {
            use rtc::stun::attributes::ATTR_USERNAME;
            use rtc::stun::integrity::MessageIntegrity;
            use rtc::stun::message::{Getter, METHOD_ALLOCATE, METHOD_REFRESH};
            use rtc::stun::textattrs::Username;
            use rtc::turn::proto::lifetime::Lifetime;
            use rtc::turn::proto::relayaddr::RelayedAddress;

            let local_addr: SocketAddr = "127.0.0.1:50000".parse().unwrap();
            let server_addr: SocketAddr = "127.0.0.1:3478".parse().unwrap();
            let relay_addr: SocketAddr = "127.0.0.1:60000".parse().unwrap();
            let server = |username: &str, password: &str| {
                RTCIceServer::default()
                    .with_urls(vec![format!("turn:{server_addr}?transport=udp")])
                    .with_username(username.into())
                    .with_credential(password.into())
            };
            let mut relayer = RTCTurnRelayer::new(
                vec![local_addr],
                vec![server("original", "original-password")],
                RTCIceTransportPolicy::Relay,
                None,
                crate::runtime::default_runtime().unwrap(),
                rtc::crypto::default_provider().unwrap(),
            );
            relayer.gather().await.unwrap();
            let decode = |packet: TaggedBytesMut| {
                let mut message = StunMessage::new();
                message.raw = packet.message.to_vec();
                message.decode().unwrap();
                message
            };
            let initial = decode(relayer.poll_write().unwrap());
            let challenge = build_turn_allocate_unauthorized(initial.transaction_id);
            relayer
                .handle_read(tagged(local_addr, server_addr, &challenge.raw))
                .unwrap();
            let authenticated = decode(relayer.poll_write().unwrap());
            let mut success = StunMessage::new();
            success
                .build(&[
                    Box::new(authenticated.transaction_id),
                    Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_SUCCESS_RESPONSE)),
                    Box::new(
                        RelayedAddress::default()
                            .with_ip(relay_addr.ip())
                            .with_port(relay_addr.port()),
                    ),
                    Box::new(
                        XorMappedAddress::default()
                            .with_ip(local_addr.ip())
                            .with_port(local_addr.port()),
                    ),
                    Box::new(Lifetime::new(Duration::from_secs(600))),
                    Box::new(
                        MessageIntegrity::new_long_term_integrity_with_provider(
                            "original".to_owned(),
                            "webrtc.rs".to_owned(),
                            "original-password".to_owned(),
                            rtc::crypto::default_provider().unwrap().crypto(),
                        )
                        .unwrap(),
                    ),
                ])
                .unwrap();
            relayer
                .handle_read(tagged(local_addr, server_addr, &success.raw))
                .unwrap();
            while relayer.poll_event().is_some() {}
            assert_eq!(relayer.relay_addrs.len(), 1);
            assert!(relayer.poll_write().is_none());

            relayer.update_configuration(
                vec![server("rotated", "rotated-password")],
                RTCIceTransportPolicy::Relay,
            );
            // Configuration updates apply to future allocations. Re-signing this one
            // with a different username would receive 441 (RFC 8656 section 5).
            assert!(
                relayer.poll_write().is_none(),
                "rotation must not re-sign an existing allocation"
            );
            let now = relayer.runtime.now();
            for managed in relayer.clients.values_mut() {
                managed.client.refresh_allocations(now).unwrap();
            }
            let refresh = decode(relayer.poll_write().unwrap());
            assert_eq!(refresh.typ.method, METHOD_REFRESH);
            let mut username = Username::new(ATTR_USERNAME, String::new());
            username.get_from(&refresh).unwrap();
            assert_eq!(username.text, "original");
            // Compare the original and rotated keys, not only the cleartext username.
            let crypto_provider = Arc::clone(&relayer.crypto_provider);
            let crypto = crypto_provider.crypto();
            let original_key = rtc::stun::integrity::MessageIntegrity::long_term_integrity_key(
                "original".into(),
                "webrtc.rs".into(),
                "original-password".into(),
                crypto,
            )
            .unwrap();
            rtc::stun::integrity::MessageIntegrity::check(
                &mut refresh.clone(),
                &original_key,
                crypto,
            )
            .unwrap();
            let rotated_key = rtc::stun::integrity::MessageIntegrity::long_term_integrity_key(
                "rotated".into(),
                "webrtc.rs".into(),
                "rotated-password".into(),
                crypto,
            )
            .unwrap();
            assert!(
                rtc::stun::integrity::MessageIntegrity::check(
                    &mut refresh.clone(),
                    &rotated_key,
                    crypto,
                )
                .is_err()
            );

            // Retirement also authenticates with the allocation's original identity.
            relayer.close(Instant::now()).unwrap();
            let retirement = decode(relayer.poll_write().unwrap());
            username.get_from(&retirement).unwrap();
            assert_eq!(username.text, "original");
            let mut lifetime = Lifetime::default();
            lifetime.get_from(&retirement).unwrap();
            assert_eq!(lifetime.0, Duration::ZERO);
            rtc::stun::integrity::MessageIntegrity::check(
                &mut retirement.clone(),
                &original_key,
                crypto,
            )
            .unwrap();

            // Once a new transport is gathered, the stored configuration takes effect.
            relayer.update_configuration(
                vec![server("rotated", "rotated-password")],
                RTCIceTransportPolicy::Relay,
            );
            relayer.gather().await.unwrap();
            let initial = decode(relayer.poll_write().unwrap());
            let challenge = build_turn_allocate_unauthorized(initial.transaction_id);
            relayer
                .handle_read(tagged(local_addr, server_addr, &challenge.raw))
                .unwrap();
            let new_allocate = decode(relayer.poll_write().unwrap());
            username.get_from(&new_allocate).unwrap();
            assert_eq!(username.text, "rotated");
            rtc::stun::integrity::MessageIntegrity::check(
                &mut new_allocate.clone(),
                &rotated_key,
                crypto,
            )
            .unwrap();
        });
    }

    /// A server entry whose URLs fail validation — a `turn:` URL without
    /// credentials — is skipped, not fatal: the remaining entries still
    /// gather. It used to abort the whole gather, leaving no relay candidates
    /// from any entry.
    #[test]
    fn gather_skips_an_entry_whose_urls_fail_validation() {
        futures::executor::block_on(async {
            let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
            let valid_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3478);
            let mut relayer = RTCTurnRelayer::new(
                vec![local_addr],
                vec![
                    RTCIceServer::default()
                        .with_urls(vec!["turn:127.0.0.1:3479?transport=udp".to_owned()]),
                    RTCIceServer::default()
                        .with_urls(vec![format!("turn:{}?transport=udp", valid_addr)])
                        .with_username("user".to_owned())
                        .with_credential("pass".to_owned()),
                ],
                RTCIceTransportPolicy::Relay,
                None,
                crate::runtime::default_runtime().expect("test requires a runtime feature"),
                rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
            );

            relayer
                .gather()
                .await
                .expect("an invalid entry must not abort the gather");
            assert_eq!(relayer.clients.len(), 1);
            let request = relayer
                .poll_write()
                .expect("Allocate request for the valid entry");
            assert_eq!(request.transport.peer_addr, valid_addr);
        });
    }

    /// Same bound as the STUN gatherer: a TURN server whose resolution never
    /// answers is skipped at DNS_RESOLUTION_TIMEOUT while a resolvable server
    /// allocates normally.
    #[cfg(feature = "runtime-mock")]
    #[test]
    fn an_unanswered_resolution_times_out_and_is_skipped() {
        let runtime = Arc::new(crate::runtime::MockRuntime::new());
        runtime.register_dns_pending("blackhole.test:3478");
        let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
        let valid_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3478);
        let mut relayer = RTCTurnRelayer::new(
            vec![local_addr],
            vec![
                RTCIceServer::default()
                    .with_urls(vec!["turn:blackhole.test:3478?transport=udp".to_owned()])
                    .with_username("user".to_owned())
                    .with_credential("pass".to_owned()),
                RTCIceServer::default()
                    .with_urls(vec![format!("turn:{}?transport=udp", valid_addr)])
                    .with_username("user".to_owned())
                    .with_credential("pass".to_owned()),
            ],
            RTCIceTransportPolicy::Relay,
            None,
            runtime.clone(),
            rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
        );

        let (result, elapsed) = runtime.block_on_driving_clock(relayer.gather());
        result.expect("gather completes despite the pending resolution");

        let timeout = crate::peer_connection::transport::DNS_RESOLUTION_TIMEOUT;
        assert!(
            elapsed >= timeout && elapsed < timeout + Duration::from_secs(1),
            "the pending lookup ends at the timeout: {elapsed:?}"
        );
        assert_eq!(relayer.clients.len(), 1);
        let request = relayer
            .poll_write()
            .expect("Allocate request for the resolved server");
        assert_eq!(request.transport.peer_addr, valid_addr);
    }

    /// An Allocate nobody answers has an end: seven requests on a lengthening RTO and then
    /// the transaction is over. The relayer has to recognise that end as its own, and it
    /// did not. It matches everything about an allocation against the id
    /// `Client::allocate()` handed it — the *authenticated* retry's, because that is the
    /// request that would carry the allocation — while a transaction that ran out was
    /// reported under the id it was stored with, the anonymous request's. So the arm for a
    /// timeout of the pending Allocate never ran, the client stayed pending, and
    /// with one server and a relay-only peer `TurnGatheringComplete` was never emitted at
    /// all: not late, never, and no gathering deadline outlasts that.
    ///
    /// Fixed in rtc-turn, which reports an exhausted Allocate under the id the caller holds
    /// ([webrtc-rs/rtc#281]). This is the statement of what that buys here. The clock is
    /// walked by hand rather than waited out, so the schedule's 7.8s costs the suite
    /// nothing; `tests/turn_udp_silent_server.rs` is the same thing through a real socket.
    ///
    /// [webrtc-rs/rtc#281]: https://github.com/webrtc-rs/rtc/pull/281
    #[test]
    fn a_silent_udp_server_ends_its_part_in_gathering() {
        futures::executor::block_on(async {
            let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
            let turn_server_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3478);
            let mut relayer = RTCTurnRelayer::new(
                vec![local_addr],
                vec![
                    RTCIceServer::default()
                        .with_urls(vec![format!("turn:{}?transport=udp", turn_server_addr)])
                        .with_username("user".to_owned())
                        .with_credential("pass".to_owned()),
                ],
                RTCIceTransportPolicy::Relay,
                None,
                crate::runtime::default_runtime().expect("test requires a runtime feature"),
                rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
            );

            relayer.gather().await.expect("TURN gather should start");
            relayer
                .poll_write()
                .expect("an Allocate for this server to ignore");

            // Walk the client's own retransmit schedule to its end, dropping what it puts on
            // the wire the way a server that is not listening does.
            let mut deadline = relayer.poll_timeout().expect("a retransmit to wait for");
            let first_deadline = deadline;
            let mut completed_at = None;
            for _ in 0..16 {
                relayer.handle_timeout(deadline).expect("handle_timeout");
                while relayer.poll_write().is_some() {}
                while let Some(event) = relayer.poll_event() {
                    if matches!(event, RTCTurnRelayEventOut::TurnGatheringComplete) {
                        completed_at = Some(deadline);
                    }
                }
                if completed_at.is_some() {
                    break;
                }
                match relayer.poll_timeout() {
                    Some(next) => deadline = next,
                    None => break,
                }
            }

            let completed_at = completed_at.expect(
                "an Allocate that has run out of attempts ends this server's part in gathering",
            );
            let took = completed_at.duration_since(first_deadline);
            assert!(
                took < Duration::from_secs(10),
                "the unreliable schedule ends at 7.8s, and this waited {took:?}"
            );
            assert_eq!(relayer.state(), RTCIceGatheringState::Complete);
            assert!(
                relayer.poll_event().is_none(),
                "there is nothing to offer from a server that said nothing"
            );
        });
    }

    #[test]
    fn ignore_a_mapping_after_message_integrity() {
        let mut response = StunMessage::new();
        response
            .build(&[
                Box::new(TransactionId::new()),
                Box::new(MessageType::new(
                    rtc::stun::message::METHOD_ALLOCATE,
                    CLASS_SUCCESS_RESPONSE,
                )),
                Box::new(
                    rtc::stun::integrity::MessageIntegrity::new_long_term_integrity_with_provider(
                        "user".into(),
                        "webrtc.rs".into(),
                        "pass".into(),
                        rtc::crypto::default_provider().unwrap().crypto(),
                    )
                    .unwrap(),
                ),
                Box::new(
                    XorMappedAddress::default()
                        .with_ip("192.0.2.88".parse().unwrap())
                        .with_port(47888),
                ),
            ])
            .unwrap();
        assert!(allocate_mapping(&response.raw).is_none());
    }

    #[test]
    fn withheld_ipv6_mapping_uses_the_ipv6_placeholder() {
        let candidate = RTCTurnRelayer::build_local_candidate(
            "[2001:db8::1]:50000".parse().unwrap(),
            None,
            "turn:[2001:db8::2]:3478",
            RelayRanks::default().next_priority(ServerLink::Udp),
        )
        .unwrap();
        assert!(candidate.candidate.contains("typ relay raddr :: rport 9"));
    }

    fn tcp_relayer(url: &str) -> RTCTurnRelayer {
        let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
        RTCTurnRelayer::new(
            vec![local_addr],
            vec![
                RTCIceServer::default()
                    .with_urls(vec![url.to_owned()])
                    .with_username("user".to_owned())
                    .with_credential("pass".to_owned()),
            ],
            RTCIceTransportPolicy::Relay,
            None,
            crate::runtime::default_runtime().expect("test requires a runtime feature"),
            rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
        )
    }

    fn turn_server() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3478)
    }

    /// What the host's TCP connection looks like: the kernel's source port, the server.
    fn tcp_tuple() -> FourTuple {
        FourTuple::new(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40001),
            turn_server(),
        )
    }

    fn events(relayer: &mut RTCTurnRelayer) -> Vec<RTCTurnRelayEventOut> {
        std::iter::from_fn(|| relayer.poll_event()).collect()
    }

    /// A plain `turn:` URL is reached over UDP, and `?transport=tcp` over TCP.
    #[test]
    fn relay_transport_is_derived_once_from_the_url() {
        let mut relayer = RTCTurnRelayer::new(
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000)],
            vec![
                RTCIceServer::default()
                    .with_urls(vec![
                        "turn:h:3478".to_owned(),
                        "turn:h:3478?transport=tcp".to_owned(),
                    ])
                    .with_username("user".to_owned())
                    .with_credential("pass".to_owned()),
            ],
            RTCIceTransportPolicy::Relay,
            None,
            crate::runtime::default_runtime().expect("test requires a runtime feature"),
            rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
        );
        relayer
            .begin_gather()
            .expect("begin gathering")
            .expect("the server's host must be resolved");
        let (_, servers) = relayer
            .pending_resolution
            .as_ref()
            .expect("a pending resolution");
        assert!(
            matches!(
                servers
                    .iter()
                    .map(|server| &server.transport)
                    .collect::<Vec<_>>()
                    .as_slice(),
                [
                    RelayServerTransport::Udp,
                    RelayServerTransport::Tcp(TurnStreamProtection::Plain)
                ]
            ),
            "a turn: URL is reached over UDP and ?transport=tcp over plain TCP"
        );
    }

    /// `turn:…?transport=tcp` is no longer skipped: gathering asks the host for a connection
    /// and stays open until it hears back.
    #[test]
    fn a_tcp_turn_url_asks_for_a_connection_and_holds_gathering_open() {
        futures::executor::block_on(async {
            let mut relayer = tcp_relayer(&format!("turn:{}?transport=tcp", turn_server()));
            relayer.gather().await.expect("gather");
            assert!(relayer.poll_write().is_none(), "nothing goes out over UDP");
            let events = events(&mut relayer);
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    RTCTurnRelayEventOut::ConnectTcp { server, .. } if *server == turn_server()
                )),
                "the host must be asked to connect: {events:?}"
            );
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, RTCTurnRelayEventOut::TurnGatheringComplete)),
                "gathering cannot be complete while a connection is pending"
            );
            assert_eq!(relayer.state(), RTCIceGatheringState::Gathering);
        });
    }

    fn connect_id(relayer: &mut RTCTurnRelayer) -> TurnStreamConnectId {
        events(relayer)
            .into_iter()
            .find_map(|e| match e {
                RTCTurnRelayEventOut::ConnectTcp { id, .. } => Some(id),
                _ => None,
            })
            .expect("a ConnectTcp event")
    }

    /// Once connected, the Allocate travels over TCP and asks for a UDP relay (RFC 8656 §7.1).
    #[test]
    fn a_connected_server_is_asked_for_a_udp_relay_over_tcp() {
        futures::executor::block_on(async {
            let mut relayer = tcp_relayer(&format!("turn:{}?transport=tcp", turn_server()));
            relayer.gather().await.expect("gather");
            let id = connect_id(&mut relayer);

            let registered = relayer
                .on_tcp_connected(id, Ok(tcp_tuple()))
                .expect("a client over the connection");
            assert_eq!(
                registered,
                Some(tcp_tuple()),
                "the host registers this stream"
            );

            let allocate = relayer
                .poll_write()
                .expect("an Allocate over the connection");
            assert_eq!(
                allocate.transport.transport_protocol,
                TransportProtocol::TCP
            );
            assert_eq!(FourTuple::from(&allocate.transport), tcp_tuple());
            let mut msg = StunMessage::new();
            msg.raw = allocate.message.to_vec();
            msg.decode().expect("decode Allocate");
            let mut requested = rtc::turn::proto::reqtrans::RequestedTransport::default();
            rtc::stun::message::Getter::get_from(&mut requested, &msg)
                .expect("REQUESTED-TRANSPORT");
            assert_eq!(requested.protocol, rtc::turn::proto::PROTO_UDP);

            // Its answer, arriving on the stream, is the relayer's.
            let response = build_turn_allocate_unauthorized(msg.transaction_id);
            let mut reply = tagged(tcp_tuple().local_addr, turn_server(), &response.raw);
            reply.transport.transport_protocol = TransportProtocol::TCP;
            assert!(relayer.is_turn_message(&reply));
        });
    }

    #[test]
    fn terminal_allocate_failure_releases_tcp_but_a_challenge_does_not() {
        futures::executor::block_on(async {
            for timeout in [true, false] {
                let mut relayer = tcp_relayer(&format!("turn:{}?transport=tcp", turn_server()));
                relayer.gather().await.unwrap();
                let id = connect_id(&mut relayer);
                relayer.on_tcp_connected(id, Ok(tcp_tuple())).unwrap();

                let mut request = StunMessage::new();
                request.raw = relayer.poll_write().unwrap().message.to_vec();
                request.decode().unwrap();
                let challenge = build_turn_allocate_unauthorized(request.transaction_id);
                let reply = |raw: &[u8]| {
                    let mut msg = tagged(tcp_tuple().local_addr, turn_server(), raw);
                    msg.transport.transport_protocol = TransportProtocol::TCP;
                    msg
                };
                relayer.handle_read(reply(&challenge.raw)).unwrap();
                assert!(events(&mut relayer).is_empty());
                assert!(relayer.take_released_tcp_streams().is_empty());
                request.raw = relayer
                    .poll_write()
                    .expect("authenticated retry")
                    .message
                    .to_vec();
                request.decode().unwrap();
                if timeout {
                    let deadline = relayer.poll_timeout().unwrap();
                    relayer
                        .handle_timeout(deadline + Duration::from_millis(1))
                        .unwrap();
                } else {
                    let mut rejected = StunMessage::new();
                    rejected.build(&[
                        Box::new(request.transaction_id),
                        Box::new(MessageType::new(rtc::stun::message::METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
                        Box::new(CODE_UNAUTHORIZED),
                        Box::new(rtc::stun::integrity::MessageIntegrity::new_long_term_integrity_with_provider(
                            "user".into(), "webrtc.rs".into(), "pass".into(), relayer.crypto_provider.crypto(),
                        ).unwrap()),
                    ]).unwrap();
                    relayer.handle_read(reply(&rejected.raw)).unwrap();
                }
                assert!(matches!(
                    events(&mut relayer).as_slice(),
                    [
                        RTCTurnRelayEventOut::IceCandidateError(_),
                        RTCTurnRelayEventOut::TurnGatheringComplete
                    ]
                ));
                assert_eq!(relayer.take_released_tcp_streams(), vec![tcp_tuple()]);
                assert!(relayer.take_released_tcp_streams().is_empty());
                assert!(!relayer.has_clients());
            }
        });
    }

    /// A stream the server closed ends its client at once: no Refresh(LIFETIME=0) is queued for
    /// a connection that can no longer carry it.
    #[test]
    fn a_closed_stream_drops_its_client_without_a_refresh() {
        futures::executor::block_on(async {
            use rtc::stun::integrity::MessageIntegrity;
            use rtc::stun::message::METHOD_ALLOCATE;
            use rtc::turn::proto::lifetime::Lifetime;
            use rtc::turn::proto::relayaddr::RelayedAddress;

            let mut relayer = tcp_relayer(&format!("turn:{}?transport=tcp", turn_server()));
            relayer.gather().await.expect("gather");
            let id = connect_id(&mut relayer);
            relayer.on_tcp_connected(id, Ok(tcp_tuple())).unwrap();
            let reply = |raw: &[u8]| {
                let mut msg = tagged(tcp_tuple().local_addr, turn_server(), raw);
                msg.transport.transport_protocol = TransportProtocol::TCP;
                msg
            };
            let mut request = StunMessage::new();
            request.raw = relayer.poll_write().unwrap().message.to_vec();
            request.decode().unwrap();
            let challenge = build_turn_allocate_unauthorized(request.transaction_id);
            relayer.handle_read(reply(&challenge.raw)).unwrap();
            request.raw = relayer.poll_write().unwrap().message.to_vec();
            request.decode().unwrap();
            let mut success = StunMessage::new();
            success
                .build(&[
                    Box::new(request.transaction_id),
                    Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_SUCCESS_RESPONSE)),
                    Box::new(
                        RelayedAddress::default()
                            .with_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
                            .with_port(60000),
                    ),
                    Box::new(Lifetime::new(Duration::from_secs(600))),
                    Box::new(
                        MessageIntegrity::new_long_term_integrity_with_provider(
                            "user".to_owned(),
                            "webrtc.rs".to_owned(),
                            "pass".to_owned(),
                            relayer.crypto_provider.crypto(),
                        )
                        .unwrap(),
                    ),
                ])
                .unwrap();
            relayer.handle_read(reply(&success.raw)).unwrap();
            while relayer.poll_event().is_some() {}
            assert_eq!(relayer.relay_addrs.len(), 1, "the allocation is live");

            let key = FiveTuple::new(
                tcp_tuple().local_addr,
                tcp_tuple().peer_addr,
                TransportProtocol::TCP,
            );
            relayer
                .handle_event(RTCTurnRelayEventIn::StreamClosed(key))
                .unwrap();

            assert!(!relayer.has_clients());
            assert!(relayer.relay_addrs.is_empty());
            assert!(
                relayer.poll_write().is_none(),
                "nothing, Refresh included, is queued for the closed stream"
            );
        });
    }

    /// A connection that fails, or a server that never answers, ends that server's part in
    /// gathering; a result nobody is waiting for any more — from before an ICE restart, say —
    /// changes nothing.
    #[test]
    fn a_failed_connection_completes_gathering_and_a_stale_one_is_ignored() {
        futures::executor::block_on(async {
            let mut relayer = tcp_relayer(&format!("turn:{}?transport=tcp", turn_server()));
            relayer.gather().await.expect("gather");
            let id = connect_id(&mut relayer);

            let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
            assert_eq!(
                relayer
                    .on_tcp_connected(id, Err(TurnStreamConnectError::Connect(refused)))
                    .unwrap(),
                None
            );
            assert!(
                events(&mut relayer)
                    .iter()
                    .any(|e| matches!(e, RTCTurnRelayEventOut::TurnGatheringComplete)),
                "no relay from this server, and gathering moves on"
            );

            assert_eq!(
                relayer.on_tcp_connected(id, Ok(tcp_tuple())).unwrap(),
                None,
                "an answer to a connect nobody is waiting for is not kept"
            );
            assert!(relayer.poll_write().is_none());
        });
    }

    /// Gathering has to end however the connection turns out. Everything after the pending
    /// entry is dropped is a path out of this function, and an early `?` there would leave
    /// the relayer waiting for a candidate that is never coming — the peer stays in
    /// Gathering forever, with one line in the log to say why.
    #[test]
    fn a_client_that_cannot_be_built_still_completes_gathering() {
        futures::executor::block_on(async {
            let mut relayer = tcp_relayer(&format!("turn:{}?transport=tcp", turn_server()));
            relayer.gather().await.expect("gather");
            let id = connect_id(&mut relayer);

            // A connection whose ends disagree on address family: the client's own
            // constructor resolves the server for the local family and refuses this.
            let mismatched = FourTuple::new(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40001),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 3478),
            );
            assert!(
                relayer.on_tcp_connected(id, Ok(mismatched)).is_err(),
                "the caller hears that this connection came to nothing"
            );
            assert!(
                events(&mut relayer)
                    .iter()
                    .any(|e| matches!(e, RTCTurnRelayEventOut::TurnGatheringComplete)),
                "and gathering still finishes rather than hanging on a client that never was"
            );
        });
    }

    /// A peer with no UDP sockets at all — TLS-only egress, `with_tcp_addrs` and nothing
    /// else — still reaches a TURN server over TCP. The families to dial come from the
    /// server when there is no UDP socket to take them from.
    #[test]
    fn a_peer_with_no_udp_sockets_still_connects_over_tcp() {
        futures::executor::block_on(async {
            let mut relayer = RTCTurnRelayer::new(
                vec![],
                vec![
                    RTCIceServer::default()
                        .with_urls(vec![format!("turn:{}?transport=tcp", turn_server())])
                        .with_username("user".to_owned())
                        .with_credential("pass".to_owned()),
                ],
                RTCIceTransportPolicy::Relay,
                None,
                crate::runtime::default_runtime().expect("test requires a runtime feature"),
                rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
            );
            relayer.gather().await.expect("gather");
            assert!(
                events(&mut relayer)
                    .iter()
                    .any(|e| matches!(e, RTCTurnRelayEventOut::ConnectTcp { .. })),
                "the host is asked for a connection it is able to make"
            );
        });
    }

    #[test]
    fn turn_clients_sharing_endpoints_route_and_retire_independently() {
        futures::executor::block_on(async {
            let tuple = tcp_tuple();
            let mut relayer = tcp_relayer(&format!("turn:{}?transport=tcp", turn_server()));
            relayer.ice_servers[0]
                .urls
                .push(format!("turn:{}?transport=udp", turn_server()));
            relayer.local_addrs = vec![tuple.local_addr];
            relayer.gather().await.unwrap();
            let id = connect_id(&mut relayer);
            assert_eq!(
                relayer.on_tcp_connected(id, Ok(tuple)).unwrap(),
                Some(tuple)
            );
            assert_eq!(relayer.clients.len(), 2);
            let mut packet = tagged(tuple.local_addr, tuple.peer_addr, &[0x40, 0, 0, 0]);
            let udp = FiveTuple::from(&packet.transport);
            assert_eq!(relayer.matching_client_key(&packet), Some(udp));
            packet.transport.transport_protocol = TransportProtocol::TCP;
            let tcp = FiveTuple::from(&packet.transport);
            assert_eq!(relayer.matching_client_key(&packet), Some(tcp));
            relayer
                .handle_event(RTCTurnRelayEventIn::SocketWriteFailure(tcp))
                .unwrap();
            assert_eq!(relayer.take_released_tcp_streams(), vec![tuple]);
            assert!(!relayer.is_turn_message(&packet));
            packet.transport.transport_protocol = TransportProtocol::UDP;
            assert_eq!(relayer.matching_client_key(&packet), Some(udp));
        });
    }

    /// The same four-tuple over UDP is not the TCP client's traffic.
    #[test]
    fn udp_traffic_never_routes_to_a_tcp_client() {
        futures::executor::block_on(async {
            let mut relayer = tcp_relayer(&format!("turn:{}?transport=tcp", turn_server()));
            relayer.gather().await.expect("gather");
            let id = connect_id(&mut relayer);
            relayer.on_tcp_connected(id, Ok(tcp_tuple())).unwrap();
            let _ = relayer.poll_write();

            let channel_data = [0x40, 0x00, 0x00, 0x00];
            let over_udp = tagged(tcp_tuple().local_addr, turn_server(), &channel_data);
            assert!(
                !relayer.is_turn_message(&over_udp),
                "a datagram cannot belong to a stream"
            );
        });
    }

    /// A TLS configuration trusting a freshly generated test CA.
    #[cfg(feature = "turn-tls-test-support")]
    fn test_turn_tls() -> Option<TurnTlsConfig> {
        Some(rtc::turn::tls::test_support::TestCa::generate().config())
    }

    /// The certificate is checked against the URL's host, so the name must not become the
    /// address the host resolved to.
    #[cfg(feature = "turn-tls-test-support")]
    #[test]
    fn the_server_name_is_the_url_host_not_the_resolved_address() {
        let resolved: SocketAddr = "192.0.2.7:5349".parse().unwrap();
        let mut relayer =
            tcp_relayer("turns:turn.example.com:5349?transport=tcp").with_turn_tls(test_turn_tls());
        let request = relayer
            .begin_gather()
            .expect("begin gathering")
            .expect("the server's host must be resolved");
        relayer
            .finish_gather(request.id, vec![Resolution::Resolved(vec![resolved])])
            .expect("gather");
        let events = events(&mut relayer);
        let expected = TurnTlsServerName::parse("turn.example.com").unwrap();
        assert!(
            events.iter().any(|e| matches!(
                e,
                RTCTurnRelayEventOut::ConnectTcp {
                    server,
                    protection: TurnStreamProtection::Tls { server_name, .. },
                    ..
                } if *server == resolved && *server_name == expected
            )),
            "the resolved address must be asked for a TLS connection named for the URL host: {events:?}"
        );
        assert_eq!(relayer.state(), RTCIceGatheringState::Gathering);
    }

    /// An IPv6 literal host is checked as an IP address, not refused as a malformed name.
    #[cfg(feature = "turn-tls-test-support")]
    #[test]
    fn an_ipv6_literal_host_is_an_ip_server_name() {
        let url = "turns:[2001:db8::1]:443?transport=tcp";
        let mut relayer = turn_relayer_with(vec![], &[url]).with_turn_tls(test_turn_tls());
        gather_resolving_to(&mut relayer, || {
            Resolution::Resolved(vec!["[2001:db8::1]:443".parse().unwrap()])
        });
        let events = events(&mut relayer);
        let expected = TurnTlsServerName::parse("[2001:db8::1]").unwrap();
        assert!(candidate_errors(&events).is_empty(), "{events:?}");
        assert!(
            events.iter().any(|e| matches!(
                e,
                RTCTurnRelayEventOut::ConnectTcp {
                    protection: TurnStreamProtection::Tls { server_name, .. },
                    ..
                } if *server_name == expected
            )),
            "{events:?}"
        );
    }

    /// A relayer whose one `turns:` connect has succeeded and whose Allocate is in flight.
    #[cfg(feature = "turn-tls-test-support")]
    fn connected_tls_relayer() -> RTCTurnRelayer {
        let mut relayer =
            tcp_relayer("turns:turn.example.com:3478?transport=tcp").with_turn_tls(test_turn_tls());
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let id = connect_id(&mut relayer);
        relayer
            .on_tcp_connected(id, Ok(tcp_tuple()))
            .expect("a client over the connection");
        relayer
    }

    /// TLS only protects the stream: the Allocate on it asks for a UDP relay, as over TCP.
    #[cfg(feature = "turn-tls-test-support")]
    #[test]
    fn a_connected_tls_server_is_asked_for_a_udp_relay() {
        let mut relayer = connected_tls_relayer();
        let allocate = relayer
            .poll_write()
            .expect("an Allocate over the connection");
        assert_eq!(
            allocate.transport.transport_protocol,
            TransportProtocol::TCP
        );
        assert_eq!(FourTuple::from(&allocate.transport), tcp_tuple());
        let msg = decoded(&allocate.message);
        assert_eq!(msg.typ.method, rtc::stun::message::METHOD_ALLOCATE);
        let mut requested = rtc::turn::proto::reqtrans::RequestedTransport::default();
        rtc::stun::message::Getter::get_from(&mut requested, &msg).expect("REQUESTED-TRANSPORT");
        assert_eq!(requested.protocol, rtc::turn::proto::PROTO_UDP);
    }

    /// The priority of the relay candidate that `relayer` reports once its Allocate over
    /// `transport` succeeds.
    #[cfg(feature = "turn-tls-test-support")]
    fn allocated_relay_priority(relayer: &mut RTCTurnRelayer, transport: TransportContext) -> u32 {
        let retry = pass_the_challenge(relayer, transport);
        let relayed = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 49999);
        let success = allocate_success(retry.transaction_id, Some(relayed));
        relayer
            .handle_read(reply_on(transport, &success.raw))
            .expect("the relayer takes the Allocate success");
        let candidate = events(relayer)
            .into_iter()
            .find_map(|event| match event {
                RTCTurnRelayEventOut::LocalIceCandidate(candidate) => Some(candidate),
                _ => None,
            })
            .expect("a relay candidate");
        rtc::ice::candidate::unmarshal_candidate(&candidate.candidate)
            .expect("a parsable candidate")
            .priority()
    }

    /// RFC 8445 §5.1.2.1 leaves local preference to the agent: a relay reached over UDP ranks
    /// first, one over TCP below it, and one over TLS, the last resort, below both.
    #[cfg(feature = "turn-tls-test-support")]
    #[test]
    fn relay_candidates_rank_by_link_udp_then_tcp_then_tls() {
        let mut udp = turn_relayer_with(vec![local_udp_addr()], &[&udp_url()]);
        gather_resolving_to(&mut udp, || Resolution::Resolved(vec![turn_server()]));
        let udp_priority = allocated_relay_priority(&mut udp, udp_transport(local_udp_addr()));
        let tcp_priority = allocated_relay_priority(&mut connected_tcp_relayer(), tcp_transport());
        let tls_priority = allocated_relay_priority(&mut connected_tls_relayer(), tcp_transport());
        assert_eq!(udp_priority, (65535 << 8) + 255);
        assert_eq!(tcp_priority, (64535 << 8) + 255);
        assert_eq!(tls_priority, (63535 << 8) + 255);
    }

    /// Brings every UDP allocation the relayer asks for up, each with its own relayed port, and
    /// returns the relay candidates it then reports.
    fn allocate_every_udp_client(relayer: &mut RTCTurnRelayer) -> Vec<RTCIceCandidateInit> {
        let mut challenged = HashSet::new();
        let mut relayed_port = 49000;
        while let Some(write) = relayer.poll_write() {
            let request = decoded(&write.message);
            let reply = if challenged.insert(write.transport.local_addr) {
                build_turn_allocate_unauthorized(request.transaction_id)
            } else {
                relayed_port += 1;
                let relayed = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), relayed_port);
                allocate_success(request.transaction_id, Some(relayed))
            };
            relayer
                .handle_read(reply_on(write.transport, &reply.raw))
                .expect("the relayer takes its answer");
        }
        relay_candidates(relayer)
    }

    fn relay_candidates(relayer: &mut RTCTurnRelayer) -> Vec<RTCIceCandidateInit> {
        events(relayer)
            .into_iter()
            .filter_map(|event| match event {
                RTCTurnRelayEventOut::LocalIceCandidate(candidate) => Some(candidate),
                _ => None,
            })
            .collect()
    }

    fn priority_of(candidate: &RTCIceCandidateInit) -> u32 {
        rtc::ice::candidate::unmarshal_candidate(&candidate.candidate)
            .expect("a parsable candidate")
            .priority()
    }

    /// RFC 8445 §5.1.2.1: candidates of one type for a component MUST each have their own
    /// local preference. Two relays over UDP, one per local address, rank apart, the first
    /// keeping 65535; a later gathering that reports them again keeps their priorities.
    #[test]
    fn relays_over_one_link_each_get_their_own_local_preference() {
        let second_local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50001);
        let mut relayer = turn_relayer_with(vec![local_udp_addr(), second_local], &[&udp_url()]);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let candidates = allocate_every_udp_client(&mut relayer);
        let mut priorities: Vec<u32> = candidates.iter().map(priority_of).collect();
        priorities.sort_unstable();
        assert_eq!(priorities, [(65534 << 8) + 255, (65535 << 8) + 255]);
        assert_eq!(relayer.state(), RTCIceGatheringState::Complete);

        let by_address = |candidates: &[RTCIceCandidateInit]| {
            let mut ranked: Vec<(String, u32)> = candidates
                .iter()
                .map(|candidate| (candidate.candidate.clone(), priority_of(candidate)))
                .collect();
            ranked.sort();
            ranked
        };
        relayer.begin_gather().expect("gather again");
        assert_eq!(
            by_address(&relay_candidates(&mut relayer)),
            by_address(&candidates)
        );
    }

    /// A link's relays take its band from the top down, one preference each, and never reach
    /// the next link's band, however many there are.
    #[test]
    fn relay_ranks_stay_in_their_links_band() {
        let mut ranks = RelayRanks::default();
        let udp: Vec<u32> = (0..3)
            .map(|_| ranks.next_priority(ServerLink::Udp))
            .collect();
        assert_eq!(
            udp,
            [(65535 << 8) + 255, (65534 << 8) + 255, (65533 << 8) + 255]
        );
        assert_eq!(ranks.next_priority(ServerLink::Tcp), (64535 << 8) + 255);
        let last_udp = (0..2000)
            .map(|_| ranks.next_priority(ServerLink::Udp))
            .last()
            .unwrap();
        assert_eq!(last_udp, (64536 << 8) + 255, "the bottom of the UDP band");
        assert!(last_udp > (64535 << 8) + 255);
    }

    /// A reconfiguration forgets the connects in flight; an outcome for one of them, success
    /// or failure, must neither build a client nor report anything.
    #[cfg(feature = "turn-tls-test-support")]
    #[test]
    fn an_outcome_after_reconfiguration_is_discarded() {
        use crate::peer_connection::transport::turn_stream::TurnTlsHandshakeError;
        let url = "turns:turn.example.com:3478?transport=tcp";
        let gathering = || {
            let mut relayer = tcp_relayer(url).with_turn_tls(test_turn_tls());
            gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
            let id = connect_id(&mut relayer);
            relayer.update_configuration(vec![], RTCIceTransportPolicy::Relay);
            (relayer, id)
        };
        let outcomes = [
            Ok(tcp_tuple()),
            Err(TurnStreamConnectError::Tls {
                local: tcp_tuple().local_addr,
                error: TurnTlsHandshakeError::TimedOut,
            }),
        ];
        for outcome in outcomes {
            let (mut relayer, stale_id) = gathering();
            assert_eq!(relayer.on_tcp_connected(stale_id, outcome).unwrap(), None);
            assert!(!relayer.has_clients());
            let after = events(&mut relayer);
            assert!(candidate_errors(&after).is_empty(), "{after:?}");
            assert!(
                !after
                    .iter()
                    .any(|e| matches!(e, RTCTurnRelayEventOut::TurnGatheringComplete)),
                "{after:?}"
            );
        }
    }

    /// `turn:` over UDP and TCP and `turns:` gather side by side: each gets its own client.
    #[cfg(feature = "turn-tls-test-support")]
    #[test]
    fn turn_and_turns_servers_gather_together() {
        let tls_url = "turns:turn.example.com:3478?transport=tcp";
        let mut relayer =
            turn_relayer_with(vec![local_udp_addr()], &[&udp_url(), &tcp_url(), tls_url])
                .with_turn_tls(test_turn_tls());
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let connects: Vec<(TurnStreamConnectId, bool)> = events(&mut relayer)
            .into_iter()
            .filter_map(|event| match event {
                RTCTurnRelayEventOut::ConnectTcp { id, protection, .. } => {
                    Some((id, matches!(protection, TurnStreamProtection::Tls { .. })))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            connects.iter().map(|(_, tls)| *tls).collect::<Vec<_>>(),
            [false, true],
            "one plain and one TLS connection"
        );
        let tuples = [
            tcp_tuple(),
            FourTuple::new(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40002),
                turn_server(),
            ),
        ];
        for ((id, _), tuple) in connects.into_iter().zip(tuples) {
            assert_eq!(
                relayer.on_tcp_connected(id, Ok(tuple)).unwrap(),
                Some(tuple)
            );
        }
        assert_eq!(relayer.clients.len(), 3, "a UDP, a TCP and a TLS client");
        assert_eq!(relayer.state(), RTCIceGatheringState::Gathering);
    }

    /// Beside an established UDP client, a credential-only change re-signs rather than
    /// regathers. A TCP connect still in flight is a client still mid-Allocate, and must not
    /// then come up on the old password: those are regathered, never re-signed.
    #[test]
    fn a_credential_change_during_a_tcp_connect_is_not_applied_to_the_old_credentials() {
        futures::executor::block_on(async {
            let udp_url = format!("turn:{}?transport=udp", turn_server());
            let tcp_url = format!("turn:{}?transport=tcp", turn_server());
            let servers = |credential: &str| {
                vec![
                    RTCIceServer::default()
                        .with_urls(vec![udp_url.clone(), tcp_url.clone()])
                        .with_username("user".to_owned())
                        .with_credential(credential.to_owned()),
                ]
            };
            let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
            let mut relayer = RTCTurnRelayer::new(
                vec![local_addr],
                servers("pass"),
                RTCIceTransportPolicy::Relay,
                None,
                crate::runtime::default_runtime().expect("test requires a runtime feature"),
                rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
            );
            relayer.gather().await.expect("gather");
            let id = connect_id(&mut relayer);

            // Bring the UDP client's allocation up: 401, the signed retry, success.
            let answer = |relayer: &mut RTCTurnRelayer, response: StunMessage| {
                relayer
                    .handle_read(tagged(local_addr, turn_server(), &response.raw))
                    .expect("the relayer takes its answer");
            };
            let first = relayer.poll_write().expect("the UDP Allocate");
            let mut request = StunMessage::new();
            request.raw = first.message.to_vec();
            request.decode().unwrap();
            answer(
                &mut relayer,
                build_turn_allocate_unauthorized(request.transaction_id),
            );
            let retry = relayer.poll_write().expect("the signed Allocate");
            request.raw = retry.message.to_vec();
            request.decode().unwrap();
            let mut success = StunMessage::new();
            success
                .build(&[
                    Box::new(request.transaction_id),
                    Box::new(MessageType::new(
                        rtc::stun::message::METHOD_ALLOCATE,
                        CLASS_SUCCESS_RESPONSE,
                    )),
                    Box::new(rtc::turn::proto::relayaddr::RelayedAddress::default()
.with_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
.with_port(49999)),
                    Box::new(rtc::turn::proto::lifetime::Lifetime::new(
                        std::time::Duration::from_secs(600),
                    )),
                    // A TURN client only accepts a response signed with its own credentials.
                    Box::new(
                        rtc::stun::integrity::MessageIntegrity::new_long_term_integrity_with_provider(
                            "user".to_owned(),
                            "webrtc.rs".to_owned(),
                            "pass".to_owned(),
                            rtc::crypto::default_provider().unwrap().crypto(),
                        )
                        .unwrap(),
                    ),
                ])
                .unwrap();
            answer(&mut relayer, success);
            let _ = events(&mut relayer);
            assert!(
                relayer
                    .contains_local_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 49999))
            );

            relayer.update_configuration(servers("rotated"), RTCIceTransportPolicy::Relay);
            assert_eq!(
                relayer.on_tcp_connected(id, Ok(tcp_tuple())).unwrap(),
                None,
                "a client built from that connect would carry the old password"
            );
        });
    }

    /// Reconfiguring away from a server lets go of its connection, for the host to close.
    #[test]
    fn a_reconfiguration_releases_the_tcp_connection() {
        futures::executor::block_on(async {
            let mut relayer = tcp_relayer(&format!("turn:{}?transport=tcp", turn_server()));
            relayer.gather().await.expect("gather");
            let id = connect_id(&mut relayer);
            relayer.on_tcp_connected(id, Ok(tcp_tuple())).unwrap();

            relayer.update_configuration(vec![], RTCIceTransportPolicy::All);
            assert_eq!(relayer.take_released_tcp_streams(), vec![tcp_tuple()]);
            assert!(relayer.take_released_tcp_streams().is_empty(), "once only");
        });
    }

    /// A released connection that still carries the allocation's Refresh(LIFETIME=0) is not
    /// handed back until that Refresh has been written: the host stops writing to it the
    /// moment it is handed back, and the release would be lost.
    #[test]
    fn a_released_connection_waits_for_its_refresh_to_go_out() {
        futures::executor::block_on(async {
            let mut relayer = tcp_relayer(&format!("turn:{}?transport=tcp", turn_server()));
            relayer.gather().await.expect("gather");
            let id = connect_id(&mut relayer);
            relayer.on_tcp_connected(id, Ok(tcp_tuple())).unwrap();
            while relayer.poll_write().is_some() {}

            // What remove_client queues for a live allocation: one message, on this connection.
            let mut refresh = tagged(tcp_tuple().local_addr, turn_server(), &[0x00, 0x04]);
            refresh.transport.transport_protocol = TransportProtocol::TCP;
            relayer.retirement_wouts.push_back(refresh);
            relayer.update_configuration(vec![], RTCIceTransportPolicy::All);

            assert!(
                relayer.take_released_tcp_streams().is_empty(),
                "held while its Refresh is queued"
            );
            let sent = relayer.poll_write().expect("the Refresh goes out first");
            assert_eq!(FourTuple::from(&sent.transport), tcp_tuple());
            assert_eq!(relayer.take_released_tcp_streams(), vec![tcp_tuple()]);
        });
    }

    fn candidate_errors(events: &[RTCTurnRelayEventOut]) -> Vec<&RTCPeerConnectionIceErrorEvent> {
        events
            .iter()
            .filter_map(|event| match event {
                RTCTurnRelayEventOut::IceCandidateError(error) => Some(error),
                _ => None,
            })
            .collect()
    }

    /// The one candidate error in `events`, failing the test unless there is exactly one.
    fn only_candidate_error(events: &[RTCTurnRelayEventOut]) -> RTCPeerConnectionIceErrorEvent {
        match candidate_errors(events).as_slice() {
            [error] => (*error).clone(),
            other => panic!("expected one candidate error, got {other:?} in {events:?}"),
        }
    }

    fn udp_url() -> String {
        format!("turn:{}?transport=udp", turn_server())
    }

    fn tcp_url() -> String {
        format!("turn:{}?transport=tcp", turn_server())
    }

    fn local_udp_addr() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000)
    }

    fn turn_relayer_with(local_addrs: Vec<SocketAddr>, urls: &[&str]) -> RTCTurnRelayer {
        RTCTurnRelayer::new(
            local_addrs,
            vec![
                RTCIceServer::default()
                    .with_urls(urls.iter().map(|url| (*url).to_owned()).collect())
                    .with_username("user".to_owned())
                    .with_credential("pass".to_owned()),
            ],
            RTCIceTransportPolicy::Relay,
            None,
            crate::runtime::default_runtime().expect("test requires a runtime feature"),
            rtc::crypto::default_provider().expect("a built-in crypto provider for tests"),
        )
    }

    /// Starts gathering and answers the resolution with `resolution` for every server.
    fn gather_resolving_to(relayer: &mut RTCTurnRelayer, resolution: fn() -> Resolution) {
        if let Some(request) = relayer.begin_gather().expect("begin gathering") {
            let resolutions = request.server_addrs.iter().map(|_| resolution()).collect();
            relayer
                .finish_gather(request.id, resolutions)
                .expect("finish gathering");
        }
    }

    fn decoded(raw: &[u8]) -> StunMessage {
        let mut msg = StunMessage::new();
        msg.raw = raw.to_vec();
        msg.decode().expect("decode a STUN message");
        msg
    }

    /// Builds `setters` into a message, signed with the test credentials.
    fn build_signed(setters: Vec<Box<dyn rtc::stun::message::Setter>>) -> StunMessage {
        use rtc::stun::message::Setter;
        let mut msg = StunMessage::new();
        msg.build(&setters).expect("build a STUN message");
        let provider = rtc::crypto::default_provider().unwrap();
        rtc::stun::integrity::MessageIntegrity::new_long_term_integrity_with_provider(
            "user".to_owned(),
            "webrtc.rs".to_owned(),
            "pass".to_owned(),
            provider.crypto(),
        )
        .unwrap()
        .add_to(&mut msg)
        .expect("sign the STUN message");
        msg
    }

    /// An Allocate error response carrying ERROR-CODE `code`, signed when `signed`.
    fn allocate_rejection(transaction_id: TransactionId, code: u16, signed: bool) -> StunMessage {
        let setters: Vec<Box<dyn rtc::stun::message::Setter>> = vec![
            Box::new(transaction_id),
            Box::new(MessageType::new(
                rtc::stun::message::METHOD_ALLOCATE,
                CLASS_ERROR_RESPONSE,
            )),
            Box::new(
                rtc::stun::error_code::ErrorCodeAttribute::default()
                    .with_code(rtc::stun::error_code::ErrorCode::new(code))
                    .with_reason(b"rejected".to_vec()),
            ),
        ];
        if signed {
            return build_signed(setters);
        }
        let mut msg = StunMessage::new();
        msg.build(&setters).expect("build an Allocate rejection");
        msg
    }

    /// A signed Allocate success response; with `relayed`, it carries that relayed address.
    fn allocate_success(transaction_id: TransactionId, relayed: Option<SocketAddr>) -> StunMessage {
        let mut setters: Vec<Box<dyn rtc::stun::message::Setter>> = vec![
            Box::new(transaction_id),
            Box::new(MessageType::new(
                rtc::stun::message::METHOD_ALLOCATE,
                CLASS_SUCCESS_RESPONSE,
            )),
        ];
        if let Some(relayed) = relayed {
            setters.push(Box::new(
                rtc::turn::proto::relayaddr::RelayedAddress::default()
                    .with_ip(relayed.ip())
                    .with_port(relayed.port()),
            ));
        }
        setters.push(Box::new(rtc::turn::proto::lifetime::Lifetime::new(
            Duration::from_secs(600),
        )));
        build_signed(setters)
    }

    /// Answers the 401 challenge on `transport` and returns the signed Allocate retry.
    fn pass_the_challenge(
        relayer: &mut RTCTurnRelayer,
        transport: TransportContext,
    ) -> StunMessage {
        let request = decoded(&relayer.poll_write().expect("an Allocate").message);
        let challenge = build_turn_allocate_unauthorized(request.transaction_id);
        relayer
            .handle_read(reply_on(transport, &challenge.raw))
            .expect("the relayer takes the challenge");
        decoded(&relayer.poll_write().expect("the signed Allocate").message)
    }

    fn reply_on(transport: TransportContext, raw: &[u8]) -> TaggedBytesMut {
        TaggedBytesMut::new(
            Instant::now(), // Exemption: usage in #test code
            transport,
            BytesMut::from(raw),
        )
    }

    fn udp_transport(local_addr: SocketAddr) -> TransportContext {
        TransportContext::new(local_addr, turn_server(), TransportProtocol::UDP)
    }

    fn tcp_transport() -> TransportContext {
        TransportContext::new(
            tcp_tuple().local_addr,
            tcp_tuple().peer_addr,
            TransportProtocol::TCP,
        )
    }

    fn tcp_key() -> FiveTuple {
        FiveTuple::from(&tcp_transport())
    }

    /// A TCP relayer whose one connect has succeeded and whose Allocate is in flight.
    fn connected_tcp_relayer() -> RTCTurnRelayer {
        let mut relayer = tcp_relayer(&tcp_url());
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let id = connect_id(&mut relayer);
        relayer
            .on_tcp_connected(id, Ok(tcp_tuple()))
            .expect("a client over the connection");
        relayer
    }

    /// A TCP relayer whose allocation over the returned connection is up.
    pub(crate) fn tcp_relayer_with_allocation() -> (RTCTurnRelayer, FourTuple) {
        let mut relayer = connected_tcp_relayer();
        let retry = pass_the_challenge(&mut relayer, tcp_transport());
        let relayed = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 49999);
        let success = allocate_success(retry.transaction_id, Some(relayed));
        relayer
            .handle_read(reply_on(tcp_transport(), &success.raw))
            .expect("the relayer takes the Allocate success");
        let _ = events(&mut relayer);
        assert!(relayer.contains_local_addr(relayed), "the allocation is up");
        (relayer, tcp_tuple())
    }

    fn invalid_url_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = turn_relayer_with(
            vec![local_udp_addr()],
            &["stun:127.0.0.1:3478", "turn:127.0.0.1:notaport"],
        );
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        events(&mut relayer)
    }

    fn unknown_transport_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer("turn:127.0.0.1:3478?transport=sctp");
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        events(&mut relayer)
    }

    fn dns_failure_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer("turn:turn.example.com:3478?transport=udp");
        gather_resolving_to(&mut relayer, || {
            Resolution::Failed(std::io::Error::from(std::io::ErrorKind::NotFound))
        });
        events(&mut relayer)
    }

    fn dns_timeout_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer("turn:turn.example.com:3478?transport=tcp");
        gather_resolving_to(&mut relayer, || Resolution::TimedOut);
        events(&mut relayer)
    }

    fn connect_outcome_events(error: TurnStreamConnectError) -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer(&tcp_url());
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let id = connect_id(&mut relayer);
        assert_eq!(relayer.on_tcp_connected(id, Err(error)).unwrap(), None);
        events(&mut relayer)
    }

    fn refused_connect_events() -> Vec<RTCTurnRelayEventOut> {
        connect_outcome_events(TurnStreamConnectError::Connect(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused,
        )))
    }

    fn connect_timeout_events() -> Vec<RTCTurnRelayEventOut> {
        connect_outcome_events(TurnStreamConnectError::ConnectTimedOut)
    }

    fn stream_closed_while_allocating_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = connected_tcp_relayer();
        let _ = relayer.poll_write();
        relayer
            .handle_event(RTCTurnRelayEventIn::StreamClosed(tcp_key()))
            .unwrap();
        events(&mut relayer)
    }

    fn rejected_allocate_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer(&udp_url());
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let transport = udp_transport(local_udp_addr());
        let retry = pass_the_challenge(&mut relayer, transport);
        let rejection = allocate_rejection(retry.transaction_id, 486, true);
        relayer
            .handle_read(reply_on(transport, &rejection.raw))
            .unwrap();
        events(&mut relayer)
    }

    fn anonymous_rejection_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer(&udp_url());
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let request = decoded(&relayer.poll_write().expect("an Allocate").message);
        let rejection = allocate_rejection(request.transaction_id, 403, false);
        relayer
            .handle_read(reply_on(udp_transport(local_udp_addr()), &rejection.raw))
            .unwrap();
        events(&mut relayer)
    }

    fn allocate_timeout_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer(&udp_url());
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let mut seen = vec![];
        for _ in 0..16 {
            while relayer.poll_write().is_some() {}
            seen.extend(events(&mut relayer));
            match relayer.poll_timeout() {
                Some(deadline) => relayer.handle_timeout(deadline).expect("handle_timeout"),
                None => break,
            }
        }
        seen
    }

    fn malformed_allocate_success_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer(&udp_url());
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let transport = udp_transport(local_udp_addr());
        let retry = pass_the_challenge(&mut relayer, transport);
        let success = allocate_success(retry.transaction_id, None);
        assert!(
            relayer
                .handle_read(reply_on(transport, &success.raw))
                .is_err(),
            "the client cannot read a success without a relayed address"
        );
        events(&mut relayer)
    }

    fn tuple_collision_events() -> Vec<RTCTurnRelayEventOut> {
        let url = tcp_url();
        let mut relayer = turn_relayer_with(vec![local_udp_addr()], &[&url, &url]);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let ids: Vec<TurnStreamConnectId> = events(&mut relayer)
            .into_iter()
            .filter_map(|event| match event {
                RTCTurnRelayEventOut::ConnectTcp { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2, "one connect per configured server");
        assert_eq!(
            relayer.on_tcp_connected(ids[0], Ok(tcp_tuple())).unwrap(),
            Some(tcp_tuple())
        );
        assert_eq!(
            relayer.on_tcp_connected(ids[1], Ok(tcp_tuple())).unwrap(),
            None
        );
        let _ = relayer.poll_write();
        relayer
            .handle_event(RTCTurnRelayEventIn::StreamClosed(tcp_key()))
            .unwrap();
        events(&mut relayer)
    }

    fn unbuildable_client_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer(&tcp_url());
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let id = connect_id(&mut relayer);
        let mismatched = FourTuple::new(
            tcp_tuple().local_addr,
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 3478),
        );
        assert!(relayer.on_tcp_connected(id, Ok(mismatched)).is_err());
        events(&mut relayer)
    }

    fn no_matching_family_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer("turn:turn.example.com:3478?transport=udp");
        gather_resolving_to(&mut relayer, || {
            Resolution::Resolved(vec![SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 3478)])
        });
        events(&mut relayer)
    }

    fn empty_resolution_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = tcp_relayer("turn:turn.example.com:3478?transport=tcp");
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![]));
        events(&mut relayer)
    }

    fn no_udp_socket_events() -> Vec<RTCTurnRelayEventOut> {
        let mut relayer = turn_relayer_with(vec![], &[&udp_url()]);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        events(&mut relayer)
    }

    fn write_failure_while_allocating_events(
        transport: TransportProtocol,
    ) -> Vec<RTCTurnRelayEventOut> {
        let (mut relayer, key) = match transport {
            TransportProtocol::UDP => {
                let mut relayer = tcp_relayer(&udp_url());
                gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
                (relayer, FiveTuple::from(&udp_transport(local_udp_addr())))
            }
            _ => (connected_tcp_relayer(), tcp_key()),
        };
        let _ = relayer.poll_write();
        relayer
            .handle_event(RTCTurnRelayEventIn::SocketWriteFailure(key))
            .unwrap();
        events(&mut relayer)
    }

    #[test]
    fn an_invalid_turn_url_reports_unsupported_server_url() {
        let error = only_candidate_error(&invalid_url_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::UnsupportedServerUrl)
        );
        assert_eq!(error.url, "turn:127.0.0.1:notaport");
        assert_eq!((error.address.as_str(), error.port), ("", 0));
    }

    #[test]
    fn a_turn_url_with_an_unknown_transport_reports_unsupported_server_url() {
        let error = only_candidate_error(&unknown_transport_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::UnsupportedServerUrl)
        );
        assert_eq!(error.url, "turn:127.0.0.1:3478?transport=sctp");
    }

    #[test]
    fn a_dns_failure_reports_resolve_failed() {
        let error = only_candidate_error(&dns_failure_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::ResolveFailed)
        );
        assert_eq!(error.url, "turn:turn.example.com:3478?transport=udp");
        assert_eq!((error.address.as_str(), error.port), ("", 0));
    }

    #[test]
    fn a_dns_timeout_reports_resolve_timed_out() {
        let error = only_candidate_error(&dns_timeout_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::ResolveTimedOut)
        );
        assert_eq!(error.url, "turn:turn.example.com:3478?transport=tcp");
        assert_eq!((error.address.as_str(), error.port), ("", 0));
    }

    #[test]
    fn a_server_with_no_address_in_a_local_family_reports_resolve_failed() {
        for events in [no_matching_family_events(), empty_resolution_events()] {
            let error = only_candidate_error(&events);
            assert_eq!(
                error.cause(),
                Some(RTCIceCandidateErrorCause::ResolveFailed)
            );
            assert!(
                error.url.starts_with("turn:turn.example.com:3478"),
                "{error:?}"
            );
            assert_eq!((error.address.as_str(), error.port), ("", 0));
        }
    }

    #[test]
    fn a_udp_server_with_no_udp_socket_reports_unsupported_server_url() {
        let error = only_candidate_error(&no_udp_socket_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::UnsupportedServerUrl)
        );
        assert_eq!(error.url, udp_url());
    }

    #[test]
    fn a_refused_tcp_connect_reports_connect_failed() {
        let error = only_candidate_error(&refused_connect_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::ConnectFailed)
        );
        assert_eq!(error.url, tcp_url());
        assert_eq!((error.address.as_str(), error.port), ("", 0));
        assert_eq!(error.error_code, 701);
    }

    #[test]
    fn a_tcp_connect_past_its_deadline_reports_connect_timed_out() {
        let error = only_candidate_error(&connect_timeout_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::ConnectTimedOut)
        );
        assert_eq!(error.url, tcp_url());
        assert_eq!((error.address.as_str(), error.port), ("", 0));
    }

    #[test]
    fn a_stream_closed_before_allocation_reports_connection_closed() {
        let error = only_candidate_error(&stream_closed_while_allocating_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::ConnectionClosed)
        );
        assert_eq!(error.url, tcp_url());
        assert_eq!(
            (error.address.as_str(), error.port),
            ("127.0.0.1", tcp_tuple().local_addr.port())
        );
    }

    #[test]
    fn a_failed_write_before_allocation_reports_the_lost_server() {
        let udp = only_candidate_error(&write_failure_while_allocating_events(
            TransportProtocol::UDP,
        ));
        assert_eq!(udp.cause(), Some(RTCIceCandidateErrorCause::ConnectFailed));
        assert_eq!(udp.url, udp_url());
        assert_eq!(udp.port, local_udp_addr().port());
        let tcp = only_candidate_error(&write_failure_while_allocating_events(
            TransportProtocol::TCP,
        ));
        assert_eq!(
            tcp.cause(),
            Some(RTCIceCandidateErrorCause::ConnectionClosed)
        );
        assert_eq!(tcp.url, tcp_url());
        assert_eq!(tcp.port, tcp_tuple().local_addr.port());
    }

    #[test]
    fn a_rejected_allocate_reports_the_stun_code() {
        let error = only_candidate_error(&rejected_allocate_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::AllocationRejected(
                rtc::stun::error_code::ErrorCode::new(486)
            ))
        );
        assert_eq!(error.error_code, 486);
        assert_eq!(error.error_text, "rejected", "the server's reason phrase");
        assert_eq!(error.url, udp_url());
    }

    /// A rejection without a reason phrase keeps the cause's description, so the event still
    /// says what went wrong.
    #[test]
    fn a_rejection_without_a_reason_phrase_keeps_the_description() {
        let mut relayer = tcp_relayer(&udp_url());
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let transport = udp_transport(local_udp_addr());
        let retry = pass_the_challenge(&mut relayer, transport);
        let rejection = build_signed(vec![
            Box::new(retry.transaction_id),
            Box::new(MessageType::new(
                rtc::stun::message::METHOD_ALLOCATE,
                CLASS_ERROR_RESPONSE,
            )),
            Box::new(
                rtc::stun::error_code::ErrorCodeAttribute::default()
                    .with_code(rtc::stun::error_code::ErrorCode::new(486)),
            ),
        ]);
        relayer
            .handle_read(reply_on(transport, &rejection.raw))
            .unwrap();
        let error = only_candidate_error(&events(&mut relayer));
        let cause = RTCIceCandidateErrorCause::AllocationRejected(
            rtc::stun::error_code::ErrorCode::new(486),
        );
        assert_eq!(error.cause(), Some(cause));
        assert_eq!(error.error_text, cause.error_text());
    }

    #[test]
    fn an_allocate_that_times_out_reports_allocation_timed_out() {
        let error = only_candidate_error(&allocate_timeout_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::AllocationTimedOut)
        );
        assert_eq!(
            error.error_text,
            RTCIceCandidateErrorCause::AllocationTimedOut.error_text()
        );
        assert_eq!(error.url, udp_url());
        assert_eq!(error.port, local_udp_addr().port());
    }

    #[test]
    fn a_udp_server_that_rejects_reports_its_local_address() {
        let error = only_candidate_error(&anonymous_rejection_events());
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::AllocationRejected(
                rtc::stun::error_code::ErrorCode::new(403)
            ))
        );
        assert_eq!(
            (error.address.as_str(), error.port),
            ("127.0.0.1", local_udp_addr().port())
        );
    }

    #[test]
    fn an_allocate_success_the_client_cannot_read_reports_internal() {
        let error = only_candidate_error(&malformed_allocate_success_events());
        assert_eq!(error.cause(), Some(RTCIceCandidateErrorCause::Internal));
        assert_eq!(error.url, udp_url());
        assert_eq!(error.port, local_udp_addr().port());
    }

    #[test]
    fn a_colliding_connection_reports_internal() {
        let error = only_candidate_error(&tuple_collision_events());
        assert_eq!(error.cause(), Some(RTCIceCandidateErrorCause::Internal));
        assert_eq!(error.url, tcp_url());
        assert_eq!(error.port, tcp_tuple().local_addr.port());
    }

    #[test]
    fn a_client_that_cannot_be_built_reports_internal() {
        let error = only_candidate_error(&unbuildable_client_events());
        assert_eq!(error.cause(), Some(RTCIceCandidateErrorCause::Internal));
        assert_eq!(error.url, tcp_url());
        assert_eq!(error.port, tcp_tuple().local_addr.port());
    }

    #[test]
    fn every_failure_completes_gathering() {
        let scenarios: Vec<(&str, Vec<RTCTurnRelayEventOut>)> = vec![
            ("invalid url", invalid_url_events()),
            ("unknown transport", unknown_transport_events()),
            ("dns failure", dns_failure_events()),
            ("dns timeout", dns_timeout_events()),
            ("no matching family", no_matching_family_events()),
            ("empty resolution", empty_resolution_events()),
            ("no udp socket", no_udp_socket_events()),
            ("refused connect", refused_connect_events()),
            ("connect timeout", connect_timeout_events()),
            ("stream closed", stream_closed_while_allocating_events()),
            (
                "udp write failure",
                write_failure_while_allocating_events(TransportProtocol::UDP),
            ),
            (
                "tcp write failure",
                write_failure_while_allocating_events(TransportProtocol::TCP),
            ),
            ("rejected allocate", rejected_allocate_events()),
            ("anonymous rejection", anonymous_rejection_events()),
            ("allocate timeout", allocate_timeout_events()),
            ("malformed success", malformed_allocate_success_events()),
            ("tuple collision", tuple_collision_events()),
            ("unbuildable client", unbuildable_client_events()),
        ];
        for (name, events) in scenarios {
            let completions: Vec<usize> = events
                .iter()
                .enumerate()
                .filter(|(_, event)| matches!(event, RTCTurnRelayEventOut::TurnGatheringComplete))
                .map(|(index, _)| index)
                .collect();
            let error = events
                .iter()
                .position(|event| matches!(event, RTCTurnRelayEventOut::IceCandidateError(_)));
            assert_eq!(completions.len(), 1, "{name}: {events:?}");
            assert!(
                error.is_some_and(|error| error < completions[0]),
                "{name}: the candidate error precedes completion: {events:?}"
            );
        }
    }

    #[test]
    fn a_url_reports_at_most_one_error_per_gathering() {
        let second_local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50001);
        let mut relayer = turn_relayer_with(vec![local_udp_addr(), second_local], &[&udp_url()]);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let requests: Vec<TaggedBytesMut> = std::iter::from_fn(|| relayer.poll_write()).collect();
        assert_eq!(requests.len(), 2, "one Allocate per local socket");
        for request in requests {
            let rejection =
                allocate_rejection(decoded(&request.message).transaction_id, 403, false);
            relayer
                .handle_read(reply_on(request.transport, &rejection.raw))
                .unwrap();
        }
        let events = events(&mut relayer);
        let error = only_candidate_error(&events);
        assert_eq!(error.url, udp_url());
        assert!(matches!(
            events.last(),
            Some(RTCTurnRelayEventOut::TurnGatheringComplete)
        ));
        assert!(matches!(
            events.first(),
            Some(RTCTurnRelayEventOut::IceCandidateError(_))
        ));
    }

    #[test]
    fn a_new_gathering_reports_the_same_url_again() {
        let url = "turn:127.0.0.1:3478?transport=sctp";
        let mut relayer = tcp_relayer(url);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        assert_eq!(only_candidate_error(&events(&mut relayer)).url, url);
        let servers = relayer.ice_servers.clone();
        relayer.update_configuration(servers, RTCIceTransportPolicy::Relay);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        assert_eq!(only_candidate_error(&events(&mut relayer)).url, url);
    }

    /// A relayer whose UDP server allocated and whose TCP server closed its stream before
    /// allocating, with that first gathering's events.
    fn half_failed_gathering() -> (RTCTurnRelayer, Vec<RTCTurnRelayEventOut>) {
        let mut relayer = turn_relayer_with(vec![local_udp_addr()], &[&udp_url(), &tcp_url()]);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let id = connect_id(&mut relayer);
        let retry = pass_the_challenge(&mut relayer, udp_transport(local_udp_addr()));
        let relayed = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 60000);
        let success = allocate_success(retry.transaction_id, Some(relayed));
        relayer
            .handle_read(reply_on(udp_transport(local_udp_addr()), &success.raw))
            .unwrap();
        relayer
            .on_tcp_connected(id, Ok(tcp_tuple()))
            .expect("a client over the connection");
        relayer
            .handle_event(RTCTurnRelayEventIn::StreamClosed(tcp_key()))
            .unwrap();
        let first = events(&mut relayer);
        (relayer, first)
    }

    /// The kinds of `events`, in order, so a test can assert their sequence.
    fn kinds(events: &[RTCTurnRelayEventOut]) -> Vec<&'static str> {
        events
            .iter()
            .map(|event| match event {
                RTCTurnRelayEventOut::IceCandidateError(_) => "error",
                RTCTurnRelayEventOut::LocalIceCandidate(_) => "candidate",
                RTCTurnRelayEventOut::TurnGatheringComplete => "complete",
                RTCTurnRelayEventOut::ConnectTcp { .. } => "connect",
            })
            .collect()
    }

    /// A gathering replayed for a new ICE generation, as after an ICE restart, reports the
    /// last gathering's errors once to that generation.
    #[test]
    fn a_replayed_gathering_replays_its_candidate_errors() {
        let (mut relayer, first) = half_failed_gathering();
        let mut first_kinds = kinds(&first);
        assert_eq!(first_kinds.pop(), Some("complete"));
        first_kinds.sort_unstable();
        assert_eq!(first_kinds, ["candidate", "error"]);
        let reported = only_candidate_error(&first);
        assert_eq!(reported.url, tcp_url());
        assert_eq!(
            reported.cause(),
            Some(RTCIceCandidateErrorCause::ConnectionClosed)
        );
        assert_eq!(
            (reported.address.as_str(), reported.port),
            ("127.0.0.1", tcp_tuple().local_addr.port())
        );

        for generation in ["restarted", "restarted again"] {
            relayer.set_ice_generation(Some(generation.to_owned()));
            assert!(relayer.begin_gather().unwrap().is_none());
            let replayed = events(&mut relayer);
            assert_eq!(kinds(&replayed), ["error", "candidate", "complete"]);
            let again = only_candidate_error(&replayed);
            assert_eq!(
                (
                    again.cause(),
                    again.url,
                    again.address,
                    again.port,
                    again.error_code,
                    again.error_text
                ),
                (
                    reported.cause(),
                    reported.url.clone(),
                    reported.address.clone(),
                    reported.port,
                    reported.error_code,
                    reported.error_text.clone()
                )
            );
        }
    }

    /// A renegotiation gathers again for the same ICE generation: its candidates are replayed,
    /// but the application has had the errors, and W3C fires one per URL per gathering.
    #[test]
    fn a_renegotiation_does_not_report_the_errors_again() {
        let (mut relayer, first) = half_failed_gathering();
        assert_eq!(candidate_errors(&first).len(), 1);
        for _ in 0..2 {
            assert!(relayer.begin_gather().unwrap().is_none());
            assert_eq!(kinds(&events(&mut relayer)), ["candidate", "complete"]);
        }
        relayer.set_ice_generation(Some("restarted".to_owned()));
        assert!(relayer.begin_gather().unwrap().is_none());
        assert_eq!(
            kinds(&events(&mut relayer)),
            ["error", "candidate", "complete"]
        );
        assert!(relayer.begin_gather().unwrap().is_none());
        assert_eq!(kinds(&events(&mut relayer)), ["candidate", "complete"]);
    }

    #[test]
    fn a_new_gathering_does_not_replay_the_last_ones_errors() {
        let (mut relayer, _) = half_failed_gathering();
        let mut servers = relayer.ice_servers.clone();
        servers[0].urls = vec![udp_url()];
        relayer.update_configuration(servers, RTCIceTransportPolicy::Relay);
        let releases = std::iter::from_fn(|| relayer.poll_write()).count();
        assert_eq!(releases, 1, "the old allocation's Refresh(0)");
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let retry = pass_the_challenge(&mut relayer, udp_transport(local_udp_addr()));
        let relayed = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 60002);
        let success = allocate_success(retry.transaction_id, Some(relayed));
        relayer
            .handle_read(reply_on(udp_transport(local_udp_addr()), &success.raw))
            .unwrap();
        assert_eq!(kinds(&events(&mut relayer)), ["candidate", "complete"]);
        assert!(relayer.begin_gather().unwrap().is_none());
        assert_eq!(kinds(&events(&mut relayer)), ["candidate", "complete"]);
    }

    #[test]
    fn a_malformed_stun_url_reports_nothing() {
        let mut relayer = turn_relayer_with(vec![local_udp_addr()], &["stun:127.0.0.1:notaport"]);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let events = events(&mut relayer);
        assert_eq!(kinds(&events), ["complete"]);
    }

    #[test]
    fn an_invalid_entry_reports_only_its_turn_urls() {
        for turn in ["turn:127.0.0.1:notaport", "TURNS:127.0.0.1:notaport"] {
            let mut relayer = turn_relayer_with(
                vec![local_udp_addr()],
                &[turn, "stun:127.0.0.1:notaport", "not a url"],
            );
            gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
            let events = events(&mut relayer);
            assert_eq!(kinds(&events), ["error", "complete"]);
            let error = only_candidate_error(&events);
            assert_eq!(error.url, turn);
            assert_eq!(
                error.cause(),
                Some(RTCIceCandidateErrorCause::UnsupportedServerUrl)
            );
        }
    }

    #[test]
    fn a_stream_closed_after_allocation_reports_no_candidate_error() {
        for loss in [
            RTCTurnRelayEventIn::StreamClosed(tcp_key()),
            RTCTurnRelayEventIn::SocketWriteFailure(tcp_key()),
        ] {
            let mut relayer = connected_tcp_relayer();
            let retry = pass_the_challenge(&mut relayer, tcp_transport());
            let relayed = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 60000);
            let success = allocate_success(retry.transaction_id, Some(relayed));
            relayer
                .handle_read(reply_on(tcp_transport(), &success.raw))
                .unwrap();
            let allocated = events(&mut relayer);
            assert!(
                allocated
                    .iter()
                    .any(|event| matches!(event, RTCTurnRelayEventOut::LocalIceCandidate(_))),
                "{allocated:?}"
            );
            relayer.handle_event(loss).unwrap();
            assert!(!relayer.has_clients());
            let after = events(&mut relayer);
            assert!(candidate_errors(&after).is_empty(), "{after:?}");
        }
    }

    #[cfg(not(feature = "turn-tls"))]
    #[test]
    fn a_turns_url_without_the_feature_reports_unsupported_server_url() {
        let url = format!("turns:{}?transport=tcp", turn_server());
        let mut relayer = tcp_relayer(&url);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let events = events(&mut relayer);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RTCTurnRelayEventOut::ConnectTcp { .. })),
            "{events:?}"
        );
        let error = only_candidate_error(&events);
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::UnsupportedServerUrl)
        );
        assert_eq!(error.url, url);
        assert!(matches!(
            events.last(),
            Some(RTCTurnRelayEventOut::TurnGatheringComplete)
        ));
    }

    #[cfg(feature = "turn-tls")]
    #[test]
    fn a_turns_url_without_a_tls_config_reports_tls_not_configured() {
        let url = format!("turns:{}?transport=tcp", turn_server());
        let mut relayer = tcp_relayer(&url);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let events = events(&mut relayer);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RTCTurnRelayEventOut::ConnectTcp { .. })),
            "{events:?}"
        );
        let error = only_candidate_error(&events);
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::TlsNotConfigured)
        );
        assert_eq!(error.url, url);
        assert_eq!((error.address.as_str(), error.port), ("", 0));
        assert!(matches!(
            events.last(),
            Some(RTCTurnRelayEventOut::TurnGatheringComplete)
        ));
    }

    #[cfg(feature = "turn-tls")]
    #[test]
    fn a_turns_url_over_udp_reports_unsupported_server_url() {
        let url = format!("turns:{}?transport=udp", turn_server());
        let mut relayer = tcp_relayer(&url);
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let error = only_candidate_error(&events(&mut relayer));
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::UnsupportedServerUrl)
        );
        assert_eq!(error.url, url);
    }

    #[cfg(feature = "turn-tls-test-support")]
    #[test]
    fn a_turns_host_that_is_not_a_server_name_reports_unsupported_server_url() {
        let url = "turns:-bad.example:5349?transport=tcp";
        let mut relayer = tcp_relayer(url).with_turn_tls(Some(
            rtc::turn::tls::test_support::TestCa::generate().config(),
        ));
        gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
        let events = events(&mut relayer);
        let error = only_candidate_error(&events);
        assert_eq!(
            error.cause(),
            Some(RTCIceCandidateErrorCause::UnsupportedServerUrl)
        );
        assert_eq!(error.url, url);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RTCTurnRelayEventOut::ConnectTcp { .. })),
            "{events:?}"
        );
    }

    #[cfg(feature = "turn-tls-test-support")]
    #[test]
    fn each_tls_connect_failure_reports_its_cause_and_completes_gathering() {
        use crate::peer_connection::transport::turn_stream::TurnTlsHandshakeError;
        use rtc::turn::tls::{TurnTlsClosed, rustls};
        let failures = [
            (
                TurnTlsHandshakeError::Closed(TurnTlsClosed::Protocol(rustls::Error::General(
                    "bad record".to_owned(),
                ))),
                RTCIceCandidateErrorCause::TlsHandshakeFailed,
            ),
            (
                TurnTlsHandshakeError::Closed(TurnTlsClosed::CertificateRejected(
                    rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
                )),
                RTCIceCandidateErrorCause::TlsCertificateRejected,
            ),
            (
                TurnTlsHandshakeError::Closed(TurnTlsClosed::PeerClosed),
                RTCIceCandidateErrorCause::ConnectionClosed,
            ),
            (
                TurnTlsHandshakeError::Stream(std::io::Error::from(
                    std::io::ErrorKind::UnexpectedEof,
                )),
                RTCIceCandidateErrorCause::ConnectionClosed,
            ),
            (
                TurnTlsHandshakeError::TimedOut,
                RTCIceCandidateErrorCause::TlsHandshakeTimedOut,
            ),
        ];
        let url = format!("turns:{}?transport=tcp", turn_server());
        let local = tcp_tuple().local_addr;
        for (error, cause) in failures {
            let mut relayer = tcp_relayer(&url).with_turn_tls(Some(
                rtc::turn::tls::test_support::TestCa::generate().config(),
            ));
            gather_resolving_to(&mut relayer, || Resolution::Resolved(vec![turn_server()]));
            let id = connect_id(&mut relayer);
            let failed = Err(TurnStreamConnectError::Tls { local, error });
            assert_eq!(relayer.on_tcp_connected(id, failed).unwrap(), None);
            let events = events(&mut relayer);
            let reported = only_candidate_error(&events);
            assert_eq!(reported.cause(), Some(cause));
            assert_eq!(reported.url, url);
            assert_eq!(
                (reported.address.as_str(), reported.port),
                ("127.0.0.1", local.port()),
                "a TLS failure happens on a connection, and names its local end"
            );
            assert!(
                matches!(
                    events.last(),
                    Some(RTCTurnRelayEventOut::TurnGatheringComplete)
                ),
                "{events:?}"
            );
        }
    }
}
