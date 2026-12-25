//! ICE Candidate Gathering (Sans-I/O)
//!
//! This module provides RTCStunGatherer for gathering ICE candidates in a Sans-I/O manner.
//! Unlike the old async version, this gatherer is a configuration object that holds
//! the ICE servers and state.

use super::{Resolution, ResolutionRequest};
use crate::runtime::Runtime;
use rtc::ice::candidate::CandidateConfig;
use rtc::ice::url::{SchemeType, Url as IceUrl};
use rtc::peer_connection::configuration::{RTCIceServer, RTCIceTransportPolicy};
use rtc::peer_connection::transport::{
    CandidateHostConfig, CandidateServerReflexiveConfig, RTCIceCandidate, RTCIceCandidateInit,
};
use rtc::sansio::Protocol;
use rtc::shared::error::Error;
use rtc::shared::{FourTuple, TaggedBytesMut, TransportProtocol};
use rtc::stun::{
    client::Client as StunClient, client::ClientBuilder as StunClientBuilder,
    client::TaggedMessage, message::BINDING_REQUEST, message::Message as StunMessage,
    message::TransactionId,
};
use std::sync::Arc;
/*use rtc::turn::client::{
    Client as TurnClient, ClientConfig as TurnClientConfig, Event as TurnEvent,
};*/
use log::{debug, error, warn};
use rtc::peer_connection::state::RTCIceGatheringState;
use rtc::stun::agent::StunEvent;
use rtc::stun::message::Getter;
use rtc::stun::xoraddr::XorMappedAddress;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::time::Instant;

#[derive(Debug)]
pub(crate) enum RTCStunGatherEventIn {
    SocketWriteFailure(FourTuple),
}

#[derive(Debug)]
pub(crate) enum RTCStunGatherEventOut {
    LocalIceCandidate(RTCIceCandidateInit),
    StunGatheringComplete,
}

/// RTCStunGatherer gathers local host, server reflexive and relay candidates
/// in a Sans-I/O manner.
///
/// This is a Sans-I/O configuration object that holds ICE servers and gathering state.
pub(crate) struct RTCStunGatherer {
    local_addrs: Vec<SocketAddr>,
    ice_servers: Vec<RTCIceServer>,
    ice_gather_policy: RTCIceTransportPolicy,
    state: RTCIceGatheringState,
    /// Host runtime, used to resolve STUN server hostnames.
    runtime: Arc<dyn Runtime>,

    stun_clients: HashMap<FourTuple, StunClient>,
    /// The resolution `begin_gather` handed out and `finish_gather` has yet to receive, with
    /// the server addresses it covers.
    pending_resolution: Option<(u64, Vec<String>)>,

    wouts: VecDeque<TaggedBytesMut>,
    events: VecDeque<RTCStunGatherEventOut>,
}

