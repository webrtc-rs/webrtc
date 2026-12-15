//! TURN relayer for async peer connections.

use super::turn_stream::{
    PendingServer, RelayServerTransport, TurnStreamConnectId, TurnStreamProtection,
};
use super::{Resolution, ResolutionRequest};
use crate::runtime::Runtime;
use log::{debug, error, trace, warn};
use rtc::crypto::RTCCryptoProvider;
use rtc::ice::url::{SchemeType, Url as IceUrl};
use rtc::peer_connection::configuration::{RTCIceServer, RTCIceTransportPolicy};
use rtc::peer_connection::state::RTCIceGatheringState;
use rtc::peer_connection::transport::{
    CandidateConfig, CandidateRelayConfig, RTCIceCandidate, RTCIceCandidateInit,
};
use rtc::sansio::Protocol;
use rtc::shared::error::{Error, Result};
use rtc::shared::{FiveTuple, FourTuple, TaggedBytesMut, TransportContext, TransportProtocol};
use rtc::stun::message::{
    CLASS_ERROR_RESPONSE, CLASS_INDICATION, CLASS_SUCCESS_RESPONSE, Message as StunMessage,
    TransactionId, is_stun_message,
};
use rtc::turn::client::{
    Client as TurnClient, ClientConfig as TurnClientConfig, Event as TurnEvent,
};
use rtc::turn::proto::chandata::ChannelData;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_PENDING_PACKETS_PER_PEER: usize = 64;

/// A TCP connection the host has been asked to open, and what to do once it is.
#[derive(Debug)]
struct PendingTcpConnect {
    url: String,
    username: String,
    password: String,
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
    /// The server allocated `relay`.
    Ready {
        relay: SocketAddr,
        mapped: Option<SocketAddr>,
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
    // RFC 8656 §3.2: TCP and UDP can share both endpoints.
    clients: HashMap<FiveTuple, ManagedTurnClient>,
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
    /// The resolution `begin_gather` handed out and `finish_gather` has yet to receive, with
    /// the TURN URLs it covers, in the same order.
    pending_resolution: Option<(u64, Vec<PendingServer>)>,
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
            clients: HashMap::new(),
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
        }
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

