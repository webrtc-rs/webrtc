use crate::peer_connection::driver::PeerConnectionDriverEvent;
use crate::peer_connection::transport::turn_stream::TurnStreamSecurity;
use crate::peer_connection::transport::{TcpReadResult, is_retryable_socket_recv_error};
use crate::runtime::{AsyncTcpListener, AsyncTcpStream, Runtime, Sender};
use bytes::BytesMut;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use log::{debug, error, trace};
use rtc::ice::candidate::Candidate;
use rtc::ice::network_type::NetworkType;
use rtc::ice::tcp_type::TcpType;
use rtc::peer_connection::configuration::setting_engine::SettingEngine;
use rtc::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit,
    RTCIceCandidatePair, RTCIceProtocol,
};
use rtc::shared::FourTuple;
use rtc::shared::error::Result;
use rtc::shared::tcp_framing::{TcpFrameDecoder, frame_packet};
use rtc::shared::turn_framing::TurnStreamDecoder;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

pub(crate) const TCP_READ_BUF_LEN: usize = 4096;

pub(crate) type TcpAcceptResult = (
    SocketAddr,
    io::Result<(Arc<dyn AsyncTcpStream>, SocketAddr)>,
);

/// Keep the tuple alongside the pinned read so retiring one connection never
/// cancels a read (possibly partway through a frame) on a surviving stream.
pub(crate) struct TcpRead {
    tuple: FourTuple,
    future: BoxFuture<'static, TcpReadResult>,
}

impl Future for TcpRead {
    type Output = TcpReadResult;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.future.as_mut().poll(cx)
    }
}

/// How a stream's bytes are cut into messages.
enum StreamDecoder {
    /// ICE-TCP: RFC 4571's two-byte length prefix before every packet.
    Rfc4571(TcpFrameDecoder),
    /// A connection to a TURN server: STUN and ChannelData back to back, each
    /// self-delimiting (RFC 8656 §12.5). Nothing is prefixed on the way out. The decoder
    /// sees the bytes after `security` has opened them.
    Turn {
        decoder: TurnStreamDecoder,
        security: TurnStreamSecurity,
    },
}

/// TLS bytes for the driver to write to a stream to a TURN server.
pub(crate) struct TlsOutgoing {
    /// The stream's four-tuple, to report a failed write with.
    pub(crate) four_tuple: FourTuple,
    /// The stream, held until the bytes are written even when it is no longer registered.
    pub(crate) stream: Arc<dyn AsyncTcpStream>,
    /// The TLS records to write, such as a `close_notify` or an alert; never empty.
    pub(crate) bytes: Vec<u8>,
}

/// What a read leaves a stream to do once its packets are delivered, with the TLS bytes it
/// produced for the server.
enum AfterRead {
    /// Keep reading the stream.
    Continue(Vec<u8>),
    /// End the stream and report it closed; the bytes are its alert, if it has one.
    Fail(Vec<u8>),
}

impl AfterRead {
    /// Ends the stream, keeping the bytes it had to send.
    fn fail(self) -> Self {
        match self {
            Self::Continue(bytes) | Self::Fail(bytes) => Self::Fail(bytes),
        }
    }
}

#[derive(Default)]
pub(crate) struct RTCTcpTransport {
    listeners: HashMap<SocketAddr, Arc<dyn AsyncTcpListener>>,
    streams: HashMap<FourTuple, Arc<dyn AsyncTcpStream>>,
    decoders: HashMap<FourTuple, StreamDecoder>,
    /// TURN connections that ended, waiting for the driver to tell the relayer.
    closed_turn_streams: Vec<FourTuple>,
    /// TURN connections that are gone: a write to one is an error, never a silent
    /// drop and never a fallback onto some other stream.
    dead_turn_streams: HashSet<FourTuple>,
    /// TLS bytes waiting for the driver to write them, in the order they must be written.
    tls_outgoing: Vec<TlsOutgoing>,
    pub(crate) accept_futures: FuturesUnordered<BoxFuture<'static, TcpAcceptResult>>,
    pub(crate) read_futures: FuturesUnordered<TcpRead>,
    previous_streams: HashSet<FourTuple>,
}

impl RTCTcpTransport {
    pub(crate) fn begin_rebind(&mut self) {
        // RFC 6544 §9.2: release listener ports, but leave established streams,
        // framing state and in-flight reads intact until ICE selects a pair.
        // TURN connections are the relayer's, not ICE-TCP's, and outlive the restart.
        self.accept_futures.clear();
        self.listeners.clear();
        self.previous_streams = self
            .streams
            .keys()
            .filter(|tuple| !self.is_turn_stream(tuple))
            .copied()
            .collect();
    }

    pub(crate) fn install_listeners(
        &mut self,
        listeners: HashMap<SocketAddr, Arc<dyn AsyncTcpListener>>,
    ) {
        for (addr, listener) in listeners {
            self.listeners.insert(addr, listener);
            self.arm_accept(addr);
        }
    }

    pub(crate) fn awaiting_selection(&self) -> bool {
        !self.previous_streams.is_empty()
    }

    pub(crate) fn finish_rebind(&mut self, pair: &RTCIceCandidatePair) {
        // Use the same peer-address fallback as find_stream: active candidates
        // advertise port 9 instead of the actual ephemeral source port.
        let selected = match pair.local().protocol {
            RTCIceProtocol::Udp => None,
            RTCIceProtocol::Tcp => {
                let remote = pair.remote();
                let Ok(ip) = remote.address.parse() else {
                    return;
                };
                let peer = SocketAddr::new(ip, remote.port);
                if !self.has_stream_to(peer) {
                    // An unresolved mapping is not evidence that a stream is obsolete.
                    return;
                }
                Some(peer)
            }
            _ => return,
        };
        let mut retired = std::mem::take(&mut self.previous_streams);
        retired.retain(|tuple| Some(tuple.peer_addr) != selected);
        if retired.is_empty() {
            return;
        }
        for tuple in &retired {
            self.remove_stream(tuple);
        }
        self.read_futures = std::mem::take(&mut self.read_futures)
            .into_iter()
            .filter(|read| !retired.contains(&read.tuple))
            .collect();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.listeners.is_empty() && self.streams.is_empty()
    }