impl RTCStunGatherer {
    /// Create a new ICE gatherer with ICE servers and gather policy
    pub(crate) fn new(
        local_addrs: Vec<SocketAddr>,
        ice_servers: Vec<RTCIceServer>,
        ice_gather_policy: RTCIceTransportPolicy,
        runtime: Arc<dyn Runtime>,
    ) -> Self {
        Self {
            local_addrs,
            ice_servers,
            ice_gather_policy,
            state: RTCIceGatheringState::New,
            runtime,

            stun_clients: HashMap::new(),
            pending_resolution: None,

            wouts: VecDeque::new(),
            events: VecDeque::new(),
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
        for (_, mut stun_client) in self.stun_clients.drain() {
            let _ = stun_client.close(self.runtime.now());
        }
        self.pending_resolution = None;
        self.wouts.clear();
        self.events.clear();
        self.ice_servers = ice_servers;
        self.ice_gather_policy = ice_gather_policy;
        self.state = RTCIceGatheringState::New;
    }

    pub(crate) fn is_stun_message(&self, msg: &TaggedBytesMut) -> bool {
        for four_tuple in self.stun_clients.keys() {
            if four_tuple.peer_addr == msg.transport.peer_addr
                && four_tuple.local_addr == msg.transport.local_addr
            {
                return true;
            }
        }

        false
    }

    /// Start gathering: emit the host candidates and return the STUN servers that must be
    /// resolved before any server-reflexive candidate can be gathered, if there are any.
    ///
    /// Performs no I/O. The caller resolves the request (off the driver loop) and hands the
    /// outcomes to [`finish_gather`](Self::finish_gather); until then the gatherer stays in
    /// `Gathering`.
    pub(crate) fn begin_gather(&mut self) -> Result<Option<ResolutionRequest>, Error> {
        self.state = RTCIceGatheringState::Gathering;
        self.pending_resolution = None;
        if self.ice_gather_policy != RTCIceTransportPolicy::Relay {
            self.gather_host_candidates()?;
            let server_addrs = self.stun_server_addrs();
            if !server_addrs.is_empty() {
                let request = ResolutionRequest::new(server_addrs);
                self.pending_resolution = Some((request.id, request.server_addrs.clone()));
                return Ok(Some(request));
            }
        }
        self.complete_if_idle();
        Ok(None)
    }

    /// Finish gathering with the outcomes of the request `begin_gather` returned, in its order:
    /// start a Binding transaction to every server that resolved. Outcomes for any other request
    /// — one made before a reset — are ignored.
    pub(crate) fn finish_gather(&mut self, id: u64, resolutions: Vec<Resolution>) {
        let server_addrs = match self.pending_resolution.take() {
            Some((pending_id, server_addrs)) if pending_id == id => server_addrs,
            other => {
                debug!("Ignoring a stale STUN server resolution");
                self.pending_resolution = other;
                return;
            }
        };
        self.gather_srflx_candidates(&server_addrs, resolutions);
        self.complete_if_idle();
    }

    /// Run a whole gather, resolving inline. For tests, which drive a gatherer on its own.
    #[cfg(test)]
    pub(crate) async fn gather(&mut self) -> Result<(), Error> {
        if let Some(request) = self.begin_gather()? {
            let resolutions =
                super::resolve_ice_servers(&self.runtime, &request.server_addrs).await;
            self.finish_gather(request.id, resolutions);
        }
        Ok(())
    }

    fn complete_if_idle(&mut self) {
        if self.stun_clients.is_empty() && self.state != RTCIceGatheringState::Complete {
            self.state = RTCIceGatheringState::Complete;
            self.events
                .push_back(RTCStunGatherEventOut::StunGatheringComplete);
        }
    }

    /// Gather host ICE candidates from a local socket address
    ///
    /// This is a pure function that creates host candidates without performing I/O.
    fn gather_host_candidates(&mut self) -> Result<(), Error> {
        for local_addr in &self.local_addrs {
            let candidate = CandidateHostConfig::default()
                .with_base_config(
                    CandidateConfig::default()
                        .with_network("udp".to_owned())
                        .with_address(local_addr.ip().to_string())
                        .with_port(local_addr.port())
                        .with_component(1),
                )
                .new_candidate_host()?;

            let candidate_init = RTCIceCandidate::from(&candidate).to_json()?;

            self.events
                .push_back(RTCStunGatherEventOut::LocalIceCandidate(candidate_init));
        }
        Ok(())
    }

    /// The `host:port` of every usable `stun:` server, to be resolved before gathering
    /// server-reflexive candidates. All of them are resolved together, so one slow or hung
    /// resolver bounds the phase by DNS_RESOLUTION_TIMEOUT once instead of once per server.
    fn stun_server_addrs(&self) -> Vec<String> {
        let mut server_addrs = Vec::new();
        for ice_server in &self.ice_servers {
            for raw_url in &ice_server.urls {
                // RFC 7064 defines no query component for `stun:`, but real-world
                // configurations ship `?transport=udp` on STUN URLs. Strip it rather than
                // reject the server, matching `RTCConfiguration::get_ice_servers` — which
                // exists for exactly this reason, and which the driver bypasses by handing
                // this gatherer the unsanitized list.
                let sanitized = raw_url.split('?').next().unwrap_or(raw_url);

                let url = match IceUrl::parse_url(sanitized) {
                    Ok(url) => url,
                    Err(err) => {
                        // `turn:`/`turns:` belong to the TURN relayer; stay quiet about
                        // anything that does not claim to be STUN.
                        if sanitized.starts_with("stun") {
                            warn!("Skipping malformed STUN url {}: {}", raw_url, err);
                        }
                        continue;
                    }
                };

                match url.scheme {
                    SchemeType::Stun => {}
                    SchemeType::Stuns => {
                        warn!("Skipping unsupported secure STUN url {}", raw_url);
                        continue;
                    }
                    // Gathered by the TURN relayer, not here.
                    _ => continue,
                }

                // `Url` supplies RFC 7064's default port, so a `stun:host` URL with the
                // port omitted resolves instead of reaching `resolve_host` without one.
                // `parse_url` strips the brackets from an IPv6 literal, so put them back:
                // a bare `2001:db8::2:3478` is not a parseable socket address. A host
                // containing `:` can only be an IPv6 literal — DNS names never do.
                let server_addr = if url.host.contains(':') {
                    format!("[{}]:{}", url.host, url.port)
                } else {
                    format!("{}:{}", url.host, url.port)
                };

                server_addrs.push(server_addr);
            }
        }
        server_addrs
    }

    /// Gather server reflexive (srflx) ICE candidates: start a Binding transaction from every
    /// local address to each resolved server of a matching family.
    fn gather_srflx_candidates(&mut self, server_addrs: &[String], resolutions: Vec<Resolution>) {
        // Clone the handle up front so the per-server borrows below stay disjoint.
        let runtime = Arc::clone(&self.runtime);

        for (server_addr, resolution) in server_addrs.iter().zip(resolutions) {
            let resolved_addrs = match resolution {
                Resolution::Resolved(addrs) => addrs,
                Resolution::Failed(err) => {
                    error!("Failed to resolve STUN server {}: {}", server_addr, err);
                    continue;
                }
                Resolution::TimedOut => {
                    warn!(
                        "Timed out resolving STUN server {} after {:?}",
                        server_addr,
                        super::DNS_RESOLUTION_TIMEOUT
                    );
                    continue;
                }
            };

            for local_addr in &self.local_addrs {
                match RTCStunGatherer::gather_from_stun_server(
                    &*runtime,
                    *local_addr,
                    &self.local_addrs,
                    &resolved_addrs,
                ) {
                    Ok(Some(stun_client)) => {
                        self.stun_clients.insert(
                            FourTuple::new(stun_client.local_addr(), stun_client.peer_addr()),
                            stun_client,
                        );
                    }
                    Ok(None) => {}
                    Err(err) => {
                        error!("Failed to gather stun client: {}", err);
                    }
                }
            }
        }
    }

    /// The server-reflexive candidate a Binding response reports, or `None` if the response
    /// cannot yield one. Either way the transaction is over.
    fn server_reflexive_candidate(
        msg: &StunMessage,
        four_tuple: FourTuple,
    ) -> Option<RTCIceCandidateInit> {
        let mut xor_addr = XorMappedAddress::default();
        if let Err(err) = xor_addr.get_from(msg) {
            warn!(
                "STUN response from {} to {} has no usable XOR-MAPPED-ADDRESS: {}",
                four_tuple.peer_addr, four_tuple.local_addr, err
            );
            return None;
        }
        let config = CandidateServerReflexiveConfig::default()
            .with_base_config(
                CandidateConfig::default()
                    .with_network("udp".to_owned())
                    .with_address(xor_addr.ip.to_string())
                    .with_port(xor_addr.port)
                    .with_component(1),
            )
            .with_rel_addr(four_tuple.local_addr.ip().to_string())
            .with_rel_port(four_tuple.local_addr.port());
        let candidate = match config.new_candidate_server_reflexive() {
            Ok(candidate) => candidate,
            Err(err) => {
                error!("Failed to new_candidate_server_reflexive: {}", err);
                return None;
            }
        };
        match RTCIceCandidate::from(&candidate).to_json() {
            Ok(candidate_init) => Some(candidate_init),
            Err(err) => {
                error!("Failed to RTCIceCandidate to json: {}", err);
                None
            }
        }
    }

    /// Gather a single srflx candidate, skipping servers without a matching address family.
    fn gather_from_stun_server(
        runtime: &dyn Runtime,
        local_addr: SocketAddr,
        bound_addrs: &[SocketAddr],
        resolved_addrs: &[SocketAddr],
    ) -> Result<Option<StunClient>, Error> {
        let Some(stun_server_addr) = resolved_addrs
            .iter()
            .copied()
            .find(|addr| addr.is_ipv4() == local_addr.is_ipv4())
        else {
            return Ok(None);
        };
        if super::skips_server(local_addr, stun_server_addr, bound_addrs) {
            return Ok(None);
        }

        debug!(
            "STUN server {} selected for {}",
            stun_server_addr, local_addr
        );

        // Create STUN client using the sans-I/O pattern. The client is told the time; it
        // reads no clock of its own, so its transaction deadlines follow this runtime's.
        let now = runtime.now();
        let mut stun_client = StunClientBuilder::new().build(
            now,
            local_addr,
            stun_server_addr,
            TransportProtocol::UDP,
        )?;

        // Create STUN binding request
        let mut msg = StunMessage::new();
        msg.build(&[Box::new(TransactionId::new()), Box::new(BINDING_REQUEST)])?;

        // Send the request
        stun_client.handle_write(TaggedMessage::new(now, msg))?;

        Ok(Some(stun_client))
    }
}

impl Protocol<TaggedBytesMut, (), RTCStunGatherEventIn> for RTCStunGatherer {
    type Rout = ();
    type Wout = TaggedBytesMut;
    type Eout = RTCStunGatherEventOut;
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedBytesMut) -> Result<(), Self::Error> {
        for (four_tuple, stun_client) in &mut self.stun_clients {
            if four_tuple.peer_addr == msg.transport.peer_addr
                && four_tuple.local_addr == msg.transport.local_addr
            {
                return stun_client.handle_read(msg);
            }
        }

        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        None
    }