        let keys: Vec<FiveTuple> = self.clients.keys().copied().collect();
        for key in keys {
            self.remove_client(key, true);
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
        result: std::io::Result<FourTuple>,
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
                self.maybe_emit_gathering_complete();
                return Ok(None);
            }
        };
        let key = FiveTuple {
            local_addr: four_tuple.local_addr,
            peer_addr: four_tuple.peer_addr,
            transport_protocol: TransportProtocol::TCP,
        };
        if self.clients.contains_key(&key) {
            warn!(
                "TCP connection {:?} to {} collides with an existing TURN client",
                four_tuple, pending.url
            );
            self.maybe_emit_gathering_complete();
            return Ok(None);
        }

        // Everything from here on is a way out of this function, and the pending entry is
        // already gone: an early `?` would leave gathering waiting for a candidate that is
        // never coming. Each failure settles it first.
        let mut client = match TurnClient::new(
            TurnClientConfig {
                stun_serv_addr: four_tuple.peer_addr.to_string(),
                turn_serv_addr: four_tuple.peer_addr.to_string(),
                local_addr: four_tuple.local_addr,
                // The connection is TCP; rtc-turn still asks for a UDP relay (RFC 8656 §7.1).
                transport_protocol: TransportProtocol::TCP,
                username: pending.username,
                password: pending.password,
                realm: String::new(),
                software: String::new(),
                rto_in_ms: 0,
                allocation_refresh_interval_cap: self.allocation_refresh_interval_cap,
            },
            Arc::clone(&self.crypto_provider),
        ) {
            Ok(client) => client,
            Err(err) => {
                warn!(
                    "TURN client for the connection to {} could not be built: {}",
                    pending.url, err
                );
                self.maybe_emit_gathering_complete();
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
                self.maybe_emit_gathering_complete();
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

    /// Returns how to reach the server `url` names, or `None` (logged) when this relayer cannot.
    fn relay_server_transport(&self, url: &IceUrl) -> Option<RelayServerTransport> {
        if url.is_secure() {
            return self.secure_relay_server_transport(url);
        }
        match url.proto.to_string().as_str() {
            "udp" => Some(RelayServerTransport::Udp),
            "tcp" => Some(RelayServerTransport::Tcp(TurnStreamProtection::Plain)),
            other => {
                warn!(
                    "Skipping TURN url {} with unsupported transport {}",
                    url, other
                );
                None
            }
        }
    }

    /// Returns `None` (logged): this build has no TURN over TLS.
    fn secure_relay_server_transport(&self, url: &IceUrl) -> Option<RelayServerTransport> {
        warn!("Skipping unsupported secure TURN url {}", url);
        None
    }

    /// Start gathering and return the TURN servers that must be resolved before any
    /// allocation can start, if there are any.
    ///
    /// Performs no I/O. The caller resolves the request (off the driver loop) and hands the
    /// outcomes to [`finish_gather`](Self::finish_gather); until then the relayer stays in
    /// `Gathering`.
    pub(crate) fn begin_gather(&mut self) -> Result<Option<ResolutionRequest>> {
        if self.state == RTCIceGatheringState::Gathering {
            return Ok(None);
        }

        if self.state == RTCIceGatheringState::Complete {
            self.emit_existing_candidates()?;
            self.events
                .push_back(RTCTurnRelayEventOut::TurnGatheringComplete);
            return Ok(None);
        }

        self.state = RTCIceGatheringState::Gathering;
        self.pending_resolution = None;

        // Parse and filter every TURN URL before resolving anything, so the lookups run
        // concurrently: one slow or hung resolver bounds the phase by DNS_RESOLUTION_TIMEOUT
        // once instead of stalling it per server. A server entry whose URLs do not validate
        // (e.g. a `turn:` URL without credentials) skips that entry — it must not abort
        // gathering for the remaining servers.
        let mut servers: Vec<PendingServer> = vec![];
        for ice_server in &self.ice_servers {
            let urls = match ice_server.urls() {
                Ok(urls) => urls,
                Err(err) => {
                    warn!(
                        "Skipping ICE server with invalid urls {:?}: {}",
                        ice_server.urls, err
                    );
                    continue;
                }
            };

            for url in urls {
                if !matches!(url.scheme, SchemeType::Turn | SchemeType::Turns) {
                    continue;
                }

                let Some(transport) = self.relay_server_transport(&url) else {
                    continue;
                };

                let server_addr = format!("{}:{}", url.host, url.port);
                servers.push(PendingServer {
                    url,
                    address: server_addr,
                    transport,
                });
            }
        }

        if servers.is_empty() {
            self.complete_if_idle();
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

    /// Finish gathering with the outcomes of the request `begin_gather` returned, in its order:
    /// start an allocation from every local address to each server that resolved. Outcomes for
    /// any other request — one made before a reset — are ignored.
    pub(crate) fn finish_gather(&mut self, id: u64, resolutions: Vec<Resolution>) -> Result<()> {
        let servers = match self.pending_resolution.take() {
            Some((pending_id, servers)) if pending_id == id => servers,
            other => {
                debug!("Ignoring a stale TURN server resolution");
                self.pending_resolution = other;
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
        ) in servers.iter().zip(resolutions)
        {
            let resolved_addrs = match resolution {
                Resolution::Resolved(addrs) => addrs,
                Resolution::Failed(err) => {
                    error!(
                        "Failed to resolve TURN server {}: {}",
                        turn_server_addr, err
                    );
                    continue;
                }
                Resolution::TimedOut => {
                    warn!(
                        "Timed out resolving TURN server {} after {:?}",
                        turn_server_addr,
                        super::DNS_RESOLUTION_TIMEOUT
                    );
                    continue;
                }
            };

            if let RelayServerTransport::Tcp(protection) = transport {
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
                            url: url.to_string(),
                            username: url.username.clone(),
                            password: url.password.clone(),
                        },
                    );
                    self.events.push_back(RTCTurnRelayEventOut::ConnectTcp {
                        id,
                        server,
                        protection: protection.clone(),
                    });
                }
                continue;
            }

            for local_addr in &self.local_addrs {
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

                let key = FiveTuple {
                    transport_protocol: TransportProtocol::UDP,
                    local_addr: *local_addr,
                    peer_addr,
                };
                if self.clients.contains_key(&key) {
                    continue;
                }

                let mut client = TurnClient::new(
                    TurnClientConfig {
                        stun_serv_addr: peer_addr.to_string(),
                        turn_serv_addr: peer_addr.to_string(),
                        local_addr: *local_addr,
                        transport_protocol: TransportProtocol::UDP,
                        username: url.username.clone(),
                        password: url.password.clone(),
                        realm: String::new(),
                        software: String::new(),
                        rto_in_ms: 0,
                        allocation_refresh_interval_cap: self.allocation_refresh_interval_cap,
                    },
                    Arc::clone(&self.crypto_provider),
                )?;

                let allocate_tid = client.allocate(self.runtime.now())?;
                debug!(
                    "TURN allocation started from {} to {} via {}",
                    local_addr, peer_addr, url
                );

                self.clients.insert(
                    key,
                    ManagedTurnClient {
                        client,
                        url: url.to_string(),
                        allocation: Allocation::Pending {
                            allocate_tid,
                            mapped: None,
                        },
                    },
                );
            }
        }

        self.complete_if_idle();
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

    /// With no allocation under way there is nothing left to wait for.
    fn complete_if_idle(&mut self) {
        if self.clients.is_empty() && self.pending_tcp.is_empty() {
            self.state = RTCIceGatheringState::Complete;
            self.events
                .push_back(RTCTurnRelayEventOut::TurnGatheringComplete);
        }
    }

    fn emit_existing_candidates(&mut self) -> Result<()> {
        for managed_client in self.clients.values() {
            if let Allocation::Ready { relay, mapped } = managed_client.allocation {
                self.events
                    .push_back(RTCTurnRelayEventOut::LocalIceCandidate(
                        Self::build_local_candidate(relay, mapped, &managed_client.url)?,
                    ));
            }
        }

        Ok(())
    }

    fn build_local_candidate(
        relay_addr: SocketAddr,
        mapped_addr: Option<SocketAddr>,
        url: &str,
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
        let candidate = CandidateRelayConfig {
            base_config: CandidateConfig {
                network: "udp".to_owned(),
                address: relay_addr.ip().to_string(),
                port: relay_addr.port(),
                component: 1,
                ..Default::default()
            },
            rel_addr: related.ip().to_string(),
            rel_port: related.port(),
            url: Some(url.to_owned()),
        }
        .new_candidate_relay()?;

        let mut candidate_init = RTCIceCandidate::from(&candidate).to_json()?;
        candidate_init.url = Some(url.to_owned());
        Ok(candidate_init)
    }

    fn maybe_emit_gathering_complete(&mut self) {
        if self.state == RTCIceGatheringState::Gathering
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
    fn remove_client(&mut self, key: FiveTuple, release_allocation: bool) {
        if let Some(mut managed_client) = self.clients.remove(&key) {
            // `Client::close` only clears transaction state; the release is `Relay::close`,
            // which queues an authenticated Refresh(LIFETIME=0). Clear the old transactions
            // first, then create and drain the release so the driver sends it on the socket
            // that owns the allocation.
            let _ = managed_client.client.close();
            if let Allocation::Ready {
                relay: relay_addr, ..
            } = managed_client.allocation
            {
                if release_allocation {
                    if let Ok(mut relay) = managed_client.client.relay(relay_addr) {
                        let _ = relay.close(self.runtime.now());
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
                self.released_tcp.push(FourTuple {
                    local_addr: key.local_addr,
                    peer_addr: key.peer_addr,
                });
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
            managed_client.client.handle_read(msg)?;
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
        match evt {
            RTCTurnRelayEventIn::SocketWriteFailure(key)
            | RTCTurnRelayEventIn::StreamClosed(key) => {
                // The socket is already unusable, so a Refresh(0) could not be delivered; the
                // server reclaims this allocation when its lifetime expires.
                self.remove_client(key, false);
                self.maybe_emit_gathering_complete();
            }
        }
        Ok(())
    }

    fn poll_event(&mut self) -> Option<Self::Eout> {
        let keys: Vec<FiveTuple> = self.clients.keys().copied().collect();
        for key in keys {
            let mut allocation_finished = false;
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
                            managed_client.allocation = Allocation::Ready {
                                relay: relay_addr,
                                mapped,
                            };
                            self.relay_addrs.insert(relay_addr, key);
                            local_candidate = Some(Self::build_local_candidate(
                                relay_addr,
                                mapped,
                                &managed_client.url,
                            ));
                            allocation_finished = true;
                        }
                        TurnEvent::AllocateError(tid, err)
                            if managed_client.allocation.is_pending_on(&tid) =>
                        {
                            error!(
                                "TURN allocation failed from {} to {}: {}",
                                key.local_addr, key.peer_addr, err
                            );
                            allocation_finished = true;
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
                                read_msgs.push(TaggedBytesMut {
                                    now: self.runtime.now(),
                                    transport: TransportContext {
                                        local_addr: relay_addr,
                                        peer_addr,
                                        ecn: None,
                                        transport_protocol: TransportProtocol::UDP,
                                    },
                                    message: data,
                                });
                            }
                        }
                        TurnEvent::TransactionTimeout(tid) => {
                            error!("TURN transaction timed out: {:?}", tid);
                            if let Some(pending) = self.pending_permissions.remove(&tid) {
                                self.pending_permission_pairs
                                    .remove(&(pending.relay_addr, pending.peer_addr));
                                pending_drop.push((pending.relay_addr, pending.peer_addr));
                            } else if managed_client.allocation.is_pending_on(&tid) {
                                allocation_finished = true;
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
            if let Some(candidate_result) = local_candidate {
                match candidate_result {
                    Ok(candidate) => {
                        trace!("LocalRelayCandidate {:?}", candidate);
                        self.events
                            .push_back(RTCTurnRelayEventOut::LocalIceCandidate(candidate));
                    }
                    Err(err) => {
                        error!("failed to build relay candidate after allocation: {}", err);
                    }
                }
            }
            if allocation_finished {
                // The client handles authentication challenges internally. A terminal
                // error or timeout leaves no allocation to refresh or release.
                if self
                    .clients
                    .get(&key)
                    .is_some_and(|client| matches!(client.allocation, Allocation::Pending { .. }))
                {
                    self.remove_client(key, false);
                }
                self.maybe_emit_gathering_complete();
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

    fn close(&mut self) -> Result<()> {
        let keys: Vec<FiveTuple> = self.clients.keys().copied().collect();
        for key in keys {
            self.remove_client(key, true);
        }
        Ok(())
    }
}

// A built-in provider is required: these construct real peer connections, and construction
// resolves a provider. The no-built-in configuration is exercised by the provider tests in
// `tests/`, which supply their own.
#[cfg(all(test, any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")))]
mod tests {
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

    fn build_binding_success(transaction_id: TransactionId) -> StunMessage {
        let mut msg = StunMessage::new();
        msg.build(&[
            Box::new(transaction_id),
            Box::new(MessageType::new(
                rtc::stun::message::METHOD_BINDING,
                CLASS_SUCCESS_RESPONSE,
            )),
            Box::new(XorMappedAddress {
                ip: IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)),
                port: 51234,
            }),
        ])
        .expect("failed to build Binding success response");
        msg
    }

    fn tagged(local_addr: SocketAddr, peer_addr: SocketAddr, raw: &[u8]) -> TaggedBytesMut {
        TaggedBytesMut {
            now: Instant::now(), // Exemption: usage in #test code
            transport: TransportContext {
                local_addr,
                peer_addr,
                ecn: None,
                transport_protocol: TransportProtocol::UDP,
            },
            message: BytesMut::from(raw),
        }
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
                vec![RTCIceServer {
                    urls: vec![format!("turn:{}?transport=udp", turn_peer_addr)],
                    username: "user".to_owned(),
                    credential: "pass".to_owned(),
                }],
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
            let msg = TaggedBytesMut {
                now: Instant::now(), // Exemption: usage in #test code
                transport: TransportContext {
                    local_addr,
                    peer_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 3478),
                    ecn: None,
                    transport_protocol: TransportProtocol::UDP,
                },
                message: BytesMut::from(&response.raw[..]),
            };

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
                vec![RTCIceServer {
                    urls: vec![format!("turn:{}?transport=udp", shared_addr)],
                    username: "user".to_owned(),
                    credential: "pass".to_owned(),
                }],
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
                vec![RTCIceServer {
                    urls: vec![format!("turn:{}?transport=udp", shared_addr)],
                    username: "user".to_owned(),
                    credential: "pass".to_owned(),
                }],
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
                vec![RTCIceServer {
                    urls: vec![format!("turn:{}?transport=udp", shared_addr)],
                    username: "user".to_owned(),
                    credential: "pass".to_owned(),
                }],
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
                vec![RTCIceServer {
                    urls: vec![format!("turn:{}?transport=udp", shared_addr)],
                    username: "user".to_owned(),
                    credential: "pass".to_owned(),
                }],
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
            let server = |username: &str, password: &str| RTCIceServer {
                urls: vec![format!("turn:{server_addr}?transport=udp")],
                username: username.into(),
                credential: password.into(),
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
                    Box::new(RelayedAddress {
                        ip: relay_addr.ip(),
                        port: relay_addr.port(),
                    }),
                    Box::new(XorMappedAddress {
                        ip: local_addr.ip(),
                        port: local_addr.port(),
                    }),
                    Box::new(Lifetime(Duration::from_secs(600))),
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
            relayer.close().unwrap();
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
                    RTCIceServer {
                        urls: vec!["turn:127.0.0.1:3479?transport=udp".to_owned()],
                        ..Default::default()
                    },
                    RTCIceServer {
                        urls: vec![format!("turn:{}?transport=udp", valid_addr)],
                        username: "user".to_owned(),
                        credential: "pass".to_owned(),
                    },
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
                RTCIceServer {
                    urls: vec!["turn:blackhole.test:3478?transport=udp".to_owned()],
                    username: "user".to_owned(),
                    credential: "pass".to_owned(),
                },
                RTCIceServer {
                    urls: vec![format!("turn:{}?transport=udp", valid_addr)],
                    username: "user".to_owned(),
                    credential: "pass".to_owned(),
                },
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
                vec![RTCIceServer {
                    urls: vec![format!("turn:{}?transport=udp", turn_server_addr)],
                    username: "user".to_owned(),
                    credential: "pass".to_owned(),
                }],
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
                Box::new(XorMappedAddress {
                    ip: "192.0.2.88".parse().unwrap(),
                    port: 47888,
                }),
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
        )
        .unwrap();
        assert!(candidate.candidate.contains("typ relay raddr :: rport 9"));
    }

    fn tcp_relayer(url: &str) -> RTCTurnRelayer {
        let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
        RTCTurnRelayer::new(
            vec![local_addr],
            vec![RTCIceServer {
                urls: vec![url.to_owned()],
                username: "user".to_owned(),
                credential: "pass".to_owned(),
            }],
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
        FourTuple {
            local_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40001),
            peer_addr: turn_server(),
        }
    }

    fn events(relayer: &mut RTCTurnRelayer) -> Vec<RTCTurnRelayEventOut> {
        std::iter::from_fn(|| relayer.poll_event()).collect()
    }

    /// A plain `turn:` URL is reached over UDP, and `?transport=tcp` over TCP.
    #[test]
    fn relay_transport_is_derived_once_from_the_url() {
        let mut relayer = RTCTurnRelayer::new(
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000)],
            vec![RTCIceServer {
                urls: vec![
                    "turn:h:3478".to_owned(),
                    "turn:h:3478?transport=tcp".to_owned(),
                ],
                username: "user".to_owned(),
                credential: "pass".to_owned(),
            }],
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
                    [RTCTurnRelayEventOut::TurnGatheringComplete]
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
                    Box::new(RelayedAddress {
                        ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                        port: 60000,
                    }),
                    Box::new(Lifetime(Duration::from_secs(600))),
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

            let key = FiveTuple {
                local_addr: tcp_tuple().local_addr,
                peer_addr: tcp_tuple().peer_addr,
                transport_protocol: TransportProtocol::TCP,
            };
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
            assert_eq!(relayer.on_tcp_connected(id, Err(refused)).unwrap(), None);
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
            let mismatched = FourTuple {
                local_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40001),
                peer_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 3478),
            };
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
                vec![RTCIceServer {
                    urls: vec![format!("turn:{}?transport=tcp", turn_server())],
                    username: "user".to_owned(),
                    credential: "pass".to_owned(),
                }],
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

    /// TURN over TLS is the next change; until then `turns:` is skipped as before.
    #[test]
    fn turns_urls_are_still_skipped() {
        futures::executor::block_on(async {
            let mut relayer = tcp_relayer(&format!("turns:{}?transport=tcp", turn_server()));
            relayer.gather().await.expect("gather");
            let events = events(&mut relayer);
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, RTCTurnRelayEventOut::ConnectTcp { .. })),
                "{events:?}"
            );
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, RTCTurnRelayEventOut::TurnGatheringComplete)),
                "{events:?}"
            );
        });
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
                vec![RTCIceServer {
                    urls: vec![udp_url.clone(), tcp_url.clone()],
                    username: "user".to_owned(),
                    credential: credential.to_owned(),
                }]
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
                    Box::new(rtc::turn::proto::relayaddr::RelayedAddress {
                        ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                        port: 49999,
                    }),
                    Box::new(rtc::turn::proto::lifetime::Lifetime(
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
}
