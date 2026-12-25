# webrtc-ice changelog

## Unreleased

* Added `Agent::set_urls`, which replaces the STUN and TURN servers the next gathering uses, such as the one after `Agent::restart`. Like `Agent::new`, it refuses servers for an agent that gathers neither server-reflexive nor relay candidates [#975](https://github.com/webrtc-rs/webrtc/pull/975)
* Gather relay candidates through TURN servers reached over TCP (`turn:…?transport=tcp`) and over TLS (`turns:`), with RFC 8656 section 12.5's stream framing, and through IPv6-only TURN servers over UDP. `turns:` needs a TLS client configuration from `Agent::set_turn_tls_config` (the caller picks roots, verifier and crypto provider); without one it is skipped. A name with both IPv4 and IPv6 addresses is still reached over IPv4 for UDP, and TCP tries each address in turn, IPv4 first. `Candidate::relay_protocol()` says how a local relay candidate reaches its server (`udp`, `tcp` or `tls`, as W3C's `relayProtocol`); relays rank UDP over TCP over TLS. New dependencies: `rustls` and `tokio-rustls`, with no crypto provider [#976](https://github.com/webrtc-rs/webrtc/pull/976)
* Credit traffic from an address to the signaled remote candidate rather than a peer-reflexive one learned at the same address first. With trickle ICE, a peer's checks often beat its candidates, so the host pairs never succeeded and nomination waited `prflx_acceptance_min_wait` (one second by default) for the peer-reflexive pair. Traffic from an address now refreshes every remote candidate at it, so a peer-reflexive pair selected before the signaled candidate arrived isn't declared disconnected [#978](https://github.com/webrtc-rs/webrtc/pull/978)
* Report payload packet and byte counts, STUN check and consent request counts, and round-trip times in `CandidatePairStats`. When two remote candidates share an address, incoming data and checks count once, on the matching selected pair [#1037](https://github.com/webrtc-rs/webrtc/pull/1037)

### Breaking changes

* remove non used `MulticastDnsMode::Unspecified` variant [#404](https://github.com/webrtc-rs/webrtc/pull/404):

## v0.9.0

* Increased minimum support rust version to `1.60.0`.

### Breaking changes

* Make functions non-async [#338](https://github.com/webrtc-rs/webrtc/pull/338):
  - `Agent`:
    - `get_bytes_received`;
    - `get_bytes_sent`;
    - `on_connection_state_change`;
    - `on_selected_candidate_pair_change`;
    - `on_candidate`;
    - `add_remote_candidate`;
    - `gather_candidates`.
  - `unmarshal_candidate`;
  - `CandidateHostConfig::new_candidate_host`;
  - `CandidatePeerReflexiveConfig::new_candidate_peer_reflexive`;
  - `CandidateRelayConfig::new_candidate_relay`;
  - `CandidateServerReflexiveConfig::new_candidate_server_reflexive`;
  - `Candidate`:
    - `addr`;
    - `set_ip`.

## v0.8.2

* Add IP filter to ICE `AgentConfig` [#306](https://github.com/webrtc-rs/webrtc/pull/306) and [#318](https://github.com/webrtc-rs/webrtc/pull/318).
* Add `rust-version` at 1.57.0 to `Cargo.toml`. This was already the minimum version so does not constitute a change.

## v0.8.1

This release was released in error and contains no changes from 0.8.0.

## v0.8.0

* Increased min version of `log` dependency to `0.4.16`. [#250 Fix log at ^0.4.16 to make tests compile](https://github.com/webrtc-rs/webrtc/pull/250) by [@k0nserv](https://github.com/k0nserv).
* Increased serde's minimum version to 1.0.102 [#243 Fixes for cargo minimal-versions](https://github.com/webrtc-rs/webrtc/pull/243) contributed by [algesten](https://github.com/algesten)

## Prior to 0.8.0

Before 0.8.0 there was no changelog, previous changes are sometimes, but not always, available in the [GitHub Releases](https://github.com/webrtc-rs/ice/releases).
