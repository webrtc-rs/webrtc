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
    /// How the candidate reaches its TURN server: `udp` (the default when empty), `tcp` or `tls`.
    pub relay_protocol: String,
}

impl CandidateRelayConfig {
    /// Creates a new relay candidate.
    pub fn new_candidate_relay(self) -> Result<CandidateBase> {
        let mut candidate_id = self.base_config.candidate_id;
        if candidate_id.is_empty() {
            candidate_id = generate_cand_id();
        }

        let ip: IpAddr = match self.base_config.address.parse() {
            Ok(ip) => ip,
            Err(_) => return Err(Error::ErrAddressParseFailed),
        };
        let network_type = determine_network_type(&self.base_config.network, &ip)?;
        let relay_protocol = if self.relay_protocol.is_empty() {
            "udp".to_owned()
        } else {
            self.relay_protocol
        };
        // Relays reached over UDP before TCP before TLS, as browsers rank them: the relay type's preference is 0, so
        // the local preference orders them (RFC 8445 §5.1.2.1).
        let local_preference: u32 = match relay_protocol.as_str() {
            "tls" => 65_535 - 2_000,
            "tcp" => 65_535 - 1_000,
            _ => 65_535,
        };
        let priority_override = if self.base_config.priority != 0 {
            self.base_config.priority
        } else {
            (1 << 8) * local_preference + (256 - u32::from(self.base_config.component))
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
            relay_protocol,
            ..CandidateBase::default()
        };

        Ok(c)
    }
}
