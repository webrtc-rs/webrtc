//! TURN relayer for async peer connections.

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
use rtc::shared::{FourTuple, TaggedBytesMut, TransportContext, TransportProtocol};
use rtc::stun::message::{
    CLASS_ERROR_RESPONSE, CLASS_INDICATION, CLASS_SUCCESS_RESPONSE, Message as StunMessage,
    TransactionId, is_stun_message,
};
use rtc::turn::client::{
    Client as TurnClient, ClientConfig as TurnClientConfig, Event as TurnEvent,
};
use rtc::turn::proto::chandata::ChannelData;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_PENDING_PACKETS_PER_PEER: usize = 64;

#[derive(Debug)]
pub(crate) enum RTCTurnRelayEventIn {
    SocketWriteFailure(FourTuple),
}

#[derive(Debug)]
pub(crate) enum RTCTurnRelayEventOut {
    LocalIceCandidate(RTCIceCandidateInit),
    TurnGatheringComplete,
}

#[derive(Debug)]
struct PendingPermission {
    relay_addr: SocketAddr,
    peer_addr: SocketAddr,
}

struct ManagedTurnClient {
    client: TurnClient,
    url: String,
    allocate_tid: rtc::stun::message::TransactionId,
    local_addr: SocketAddr,
    relay_addr: Option<SocketAddr>,
    gather_finished: bool,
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
    clients: HashMap<FourTuple, ManagedTurnClient>,
    relay_addrs: HashMap<SocketAddr, FourTuple>,
    pending_permissions: HashMap<rtc::stun::message::TransactionId, PendingPermission>,
    pending_permission_pairs: HashMap<(SocketAddr, SocketAddr), rtc::stun::message::TransactionId>,
    pending_packets: HashMap<(SocketAddr, SocketAddr), VecDeque<TaggedBytesMut>>,
    /// Refresh(LIFETIME=0) requests queued while retiring a TURN client. They must survive a
    /// configuration reset (which clears `wouts`) and go out on the socket that owns the
    /// allocation, so they are kept apart and sent first.
    retirement_wouts: VecDeque<TaggedBytesMut>,
    wouts: VecDeque<TaggedBytesMut>,
    routs: VecDeque<TaggedBytesMut>,
    events: VecDeque<RTCTurnRelayEventOut>,
    /// The resolution `begin_gather` handed out and `finish_gather` has yet to receive, with
    /// the TURN URLs it covers, in the same order.
    pending_resolution: Option<(u64, Vec<(IceUrl, String)>)>,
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

        let keys: Vec<FourTuple> = self.clients.keys().copied().collect();
        for key in keys {
            self.remove_client(key, true);
        }
        self.relay_addrs.clear();
        self.pending_permissions.clear();
        self.pending_permission_pairs.clear();
        self.pending_packets.clear();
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

        // Only established allocations can retain their original credentials;
        // a client still mid-Allocate has no allocation to keep.
        if self
            .clients
            .values()
            .any(|managed| managed.relay_addr.is_none())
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

    pub(crate) fn is_turn_message(&self, msg: &TaggedBytesMut) -> bool {
        self.matching_client_key(msg).is_some()
    }