    fn handle_write(&mut self, _msg: ()) -> Result<(), Self::Error> {
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        for stun_client in self.stun_clients.values_mut() {
            while let Some(transmit) = stun_client.poll_write() {
                self.wouts.push_back(transmit);
            }
        }

        self.wouts.pop_front()
    }

    fn handle_event(&mut self, evt: RTCStunGatherEventIn) -> Result<(), Self::Error> {
        match evt {
            RTCStunGatherEventIn::SocketWriteFailure(four_tuple) => {
                if let Some(mut stun_client) = self.stun_clients.remove(&four_tuple) {
                    let _ = stun_client.close(self.runtime.now());

                    if self.stun_clients.is_empty() && self.state != RTCIceGatheringState::Complete
                    {
                        self.state = RTCIceGatheringState::Complete;
                        self.events
                            .push_back(RTCStunGatherEventOut::StunGatheringComplete);
                    }
                }
            }
        }
        Ok(())
    }

    fn poll_event(&mut self) -> Option<Self::Eout> {
        // Each client sends a single Binding request, so any event ends it: a response, usable
        // or not, a timeout, or a stop. Every such client is retired below, which is what lets
        // gathering complete. Retiring only the ones that produced a candidate left a client
        // whose server never answered in the map for good, so `StunGatheringComplete` never
        // fired and ICE gathering never finished (webrtc#904).
        let mut finished = HashSet::new();
        for stun_client in self.stun_clients.values_mut() {
            let four_tuple = FourTuple::new(stun_client.local_addr(), stun_client.peer_addr());
            while let Some(event) = stun_client.poll_event() {
                finished.insert(four_tuple);
                match event {
                    StunEvent::Message(msg) => {
                        if let Some(candidate_init) =
                            RTCStunGatherer::server_reflexive_candidate(&msg, four_tuple)
                        {
                            self.events
                                .push_back(RTCStunGatherEventOut::LocalIceCandidate(
                                    candidate_init,
                                ));
                        }
                    }
                    // Expected whenever a local address cannot reach a server (a VPN or
                    // cellular interface, say), so not an error: that address simply gets no
                    // server-reflexive candidate.
                    StunEvent::TransactionTimeOut => {
                        warn!(
                            "STUN binding request from {} to {} timed out; no server-reflexive \
                             candidate for that local address",
                            four_tuple.local_addr, four_tuple.peer_addr
                        );
                    }
                    // Stopped or closed by this side, during teardown or reconfiguration.
                    event => {
                        debug!(
                            "STUN binding request from {} to {} ended without a response: {:?}",
                            four_tuple.local_addr, four_tuple.peer_addr, event
                        );
                    }
                }
            }
        }

        for four_tuple in finished {
            if let Some(mut stun_client) = self.stun_clients.remove(&four_tuple) {
                let _ = stun_client.close(self.runtime.now());

                if self.stun_clients.is_empty() && self.state != RTCIceGatheringState::Complete {
                    self.state = RTCIceGatheringState::Complete;
                    self.events
                        .push_back(RTCStunGatherEventOut::StunGatheringComplete);
                }
            }
        }

        self.events.pop_front()
    }

