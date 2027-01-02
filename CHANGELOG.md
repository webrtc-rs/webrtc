# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `webrtc::rtc` is the core in the version this crate uses, so an application needs no `rtc` dependency of
  its own. `webrtc::{rtp, rtcp, interceptor}` are there too, and the modules re-export all types that their
  API takes and returns, such as `RTCOfferOptions`, `RTCRtpCodec` and `Sample`.
- **DTLS 1.3 (RFC 9147) with the post-quantum key exchange X25519MLKEM768**
  ([webrtc#801](https://github.com/webrtc-rs/webrtc/issues/801)), without resumption and 0-RTT. It
  is on by default: a connection uses it if the peer has it, and DTLS 1.2 otherwise.
  `SettingEngineBuilder::with_dtls_version_range` sets the versions, and `with_dtls_named_curves` sets the groups of the key exchange. The types
  they take are re-exported as `webrtc::peer_connection::DtlsVersion` and `NamedCurve`. `tls_version`
  of the transport statistics tells the version: `FEFD` is DTLS 1.2, and `FEFC` is DTLS 1.3.
- Every example has a `--dtls` argument with the versions of DTLS to allow: `dtls12`, `dtls13`
  or `both` (the default).
- `TrackLocalStaticSample::write_samples` and `SampleWriter::write_samples` write samples that are
  ready together. If the codec's payload format allows it, a packet carries several of them
  ([rtc#323](https://github.com/webrtc-rs/rtc/issues/323)).
- **TURN over TLS (`turns:` URLs, RFC 7065)**
  ([webrtc#1005](https://github.com/webrtc-rs/webrtc/issues/1005),
  [webrtc#848](https://github.com/webrtc-rs/webrtc/issues/848)). A `turns:` server is reached over TLS on TCP and gathered alongside
  `turn:` servers. The new `webrtc::peer_connection::turn_tls` module
  re-exports the TURN TLS configuration types (`TurnTlsConfig`, `TurnTlsTrust` and
  `TurnTlsConfigError`) and, as `turn_tls::rustls`, the rustls they take, so an application
  needs neither an `rtc` nor a `rustls` dependency to configure TURN over TLS. Nothing is
  trusted by default: the application builds `TurnTlsConfig::new` from trust anchors
  (`TurnTlsTrust::Roots`) or its own verifier (`TurnTlsTrust::Verifier`) and passes it with
  `SettingEngineBuilder::with_turn_tls`; the certificate is checked against the URL's host.
  `TurnTlsConfig::new` needs `crypto-ring` or `crypto-aws-lc-rs`; without either,
  `TurnTlsConfig::with_crypto_provider` takes the application's own rustls provider. A relay
  reached over TLS reports relay protocol `Tls` in its local candidate stats and ranks below UDP
  and TCP relays (see Fixed for how relays rank); the protocol's type is newly re-exported as
  `webrtc::peer_connection::RTCIceServerTransportProtocol`. A `turns:` URL
  over a transport other than TCP gets `UnsupportedServerUrl`; with no configuration given, one
  over TCP gets `TlsNotConfigured`, whatever its host; with one given, a host that is not a
  valid server name gets `UnsupportedServerUrl`. `tests/turn_over_tls.rs` runs against a real TURN server when
  environment variables name one. CI compiles it but runs no TURN server, so there it skips.
- **TCP multiplexing: many peer connections over one shared ICE-TCP listener** — the TCP
  sibling of the UDP mux: new `webrtc::peer_connection::transport::tcp_mux` module with a
  `TcpMux` trait, the built-in `TcpMuxDefault`, and `PeerConnectionBuilder::with_tcp_mux`.
  The mux accepts on one listener and dispatches each stream to its connection by the ufrag in
  the first framed STUN message (replaying the peeked frame), so a whole deployment can share
  one passive ICE-TCP port. Only the passive side is multiplexed; active dials need no mux.
  A connection may use both muxes; one credential pair is registered on each and rotates on
  both at an ICE restart. Streams awaiting their first frame are bounded, and a failing
  `accept` backs off. Custom muxes build their handles with `TcpMuxConnHandle::new` and
  `TcpMuxedConn::channel`. `tests/tcp_mux.rs` runs two connections on one fixed TCP port end
  to end (ICE-TCP-only peers, data-channel echo), an ICE restart, and one connection on both
  muxes.
- **UDP multiplexing: many peer connections over one shared UDP socket** — new
  `webrtc::peer_connection::transport::udp_mux` module with a `UdpMux` trait and the built-in
  `UdpMuxDefault`. Handing one mux to every `PeerConnectionBuilder::with_udp_mux` serves any
  number of connections from a single fixed UDP port (the SRS/mediamtx deployment shape),
  where a pinned `with_udp_addrs` port fails the second connection's bind with `EADDRINUSE`.
  The mux's reader demultiplexes inbound datagrams by the local ICE ufrag in each STUN check,
  trusted only when its `MESSAGE-INTEGRITY` verifies against that connection's ICE password,
  and by learnt peer address for ufrag-less traffic (DTLS/SRTP/SRTCP). Candidates are
  advertised per interface on the mux's port, with inbound packets attributed to an interface
  via `RecvMeta::dst_ip` (packet info) and outbound ones pinned with `Transmit::src_ip` on a
  wildcard listen. Muxed connections gather host candidates only (the restriction Pion's
  `ICEUDPMux` documents). A connection registers the ICE credentials its local description
  carries, at each gathering phase, so an ICE restart rotates the mux's routing ufrag as
  RFC 8445 §9 requires; the previous ufrag stays routable for a grace period (30 s by
  default). A fully pinned pair is registered at `build`, so a duplicate pinned ufrag
  fails `build`. An ICE restart replaces pinned credentials as well.
  The mux verifies STUN checks with the crypto provider the application passes to
  `UdpMuxDefault::new`. Socket readiness wakes all waiting senders. `tests/udp_mux.rs` runs two connections on one
  fixed port end to end, including an ICE restart.
- **Crypto provider selection** ([webrtc#839](https://github.com/webrtc-rs/webrtc/issues/839),
  [rtc#128](https://github.com/webrtc-rs/rtc/issues/128)). New `crypto-ring` (default) and `crypto-aws-lc-rs`
  Cargo features forward to `rtc`. They are additive: enabling both compiles both providers and
  `ring` remains the resolved default, so a dependency enabling `crypto-aws-lc-rs` cannot silently change
  what an application runs. Building with neither compiles no provider, and the application
  supplies its own.
- `webrtc::peer_connection::crypto` re-exports the provider API, such as the `RTCCryptoProvider` that
  `SettingEngineBuilder::with_crypto_provider` takes, so an application needs no `rtc-crypto` dependency.
- Provider selection is per peer connection, so two connections in one process can use different
  providers. `tests/crypto_provider_integration.rs` covers same-provider, cross-provider, and
  application-supplied pairings end to end — ICE/STUN integrity, the DTLS handshake, and SRTP
  media over a live connection.
- Document pre-1.0 API stability / extensibility policy (see `docs/semver.md`).
- `rtp::Header::padding_size`, from `rtc` ([rtc#327](https://github.com/webrtc-rs/rtc/issues/327)).
  Packets read from a `TrackRemote` say how much padding they carried, and packets written to a
  `TrackLocal` are sent with the padding size the application chooses, for example 255 octets in a
  bandwidth probe. Set it with `Header::with_padding_size`.

### Changed

- **Breaking:** `TrackLocal::bind` takes only a `TrackLocalContext`, which includes the receiver of the track's events, and
  `TrackLocal::unbind` takes the one that the track was bound with. It does nothing if the track has been bound again since.
- The driver takes up to 64 queued RTP and RTCP packets per pass instead of one, so that they are sent
  together. This saves CPU time when many tracks are sent at once.
- A UDP GSO batch is at most 65507 bytes, the most that IPv4 allows. Linux refused larger ones, up to 65535 bytes, so
  that all of their packets were lost.
- TURN over TLS runs on the crypto provider features of this crate, as the rest of the library does, and no longer on a
  backend of rustls. An application that uses rustls itself, with another backend, doesn't panic any more with "Could
  not automatically determine the process-level CryptoProvider". Certificates with a P-521 or an ML-DSA key are no
  longer accepted with `crypto-aws-lc-rs`; they never were with `crypto-ring`.
- `turn_tls::default_provider` returns the provider as rustls takes it, for a certificate verifier of rustls.
- `turns:` servers are reached with the post-quantum key exchange X25519MLKEM768 with `crypto-ring` too, if the server
  has it. With both crypto features on, `TurnTlsConfig::new` uses `ring` and no longer `aws-lc-rs`.
- The crate states the oldest Rust it supports, which is 1.89. `docs/semver.md` says which Cargo features the
  stability policy covers.
- **BREAKING:** `webrtc::error::Error` has 286 variants less. Nothing in rtc or this crate used them; the
  changelog of rtc has examples.
- **BREAKING:** `PeerConnectionBuilder` has no type parameter any more, so write
  `PeerConnectionBuilder::new()` instead of `PeerConnectionBuilder::<String>::new()`. `with_udp_addrs` and
  `with_tcp_addrs` each take any type that implements `ToSocketAddrs`. The addresses are still looked up
  on each bind.
- **BREAKING:** The types of the shared sockets are now called `UdpMux`, `UdpMuxDefault`, `UdpMuxConnHandle`,
  `TcpMux`, `TcpMuxDefault` and `TcpMuxConnHandle`, instead of `UDPMux…` and `TCPMux…`.
- **BREAKING:** `webrtc::peer_connection` no longer re-exports `RTCPeerConnection`, `RTCPeerConnectionEvent`,
  `RTCDataChannelEvent` and `RTCTrackEvent` of rtc, which no API of this crate uses. They are in
  `webrtc::rtc::peer_connection`.
- **BREAKING:** From rtc: `with_ice_disconnected_timeout`, `with_ice_failed_timeout` and
  `with_ice_keepalive_interval` replace `with_ice_timeouts`, `MediaEngine::get_header_extension_id` returns an
  `Option`, and `configure_nack` and `configure_rtcp_reports` return a `Result`.
- **BREAKING:** `get_stats` of `PeerConnection`, `RtpSender` and `RtpReceiver` has no `now` any more and
  uses the clock of the runtime. That of `PeerConnection` returns a `Result`, as the other two do.
- **BREAKING:** `RTCDataChannelId` and `RTCRtpTransceiverId` are types of their own instead of `usize`. The
  number in them is private. Print an id with `{:?}`, and use the position in `get_transceivers` where
  the number of a transceiver was used.
- **BREAKING:** `RTCConfigurationBuilder::with_peer_identitys` is now called `with_peer_identity`. rtc has
  removed types that nothing used, such as `RTCSdpSemantics`; its changelog lists them.
- **BREAKING:** `TurnTlsTrust::Roots` takes certificates in DER, a `Vec<CertificateDer>`, instead of a
  `RootCertStore` of rustls. `webrtc::peer_connection::turn_tls` has `CertificateDer`, and `PemObject` to
  read it from PEM. The types of rustls in that module are not covered by semver, see `docs/semver.md`.
- **BREAKING:** `Ein` and `Eout` of an `Interceptor` are `TaggedInterceptorEvent` instead of `()`. There
  are no events yet, so an interceptor only has to name the type. The values of three `Attribute`s are
  structs, and the parts that rtc's interceptors are made of are private; the changelog of rtc has the
  details.
- **BREAKING:** `DataChannelEvent::OnError` has an `RTCError`, which says what went wrong, as in W3C
  webrtc-pc §11. `OnClose` always follows it.
- **BREAKING:** the optional members of the statistics are `Option`s, as in W3C webrtc-stats. A value
  that is not known is `None`, and is missing in the JSON. It was 0 or an empty string.
  `RTCMediaSourceStats::track_id` is now called `track_identifier`, and the statistics of a remote
  stream appear with the first report of the remote.
- **BREAKING:** the timestamps in the JSON of the statistics are in milliseconds, as those of a browser.
  They were in seconds. The compiler does not tell: check what reads this JSON. JSON that was saved
  before is read with wrong times.
- **BREAKING:** optional members and nullable attributes of W3C webrtc-pc are `Option`s:
  `RTCRtpEncodingParameters::codec` and `max_bitrate`, `RTCRtpCodingParameters::rid`, and
  `RTCRtpContributingSource::audio_level`. An encoding without a codec has `None` instead of an empty
  `RTCRtpCodec`, which is an error now, like an empty RID (RFC 8851 §10). The `with_` methods take
  the same values as before.
- With the default interceptors, a media section that only sends has no `a=extmap` line for TWCC any more:
  `configure_twcc_receiver_only` and `configure_twcc_sender_only` register it for one direction.
- A packet that is forwarded from another connection is sent without the header extensions that are not
  negotiated for sending, instead of not at all.
- **BREAKING:** `RTCRtpEncodingParameters::active` is `true` by default, as in W3C webrtc-pc.
- **BREAKING:** `RTCRtpTransceiverDirection::Stopped`: `RtpTransceiver::direction` returns it from `stop` on,
  and `current_direction` once a negotiation has rejected the media section.
- **BREAKING:** `RtpTransceiver::current_direction` returns an `Option`, which is `None` if the
  transceiver was never negotiated. `RtpTransceiver::set_direction` returns an error if the
  transceiver is stopped, and for `Stopped`: use `stop`.
- **`RtpSender::track` and `RtpReceiver::track` are `async` and return an owned `Arc`**
  ([#1039](https://github.com/webrtc-rs/webrtc/issues/1039)), so that the sender's can change with
  `replace_track`. Write `sender.track().await` instead of `sender.track()`, and
  `let track = sender.track().await;` instead of `Arc::clone(sender.track())`.
- **`Track`, `TrackLocal` and `TrackRemote` are sealed**, so that methods can be added without a
  breaking release. An own implementation could only wrap one of the library's tracks, because
  `bind` gives it nothing to send with. Keep the track in your type instead, and give the track to
  `add_track`:

  ```rust
  struct Camera {
      track: Arc<TrackLocalStaticRTP>,
      // ...
  }

  let sender = peer_connection.add_track(camera.track.clone()).await?;
  camera.track.write_rtp(packet).await?;
  ```

  There is no replacement for being told about `bind` and `unbind`.
- **Every public struct and enum is `#[non_exhaustive]`**, here and in `rtc`
  ([#1028](https://github.com/webrtc-rs/webrtc/issues/1028),
  [rtc#448](https://github.com/webrtc-rs/rtc/issues/448)), so that a field or variant can be added
  without a breaking release. The configuration types re-exported from `rtc` are no longer built
  with a struct literal, not even with `..Default::default()`: use
  `RTCIceServer::default().with_urls(urls)`, `RTCDataChannelInit::default().with_ordered(false)`
  and so on, or set the public fields. A `with_` method takes the inner value of an `Option`. In
  this crate, `TokioRuntime` and `SmolRuntime` are built with `default()`, and a `match` on
  `TrySendError`, `TryRecvError` or `BroadcastRecvError` needs a `_` arm.
- **BREAKING:** an interceptor of an application is placed next to a named `Slot`, with
  `Slot::app_side(distance)` or `Slot::wire_side(distance)`, and no longer at a number. For example,
  `Slot::from(14_000)` is now `Slot::App.wire_side(1)`.
- Lost packets are requested as soon as they are missed, again after about one round-trip time, and at
  most 100 times ([rtc#444](https://github.com/webrtc-rs/rtc/issues/444)).
- A received RTP packet with the padding bit set and a padding count of 0 is dropped, as RFC 3550
  section 5.1 does not allow it ([rtc#327](https://github.com/webrtc-rs/rtc/issues/327)).
- `rtc` is on `sansio` 2.0, whose `Protocol::close` takes the time
  ([rtc#341](https://github.com/webrtc-rs/rtc/issues/341)). `PeerConnection::close` is unchanged: it
  passes the runtime's time on, so what it sends is stamped with the time of the close. An
  `Interceptor` implementation that overrides `close` takes the parameter.
- Closing a peer connection raises the ICE connection state change to `Closed` in the core again;
  it had been dropped since 0.21. The driver usually stops before it polls that event, so a handler
  should not rely on seeing it.
- **TURN gathering failures are reported as typed candidate errors**
  ([webrtc#1005](https://github.com/webrtc-rs/webrtc/issues/1005),
  [webrtc#848](https://github.com/webrtc-rs/webrtc/issues/848)). Each failure to gather from a
  TURN server (unsupported URL, name resolution, connection, TLS handshake, allocation) now
  reaches `PeerConnectionEventHandler::on_ice_candidate_error` as one
  `RTCPeerConnectionIceErrorEvent`, and gathering continues with the other servers. Each server
  URL is reported once per gathering: a renegotiation does not report it again, and an ICE
  restart, which keeps a failed server's outcome, reports it once more. Its new `cause()` method
  returns the typed cause, an `RTCIceCandidateErrorCause` (`#[non_exhaustive]`, newly
  re-exported as `webrtc::peer_connection::RTCIceCandidateErrorCause`), read from the W3C
  fields: `error_code` is the server's STUN error code for a rejected allocation
  (`AllocationRejected`) and 701 otherwise, and `error_text` is the server's reason phrase for a
  rejected allocation and a fixed description otherwise. The event's fields and `Default`
  are unchanged. `webrtc::error::Error` gains `ErrTurnAllocateRejected { code,
  reason }` for a TURN server that answers an Allocate with an error; no webrtc call returns it,
  and it reaches the application as the candidate error's `AllocationRejected` cause.
- **Relay candidates report their relay protocol, and `turns:` URLs are no longer skipped
  silently.** A relay candidate reached over UDP or TCP now reports relay
  protocol `Udp` or `Tcp` in its local candidate stats. A `turns:` URL
  without a TLS configuration raises a candidate error where it was skipped without one.
- No cryptography happens in this crate. The TURN client now takes its provider from the peer
  connection (`RTCPeerConnection::crypto_provider()`) rather than constructing one, so a
  connection uses exactly one provider throughout. A CI check asserts `webrtc` depends on no
  crypto implementation.
- **Bind addresses are resolved on every bind, and a wildcard means "every interface"**
  ([webrtc#874](https://github.com/webrtc-rs/webrtc/issues/874)). `with_udp_addrs` /
  `with_tcp_addrs` values are kept as configured instead of being resolved once at construction,
  so the ICE-restart rebind added in [webrtc#868](https://github.com/webrtc-rs/webrtc/issues/868)
  re-resolves them: a host name follows its DNS record, and `0.0.0.0` / `[::]` re-enumerates the
  local interfaces. A wildcard is no longer bound verbatim — one socket is bound per interface
  address (skipping loopback and link-local), which is what makes its host candidates usable, and
  what lets an ICE restart after a Wi-Fi/cellular handover pick up the interfaces the device has
  now. On a host with no usable interface the wildcard is bound as before. Because the configured
  addresses now outlive `build()`, `with_udp_addrs` and `with_tcp_addrs` take a type that is `Send + 'static` —
  owned addresses (`String`, `SocketAddr`, `&'static str`) are unaffected.
- **An address that cannot be bound is skipped rather than fatal**
  ([webrtc#874](https://github.com/webrtc-rs/webrtc/issues/874)). The failure is logged — `warn`
  for an enumerated interface address, `error` for one the application configured — and binding
  continues with the rest; only binding nothing at all is still an error. An address left behind
  by a network handover (`EADDRNOTAVAIL`) therefore no longer costs the connection the interfaces
  that are still there.

### Removed

- **BREAKING:** The Cargo features `turn-tls` and `turn-tls-test-support`. TURN over TLS is always there. Remove them
  from `features`.
- **BREAKING:** `TrackRemoteEvent::OnError` and `OnEnding`, which were never raised.
- **BREAKING:** `RTCOutboundRtpStreamStats::total_encoded_bytes_target`, which was always 0.

### Fixed

- `add_ice_candidate` wakes the driver, so a candidate that arrives after the remote description is checked at
  once, and an mDNS name is queried at once. They waited for the next scheduled check, up to 200 ms.
- `restart_ice()` no longer gathers candidates or replaces sockets by itself. This starts when the next offer
  is applied, as in RFC 9429 section 3.5.1. The application could get the candidates and the end of a
  gathering before it had made the offer.
- Packets dropped because the application does not poll a track are counted and logged at most every
  10 seconds per track, and when it ends or is unbound. Every one of them was logged as an error, with its payload.
- A transceiver that stops unbinds the track of its sender, whether the application stopped it or a
  description rejected its media section. `write_rtp` kept returning `Ok` for packets that were then
  dropped with an error in the log, and `TrackLocal::poll` never ended.
- A track that has been added again, or to another connection, stays bound when its former transceiver
  stops or its former sender is removed. `remove_track` with the sender of a stopped transceiver does nothing,
  as in W3C webrtc-pc.
- ICE-TCP works without a TCP listener ([webrtc#1038](https://github.com/webrtc-rs/webrtc/issues/1038)): a
  connection without `with_tcp_addrs` dials the remote's passive TCP candidates, so that it reaches a public
  server when UDP is blocked. **Behavior change:** every connection now gathers an active TCP candidate for
  each IP address that UDP is bound to. `with_network_types(vec![NetworkType::Udp4, NetworkType::Udp6])`
  turns that off. A connection that may only use relays, or whose ICE is lite, no longer dials these
  candidates, also with a listener.
- `SettingEngineBuilder::with_include_loopback_candidate(true)` makes a wildcard address include the
  loopback interface. It did nothing ([webrtc#1040](https://github.com/webrtc-rs/webrtc/issues/1040)).
- A loopback address is not used to reach a remote STUN or TURN server if another address of its family
  is bound. It cannot, and `on_ice_candidate_error` reported a TURN server that worked.
- The H.265 payloader skips a NAL unit that is shorter than its two-byte header. It panicked.
- `apply_constraints(None)` of a track removes the constraints. It did nothing.
- In the statistics, `jitter` is in seconds, `packets_received` of `remote-inbound-rtp` is the number of
  packets, `round_trip_time` is measured, also with the reports of a peer that sends media itself, and
  the priority of a candidate is the whole number.
- A sender whose encoding names no codec answers NACKs, sends sender reports, and takes part in
  congestion control and FlexFEC. The interceptors did not know its stream.
- A sender takes over `active`, `max_bitrate`, `max_framerate` and `scale_resolution_down_by` from the
  encodings of its track. They were lost.
- A connection whose DTLS handshake times out, or whose certificate a peer refuses, goes to `Failed`,
  and its data channels get `OnError` and then `OnClose`. The application was not told before, and a
  timeout ended the driver of the connection.
- Packets that RTX has recovered are no longer requested again
  ([rtc#436](https://github.com/webrtc-rs/rtc/issues/436)).
- FlexFEC works together with TWCC: packets are rebuilt with the right payload, repair packets are
  reported as received, and rebuilt ones as lost ([rtc#437](https://github.com/webrtc-rs/rtc/issues/437),
  [rtc#438](https://github.com/webrtc-rs/rtc/issues/438)). An interceptor of your own that adds a
  header extension belongs on the application side of `Slot::FecEncoder`.
- With congestion control, random loss below 10 % no longer brings the target rate down to the
  minimum, and audio does not wait behind video
  ([rtc#439](https://github.com/webrtc-rs/rtc/issues/439),
  [rtc#440](https://github.com/webrtc-rs/rtc/issues/440)).
- A transceiver added after a remote offer was applied, and its sender, keep working when that offer
  is rolled back.
- `PeerConnection::get_transceivers`, `get_senders` and `get_receivers` return what they list in the
  order the transceivers were added, instead of a random one
  ([webrtc#1026](https://github.com/webrtc-rs/webrtc/issues/1026)).
- `TrackLocalStaticSample::write_sample` rounds the duration of a sample to the RTP clock. It rounded
  down, so the RTP timestamps of 30 fps video fell behind by one unit per frame.
- **A refused offer no longer makes a later one replace the sockets**
  ([webrtc#1001](https://github.com/webrtc-rs/webrtc/issues/1001)). With
  `with_discard_local_candidates_during_ice_restart`, an offer to restart ICE that
  `set_remote_description` refuses changes nothing. With the `rtc` update, that goes for the
  session as a whole, and offers as endpoints other than browsers make them are handled
  ([webrtc#994](https://github.com/webrtc-rs/webrtc/issues/994) to
  [webrtc#1000](https://github.com/webrtc-rs/webrtc/issues/1000)).
- **Only the section whose transport is used counts for an ICE restart**
  ([webrtc#1001](https://github.com/webrtc-rs/webrtc/issues/1001)). The credentials of a disabled
  section of an offer could make `with_discard_local_candidates_during_ice_restart` replace working
  sockets, or keep them although ICE restarted. Nor are its ICE-TCP candidates dialed.
- An ICE restart also replaces credentials set with `SettingEngineBuilder::with_ice_credentials`
  (RFC 8445 §9), with generated ones or those that the new
  `SettingEngineBuilder::with_ice_restart_credentials` provides. A connection on a UDP or TCP mux
  refused to restart with them, going by a guess which section of an offer counts.
- `SettingEngineBuilder::with_nat_1to1_ips` takes effect again
  ([#985](https://github.com/webrtc-rs/webrtc/issues/985)). With `RTCIceCandidateType::Host`,
  gathered host candidates are advertised at the external IP instead of the private one; with
  `RTCIceCandidateType::Srflx`, each UDP host candidate is followed by a server reflexive candidate
  at the external IP. An invalid mapping now fails `PeerConnectionBuilder::build`.
- `RtpSender::replace_track` binds the replacement track
  ([#1006](https://github.com/webrtc-rs/webrtc/issues/1006)). The new track can write, and its
  `TrackLocal::poll` receives the RTCP feedback about the sender; the replaced track is unbound, so
  writing to it fails and its event stream ends. The replacement used to stay unbound, failing every
  write with "track is not binding yet", while the old track kept sending. A replacement must have
  the sender's RIDs and SSRCs, or leave the SSRCs unset to take the sender's: one that differs is
  refused with `ErrRTPSenderNewTrackHasIncorrectEnvelope`, as it cannot be sent without
  renegotiation.
  There is no `replace_track(None)`; to stop sending, use `PeerConnection::remove_track`.
- `RtpSender::track` returns the track that is sent now
  ([#1039](https://github.com/webrtc-rs/webrtc/issues/1039)). After `replace_track` it kept
  returning the track the sender was created with.
- **Each relay candidate has its own local preference (RFC 8445 §5.1.2.1).** Every relay
  candidate took local preference 65535, so two TURN servers, or one reached from two local
  addresses, gave relay candidates of equal priority, which the RFC forbids. Each now takes the
  next local preference down in a band for how its server is reached: over UDP from 65535, over
  TCP from 64535 (it ranked with UDP before), over TLS from 63535. A single relay over UDP keeps
  65535.
- **ICE server hostnames resolve concurrently, off the driver loop, with a per-server timeout,
  and one invalid TURN server entry no longer aborts the gather** (surfaced by
  [live777#499](https://github.com/binbat/live777/issues/499)). Both gatherers resolved server
  hostnames one at a time with no bound, inside the driver's event loop, so a slow or
  black-holed resolver froze the whole peer — candidate delivery, media, consent checks —
  unboundedly, and N slow servers cost N times the delay. Resolutions now run concurrently in a
  task of their own, each capped at a 5 s `DNS_RESOLUTION_TIMEOUT`, and report back to the
  driver when done; literal addresses still resolve inline. Host candidates go out at once,
  and a STUN or TURN server that never answers is skipped with a warning while the rest gather
  normally.
  Separately, `RTCTurnRelayer::gather` propagated `RTCIceServer::urls()` validation errors, so
  one entry that fails validation — a `turn:` URL without credentials, a malformed URL — cost
  the relay candidates of *every* entry; the entry is now skipped, matching the STUN
  gatherer's per-URL behavior. Crate-internal DNS hooks on `MockRuntime` (delayed and
  never-answering resolutions) test this on virtual time; they are not public API.
- STUN Binding requests sent while gathering server-reflexive candidates now use a random
  transaction ID instead of an all-zero one, as RFC 8489 section 5 requires
  ([rtc#283](https://github.com/webrtc-rs/rtc/issues/283)).
- Active ICE-TCP now dials passive TCP candidates carried in the remote description, not only
  trickled ones, so peers that do not trickle (full-SDP or WHIP-style signaling) and are limited
  to TCP connect instead of staying in `Checking`
  ([webrtc#920](https://github.com/webrtc-rs/webrtc/issues/920)). A remote address
  that has a stream, or is being dialed, is not dialed again, so a candidate seen both in the SDP
  and via `add_ice_candidate`, or repeated in a renegotiation, opens no extra stream; one whose
  dial failed or whose stream closed is dialed again when the remote next offers it. The addresses
  are dialed again when an ICE restart replaces the transports. A connection without a TCP listener,
  which has no TCP candidate of its own to pair them with, dials none of them, trickled ones
  included, and at most 64 are kept.
- A failure to open the mDNS socket no longer fails `PeerConnectionBuilder::build()` or an ICE
  restart ([webrtc#989](https://github.com/webrtc-rs/webrtc/issues/989)). Joining `224.0.0.251`
  on the default interface can fail, for example with `WSAEHOSTUNREACH` (10065) on Windows hosts
  with no usable default multicast interface, and the error used to abort the bind before any
  UDP or TCP socket existed. The UDP and TCP sockets are now bound first. In `QueryAndGather`
  mode, mDNS tries the configured local IPv4 address first and answers only on that interface
  (RFC 6762 §14). Queries can fall back to the default interface and then other bound IPv4
  addresses. If every attempt fails, the connection continues without
  mDNS, as `rtc-ice` already does, and still offers its `.local` candidates
  (draft-ietf-mmusic-mdns-ice-candidates §3.1).
- `close()` on a connection whose selected pair is relayed through TURN, UDP relays included,
  now sends its SCTP ABORT and DTLS `close_notify` before releasing the allocations. They used
  to be dropped, because the release removes the relayed addresses first, so the remote
  noticed the close only through ICE consent: in the mock reproduction its data channel had
  still not closed 60 s after `close()`. The remote now receives the ABORT and `close_notify`
  at once, so its data channels close immediately, and the TURN Refresh with lifetime 0
  follows. The remote's ICE connection state still changes only when consent expires.

### Security

- `Debug` of `RTCConfiguration` and `RTCIceServer` no longer prints the TURN credential. Logs of an
  application that printed one of them with an earlier version contain it.

## [0.20.0] - 2026-07-31

### Added

- The async `webrtc` v0.20.0 is a clean, ergonomic, runtime-agnostic rewrite on top of a Sans-I/O core `rtc`;
- It ships with Tokio and smol runtime backends, and any other runtime can be plugged in by implementing one trait.

[Unreleased]: https://github.com/webrtc-rs/webrtc/compare/0.20.0...HEAD

[0.20.1]: https://github.com/webrtc-rs/webrtc/compare/0.20.0...0.20.1

[0.20.0]: https://github.com/webrtc-rs/webrtc/releases/tag/0.20.0