    pub(crate) fn listener_addrs(&self) -> impl Iterator<Item = SocketAddr> + '_ {
        self.listeners.keys().copied()
    }

    pub(crate) fn has_stream_for(&self, four_tuple: &FourTuple) -> bool {
        self.streams.contains_key(four_tuple)
    }

    /// Whether there is a live ICE-TCP stream whose far end is `peer_addr`.
    pub(crate) fn has_stream_to(&self, peer_addr: SocketAddr) -> bool {
        self.streams
            .keys()
            .any(|four_tuple| four_tuple.peer_addr == peer_addr && !self.is_turn_stream(four_tuple))
    }

    fn is_turn_stream(&self, four_tuple: &FourTuple) -> bool {
        matches!(
            self.decoders.get(four_tuple),
            Some(StreamDecoder::Turn { .. })
        )
    }

    /// The stream for a four-tuple: the exact one, or for ICE-TCP any stream to the same
    /// peer. The fallback never picks a TURN connection — its bytes are framed differently,
    /// and ICE traffic has no business on it.
    fn find_stream(&self, four_tuple: &FourTuple) -> Option<Arc<dyn AsyncTcpStream>> {
        self.streams.get(four_tuple).cloned().or_else(|| {
            self.streams
                .iter()
                .find(|(tuple, stream)| {
                    !self.is_turn_stream(tuple)
                        && stream
                            .peer_addr()
                            .is_ok_and(|peer| peer == four_tuple.peer_addr)
                })
                .map(|(_, stream)| stream.clone())
        })
    }

    fn remove_stream(&mut self, four_tuple: &FourTuple) {
        self.previous_streams.remove(four_tuple);
        self.streams.remove(four_tuple);
        if let Some(StreamDecoder::Turn { .. }) = self.decoders.remove(four_tuple) {
            self.closed_turn_streams.push(*four_tuple);
            self.dead_turn_streams.insert(*four_tuple);
        }
    }

    /// Stop using a TURN connection the relayer no longer needs. Unlike a loss this is not
    /// reported back — the relayer asked for it. A TLS stream's `close_notify` is handed out
    /// through [`take_tls_outgoing`](Self::take_tls_outgoing), which holds the stream until it
    /// is written.
    pub(crate) fn release_turn_stream(&mut self, four_tuple: &FourTuple) {
        let Some(StreamDecoder::Turn { security, .. }) = self.decoders.get_mut(four_tuple) else {
            return;
        };
        let closing = security.close();
        self.decoders.remove(four_tuple);
        if let Some(stream) = self.streams.remove(four_tuple) {
            self.queue_tls_outgoing(*four_tuple, stream, closing);
        }
        self.dead_turn_streams.insert(*four_tuple);
        // The pending read holds the last reference to the stream: drop it so the
        // connection closes now, not whenever the server next sends something.
        self.drop_read(four_tuple);
    }

    fn drop_read(&mut self, four_tuple: &FourTuple) {
        let tuple = *four_tuple;
        self.read_futures = std::mem::take(&mut self.read_futures)
            .into_iter()
            .filter(|read| read.tuple != tuple)
            .collect();
    }

    /// Ends a TURN stream whose TLS session failed: hands out the alert the session queued for
    /// the server, then removes the stream and reports it closed.
    fn fail_turn_stream(&mut self, four_tuple: &FourTuple, alert: Vec<u8>) {
        if let Some(stream) = self.streams.get(four_tuple).cloned() {
            self.queue_tls_outgoing(*four_tuple, stream, alert);
        }
        self.remove_stream(four_tuple);
        self.drop_read(four_tuple);
    }

    /// TURN connections that have ended since the last call. The relayer drops the
    /// client that was using each one.
    pub(crate) fn take_closed_turn_streams(&mut self) -> Vec<FourTuple> {
        std::mem::take(&mut self.closed_turn_streams)
    }

    pub(crate) fn write<'a>(
        &mut self,
        msg: &'a TaggedBytesMut,
    ) -> Pin<Box<dyn Future<Output = Result<usize>> + Send + 'a>> {
        let four_tuple = FourTuple::from(&msg.transport);
        if self.dead_turn_streams.contains(&four_tuple) {
            return Box::pin(async move {
                Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("TURN connection {four_tuple:?} has closed"),
                )
                .into())
            });
        }
        let Some(stream) = self.find_stream(&four_tuple) else {
            trace!("No TCP stream found for {:?}", four_tuple);
            return Box::pin(async { Ok(0) });
        };

        // TURN messages delimit themselves; only ICE-TCP gets a length prefix.
        let framed = match self.decoders.get_mut(&four_tuple) {
            Some(StreamDecoder::Turn { security, .. }) => match security.seal(&msg.message) {
                Ok(sealed) => sealed,
                Err(err) => {
                    error!(
                        "TLS on TURN stream {:?} failed to encrypt: {}",
                        four_tuple, err
                    );
                    let alert = security.take_outgoing();
                    self.fail_turn_stream(&four_tuple, alert);
                    return Box::pin(async move { Err(err.into()) });
                }
            },
            _ => frame_packet(&msg.message),
        };
        let len = msg.message.len();
        Box::pin(async move {
            stream.write_all(&framed).await?;
            Ok(len)
        })
    }

    fn arm_accept(&mut self, local_addr: SocketAddr) {
        if let Some(listener) = self.listeners.get(&local_addr).cloned() {
            self.accept_futures.push(
                async move {
                    match listener.accept().await {
                        Ok((stream, peer_addr)) => (local_addr, Ok((stream, peer_addr))),
                        Err(err) => (local_addr, Err(err)),
                    }
                }
                .boxed(),
            );
        }
    }

    fn arm_read(&mut self, four_tuple: FourTuple, stream: Arc<dyn AsyncTcpStream>) {
        self.read_futures.push(TcpRead {
            tuple: four_tuple,
            future: async move {
                let mut buf = vec![0u8; TCP_READ_BUF_LEN];
                match stream.read(&mut buf).await {
                    Ok(n) => TcpReadResult::Packet { four_tuple, n, buf },
                    Err(err) => TcpReadResult::Error {
                        four_tuple,
                        err,
                        buf,
                    },
                }
            }
            .boxed(),
        });
    }

    pub(crate) fn register_stream(
        &mut self,
        four_tuple: FourTuple,
        stream: Arc<dyn AsyncTcpStream>,
    ) {
        self.insert_stream(
            four_tuple,
            stream,
            StreamDecoder::Rfc4571(TcpFrameDecoder::new()),
        );
    }

    /// A connection to a TURN server, carrying STUN and ChannelData unprefixed and protected
    /// by `security`.
    pub(crate) fn register_turn_stream(
        &mut self,
        four_tuple: FourTuple,
        stream: Arc<dyn AsyncTcpStream>,
        mut security: TurnStreamSecurity,
    ) {
        let mut decoder = TurnStreamDecoder::new();
        let outgoing = match security.open_into(&[], &mut decoder) {
            Ok(outgoing) => outgoing,
            Err(err) => {
                error!(
                    "TURN stream {:?} closed as it was set up: {}",
                    four_tuple, err
                );
                self.closed_turn_streams.push(four_tuple);
                self.dead_turn_streams.insert(four_tuple);
                return;
            }
        };
        self.queue_tls_outgoing(four_tuple, stream.clone(), outgoing);
        self.insert_stream(
            four_tuple,
            stream,
            StreamDecoder::Turn { decoder, security },
        );
    }

    /// TLS bytes queued since the last call, each with the stream to write it to, in the order
    /// they must be written.
    pub(crate) fn take_tls_outgoing(&mut self) -> Vec<TlsOutgoing> {
        std::mem::take(&mut self.tls_outgoing)
    }

    /// Ends a TURN stream whose TLS bytes could not be written, and reports it closed unless it
    /// was already gone.
    pub(crate) fn turn_stream_write_failed(&mut self, four_tuple: &FourTuple) {
        if self.is_turn_stream(four_tuple) {
            self.remove_stream(four_tuple);
            self.drop_read(four_tuple);
        }
    }

    fn queue_tls_outgoing(
        &mut self,
        four_tuple: FourTuple,
        stream: Arc<dyn AsyncTcpStream>,
        bytes: Vec<u8>,
    ) {
        if !bytes.is_empty() {
            self.tls_outgoing.push(TlsOutgoing {
                four_tuple,
                stream,
                bytes,
            });
        }
    }

    fn insert_stream(
        &mut self,
        four_tuple: FourTuple,
        stream: Arc<dyn AsyncTcpStream>,
        decoder: StreamDecoder,
    ) {
        self.previous_streams.remove(&four_tuple);
        self.dead_turn_streams.remove(&four_tuple);
        self.streams.insert(four_tuple, stream.clone());
        self.decoders.insert(four_tuple, decoder);
        self.arm_read(four_tuple, stream);
    }

    pub(crate) fn on_accept(
        &mut self,
        local_addr: SocketAddr,
        res: io::Result<(Arc<dyn AsyncTcpStream>, SocketAddr)>,
    ) -> Option<FourTuple> {
        let accepted = match res {
            Ok((stream, peer_addr)) => Some((stream, peer_addr)),
            Err(err) => {
                error!("TCP accept error: {}", err);
                None
            }
        };

        self.arm_accept(local_addr);

        let (stream, peer_addr) = accepted?;

        let stream_local_addr = stream.local_addr().unwrap_or(local_addr);
        let four_tuple = FourTuple::new(stream_local_addr, peer_addr);
        trace!(
            "Accepted TCP stream on {} from {}",
            stream_local_addr, peer_addr
        );
        self.register_stream(four_tuple, stream);
        Some(four_tuple)
    }

    /// `now` is when these bytes were observed; the caller supplies it so the packets carry the
    /// driver's clock rather than the wall clock.
    pub(crate) fn on_read(&mut self, now: Instant, res: TcpReadResult) -> Vec<TaggedBytesMut> {
        let mut out = Vec::new();
        match res {
            TcpReadResult::Packet { four_tuple, n, buf } => {
                if n == 0 {
                    trace!("TCP connection EOF for {:?}", four_tuple);
                    self.remove_stream(&four_tuple);
                } else {
                    let mut packets = Vec::new();
                    let mut after = AfterRead::Continue(Vec::new());
                    match self.decoders.get_mut(&four_tuple) {
                        Some(StreamDecoder::Rfc4571(decoder)) => {
                            decoder.extend_from_slice(&buf[..n]);
                            while let Some(packet) = decoder.next_packet() {
                                packets.push(packet);
                            }
                        }
                        Some(StreamDecoder::Turn { decoder, security }) => {
                            after = match security.open_into(&buf[..n], decoder) {
                                Ok(outgoing) => AfterRead::Continue(outgoing),
                                Err(err) => {
                                    error!("TLS on TURN stream {:?} ended: {}", four_tuple, err);
                                    AfterRead::Fail(security.take_outgoing())
                                }
                            };
                            loop {
                                match decoder.next_message() {
                                    Ok(Some(message)) => packets.push(message),
                                    Ok(None) => break,
                                    // A stream has nowhere to resynchronise: whatever is
                                    // on it now is not TURN, and nothing after it will be.
                                    Err(err) => {
                                        error!("TURN stream {:?} is not TURN: {}", four_tuple, err);
                                        after = after.fail();
                                        break;
                                    }
                                }
                            }
                        }
                        None => {}
                    }
                    for packet in packets {
                        out.push(TaggedBytesMut::new(
                            now,
                            TransportContext::new(
                                four_tuple.local_addr,
                                four_tuple.peer_addr,
                                TransportProtocol::TCP,
                            ),
                            BytesMut::from(&packet[..]),
                        ));
                    }
                    match after {
                        AfterRead::Continue(outgoing) => {
                            if let Some(stream) = self.streams.get(&four_tuple).cloned() {
                                self.queue_tls_outgoing(four_tuple, stream.clone(), outgoing);
                                self.arm_read(four_tuple, stream);
                            }
                        }
                        AfterRead::Fail(alert) => self.fail_turn_stream(&four_tuple, alert),
                    }
                }
            }
            TcpReadResult::Error {
                four_tuple,
                err,
                buf: _,
            } => {
                // A reset or refused connection is the end of a TURN connection, however
                // retryable it is on a datagram socket.
                if is_retryable_socket_recv_error(&err) && !self.is_turn_stream(&four_tuple) {
                    trace!("Transient TCP read error on {:?}: {}", four_tuple, err);
                    if let Some(stream) = self.streams.get(&four_tuple).cloned() {
                        self.arm_read(four_tuple, stream);
                    }
                } else {
                    error!("TCP read error on {:?}: {}", four_tuple, err);
                    self.remove_stream(&four_tuple);
                }
            }
        }
        out
    }

    /// Dials `remote_addr` in a task of its own, which reports the outcome to the driver.
    pub(crate) fn connect(
        remote_addr: SocketAddr,
        generation: u64,
        runtime: Arc<dyn Runtime>,
        tx: Sender<PeerConnectionDriverEvent>,
    ) {
        let runtime_clone = runtime.clone();
        runtime.spawn(Box::pin(async move {
            trace!("Initiating TCP connect to {:?}", remote_addr);
            let stream = match runtime_clone.connect_tcp(remote_addr).await {
                Ok(stream) => {
                    let local_addr = stream
                        .local_addr()
                        .unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap());
                    let peer_addr = stream.peer_addr().unwrap_or(remote_addr);
                    let four_tuple = FourTuple::new(local_addr, peer_addr);
                    Some((four_tuple, stream))
                }
                Err(err) => {
                    // Not an error: one candidate among several, and the remote's choice.
                    debug!("Failed to connect TCP to {:?}: {}", remote_addr, err);
                    None
                }
            };
            // overflow: detached — this is a per-candidate task spawned by `connect`, whose only
            // remaining job is to hand the outcome over. A full channel parks this task alone;
            // the driver is unaffected.
            let _ = tx
                .send(PeerConnectionDriverEvent::TcpDialFinished {
                    remote_addr,
                    generation,
                    stream,
                })
                .await;
        }));
    }
}

