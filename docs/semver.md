# API stability policy

This document records how `webrtc` keeps its public API extensible, and the specific
decisions taken before 1.0. It exists because the two mechanisms below **cannot be
introduced after 1.0** — adding either one is itself a breaking change, so the window to
apply them closes when the major version lands.

See also `rtc/docs/semver.md`, which records the same decisions for the sans-I/O core and
the protocol subcrates.

## The two mechanisms

### `#[non_exhaustive]`

> Every public struct and every public enum is `#[non_exhaustive]`. There are no exceptions.

New fields and variants can then be added in a minor release instead of a major one. Deciding
case by case has a cost of its own: each exception must be argued for, recorded and kept in
mind. One rule can be checked by a tool. A struct with a private field needs no attribute: code
outside its crate already cannot build it with a literal.

What it means for code outside the crate, which includes this crate's own examples, integration
tests and benchmarks:

- A `match` on the enum needs a `_` arm.
- The struct cannot be built with a literal, not even with `..Default::default()`, and a pattern
  that names its fields ends in `..`. A struct that applications build therefore has a `Default`
  with `with_` methods, or a `new`; `TokioRuntime` and `SmolRuntime` are built with `default()`.
  `rtc/docs/semver.md` describes this for the types that come from `rtc`.

Clippy's `exhaustive_structs` and `exhaustive_enums` lints are set to `deny` in `Cargo.toml`, and
CI runs them with all features. To run the same check:

```sh
cargo clippy --all-features -- -D clippy::exhaustive_structs -D clippy::exhaustive_enums
```

### Sealed traits

A trait with a private supertrait cannot be implemented downstream:

```rust
pub(crate) mod sealed {
    pub trait Sealed {}
}

pub trait PeerConnection: crate::sealed::Sealed + Send + Sync + 'static { /* … */ }
```

Sealing buys the ability to **add required methods in a minor release** — impossible for an
open trait, where a new method breaks every downstream implementation. The cost is absolute:
nobody outside the crate can implement it, ever.

The rule we apply:

> Seal a trait when this library is the only meaningful implementor — the trait describes an
> object we construct and hand out. Keep it open when it is an extension point that exists
> precisely so users can plug in their own type.

## Decisions — traits

`webrtc` declares 20 public traits: 11 sealed and 9 open.

**Sealed** (library-implemented; sealing enables compatible method additions):

| Trait | Implemented by |
|---|---|
| `PeerConnection` | `PeerConnectionImpl` |
| `DataChannel` | `DataChannelImpl` |
| `RtpSender` | `RtpSenderImpl` |
| `RtpReceiver` | `RtpReceiverImpl` |
| `RtpTransceiver` | `RtpTransceiverImpl` |
| `SctpTransport` | `SctpTransportImpl` |
| `DtlsTransport` | `DtlsTransportImpl` |
| `IceTransport` | `IceTransportImpl` |
| `Track` | the three track types below |
| `TrackLocal` | `TrackLocalStaticRTP`, `TrackLocalStaticSample` |
| `TrackRemote` | `TrackRemoteStaticRTP` |

The track traits are sealed since 0.22. An implementation outside this crate could not send
anything by itself: `TrackLocalContext`, which `bind` receives, has no public fields or methods. An
application with its own media source keeps a `TrackLocalStaticRTP` or `TrackLocalStaticSample` and
writes to it.

**Open** (user extension points — sealing these would defeat their purpose):

| Trait | Why open |
|---|---|
| `Runtime` | The pluggable-runtime design depends on downstream implementations. |
| `AsyncUdpSocket`, `AsyncTcpListener`, `AsyncTcpStream`, `AsyncInterval`, `JoinHandle` | Same extension surface as `Runtime`; a custom runtime must supply all of them. |
| `PeerConnectionEventHandler` | The application's callback surface. |
| `UdpMux`, `TcpMux` | An application can share its sockets between connections in its own way. |

Adding a required method to any *open* trait is a breaking change. Add methods with a
default body, or accept the major bump.

## Decisions — re-exported items

Items defined in `rtc` and re-exported here carry the decision recorded in
`rtc/docs/semver.md`; re-exporting one ties this crate's semver to it.

The whole core is `webrtc::rtc`, so a major release of `rtc` is one of this crate too. The modules
also name each type that their API takes or returns. List such names one by one: with a glob, a
new item of `rtc` would become part of this API unseen.

| Item | Path in `webrtc` | Decision |
|---|---|---|
| `RTCIceCandidateErrorCause` | `peer_connection` | `#[non_exhaustive]`: an error taxonomy that grows as transports and server types are added. |
| `TurnTlsConfig` | `peer_connection::turn_tls` | Struct with private fields, built with `TurnTlsConfig::new`. |
| `TurnTlsTrust` | `peer_connection::turn_tls` | `#[non_exhaustive]`: trust sources can be added. |
| `TurnTlsConfigError` | `peer_connection::turn_tls` | `#[non_exhaustive]`: an error taxonomy. |
| `rustls` | `peer_connection::turn_tls::rustls` | The rustls crate the TURN client uses. **Not covered by semver**, like all that names a type of it, such as `TurnTlsTrust::Verifier`: rustls is at 0.x, and a minor release may move to a new version. |
| `default_provider` | `peer_connection::turn_tls` | The crypto provider of `TurnTlsConfig::new`, for a verifier of rustls. Its type is of `rustls`, so it is **not covered by semver** either. |
| `CertificateDer`, `PemObject` | `peer_connection::turn_tls` | Of `rustls-pki-types`, which is at 1.x. `TurnTlsTrust::Roots` takes the first, and the second reads it from PEM. |

The `turn_tls` module re-exports only what `SettingEngineBuilder::with_turn_tls` takes, and what builds it. The
TLS session, server-name and test-support types of `rtc::turn::tls` are not published through
`webrtc`, because no `webrtc` API accepts or returns them.

## Features and the oldest supported Rust

The Cargo features `runtime-tokio` and `crypto-ring` (both default), `runtime-smol` and
`crypto-aws-lc-rs` are part of the API. A new feature is a minor change. Removing one, or taking one out of the default
features, is a breaking change. `semver.yml` checks the API with these features, so a new one has to be added there
by name.

**Not covered** is `runtime-mock`, a feature for tests, and all that it adds.

`rust-version` in `Cargo.toml` is the oldest Rust that builds the library. The MSRV job in CI builds with it. Tests,
examples and benchmarks may need a newer one. Raising it is a minor change, never a patch.

## When adding a new public item

- **New public struct or enum**: mark it `#[non_exhaustive]`. If applications build it, give it a
  `Default` and `with_` methods, or a `new` whose parameters are the values it cannot do without.
- **New public trait**: decide sealed-or-open *at the point of introduction*. If it describes
  something only this crate constructs, seal it — that keeps the door open for method additions.
- **New field or variant**: minor release, no breakage.
- **New method on a sealed trait**: minor release, no breakage.
- **New method on an open trait**: provide a default body, or take the major bump.
