# webrtc-data changelog

## Unreleased

* Add `DataChannel::read_message` to distinguish empty messages from EOF. [#993](https://github.com/webrtc-rs/webrtc/pull/993)
* Remove builder pattern from `data_channel::Config` [#411](https://github.com/webrtc-rs/webrtc/pull/411).
* Reset the SCTP stream when `DataChannel::server` rejects an incoming channel (RFC 8832 section 6) [#1036](https://github.com/webrtc-rs/webrtc/pull/1036)
* Accept a DATA_CHANNEL_OPEN message of any length; one over 8192 bytes, such as with a long label, was rejected (RFC 8832 section 7) [#1064](https://github.com/webrtc-rs/webrtc/pull/1064)

## v0.7.0

* Increased required `webrtc-sctp` version to `0.8.0`.

## v0.6.0

* Increased minimum support rust version to `1.60.0`.
* Do not loose data in `PollDataChannel::poll_write` [#341](https://github.com/webrtc-rs/webrtc/pull/341).
* `PollDataChannel::poll_shutdown`: make sure to flush any writes before shutting down [#340](https://github.com/webrtc-rs/webrtc/pull/340)
* Increased required `webrtc-util` version to `0.7.0`.
* Increased required `webrtc-sctp` version to `0.7.0`.

### Breaking changes

* Make `DataChannel::on_buffered_amount_low` function non-async [#338](https://github.com/webrtc-rs/webrtc/pull/338).

## v0.5.0

* [#16 [PollDataChannel] reset shutdown_fut future after done](https://github.com/webrtc-rs/data/pull/16) by [@melekes](https://github.com/melekes).
* Increase min version of `log` dependency to `0.4.16`. [#250 Fix log at ^0.4.16 to make tests compile](https://github.com/webrtc-rs/webrtc/pull/250) by [@k0nserv](https://github.com/k0nserv).

## Prior to 0.4.0

Before 0.4.0 there was no changelog, previous changes are sometimes, but not always, available in the [GitHub Releases](https://github.com/webrtc-rs/data/releases).