/// How many passive addresses of the remote's are kept, and so how many dials it can cause.
///
/// The remote writes this list, so it needs a bound; a server offers a handful.
const MAX_REMOTE_TCP_PASSIVE: usize = 64;

/// The remote's passive ICE-TCP addresses, and which of them are being dialed.
///
/// Whether an address is *connected* is not recorded here: `RTCTcpTransport` knows, and asking it
/// means a stream that closed can be dialed again when the remote next offers the address.
#[derive(Default)]
pub(crate) struct TcpPassiveDialer {
    known: BTreeSet<SocketAddr>,
    dialing: HashSet<SocketAddr>,
    /// Bumped when the transports are rebound, so that a dial begun before is recognised after.
    generation: u64,
}

impl TcpPassiveDialer {
    /// Records the address of a passive candidate and returns it, or `None` for one that cannot
    /// be dialed: not an IP literal (an unresolved mDNS name), or beyond the limit.
    pub(crate) fn learn(&mut self, candidate: &Candidate) -> Option<SocketAddr> {
        let ip = candidate.address().parse::<IpAddr>().ok()?;
        let addr = SocketAddr::new(ip, candidate.port());
        if !self.known.contains(&addr) {
            if self.known.len() >= MAX_REMOTE_TCP_PASSIVE {
                debug!("Ignoring remote TCP candidate {addr}: too many");
                return None;
            }
            self.known.insert(addr);
        }
        Some(addr)
    }

