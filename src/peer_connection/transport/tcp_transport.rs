use crate::peer_connection::driver::PeerConnectionDriverEvent;
use crate::peer_connection::transport::{TcpReadResult, is_retryable_socket_recv_error};
use crate::runtime::{AsyncTcpListener, AsyncTcpStream, Runtime, Sender};
use bytes::BytesMut;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use log::{debug, error, trace};
use rtc::ice::candidate::Candidate;
use rtc::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit,
    RTCIceCandidatePair, RTCIceProtocol,
};
use rtc::shared::FourTuple;
use rtc::shared::error::Result;
use rtc::shared::tcp_framing::{TcpFrameDecoder, frame_packet};
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

const TCP_READ_BUF_LEN: usize = 4096;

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

#[derive(Default)]
pub(crate) struct RTCTcpTransport {
    listeners: HashMap<SocketAddr, Arc<dyn AsyncTcpListener>>,
    streams: HashMap<FourTuple, Arc<dyn AsyncTcpStream>>,
    decoders: HashMap<FourTuple, TcpFrameDecoder>,
    pub(crate) accept_futures: FuturesUnordered<BoxFuture<'static, TcpAcceptResult>>,
    pub(crate) read_futures: FuturesUnordered<TcpRead>,
    previous_streams: HashSet<FourTuple>,
}

impl RTCTcpTransport {
    pub(crate) fn begin_rebind(&mut self) {
        // RFC 6544 §9.2: release listener ports, but leave established streams,
        // framing state and in-flight reads intact until ICE selects a pair.
        self.accept_futures.clear();
        self.listeners.clear();
        self.previous_streams = self.streams.keys().copied().collect();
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

    pub(crate) fn listener_count(&self) -> usize {
        self.listeners.len()
    }

    pub(crate) fn has_stream_for(&self, four_tuple: &FourTuple) -> bool {
        self.streams.contains_key(four_tuple)
    }

    /// Whether there is a live stream whose far end is `peer_addr`.
    pub(crate) fn has_stream_to(&self, peer_addr: SocketAddr) -> bool {
        self.streams
            .keys()
            .any(|four_tuple| four_tuple.peer_addr == peer_addr)
    }

    fn find_stream(&self, four_tuple: &FourTuple) -> Option<Arc<dyn AsyncTcpStream>> {
        self.streams.get(four_tuple).cloned().or_else(|| {
            self.streams
                .values()
                .find(|stream| {
                    stream
                        .peer_addr()
                        .is_ok_and(|peer| peer == four_tuple.peer_addr)
                })
                .cloned()
        })
    }

    fn remove_stream(&mut self, four_tuple: &FourTuple) {
        self.previous_streams.remove(four_tuple);
        self.streams.remove(four_tuple);
        self.decoders.remove(four_tuple);
    }

    pub(crate) fn write<'a>(
        &self,
        msg: &'a TaggedBytesMut,
    ) -> Pin<Box<dyn Future<Output = Result<usize>> + Send + 'a>> {
        let four_tuple = FourTuple::from(&msg.transport);
        let Some(stream) = self.find_stream(&four_tuple) else {
            trace!("No TCP stream found for {:?}", four_tuple);
            return Box::pin(async { Ok(0) });
        };

        let framed = frame_packet(&msg.message);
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
        self.previous_streams.remove(&four_tuple);
        self.streams.insert(four_tuple, stream.clone());
        self.decoders.insert(four_tuple, TcpFrameDecoder::new());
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
        let four_tuple = FourTuple {
            local_addr: stream_local_addr,
            peer_addr,
        };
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
                    if let Some(decoder) = self.decoders.get_mut(&four_tuple) {
                        decoder.extend_from_slice(&buf[..n]);
                        while let Some(packet) = decoder.next_packet() {
                            out.push(TaggedBytesMut {
                                now,
                                transport: TransportContext {
                                    local_addr: four_tuple.local_addr,
                                    peer_addr: four_tuple.peer_addr,
                                    ecn: None,
                                    transport_protocol: TransportProtocol::TCP,
                                },
                                message: BytesMut::from(&packet[..]),
                            });
                        }
                    }
                    if let Some(stream) = self.streams.get(&four_tuple).cloned() {
                        self.arm_read(four_tuple, stream);
                    }
                }
            }
            TcpReadResult::Error {
                four_tuple,
                err,
                buf: _,
            } => {
                if is_retryable_socket_recv_error(&err) {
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

    pub(crate) fn gather_candidates(&self) -> Vec<RTCIceCandidateInit> {
        tcp_host_candidates(self.listeners.keys().copied())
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
                    let four_tuple = FourTuple {
                        local_addr,
                        peer_addr,
                    };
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

/// Passive and active host candidates for one set of listen addresses — shared by
/// [`RTCTcpTransport::gather_candidates`] (per-connection listeners) and the driver's TCP-mux
/// path (the mux's one listener, expanded per interface).
pub(crate) fn tcp_host_candidates(
    addrs: impl IntoIterator<Item = SocketAddr>,
) -> Vec<RTCIceCandidateInit> {
    let mut candidates = Vec::new();
    for local_addr in addrs {
        // Gather passive TCP candidate
        let passive_config = CandidateHostConfig {
            base_config: CandidateConfig {
                network: "tcp".to_owned(),
                address: local_addr.ip().to_string(),
                port: local_addr.port(),
                component: 1,
                ..Default::default()
            },
            tcp_type: rtc::ice::tcp_type::TcpType::Passive,
        };
        if let Ok(candidate) = passive_config.new_candidate_host()
            && let Ok(candidate_init) = RTCIceCandidate::from(&candidate).to_json()
        {
            candidates.push(candidate_init);
        }

        // Gather active TCP candidate
        let active_config = CandidateHostConfig {
            base_config: CandidateConfig {
                network: "tcp".to_owned(),
                address: local_addr.ip().to_string(),
                port: 9, // Discard port placeholder for active candidates
                component: 1,
                ..Default::default()
            },
            tcp_type: rtc::ice::tcp_type::TcpType::Active,
        };
        if let Ok(candidate) = active_config.new_candidate_host()
            && let Ok(candidate_init) = RTCIceCandidate::from(&candidate).to_json()
        {
            candidates.push(candidate_init);
        }
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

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
                transport.register_stream(
                    FourTuple {
                        local_addr,
                        peer_addr,
                    },
                    stream,
                );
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
            let udp = RTCIceCandidate {
                protocol: RTCIceProtocol::Udp,
                ..Default::default()
            };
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
