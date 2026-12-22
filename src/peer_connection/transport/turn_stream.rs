//! Streams to TURN servers: how the relayer reaches a server, and how the bytes on a stream to
//! it are protected.

#[cfg(feature = "turn-tls")]
use super::tcp_transport::TCP_READ_BUF_LEN;
use crate::runtime::{AsyncTcpStream, Elapsed, Runtime};
#[cfg(feature = "turn-tls")]
use log::info;
use rtc::ice::url::Url as IceUrl;
use rtc::peer_connection::configuration::setting_engine::SettingEngine;
use rtc::peer_connection::event::RTCIceCandidateErrorCause;
use rtc::shared::FourTuple;
use rtc::shared::turn_framing::TurnStreamDecoder;
#[cfg(feature = "turn-tls")]
use rtc::turn::tls::{
    HandshakeProgress, TurnTlsClosed, TurnTlsConfig, TurnTlsHandshake, TurnTlsServerName,
    TurnTlsStartError, TurnTlsStream,
};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "turn-tls")]
use std::time::Duration;

/// How long the TLS handshake with a `turns:` server may take once its TCP connection is up.
#[cfg(feature = "turn-tls")]
pub(crate) const TURN_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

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

/// What protects the bytes on a stream to a TURN server.
#[derive(Debug)]
pub(crate) enum TurnStreamSecurity {
    Plain,
    #[cfg(feature = "turn-tls")]
    Secured(Box<TurnTlsStream>),
}

impl TurnStreamSecurity {
    /// Returns the bytes to write to the stream to send `plaintext`.
    pub(crate) fn seal(&mut self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
        match self {
            Self::Plain => Ok(plaintext.to_vec()),
            #[cfg(feature = "turn-tls")]
            Self::Secured(session) => {
                session.encrypt(plaintext).map_err(io::Error::other)?;
                Ok(session.take_outgoing())
            }
        }
    }

    /// Ends the session: returns the `close_notify` to write before dropping the stream, or
    /// nothing for a plain stream.
    pub(crate) fn close(&mut self) -> Vec<u8> {
        match self {
            Self::Plain => Vec::new(),
            #[cfg(feature = "turn-tls")]
            Self::Secured(session) => {
                session.close();
                session.take_outgoing()
            }
        }
    }

    /// Returns the bytes the session queued for the server and has not handed out, such as the
    /// alert after a failure; nothing for a plain stream.
    pub(crate) fn take_outgoing(&mut self) -> Vec<u8> {
        match self {
            Self::Plain => Vec::new(),
            #[cfg(feature = "turn-tls")]
            Self::Secured(session) => session.take_outgoing(),
        }
    }

    /// Passes bytes read from the stream into `decoder` and returns the bytes to write back to
    /// the server, or an error once the TLS session has ended.
    ///
    /// The session reports a close or failure that arrived behind plaintext only on its next
    /// call, so the next call is made at once; the plaintext still reaches `decoder` first.
    pub(crate) fn open_into(
        &mut self,
        received: &[u8],
        decoder: &mut TurnStreamDecoder,
    ) -> io::Result<Vec<u8>> {
        match self {
            Self::Plain => {
                decoder.extend_from_slice(received);
                Ok(Vec::new())
            }
            #[cfg(feature = "turn-tls")]
            Self::Secured(session) => {
                for input in [received, &[]] {
                    let plaintext = session.decrypt(input).map_err(io::Error::other)?;
                    decoder.extend_from_slice(&plaintext);
                }
                Ok(session.take_outgoing())
            }
        }
    }
}

/// A stream to a TURN server, connected and secured as its transport requires.
#[derive(Debug)]
pub(crate) struct ConnectedTurnStream {
    pub(crate) tuple: FourTuple,
    pub(crate) stream: Arc<dyn AsyncTcpStream>,
    pub(crate) security: TurnStreamSecurity,
}

/// Why a stream to a TURN server could not be opened.
#[derive(Debug)]
pub(crate) enum TurnStreamConnectError {
    /// The TCP connection could not be made.
    Connect(io::Error),
    /// The TCP connection was not established before the connect deadline.
    ConnectTimedOut,
    /// The TCP connection from `local` was made, and its TLS handshake failed.
    #[cfg(feature = "turn-tls")]
    Tls {
        local: SocketAddr,
        error: TurnTlsHandshakeError,
    },
}