    pub(crate) fn known(&self) -> Vec<SocketAddr> {
        self.known.iter().copied().collect()
    }

    /// Forgets the remote's addresses, as when it restarts ICE.
    pub(crate) fn forget_known(&mut self) {
        self.known.clear();
    }

    /// Forgets the dials in progress: the transports they were for are being replaced.
    pub(crate) fn forget_dials(&mut self) {
        self.generation += 1;
        self.dialing.clear();
    }

    /// Marks `addr` as being dialed and returns the generation to dial it for, or `None` if a
    /// dial is in progress or there are already too many.
    pub(crate) fn start(&mut self, addr: SocketAddr) -> Option<u64> {
        if self.dialing.len() >= MAX_REMOTE_TCP_PASSIVE || !self.dialing.insert(addr) {
            return None;
        }
        Some(self.generation)
    }

    /// Records that a dial ended, and returns whether its stream is still wanted.
    pub(crate) fn finished(&mut self, addr: SocketAddr, generation: u64) -> bool {
        generation == self.generation && self.dialing.remove(&addr)
    }
}

/// The address families in which this connection may open ICE-TCP connections itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ActiveTcp {
    pub(crate) ipv4: bool,
    pub(crate) ipv6: bool,
}

impl ActiveTcp {
    /// What `with_network_types` allows. Nothing for a lite agent, which gathers only passive
    /// TCP candidates (RFC 6544 §4.4) and sends no checks.
    pub(crate) fn from_settings(settings: &SettingEngine) -> Self {
        let types = settings.network_types();
        let allows = |wanted| !settings.lite() && (types.is_empty() || types.contains(&wanted));
        Self {
            ipv4: allows(NetworkType::Tcp4),
            ipv6: allows(NetworkType::Tcp6),
        }
    }

    pub(crate) fn allows(self, ip: IpAddr) -> bool {
        if ip.is_ipv4() { self.ipv4 } else { self.ipv6 }
    }
}

