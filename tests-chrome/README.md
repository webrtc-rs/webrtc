# Integration Tests with Headless Chrome

Use the [regression runner](examples/README.md#regression-checks) for recorded API and example results, capability selection, and CI checks.

See [Testing the example binaries](examples/README.md) for the separate `chrome_examples` suite.

Each case pairs an async `webrtc` peer with a real Google Chrome `RTCPeerConnection`. They replace the integration tests in `tests/` that used a sansio `rtc` peer on the other end; the [migration ledger](migration.md) maps each one. Cargo builds one target from [main.rs](main.rs). The cases are ignored in ordinary Cargo runs. GitHub Actions runs them serially in **Integration Tests with Headless Chrome** and compares discovery against [cases.txt](cases.txt).

The Chrome driver and page helpers come from the [rtc suite](../rtc/tests-chrome) through the pinned `rtc` submodule, so check out submodules first. Cases use the default runtime (Tokio) and the default crypto provider (ring).

## Run locally

Install Google Chrome. Leave `CHROME_BIN` unset for automatic discovery, or point it at the executable.

```bash
cargo test -p webrtc --test chrome_integration -- --ignored --list
cargo test -p webrtc --test chrome_integration -- --ignored --nocapture --test-threads=1
cargo test -p webrtc --test chrome_integration chrome_ice_restart:: -- --ignored --nocapture --test-threads=1
```

## What the tests measure

* **Data channels** ([chrome_data_channels.rs](chrome_data_channels.rs)): either side offers and creates the channel; labels, ordered payloads and echoes; either side closes after numbered messages and the other sees them, then one close.
* **DTLS versions** ([chrome_dtls_versions.rs](chrome_dtls_versions.rs)): either side offers, so each is once the DTLS client, and Chrome must report DTLS 1.3, which both sides allow by default. Two more cases allow DTLS 1.2 only, and Chrome must report that version. Another two allow only the post-quantum key exchange X25519MLKEM768. In the last two, Chrome or webrtc gets a wrong fingerprint and refuses the certificate of the other. Both must then report that the connection has failed, and the data channel of webrtc gets an error and closes. In all other cases of the suite, Chrome must report DTLS 1.3.
* **ICE restart** ([chrome_ice_restart.rs](chrome_ice_restart.rs)): either side offers the restart over a live channel. Both sides must move to new credentials, Chrome's transport must report the new local ufrag, and messages must flow again with webrtc still connected. In a third case the application provides the credentials of webrtc, which shares a UDP socket, for the start and for each restart.
* **ICE-TCP candidates** ([chrome_ice_tcp.rs](chrome_ice_tcp.rs)): webrtc has no TCP listener, and offers or answers with active TCP candidates only (webrtc#1038). Chrome must accept them and connect. Chrome listens on no TCP port, so the TCP connection itself is tested in [ice_tcp_passive.rs](../tests/ice_tcp_passive.rs).
* **Remote tracks** ([chrome_media.rs](chrome_media.rs)): the track given to `on_track` already exposes Chrome's SSRC, the VP8 codec and one coding, and the RTP that follows is on that SSRC. Chrome sends three simulcast rids from one canvas track; webrtc opens each layer on Chrome's SSRC and receives at least 20 packets per layer.
* **Replacing a sending track** ([chrome_replace_track.rs](chrome_replace_track.rs)): `RtpSender::replace_track` with a track on the sender's SSRC, without renegotiation (webrtc#1006). Chrome keeps decoding on the same track and stream, also after a renegotiation, which keeps the sender's `a=msid`. The replacement writes and reads Chrome's key frame requests through `poll()`, while the replaced track can no longer write and its event stream ends. A track on another SSRC, or of another kind, is refused and the current track keeps sending. `RtpSender::track` returns the track that is sent now in each case.
* **Remote track lifecycle** ([chrome_track_lifecycle.rs](chrome_track_lifecycle.rs)): Chrome setting its sending transceiver `inactive` mutes webrtc's `TrackRemote` (`OnMute`), and resuming it unmutes it once media flows (`OnUnmute`). Chrome stopping the transceiver, or webrtc closing the connection, ends the track (`OnEnded`), after which `poll()` returns `None`.
* **Transceiver stop and renegotiation** ([chrome_transceiver_stop.rs](chrome_transceiver_stop.rs)): async counterparts of `rtc#416` covering stop before offer, stopping the sole video transceiver, hold/resume (`Inactive` → `Sendrecv`), MID recycling with a fresh video track, Chrome-initiated reverse stop, and stopping the BUNDLE-tag (mid 0) video transceiver in both directions while audio continues.
* **Samples written together** ([chrome_write_samples.rs](chrome_write_samples.rs)): `SampleWriter::write_samples` with three 20 ms Opus frames at a time (rtc#323). Each is a packet with its own timestamp, so Chrome plays them with no packet lost or discarded and at most a quarter of the audio concealed.

webrtc binds 127.0.0.1 and Chrome hides its host candidates behind mDNS names, so most pairs are peer-reflexive on webrtc's side.
