//! Streams to TURN servers: how the relayer reaches a server, and how the bytes on a stream to
//! it are protected.

use rtc::ice::url::Url as IceUrl;
use std::sync::atomic::{AtomicU64, Ordering};

/// How the relayer reaches a TURN server, derived once from the server's URL.
#[derive(Clone, Debug)]
pub(crate) enum RelayServerTransport {
    Udp,
    /// A TCP connection, protected as given.
    Tcp(TurnStreamProtection),
}

/// Identifies a connect to a TURN server across relayer instances: an ICE restart builds a new
/// relayer, and a connect the old one asked for must not be mistaken for one the new one did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TurnStreamConnectId(u64);

impl TurnStreamConnectId {
    /// Returns an id no earlier call in this process has returned.
    pub(crate) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// A TURN server awaiting resolution.
pub(crate) struct PendingServer {
    pub(crate) url: IceUrl,
    /// The server's `host:port`, as given to the resolver.
    pub(crate) address: String,
    pub(crate) transport: RelayServerTransport,
}

/// How a stream to a TURN server is secured once connected, settled where the server is
/// accepted.
#[derive(Clone, Debug)]
pub(crate) enum TurnStreamProtection {
    Plain,
}
