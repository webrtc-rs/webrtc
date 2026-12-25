# webrtc-sctp changelog

## Unreleased

* Bound what a peer can make an association hold: early and unanswered stream reset requests, small chunks, TSNs far ahead, and unread data of streams it has reset, which now counts against the receive window until it is read or the stream is dropped. The cost of a DATA chunk no longer grows with the number of streams. A chunk counts for at least 128 bytes against the receive window, so many small messages that are not read close it sooner than before. A FORWARD TSN chunk no longer takes time proportional to the distance it covers, and one too short for its TSN is an error instead of a panic. An INIT whose length leaves out the padding of its last parameter no longer panics.
* Wake the write loop when a message larger than the send queue (128 KiB) fills it; on an idle association, writing such a message never finished [#1064](https://github.com/webrtc-rs/webrtc/pull/1064)
* Reset the outgoing stream in answer to a peer's stream reset only after the data already written to it; that data went out above the Sender's Last Assigned TSN of the reset, where the peer takes it for data of the next stream with the same identifier [#961](https://github.com/webrtc-rs/webrtc/issues/961)
* Allow cancelled stream shutdown to be retried without leaking receive capacity or losing the stream reset. [#993](https://github.com/webrtc-rs/webrtc/pull/993)
* Release receive window space for incomplete and unreachable messages on local read shutdown. [#993](https://github.com/webrtc-rs/webrtc/pull/993)
* Register for the read wakeup before checking the reassembly queue and `read_shutdown`; a stream reset landing between the check and the wait was missed (`notify_waiters` stores no permit) and the reader waited forever [#991](https://github.com/webrtc-rs/webrtc/pull/991)
* Read data already in the reassembly queue before honouring an incoming stream reset; `read_sctp` returned EOF early and dropped the last message sent before a data channel close [#991](https://github.com/webrtc-rs/webrtc/pull/991)
* Marshal each batch of packets from `gather_outbound` in one `spawn_blocking` instead of one per packet, cutting the write loop's blocking-pool round trips (and the pool's lock contention) by the batch size; packet order and the read loop's fairness are unchanged [#941](https://github.com/webrtc-rs/webrtc/pull/941)
* Expose the association MTU (SCTP packet size budget) in `Config` as `mtu`; 0 keeps the default. Allows matching the real path MTU on networks where the default is wrong in either direction [#754](https://github.com/webrtc-rs/webrtc/issues/754) [#806](https://github.com/webrtc-rs/webrtc/issues/806)
* Lower `INITIAL_MTU` from 1228 to 1191, matching libwebrtc's `kMaxSafeMTUSize`, so the worst-case wire packet fits 1280 byte paths (the IPv6 minimum MTU and the tunnel MTU of WireGuard-family VPNs). With no PMTUD, the old value made delivery of full-size DATA chunks depend on IP fragmentation surviving the path, stalling the association forever where it does not [#806](https://github.com/webrtc-rs/webrtc/issues/806)
* Use the new algorithm in crc crate for better throughput [#569](https://github.com/webrtc-rs/webrtc/pull/569)

### Breaking

* `association::Config` gained a `mtu` field; struct-literal constructors need `mtu: 0` for the previous behavior

## v0.8.0

* Fix 'attempt to add with overflow' panic in dev profile [#393](https://github.com/webrtc-rs/webrtc/pull/393)
* Limit the bytes in the PendingQueue to avoid packets accumulating there uncontrollably [#367](https://github.com/webrtc-rs/webrtc/pull/367).
* Improve algorithm used to push to pending queue from O(n*log(n)) to O(log(n)) [#365](https://github.com/webrtc-rs/webrtc/pull/365).
* Reuse as many allocations as possible when marshaling [#364](https://github.com/webrtc-rs/webrtc/pull/364).
* The lock for the internal association was contended badly because marshaling was done while still in a critical section and also tokio was scheduling tasks badly [#363](https://github.com/webrtc-rs/webrtc/pull/363).

### Breaking

* Make `sctp::Stream::write` & `sctp::Stream::write_sctp` async again [#367](https://github.com/webrtc-rs/webrtc/pull/367).

## v0.7.0

* Increased minimum support rust version to `1.60.0`.
* Do not loose data in `PollStream::poll_write` [#341](https://github.com/webrtc-rs/webrtc/pull/341).
* `PollStream::poll_shutdown`: make sure to flush any writes before shutting down [#340](https://github.com/webrtc-rs/webrtc/pull/340).
* Fixed a possible bug when adding chunks to pending queue [#345](https://github.com/webrtc-rs/webrtc/pull/345).
* Increased required `webrtc-util` version to `0.7.0`.

### Breaking changes

* Make `Stream::on_buffered_amount_low` function non-async [#338](https://github.com/webrtc-rs/webrtc/pull/338).
* Make `sctp::Stream::write` & `sctp::Stream::write_sctp` sync [#344](https://github.com/webrtc-rs/webrtc/pull/344).

## v0.6.1

* Increased min version of `log` dependency to `0.4.16`. [#250 Fix log at ^0.4.16 to make tests compile](https://github.com/webrtc-rs/webrtc/pull/250) by [@k0nserv](https://github.com/k0nserv).
* [#245 Fix incorrect chunk type Display for CWR](https://github.com/webrtc-rs/webrtc/pull/245) by [@k0nserv](https://github.com/k0nserv).

## Prior to 0.6.1

Before 0.6.1 there was no changelog, previous changes are sometimes, but not always, available in the [GitHub Releases](https://github.com/webrtc-rs/sctp/releases).