/// The host candidates for ICE-TCP: a passive one for each address that is listened on, and an
/// active one for each IP address that connections may be opened from.
///
/// An active candidate needs no listener, nor a port before it is used, so it has the discard
/// port 9 (RFC 6544 §4.1 and §4.5).
pub(crate) fn tcp_host_candidates(
    listening: impl IntoIterator<Item = SocketAddr>,
    active: impl IntoIterator<Item = IpAddr>,
) -> Vec<RTCIceCandidateInit> {
    let passive = listening.into_iter().map(|addr| (addr, TcpType::Passive));
    let active = active
        .into_iter()
        .map(|ip| (SocketAddr::new(ip, 9), TcpType::Active));
    passive
        .chain(active)
        .filter_map(|(addr, tcp_type)| {
            let candidate = CandidateHostConfig::default()
                .with_base_config(
                    CandidateConfig::default()
                        .with_network("tcp".to_owned())
                        .with_address(addr.ip().to_string())
                        .with_port(addr.port())
                        .with_component(1),
                )
                .with_tcp_type(tcp_type)
                .new_candidate_host()
                .ok()?;
            RTCIceCandidate::from(&candidate).to_json().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;

    #[test]
    fn active_tcp_follows_the_network_types_and_lite() {
        let active = |settings: SettingEngineBuilder| {
            let active = ActiveTcp::from_settings(&settings.build());
            (active.ipv4, active.ipv6)
        };
        let types =
            |types: &[NetworkType]| SettingEngineBuilder::new().with_network_types(types.to_vec());
        assert_eq!(active(SettingEngineBuilder::new()), (true, true));
        assert_eq!(
            active(types(&[NetworkType::Udp4, NetworkType::Udp6])),
            (false, false)
        );
        assert_eq!(active(types(&[NetworkType::Tcp4])), (true, false));
        assert_eq!(active(types(&[NetworkType::Tcp6])), (false, true));
        assert_eq!(
            active(SettingEngineBuilder::new().with_lite(true)),
            (false, false)
        );
    }

    fn tcp_passive(addr: &str, port: u16) -> Candidate {
        rtc::ice::candidate::unmarshal_candidate(&format!(
            "1 1 tcp 2128609279 {addr} {port} typ host tcptype passive"
        ))
        .unwrap()
    }

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[cfg(any(feature = "runtime-tokio", feature = "runtime-smol"))]
    #[test]
    fn restart_retires_only_superseded_reads() {
        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.clone().block_on(Box::pin(async move {
            let listener = runtime
                .wrap_tcp_listener(std::net::TcpListener::bind(addr(0)).unwrap())
                .unwrap();
            let local_addr = listener.local_addr().unwrap();
            let mut transport = RTCTcpTransport::default();
            let mut clients = Vec::new();
            let mut peers = Vec::new();
            for _ in 0..2 {
                clients.push(std::net::TcpStream::connect(local_addr).unwrap());
                let (stream, peer_addr) = listener.accept().await.unwrap();
                peers.push((peer_addr, Arc::downgrade(&stream)));
                transport.register_stream(FourTuple::new(local_addr, peer_addr), stream);
            }
            transport.begin_rebind();
            assert_eq!(transport.read_futures.len(), 2);
            let local = RTCIceCandidate::from(&tcp_passive("127.0.0.1", local_addr.port()));
            let remote = RTCIceCandidate::from(&tcp_passive("127.0.0.1", peers[0].0.port()));
            transport.finish_rebind(&RTCIceCandidatePair::new(local, remote));
            assert_eq!(transport.read_futures.len(), 1);
            assert!(peers[0].1.upgrade().is_some());
            assert!(peers[1].1.upgrade().is_none());

            transport.begin_rebind();
            let udp = RTCIceCandidate::default().with_protocol(RTCIceProtocol::Udp);
            transport.finish_rebind(&RTCIceCandidatePair::new(udp.clone(), udp));
            assert!(transport.read_futures.is_empty());
            assert!(peers[0].1.upgrade().is_none());
        }));
    }

    #[test]
    fn one_dial_at_a_time_and_again_once_it_has_ended() {
        let mut dialer = TcpPassiveDialer::default();
        let a = dialer.learn(&tcp_passive("127.0.0.1", 5000)).unwrap();
        assert_eq!(a, addr(5000));

        let generation = dialer.start(a).expect("nothing in progress");
        // The same candidate again, e.g. trickled after it was already in the SDP.
        assert_eq!(dialer.learn(&tcp_passive("127.0.0.1", 5000)), Some(a));
        assert_eq!(dialer.start(a), None);
        // A different port on the same host is a different candidate.
        let b = dialer.learn(&tcp_passive("127.0.0.1", 5001)).unwrap();
        assert!(dialer.start(b).is_some());
        assert_eq!(dialer.known(), vec![a, b]);

        assert!(dialer.finished(a, generation));
        assert!(dialer.start(a).is_some());
    }

    #[test]
    fn a_dial_from_before_a_rebind_is_not_wanted_after_it() {
        let mut dialer = TcpPassiveDialer::default();
        let a = dialer.learn(&tcp_passive("127.0.0.1", 5000)).unwrap();
        let old = dialer.start(a).unwrap();

        dialer.forget_dials();
        assert_eq!(dialer.known(), vec![a], "the remote still offers it");
        let new = dialer.start(a).expect("the old dial does not block it");

        assert!(!dialer.finished(a, old));
        assert_eq!(dialer.start(a), None, "the new dial is still in progress");
        assert!(dialer.finished(a, new));
    }

    #[test]
    fn a_non_ip_address_is_not_learned() {
        let mut dialer = TcpPassiveDialer::default();
        let c = tcp_passive("4f1c9e2a-0d5b-4a7e-9c3f-1b2d3e4f5a6b.local", 5000);
        assert_eq!(dialer.learn(&c), None);
        assert!(dialer.known().is_empty());
    }

    #[test]
    fn the_remote_cannot_offer_without_limit() {
        let mut dialer = TcpPassiveDialer::default();
        let offered = |dialer: &mut TcpPassiveDialer, base: u16| {
            (0..MAX_REMOTE_TCP_PASSIVE as u16 + 20)
                .filter(|i| {
                    dialer
                        .learn(&tcp_passive("127.0.0.1", base + i))
                        .and_then(|a| dialer.start(a))
                        .is_some()
                })
                .count()
        };
        assert_eq!(offered(&mut dialer, 1000), MAX_REMOTE_TCP_PASSIVE);
        // A known address is still recognised at the limit.
        assert!(dialer.learn(&tcp_passive("127.0.0.1", 1000)).is_some());

        // Restarting makes room for new addresses, but not for more dials at once.
        dialer.forget_known();
        assert_eq!(offered(&mut dialer, 2000), 0);
        assert_eq!(dialer.known().len(), MAX_REMOTE_TCP_PASSIVE);
    }
}

#[cfg(all(test, feature = "runtime-tokio"))]
mod stream_framing_tests {
    use super::*;
    use crate::runtime::default_runtime;
    use futures::StreamExt;

    /// Drive a future on the default runtime, returning its output.
    fn block_on<T>(future: impl Future<Output = T>) -> T {
        let mut out = None;
        {
            let slot = &mut out;
            default_runtime()
                .expect("a runtime")
                .block_on(Box::pin(async move {
                    *slot = Some(future.await);
                }));
        }
        out.expect("the future completed")
    }

    /// A connected pair: the transport's end, its four-tuple, and the far end.
    async fn connected_pair() -> (Arc<dyn AsyncTcpStream>, FourTuple, Arc<dyn AsyncTcpStream>) {
        let runtime = default_runtime().unwrap();
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = std_listener.local_addr().unwrap();
        let listener = runtime.wrap_tcp_listener(std_listener).unwrap();
        let (ours, theirs) =
            futures::future::join(runtime.connect_tcp(addr), listener.accept()).await;
        let ours = ours.unwrap();
        let (theirs, _) = theirs.unwrap();
        let four_tuple = FourTuple::new(ours.local_addr().unwrap(), ours.peer_addr().unwrap());
        (ours, four_tuple, theirs)
    }

    fn outgoing(four_tuple: FourTuple, bytes: &[u8]) -> TaggedBytesMut {
        TaggedBytesMut::new(
            Instant::now(),
            TransportContext::new(
                four_tuple.local_addr,
                four_tuple.peer_addr,
                TransportProtocol::TCP,
            ),
            BytesMut::from(bytes),
        )
    }

    async fn read_exactly(stream: &Arc<dyn AsyncTcpStream>, n: usize) -> Vec<u8> {
        let mut got = Vec::new();
        while got.len() < n {
            let mut buf = vec![0u8; n - got.len()];
            let read = stream.read(&mut buf).await.unwrap();
            assert!(
                read > 0,
                "the stream closed after {} of {n} bytes",
                got.len()
            );
            got.extend_from_slice(&buf[..read]);
        }
        got
    }

    /// A ChannelData message on 0x4000 carrying three bytes, padded to 8.
    const CHANNEL_DATA: [u8; 8] = [0x40, 0x00, 0x00, 0x03, b'a', b'b', b'c', 0x00];
    /// A STUN header with no attributes.
    const STUN: [u8; 20] = [
        0x01, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
    ];

    #[test]
    fn a_turn_stream_carries_messages_without_a_length_prefix() {
        block_on(async {
            let (ours, four_tuple, theirs) = connected_pair().await;
            let mut transport = RTCTcpTransport::default();
            transport.register_turn_stream(four_tuple, ours, TurnStreamSecurity::Plain);

            let written = transport
                .write(&outgoing(four_tuple, &CHANNEL_DATA))
                .await
                .unwrap();
            assert_eq!(written, CHANNEL_DATA.len());
            assert_eq!(
                read_exactly(&theirs, CHANNEL_DATA.len()).await,
                CHANNEL_DATA,
                "TURN over TCP has no RFC 4571 prefix"
            );

            // Two messages in one write come back as two messages.
            theirs
                .write_all(&[STUN.as_slice(), CHANNEL_DATA.as_slice()].concat())
                .await
                .unwrap();
            let mut messages = Vec::new();
            while messages.len() < 2 {
                let res = transport.read_futures.next().await.unwrap();
                messages.extend(transport.on_read(Instant::now(), res));
            }
            assert_eq!(messages[0].message.as_ref(), STUN);
            assert_eq!(messages[1].message.as_ref(), CHANNEL_DATA);
            assert_eq!(FourTuple::from(&messages[0].transport), four_tuple);
            assert_eq!(
                messages[0].transport.transport_protocol,
                TransportProtocol::TCP
            );
        });
    }

    #[test]
    fn an_ice_tcp_stream_keeps_its_length_prefix() {
        block_on(async {
            let (ours, four_tuple, theirs) = connected_pair().await;
            let mut transport = RTCTcpTransport::default();
            transport.register_stream(four_tuple, ours);
            transport.write(&outgoing(four_tuple, &STUN)).await.unwrap();
            let got = read_exactly(&theirs, 2 + STUN.len()).await;
            assert_eq!(&got[..2], &(STUN.len() as u16).to_be_bytes());
            assert_eq!(&got[2..], STUN);
        });
    }

    #[test]
    fn a_turn_stream_that_ends_is_reported_and_its_writes_fail() {
        block_on(async {
            let (ours, four_tuple, theirs) = connected_pair().await;
            let mut transport = RTCTcpTransport::default();
            transport.register_turn_stream(four_tuple, ours, TurnStreamSecurity::Plain);
            assert!(transport.take_closed_turn_streams().is_empty());

            drop(theirs);
            let res = transport.read_futures.next().await.unwrap();
            assert!(transport.on_read(Instant::now(), res).is_empty());
            assert_eq!(
                transport.take_closed_turn_streams(),
                vec![four_tuple],
                "the relayer has to hear that its connection is gone"
            );
            assert!(
                transport.write(&outgoing(four_tuple, &STUN)).await.is_err(),
                "a write to a dead TURN stream fails rather than vanishing"
            );
        });
    }

    #[test]
    fn a_turn_stream_that_is_not_carrying_turn_is_closed() {
        block_on(async {
            let (ours, four_tuple, theirs) = connected_pair().await;
            let mut transport = RTCTcpTransport::default();
            transport.register_turn_stream(four_tuple, ours, TurnStreamSecurity::Plain);
            // An RFC 4571 prefix is not a STUN or ChannelData header.
            theirs
                .write_all(&[0x80, 0x00, 0x00, 0x04, 1, 2, 3, 4])
                .await
                .unwrap();
            let res = transport.read_futures.next().await.unwrap();
            assert!(transport.on_read(Instant::now(), res).is_empty());
            assert_eq!(transport.take_closed_turn_streams(), vec![four_tuple]);
        });
    }

    #[test]
    fn a_released_turn_stream_is_not_reported_as_lost() {
        block_on(async {
            let (ours, four_tuple, _theirs) = connected_pair().await;
            let mut transport = RTCTcpTransport::default();
            transport.register_turn_stream(four_tuple, ours, TurnStreamSecurity::Plain);
            // The relayer let go of it: closing it is not news to anyone.
            transport.release_turn_stream(&four_tuple);
            assert!(transport.take_closed_turn_streams().is_empty());
            assert!(
                transport.write(&outgoing(four_tuple, &STUN)).await.is_err(),
                "nothing more goes out on it"
            );
        });
    }

    /// Released means closed, even toward a server with nothing to say: the read waiting on
    /// the stream holds the last reference to it, and would otherwise keep the connection
    /// open until the server next sent something.
    #[test]
    fn a_released_turn_stream_closes_at_once() {
        block_on(async {
            let (ours, four_tuple, theirs) = connected_pair().await;
            let mut transport = RTCTcpTransport::default();
            transport.register_turn_stream(four_tuple, ours, TurnStreamSecurity::Plain);
            transport.release_turn_stream(&four_tuple);
            let mut probe = [0u8; 1];
            let read = futures::future::select(
                Box::pin(theirs.read(&mut probe)),
                Box::pin(
                    default_runtime()
                        .unwrap()
                        .sleep(std::time::Duration::from_secs(2)),
                ),
            )
            .await;
            assert!(
                matches!(read, futures::future::Either::Left((Ok(0), _))),
                "the server sees the connection end"
            );
        });
    }

    /// Releasing is for TURN connections: an ICE-TCP connection on that tuple keeps framing
    /// what it reads and carrying what is written.
    #[test]
    fn releasing_an_ice_tcp_tuple_changes_nothing() {
        block_on(async {
            let (ours, four_tuple, theirs) = connected_pair().await;
            let mut transport = RTCTcpTransport::default();
            transport.register_stream(four_tuple, ours);
            transport.release_turn_stream(&four_tuple);

            let mut framed = vec![0x00, STUN.len() as u8];
            framed.extend_from_slice(&STUN);
            let mut buf = vec![0u8; TCP_READ_BUF_LEN];
            buf[..framed.len()].copy_from_slice(&framed);
            let packets = transport.on_read(
                Instant::now(),
                TcpReadResult::Packet {
                    four_tuple,
                    n: framed.len(),
                    buf,
                },
            );
            assert_eq!(packets.len(), 1, "the frame is still decoded");
            assert_eq!(packets[0].message.as_ref(), STUN);

            let written = transport.write(&outgoing(four_tuple, &STUN)).await.unwrap();
            assert_eq!(written, STUN.len(), "the stream still carries writes");
            assert_eq!(read_exactly(&theirs, framed.len()).await, framed);
            assert!(transport.take_tls_outgoing().is_empty());
        });
    }

    #[test]
    fn ice_traffic_never_falls_back_onto_a_turn_stream() {
        block_on(async {
            let (ours, turn_tuple, theirs) = connected_pair().await;
            let mut transport = RTCTcpTransport::default();
            transport.register_turn_stream(turn_tuple, ours, TurnStreamSecurity::Plain);
            // Same peer, different local address: the peer-address fallback that ICE-TCP
            // relies on must not pick the TURN connection.
            let stranger = FourTuple::new("127.0.0.1:9".parse().unwrap(), turn_tuple.peer_addr);
            let written = transport.write(&outgoing(stranger, &STUN)).await.unwrap();
            assert_eq!(written, 0, "nothing was sent");
            // Proving an absence: on loopback anything written arrives in microseconds, so
            // 200 ms of silence means nothing was written, not that it was slow.
            let mut probe = [0u8; 1];
            let read = futures::future::select(
                Box::pin(theirs.read(&mut probe)),
                Box::pin(
                    default_runtime()
                        .unwrap()
                        .sleep(std::time::Duration::from_millis(200)),
                ),
            )
            .await;
            assert!(
                matches!(read, futures::future::Either::Right(_)),
                "bytes reached the TURN server that were not its"
            );
        });
    }
}

#[cfg(all(test, any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")))]
mod tls_stream_tests {
    use super::*;
    use crate::peer_connection::transport::tls_test_support::{
        CORRUPT_APPLICATION_DATA_RECORD, TestCa, TestTlsClientState, TestTlsServer,
    };
    use crate::peer_connection::transport::turn_stream::test_support::{
        MemoryStream, SERVER_NAME, established, trusting,
    };
    use rtc::turn::tls::rustls::AlertDescription;
    use rtc::turn::tls::{HandshakeProgress, TurnTlsHandshake, TurnTlsServerName};

    /// A STUN header with no attributes.
    const STUN: [u8; 20] = [
        0x01, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
    ];
    /// A ChannelData message on 0x4000 carrying three bytes, padded to 8.
    const CHANNEL_DATA: [u8; 8] = [0x40, 0x00, 0x00, 0x03, b'a', b'b', b'c', 0x00];

    fn four_tuple() -> FourTuple {
        FourTuple::new(
            SocketAddr::from(([127, 0, 0, 1], 40001)),
            SocketAddr::from(([127, 0, 0, 1], 5349)),
        )
    }

    fn outgoing_message(bytes: &[u8]) -> TaggedBytesMut {
        TaggedBytesMut::new(
            Instant::now(),
            TransportContext::new(
                four_tuple().local_addr,
                four_tuple().peer_addr,
                TransportProtocol::TCP,
            ),
            BytesMut::from(bytes),
        )
    }

    fn received(bytes: &[u8]) -> TcpReadResult {
        let mut buf = vec![0u8; TCP_READ_BUF_LEN];
        buf[..bytes.len()].copy_from_slice(bytes);
        TcpReadResult::Packet {
            four_tuple: four_tuple(),
            n: bytes.len(),
            buf,
        }
    }

    #[test]
    fn a_secured_turn_stream_decrypts_before_framing() {
        let (session, mut server) = established(&TestCa::generate());
        let mut transport = RTCTcpTransport::default();
        transport.register_turn_stream(
            four_tuple(),
            MemoryStream::silent(),
            TurnStreamSecurity::Secured(Box::new(session)),
        );

        server.send(&STUN[..9]);
        let first_record = server.take_outgoing();
        server.send(&STUN[9..]);
        let second_record = server.take_outgoing();

        assert!(
            transport
                .on_read(Instant::now(), received(&first_record))
                .is_empty(),
            "half a message is not a message"
        );
        let messages = transport.on_read(Instant::now(), received(&second_record));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message.as_ref(), STUN);
        assert_eq!(FourTuple::from(&messages[0].transport), four_tuple());
    }

    #[test]
    fn a_secured_turn_stream_encrypts_writes_in_order() {
        let (session, mut server) = established(&TestCa::generate());
        let stream = MemoryStream::silent();
        let mut transport = RTCTcpTransport::default();
        transport.register_turn_stream(
            four_tuple(),
            stream.clone(),
            TurnStreamSecurity::Secured(Box::new(session)),
        );

        futures::executor::block_on(async {
            let first = transport.write(&outgoing_message(&STUN)).await.unwrap();
            let second = transport
                .write(&outgoing_message(&CHANNEL_DATA))
                .await
                .unwrap();
            assert_eq!((first, second), (STUN.len(), CHANNEL_DATA.len()));
        });

        let on_the_wire = stream.take_written();
        assert!(
            !on_the_wire.windows(STUN.len()).any(|window| window == STUN),
            "the plaintext never reaches the socket"
        );
        assert_eq!(
            server.receive(&on_the_wire),
            [STUN.as_slice(), CHANNEL_DATA.as_slice()].concat()
        );
    }

    #[test]
    fn a_plain_turn_stream_is_unchanged() {
        let stream = MemoryStream::silent();
        let mut transport = RTCTcpTransport::default();
        transport.register_turn_stream(four_tuple(), stream.clone(), TurnStreamSecurity::Plain);

        futures::executor::block_on(async {
            transport
                .write(&outgoing_message(&CHANNEL_DATA))
                .await
                .unwrap();
        });
        assert_eq!(stream.take_written(), CHANNEL_DATA);

        let messages = transport.on_read(Instant::now(), received(&STUN));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message.as_ref(), STUN);
        assert!(transport.take_tls_outgoing().is_empty());
    }

    fn secured_transport(stream: Arc<MemoryStream>) -> (RTCTcpTransport, TestTlsServer) {
        let (session, server) = established(&TestCa::generate());
        let mut transport = RTCTcpTransport::default();
        transport.register_turn_stream(
            four_tuple(),
            stream,
            TurnStreamSecurity::Secured(Box::new(session)),
        );
        assert!(transport.take_tls_outgoing().is_empty());
        (transport, server)
    }

    /// Returns the bytes handed out for writing, all for the one stream under test.
    fn handed_out(transport: &mut RTCTcpTransport) -> Vec<u8> {
        let outgoing = transport.take_tls_outgoing();
        assert!(
            outgoing
                .iter()
                .all(|item| item.four_tuple == four_tuple() && !item.bytes.is_empty()),
            "every entry is for the stream and carries bytes"
        );
        outgoing.into_iter().flat_map(|item| item.bytes).collect()
    }

    /// rustls answers a key update in front of the next record it sends, not while reading.
    #[test]
    fn a_key_update_from_the_server_is_answered_on_the_next_write() {
        let stream = MemoryStream::silent();
        let (mut transport, mut server) = secured_transport(stream.clone());
        server.request_key_update();
        assert!(
            transport
                .on_read(Instant::now(), received(&server.take_outgoing()))
                .is_empty()
        );
        assert!(transport.take_tls_outgoing().is_empty());

        futures::executor::block_on(transport.write(&outgoing_message(&STUN))).unwrap();
        let observed = server.observe(&stream.take_written());
        assert_eq!(observed.plaintext, STUN);
        assert_eq!(observed.client, TestTlsClientState::Open);
    }

    /// A server that closes right behind its handshake flight: the session answers the close
    /// as the handshake completes, so the answer leaves with the client's Finished (RFC 8446
    /// §6.1), and the stream is reported closed as it is registered, with nothing left to send.
    #[test]
    fn a_close_that_came_with_the_handshake_ends_the_stream_as_it_is_registered() {
        let ca = TestCa::generate();
        let mut server = ca.server(&[SERVER_NAME]);
        let name = TurnTlsServerName::parse(SERVER_NAME).unwrap();
        let mut handshake = TurnTlsHandshake::start(&trusting(&ca), &name).unwrap();
        server.receive(&handshake.take_outgoing());
        server.close();
        let HandshakeProgress::Established(mut session) =
            handshake.advance(&server.take_outgoing()).unwrap()
        else {
            panic!("TLS 1.3 completes in one round trip");
        };
        assert_eq!(
            server.observe(&session.take_outgoing()).client,
            TestTlsClientState::ClosedCleanly,
            "the answer leaves with Finished"
        );

        let mut transport = RTCTcpTransport::default();
        transport.register_turn_stream(
            four_tuple(),
            MemoryStream::silent(),
            TurnStreamSecurity::Secured(Box::new(session)),
        );
        assert_eq!(transport.take_closed_turn_streams(), vec![four_tuple()]);
        assert!(!transport.has_stream_for(&four_tuple()));
        assert!(transport.take_tls_outgoing().is_empty());
    }

    #[test]
    fn a_tls_close_removes_the_turn_stream() {
        let (mut transport, mut server) = secured_transport(MemoryStream::silent());
        server.close();
        assert!(
            transport
                .on_read(Instant::now(), received(&server.take_outgoing()))
                .is_empty()
        );
        assert_eq!(transport.take_closed_turn_streams(), vec![four_tuple()]);
        assert!(!transport.has_stream_for(&four_tuple()));
    }

    /// The session reports a close that came behind plaintext only on its next call: the
    /// plaintext is still delivered, the close is answered, and the stream is reported closed
    /// at once rather than left until the server ends TCP.
    #[test]
    fn a_close_behind_plaintext_in_one_read_delivers_it_then_ends_the_stream() {
        let (mut transport, mut server) = secured_transport(MemoryStream::silent());
        server.send(&STUN);
        server.close();
        let packets = transport.on_read(Instant::now(), received(&server.take_outgoing()));
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].message.as_ref(), STUN);
        assert_eq!(transport.take_closed_turn_streams(), vec![four_tuple()]);
        assert!(!transport.has_stream_for(&four_tuple()));
        assert_eq!(
            server.observe(&handed_out(&mut transport)).client,
            TestTlsClientState::ClosedCleanly
        );
    }

    #[test]
    fn a_released_secured_stream_sends_close_notify() {
        let (mut transport, mut server) = secured_transport(MemoryStream::silent());
        transport.release_turn_stream(&four_tuple());

        let closing = handed_out(&mut transport);
        assert_eq!(
            server.observe(&closing).client,
            TestTlsClientState::ClosedCleanly
        );
        assert!(transport.take_closed_turn_streams().is_empty());
        assert!(transport.read_futures.is_empty());
    }

    #[test]
    fn a_corrupted_record_fails_the_stream_with_an_alert() {
        let (mut transport, mut server) = secured_transport(MemoryStream::silent());
        assert!(
            transport
                .on_read(Instant::now(), received(&CORRUPT_APPLICATION_DATA_RECORD))
                .is_empty()
        );
        assert_eq!(transport.take_closed_turn_streams(), vec![four_tuple()]);

        let alert = handed_out(&mut transport);
        assert!(transport.take_tls_outgoing().is_empty(), "handed out once");
        assert_eq!(
            server.observe(&alert).client,
            TestTlsClientState::Alerted(AlertDescription::BadRecordMac)
        );
    }

    #[test]
    fn a_failed_write_of_tls_bytes_reports_the_stream_closed() {
        let stream = MemoryStream::refusing_writes();
        let (mut transport, _server) = secured_transport(stream.clone());
        let failed = futures::executor::block_on(stream.write_all(b"tls bytes"));
        assert!(failed.is_err());
        transport.turn_stream_write_failed(&four_tuple());

        assert_eq!(transport.take_closed_turn_streams(), vec![four_tuple()]);
        assert!(transport.read_futures.is_empty());
        let write = futures::executor::block_on(transport.write(&outgoing_message(&STUN)));
        assert!(write.is_err(), "a write after the loss fails");
    }

    #[test]
    fn a_failed_write_of_a_released_streams_close_notify_is_not_reported() {
        let (mut transport, _server) = secured_transport(MemoryStream::refusing_writes());
        transport.release_turn_stream(&four_tuple());
        let outgoing = transport.take_tls_outgoing();
        assert_eq!(outgoing.len(), 1);
        let failed = futures::executor::block_on(outgoing[0].stream.write_all(&outgoing[0].bytes));
        assert!(failed.is_err());
        transport.turn_stream_write_failed(&outgoing[0].four_tuple);

        assert!(transport.take_closed_turn_streams().is_empty());
    }
}