/// Why the TLS handshake on a connected stream to a TURN server failed.
#[cfg(feature = "turn-tls")]
#[derive(Debug)]
pub(crate) enum TurnTlsHandshakeError {
    /// rustls refused to start the handshake.
    Start(TurnTlsStartError),
    /// The TLS session ended: the server's certificate was rejected or the protocol failed.
    Closed(TurnTlsClosed),
    /// Reading from or writing to the stream failed, or the server closed it.
    Stream(io::Error),
    /// The handshake did not finish within [`TURN_TLS_HANDSHAKE_TIMEOUT`].
    TimedOut,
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
            #[cfg(feature = "turn-tls")]
            Self::Tls { error, .. } => error.cause(),
        }
    }

    /// Returns the local address of the TCP connection, which exists only once the connect
    /// succeeded.
    pub(crate) fn local(&self) -> Option<SocketAddr> {
        match self {
            Self::Connect(_) | Self::ConnectTimedOut => None,
            #[cfg(feature = "turn-tls")]
            Self::Tls { local, .. } => Some(*local),
        }
    }
}

#[cfg(feature = "turn-tls")]
impl TurnTlsHandshakeError {
    /// Returns the candidate error cause this failure reports.
    fn cause(&self) -> RTCIceCandidateErrorCause {
        match self {
            Self::Start(_) | Self::Closed(TurnTlsClosed::Protocol(_)) => {
                RTCIceCandidateErrorCause::TlsHandshakeFailed
            }
            Self::Closed(TurnTlsClosed::CertificateRejected(_)) => {
                RTCIceCandidateErrorCause::TlsCertificateRejected
            }
            Self::Closed(TurnTlsClosed::PeerClosed) | Self::Stream(_) => {
                RTCIceCandidateErrorCause::ConnectionClosed
            }
            Self::Closed(_) => RTCIceCandidateErrorCause::TlsHandshakeFailed,
            Self::TimedOut => RTCIceCandidateErrorCause::TlsHandshakeTimedOut,
        }
    }
}

impl std::fmt::Display for TurnStreamConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(err) => err.fmt(f),
            Self::ConnectTimedOut => f.write_str("connect deadline passed"),
            #[cfg(feature = "turn-tls")]
            Self::Tls { local, error } => write!(f, "TLS handshake from {local} failed: {error}"),
        }
    }
}

#[cfg(feature = "turn-tls")]
impl std::fmt::Display for TurnTlsHandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Start(err) => err.fmt(f),
            Self::Closed(err) => match std::error::Error::source(err) {
                Some(source) => write!(f, "{err}: {source}"),
                None => err.fmt(f),
            },
            Self::Stream(err) => err.fmt(f),
            Self::TimedOut => write!(f, "no TLS handshake within {TURN_TLS_HANDSHAKE_TIMEOUT:?}"),
        }
    }
}

/// The TLS configuration for `turns:` servers that the driver gives the relayer and its connect
/// tasks.
#[cfg(feature = "turn-tls")]
pub(crate) type TurnTlsSetting = Option<TurnTlsConfig>;

/// A build without the `turn-tls` feature has no TLS configuration to carry.
#[cfg(not(feature = "turn-tls"))]
#[derive(Clone, Debug)]
pub(crate) struct TurnTlsSetting;

/// Reads the TLS configuration for `turns:` servers from the setting engine.
#[cfg(feature = "turn-tls")]
pub(crate) fn turn_tls_setting(setting_engine: &SettingEngine) -> TurnTlsSetting {
    setting_engine.turn_tls().cloned()
}

/// Reads the TLS configuration for `turns:` servers from the setting engine.
#[cfg(not(feature = "turn-tls"))]
pub(crate) fn turn_tls_setting(_setting_engine: &SettingEngine) -> TurnTlsSetting {
    TurnTlsSetting
}

