use portable_atomic::{AtomicU16, AtomicU8};
use std::sync::Arc;

use util::sync::Mutex as SyncMutex;

use super::candidate_base::*;
use super::*;
use crate::error::*;
use crate::rand::generate_cand_id;
use crate::util::*;

/// The config required to create a new `CandidateRelay`.
#[derive(Default)]
pub struct CandidateRelayConfig {
    pub base_config: CandidateBaseConfig,

    pub rel_addr: String,
    pub rel_port: u16,
    pub relay_client: Option<Arc<turn::client::Client>>,
}

impl CandidateRelayConfig {
    /// Creates a new relay candidate.
    pub fn new_candidate_relay(self) -> Result<CandidateBase> {
        self.new_candidate_relay_over("")
    }

    /// Creates a new relay candidate whose TURN server is reached over `relay_protocol`: `udp`, `tcp` or `tls` for a
    /// relay this agent gathered, empty for a remote one (W3C's `relayProtocol` is only for local candidates).
    pub(crate) fn new_candidate_relay_over(self, relay_protocol: &str) -> Result<CandidateBase> {
        let mut candidate_id = self.base_config.candidate_id;
        if candidate_id.is_empty() {
            candidate_id = generate_cand_id();
        }

        let ip: IpAddr = match self.base_config.address.parse() {
            Ok(ip) => ip,
            Err(_) => return Err(Error::ErrAddressParseFailed),
        };
        let network_type = determine_network_type(&self.base_config.network, &ip)?;
        // Relays reached over UDP before TCP before TLS, as browsers rank them: the relay type's preference is 0, so
        // the local preference orders them (RFC 8445 §5.1.2.1). UDP keeps the default, 65535.
        let local_preference: Option<u32> = match relay_protocol {
            "tls" => Some(65_535 - 2_000),
            "tcp" => Some(65_535 - 1_000),
            _ => None,
        };
        let priority_override = match local_preference {
            Some(local_preference) if self.base_config.priority == 0 => {
                (1 << 8) * local_preference + (256 - u32::from(self.base_config.component))
            }
            _ => self.base_config.priority,
        };

        let c = CandidateBase {
            id: candidate_id,
            network_type: AtomicU8::new(network_type as u8),
            candidate_type: CandidateType::Relay,
            address: self.base_config.address,
            port: self.base_config.port,
            resolved_addr: SyncMutex::new(create_addr(network_type, ip, self.base_config.port)),
            component: AtomicU16::new(self.base_config.component),
            foundation_override: self.base_config.foundation,
            priority_override,
            related_address: Some(CandidateRelatedAddress {
                address: self.rel_addr,
                port: self.rel_port,
            }),
            conn: self.base_config.conn,
            relay_client: self.relay_client.clone(),
            relay_protocol: relay_protocol.to_owned(),
            ..CandidateBase::default()
        };

        Ok(c)
    }
}
