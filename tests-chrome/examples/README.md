# Testing the example binaries

See [Integration Tests with Headless Chrome](../README.md) for the separate `chrome_integration` suite.

The `chrome_examples` Cargo target exercises the 41 example binaries of the async `webrtc` crate in [examples](../../examples), with Google Chrome as the remote peer. Each case launches the executable Cargo reports, uses an isolated working directory and drives its CLI, page or signaling endpoint. [coverage.toml](../coverage.toml) maps each target to exact test names.

The harness shares its Chrome driver, page helpers, media checks and test fixtures with the [rtc suite](../../rtc/tests-chrome/examples) through the pinned `rtc` submodule, so check out submodules first. Cases run with the default runtime (Tokio) and the default crypto provider (ring): they test the async public API, not the runtime or provider matrix.

## Run locally

Use macOS or Linux with a normal user account, the default Cargo features, Google Chrome, FFmpeg with libvpx and the standard `ps` and `kill` utilities. Chrome discovery checks `CHROME_BIN`, the standard macOS app path and `google-chrome` on PATH. Set `CHROME_BIN` to an executable path to override discovery.

Allow loopback TCP and UDP and local multicast for mDNS. Several examples listen on fixed ports, so leave these free and run cases serially on one host:

| Port | Used by |
|---|---|
| TCP 8080 | Pages and signaling of data-channels-simple, ice-restart, ice-tcp, trickle-ice*, play-from-disk-renegotiation, udp-mux and tcp-mux |
| TCP 8081 | trickle-ice* WebSocket signaling |
| TCP 8443 | ice-tcp ICE-TCP listener, ice-tcp-passive-answer signaling |
| TCP 9002 | tcp-mux shared listener |
| UDP 9002 | udp-mux shared socket |
| UDP 5004 | rtp-to-webrtc input |
| UDP 4000, 4002 | rtp-forwarder output |

The suite supplies its own STUN and TURN endpoints, fake camera and Web Audio source. It needs no public signaling service or capture hardware.

From the repository root, use Python 3.11 or newer for the inventory helper. It checks Cargo targets against the manifest and compares the registered cases with libtest discovery. With `--run`, it builds the selected binaries before case deadlines start and verifies the final test count.

```bash
python3 tests-chrome/examples/inventory.py
python3 tests-chrome/examples/inventory.py --run E G
python3 tests-chrome/examples/inventory.py --run A B C D E G
```

Cargo can also run the suite directly. Prebuild on a cold checkout to avoid spending a case's deadline on compilation.

```bash
cargo build -p webrtc --examples
cargo build --manifest-path rtc/Cargo.toml -p rtc-turn --example turn_server_udp
cargo test -p webrtc --test chrome_examples -- --ignored --nocapture --test-threads=1
cargo test -p webrtc --test chrome_examples -- --ignored --exact recovery::e01_play_fec_loss --nocapture
```

Ordinary Cargo runs leave these cases ignored.

## What the groups exercise

| Group | IDs | Evidence |
|---|---|---|
| A | A01–A07 | Data-channel messages, close events, flow control under a stalled browser, HTTP and WebSocket signaling |
| B | B01–B09 | ICE restart, trickle candidates, local STUN and TURN, mDNS, active and passive ICE-TCP |
| C | C01–C08 | Playback and recording, decoded media, file structure, renegotiation, playlist control and encoded transforms |
| D | D01–D08 | Reflection, broadcast, track swaps, RTP input and output, RTCP, stats and simulcast |
| E | E01–E03 | FlexFEC with induced loss in both directions, and bitrate transitions across a shaped link |
| G | G01–G06 | Several sessions on one UDP or TCP port, multi-pair data-channel benches, simulcast through `add_transceiver_from_kind`, and a peer connection on a third-party runtime |

When a demo includes a page the harness drives its controls through the Chrome DevTools Protocol. Other cases use local pages that implement the demo's signaling contract. Every case uses Chrome as a peer except one: Chrome cannot take the passive ICE-TCP role, so `ice-tcp-active-offer` is run against `ice-tcp-passive-answer`.

Some examples only ran both peers in one process. They now take a switch that leaves one side to a remote peer, and the cases give that side to Chrome:

- `data-channels-flow-control --role requester|responder`
- `data-channels-flow-control-multi` with `FLOW_ROLE=requester|responder`
- `data-channels-stress-bench` with `STRESS_ROLE=requester|responder`
- `custom-runtime --answer`, which answers an offer on its own runtime after the capability walk-through

Codec support varies by host. Without HEVC reception the playback test checks rejection. When Chrome cannot encode a requested codec the recording case reports the limitation and checks that a VP8-only offer is rejected. Read the capability report before counting successful codec paths. FlexFEC needs Chrome's `WebRTC-FlexFEC-03` field trials, which the E01 and E02 cases enable.

## Example behaviour the cases allow for

| Example | Observed | Where the suite allows for it |
|---|---|---|
| data-channels-offer, data-channels-answer | Their periodic messages are binary, not text. | A05 and A06 decode binary messages. |
| trickle-ice | With srflx enabled and host disabled, it still trickles host candidates; it only drops them when relay is the sole type. | B05 expects host candidates whenever srflx is on. |
| ice-tcp-passive-answer | Trickles an active candidate (port 9, RFC 6544 section 4.5) before the passive one. | B09 waits for the passive candidate. |
| rtcp-processing | Hands the application only PLI and FIR, but its transceivers only receive, and a browser sends keyframe requests only for streams it receives. With Chrome it prints no RTCP. | D06 checks that the sender reports stay in the chain and drive receiver reports back to Chrome. |
| rtp-to-webrtc | Forwards the input's payload type unchanged. | D05 sends VP8 as payload type 96, the type it negotiates and its README pipelines use. |
| broadcast, custom-runtime `--answer`, udp-mux, tcp-mux | They stop a session on `failed` or `closed`. A remote hang-up closes the data channel at once but leaves the connection to ICE consent expiry (RFC 7675), so this takes about 30 seconds. | D02, G01, G02 and G06 allow that long. |

## CI and maintenance

The cargo workflow runs each group, A to E and G, in its own Ubuntu job. Check the failing case and child output in the job log or download the failure artifact. Reproduce a case with its fully qualified name and `--exact`. For timing failures check the browser version, machine load and local port use.

When adding an example, add its Cargo target, a positive case prefixed with the lowercase group ID and an entry in the manifest. The inventory rejects missing or unlisted targets and tests. Only the ICE-TCP active/passive pair shares a test between entries.