/// How a stream to a TURN server is secured once connected, settled where the server is
/// accepted.
#[derive(Clone, Debug)]
pub(crate) enum TurnStreamProtection {
    Plain,
    /// TLS, authenticating the server as `server_name` under `config`.
    #[cfg(feature = "turn-tls")]
    Tls {
        server_name: TurnTlsServerName,
        config: TurnTlsConfig,
    },
}

impl TurnStreamProtection {
    /// Secures `stream`, connected from `local`: for TLS, runs the handshake.
    #[cfg_attr(not(feature = "turn-tls"), allow(unused_variables))]
    pub(crate) async fn secure(
        self,
        runtime: &dyn Runtime,
        stream: &Arc<dyn AsyncTcpStream>,
        local: SocketAddr,
    ) -> Result<TurnStreamSecurity, TurnStreamConnectError> {
        match self {
            Self::Plain => Ok(TurnStreamSecurity::Plain),
            #[cfg(feature = "turn-tls")]
            Self::Tls {
                server_name,
                config,
            } => secure_turn_stream(runtime, stream, &server_name, &config)
                .await
                .map(|secured| TurnStreamSecurity::Secured(Box::new(secured)))
                .map_err(|error| TurnStreamConnectError::Tls { local, error }),
        }
    }
}

/// Runs the TLS handshake with a TURN server over `stream`, within
/// [`TURN_TLS_HANDSHAKE_TIMEOUT`].
#[cfg(feature = "turn-tls")]
pub(crate) async fn secure_turn_stream(
    runtime: &dyn Runtime,
    stream: &Arc<dyn AsyncTcpStream>,
    server_name: &TurnTlsServerName,
    config: &TurnTlsConfig,
) -> Result<TurnTlsStream, TurnTlsHandshakeError> {
    let handshake =
        TurnTlsHandshake::start(config, server_name).map_err(TurnTlsHandshakeError::Start)?;
    let secured = crate::runtime::timeout(
        runtime,
        TURN_TLS_HANDSHAKE_TIMEOUT,
        run_handshake(stream, handshake),
    )
    .await
    .map_err(|Elapsed| TurnTlsHandshakeError::TimedOut)??;
    info!(
        "TLS to TURN server {:?} established: {:?}, {:?}",
        server_name,
        secured.protocol_version(),
        secured.cipher_suite()
    );
    Ok(secured)
}

/// Writes what the handshake produces and feeds it what the server sends until it completes.
#[cfg(feature = "turn-tls")]
async fn run_handshake(
    stream: &Arc<dyn AsyncTcpStream>,
    mut handshake: TurnTlsHandshake,
) -> Result<TurnTlsStream, TurnTlsHandshakeError> {
    let mut buf = vec![0u8; TCP_READ_BUF_LEN];
    loop {
        stream
            .write_all(&handshake.take_outgoing())
            .await
            .map_err(TurnTlsHandshakeError::Stream)?;
        let n = stream
            .read(&mut buf)
            .await
            .map_err(TurnTlsHandshakeError::Stream)?;
        if n == 0 {
            return Err(TurnTlsHandshakeError::Stream(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the TURN server closed the connection during the TLS handshake",
            )));
        }
        let progress = match handshake.advance(&buf[..n]) {
            Ok(progress) => progress,
            Err(mut failed) => {
                // The handshake ends with its fatal alert, which tells the server why; send it
                // before giving up the stream. The failure is already decided, so a write
                // error changes nothing.
                let alert = failed.take_alert();
                if !alert.is_empty() {
                    let _ = stream.write_all(&alert).await;
                }
                return Err(TurnTlsHandshakeError::Closed(failed.into_reason()));
            }
        };
        match progress {
            HandshakeProgress::Pending(next) => handshake = next,
            HandshakeProgress::Established(mut secured) => {
                stream
                    .write_all(&secured.take_outgoing())
                    .await
                    .map_err(TurnTlsHandshakeError::Stream)?;
                return Ok(secured);
            }
            _ => {
                return Err(TurnTlsHandshakeError::Stream(io::Error::other(
                    "the TLS handshake reached a state this version does not know",
                )));
            }
        }
    }
}
#[cfg(all(
    test,
    feature = "turn-tls-test-support",
    any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")
))]
pub(crate) mod test_support {
    use super::*;
    use rtc::turn::tls::test_support::{TestCa, TestTlsClientState, TestTlsServer};
    use std::fmt;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;

