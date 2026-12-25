# dtls changelog

## Unreleased

* Bound what a peer can make a connection hold before the handshake is done: records that arrive before their keys, and fragments and messages of the handshake. Reassembly no longer recurses per fragment. A CBC, GCM or CCM record too short for its MAC or tag is an error instead of a panic.
* A server now negotiates only a cipher suite its certificate can be used with (RFC 5246 section 7.4.2): ECDHE_ECDSA suites for ECDSA and Ed25519 keys. Before, a client that listed an ECDHE_RSA suite first could get it with an ECDSA certificate. A server whose certificate fits none of its configured suites now fails in `DTLSConn::new` and `listen` with the new `Error::ErrNoCipherSuiteForCertificate`, instead of handshaking only with lenient peers. With no acceptable suite the server sends a handshake_failure alert instead of insufficient_security, and it rejects a second ClientHello that no longer offers the suite chosen from the first (RFC 6347 section 4.2.1) [#982](https://github.com/webrtc-rs/webrtc/pull/982)
* Encrypt and send application data in the task that calls `DTLSConn::write` instead of a round trip through the writer task; handshake flights and alerts still use the writer task. Each write yields once after sending, so a loop of writes can't starve the peer's reader on a current-thread runtime. With concurrent writers, records can leave out of sequence-number order, by at most the number of writers, which the peer's replay window accepts. A write that times out before its record is sent now drops the record instead of sending it after returning `ErrDeadlineExceeded`. `close()` waits for records already being sent, so none follows close_notify [#983](https://github.com/webrtc-rs/webrtc/pull/983)
* Add `DTLSConn::new_with_optional_srtp` to allow a handshake without a shared SRTP profile (RFC 5764 section 4.1.1). `DTLSConn::new` keeps its strict checks [#1035](https://github.com/webrtc-rs/webrtc/pull/1035)
* A client that did not offer `use_srtp` rejects one from the server with an unsupported_extension alert instead of illegal_parameter (RFC 5246 section 7.4.1.4) [#1062](https://github.com/webrtc-rs/webrtc/pull/1062)

## v0.7.1

* Added support for insecure/deprecated signature verification
  algorithms [#342](https://github.com/webrtc-rs/webrtc/pull/342) by [@chuigda](https://github.com/chuigda).

## v0.7.0

* Increased minimum support rust version to `1.60.0`.
* Add `RTCCertificate::from_pem` and `RTCCertificate::serialize_pem` (only work with `pem` feature
  enabled) [#333](https://github.com/webrtc-rs/webrtc/pull/333)

### Breaking

* Increased required `webrtc-util` version to `0.7.0`, with this change some methods in `DTLSConn` that implement
  `webrtc_util::Conn` have changed from async to sync.

## v0.6.0

* [#254 [DTLS] Add NamedCurve::P384](https://github.com/webrtc-rs/webrtc/pull/254) contributed
  by [neonphog](https://github.com/neonphog)
* Increased min version of `log` dependency to
  `0.4.16`. [#250 Fix log at ^0.4.16 to make tests compile](https://github.com/webrtc-rs/webrtc/pull/250)
  by [@k0nserv](https://github.com/k0nserv).
* Increased serde's minimum version to
  1.0.110 [#243 Fixes for cargo minimal-versions](https://github.com/webrtc-rs/webrtc/pull/243) contributed
  by [algesten](https://github.com/algesten)

## Prior to 0.6.0

Before 0.6.0 there was no changelog, previous changes are sometimes, but not always, available in
the [GitHub Releases](https://github.com/webrtc-rs/dtls/releases).