    pub(crate) fn contains_local_addr(&self, local_addr: SocketAddr) -> bool {
        self.relay_addrs.contains_key(&local_addr)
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
        let mut servers: Vec<(IceUrl, String)> = vec![];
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

                if url.is_secure() {
                    warn!("Skipping unsupported secure TURN url {}", url);
                    continue;
                }

                if url.proto.to_string() != "udp" {
                    warn!("Skipping unsupported non-UDP TURN url {}", url);
                    continue;
                }

                let server_addr = format!("{}:{}", url.host, url.port);
                servers.push((url, server_addr));
            }
        }

        if servers.is_empty() {
            self.complete_if_idle();
            return Ok(None);
        }
        let request =
            ResolutionRequest::new(servers.iter().map(|(_, addr)| addr.clone()).collect());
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

        for ((url, turn_server_addr), resolution) in servers.iter().zip(resolutions) {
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

                let four_tuple = FourTuple {
                    local_addr: *local_addr,
                    peer_addr,
                };
                if self.clients.contains_key(&four_tuple) {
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
                    four_tuple,
                    ManagedTurnClient {
                        client,
                        url: url.to_string(),
                        allocate_tid,
                        local_addr: *local_addr,
                        relay_addr: None,
                        gather_finished: false,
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
        if self.clients.is_empty() {
            self.state = RTCIceGatheringState::Complete;
            self.events
                .push_back(RTCTurnRelayEventOut::TurnGatheringComplete);
        }
    }

    fn emit_existing_candidates(&mut self) -> Result<()> {
        for managed_client in self.clients.values() {
            if let Some(relay_addr) = managed_client.relay_addr {
                self.events
                    .push_back(RTCTurnRelayEventOut::LocalIceCandidate(
                        Self::build_local_candidate(
                            relay_addr,
                            managed_client.local_addr,
                            &managed_client.url,
                        )?,
                    ));
            }
        }

        Ok(())
    }

    fn build_local_candidate(
        relay_addr: SocketAddr,
        local_addr: SocketAddr,
        url: &str,
    ) -> Result<RTCIceCandidateInit> {
        let candidate = CandidateRelayConfig {
            base_config: CandidateConfig {
                network: "udp".to_owned(),
                address: relay_addr.ip().to_string(),
                port: relay_addr.port(),
                component: 1,
                ..Default::default()
            },
            rel_addr: local_addr.ip().to_string(),
            rel_port: local_addr.port(),
            url: Some(url.to_owned()),
        }
        .new_candidate_relay()?;

        let mut candidate_init = RTCIceCandidate::from(&candidate).to_json()?;
        candidate_init.url = Some(url.to_owned());
        Ok(candidate_init)
    }

    fn maybe_emit_gathering_complete(&mut self) {
        if self.state == RTCIceGatheringState::Gathering
            && self.clients.values().all(|client| client.gather_finished)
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
    fn matching_client_key(&self, msg: &TaggedBytesMut) -> Option<FourTuple> {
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
            CLASS_SUCCESS_RESPONSE | CLASS_ERROR_RESPONSE => {
                self.match_by_transaction(&stun_message.transaction_id)
            }

            // An inbound request on these sockets is an ICE connectivity check, which belongs to
            // neither this relayer nor the gatherer.
            _ => None,
        }
    }

    /// The client waiting on `transaction_id`.
    ///
    /// Searches every client rather than the one whose four-tuple matches, because a multi-homed
    /// server may answer from an address other than the one we sent to — the case
    /// [`match_same_local_client`](Self::match_same_local_client) exists for. A transaction id
    /// identifies the client outright, so that heuristic is not needed here.
    fn match_by_transaction(&self, transaction_id: &TransactionId) -> Option<FourTuple> {
        self.clients
            .iter()
            .find(|(_, managed)| managed.client.has_transaction(transaction_id))
            .map(|(four_tuple, _)| *four_tuple)
    }

    /// The client on this packet's local socket, disambiguated by peer address.
    ///
    /// For the framings that carry no transaction id. Prefers an exact four-tuple, then falls back
    /// to clients sharing the local socket.
    fn match_by_local_addr(&self, msg: &TaggedBytesMut) -> Option<FourTuple> {
        let exact = FourTuple::from(&msg.transport);
        if self.clients.contains_key(&exact) {
            return Some(exact);
        }

        let same_local: Vec<FourTuple> = self
            .clients
            .keys()
            .copied()
            .filter(|four_tuple| four_tuple.local_addr == msg.transport.local_addr)
            .collect();

        Self::match_same_local_client(&same_local, msg.transport.peer_addr)
    }

    fn match_same_local_client(
        candidates: &[FourTuple],
        peer_addr: SocketAddr,
    ) -> Option<FourTuple> {
        if candidates.len() == 1 {
            return Some(candidates[0]);
        }

        if let Some(exact) = candidates
            .iter()
            .copied()
            .find(|four_tuple| four_tuple.peer_addr == peer_addr)
        {
            return Some(exact);
        }

        let mut matching_port = candidates
            .iter()
            .copied()
            .filter(|four_tuple| four_tuple.peer_addr.port() == peer_addr.port());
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
    fn remove_client(&mut self, four_tuple: FourTuple, release_allocation: bool) {
        if let Some(mut managed_client) = self.clients.remove(&four_tuple) {
            // `Client::close` only clears transaction state; the release is `Relay::close`,
            // which queues an authenticated Refresh(LIFETIME=0). Clear the old transactions
            // first, then create and drain the release so the driver sends it on the socket
            // that owns the allocation.
            let _ = managed_client.client.close();
            if release_allocation && let Some(relay_addr) = managed_client.relay_addr {
                if let Ok(mut relay) = managed_client.client.relay(relay_addr) {
                    let _ = relay.close(self.runtime.now());
                }
                while let Some(msg) = managed_client.client.poll_write() {
                    self.retirement_wouts.push_back(msg);
                }
            }
            if let Some(relay_addr) = managed_client.relay_addr.take() {
                self.relay_addrs.remove(&relay_addr);
                self.pending_packets
                    .retain(|(addr, _), _| *addr != relay_addr);
                self.pending_permissions
                    .retain(|_, pending| pending.relay_addr != relay_addr);
                self.pending_permission_pairs
                    .retain(|(addr, _), _| *addr != relay_addr);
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
        let Some(four_tuple) = self.relay_addrs.get(&relay_addr).copied() else {
            return;
        };
        let Some(mut packets) = self.pending_packets.remove(&(relay_addr, peer_addr)) else {
            return;
        };
        let Some(managed_client) = self.clients.get_mut(&four_tuple) else {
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
            managed_client.client.handle_read(msg)?;
        }
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.routs.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedBytesMut) -> Result<()> {
        let relay_addr = msg.transport.local_addr;
        let peer_addr = msg.transport.peer_addr;

        let Some(four_tuple) = self.relay_addrs.get(&relay_addr).copied() else {
            return Err(Error::Other(format!(
                "unknown relay local address {} for outbound packet",
                relay_addr
            )));
        };
        let Some(managed_client) = self.clients.get_mut(&four_tuple) else {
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
            RTCTurnRelayEventIn::SocketWriteFailure(four_tuple) => {
                // The socket is already unusable, so a Refresh(0) could not be delivered; the
                // server reclaims this allocation when its lifetime expires.
                self.remove_client(four_tuple, false);
                self.maybe_emit_gathering_complete();
            }
        }
        Ok(())
    }

    fn poll_event(&mut self) -> Option<Self::Eout> {
        let keys: Vec<FourTuple> = self.clients.keys().copied().collect();
        for four_tuple in keys {
            let mut gathered_complete = false;
            let mut local_candidate = None;
            let mut pending_flush: Vec<(SocketAddr, SocketAddr)> = vec![];
            let mut pending_drop: Vec<(SocketAddr, SocketAddr)> = vec![];
            let mut read_msgs: Vec<TaggedBytesMut> = vec![];

            if let Some(managed_client) = self.clients.get_mut(&four_tuple) {
                while let Some(event) = managed_client.client.poll_event() {
                    match event {
                        TurnEvent::AllocateResponse(tid, relay_addr)
                            if tid == managed_client.allocate_tid =>
                        {
                            managed_client.relay_addr = Some(relay_addr);
                            managed_client.gather_finished = true;
                            self.relay_addrs.insert(relay_addr, four_tuple);
                            local_candidate = Some(Self::build_local_candidate(
                                relay_addr,
                                managed_client.local_addr,
                                &managed_client.url,
                            ));
                            gathered_complete = true;
                        }
                        TurnEvent::AllocateError(tid, err)
                            if tid == managed_client.allocate_tid =>
                        {
                            error!(
                                "TURN allocation failed from {} to {}: {}",
                                four_tuple.local_addr, four_tuple.peer_addr, err
                            );
                            managed_client.gather_finished = true;
                            gathered_complete = true;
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
                            if let Some(relay_addr) = managed_client.relay_addr {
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
                            } else if tid == managed_client.allocate_tid {
                                managed_client.gather_finished = true;
                                gathered_complete = true;
                            }
                        }
                        TurnEvent::BindingResponse(_, _) | TurnEvent::BindingError(_, _) => {}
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
            if gathered_complete {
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
        let keys: Vec<FourTuple> = self.clients.keys().copied().collect();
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
    use std::net::{IpAddr, Ipv4Addr};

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
    /// reported under the id it was stored with, the anonymous request's. So the arm below
    /// `tid == managed_client.allocate_tid` never ran, `gather_finished` stayed false, and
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
}