    /// The server name the test certificates are issued for.
    pub(crate) const SERVER_NAME: &str = "turn.test";

    /// What answers at the far end of a [`MemoryStream`].
    #[derive(Default)]
    enum FarEnd {
        /// Nothing: a read never completes.
        #[default]
        Silent,
        /// A TLS server: written bytes go to it and reads return what it produces, or never
        /// complete while it has nothing to say.
        Serving(Box<Mutex<TestTlsServer>>),
        /// A peer that has closed: a read returns end of file.
        Closed,
    }

    /// Whether a [`MemoryStream`] accepts what is written to it.
    #[derive(Default)]
    enum Writes {
        #[default]
        Accepted,
        /// Every write fails with `BrokenPipe` and records nothing.
        Refused,
    }

    /// An in-memory stream that records what is written to it.
    #[derive(Default)]
    pub(crate) struct MemoryStream {
        far_end: FarEnd,
        writes: Writes,
        unread: Mutex<Vec<u8>>,
        written: Mutex<Vec<u8>>,
        /// How the client ended its side, as the serving far end saw it: `close_notify` or a
        /// fatal alert. `None` while it is open.
        client_ended: Mutex<Option<TestTlsClientState>>,
    }

    impl MemoryStream {
        /// A stream whose far end never answers.
        pub(crate) fn silent() -> Arc<Self> {
            Arc::new(Self::default())
        }

        /// A stream whose far end is `server`.
        pub(crate) fn serving(server: TestTlsServer) -> Arc<Self> {
            Arc::new(Self {
                far_end: FarEnd::Serving(Box::new(Mutex::new(server))),
                ..Self::default()
            })
        }

        /// A stream that accepts writes and whose reads return end of file.
        pub(crate) fn closed_by_peer() -> Arc<Self> {
            Arc::new(Self {
                far_end: FarEnd::Closed,
                ..Self::default()
            })
        }

        /// A stream whose far end never answers and whose writes fail.
        pub(crate) fn refusing_writes() -> Arc<Self> {
            Arc::new(Self {
                writes: Writes::Refused,
                ..Self::default()
            })
        }

        /// How the client ended the connection as the serving far end saw it, if it did.
        pub(crate) fn client_ended(&self) -> Option<TestTlsClientState> {
            *self.client_ended.lock().unwrap()
        }

        /// Returns the bytes written since the last call.
        pub(crate) fn take_written(&self) -> Vec<u8> {
            std::mem::take(&mut *self.written.lock().unwrap())
        }
    }

    impl fmt::Debug for MemoryStream {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("MemoryStream")
        }
    }

    impl AsyncTcpStream for MemoryStream {
        fn read<'a, 'b>(
            &'a self,
            buf: &'b mut [u8],
        ) -> Pin<Box<dyn Future<Output = io::Result<usize>> + Send + 'b>>
        where
            'a: 'b,
        {
            let mut unread = self.unread.lock().unwrap();
            match &self.far_end {
                FarEnd::Silent => {}
                FarEnd::Serving(server) => unread.extend(server.lock().unwrap().take_outgoing()),
                FarEnd::Closed => return Box::pin(futures::future::ready(Ok(0))),
            }
            if unread.is_empty() {
                return Box::pin(futures::future::pending());
            }
            let n = unread.len().min(buf.len());
            buf[..n].copy_from_slice(&unread[..n]);
            unread.drain(..n);
            Box::pin(futures::future::ready(Ok(n)))
        }

        fn write_all<'a, 'b>(
            &'a self,
            buf: &'b [u8],
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'b>>
        where
            'a: 'b,
        {
            if let Writes::Refused = self.writes {
                return Box::pin(futures::future::ready(Err(io::Error::from(
                    io::ErrorKind::BrokenPipe,
                ))));
            }
            self.written.lock().unwrap().extend_from_slice(buf);
            if let FarEnd::Serving(server) = &self.far_end {
                // A client that fails the handshake ends it with a fatal alert, which a server
                // reads rather than rejects.
                let observed = server.lock().unwrap().observe(buf);
                if observed.client != TestTlsClientState::Open {
                    *self.client_ended.lock().unwrap() = Some(observed.client);
                }
            }
            Box::pin(futures::future::ready(Ok(())))
        }

        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(SocketAddr::from(([127, 0, 0, 1], 40001)))
        }

        fn peer_addr(&self) -> io::Result<SocketAddr> {
            Ok(SocketAddr::from(([127, 0, 0, 1], 5349)))
        }
    }

    /// Runs a handshake in memory between a client trusting `ca` and a server it issued, and
    /// returns both ends established.
    pub(crate) fn established(ca: &TestCa) -> (TurnTlsStream, TestTlsServer) {
        let mut server = ca.server(&[SERVER_NAME]);
        let name = TurnTlsServerName::parse(SERVER_NAME).unwrap();
        let mut handshake = TurnTlsHandshake::start(&ca.config(), &name).unwrap();
        loop {
            server.receive(&handshake.take_outgoing());
            match handshake.advance(&server.take_outgoing()).unwrap() {
                HandshakeProgress::Pending(next) => handshake = next,
                HandshakeProgress::Established(mut stream) => {
                    server.receive(&stream.take_outgoing());
                    return (stream, server);
                }
                other => panic!("unexpected handshake state {other:?}"),
            }
        }
    }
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

