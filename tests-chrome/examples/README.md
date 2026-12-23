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

From the repository root, use Python 3.11 or newer for the inventory helper. It checks Cargo targets against the manifest and compares the registered cases with libtest discovery. With `--run`, it builds the selected binaries before case deadlines start and validates each result against the selected scenario IDs.

```bash
python3 tests-chrome/examples/inventory.py
python3 tests-chrome/examples/inventory.py --run E F
python3 tests-chrome/examples/inventory.py --run A B C D E F
python3 tests-chrome/examples/inventory.py --run A B C D E F --dtls planned
```

`--dtls` takes `dtls12`, `dtls13` and `both`. It runs every selected case once per value, and gives that value to the `--dtls` argument of the examples. `planned` is what CI uses: every case with `dtls12`, and the few that are marked `all_dtls = true` in [coverage.toml](../coverage.toml) with all three values. Without `--dtls`, the cases run with `dtls12`. Chrome supports both versions, so `both` has to give DTLS 1.3. Whenever a peer connection of a page is connected, the suite reads `tlsVersion` from its statistics. A case fails if that is another version, or if a browser case shows none.

Cargo can also run the suite directly. Prebuild on a cold checkout to avoid spending a case's deadline on compilation.

```bash
cargo build -p webrtc --examples
cargo build --manifest-path rtc/Cargo.toml -p rtc-turn --example turn_server_udp
cargo test -p webrtc --test chrome_examples -- --ignored --nocapture --test-threads=1
cargo test -p webrtc --test chrome_examples -- --ignored --exact recovery::e01_play_fec_loss --nocapture
```

With Cargo, set `CHROME_EXAMPLES_DTLS` to one of the three values, or leave it out for the default of the examples.

Ordinary Cargo runs leave these cases ignored.

## What the groups exercise

| Group | IDs | Evidence |
|---|---|---|
| A | A01–A07 | Data-channel messages, close events, flow control under a stalled browser, HTTP and WebSocket signaling |
| B | B01–B09 | ICE restart, trickle candidates, local STUN and TURN, mDNS, active and passive ICE-TCP |
| C | C01–C08 | Playback and recording, decoded media, file structure, renegotiation, playlist control and encoded transforms |
| D | D01–D08 | Reflection, broadcast, track swaps, RTP input and output, RTCP, stats and simulcast |
| E | E01–E03 | FlexFEC with induced loss in both directions, and bitrate transitions across a shaped link |
| F | F01–F06 | Several sessions on one UDP or TCP port, multi-pair data-channel benches, simulcast through `add_transceiver_from_kind`, and a peer connection on a third-party runtime |

When a demo includes a page the harness drives its controls through the Chrome DevTools Protocol. Other cases use local pages that implement the demo's signaling contract. Chrome cannot take the passive ICE-TCP role, so `ice-tcp-active-offer` is run against `ice-tcp-passive-answer`.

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
| broadcast, custom-runtime `--answer`, udp-mux, tcp-mux | They stop a session on `failed` or `closed`. A remote hang-up closes the data channel at once but leaves the connection to ICE consent expiry (RFC 7675), so this takes about 30 seconds. | D02, F01, F02 and F06 allow that long. |

## Regression checks

The manifest describes the intended coverage. The runner writes actual results to `target/chrome/report.json` by default. Supply a different `--report` for each run you want to keep. The commands below use Python 3.11 or later from the repository root.

```bash
# Compare both Cargo test targets and every example with the checked-in inventory.
python3 tests-chrome/examples/inventory.py
python3 tests-chrome/examples/inventory.py --api
python3 tests-chrome/examples/inventory.py --portable
python3 tests-chrome/examples/inventory.py --only A01/data_channels B07/ice_tcp
python3 tests-chrome/examples/inventory.py --capability mdns
python3 tests-chrome/examples/inventory.py --capability hevc
python3 tests-chrome/examples/inventory.py --risk --seed 417 --repeat 3
```

- `--portable` selects API and example cases without a specialist capability tag. The PR jobs cover a larger set. Use `--run A B C D E F` for all example cases.
- `--capability` selects one of `av1`, `h264`, `hevc`, `mdns`, `ice-tcp`, `nat`, `turn` or `loss`. The selected capability is mandatory. `--strict` applies that policy to any other selection. An empty selection fails.
- `--risk` exercises transitions and longer sessions. The seed controls case order and ICE-TCP message sizes. Browser timing and real ICE traffic remain nondeterministic. Use `--extended` with `--only` to reproduce the scheduled load for one case.

Each exact test runs in a separate process. The JSON records both revisions, browser and OS, selection, elapsed seconds, scenario IDs, results and any nested variant checks. Outcomes separate direct browser passes, page-controlled demos, negative checks, native peers, unsupported capabilities, blocked starts and failures. B08 and B09 share one native execution and retain both IDs. Unsupported HEVC runs still exercise rejection. They never count as direct playback or recording evidence. See [local gap records](../GAPS.md) for constraints and expiry dates.

### CI

**Integration Tests with Headless Chrome** runs the API cases. Six example jobs run groups A through F with `--dtls planned` and at most four concurrent workers, one serial test stream per runner. Each uploads its report and log even on failure. **Chrome coverage** checks all seven reports at the expected revision and requires every upstream job to succeed. Use this status for branch protection. To audit downloaded reports locally, place `api.json` and `A.json` through `F.json` in one directory and pass it to `--aggregate` at the matching commit.

**Extended Chrome coverage** runs on Mondays, version tags and manual dispatch. Run it manually on the release candidate before tagging. Stable and Beta repeat high-risk cases. Network jobs use isolated Ubuntu runners by default. Set the repository variable `CHROME_NETWORK_RUNNER` to a dedicated runner label if needed. Set `CHROME_HEVC_RUNNER` to a trusted runner label with working Chrome H.265 send and receive. Without that assignment the workflow reports missing hardware. Dedicated runners need Python 3.11+, Rust, FFmpeg, Chrome and the network access described above.

### Updating coverage

1. Stage example source, fixture, page and documentation changes. Run `python3 tests-chrome/examples/inventory.py --sources` and compare the changed directories with `[sources]` in [coverage.toml](../coverage.toml). Review CLI options, environment switches, routes and demo controls before replacing the affected digests. For unchanged behavior, record the reason alongside the digest or in the review.
2. Add a stable scenario ID and exact libtest name for each new case. A case inherits the target's runtime, fixture, role, owner, source, features and evidence. Its ID prefix selects the CI group. Add an explicit verdict marker for each independently checked variant in a loop. Keep API IDs in `[api]` and libtest names in [cases.txt](../cases.txt) synchronized.
3. Check discovery again and exercise the changed scenarios. Include a failure control. Expired gap records fail validation. Retire a gap when covered or document what is still missing before extending its review date.