    fn handle_timeout(&mut self, now: Self::Time) -> Result<(), Self::Error> {
        for stun_client in self.stun_clients.values_mut() {
            stun_client.handle_timeout(now)?;
        }
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Self::Time> {
        let mut eto: Option<Instant> = None;
        for stun_client in self.stun_clients.values_mut() {
            if let Some(next) = stun_client.poll_timeout() {
                eto = Some(eto.map_or(next, |curr| std::cmp::min(curr, next)));
            }
        }
        eto
    }

    fn close(&mut self, now: Self::Time) -> Result<(), Self::Error> {
        for (_, mut stun_client) in self.stun_clients.drain() {
            let _ = stun_client.close(now);
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "runtime-mock"))]
mod tests {
    use super::*;
    use crate::runtime::MockRuntime;
    use std::time::Duration;

    #[test]
    fn stun_clients_require_a_matching_address_family() {
        let runtime = MockRuntime::new();
        let local_v4: SocketAddr = "192.0.2.1:5000".parse().unwrap();
        let local_v6: SocketAddr = "[2001:db8::1]:5000".parse().unwrap();
        let server_v4: SocketAddr = "192.0.2.2:3478".parse().unwrap();
        let server_v6: SocketAddr = "[2001:db8::2]:3478".parse().unwrap();

        for (local, servers, expected) in [
            (local_v4, vec![server_v6], None),
            (local_v6, vec![server_v4], None),
            (local_v4, vec![], None),
            (local_v6, vec![], None),
            (local_v4, vec![server_v4], Some(server_v4)),
            (local_v6, vec![server_v6], Some(server_v6)),
            (local_v4, vec![server_v6, server_v4], Some(server_v4)),
            (local_v6, vec![server_v4, server_v6], Some(server_v6)),
        ] {
            let client =
                RTCStunGatherer::gather_from_stun_server(&runtime, local, &[local], &servers)
                    .expect("an unavailable address family is not an error");
            assert_eq!(client.as_ref().map(|client| client.peer_addr()), expected);
            if let Some(mut client) = client {
                assert_eq!(client.local_addr(), local);
                let request = client.poll_write().expect("binding request queued");
                assert_eq!(request.transport.local_addr, local);
                assert_eq!(Some(request.transport.peer_addr), expected);
            }
        }
    }