#[cfg(all(
    test,
    feature = "turn-tls-test-support",
    any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")
))]
mod tests {
    use super::test_support::{MemoryStream, SERVER_NAME};
    use super::*;
    use rtc::turn::tls::rustls;
    use rtc::turn::tls::test_support::TestCa;
    #[cfg(feature = "runtime-mock")]
    use std::future::Future;

    fn server_name() -> TurnTlsServerName {
        TurnTlsServerName::parse(SERVER_NAME).unwrap()
    }

    #[cfg(any(feature = "runtime-tokio", feature = "runtime-smol"))]
    fn handshake(
        stream: Arc<dyn AsyncTcpStream>,
        name: &TurnTlsServerName,
        config: &TurnTlsConfig,
    ) -> Result<TurnTlsStream, TurnTlsHandshakeError> {
        let runtime = crate::runtime::default_runtime().unwrap();
        let mut outcome = None;
        runtime.block_on(Box::pin(async {
            outcome = Some(secure_turn_stream(&*runtime, &stream, name, config).await);
        }));
        outcome.unwrap()
    }

    #[cfg(any(feature = "runtime-tokio", feature = "runtime-smol"))]
    #[test]
    fn a_handshake_with_a_trusted_server_yields_a_stream() {
        let ca = TestCa::generate();
        let stream = MemoryStream::serving(ca.server(&[SERVER_NAME]));
        let secured =
            handshake(stream, &server_name(), &ca.config()).expect("the handshake completes");
        assert!(secured.protocol_version().is_some());
    }

    #[cfg(feature = "runtime-mock")]
    #[test]
    fn a_silent_server_times_out_at_the_handshake_deadline() {
        let ca = TestCa::generate();
        let silent = MemoryStream::silent();
        let stream: Arc<dyn AsyncTcpStream> = silent.clone();
        let runtime = crate::runtime::MockRuntime::new();
        let clock = runtime.clock();
        let config = ca.config();
        let name = server_name();
        let mut handshake = Box::pin(secure_turn_stream(&runtime, &stream, &name, &config));
        let mut poll = || {
            futures::executor::block_on(futures::future::poll_fn(|cx| {
                std::task::Poll::Ready(handshake.as_mut().poll(cx))
            }))
        };

        assert!(poll().is_pending());
        assert!(
            !silent.take_written().is_empty(),
            "the ClientHello went out"
        );
        clock.advance(TURN_TLS_HANDSHAKE_TIMEOUT - Duration::from_millis(1));
        assert!(poll().is_pending(), "the deadline has not passed yet");
        clock.advance(Duration::from_millis(1));
        match poll() {
            std::task::Poll::Ready(Err(TurnTlsHandshakeError::TimedOut)) => {}
            other => panic!("expected the handshake to time out, got {other:?}"),
        }
    }

