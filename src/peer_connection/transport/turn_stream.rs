//! Streams to TURN servers: how the relayer reaches a server, and how the bytes on a stream to
//! it are protected.

use crate::runtime::Elapsed;
use rtc::ice::url::Url as IceUrl;
use rtc::peer_connection::event::RTCIceCandidateErrorCause;
use std::io;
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

/// Why a stream to a TURN server could not be opened.
#[derive(Debug)]
pub(crate) enum TurnStreamConnectError {
    /// The TCP connection could not be made.
    Connect(io::Error),
    /// The TCP connection was not established before the connect deadline.
    ConnectTimedOut,
}

impl TurnStreamConnectError {
    /// Returns what a connect bounded by the connect deadline produced: its value, `Connect`
    /// when it failed in time, or `ConnectTimedOut` when the deadline elapsed first.
    pub(crate) fn from_deadline<T>(
        outcome: std::result::Result<io::Result<T>, Elapsed>,
    ) -> std::result::Result<T, Self> {
        match outcome {
            Ok(connected) => connected.map_err(Self::Connect),
            Err(Elapsed) => Err(Self::ConnectTimedOut),
        }
    }

    /// Returns the candidate error cause this failure reports.
    pub(crate) fn cause(&self) -> RTCIceCandidateErrorCause {
        match self {
            Self::Connect(_) => RTCIceCandidateErrorCause::ConnectFailed,
            Self::ConnectTimedOut => RTCIceCandidateErrorCause::ConnectTimedOut,
        }
    }
}

impl std::fmt::Display for TurnStreamConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(err) => err.fmt(f),
            Self::ConnectTimedOut => f.write_str("connect deadline passed"),
        }
    }
}

/// How a stream to a TURN server is secured once connected, settled where the server is
/// accepted.
#[derive(Clone, Debug)]
pub(crate) enum TurnStreamProtection {
    Plain,
}

#[cfg(test)]
mod connect_deadline_tests {
    use super::*;

    #[test]
    fn a_connect_cut_off_by_its_deadline_is_connect_timed_out() {
        let outcome = TurnStreamConnectError::from_deadline::<()>(Err(Elapsed));
        assert!(matches!(
            outcome,
            Err(TurnStreamConnectError::ConnectTimedOut)
        ));
        assert_eq!(
            outcome.unwrap_err().cause(),
            RTCIceCandidateErrorCause::ConnectTimedOut
        );
    }

    #[test]
    fn a_connect_that_failed_in_time_is_connect_failed() {
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        let outcome = TurnStreamConnectError::from_deadline::<()>(Ok(Err(refused)));
        let Err(TurnStreamConnectError::Connect(err)) = &outcome else {
            panic!("expected Connect, got {outcome:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
        assert_eq!(
            outcome.unwrap_err().cause(),
            RTCIceCandidateErrorCause::ConnectFailed
        );
    }

    #[test]
    fn a_connect_that_succeeded_in_time_yields_its_stream() {
        assert!(matches!(
            TurnStreamConnectError::from_deadline(Ok(Ok(7))),
            Ok(7)
        ));
    }
}