    #[test]
    fn binding_requests_use_random_transaction_ids() {
        let runtime = MockRuntime::new();
        let local: SocketAddr = "192.0.2.1:5000".parse().unwrap();
        let server: SocketAddr = "192.0.2.2:3478".parse().unwrap();

        let transaction_id = || {
            let mut client =
                RTCStunGatherer::gather_from_stun_server(&runtime, local, &[local], &[server])
                    .unwrap()
                    .expect("STUN client created");
            let request = client.poll_write().expect("binding request queued");
            // RFC 8489 section 5: the 96-bit transaction ID follows the 4-byte magic cookie.
            request.message[8..20].to_vec()
        };

        let first = transaction_id();
        let second = transaction_id();
        assert_ne!(first, [0u8; 12]);
        assert_ne!(first, second);
    }

    #[test]
    fn single_stack_stun_preserves_dual_stack_host_candidates() {
        for url in ["stun:192.0.2.2:3478", "stun:[2001:db8::2]:3478"] {
            let local_addrs = vec![
                "192.0.2.1:5000".parse().unwrap(),
                "[2001:db8::1]:5000".parse().unwrap(),
            ];
            let mut gatherer = RTCStunGatherer::new(
                local_addrs,
                vec![RTCIceServer::default().with_urls(vec![url.to_owned()])],
                RTCIceTransportPolicy::All,
                Arc::new(MockRuntime::new()),
            );
            futures::executor::block_on(gatherer.gather()).unwrap();
            assert_eq!(gatherer.stun_clients.len(), 1);
            let candidates: Vec<_> = gatherer
                .events
                .iter()
                .filter_map(|event| match event {
                    RTCStunGatherEventOut::LocalIceCandidate(candidate) => {
                        Some(&candidate.candidate)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(candidates.len(), 2);
            assert!(
                candidates
                    .iter()
                    .any(|candidate| candidate.contains("192.0.2.1"))
            );
            assert!(
                candidates
                    .iter()
                    .any(|candidate| candidate.contains("2001:db8::1"))
            );
            let request = gatherer.poll_write().unwrap();
            assert_eq!(
                request.transport.local_addr.is_ipv4(),
                request.transport.peer_addr.is_ipv4()
            );
            assert!(gatherer.poll_write().is_none());
        }
    }

    #[test]
    fn loopback_is_not_used_for_a_remote_server_if_another_address_is_bound() {
        let clients = |local_addrs: &[&str], url: &str| {
            let mut gatherer = RTCStunGatherer::new(
                local_addrs.iter().map(|a| a.parse().unwrap()).collect(),
                vec![RTCIceServer::default().with_urls(vec![url.to_owned()])],
                RTCIceTransportPolicy::All,
                Arc::new(MockRuntime::new()),
            );
            futures::executor::block_on(gatherer.gather()).unwrap();
            let mut used: Vec<_> = gatherer
                .stun_clients
                .keys()
                .map(|key| key.local_addr.to_string())
                .collect();
            used.sort();
            used
        };
        let (loopback, lan) = ("127.0.0.1:5000", "192.0.2.1:5000");
        let remote = "stun:192.0.2.2:3478";
        assert_eq!(clients(&[loopback, lan], remote), [lan]);
        assert_eq!(clients(&[loopback], remote), [loopback]);
        assert_eq!(
            clients(&[loopback, "[2001:db8::1]:5000"], remote),
            [loopback],
            "an address of the other family cannot take its place"
        );
        assert_eq!(
            clients(&[loopback, lan], "stun:127.0.0.1:3478"),
            [loopback, lan]
        );
    }

    #[test]
    fn unmatched_server_completes_without_transactions() {
        let mut gatherer = RTCStunGatherer::new(
            vec!["[2001:db8::1]:5000".parse().unwrap()],
            vec![RTCIceServer::default().with_urls(vec!["stun:192.0.2.2:3478".to_owned()])],
            RTCIceTransportPolicy::All,
            Arc::new(MockRuntime::new()),
        );
        futures::executor::block_on(gatherer.gather()).unwrap();
        assert!(gatherer.stun_clients.is_empty());
        assert!(gatherer.poll_write().is_none());
        assert!(gatherer.poll_timeout().is_none());
        assert_eq!(gatherer.state(), RTCIceGatheringState::Complete);
        assert!(matches!(
            gatherer.poll_event(),
            Some(RTCStunGatherEventOut::LocalIceCandidate(_))
        ));
        assert!(matches!(
            gatherer.poll_event(),
            Some(RTCStunGatherEventOut::StunGatheringComplete)
        ));
        assert!(gatherer.poll_event().is_none());
    }

    #[test]
    fn resolution_failure_does_not_prevent_later_servers() {
        let mut gatherer = RTCStunGatherer::new(
            vec!["192.0.2.1:5000".parse().unwrap()],
            vec![
                RTCIceServer::default()
                    // MockRuntime only resolves literals, so the first URL fails resolution.
                    .with_urls(vec![
                        "stun:unresolvable.invalid:3478".to_owned(),
                        "stun:192.0.2.2:3478".to_owned(),
                    ]),
            ],
            RTCIceTransportPolicy::All,
            Arc::new(MockRuntime::new()),
        );
        futures::executor::block_on(gatherer.gather()).unwrap();
        assert_eq!(gatherer.stun_clients.len(), 1);
        assert_eq!(
            gatherer.poll_write().unwrap().transport.peer_addr,
            "192.0.2.2:3478".parse::<SocketAddr>().unwrap()
        );
    }

    /// The URL forms real deployments ship, neither of which reached `resolve_host` in a
    /// resolvable shape before: a port-less URL (RFC 7064 defaults it to 3478) and a
    /// `?transport=udp` query that RFC 7064 does not define for `stun:` but that providers
    /// send anyway — `RTCConfiguration::get_ice_servers` strips it, and the driver hands
    /// this gatherer the unsanitized list. Both used to log "Failed to resolve STUN
    /// server", the very spurious error this PR set out to remove.
    #[test]
    fn stun_urls_without_a_port_or_with_a_query_resolve() {
        for url in [
            "stun:192.0.2.2",
            "stun:192.0.2.2:3478?transport=udp",
            "stun:192.0.2.2?transport=udp",
        ] {
            let mut gatherer = RTCStunGatherer::new(
                vec!["192.0.2.1:5000".parse::<SocketAddr>().unwrap()],
                vec![RTCIceServer::default().with_urls(vec![url.to_owned()])],
                RTCIceTransportPolicy::All,
                Arc::new(MockRuntime::new()),
            );
            futures::executor::block_on(gatherer.gather()).unwrap();
            assert_eq!(1, gatherer.stun_clients.len(), "{url} should have resolved");
        }
    }

    /// `Url::parse_url` strips the brackets from an IPv6 literal; they have to go back on
    /// before the host and port are joined, or the result is an unparseable address.
    #[test]
    fn ipv6_stun_url_without_a_port_resolves() {
        let mut gatherer = RTCStunGatherer::new(
            vec!["[2001:db8::1]:5000".parse::<SocketAddr>().unwrap()],
            vec![RTCIceServer::default().with_urls(vec!["stun:[2001:db8::2]".to_owned()])],
            RTCIceTransportPolicy::All,
            Arc::new(MockRuntime::new()),
        );
        futures::executor::block_on(gatherer.gather()).unwrap();
        assert_eq!(1, gatherer.stun_clients.len());
    }

    /// A `turn:` URL in the same server list belongs to the TURN relayer and must not be
    /// treated as a malformed STUN URL here.
    #[test]
    fn turn_urls_are_left_to_the_turn_relayer() {
        let mut gatherer = RTCStunGatherer::new(
            vec!["192.0.2.1:5000".parse::<SocketAddr>().unwrap()],
            vec![RTCIceServer::default().with_urls(vec![
                "turn:192.0.2.3:3478".to_owned(),
                "stun:192.0.2.2:3478".to_owned(),
            ])],
            RTCIceTransportPolicy::All,
            Arc::new(MockRuntime::new()),
        );
        futures::executor::block_on(gatherer.gather()).unwrap();
        assert_eq!(1, gatherer.stun_clients.len());
    }

    /// What a test sees from the gatherer, candidates reduced to their type.
    #[derive(Debug, PartialEq)]
    enum Seen {
        Host,
        ServerReflexive,
        Complete,
    }

    fn drain_events(gatherer: &mut RTCStunGatherer) -> Vec<Seen> {
        let mut seen = vec![];
        while let Some(event) = gatherer.poll_event() {
            seen.push(match event {
                RTCStunGatherEventOut::LocalIceCandidate(init)
                    if init.candidate.contains("srflx") =>
                {
                    Seen::ServerReflexive
                }
                RTCStunGatherEventOut::LocalIceCandidate(_) => Seen::Host,
                RTCStunGatherEventOut::StunGatheringComplete => Seen::Complete,
            });
        }
        seen
    }

    /// Answers the Binding request in `request`, adding XOR-MAPPED-ADDRESS when given one.
    fn binding_response(
        request: &TaggedBytesMut,
        mapped: Option<SocketAddr>,
        now: Instant,
    ) -> TaggedBytesMut {
        let mut req = StunMessage::new();
        req.raw = request.message.to_vec();
        req.decode().expect("decode Binding request");

        let mut resp = StunMessage::new();
        let mut setters: Vec<Box<dyn rtc::stun::message::Setter>> = vec![
            Box::new(req.transaction_id),
            Box::new(rtc::stun::message::BINDING_SUCCESS),
        ];
        if let Some(mapped) = mapped {
            setters.push(Box::new(
                XorMappedAddress::default()
                    .with_ip(mapped.ip())
                    .with_port(mapped.port()),
            ));
        }
        resp.build(&setters).expect("build Binding response");

        TaggedBytesMut::new(
            now,
            rtc::shared::TransportContext::new(
                request.transport.local_addr,
                request.transport.peer_addr,
                TransportProtocol::UDP,
            ),
            bytes::BytesMut::from(&resp.raw[..]),
        )
    }

    /// Runs the gatherer for `duration` of virtual time the way the driver's loop does: flush
    /// writes, poll events, advance to the next tick and fire timers. Polling events every tick
    /// matters: the STUN client retransmits from inside `poll_event`, so without it a request
    /// never gets past its first attempt. Returns the events seen, and the number of Binding
    /// requests sent.
    fn run_timers(
        gatherer: &mut RTCStunGatherer,
        runtime: &MockRuntime,
        duration: Duration,
    ) -> (Vec<Seen>, usize) {
        let step = Duration::from_millis(100);
        let mut elapsed = Duration::ZERO;
        let mut seen = vec![];
        let mut sent = 0;
        while elapsed < duration {
            while gatherer.poll_write().is_some() {
                sent += 1;
            }
            seen.extend(drain_events(gatherer));
            runtime.clock().advance(step);
            gatherer
                .handle_timeout(runtime.clock().now())
                .expect("handle_timeout");
            elapsed += step;
        }
        seen.extend(drain_events(gatherer));
        (seen, sent)
    }

    /// Far longer than a STUN transaction can last with all its retransmissions.
    const PAST_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(120);

    // webrtc#904: a server that never answers used to leave its client in the map for good.
    // Gathering stayed `Gathering`, `StunGatheringComplete` never fired and ICE gathering never
    // finished. A timed-out Binding request must end the client like any other outcome.
    #[test]
    fn an_unanswered_server_still_completes_gathering() {
        let runtime = Arc::new(MockRuntime::new());
        let mut gatherer = RTCStunGatherer::new(
            vec!["192.0.2.1:5000".parse().unwrap()],
            vec![RTCIceServer::default().with_urls(vec!["stun:192.0.2.2:3478".to_owned()])],
            RTCIceTransportPolicy::All,
            runtime.clone(),
        );
        futures::executor::block_on(gatherer.gather()).unwrap();
        assert_eq!(drain_events(&mut gatherer), vec![Seen::Host]);

        let (seen, sent) = run_timers(&mut gatherer, &runtime, PAST_TRANSACTION_TIMEOUT);

        assert!(sent > 1, "the request is retransmitted before it times out");
        assert_eq!(seen, vec![Seen::Complete]);
        assert_eq!(gatherer.state(), RTCIceGatheringState::Complete);
        assert!(gatherer.stun_clients.is_empty());
        assert!(gatherer.poll_timeout().is_none());
    }

    // The case in the report: one local address reaches the server and one does not. The
    // answered one yields its candidate at once; gathering completes once the other times out.
    #[test]
    fn gathering_completes_when_only_some_local_addresses_get_an_answer() {
        let runtime = Arc::new(MockRuntime::new());
        let reachable: SocketAddr = "192.0.2.1:5000".parse().unwrap();
        let mut gatherer = RTCStunGatherer::new(
            vec![reachable, "198.51.100.1:5000".parse().unwrap()],
            vec![RTCIceServer::default().with_urls(vec!["stun:192.0.2.2:3478".to_owned()])],
            RTCIceTransportPolicy::All,
            runtime.clone(),
        );
        futures::executor::block_on(gatherer.gather()).unwrap();
        assert_eq!(drain_events(&mut gatherer), vec![Seen::Host, Seen::Host]);

        let mut requests = vec![];
        while let Some(request) = gatherer.poll_write() {
            requests.push(request);
        }
        let request = requests
            .iter()
            .find(|request| request.transport.local_addr == reachable)
            .expect("a Binding request from the reachable address");
        let mapped: SocketAddr = "203.0.113.7:40000".parse().unwrap();
        gatherer
            .handle_read(binding_response(
                request,
                Some(mapped),
                runtime.clock().now(),
            ))
            .expect("handle_read");

        assert_eq!(drain_events(&mut gatherer), vec![Seen::ServerReflexive]);
        assert_eq!(
            gatherer.state(),
            RTCIceGatheringState::Gathering,
            "still waiting on the unanswered address"
        );

        let (seen, _) = run_timers(&mut gatherer, &runtime, PAST_TRANSACTION_TIMEOUT);

        assert_eq!(seen, vec![Seen::Complete]);
        assert_eq!(gatherer.state(), RTCIceGatheringState::Complete);
        assert!(gatherer.stun_clients.is_empty());
    }

    // A response the gatherer cannot use still ends the transaction; it used to `continue`
    // past it and leave the client stuck just like an unanswered one.
    #[test]
    fn a_response_without_a_mapped_address_still_completes_gathering() {
        let runtime = Arc::new(MockRuntime::new());
        let mut gatherer = RTCStunGatherer::new(
            vec!["192.0.2.1:5000".parse().unwrap()],
            vec![RTCIceServer::default().with_urls(vec!["stun:192.0.2.2:3478".to_owned()])],
            RTCIceTransportPolicy::All,
            runtime.clone(),
        );
        futures::executor::block_on(gatherer.gather()).unwrap();
        assert_eq!(drain_events(&mut gatherer), vec![Seen::Host]);

        let request = gatherer.poll_write().expect("Binding request");
        gatherer
            .handle_read(binding_response(&request, None, runtime.clock().now()))
            .expect("handle_read");

        assert_eq!(drain_events(&mut gatherer), vec![Seen::Complete]);
        assert_eq!(gatherer.state(), RTCIceGatheringState::Complete);
        assert!(gatherer.stun_clients.is_empty());
    }

    /// A server whose resolution never answers must not stall gathering: its
    /// lookup is dropped at DNS_RESOLUTION_TIMEOUT and the remaining servers
    /// gather normally. The virtual clock also proves the lookups ran
    /// concurrently — serially this gather would take 2s + 5s, not 5s.
    #[test]
    fn an_unanswered_resolution_times_out_and_is_skipped() {
        let runtime = Arc::new(MockRuntime::new());
        runtime.register_dns_pending("blackhole.test:3478");
        runtime.register_dns_answer(
            "slow.test:3478",
            Duration::from_secs(2),
            vec!["192.0.2.2:3478".parse().unwrap()],
        );
        let mut gatherer = RTCStunGatherer::new(
            vec!["192.0.2.1:5000".parse().unwrap()],
            vec![RTCIceServer::default().with_urls(vec![
                "stun:blackhole.test:3478".to_owned(),
                "stun:slow.test:3478".to_owned(),
            ])],
            RTCIceTransportPolicy::All,
            runtime.clone(),
        );

        let (result, elapsed) = runtime.block_on_driving_clock(gatherer.gather());
        result.unwrap();

        let timeout = crate::peer_connection::transport::DNS_RESOLUTION_TIMEOUT;
        assert!(
            elapsed >= timeout && elapsed < timeout + Duration::from_secs(1),
            "concurrent lookups end at the timeout, not at their sum: {elapsed:?}"
        );
        assert_eq!(gatherer.stun_clients.len(), 1);
        let client = gatherer.stun_clients.values().next().unwrap();
        assert_eq!(
            client.peer_addr(),
            "192.0.2.2:3478".parse::<SocketAddr>().unwrap()
        );
    }

    /// Two slow servers resolve in parallel: gathering takes the slower of
    /// the two delays, not their sum.
    #[test]
    fn servers_resolve_concurrently() {
        let runtime = Arc::new(MockRuntime::new());
        runtime.register_dns_answer(
            "a.test:3478",
            Duration::from_secs(2),
            vec!["192.0.2.2:3478".parse().unwrap()],
        );
        runtime.register_dns_answer(
            "b.test:3478",
            Duration::from_secs(3),
            vec!["192.0.2.3:3478".parse().unwrap()],
        );
        let mut gatherer = RTCStunGatherer::new(
            vec!["192.0.2.1:5000".parse().unwrap()],
            vec![RTCIceServer::default().with_urls(vec![
                "stun:a.test:3478".to_owned(),
                "stun:b.test:3478".to_owned(),
            ])],
            RTCIceTransportPolicy::All,
            runtime.clone(),
        );

        let (result, elapsed) = runtime.block_on_driving_clock(gatherer.gather());
        result.unwrap();

        assert!(
            elapsed >= Duration::from_secs(3) && elapsed < Duration::from_secs(4),
            "parallel lookups take the slower delay, not the sum: {elapsed:?}"
        );
        assert_eq!(gatherer.stun_clients.len(), 2);
    }

    /// The driver resolves off its loop, so a resolution can outlive the request it answers: a
    /// configuration change resets the gatherer and the next gather asks again. The late answer
    /// to the old request must not start transactions for servers the gatherer no longer has.
    #[test]
    fn a_resolution_for_a_superseded_request_is_ignored() {
        let mut gatherer = RTCStunGatherer::new(
            vec!["192.0.2.1:5000".parse().unwrap()],
            vec![RTCIceServer::default().with_urls(vec!["stun:old.test:3478".to_owned()])],
            RTCIceTransportPolicy::All,
            Arc::new(MockRuntime::new()),
        );
        let old = gatherer
            .begin_gather()
            .unwrap()
            .expect("a hostname to resolve");

        gatherer.update_configuration(
            vec![RTCIceServer::default().with_urls(vec!["stun:new.test:3478".to_owned()])],
            RTCIceTransportPolicy::All,
        );
        let new = gatherer
            .begin_gather()
            .unwrap()
            .expect("a hostname to resolve");
        assert_ne!(old.id, new.id);
        assert_eq!(new.server_addrs, vec!["new.test:3478".to_owned()]);

        gatherer.finish_gather(
            old.id,
            vec![Resolution::Resolved(vec![
                "192.0.2.2:3478".parse().unwrap(),
            ])],
        );
        assert!(gatherer.stun_clients.is_empty());
        assert_eq!(gatherer.state(), RTCIceGatheringState::Gathering);

        gatherer.finish_gather(
            new.id,
            vec![Resolution::Resolved(vec![
                "192.0.2.3:3478".parse().unwrap(),
            ])],
        );
        assert_eq!(gatherer.stun_clients.len(), 1);
        let client = gatherer.stun_clients.values().next().unwrap();
        assert_eq!(
            client.peer_addr(),
            "192.0.2.3:3478".parse::<SocketAddr>().unwrap()
        );
    }
}