    #[cfg(any(feature = "runtime-tokio", feature = "runtime-smol"))]
    #[test]
    fn an_untrusted_certificate_fails_the_connect() {
        let issuer = TestCa::generate();
        let stream = MemoryStream::serving(issuer.server(&[SERVER_NAME]));
        let outcome = handshake(stream.clone(), &server_name(), &TestCa::generate().config());
        assert!(
            matches!(
                outcome,
                Err(TurnTlsHandshakeError::Closed(
                    TurnTlsClosed::CertificateRejected(_)
                ))
            ),
            "got {outcome:?}"
        );
        assert!(
            matches!(
                stream.client_ended(),
                Some(rtc::turn::tls::test_support::TestTlsClientState::Alerted(_))
            ),
            "the server must hear why the client gave up: {:?}",
            stream.client_ended()
        );
    }

    #[cfg(any(feature = "runtime-tokio", feature = "runtime-smol"))]
    #[test]
    fn a_certificate_for_another_name_fails_the_connect() {
        let ca = TestCa::generate();
        let stream = MemoryStream::serving(ca.server(&["other.test"]));
        let outcome = handshake(stream.clone(), &server_name(), &ca.config());
        assert!(
            matches!(
                outcome,
                Err(TurnTlsHandshakeError::Closed(
                    TurnTlsClosed::CertificateRejected(_)
                ))
            ),
            "got {outcome:?}"
        );
        assert!(
            matches!(
                stream.client_ended(),
                Some(rtc::turn::tls::test_support::TestTlsClientState::Alerted(_))
            ),
            "the server must hear why the client gave up: {:?}",
            stream.client_ended()
        );
    }

    #[cfg(any(feature = "runtime-tokio", feature = "runtime-smol"))]
    #[test]
    fn end_of_file_during_the_handshake_fails_the_connect() {
        let outcome = handshake(
            MemoryStream::closed_by_peer(),
            &server_name(),
            &TestCa::generate().config(),
        );
        match outcome {
            Err(TurnTlsHandshakeError::Stream(err)) => {
                assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof)
            }
            other => panic!("expected end of file, got {other:?}"),
        }
    }

    #[cfg(any(feature = "runtime-tokio", feature = "runtime-smol"))]
    #[test]
    fn a_write_error_during_the_handshake_fails_the_connect() {
        let outcome = handshake(
            MemoryStream::refusing_writes(),
            &server_name(),
            &TestCa::generate().config(),
        );
        match outcome {
            Err(TurnTlsHandshakeError::Stream(err)) => {
                assert_eq!(err.kind(), io::ErrorKind::BrokenPipe)
            }
            other => panic!("expected the write error, got {other:?}"),
        }
    }

    #[test]
    fn each_tls_failure_maps_to_its_cause_and_keeps_its_local_address() {
        let local = SocketAddr::from(([192, 0, 2, 1], 40001));
        let cases = [
            (
                TurnTlsHandshakeError::Closed(TurnTlsClosed::Protocol(rustls::Error::General(
                    "bad record".to_owned(),
                ))),
                RTCIceCandidateErrorCause::TlsHandshakeFailed,
            ),
            (
                TurnTlsHandshakeError::Closed(TurnTlsClosed::CertificateRejected(
                    rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
                )),
                RTCIceCandidateErrorCause::TlsCertificateRejected,
            ),
            (
                TurnTlsHandshakeError::Closed(TurnTlsClosed::PeerClosed),
                RTCIceCandidateErrorCause::ConnectionClosed,
            ),
            (
                TurnTlsHandshakeError::Stream(io::Error::from(io::ErrorKind::UnexpectedEof)),
                RTCIceCandidateErrorCause::ConnectionClosed,
            ),
            (
                TurnTlsHandshakeError::TimedOut,
                RTCIceCandidateErrorCause::TlsHandshakeTimedOut,
            ),
        ];
        for (error, cause) in cases {
            let failure = TurnStreamConnectError::Tls { local, error };
            assert_eq!(failure.cause(), cause, "for {failure:?}");
            assert_eq!(failure.local(), Some(local), "for {failure:?}");
        }
    }
}
