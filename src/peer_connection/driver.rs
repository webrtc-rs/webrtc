//! Peer connection driver (event loop)
//!
//! Follows the rtc EventLoop pattern with async select

use super::transport::stun_gatherer::{
    RTCStunGatherEventIn, RTCStunGatherEventOut, RTCStunGatherer,
};
use super::transport::turn_relayer::{RTCTurnRelayEventIn, RTCTurnRelayEventOut, RTCTurnRelayer};
use super::transport::turn_stream::{
    ConnectedTurnStream, TurnStreamConnectError, TurnStreamConnectId, TurnTlsSetting,
};
use super::transport::{Resolution, ResolutionRequest, resolve_ice_servers};
use crate::data_channel::{DataChannelEvent, DataChannelImpl, RTCDataChannelId};
use crate::media_stream::track_local::TrackLocalEvent;
use crate::media_stream::track_remote::static_rtp::TrackRemoteStaticRTP;
use crate::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use crate::peer_connection::PeerConnectionRef;
use crate::peer_connection::ice_credentials;
use crate::peer_connection::track_events::TrackEvents;
use crate::peer_connection::transport::tcp_mux::{TcpMux, TcpMuxConnHandle, TcpMuxedConn};
use crate::peer_connection::transport::tcp_transport::{
    self, ActiveTcp, RTCTcpTransport, TcpPassiveDialer,
};
use crate::peer_connection::transport::udp_mux::{UdpMux, UdpMuxConnHandle};
use crate::peer_connection::transport::{
    MAX_GSO_BATCH_BYTES, MAX_GSO_SEGMENTS, MIN_GSO_RUN, SocketRecvResult, UDP_RECV_BUF_LEN,
    gro_recv_buf_len, is_retryable_socket_recv_error,
};
use crate::rtp_transceiver::rtp_receiver::RtpReceiverImpl;
use crate::rtp_transceiver::{RtpReceiver, RtpTransceiverImpl};
use crate::runtime::{
    AsyncTcpStream, AsyncUdpSocket, EcnCodepoint, Receiver, RecvMeta, Runtime, Sender, Transmit,
    TrySendError, channel,
};
use bytes::{Bytes, BytesMut};
use futures::FutureExt; // For .fuse() in futures::select!
use futures::future::OptionFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use log::{debug, error, trace, warn};
use rtc::ice::candidate::Candidate;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::mdns::{MDNS_PORT, MulticastSocket};
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::setting_engine::{IceCandidateFilters, MulticastDNS};
use rtc::peer_connection::configuration::{RTCIceServer, RTCIceTransportPolicy};
use rtc::peer_connection::event::{
    RTCDataChannelEvent, RTCPeerConnectionEvent, RTCPeerConnectionIceErrorEvent, RTCTrackEvent,
};
use rtc::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtc::peer_connection::state::{RTCIceConnectionState, RTCIceGatheringState};
use rtc::peer_connection::transport::RTCIceCandidateInit;
use rtc::rtp_transceiver::{RTCRtpReceiverId, RTCRtpSenderId};
use rtc::sansio::Protocol;
use rtc::shared::error::{Error, Result};
use rtc::shared::ifaces::{Interface, ifaces};
use rtc::shared::{FiveTuple, FourTuple, TaggedBytesMut, TransportContext, TransportProtocol};
use rtc::{rtcp, rtp};
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------------------
// Internal channel overflow policy
//
// Four bounded channels connect the application to this driver. When one is full the send
// site must do one of five things, and **every** send site on them is tagged with which,
// in a `overflow:` comment. Grep `overflow:` to enumerate them; an untagged send site on
// one of these channels is unreviewed, not "fine by default".
//
//   overflow: awaited   the producer is the application, which blocks. Nothing is lost.
//   overflow: nudge     a flag-backed notification. The durable state is an `AtomicBool`
//                       this loop polls unconditionally, so dropping the wake loses
//                       nothing. Do NOT "fix" these into awaits — see `wake_writes`.
//   overflow: detached  the producer is a spawned task with nothing else to do; it blocks,
//                       parking itself and never this loop.
//   overflow: DROPS     currently discards on `Full`. A bug where the payload has a
//                       delivery guarantee (data channel — webrtc#858), inherent loss
//                       where it does not (media). Tagged with the task that resolves it.
//
// The one rule that constrains the fix: **this loop must never block on a send.** It also
// drives ICE consent, DTLS retransmits and SCTP timers, so awaiting a slow consumer here
// would expire consent and drop the connection. Back-pressure on a driver → application
// channel means *stop pulling from the core*, never *wait here*.
// ---------------------------------------------------------------------------------------

/// Capacity of the **application → driver** event channel (WriteNotify, IceGathering, Close, …).
///
/// Producers block (`send().await`) rather than dropping, except for two flag-backed nudges —
/// `WriteNotify` and `Close` from `Drop` — whose real signal is an `AtomicBool` this loop polls
/// every iteration, so a dropped nudge loses nothing.
pub(crate) const APPLICATION_TO_DRIVER_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Capacity of each **driver → data-channel** event channel (OnOpen, OnMessage, OnClose, …).
///
/// Every variant on this queue carries a delivery guarantee: `OnMessage` because a reliable
/// channel promises it, the lifecycle events because losing one leaves the application's view
/// of the channel permanently wrong. Overflow here is [webrtc#858](https://github.com/webrtc-rs/webrtc/issues/858).
pub(crate) const DRIVER_TO_DATA_CHANNEL_EVENT_CHANNEL_CAPACITY: usize = 256;

/// How many events may stay retained for a channel that has no registered receiver.
///
/// Retention covers a registration that is still in flight, which is resolved by the very
/// next `poll_events` — one `poll_reads` pass of events, far below this. The cap exists for
/// the state that never resolves: an application that dropped its `DataChannel` without
/// closing the stream, whose events would otherwise accumulate for the life of the
/// connection. See [`Driver::flush_pending_data_channel_events`].
const MAX_UNREGISTERED_PENDING_DATA_CHANNEL_EVENTS: usize =
    DRIVER_TO_DATA_CHANNEL_EVENT_CHANNEL_CAPACITY;

/// Capacity of each **driver → track-remote** event channel
/// (OnOpen, OnMute, OnUnmute, OnEnded, OnRtpPacket, OnRtcpPacket).
///
/// Mixed contracts: media may be dropped (there is no flow control upstream of RTP to push
/// back to), lifecycle may not. Splitting the queue was considered and rejected; the residual
/// is accepted and made observable instead.
pub(crate) const DRIVER_TO_TRACK_REMOTE_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Capacity of each **driver → track-local** event channel.
///
/// `TrackLocalEvent::OnRtcpPacket` is its only variant and only producer — this queue carries
/// no lifecycle traffic at all, so unlike track-remote it has nothing that must not be dropped.
pub(crate) const DRIVER_TO_TRACK_LOCAL_EVENT_CHANNEL_CAPACITY: usize = 256;

const DEFAULT_TIMEOUT_DURATION: Duration = Duration::from_secs(86400); // 1 day duration
/// How long a TCP connection to a TURN server may take before that server is given up on.
/// Gathering waits for it, so it is bounded well under what an application waits for
/// gathering to complete.
const TURN_TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The resolution at which an already-expired deadline is worth re-handling.
///
/// Network protocol timers are millisecond-grained — SCTP retransmits, ICE consent, DTLS
/// backoff, TURN refresh. Handling an expired deadline more than once within the same
/// millisecond therefore cannot advance any of them; it can only spin. So when a deadline is
/// already past *and* less than this has elapsed since the last time one was handled, the loop
/// waits out the remainder instead of looping straight back.
///
/// That waiting is the point. `select!` is the only place this loop reads sockets, takes driver
/// events, or notices `Close`, and the previous code reached it only when a deadline was in the
/// future — so a source that never advanced past `now` starved the connection *and* the
/// shutdown meant to end it. See [webrtc#862](https://github.com/webrtc-rs/webrtc/issues/862).
///
/// Deliberately a time bound rather than a comparison of successive deadlines. A source stuck
/// at one instant is only the easiest shape to spot; one returning a *different* expired
/// instant each time — a timer advancing slower than the clock, or a deadline derived from the
/// newest packet's arrival — spins exactly as hard while never repeating a value. Rate-limiting
/// by elapsed time catches every shape.
const MIN_IMMEDIATE_TIMEOUT_INTERVAL: Duration = Duration::from_millis(1);

thread_local! {
    /// The connection whose driver task this thread is polling at this moment, or `0`.
    static POLLING_DRIVER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Identifies a connection for [`POLLING_DRIVER`].
fn driver_id(inner: &Arc<PeerConnectionRef>) -> usize {
    Arc::as_ptr(inner) as usize
}

/// Whether the caller is running inside `inner`'s own driver task.
///
/// Application callbacks are awaited on the driver task, so this is true for a `close()`
/// called from one of them. Waiting there for the driver to finish can never succeed (it cannot
/// make progress until the callback returns), and aborting it would cut off the TURN releases it
/// sends on its way out.
pub(crate) fn is_polling_driver(inner: &Arc<PeerConnectionRef>) -> bool {
    POLLING_DRIVER.with(|polling| polling.get()) == driver_id(inner)
}

/// Runs a connection's driver future, recording on the polling thread for the duration of every
/// poll which connection it belongs to, so [`is_polling_driver`] can answer from inside it.
///
/// Recorded per poll rather than per task because a multi-threaded runtime may poll the task on a
/// different thread each time; everything the driver awaits, callbacks included, runs within one
/// of those polls.
pub(crate) struct DriverTask {
    id: usize,
    future: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl DriverTask {
    pub(crate) fn new(
        inner: &Arc<PeerConnectionRef>,
        future: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            id: driver_id(inner),
            future: Box::pin(future),
        }
    }
}

impl Future for DriverTask {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        /// Restores the previous marker even if the poll panics.
        struct Restore(usize);
        impl Drop for Restore {
            fn drop(&mut self) {
                POLLING_DRIVER.with(|polling| polling.set(self.0));
            }
        }

        let this = self.get_mut();
        let _restore = Restore(POLLING_DRIVER.with(|polling| polling.replace(this.id)));
        this.future.as_mut().poll(cx)
    }
}

/// Insert `sender` for `channel_id`, returning `true` if the channel should be announced.
pub(crate) fn insert_data_channel_event_sender(
    data_channels: &mut HashMap<RTCDataChannelId, Sender<DataChannelEvent>>,
    channel_id: RTCDataChannelId,
    sender: Sender<DataChannelEvent>,
) -> bool {
    match data_channels.entry(channel_id) {
        Entry::Vacant(e) => {
            e.insert(sender);
            true
        }
        Entry::Occupied(mut e) if e.get().is_closed() => {
            e.insert(sender);
            true
        }
        Entry::Occupied(_) => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageOutcome {
    Delivered,
    /// Kept in `pending` for a later `flush_pending_data_channel_events` pass.
    Retained,
    /// The application dropped its receiver; the event is gone for good.
    NoLiveReceiver,
}

/// Hand `event` to `channel_id`'s consumer, retaining it in `pending` when it cannot
/// be delivered right now.
///
/// Two cases retain rather than deliver:
///
/// - the consumer's queue is full (back-pressure), or
/// - the channel has no registered sender: either its `OnOpen` is still queued behind
///   the event, or the application has dropped its `DataChannel`. TURN-relay ingest
///   feeds the core and drains data-channel messages in the same `poll_reads` pass,
///   while the `OnOpen` those messages' channel produced waits for the next
///   `poll_events` — so a channel's first message can reach here before its
///   registration does. A reliable ordered channel promises delivery, and SCTP has
///   already acknowledged the bytes, so dropping here loses the message with no way for
///   the peer to tell. The flush after registration delivers it; the `OnOpen` path
///   lifts retained events out first so the open still precedes them.
///
///   Those two states are indistinguishable from here — `DataChannelImpl::drop`
///   unregisters the sender without closing the SCTP stream, so a dropped channel looks
///   exactly like one whose registration is still in flight. They are told apart by
///   consequence rather than by prediction: see
///   [`Driver::flush_pending_data_channel_events`], where an unregistered channel is
///   bounded and never reports back-pressure.
///
/// Anything already retained for the channel goes first, or a later event would
/// overtake an earlier one — W3C queues `message` and `close` as tasks on the same
/// event loop, so a close must never arrive before data that preceded it.
fn stage_data_channel_event(
    senders: &HashMap<RTCDataChannelId, Sender<DataChannelEvent>>,
    pending: &mut HashMap<RTCDataChannelId, VecDeque<DataChannelEvent>>,
    channel_id: RTCDataChannelId,
    event: DataChannelEvent,
) -> StageOutcome {
    if let Some(queued) = pending.get_mut(&channel_id) {
        queued.push_back(event);
        return StageOutcome::Retained;
    }

    let Some(evt_tx) = senders.get(&channel_id) else {
        pending.entry(channel_id).or_default().push_back(event);
        return StageOutcome::Retained;
    };

    // overflow: retained — `Full` hands the event back and it is kept, not dropped.
    match evt_tx.try_send(event) {
        Ok(()) => StageOutcome::Delivered,
        Err(TrySendError::Full(event)) => {
            pending.entry(channel_id).or_default().push_back(event);
            StageOutcome::Retained
        }
        Err(TrySendError::Disconnected(_)) => StageOutcome::NoLiveReceiver,
    }
}

/// Retry everything retained in `pending`, and report whether a *registered* consumer is
/// still behind. See [`Driver::flush_pending_data_channel_events`] for why only a
/// registered consumer may report back-pressure.
fn flush_staged_data_channel_events(
    senders: &HashMap<RTCDataChannelId, Sender<DataChannelEvent>>,
    pending: &mut HashMap<RTCDataChannelId, VecDeque<DataChannelEvent>>,
) -> bool {
    let mut blocked = false;
    for (channel_id, queued) in pending.iter_mut() {
        let Some(evt_tx) = senders.get(channel_id) else {
            // Registration in flight, or the channel is gone. Keep what fits: a
            // registration that is coming lands on the very next `poll_events`, so the
            // cap is only ever reached by a channel nobody will register again. Either
            // way this channel does not hold the drain.
            if queued.len() > MAX_UNREGISTERED_PENDING_DATA_CHANNEL_EVENTS {
                let dropped = queued.len() - MAX_UNREGISTERED_PENDING_DATA_CHANNEL_EVENTS;
                queued.truncate(MAX_UNREGISTERED_PENDING_DATA_CHANNEL_EVENTS);
                warn!(
                    "data channel {:?}: dropped {} event(s) with no registered receiver",
                    channel_id, dropped
                );
            }
            continue;
        };
        while let Some(event) = queued.pop_front() {
            // overflow: retained — on `Full` it goes back on the front and delivery
            // stops for this channel, so order holds.
            match evt_tx.try_send(event) {
                Ok(()) => {}
                Err(TrySendError::Full(event)) => {
                    queued.push_front(event);
                    break;
                }
                Err(TrySendError::Disconnected(_)) => {
                    queued.clear();
                    break;
                }
            }
        }
        blocked |= !queued.is_empty();
    }

    pending.retain(|_, queued| !queued.is_empty());
    blocked
}

/// Re-queue `retained` behind anything already pending for `channel_id`. Used after an
/// `OnOpen` delivery, whose own send may itself have been retained on a full queue —
/// appending keeps arrival order either way.
fn restage_retained_data_channel_events(
    pending: &mut HashMap<RTCDataChannelId, VecDeque<DataChannelEvent>>,
    channel_id: RTCDataChannelId,
    mut retained: VecDeque<DataChannelEvent>,
) {
    pending.entry(channel_id).or_default().append(&mut retained);
}

/// Send `buf` to `target` without allocating.
///
/// Polls [`AsyncUdpSocket::poll_send`] directly rather than going through the trait's
/// boxed-future convenience (`send_to`), which would cost one heap allocation per datagram
/// on the hot path. `segment_size` of `0` sends a single datagram; non-zero requests UDP
/// GSO — only valid when the socket reports `max_gso_segments() > 1`. `ecn` carries the raw
/// two codepoint bits. `src_ip` pins the datagram's source address on a wildcard socket (a
/// shared mux socket is the case that needs it); `None` leaves the choice to the kernel.
async fn send_datagrams(
    socket: &dyn AsyncUdpSocket,
    buf: &[u8],
    segment_size: usize,
    target: SocketAddr,
    ecn: Option<u8>,
    src_ip: Option<IpAddr>,
) -> Result<usize> {
    let transmit = Transmit {
        destination: target,
        ecn: ecn.and_then(EcnCodepoint::from_bits),
        contents: buf,
        // `0` means "no segmentation": hand the whole buffer over as one datagram rather
        // than asking the kernel to shred it into 0-byte segments.
        segment_size: (segment_size != 0).then_some(segment_size),
        src_ip,
    };
    futures::future::poll_fn(|cx| socket.poll_send(cx, &transmit))
        .await
        .map_err(Error::from)
}

/// The local addresses to bind, as the application configured them.
///
/// They are held unresolved, whatever type they have, and looked up on each bind.
#[derive(Default)]
pub(crate) struct ConfiguredAddrs(Option<LookUp>);

type LookUp = Box<dyn Fn() -> io::Result<Vec<SocketAddr>> + Send>;

impl ConfiguredAddrs {
    /// Keeps the addresses, without looking them up.
    pub(crate) fn new<A: ToSocketAddrs + Send + 'static>(addrs: Vec<A>) -> Self {
        if addrs.is_empty() {
            return Self::default();
        }
        Self(Some(Box::new(move || {
            let mut addresses = Vec::new();
            for addr in &addrs {
                addresses.extend(addr.to_socket_addrs()?);
            }
            Ok(addresses)
        })))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    fn look_up(&self) -> io::Result<Vec<SocketAddr>> {
        self.0.as_ref().map_or(Ok(Vec::new()), |look_up| look_up())
    }
}

/// One address to bind, as produced by [`resolve_bind_addrs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BindAddr {
    addr: SocketAddr,
    /// True when this address came from enumerating the local interfaces rather than from the
    /// application's configuration.
    ///
    /// Both are skipped when they fail to bind — see
    /// [`bind_transports`](PeerConnectionDriver::bind_transports) — so this only says how loudly
    /// to say so. An enumerated address that has gone away between the enumeration and the bind
    /// (the interface disappeared, or an IPv6 address is still in duplicate-address detection) is
    /// routine; a *configured* one that cannot be bound is something the application asked for
    /// and did not get, which is worth an error in its log even when the connection survives it.
    enumerated: bool,
}

/// Resolve the configured bind addresses into the concrete addresses to bind **now**.
///
/// Called on every [`bind_transports`](PeerConnectionDriver::bind_transports) rather than once at
/// construction, because between the initial bind and an ICE-restart rebind the device may have
/// changed network (webrtc#874): a host name can point somewhere new, and — the case that matters
/// on mobile — the set of local interfaces is different. Resolving late is what lets the rebind
/// follow the handover instead of asking for an address that no longer exists.
fn resolve_bind_addrs(
    addrs: &ConfiguredAddrs,
    filters: &IceCandidateFilters,
) -> Result<Vec<BindAddr>> {
    Ok(expand_bind_addrs(&addrs.look_up()?, filters))
}

/// Replaces each wildcard of `addresses` by the addresses of the local interfaces, and applies the
/// filters.
fn expand_bind_addrs(addresses: &[SocketAddr], filters: &IceCandidateFilters) -> Vec<BindAddr> {
    let need_names = filters.has_interface_filter() && !addresses.is_empty();
    let interfaces = if need_names || addresses.iter().any(|a| a.ip().is_unspecified()) {
        ifaces().unwrap_or_else(|err| {
            warn!("Failed to enumerate local interfaces: {err}");
            Vec::new()
        })
    } else {
        Vec::new()
    };
    select_bind_addrs(addresses, &interfaces, filters)
}

/// Evaluate policy on the actual address before deduplication or binding.
/// One IP may appear on more than one interface, including a rejected one.
fn select_bind_addrs(
    addresses: &[SocketAddr],
    interfaces: &[Interface],
    filters: &IceCandidateFilters,
) -> Vec<BindAddr> {
    let mut out = Vec::new();
    for &addr in addresses {
        if !addr.ip().is_unspecified() {
            if filters.allows_ip(addr.ip())
                && (!filters.has_interface_filter()
                    || interfaces.iter().any(|iface| {
                        iface.addr.is_some_and(|a| a.ip() == addr.ip())
                            && filters.allows_interface(&iface.name)
                    }))
            {
                push_unique(&mut out, addr, false);
            }
            continue;
        }

        let mut usable = false;
        for interface in interfaces {
            let Some(local) = interface.addr else {
                continue;
            };
            let ip = local.ip();
            // A wildcard means every usable host address of its family.
            // Link-local IPv6 addresses would lose their scope ID in SDP.
            if local.is_ipv4() != addr.is_ipv4()
                || (ip.is_loopback() && !filters.includes_loopback())
                || ip.is_unspecified()
                || is_link_local(&ip)
                || !filters.allows_interface(&interface.name)
                || !filters.allows_ip(ip)
            {
                continue;
            }
            // An address already listed explicitly still counts as usable.
            usable = true;
            push_unique(&mut out, SocketAddr::new(ip, addr.port()), true);
        }
        // Preserve the relay fallback only when it cannot bypass a filter,
        // including when interface enumeration failed.
        if !usable && filters.is_empty() {
            push_unique(&mut out, addr, false);
        }
    }
    out
}

fn push_unique(out: &mut Vec<BindAddr>, addr: SocketAddr, enumerated: bool) {
    // `ifaces()` can report the same address more than once, and configured lists may overlap
    // the enumerated ones. Binding a duplicate is not an error — with `:0` it silently doubles
    // the sockets, candidates and STUN traffic for one interface.
    if !out.iter().any(|bind| bind.addr == addr) {
        out.push(BindAddr { addr, enumerated });
    }
}

/// Link-local unicast: `169.254.0.0/16` (RFC 3927) and `fe80::/10` (RFC 4291).
fn is_link_local(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_link_local(),
        // `Ipv6Addr::is_unicast_link_local` is still unstable.
        IpAddr::V6(ip) => (ip.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// Unified inner message type for the peer connection driver
#[derive(Debug)]
pub(crate) enum PeerConnectionDriverEvent {
    /// An RTP packet to send, with header extensions to add by URI and marshalled value. Those
    /// not negotiated for the sender are left out.
    SenderRtp(RTCRtpSenderId, rtp::Packet, Vec<(Cow<'static, str>, Bytes)>),
    SenderRtcp(RTCRtpSenderId, Vec<Box<dyn rtcp::Packet>>),
    ReceiverRtcp(RTCRtpReceiverId, Vec<Box<dyn rtcp::Packet>>),
    /// Passive ICE-TCP candidates the remote has offered, to be dialed.
    ///
    /// One event for a whole description, however many candidates it carries: the remote chooses
    /// that number, and an application may apply a description from a handler, which the driver
    /// runs itself. One event each would then block on a channel only the driver can drain.
    RemoteIceTcpPassiveCandidates {
        candidates: Vec<Candidate>,
        /// The remote's ICE credentials changed, so what it offered before no longer counts.
        remote_restarted: bool,
        /// They belong to an offer without an answer yet. The answer starts a gathering, from which
        /// a new transport policy counts, so it already decides whether these are dialed. The
        /// answer to an offer of ours still belongs to the policy that the offer was made with.
        to_be_answered: bool,
    },
    /// The outcome of dialing `remote_addr`, with the stream if it connected.
    TcpDialFinished {
        remote_addr: SocketAddr,
        generation: u64,
        stream: Option<(FourTuple, Arc<dyn AsyncTcpStream>)>,
    },
    /// The outcomes of resolving the ICE servers in a gatherer's `ResolutionRequest` `id`, in
    /// request order. Resolution runs in a task of its own so a slow resolver never holds up
    /// this loop, which also carries the peer's media and keepalives.
    IceServersResolved {
        gatherer: IceServerGatherer,
        id: u64,
        resolutions: Vec<Resolution>,
    },
    /// The outcome of a stream connect the TURN relayer asked for.
    TurnTcpConnected(
        TurnStreamConnectId,
        std::result::Result<ConnectedTurnStream, TurnStreamConnectError>,
    ),
    WriteNotify,
    UpdateIceConfiguration {
        ice_servers: Vec<RTCIceServer>,
        ice_transport_policy: RTCIceTransportPolicy,
    },
    IceGathering,
    Close,
}

/// Which gatherer an [`IceServersResolved`](PeerConnectionDriverEvent::IceServersResolved) is for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum IceServerGatherer {
    Stun,
    Turn,
}

/// The driver for a peer connection
///
/// Runs the event loop following rtc's EventLoop pattern with select!
pub(crate) struct PeerConnectionDriver {
    inner: Arc<PeerConnectionRef>,
    stun_gatherer: RTCStunGatherer,
    turn_relayer: RTCTurnRelayer,
    tcp_transport: RTCTcpTransport,
    /// The remote's passive ICE-TCP addresses, retained across listener rebinds.
    tcp_passive: TcpPassiveDialer,
    mdns_socket: Option<MdnsSocket<Arc<dyn AsyncUdpSocket>>>,
    udp_sockets: HashMap<SocketAddr, Arc<dyn AsyncUdpSocket>>,
    /// Reused scratch buffer for concatenating a run of same-destination datagrams
    /// into one UDP GSO send (see [`flush_writes`](Self::flush_writes)).
    gso_scratch: Vec<u8>,
    ice_gathering_active: bool,
    stun_gathering_complete: bool,
    turn_gathering_complete: bool,
    /// Every local address the application has been shown in a local candidate, as the
    /// candidate's own address or its related address. A candidate error names its local
    /// address only if it is one of these (see [`withhold_unexposed_address`]).
    exposed_local_addrs: HashSet<SocketAddr>,
    pending_ice_configuration: Option<(Vec<RTCIceServer>, RTCIceTransportPolicy)>,
    /// Data-channel events that did not fit in their channel's queue, kept in arrival order.
    ///
    /// This is the retain half of the #858 fix. `TrySendError::Full(value)` hands the payload
    /// back; keeping it here — instead of logging and dropping it — is what makes a reliable
    /// channel actually reliable. While any entry exists the driver stops pulling reads from
    /// the core, which is what lets the backlog build in `pipeline_context.read_outs`, where
    /// the SCTP handler sees it and stops draining its reassembly queues, which shrinks
    /// `a_rwnd` and finally throttles the peer.
    ///
    /// Every variant goes in here, not just `OnMessage`: lifecycle events share the queue, so
    /// retaining uniformly is what preserves their order relative to the data around them.
    pending_data_channel_events: HashMap<RTCDataChannelId, VecDeque<DataChannelEvent>>,
    /// The addresses as the application configured them, held **unresolved** and re-resolved on
    /// every bind by [`resolve_bind_addrs`].
    ///
    /// Keeping the configured form rather than the bound one is what lets an ephemeral `:0` draw
    /// a fresh port on a rebind instead of asking for the one being replaced. Keeping it
    /// *unresolved* is what lets the rebind follow a network change (webrtc#874): a host name
    /// re-resolves, and a wildcard re-enumerates the interfaces that exist at that moment rather
    /// than the ones that existed when the connection was built.
    udp_addrs: ConfiguredAddrs,
    tcp_addrs: ConfiguredAddrs,
    /// The shared socket this connection rides on, when it is muxed. Mutually exclusive with
    /// binding `udp_addrs` per connection; see
    /// [`udp_mux`](crate::peer_connection::transport::udp_mux).
    udp_mux: Option<Arc<dyn UdpMux>>,
    /// Register a complete pinned pair at first bind so a duplicate ufrag fails
    /// `build`. When either value is generated, [`Self::sync_mux_credentials`]
    /// registers the completed pair from the local description instead. One pair covers both
    /// muxes.
    mux_pinned_credentials: Option<(String, String)>,
    /// The connection's registration in `udp_mux`, registered once at first bind. On an ICE
    /// restart the same registration gains the new ufrag via `add_ufrag` — its queue and
    /// socket view never change. Kept separately from `udp_sockets`: that map keys the conn by
    /// every advertised interface address for the write path, while the receive loop wants
    /// exactly one entry for it.
    mux_conn: Option<(UdpMuxConnHandle, Arc<dyn AsyncUdpSocket>)>,
    /// The exact credential pair registered on the mux(es) for this generation (a UDP mux and
    /// a TCP mux share the connection's one pair).
    mux_active_credentials: Option<(String, String)>,
    /// ufrags a restart rotated away from, still routable until their grace ends.
    mux_ufrag_expiry: VecDeque<(Instant, String)>,
    /// The shared ICE-TCP listener this connection rides on, when it is muxed. Mutually
    /// exclusive with binding `tcp_addrs` per connection; see
    /// [`tcp_mux`](crate::peer_connection::transport::tcp_mux). Only the passive side is
    /// muxed — active ICE-TCP connects are outbound dials and need no shared listener.
    tcp_mux: Option<Arc<dyn TcpMux>>,
    /// Poll the dispatch channel directly so its closure wakes the driver.
    tcp_mux_conn: Option<(TcpMuxConnHandle, Arc<TcpMuxedConn>)>,
    filters: IceCandidateFilters,
    /// Whether active ICE-TCP is allowed, from `with_network_types` and `with_lite`.
    active_tcp: ActiveTcp,
    /// Eligible listener addresses for the current shared TCP registration.
    tcp_mux_addrs: Vec<BindAddr>,
    mdns: MulticastDNS,
    ice_servers: Vec<RTCIceServer>,
    ice_gather_policy: RTCIceTransportPolicy,
    crypto_provider: Arc<dyn rtc::crypto::RTCCryptoProvider>,
    /// Mirrors `SettingEngine::discard_local_candidates_during_ice_restart`, because discarding the
    /// old candidates and replacing the transports they name are the same decision (webrtc#868).
    discard_local_candidates_during_ice_restart: bool,
    turn_allocation_refresh_interval_cap: Option<Duration>,
    /// The TLS configuration for `turns:` servers, from the setting engine.
    turn_tls: TurnTlsSetting,
}

impl PeerConnectionDriver {
    /// Create a new driver for the given peer connection.
    ///
    /// Records configuration only; every transport is built by
    /// [`bind_transports`](Self::bind_transports) once the event loop starts, on the runtime that
    /// will poll it. The addresses are taken as configured and are not resolved here — see
    /// [`udp_addrs`](Self::udp_addrs).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        inner: Arc<PeerConnectionRef>,
        udp_addrs: ConfiguredAddrs,
        tcp_addrs: ConfiguredAddrs,
        udp_mux: Option<Arc<dyn UdpMux>>,
        tcp_mux: Option<Arc<dyn TcpMux>>,
        mux_pinned_credentials: Option<(String, String)>,
        mdns: MulticastDNS,
        filters: IceCandidateFilters,
        active_tcp: ActiveTcp,
        ice_servers: Vec<RTCIceServer>,
        ice_gather_policy: RTCIceTransportPolicy,
        crypto_provider: Arc<dyn rtc::crypto::RTCCryptoProvider>,
        discard_local_candidates_during_ice_restart: bool,
        turn_allocation_refresh_interval_cap: Option<Duration>,
        turn_tls: TurnTlsSetting,
    ) -> Self {
        let runtime = Arc::clone(&inner.runtime);
        Self {
            inner,
            // Placeholders until `bind_transports` runs; constructing them costs no I/O.
            stun_gatherer: RTCStunGatherer::new(
                Vec::new(),
                ice_servers.clone(),
                ice_gather_policy,
                Arc::clone(&runtime),
            ),
            turn_relayer: RTCTurnRelayer::new(
                Vec::new(),
                ice_servers.clone(),
                ice_gather_policy,
                turn_allocation_refresh_interval_cap,
                runtime,
                Arc::clone(&crypto_provider),
            ),
            mdns_socket: None,
            udp_sockets: HashMap::new(),
            gso_scratch: Vec::new(),
            tcp_transport: RTCTcpTransport::default(),
            tcp_passive: TcpPassiveDialer::default(),
            ice_gathering_active: false,
            stun_gathering_complete: false,
            turn_gathering_complete: false,
            exposed_local_addrs: HashSet::new(),
            pending_ice_configuration: None,
            pending_data_channel_events: HashMap::new(),
            udp_addrs,
            tcp_addrs,
            udp_mux,
            tcp_mux,
            mux_pinned_credentials,
            mux_conn: None,
            mux_active_credentials: None,
            mux_ufrag_expiry: VecDeque::new(),
            tcp_mux_conn: None,
            tcp_mux_addrs: Vec::new(),
            filters,
            active_tcp,
            mdns,
            ice_servers,
            ice_gather_policy,
            crypto_provider,
            discard_local_candidates_during_ice_restart,
            turn_allocation_refresh_interval_cap,
            turn_tls,
        }
    }

    /// Bind listeners and sockets and rebuild the ICE gatherers.
    ///
    /// The one place sockets, listeners and gatherers come into existence — called once at the
    /// top of [`event_loop`](Self::event_loop) and again whenever an ICE restart replaces the
    /// transport (webrtc#868). Two construction paths would be two paths to keep in step, and
    /// the rebind is exactly "do startup again".
    ///
    /// Binding happens here rather than at `build()` time because a runtime's I/O resource must
    /// be created on the reactor that will poll it, and this runs inside the driver's own future.
    ///
    /// Release old listeners and UDP sockets before rebinding to reclaim fixed ports.
    /// Established TCP streams survive the rebind until ICE selects a replacement
    /// (RFC 6544 §9.2).
    ///
    /// **One address failing to bind is not a failure.** An address is skipped and logged, and
    /// only binding *nothing at all* is an error, because that is the only outcome the connection
    /// cannot continue from. A single dead address is exactly what a network handover leaves
    /// behind (webrtc#874), and taking the whole connection down for it would throw away every
    /// interface that is still there — the ones the restart exists to move onto.
    ///
    /// mDNS setup is opportunistic. Recheck the advertised address against the bound
    /// interfaces on every restart. Losing that interface must not disable IP-based ICE.
    async fn bind_transports(&mut self) -> Result<()> {
        let runtime = Arc::clone(&self.inner.runtime);

        // The gathering that a rebind precedes is the one a new configuration counts from. The
        // gatherers are rebuilt from these fields, and nothing may be dialed under the old policy.
        if let Some((ice_servers, ice_transport_policy)) = self.pending_ice_configuration.take() {
            self.ice_servers = ice_servers;
            self.ice_gather_policy = ice_transport_policy;
        }

        // ── UDP: muxed shared socket, or per-connection binds ──
        if let Some(mux) = self.udp_mux.clone() {
            self.bind_muxed_udp(&mux)?;
        } else {
            // Release TURN allocations while the old UDP sockets still exist. Rebinding drops
            // them below, and a Refresh(0) sent from a new socket would not match the
            // allocation's 5-tuple, leaving it on the server until it expires. The initial
            // bind has no previous generation to release.
            if self.turn_relayer.has_clients() {
                self.turn_relayer.close(self.inner.runtime.now())?;
                let _ = self.poll_writes().await?;
            }
            // The relayer is replaced below; hand back its TCP connections first, or nothing
            // ever closes them.
            self.release_turn_streams().await;

            // Drop before binding — a configured fixed port cannot be reclaimed while its
            // previous socket still holds it.
            self.udp_sockets.clear();
            self.mdns_socket = None;

            // Resolve here, not at construction: this runs again on every ICE-restart rebind,
            // which is what makes the rebind follow a network change (webrtc#874).
            for bind in resolve_bind_addrs(&self.udp_addrs, &self.filters)? {
                let socket = match std::net::UdpSocket::bind(bind.addr) {
                    Ok(socket) => socket,
                    Err(err) => {
                        if bind.enumerated {
                            warn!("Skipping UDP bind on local address {}: {err}", bind.addr);
                        } else {
                            error!("Failed to bind UDP on address {}: {err}", bind.addr);
                        }
                        continue;
                    }
                };
                socket.set_nonblocking(true)?;
                let local_addr = socket.local_addr()?;
                self.udp_sockets
                    .insert(local_addr, runtime.wrap_udp_socket(socket)?);
            }
        }

        // ── TCP: muxed shared listener, or per-connection binds ──
        self.tcp_transport.begin_rebind();
        self.tcp_passive.forget_dials();
        if let Some(mux) = self.tcp_mux.clone() {
            self.bind_muxed_tcp(&mux)?;
        } else {
            self.bind_tcp_listeners(&runtime)?;
        }

        self.ensure_transport()?;

        // A rebind runs on the gathering that follows `set_local_description`, whose
        // description already carries the current (post-rotation) credentials. At the first
        // bind there is no local description yet, so this is a no-op there.
        self.sync_mux_credentials().await?;

        // The mDNS socket is per-connection multicast state that must follow the interface
        // change a rebind exists to serve (webrtc#874), muxed or not, and is opportunistic
        // (webrtc#989). Bound after `udp_sockets`, whose interface addresses pick the interface
        // it answers on.
        self.bind_mdns_socket(&runtime);
        self.redial_tcp_passive();

        // A UDP-muxed connection gathers host candidates only (see bind_muxed_udp); TCP muxing
        // alone does not constrain UDP gathering.
        let ice_servers = if self.udp_mux.is_some() {
            Vec::new()
        } else {
            self.ice_servers.clone()
        };
        self.rebuild_gatherers(ice_servers);

        Ok(())
    }

    /// The complete ICE credential pair pinned on the setting engine, if both halves are set.
    /// Only a complete pair is known before any SDP exists; a half-pinned pair is completed by
    /// the agent and registered from the local description like generated credentials.
    fn pinned_mux_credentials(&self) -> Option<(String, String)> {
        self.mux_pinned_credentials
            .clone()
            .filter(|(ufrag, pwd)| !ufrag.is_empty() && !pwd.is_empty())
    }

    /// The TCP half of [`bind_transports`](Self::bind_transports) for a muxed connection:
    /// register with the shared listener instead of binding per-connection ones.
    ///
    /// Registration happens once; a rebind keeps it, and the ICE restart that caused the
    /// rebind rotates its ufrag through [`sync_mux_credentials`](Self::sync_mux_credentials).
    /// No listener exists per connection: the mux owns it.
    fn bind_muxed_tcp(&mut self, mux: &Arc<dyn TcpMux>) -> Result<()> {
        self.tcp_mux_addrs = expand_bind_addrs(&[mux.local_addr()?], &self.filters);
        if self.tcp_mux_addrs.is_empty() {
            if let Some((handle, _)) = self.tcp_mux_conn.take() {
                mux.remove_conn(handle);
            }
            return Ok(());
        }
        if self.tcp_mux_conn.is_some() {
            return Ok(());
        }
        let (handle, conn) = mux.register_conn()?;
        // Credentials pinned on the setting engine are known before any SDP exists, so they
        // are registered eagerly — mirroring the UDP side, a duplicate pinned ufrag fails
        // `build()` here. Generated ones arrive via `sync_mux_credentials` at the first
        // gathering phase.
        if let Some((ufrag, pwd)) = self.pinned_mux_credentials() {
            if let Err(err) = mux.add_ufrag(handle, &ufrag) {
                // `Drop` keys off `tcp_mux_conn`, which is only set below.
                mux.remove_conn(handle);
                return Err(err.into());
            }
            self.mux_active_credentials = Some((ufrag, pwd));
        }
        self.tcp_mux_conn = Some((handle, Arc::new(conn)));
        Ok(())
    }

    fn detach_tcp_mux(&mut self) -> Result<()> {
        if let (Some(mux), Some((handle, _))) = (self.tcp_mux.take(), self.tcp_mux_conn.take()) {
            mux.remove_conn(handle);
        }
        self.tcp_mux_addrs.clear();
        self.ensure_transport()
    }

    fn ensure_transport(&self) -> Result<()> {
        if self.udp_sockets.is_empty()
            && self.tcp_transport.is_empty()
            && self.tcp_mux_conn.is_none()
        {
            return Err(Error::Other(
                "no udp_sockets or tcp_listeners available".into(),
            ));
        }
        Ok(())
    }

    /// The UDP half of [`bind_transports`](Self::bind_transports) for a muxed connection:
    /// register with the shared socket instead of binding a per-connection one.
    ///
    /// No UDP socket is created or destroyed here. The mux's socket predates the connection
    /// and survives it; registration happens once and the conn is re-used on rebinds — an ICE
    /// restart adds the freshly rotated ufrag to the existing registration (`add_ufrag`) and
    /// keeps the previous one for a grace period — while the interface expansion below is
    /// redone, so a network handover still refreshes the advertised candidates (webrtc#874)
    /// even though the socket itself is shared and constant.
    ///
    /// `udp_sockets` maps **every advertised interface address** to the one conn. The write
    /// path resolves a packet's `local_addr` (the pair's local candidate) through that map, so
    /// each interface address must name the conn; the receive loop instead holds a single
    /// entry for it ([`mux_conn`](Self::mux_conn)) and attributes inbound packets to an
    /// interface via `RecvMeta::dst_ip`.
    ///
    /// Gathering is host-only: srflx and relayed gathering would send STUN/TURN traffic to
    /// server addresses shared with every other connection on the mux, whose responses the
    /// mux cannot tell apart. Configured `ice_servers` are therefore not handed to the
    /// gatherers (with a warning), matching the restriction Pion documents for `ICEUDPMux`,
    /// and an ICE transport policy of `Relay` is rejected — it would gather nothing at all.
    fn bind_muxed_udp(&mut self, mux: &Arc<dyn UdpMux>) -> Result<()> {
        // Relay-only ICE has nothing to gather on a mux: srflx/relay are dropped (host-only),
        // and Relay policy skips host candidates, so the connection would gather zero
        // candidates. Fail loudly instead of returning a connection that can never connect.
        if self.ice_gather_policy == RTCIceTransportPolicy::Relay {
            return Err(Error::Other(
                "a UDP mux gathers host candidates only and cannot satisfy an ICE transport \
                 policy of Relay; use All/Unspecified, or terminate TURN on the peer side"
                    .to_owned(),
            ));
        }

        let mux_addr = mux.local_addr()?;

        // A wildcard listen means "every interface of that family": expand it into one
        // candidate address per usable interface, exactly as a per-connection wildcard bind
        // would be — except that the single socket stays single, and the expansion only names
        // the addresses its datagrams can arrive on.
        let binds = expand_bind_addrs(&[mux_addr], &self.filters);
        if binds.is_empty() {
            self.udp_sockets.clear();
            if let Some((handle, _)) = self.mux_conn.take() {
                mux.remove_conn(handle);
            }
            return Ok(());
        }

        // The unmuxed fallback keeps the wildcard so a relay can still carry the connection.
        // A muxed connection gathers host candidates only, so a lone `0.0.0.0:port` candidate
        // leaves it with nothing a peer can reach.
        if binds.iter().all(|bind| bind.addr.ip().is_unspecified()) {
            let message = format!(
                "UDP mux on {mux_addr} has no usable interface to advertise; a muxed \
                 connection gathers host candidates only"
            );
            if self.mux_conn.is_none() {
                return Err(Error::Other(message));
            }
            warn!("{message}");
        }

        let is_first_bind = self.mux_conn.is_none();

        // Registered only after everything above can no longer fail: `Drop` deregisters only
        // when `mux_conn` is set, so an error between registering and setting it would leave
        // the conn owned by nobody.
        let conn = match &self.mux_conn {
            // A rebind (ICE restart) re-uses the existing registration.
            Some((_, conn)) => conn.clone(),
            None => {
                let (handle, conn) = mux.register_conn()?;
                // Credentials pinned on the setting engine are known before any SDP exists, so
                // they are registered eagerly: a duplicate pinned ufrag then fails `build()`
                // the way a failed bind does. Agent-generated credentials are only visible in
                // the local description; `sync_mux_credentials` picks them up at the first
                // gathering phase, before any inbound check can name the connection.
                if let Some((ufrag, pwd)) = self.pinned_mux_credentials() {
                    if let Err(err) = mux.add_ufrag(handle, &ufrag, &pwd) {
                        // Do not leave the registration behind on failure: `Drop` keys off
                        // `mux_conn`, which is only set below.
                        mux.remove_conn(handle);
                        return Err(err.into());
                    }
                    self.mux_active_credentials = Some((ufrag, pwd));
                }
                self.mux_conn = Some((handle, conn.clone()));
                conn
            }
        };

        if !self.ice_servers.is_empty() {
            // First bind is a configuration problem, say it loudly; a rebind is routine.
            let message = format!(
                "A muxed connection gathers host candidates only; ignoring {} configured ICE server(s)",
                self.ice_servers.len()
            );
            if is_first_bind {
                warn!("{message}");
            } else {
                debug!("{message}");
            }
        }

        self.udp_sockets.clear();
        for bind in &binds {
            self.udp_sockets.insert(bind.addr, conn.clone());
        }

        Ok(())
    }

    /// Register the connection's current ICE credentials with its mux(es), reading them from
    /// the local description.
    ///
    /// The agent's generated ufrag/pwd are only observable in the SDP the connection produces,
    /// so the first registration happens at the first gathering phase (every
    /// `set_local_description` kicks one off), and an ICE restart — applied by
    /// `set_local_description` before gathering resumes — re-registers under the rotated pair.
    /// The previous ufrag stays routable for the muxes' grace period, so checks from a peer
    /// that has not yet applied the new SDP still arrive. A no-op when the credentials are
    /// unchanged, or when no local description exists yet (a connection's first bind).
    async fn sync_mux_credentials(&mut self) -> Result<()> {
        let udp = match (&self.udp_mux, &self.mux_conn) {
            (Some(mux), Some((handle, _))) => Some((Arc::clone(mux), *handle)),
            _ => None,
        };
        // Gathering may win the select against a closed dispatch channel.
        if self
            .tcp_mux_conn
            .as_ref()
            .is_some_and(|(_, conn)| conn.is_closed())
        {
            self.detach_tcp_mux()?;
        }
        let tcp = match (&self.tcp_mux, &self.tcp_mux_conn) {
            (Some(mux), Some((handle, _))) => Some((Arc::clone(mux), *handle)),
            _ => None,
        };
        if udp.is_none() && tcp.is_none() {
            return Ok(());
        }
        let credentials = {
            let core = self.inner.core.lock().await;
            core.local_description().as_ref().and_then(ice_credentials)
        };
        let Some((ufrag, pwd)) = credentials else {
            return Ok(());
        };
        if let Some((active_ufrag, active_pwd)) = &self.mux_active_credentials {
            if active_ufrag == &ufrag && active_pwd == &pwd {
                return Ok(());
            }
            // Never retain an old verification key for a new password, or
            // install a partial rotation if the core's restart policy changes.
            if active_ufrag == &ufrag || active_pwd == &pwd {
                return Err(Error::Other(
                    "incomplete ICE credential rotation on the mux".into(),
                ));
            }
        }
        // The UDP mux verifies checks against the password; the TCP mux dispatches on the
        // ufrag alone (the agent verifies integrity after the handover).
        if let Some((mux, handle)) = &udp {
            mux.add_ufrag(*handle, &ufrag, &pwd)?;
        }
        if let Some((mux, handle)) = &tcp
            && let Err(err) = mux.add_ufrag(*handle, &ufrag)
        {
            if err.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(err.into());
            }
            self.detach_tcp_mux()?;
        }
        if let Some((old, _)) = self.mux_active_credentials.replace((ufrag, pwd)) {
            // Custom muxes may choose a different grace period on each restart; the old ufrag
            // leaves both muxes together, so keep it for the longer of the two.
            let grace = [
                udp.as_ref().map(|(mux, _)| mux.ufrag_grace()),
                tcp.as_ref().map(|(mux, _)| mux.ufrag_grace()),
            ]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or_default();
            let deadline = self.inner.runtime.now() + grace;
            let index = self
                .mux_ufrag_expiry
                .partition_point(|(at, _)| *at <= deadline);
            self.mux_ufrag_expiry.insert(index, (deadline, old));
        }
        Ok(())
    }

    /// Bind the configured ICE-TCP listeners into `tcp_transport`.
    ///
    /// Used by [`bind_transports`](Self::bind_transports) for a connection without a TCP mux,
    /// whether or not its UDP is muxed. One address failing is skipped and logged (loudly
    /// for a configured address) exactly as for UDP.
    fn bind_tcp_listeners(&mut self, runtime: &Arc<dyn Runtime>) -> Result<()> {
        let mut tcp_listeners = HashMap::new();
        for bind in resolve_bind_addrs(&self.tcp_addrs, &self.filters)? {
            let listener = match std::net::TcpListener::bind(bind.addr) {
                Ok(listener) => listener,
                Err(err) => {
                    if bind.enumerated {
                        warn!("Skipping TCP bind on local address {}: {err}", bind.addr);
                    } else {
                        error!("Failed to bind TCP on address {}: {err}", bind.addr);
                    }
                    continue;
                }
            };
            listener.set_nonblocking(true)?;
            let local_addr = listener.local_addr()?;
            tcp_listeners.insert(local_addr, runtime.wrap_tcp_listener(listener)?);
        }
        self.tcp_transport.install_listeners(tcp_listeners);
        Ok(())
    }

    /// (Re)open the mDNS socket for the interfaces now in `udp_sockets`.
    ///
    /// Opportunistic, as in `rtc-ice` (webrtc#989): the previous generation's socket is dropped
    /// first, and failing to open a new one leaves the connection without mDNS rather than
    /// failing the bind. In `QueryAndGather` mode the configured local IPv4 address is tried
    /// first, and only a socket on that interface may send answers (RFC 6762 §14); queries can
    /// fall back to the default interface and then the other bound IPv4 addresses.
    fn bind_mdns_socket(&mut self, runtime: &Arc<dyn Runtime>) {
        self.mdns_socket = None;
        if self.mdns.mode == MulticastDnsMode::Disabled {
            return;
        }
        // Sorted so the fallback order does not depend on `HashMap` iteration order.
        // `bind_mdns_socket_with` drops unusable and repeated addresses.
        let mut fallback_ipv4s: Vec<Ipv4Addr> = self
            .udp_sockets
            .keys()
            .filter_map(|addr| match addr.ip() {
                IpAddr::V4(ip) => Some(ip),
                IpAddr::V6(_) => None,
            })
            .collect();
        fallback_ipv4s.sort_unstable();
        self.mdns_socket = bind_mdns_socket_with(&self.mdns, &fallback_ipv4s, |iface| {
            runtime.wrap_udp_socket(open_mdns_socket(iface)?)
        });
    }

    /// Retry outstanding dials after replacing listeners. Existing streams
    /// suppress duplicate connects to the same peer address.
    fn redial_tcp_passive(&mut self) {
        for addr in self.tcp_passive.known() {
            self.dial_tcp_passive(addr);
        }
    }

    /// Rebuild the gatherers over the current UDP sockets.
    ///
    /// Rebuilt, not updated: a gatherer's STUN clients and TURN allocations are keyed by
    /// 5-tuples that no longer exist, so there is nothing in the old ones worth carrying over.
    /// `ice_servers` is the caller's choice rather than the field so the muxed path can force
    /// host-only gathering — see [`bind_muxed_udp`](Self::bind_muxed_udp).
    fn rebuild_gatherers(&mut self, ice_servers: Vec<RTCIceServer>) {
        let runtime = Arc::clone(&self.inner.runtime);
        let local_addrs: Vec<SocketAddr> = self.udp_sockets.keys().copied().collect();
        self.stun_gatherer = RTCStunGatherer::new(
            local_addrs.clone(),
            ice_servers.clone(),
            self.ice_gather_policy,
            Arc::clone(&runtime),
        );
        let turn_relayer = RTCTurnRelayer::new(
            local_addrs,
            ice_servers,
            self.ice_gather_policy,
            self.turn_allocation_refresh_interval_cap,
            runtime,
            Arc::clone(&self.crypto_provider),
        );
        let turn_relayer = turn_relayer.with_turn_tls(self.turn_tls.clone());
        self.turn_relayer = turn_relayer;
    }

    /// Mark the connection closing and wake any sender parked in send back-pressure.
    ///
    /// Called once the driver's [`event_loop`](Self::event_loop) has returned for ANY reason
    /// — a clean `close()`/`Drop` (where `closing` is already set) OR an abnormal error exit
    /// (a fatal SCTP/DTLS error on a timer tick, all UDP sockets gone, …), where nothing has
    /// set `closing`. Once the driver stops it no longer drains `outstanding_bytes` nor wakes
    /// `data_channel_backpressure`, so without this a blocking `send()` parked at the
    /// send-buffer limit would re-park forever. Setting `closing` makes the parked
    /// [`writable`](crate::data_channel::DataChannel::writable) loop return `ErrDataChannelClosed`
    /// on its next re-check; the wake makes that immediate. Idempotent on the clean path.
    pub(crate) fn signal_stopped(&self) {
        self.inner.closing.store(true, Ordering::Release);
        self.inner.data_channel_backpressure.notify_waiters();
    }

    /// The socket entries the receive loop polls, in both event-loop construction sites.
    ///
    /// The third element marks a **muxed** conn: its inbound packets are attributed to an
    /// interface address by the datagram's `dst_ip` (packet info), not by the entry's key —
    /// the key is the mux's wildcard listen, which matches no host candidate and would make
    /// every inbound check unroutable to a pair (`find_local_candidate` compares the full
    /// socket address). Non-muxed sockets are bound per address already and ignore `dst_ip`.
    fn udp_socket_entries(&self) -> Vec<(SocketAddr, Arc<dyn AsyncUdpSocket>, bool)> {
        let mut entries: Vec<(SocketAddr, Arc<dyn AsyncUdpSocket>, bool)> =
            match (&self.udp_mux, &self.mux_conn) {
                (Some(mux), Some((_, conn))) => match mux.local_addr() {
                    Ok(local_addr) => vec![(local_addr, conn.clone(), true)],
                    Err(_) => vec![],
                },
                _ => self
                    .udp_sockets
                    .iter()
                    .map(|(addr, sock)| (*addr, sock.clone(), false))
                    .collect(),
            };
        entries.extend(self.mdns_socket.iter().filter_map(|binding| {
            let socket = &binding.socket;
            socket
                .local_addr()
                .ok()
                .map(|local_addr| (local_addr, socket.clone(), false))
        }));
        entries
    }

    /// Run the driver event loop
    ///
    /// This follows rtc Event Loop pattern exactly with select!
    pub(crate) async fn event_loop(
        &mut self,
        mut driver_event_rx: Receiver<PeerConnectionDriverEvent>,
        init_tx: Sender<Result<()>>,
    ) -> Result<()> {
        // Build the transports before reporting init, so `build()` sees a bind or wrap failure
        // as an error instead of returning a healthy-looking connection in front of a dead
        // driver. Capacity-1 channel, sent exactly once → `try_send` never fails as Full.
        if let Err(err) = self.bind_transports().await {
            let _ = init_tx.try_send(Err(Error::Other(err.to_string())));
            return Err(err);
        }
        let _ = init_tx.try_send(Ok(()));

        // Collect socket info into a vec for indexed access
        let mut udp_socket_list = self.udp_socket_entries();

        // Pre-allocate buffers once - one per socket, these will be reused forever.
        // Sized for the socket's GRO coalescing capacity so a single `poll_recv` can
        // hold up to `max_gro_segments()` datagrams without truncation.
        let mut udp_socket_buffers: Vec<Vec<u8>> = udp_socket_list
            .iter()
            .map(|(_, socket, _)| vec![0u8; gro_recv_buf_len(socket.max_gro_segments())])
            .collect();

        // Helper function to create a recv future for a specific socket. Polls
        // `poll_recv` directly rather than boxing a future per receive; one message may
        // hold several GRO-coalesced datagrams, and `stride` carries the per-datagram
        // size for de-segmentation by the caller.
        //
        // TODO(perf): `poll_recv` accepts up to `BATCH_SIZE` messages per syscall
        // (`recvmmsg` on Linux), but this asks for one. Widening it to a slab of
        // `BATCH_SIZE` buffers would collapse the burst-drain loop below into a single
        // syscall; the buffer bookkeeping is the only reason it is staged separately.
        let create_udp_recv_future = |idx: usize,
                                      local_addr: SocketAddr,
                                      socket: Arc<dyn AsyncUdpSocket>,
                                      mut buf: Vec<u8>| async move {
            let mut meta = [RecvMeta::default(); 1];
            let recv = futures::future::poll_fn(|cx| {
                let mut bufs = [IoSliceMut::new(&mut buf)];
                socket.poll_recv(cx, &mut bufs, &mut meta)
            })
            .await;
            match recv {
                Ok(_) => SocketRecvResult::Packet {
                    n: meta[0].len,
                    stride: meta[0].stride,
                    local_addr,
                    peer_addr: meta[0].addr,
                    dst_ip: meta[0].dst_ip,
                    idx,
                    buf,
                },
                Err(err) => SocketRecvResult::Error {
                    err,
                    local_addr,
                    idx,
                    buf,
                },
            }
        };

        // Create initial set of futures in FuturesUnordered
        let mut udp_recv_futures: FuturesUnordered<_> = udp_socket_list
            .iter()
            .enumerate()
            .map(|(idx, (local_addr, socket, _))| {
                let buf = std::mem::take(&mut udp_socket_buffers[idx]);
                create_udp_recv_future(idx, *local_addr, socket.clone(), buf).boxed()
            })
            .collect();
        let mut active_socket_count = udp_socket_list.len();
        // When an already-expired deadline was last handled, so the loop can decline to do it
        // again within the same millisecond. `None` once a deadline lands in the future, so a
        // connection behaving normally never carries state from an earlier stall.
        let mut last_immediate_timeout: Option<Instant> = None;

        // Batch-drain: after one datagram wakes the select, non-blockingly drain a
        // bounded burst of additional ready datagrams from the same socket and feed
        // them all to handle_read before the next flush. Paired with the SCTP
        // handler's deferred flush, a burst of DATA coalesces into a single SACK and
        // amortizes the per-iteration cost (poll_writes/events/reads core locks,
        // timeout recompute, select setup).
        const MAX_UDP_RECV_BURST: usize = 64;
        const MAX_DRIVER_EVENT_BURST: usize = 64;
        // The burst buffer is shared across sockets, so size it for the largest GRO
        // capacity among them (falls back to the plain size when none support GRO).
        let burst_buf_len = udp_socket_list
            .iter()
            .map(|(_, socket, _)| gro_recv_buf_len(socket.max_gro_segments()))
            .max()
            .unwrap_or(UDP_RECV_BUF_LEN);
        let mut burst_buf = vec![0u8; burst_buf_len];

        loop {
            // Shutdown safety-net. `close()`/`Drop` set this flag and best-effort
            // wake the driver with a `Close` event. If that wake was dropped (a
            // momentarily full channel), this check still guarantees the loop —
            // and thus a dedicated reactor thread — terminates instead of leaking.
            if self.inner.closing.load(Ordering::Acquire) {
                self.release_turn_allocations().await;
                return Ok(());
            }

            self.process_pending().await?;

            // Wake senders blocked in `DataChannel::writable()`: the poll_* passes above
            // applied any SCTP buffer releases (acked/abandoned bytes) to the per-channel
            // `outstanding_bytes` counters, so a blocked `send()` can re-check and proceed.
            // Skipped entirely on the default unbounded path — `writable()` never parks when
            // the limit is `usize::MAX`, so there can be no waiter, and this keeps the
            // (throughput-sensitive) hot loop free of the per-iteration `Notify` lock.
            if self.inner.data_channel_send_buffer_limit != usize::MAX {
                self.inner.data_channel_backpressure.notify_waiters();
            }

            // 4.a poll next timeout
            let timeout = self.poll_timeout().await;
            // The runtime's clock, not the wall clock: this instant is what reaches
            // `core.handle_timeout(now)`, so under a `MockRuntime` it is the virtual one.
            let now = self.inner.runtime.now();
            let delay_from_now = timeout.saturating_duration_since(now);

            // 4.b handle immediate timeout
            // Rate-limited, not unconditional. Handling an expired deadline and looping
            // straight back is the right fast path, but it is also the only way this loop can
            // fail to reach `select!` — where sockets, driver events and `Close` are read.
            let delay_from_now = if delay_from_now.is_zero() {
                let too_soon = last_immediate_timeout
                    .map(|last| now.saturating_duration_since(last))
                    .filter(|elapsed| *elapsed < MIN_IMMEDIATE_TIMEOUT_INTERVAL);

                match too_soon {
                    // Less than a millisecond since the last one: no protocol timer can have
                    // become due, so wait out the remainder in `select!` rather than spin.
                    // The timeout is handled on the next pass, with a clock that has moved.
                    Some(elapsed) => {
                        last_immediate_timeout = None;
                        MIN_IMMEDIATE_TIMEOUT_INTERVAL - elapsed
                    }
                    // First expired deadline, or a millisecond has passed: handle it now.
                    None => {
                        last_immediate_timeout = Some(now);
                        self.handle_timeout(now).await?;
                        continue;
                    }
                }
            } else {
                last_immediate_timeout = None;
                delay_from_now
            };

            // Wake as soon as a blocked consumer frees a slot. `Notify` stores no permit, so
            // a naive "check, then wait" drops any wake published in between and the loop
            // sleeps on a condition that already changed — which is why this needs the
            // register-then-recheck order: subscribe first, then retry delivery. A wake
            // published before the retry is caught by the retry; one published after it is
            // caught by the listener. Neither can be lost, so no timer backstop is needed.
            //
            // Registering allocates, so it happens only when something is actually retained
            // — the healthy path pays one `is_empty` check. Deliberately an async block
            // rather than an `OptionFuture`: the latter's `None` reports `Ready` immediately,
            // which would fire this arm every iteration and spin the loop.
            let consumed_listener = (!self.pending_data_channel_events.is_empty())
                .then(|| self.inner.data_channel_consumed.listen());
            let delivery_blocked = match consumed_listener {
                Some(listener) => self
                    .flush_pending_data_channel_events()
                    .await
                    .then_some(listener),
                None => None,
            };
            let consumed = async move {
                match delivery_blocked {
                    Some(listener) => listener.await,
                    None => futures::future::pending::<()>().await,
                }
            };
            futures::pin_mut!(consumed);

            let timer = self.inner.runtime.sleep(delay_from_now);
            futures::pin_mut!(timer);

            let udp_recv_future: OptionFuture<_> = if !udp_recv_futures.is_empty() {
                Some(udp_recv_futures.next())
            } else {
                None
            }
            .into();
            futures::pin_mut!(udp_recv_future);

            let tcp_accept_future: OptionFuture<_> =
                if !self.tcp_transport.accept_futures.is_empty() {
                    Some(self.tcp_transport.accept_futures.next())
                } else {
                    None
                }
                .into();
            futures::pin_mut!(tcp_accept_future);

            let tcp_read_future: OptionFuture<_> = if !self.tcp_transport.read_futures.is_empty() {
                Some(self.tcp_transport.read_futures.next())
            } else {
                None
            }
            .into();
            futures::pin_mut!(tcp_read_future);

            let dispatched: OptionFuture<_> = self
                .tcp_mux_conn
                .as_ref()
                .map(|(_, conn)| {
                    let conn = Arc::clone(conn);
                    async move { conn.recv().await }.fuse()
                })
                .into();
            futures::pin_mut!(dispatched);

            // Runtime-agnostic select!
            futures::select! {
                // A blocked consumer freed a slot: hand over what was retained, now.
                _ = consumed.fuse() => {}

                // Timer expired
                _ = timer.fuse() => {
                    self.handle_timeout(self.inner.runtime.now()).await?;
                }

                // Driver events (RTP, RTCP, or ICE candidate)
                evt = driver_event_rx.recv().fuse() => {
                    let mut next = evt;
                    let mut burst = 0;
                    while let Some(evt) = next.take() {
                        let is_media = matches!(
                            evt,
                            PeerConnectionDriverEvent::SenderRtp(..)
                                | PeerConnectionDriverEvent::SenderRtcp(..)
                                | PeerConnectionDriverEvent::ReceiverRtcp(..)
                        );

                        // Rebind before the gathering it must precede. `IceGathering` is the
                        // message that starts a generation gathering, so an ICE restart that
                        // replaces the sockets has to swap them here — gathering over the old
                        // ones would produce candidates for addresses about to disappear.
                        if matches!(evt, PeerConnectionDriverEvent::IceGathering)
                            && self.inner.ice_restart_rebind_pending.swap(false, Ordering::AcqRel)
                        {
                            // The driver's map is not the only owner. This loop keeps a clone
                            // per socket in `udp_socket_list`, and every in-flight recv future
                            // owns another. Drop them *before* rebinding: `bind_transports`
                            // clears the map, but these clones would keep the old sockets open,
                            // and a configured fixed port cannot be reclaimed while its previous
                            // socket still holds it — the bind fails with `EADDRINUSE` and takes
                            // the connection down with it.
                            udp_recv_futures.clear();
                            udp_socket_list.clear();
                            udp_socket_buffers.clear();

                            match self.bind_transports().await {
                                Ok(()) => {
                                    debug!(
                                        "ICE restart rebound transports; local addrs now {:?}",
                                        self.udp_sockets.keys().collect::<Vec<_>>()
                                    );
                                    // Rebuild everything keyed by socket index. The futures being
                                    // dropped here own the old buffers and were polling sockets
                                    // that no longer exist. (A muxed conn does persist across the
                                    // rebind — the entries point at it again immediately.)
                                    udp_socket_list = self.udp_socket_entries();
                                    udp_socket_buffers = udp_socket_list
                                        .iter()
                                        .map(|(_, socket, _)| {
                                            vec![0u8; gro_recv_buf_len(socket.max_gro_segments())]
                                        })
                                        .collect();
                                    udp_recv_futures = udp_socket_list
                                        .iter()
                                        .enumerate()
                                        .map(|(idx, (local_addr, socket, _))| {
                                            let buf = std::mem::take(&mut udp_socket_buffers[idx]);
                                            create_udp_recv_future(idx, *local_addr, socket.clone(), buf).boxed()
                                        })
                                        .collect();
                                    active_socket_count = udp_socket_list.len();
                                }
                                Err(err) => {
                                    // `bind_transports` drops before it binds, so there is
                                    // nothing to fall back to — the connection has no transport
                                    // and the loop cannot usefully continue.
                                    error!("Failed to rebind transports for ICE restart: {err}");
                                    return Err(err);
                                }
                            }
                        }

                        // Every gathering follows `set_local_description`, whose description
                        // carries the connection's current ICE credentials: a muxed
                        // connection (re)registers under them — the first gather performs the
                        // first registration, a restarted one the rotation. A no-op for
                        // unchanged credentials and right after a rebind (which synced).
                        if matches!(evt, PeerConnectionDriverEvent::IceGathering)
                            && (self.udp_mux.is_some() || self.tcp_mux.is_some())
                            && let Err(err) = self.sync_mux_credentials().await
                        {
                            error!("Failed to sync muxed ICE credentials: {err}");
                            return Err(err);
                        }

                        let is_closed = self.handle_driver_event(evt).await;
                        if is_closed {
                            trace!("Driver event channel closed, exiting event loop");
                            return Ok(());
                        }

                        // Take the media queued behind this event too, so one pass sends it
                        // together. Any other event may need the pass before the next one.
                        burst += 1;
                        if is_media && burst < MAX_DRIVER_EVENT_BURST {
                            next = driver_event_rx.try_recv().ok();
                        }
                    }
                }

                // Incoming network packet from any udp socket
                udp_recv_result = udp_recv_future => {
                    if let Some(res) = udp_recv_result {
                        match res {
                            Some(SocketRecvResult::Packet { n, stride, local_addr, peer_addr, dst_ip, idx, buf }) => {
                                trace!("Received {} bytes from {} to {}", n, peer_addr, local_addr);

                                // A muxed conn attributes the packet to an interface by the
                                // datagram's destination IP; everything else answers from the
                                // socket's own bound address.
                                let local_addr = match (udp_socket_list[idx].2, dst_ip) {
                                    (true, Some(ip)) => SocketAddr::new(ip, local_addr.port()),
                                    _ => local_addr,
                                };

                                // A single recv may return several GRO-coalesced
                                // datagrams; split `buf[..n]` back into individual
                                // datagrams by `stride` and deliver each.
                                self.deliver_udp_batch(&buf, n, stride, local_addr, peer_addr, udp_socket_list[idx].2).await;

                                // Immediately create a new future for this socket and reuse the buffer
                                let (socket_local_addr, socket, attributed) = &udp_socket_list[idx];
                                let socket_local_addr = *socket_local_addr;
                                let attributed = *attributed;
                                let socket = socket.clone();
                                udp_recv_futures.push(
                                    create_udp_recv_future(idx, socket_local_addr, socket.clone(), buf).boxed()
                                );

                                // Batch-drain: drain a bounded burst of additional
                                // ready datagrams from this socket without blocking.
                                //
                                // Probes via `poll_once` on the poll-based primitive, so a
                                // "nothing ready" answer — the common case that ends every
                                // burst — costs no allocation. A boxed-future probe would
                                // allocate per attempt just to discard it.
                                //
                                // TODO(perf): each probe is one syscall for one message.
                                // On `recvmmsg` platforms a slab of `BATCH_SIZE` buffers
                                // would drain the same burst in a single call.
                                let mut burst = 0;
                                let mut burst_meta = [RecvMeta::default(); 1];
                                while burst < MAX_UDP_RECV_BURST {
                                    let probe = crate::runtime::poll_once(|cx| {
                                        let mut bufs = [IoSliceMut::new(&mut burst_buf)];
                                        socket.poll_recv(cx, &mut bufs, &mut burst_meta)
                                    });
                                    match probe {
                                        Some(Ok(_)) => {
                                            let m = burst_meta[0];
                                            let burst_local_addr = match (attributed, m.dst_ip) {
                                                (true, Some(ip)) => {
                                                    SocketAddr::new(ip, socket_local_addr.port())
                                                }
                                                _ => socket_local_addr,
                                            };
                                            self.deliver_udp_batch(&burst_buf, m.len, m.stride, burst_local_addr, m.addr, attributed).await;
                                            burst += 1;
                                        }
                                        _ => break, // would-block (pending) or error
                                    }
                                }
                            }
                            Some(SocketRecvResult::Error { err, local_addr, idx, buf }) => {
                                if is_retryable_socket_recv_error(&err) {
                                    trace!("Transient socket recv error on {}: {}", local_addr, err);

                                    let (socket_local_addr, socket, _) = &udp_socket_list[idx];
                                    udp_recv_futures.push(
                                        create_udp_recv_future(idx, *socket_local_addr, socket.clone(), buf).boxed()
                                    );
                                    continue;
                                }

                                // A muxed conn's receive only fails closed: the mux is gone or
                                // the connection was deregistered, and there is no per-connection
                                // socket to fall back to.
                                if self.udp_mux.is_some() {
                                    return Err(err.into());
                                }

                                error!("Socket recv error on {}: {}", local_addr, err);
                                self.udp_sockets.remove(&local_addr);
                                active_socket_count -= 1;

                                if active_socket_count == 0
                                    && self.tcp_transport.is_empty()
                                    && self.tcp_mux_conn.is_none()
                                {
                                    return Err(err.into());
                                }
                            }
                            None => {
                                // All socket futures completed (should never happen in normal operation)
                                if self.tcp_transport.is_empty() && self.tcp_mux_conn.is_none() {
                                    return Err(Error::Other("all socket futures completed".to_owned()));
                                }
                            }
                        }
                    }
                }

                result = dispatched => {
                    match result {
                        Some(Some(stream)) => match (stream.local_addr(), stream.peer_addr()) {
                            (Ok(local_addr), Ok(_)) if !self.filters.is_empty()
                                && !self.tcp_mux_addrs.iter().any(|bind| bind.addr == local_addr) => {
                                    trace!("Ignoring TCP mux stream on filtered address {local_addr}");
                                }
                            (Ok(local_addr), Ok(peer_addr)) => self.tcp_transport.register_stream(
                                FourTuple::new(local_addr, peer_addr), stream,
                            ),
                            _ => warn!("TCP mux dispatched a stream with unusable addresses"),
                        },
                        Some(None) => self.detach_tcp_mux()?,
                        None => unreachable!("disabled dispatch future"),
                    }
                }

                tcp_accept_result = tcp_accept_future => {
                    if let Some(Some((local_addr, res))) = tcp_accept_result {
                        self.tcp_transport.on_accept(local_addr, res);
                    }
                }

                // Incoming TCP frame data from any tcp stream
                tcp_read_result = tcp_read_future => {
                    if let Some(Some(res) ) = tcp_read_result {
                        let packets = self.tcp_transport.on_read(self.inner.runtime.now(), res);
                        self.write_tls_outgoing().await;
                        self.ensure_transport()?;
                        for packet in packets {
                            if let Err(err) = self.handle_read(packet).await {
                                error!("handle_read error on TCP: {}", err);
                            }
                        }
                    }
                }
            }
        }
    }

    /// The source address to stamp on an outbound datagram, when one is needed.
    ///
    /// Only a muxed connection needs it: its socket is shared and may be wildcard-bound, so
    /// the pair's local candidate — not the kernel's routing table — must decide which
    /// interface address a packet leaves from, or a multi-homed peer can see our checks come
    /// from an address it never sent to. `None` everywhere else: a per-connection socket is
    /// bound to its address already, and an unspecified local candidate has nothing to pin.
    fn src_ip_for(&self, local_addr: SocketAddr) -> Option<IpAddr> {
        if self.udp_mux.is_some() && !local_addr.ip().is_unspecified() {
            Some(local_addr.ip())
        } else {
            None
        }
    }

    async fn handle_write(&mut self, msg: TaggedBytesMut) -> Result<usize> {
        if msg.transport.transport_protocol == TransportProtocol::TCP {
            let written = self.tcp_transport.write(&msg).await;
            self.write_tls_outgoing().await;
            written
        } else if msg.transport.peer_addr.port() == MDNS_PORT {
            if let Some(binding) = &self.mdns_socket {
                if !binding.can_send(msg.transport.local_addr.ip()) {
                    trace!("Suppressing mDNS answer for an unavailable interface");
                    return Ok(0);
                }
                Ok(binding
                    .socket
                    .send_to(&msg.message, msg.transport.peer_addr)
                    .await?)
            } else {
                trace!(
                    "None mDNS socket, drop the packet to {:?} from {:?}",
                    msg.transport.peer_addr, msg.transport.local_addr
                );
                Ok(0)
            }
        } else if self
            .turn_relayer
            .contains_local_addr(msg.transport.local_addr)
        {
            let n = msg.message.len();
            self.turn_relayer.handle_write(msg)?;
            Ok(n)
        } else if let Some(udp_socket) = self.udp_sockets.get(&msg.transport.local_addr) {
            let src_ip = self.src_ip_for(msg.transport.local_addr);
            if src_ip.is_some() {
                send_datagrams(
                    &**udp_socket,
                    &msg.message,
                    0,
                    msg.transport.peer_addr,
                    None,
                    src_ip,
                )
                .await
            } else {
                Ok(udp_socket
                    .send_to(&msg.message, msg.transport.peer_addr)
                    .await?)
            }
        } else {
            warn!(
                "None tcp/udp socket, drop the packet to {:?} from {:?} for {:?}",
                msg.transport.peer_addr, msg.transport.local_addr, msg.transport.transport_protocol
            );
            Ok(0)
        }
    }

    /// Split a (possibly GRO-coalesced) UDP receive buffer into individual datagrams
    /// and feed each to [`handle_read`](Self::handle_read).
    ///
    /// `buf[..n]` holds one or more datagrams of `stride` bytes each (the last may be
    /// shorter). When `stride == n` (no GRO, or a lone datagram) this delivers exactly
    /// one datagram — identical to the pre-GRO behavior. A zero-length datagram
    /// (`n == 0`) is dropped (the loop never runs); empty UDP datagrams carry no
    /// STUN/DTLS/SCTP payload, so this is harmless.
    async fn deliver_udp_batch(
        &mut self,
        buf: &[u8],
        n: usize,
        stride: usize,
        local_addr: SocketAddr,
        peer_addr: SocketAddr,
        muxed: bool,
    ) {
        // A shared wildcard socket receives packets for excluded interfaces too.
        if muxed && !self.filters.is_empty() && !self.udp_sockets.contains_key(&local_addr) {
            return;
        }
        let step = stride.max(1);
        let mut off = 0;
        while off < n {
            let end = (off + step).min(n);
            if let Err(err) = self
                .handle_read(TaggedBytesMut::new(
                    self.inner.runtime.now(),
                    TransportContext::new(local_addr, peer_addr, TransportProtocol::UDP),
                    BytesMut::from(&buf[off..end]),
                ))
                .await
            {
                error!("handle_read error: {}", err);
            }
            off = end;
        }
    }

    async fn handle_read(&mut self, msg: TaggedBytesMut) -> Result<()> {
        if self.turn_relayer.is_turn_message(&msg) {
            self.turn_relayer.handle_read(msg)?;
        } else if self.stun_gatherer.is_stun_message(&msg) {
            self.stun_gatherer.handle_read(msg)?;
        } else {
            let mut core = self.inner.core.lock().await;
            core.handle_read(msg)?;
        }

        Ok(())
    }

    async fn handle_stun_gather_event(&mut self, event: RTCStunGatherEventOut) {
        match event {
            RTCStunGatherEventOut::LocalIceCandidate(candidate) => {
                trace!("LocalIceCandidate {:?}", candidate);
                let mut core = self.inner.core.lock().await;
                if let Err(err) = core.add_local_candidate(candidate) {
                    error!("Failed to add local candidate: {}", err);
                }
            }
            RTCStunGatherEventOut::StunGatheringComplete => {
                self.stun_gathering_complete = true;
                self.finish_gathering_if_ready().await;
            }
        }
    }

    async fn handle_turn_relay_event(&mut self, event: RTCTurnRelayEventOut) {
        match event {
            RTCTurnRelayEventOut::LocalIceCandidate(candidate) => {
                trace!("LocalRelayCandidate {:?}", candidate);
                let mut core = self.inner.core.lock().await;
                if let Err(err) = core.add_local_candidate(candidate) {
                    error!("Failed to add relay local candidate: {}", err);
                }
            }
            RTCTurnRelayEventOut::IceCandidateError(mut evt) => {
                withhold_unexposed_address(&mut evt, &self.exposed_local_addrs);
                self.inner.handler.on_ice_candidate_error(evt).await;
            }
            RTCTurnRelayEventOut::TurnGatheringComplete => {
                self.turn_gathering_complete = true;
                self.finish_gathering_if_ready().await;
            }
            RTCTurnRelayEventOut::ConnectTcp {
                id,
                server,
                protection,
            } => {
                // Connect off the driver: a server that drops the SYN would otherwise hold
                // every peer connection event for as long as the attempt lasts.
                let runtime = self.inner.runtime.clone();
                let tx = self.inner.driver_event_tx.clone();
                self.inner.runtime.spawn(Box::pin(async move {
                    // A connected stream that cannot name both of its ends has no
                    // four-tuple to route by; it is a failed connect, not a guess.
                    let connected = TurnStreamConnectError::from_deadline(
                        crate::runtime::timeout(
                            &*runtime,
                            TURN_TCP_CONNECT_TIMEOUT,
                            runtime.connect_tcp(server),
                        )
                        .await,
                    )
                    .and_then(|stream| {
                        stream
                            .local_addr()
                            .and_then(|local_addr| {
                                let peer_addr = stream.peer_addr()?;
                                Ok((FourTuple::new(local_addr, peer_addr), stream))
                            })
                            .map_err(TurnStreamConnectError::Connect)
                    });
                    let result = match connected {
                        Ok((tuple, stream)) => protection
                            .secure(&*runtime, &stream, tuple.local_addr)
                            .await
                            .map(|security| ConnectedTurnStream {
                                tuple,
                                stream,
                                security,
                            }),
                        Err(err) => Err(err),
                    };
                    // overflow: detached — this task's only job is to hand the result
                    // over; a full channel parks it alone.
                    let _ = tx
                        .send(PeerConnectionDriverEvent::TurnTcpConnected(id, result))
                        .await;
                }));
            }
        }
    }

    /// Closes the TCP connections the relayer has let go of and writes their closing TLS
    /// bytes, so each `close_notify` follows that connection's last TURN message.
    async fn release_turn_streams(&mut self) {
        for four_tuple in self.turn_relayer.take_released_tcp_streams() {
            self.tcp_transport.release_turn_stream(&four_tuple);
        }
        self.write_tls_outgoing().await;
    }

    /// Writes the bytes TLS sessions on TURN streams queued, in order: what reading produced, the
    /// alert of a failed session, and the `close_notify` of a released one. A failed write ends
    /// the stream, which the relayer hears as `StreamClosed`.
    async fn write_tls_outgoing(&mut self) {
        for outgoing in self.tcp_transport.take_tls_outgoing() {
            if let Err(err) = outgoing.stream.write_all(&outgoing.bytes).await {
                error!("Writing TLS bytes to a TURN server failed: {}", err);
                self.tcp_transport
                    .turn_stream_write_failed(&outgoing.four_tuple);
            }
        }
    }

    async fn finish_gathering_if_ready(&mut self) {
        if self.ice_gathering_active && self.stun_gathering_complete && self.turn_gathering_complete
        {
            self.ice_gathering_active = false;
            let end_of_candidates = RTCIceCandidateInit::default();
            let mut core = self.inner.core.lock().await;
            if let Err(err) = core.add_local_candidate(end_of_candidates) {
                error!("Failed to add end_of_candidates: {}", err);
            }
        }
    }

    async fn handle_rtc_event(&mut self, event: RTCPeerConnectionEvent) {
        match event {
            RTCPeerConnectionEvent::OnNegotiationNeededEvent => {
                self.inner.handler.on_negotiation_needed().await;
            }
            RTCPeerConnectionEvent::OnIceCandidateEvent(evt) => {
                let candidate = &evt.candidate;
                self.exposed_local_addrs.extend(
                    [
                        socket_addr(&candidate.address, candidate.port),
                        socket_addr(&candidate.related_address, candidate.related_port),
                    ]
                    .into_iter()
                    .flatten(),
                );
                self.inner.handler.on_ice_candidate(evt).await;
            }
            RTCPeerConnectionEvent::OnIceCandidateErrorEvent(evt) => {
                self.inner.handler.on_ice_candidate_error(evt).await;
            }
            RTCPeerConnectionEvent::OnSignalingStateChangeEvent(state) => {
                self.inner.handler.on_signaling_state_change(state).await;
            }
            RTCPeerConnectionEvent::OnIceConnectionStateChangeEvent(state) => {
                if self.tcp_transport.awaiting_selection()
                    && matches!(
                        state,
                        RTCIceConnectionState::Connected | RTCIceConnectionState::Completed
                    )
                {
                    let mut core = self.inner.core.lock().await;
                    if let Some(pair) = super::transport::selected_pair(&mut core) {
                        self.tcp_transport.finish_rebind(&pair);
                    }
                }
                self.inner
                    .handler
                    .on_ice_connection_state_change(state)
                    .await;
            }
            RTCPeerConnectionEvent::OnIceGatheringStateChangeEvent(state) => {
                self.inner
                    .handler
                    .on_ice_gathering_state_change(state)
                    .await;
            }
            RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => {
                self.inner.handler.on_connection_state_change(state).await;
            }
            RTCPeerConnectionEvent::OnDataChannel(evt) => {
                let channel_id = match &evt {
                    RTCDataChannelEvent::OnOpen(id) => *id,
                    RTCDataChannelEvent::OnError(event) => event.channel_id,
                    RTCDataChannelEvent::OnClosing(id) => *id,
                    RTCDataChannelEvent::OnClose(id) => *id,
                    RTCDataChannelEvent::OnBufferedAmountLow(id) => *id,
                    RTCDataChannelEvent::OnBufferedAmountHigh(id) => *id,
                    _ => {
                        warn!("Ignoring unknown RTCDataChannelEvent variant");
                        return;
                    }
                };

                // Events retained while this channel had no registered receiver yet
                // (see `deliver_data_channel_event`). Lifted out at `OnOpen` so the
                // open is delivered first, then re-queued behind it below.
                let mut retained_before_open: Option<VecDeque<DataChannelEvent>> = None;
                if let RTCDataChannelEvent::OnOpen(_) = &evt {
                    let data_channel_exist = {
                        let mut core = self.inner.core.lock().await;
                        core.data_channel(channel_id).is_some()
                    };

                    if data_channel_exist {
                        let (evt_tx, evt_rx) =
                            channel(DRIVER_TO_DATA_CHANNEL_EVENT_CHANNEL_CAPACITY);

                        let should_announce = {
                            let mut data_channels = self.inner.data_channel_events_tx.lock().await;
                            // Checked under the map's lock; see `end_event_streams`.
                            !self.inner.is_closing()
                                && insert_data_channel_event_sender(
                                    &mut data_channels,
                                    channel_id,
                                    evt_tx,
                                )
                        };

                        if should_announce {
                            let data_channel = Arc::new(DataChannelImpl::new(
                                channel_id,
                                self.inner.clone(),
                                evt_rx,
                            ));
                            self.inner.handler.on_data_channel(data_channel).await;
                        }
                    }

                    // Outside the `data_channel_exist` guard on purpose: if the core no
                    // longer has the channel, nothing registers a sender, and leaving the
                    // retained events in place would put this `OnOpen` behind them —
                    // inverting the open-before-message order this lift exists to keep.
                    retained_before_open = self.pending_data_channel_events.remove(&channel_id);
                }

                // overflow: retained — six lifecycle sends. They share the queue with
                // `OnMessage` (see `handle_rtc_message`), so they go through the same
                // retain-and-retry path and in the same order: a retained `OnClose` must not
                // overtake messages that preceded it, which W3C's task-queue ordering
                // requires.
                let event = match evt {
                    RTCDataChannelEvent::OnOpen(_) => DataChannelEvent::OnOpen,
                    RTCDataChannelEvent::OnError(event) => DataChannelEvent::OnError(event.error),
                    RTCDataChannelEvent::OnClosing(_) => DataChannelEvent::OnClosing,
                    RTCDataChannelEvent::OnClose(_) => DataChannelEvent::OnClose,
                    RTCDataChannelEvent::OnBufferedAmountLow(_) => {
                        DataChannelEvent::OnBufferedAmountLow
                    }
                    RTCDataChannelEvent::OnBufferedAmountHigh(_) => {
                        DataChannelEvent::OnBufferedAmountHigh
                    }
                    _ => {
                        warn!("Ignoring unknown RTCDataChannelEvent variant");
                        return;
                    }
                };
                self.deliver_data_channel_event(channel_id, event).await;
                if let Some(retained) = retained_before_open {
                    // Goes behind whatever the `OnOpen` delivery left pending (the
                    // open itself, if its send bounced on a full queue), so arrival
                    // order holds either way.
                    restage_retained_data_channel_events(
                        &mut self.pending_data_channel_events,
                        channel_id,
                        retained,
                    );
                }
            }
            RTCPeerConnectionEvent::OnTrack(evt) => {
                let track_id = match &evt {
                    RTCTrackEvent::OnOpen(init) => &init.track_id,
                    RTCTrackEvent::OnEnded(id) => id,
                    RTCTrackEvent::OnMute(id) => id,
                    RTCTrackEvent::OnUnmute(id) => id,
                    _ => {
                        warn!("Ignoring unknown RTCTrackEvent variant");
                        return;
                    }
                };

                let mut pending_on_track = None;

                if let RTCTrackEvent::OnOpen(init) = &evt {
                    let (id, track) = {
                        let mut core = self.inner.core.lock().await;
                        (
                            init.receiver_id.into(),
                            core.rtp_receiver(init.receiver_id).map(|receiver| {
                                let track = receiver.track();
                                MediaStreamTrack::new(
                                    track.stream_id().clone(),
                                    track.track_id().clone(),
                                    track.label().clone(),
                                    track.kind(),
                                    vec![],
                                )
                            }),
                        )
                    };

                    if let Some(track) = track {
                        // For simulcast, multiple RTCTrackEvent::OnOpen fire for the same
                        // track_id (one per RID as each layer's first RTP packet arrives).
                        // Only create the TrackRemote and call on_track the first time.
                        let already_open = self
                            .inner
                            .track_remote_events_tx
                            .lock()
                            .await
                            .contains_key(track_id);

                        if !already_open {
                            let (evt_tx, evt_rx) =
                                channel(DRIVER_TO_TRACK_REMOTE_EVENT_CHANNEL_CAPACITY);
                            let track_remote: Arc<dyn TrackRemote> =
                                Arc::new(TrackRemoteStaticRTP::new(
                                    track,
                                    init.receiver_id,
                                    self.inner.driver_event_tx.clone(),
                                    evt_rx,
                                ));

                            {
                                let mut rtp_transceivers = self.inner.rtp_transceivers.lock().await;
                                rtp_transceivers.entry(id).or_insert_with(|| {
                                    Arc::new(RtpTransceiverImpl::new(id, Arc::clone(&self.inner)))
                                });

                                let rtp_transceiver = rtp_transceivers.get(&id).unwrap();

                                let receiver: Arc<dyn RtpReceiver> =
                                    Arc::new(RtpReceiverImpl::new(
                                        id.into(),
                                        Arc::clone(&self.inner),
                                        Arc::clone(&track_remote),
                                    ));
                                rtp_transceiver.set_receiver(Some(receiver)).await;
                            }

                            {
                                let mut track_remotes =
                                    self.inner.track_remote_events_tx.lock().await;
                                // Checked under the map's lock; see `end_event_streams`.
                                if !self.inner.is_closing() {
                                    track_remotes.insert(
                                        track_id.clone(),
                                        (
                                            TrackEvents::new(track_id.clone(), evt_tx),
                                            Arc::clone(&track_remote),
                                        ),
                                    );
                                    pending_on_track = Some(track_remote);
                                }
                            }
                        }
                    }
                }

                let track_remote_entry = self
                    .inner
                    .track_remote_events_tx
                    .lock()
                    .await
                    .get(track_id)
                    .map(|(events, track_remote)| (events.tx.clone(), Arc::clone(track_remote)));

                if let Some((evt_tx, track_remote)) = track_remote_entry {
                    // overflow: DROPS — four lifecycle sends. This is the *accepted residual*:
                    // the queue is shared with bulk RTP (`handle_rtc_message`), and since RTP
                    // has no upstream absorber it cannot be made never-drop the way the data
                    // channel can. A flood can therefore starve `OnEnded`, leaking a track on
                    // the application side. Splitting the queue was rejected as not worth its
                    // cost; E1-01 makes the loss counted and distinctly logged instead, and
                    // the jitter buffer (#846) shrinks the window by pacing media on playout
                    // time rather than arrival.
                    let (track_id, event_name, result) = match evt {
                        RTCTrackEvent::OnOpen(init) => {
                            Self::populate_track_remote_codings(
                                self.inner.clone(),
                                init.receiver_id,
                                init.ssrc,
                                &track_remote,
                            )
                            .await;
                            (
                                init.track_id.clone(),
                                "OnOpen",
                                evt_tx.try_send(TrackRemoteEvent::OnOpen(init)),
                            )
                        }
                        RTCTrackEvent::OnEnded(track_id) => {
                            // An ended track never resumes: drop the connection's sender too, so
                            // `TrackRemote::poll` returns `None` once `OnEnded` is read.
                            self.inner
                                .track_remote_events_tx
                                .lock()
                                .await
                                .remove(&track_id);
                            (
                                track_id,
                                "OnEnded",
                                // overflow: DROPS — accepted residual, as above.
                                evt_tx.try_send(TrackRemoteEvent::OnEnded),
                            )
                        }
                        RTCTrackEvent::OnMute(track_id) => (
                            track_id,
                            "OnMute",
                            // overflow: DROPS — accepted residual, as above.
                            evt_tx.try_send(TrackRemoteEvent::OnMute),
                        ),
                        RTCTrackEvent::OnUnmute(track_id) => (
                            track_id,
                            "OnUnmute",
                            // overflow: DROPS — accepted residual, as above.
                            evt_tx.try_send(TrackRemoteEvent::OnUnmute),
                        ),
                        _ => {
                            warn!("Ignoring unknown RTCTrackEvent variant");
                            return;
                        }
                    };
                    if let Err(err) = result {
                        let err_msg = match err {
                            TrySendError::Full(_) => "Full",
                            TrySendError::Disconnected(_) => "Disconnected",
                        };
                        // Naming the event matters here: on `Full` this is in practice a
                        // simulcast layer's `OnOpen` losing its slot to media from a layer
                        // already flowing, and that layer then stays invisible for the life
                        // of the connection.
                        error!(
                            "Failed to send RTCTrackEvent {} to track remote {}: {}",
                            event_name, track_id, err_msg,
                        );
                    }
                } else {
                    error!("Failed to get track_remote: {} for RTCTrackEvent", track_id);
                }

                if let Some(track_remote) = pending_on_track {
                    self.inner.handler.on_track(track_remote).await;
                }
            }
            _ => {
                warn!("Ignoring unknown RTCPeerConnectionEvent variant");
            }
        }
    }

    async fn handle_rtc_message(&mut self, message: TaggedRTCMessage) {
        // The core reports when the packet was observed at the socket; the async layer above
        // does not need it yet, but discarding it here would be the wrong default.
        let TaggedRTCMessage {
            now: _, message, ..
        } = message;
        match message {
            RTCMessage::DataChannelMessage(channel_id, dc_message) => {
                // overflow: retained — **this was webrtc#858**. A reliable ordered channel
                // promises delivery; this used to discard it on a full queue. Now the
                // message is kept and the driver stops pulling reads from the core until the
                // consumer drains, so back-pressure reaches SCTP's receive window and the
                // peer throttles.
                self.deliver_data_channel_event(
                    channel_id,
                    DataChannelEvent::OnMessage(dc_message),
                )
                .await;
            }
            RTCMessage::RtpPacket(track_id, packet) => {
                let mut track_remotes = self.inner.track_remote_events_tx.lock().await;
                if let Some((events, _)) = track_remotes.get_mut(&track_id) {
                    // overflow: DROPS — inherent, not a bug. UDP has no flow control, so
                    // there is nothing upstream to push back to; refusing to drop would
                    // mean buffering until the process dies. E3-01 makes the loss *counted*
                    // (`RTCInboundRtpStreamStats::packets_discarded`) rather than merely
                    // logged. The eviction *policy* — which packet to shed — belongs in the
                    // jitter buffer (#846), which knows playout deadlines; deciding it here
                    // would discard packets NACK had just recovered.
                    let now = self.inner.runtime.now();
                    events.send_packet(TrackRemoteEvent::OnRtpPacket(packet), now);
                } else {
                    error!("Failed to get track_remote: {} for RtpPacket", track_id);
                }
            }
            RTCMessage::RtcpPacket(track_id, packets) => {
                // RTCP about a *received* track goes to its TrackRemote; RTCP about a *sent*
                // track (feedback from the remote — RR/PLI/FIR — tagged with the sender's
                // track id) goes to its TrackLocal.
                let now = self.inner.runtime.now();
                let mut track_remotes = self.inner.track_remote_events_tx.lock().await;
                if let Some((events, _)) = track_remotes.get_mut(&track_id) {
                    // overflow: DROPS — inherent, as for RTP above; counted by E3-01.
                    events.send_packet(TrackRemoteEvent::OnRtcpPacket(packets), now);
                    return;
                }
                drop(track_remotes);

                let mut track_locals = self.inner.track_local_events_tx.lock().await;
                if let Some((_, events)) = track_locals.get_mut(&track_id) {
                    // overflow: DROPS — inherent; counted by E3-01. The only send site on
                    // the track-local channel, and `OnRtcpPacket` is that event type's only
                    // variant, so this queue has no lifecycle traffic to starve.
                    events.send_packet(TrackLocalEvent::OnRtcpPacket(packets), now);
                } else {
                    error!("Failed to route RtcpPacket: no track for {}", track_id);
                }
            }
            _ => {
                warn!("Ignoring unknown RTCMessage variant");
            }
        }
    }

    async fn handle_driver_event(&mut self, evt: PeerConnectionDriverEvent) -> bool {
        // One instant for the whole event: everything this dispatches is caused by it.
        let now = self.inner.runtime.now();
        match evt {
            PeerConnectionDriverEvent::SenderRtp(sender_id, mut packet, extensions) => {
                let mut core = self.inner.core.lock().await;
                if let Some(mut sender) = core.rtp_sender(sender_id) {
                    // Ids are looked up now, not when the track was bound: a track added before
                    // the remote description only knew provisional ids, which negotiation may
                    // reassign to other extensions.
                    let negotiated = &sender.get_parameters().rtp_parameters.header_extensions;
                    for (uri, payload) in extensions {
                        if let Some(id) = negotiated
                            .iter()
                            .find(|extension| extension.uri == uri)
                            .map(|extension| extension.id)
                            && let Err(err) = packet.header.set_extension(id as u8, payload)
                        {
                            error!("Failed to set RTP header extension {}: {}", uri, err);
                        }
                    }
                    if let Err(err) = sender.write_rtp(now, packet) {
                        error!("Failed to send RTP: {}", err);
                    }
                } else {
                    error!(
                        "Failed to send RTP due to unknown sender id {:?}",
                        sender_id
                    );
                }
            }
            PeerConnectionDriverEvent::SenderRtcp(sender_id, rtcp_packets) => {
                let mut core = self.inner.core.lock().await;
                if let Some(mut sender) = core.rtp_sender(sender_id) {
                    if let Err(err) = sender.write_rtcp(now, rtcp_packets) {
                        error!("Failed to send RTCP: {}", err);
                    }
                } else {
                    error!(
                        "Failed to send RTCP feedback due to unknown sender id {:?}",
                        sender_id
                    );
                }
            }
            PeerConnectionDriverEvent::ReceiverRtcp(receiver_id, rtcp_packets) => {
                let mut core = self.inner.core.lock().await;
                if let Some(mut receiver) = core.rtp_receiver(receiver_id) {
                    if let Err(err) = receiver.write_rtcp(now, rtcp_packets) {
                        error!("Failed to send RTCP feedback: {}", err);
                    }
                } else {
                    error!(
                        "Failed to send RTCP feedback due to unknown receiver id {:?}",
                        receiver_id
                    );
                }
            }
            PeerConnectionDriverEvent::WriteNotify => {
                // Coalesced write-flush poke: wake up so the next loop iteration's
                // poll_writes drains the core. The `write_pending` gate (cleared at
                // the top of the loop) ensures a burst of sends enqueues at most
                // one of these.
            }
            PeerConnectionDriverEvent::UpdateIceConfiguration {
                ice_servers,
                ice_transport_policy,
            } => {
                // A muxed connection gathers host candidates only; relay-only would gather
                // nothing at all, so refuse the switch instead of silently stranding the
                // connection with no candidates.
                if self.udp_mux.is_some() && ice_transport_policy == RTCIceTransportPolicy::Relay {
                    error!(
                        "cannot switch a muxed connection to relay-only ICE: a mux gathers host candidates only"
                    );
                    return true;
                }
                // Keep the active gathering/allocation intact. The new configuration
                // takes effect when the next gathering phase starts.
                self.pending_ice_configuration = Some((ice_servers, ice_transport_policy));
            }
            PeerConnectionDriverEvent::IceGathering => {
                if let Some((ice_servers, ice_transport_policy)) =
                    self.pending_ice_configuration.take()
                {
                    // A muxed connection gathers host candidates only, whatever the
                    // configuration says — see bind_muxed_udp.
                    let gather_servers = if self.udp_mux.is_some() {
                        Vec::new()
                    } else {
                        ice_servers.clone()
                    };
                    self.stun_gatherer
                        .update_configuration(gather_servers.clone(), ice_transport_policy);
                    self.turn_relayer
                        .update_configuration(gather_servers, ice_transport_policy);
                    // Also retain it: a later rebind rebuilds the gatherers from these fields,
                    // and rebuilding from the construction-time configuration would silently
                    // undo every `set_configuration` since.
                    self.ice_servers = ice_servers;
                    self.ice_gather_policy = ice_transport_policy;
                    // The policy may have kept these from being dialed.
                    self.redial_tcp_passive();
                }

                self.ice_gathering_active = true;
                self.stun_gathering_complete = false;
                self.turn_gathering_complete = false;

                // Gather TCP candidates
                let ice_gather_policy = {
                    let core = self.inner.core.lock().await;
                    core.get_configuration().ice_transport_policy()
                };

                if ice_gather_policy != RTCIceTransportPolicy::Relay {
                    let candidates = tcp_transport::tcp_host_candidates(
                        self.tcp_listening_addrs(),
                        self.active_tcp_ips(),
                    );
                    let mut core = self.inner.core.lock().await;
                    for candidate_init in candidates {
                        trace!("TCP LocalIceCandidate {:?}", candidate_init);
                        if let Err(err) = core.add_local_candidate(candidate_init) {
                            error!("Failed to add TCP local candidate: {}", err);
                        }
                    }
                }

                // Server hostnames are resolved off this loop; see `resolve_ice_servers`.
                if self.stun_gatherer.state() != RTCIceGatheringState::Gathering {
                    match self.stun_gatherer.begin_gather() {
                        Ok(Some(request)) => {
                            self.resolve_ice_servers(IceServerGatherer::Stun, request)
                        }
                        Ok(None) => {}
                        Err(err) => error!("Failed to gather ice gathering: {}", err),
                    }
                }
                if self.turn_relayer.state() != RTCIceGatheringState::Gathering {
                    // The local ufrag names the ICE generation: it changes on an ICE restart and
                    // not on a renegotiation, which must not report candidate errors again.
                    let ufrag = {
                        let core = self.inner.core.lock().await;
                        core.local_description()
                            .as_ref()
                            .and_then(super::ice_credentials)
                            .map(|(ufrag, _)| ufrag)
                    };
                    self.turn_relayer.set_ice_generation(ufrag);
                    match self.turn_relayer.begin_gather() {
                        Ok(Some(request)) => {
                            self.resolve_ice_servers(IceServerGatherer::Turn, request)
                        }
                        Ok(None) => {}
                        Err(err) => error!("Failed to gather relay candidates: {}", err),
                    }
                }
            }
            PeerConnectionDriverEvent::IceServersResolved {
                gatherer,
                id,
                resolutions,
            } => {
                self.finish_ice_server_resolution(gatherer, id, resolutions);
            }
            PeerConnectionDriverEvent::RemoteIceTcpPassiveCandidates {
                candidates,
                remote_restarted,
                to_be_answered,
            } => {
                if remote_restarted {
                    self.tcp_passive.forget_known();
                }
                let relay_only_next = to_be_answered
                    && matches!(
                        self.pending_ice_configuration,
                        Some((_, RTCIceTransportPolicy::Relay))
                    );
                for candidate in &candidates {
                    if let Some(addr) = self.tcp_passive.learn(candidate)
                        && !relay_only_next
                    {
                        self.dial_tcp_passive(addr);
                    }
                }
            }
            PeerConnectionDriverEvent::TcpDialFinished {
                remote_addr,
                generation,
                stream,
            } => {
                if self.tcp_passive.finished(remote_addr, generation)
                    && let Some((four_tuple, stream)) = stream
                {
                    if self.ice_gather_policy == RTCIceTransportPolicy::Relay {
                        trace!("Ignoring active TCP stream to {remote_addr}: relay-only by now");
                        return false;
                    }
                    // The OS chose the source of this active open. Without an active
                    // candidate on that IP the filters reject it, or the agent would
                    // discard what arrives.
                    let ip = four_tuple.local_addr.ip();
                    if !self.active_tcp_ips().contains(&ip) {
                        trace!("Ignoring active TCP stream from {ip}, which has no candidate");
                        return false;
                    }
                    trace!("TCP stream connection established: {:?}", four_tuple);
                    self.tcp_transport.register_stream(four_tuple, stream);
                }
            }
            PeerConnectionDriverEvent::TurnTcpConnected(id, result) => {
                let (connected, stream) = match result {
                    Ok(connected) => (Ok(connected.tuple), Some(connected)),
                    Err(err) => (Err(err), None),
                };
                match self.turn_relayer.on_tcp_connected(id, connected) {
                    Ok(Some(four_tuple)) => {
                        if let Some(connected) = stream {
                            trace!("TURN TCP connection established: {:?}", four_tuple);
                            self.tcp_transport.register_turn_stream(
                                four_tuple,
                                connected.stream,
                                connected.security,
                            );
                            self.write_tls_outgoing().await;
                        }
                    }
                    // Not wanted any more, or failed: an unregistered stream closes on drop.
                    Ok(None) => {}
                    Err(err) => error!("TURN over TCP could not start: {}", err),
                }
            }
            PeerConnectionDriverEvent::Close => {
                self.release_turn_allocations().await;
                return true;
            }
        }

        false
    }

    /// Resolve a gatherer's ICE servers and hand the outcomes back to it.
    ///
    /// Literal addresses are answered on the spot. Anything that needs DNS goes to a task of its
    /// own, which reports back with `IceServersResolved`: lookups are bounded by
    /// `DNS_RESOLUTION_TIMEOUT`, but even that long a stall here would hold up the media,
    /// consent checks and DTLS/SCTP timers this loop drives. A gatherer reset or rebuilt before
    /// the answer arrives has moved on to a different request id and ignores it.
    fn resolve_ice_servers(&mut self, gatherer: IceServerGatherer, request: ResolutionRequest) {
        if let Some(resolutions) = request.resolve_literals() {
            self.finish_ice_server_resolution(gatherer, request.id, resolutions);
            return;
        }
        let runtime = self.inner.runtime.clone();
        let tx = self.inner.driver_event_tx.clone();
        self.inner.runtime.spawn(Box::pin(async move {
            let resolutions = resolve_ice_servers(&runtime, &request.server_addrs).await;
            // overflow: detached — this is a per-gather task whose only remaining job is to hand
            // the outcomes over. A full channel parks this task alone; the driver is unaffected.
            let _ = tx
                .send(PeerConnectionDriverEvent::IceServersResolved {
                    gatherer,
                    id: request.id,
                    resolutions,
                })
                .await;
        }));
    }

    fn finish_ice_server_resolution(
        &mut self,
        gatherer: IceServerGatherer,
        id: u64,
        resolutions: Vec<Resolution>,
    ) {
        match gatherer {
            IceServerGatherer::Stun => self.stun_gatherer.finish_gather(id, resolutions),
            IceServerGatherer::Turn => {
                if let Err(err) = self.turn_relayer.finish_gather(id, resolutions) {
                    error!("Failed to gather relay candidates: {}", err);
                }
            }
        }
    }

    /// The addresses that a TCP listener of this connection, or the shared one, is reached at.
    fn tcp_listening_addrs(&self) -> Vec<SocketAddr> {
        match &self.tcp_mux {
            Some(_) => self.tcp_mux_addrs.iter().map(|bind| bind.addr).collect(),
            None => self.tcp_transport.listener_addrs().collect(),
        }
    }

    /// The IP addresses with an active ICE-TCP candidate: those of the UDP sockets and of the TCP
    /// listeners, to which the filters have been applied already.
    ///
    /// No listener is needed, because nobody connects to an active candidate (webrtc#1038).
    fn active_tcp_ips(&self) -> BTreeSet<IpAddr> {
        self.udp_sockets
            .keys()
            .copied()
            .chain(self.tcp_listening_addrs())
            .map(|addr| addr.ip())
            .filter(|ip| !ip.is_unspecified() && self.active_tcp.allows(*ip))
            .collect()
    }

    /// Opens a connection to a passive candidate of the remote, for the checks from an active
    /// candidate (RFC 6544 §7.1). Without one of the same family no check would use it.
    fn dial_tcp_passive(&mut self, addr: SocketAddr) {
        // A relay-only connection must not show its address to the remote.
        let has_candidate = self.ice_gather_policy != RTCIceTransportPolicy::Relay
            && self
                .active_tcp_ips()
                .iter()
                .any(|ip| ip.is_ipv4() == addr.is_ipv4());
        if !has_candidate || self.tcp_transport.has_stream_to(addr) {
            trace!("Not dialing {addr}: no active TCP candidate, or already connected");
            return;
        }
        if let Some(generation) = self.tcp_passive.start(addr) {
            RTCTcpTransport::connect(
                addr,
                generation,
                self.inner.runtime.clone(),
                self.inner.driver_event_tx.clone(),
            );
        }
    }

    async fn populate_track_remote_codings(
        inner: Arc<PeerConnectionRef>,
        receiver_id: RTCRtpReceiverId,
        ssrc: u32,
        track_remote: &Arc<dyn TrackRemote>,
    ) {
        let codings = {
            let mut core = inner.core.lock().await;
            core.rtp_receiver(receiver_id).map(|receiver| {
                receiver
                    .track()
                    .codings()
                    .iter()
                    .filter(|coding| {
                        coding
                            .rtp_coding_parameters
                            .ssrc
                            .is_some_and(|coding_ssrc| coding_ssrc == ssrc)
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
        };

        let Some(codings) = codings else {
            return;
        };
        let mut existing_ssrcs = track_remote.ssrcs().await;
        for coding in codings {
            if let Some(coding_ssrc) = coding.rtp_coding_parameters.ssrc
                && !existing_ssrcs.contains(&coding_ssrc)
            {
                track_remote.add_coding(coding).await;
                existing_ssrcs.push(coding_ssrc);
            }
        }
    }

    async fn drain_core_writes(inner: Arc<PeerConnectionRef>) -> Vec<TaggedBytesMut> {
        let mut writes = Vec::new();
        let mut core = inner.core.lock().await;
        while let Some(msg) = core.poll_write() {
            writes.push(msg);
        }
        writes
    }

    async fn drain_core_events(inner: Arc<PeerConnectionRef>) -> Vec<RTCPeerConnectionEvent> {
        let mut events = Vec::new();
        let mut core = inner.core.lock().await;
        while let Some(event) = core.poll_event() {
            events.push(event);
        }
        events
    }

    /// Hand `event` to `channel_id`, retaining it if the application is behind.
    ///
    /// Never awaits *the send*. This runs on the loop that also drives ICE consent, DTLS
    /// retransmits and SCTP timers, so blocking on a slow consumer would expire consent and
    /// drop the connection — a worse outcome than the drop this replaces. Back-pressure on
    /// this channel means *stop pulling from the core*, which is what `poll_reads` does while
    /// anything is retained.
    async fn deliver_data_channel_event(
        &mut self,
        channel_id: RTCDataChannelId,
        event: DataChannelEvent,
    ) {
        let outcome = {
            let data_channels = self.inner.data_channel_events_tx.lock().await;
            stage_data_channel_event(
                &data_channels,
                &mut self.pending_data_channel_events,
                channel_id,
                event,
            )
        };
        match outcome {
            StageOutcome::Delivered => {}
            StageOutcome::Retained => {
                self.inner
                    .data_channel_delivery_blocked
                    .store(true, Ordering::Release);
            }
            StageOutcome::NoLiveReceiver => {
                // The application dropped its `DataChannel`; there is nobody to deliver to.
                debug!("data channel {:?} has no live receiver", channel_id);
            }
        }
    }

    /// Retry retained events. Returns `true` while a *registered* consumer is still
    /// behind — that is the back-pressure signal `poll_reads` stops draining on.
    ///
    /// A channel with no registered sender never gates the drain. Its events are kept,
    /// so the pre-registration case in [`stage_data_channel_event`] still delivers once
    /// `OnOpen` registers the channel, but they are bounded and report no back-pressure.
    /// The reason is that a sender is absent in two states that cannot be told apart
    /// here: registration still in flight, and the application having dropped its
    /// `DataChannel` (`DataChannelImpl::drop` unregisters it without closing the SCTP
    /// stream). Reporting `true` for the second state would stop `poll_reads` from ever
    /// calling `drain_core_data` again, stalling every data channel on the connection
    /// and driving `a_rwnd` to zero — so an unregistered channel is bounded instead of
    /// trusted, and only a registered-but-full consumer can hold the drain.
    async fn flush_pending_data_channel_events(&mut self) -> bool {
        if self.pending_data_channel_events.is_empty() {
            return false;
        }

        let senders: HashMap<RTCDataChannelId, Sender<DataChannelEvent>> =
            self.inner.data_channel_events_tx.lock().await.clone();

        let blocked =
            flush_staged_data_channel_events(&senders, &mut self.pending_data_channel_events);

        self.inner
            .data_channel_delivery_blocked
            .store(blocked, Ordering::Release);
        blocked
    }

    /// Drain media (RTP/RTCP) from the core.
    ///
    /// Always safe to call: media arrives over SRTP and is subject to none of SCTP's flow
    /// control, so nothing about data-channel back-pressure may gate it.
    async fn drain_core_media(inner: Arc<PeerConnectionRef>) -> Vec<TaggedRTCMessage> {
        let mut messages = Vec::new();
        let mut core = inner.core.lock().await;
        while let Some(message) = core.poll_media_read() {
            messages.push(message);
        }
        messages
    }

    /// Drain data-channel messages from the core.
    ///
    /// Called only while the application can take them. **Not** calling it is how
    /// back-pressure is applied: the messages stay in the core, its data-channel queue grows,
    /// the SCTP handler bounds its drain against that, bytes stay in the reassembly queue,
    /// `a_rwnd` falls and the peer slows down.
    async fn drain_core_data(inner: Arc<PeerConnectionRef>) -> Vec<TaggedRTCMessage> {
        let mut messages = Vec::new();
        let mut core = inner.core.lock().await;
        while let Some(message) = core.poll_data_read() {
            messages.push(message);
        }
        messages
    }

    /// First sends what the core has queued while the relayed addresses still route, so the
    /// SCTP ABORT and DTLS `close_notify` that `close()` queues reach a peer over the relay
    /// instead of being dropped, which would leave that peer to time out.
    ///
    /// Releases every TURN allocation (Refresh with LIFETIME=0) and sends the releases before
    /// the driver stops, so the server frees them now rather than when their lifetime expires
    /// (webrtc#903). The sockets are about to go, so this is the last chance to send them.
    /// Each TCP connection to a TURN server is then closed, a TLS one with `close_notify`
    /// after its release.
    async fn release_turn_allocations(&mut self) {
        if let Err(err) = self.poll_writes().await {
            error!("Failed to send the closing packets: {}", err);
        }
        if let Err(err) = self.turn_relayer.close(self.inner.runtime.now()) {
            error!("Failed to close turn_relayer: {}", err);
        }
        if let Err(err) = self.poll_writes().await {
            error!("Failed to send TURN allocation releases: {}", err);
        }
        self.release_turn_streams().await;
    }

    /// One pass over everything a wakeup can have made ready, in dependency order, so the
    /// whole reaction chain is sent before `poll_timeout()` arms timers and `select!` sleeps:
    ///
    /// 1. Gatherer and relayer events. `turn_relayer.poll_event()` moves decapsulated
    ///    `DataIndication`/`ChannelData` into `turn_relayer.poll_read()`, and newly gathered
    ///    local candidates reach the core.
    /// 2. Relayed traffic into `core.handle_read()`.
    /// 3. Core events. Taking them out of the core is protocol work (`DTLSHandshakeComplete`
    ///    queues SCTP `INIT`, `SCTPHandshakeComplete` queues DCEP `DATA_CHANNEL_OPEN`), but
    ///    dispatching them runs application callbacks, which the driver awaits. So everything
    ///    already queued — a `DATA_CHANNEL_ACK` for an `OPEN` just read, an `INIT` — is sent
    ///    first: a slow `on_data_channel()` must not hold back the peer's handshake.
    /// 4. Core media and data, which can raise SCTP window-update SACKs.
    /// 5. Everything queued since, including writes the callbacks made.
    ///
    /// A failed gatherer or relayer write retires that client and queues its completion
    /// event, so the pass repeats until no write fails. Bounded by the number of clients.
    async fn process_pending(&mut self) -> Result<()> {
        loop {
            self.poll_transport_events().await;
            self.poll_turn_reads().await?;
            let core_events = Self::drain_core_events(self.inner.clone()).await;
            let mut write_failed = false;
            if !core_events.is_empty() {
                write_failed |= self.send_queued().await?;
            }
            for event in core_events {
                self.handle_rtc_event(event).await;
            }
            self.poll_reads().await?;
            write_failed |= self.send_queued().await?;
            if !write_failed {
                return Ok(());
            }
        }
    }

    /// Clears the coalescing write-flush gate, then sends everything queued. Clearing it right
    /// before the drain keeps the invariant that a send racing with `drain_core_writes` is
    /// either drained here or leaves a `WriteNotify` for the next iteration. Returns whether a
    /// gatherer or relayer write failed.
    async fn send_queued(&mut self) -> Result<bool> {
        self.inner.write_pending.store(false, Ordering::Release);
        self.poll_writes().await
    }

    /// Flushes outbound STUN, TURN, and core packets; returns `true` if any gatherer/relayer
    /// write failed and queued a `SocketWriteFailure` completion event.
    async fn poll_writes(&mut self) -> Result<bool> {
        let mut had_write_failure = false;

        // 1.a stun_gatherer poll_write()
        while let Some(msg) = self.stun_gatherer.poll_write() {
            let four_tuple: FourTuple = FourTuple::from(&msg.transport);
            if let Err(err) = self.handle_write(msg).await {
                error!(
                    "Failed to write packet to {:?} from {:?}: {}",
                    four_tuple.peer_addr, four_tuple.local_addr, err
                );
                had_write_failure = true;
                if let Err(err) = self
                    .stun_gatherer
                    .handle_event(RTCStunGatherEventIn::SocketWriteFailure(four_tuple))
                {
                    error!(
                        "Failed to handle event in stun_gatherer to {:?} from {:?}: {}",
                        four_tuple.peer_addr, four_tuple.local_addr, err
                    );
                }
            }
        }

        // 1.b turn_relayer poll_write()
        if self.flush_turn_relayer_writes().await {
            had_write_failure = true;
        }

        // 1.c peer_connection poll_write() - Send all outgoing packets, coalescing
        // consecutive same-destination datagrams into single UDP GSO syscalls.
        let writes = Self::drain_core_writes(self.inner.clone()).await;
        self.flush_writes(writes).await;

        // 1.d turn_relayer poll_write() again: 1.c hands every TURN-relayed packet to the
        // relayer (`handle_write` -> `turn_relayer.handle_write`), which only queues it. Send
        // it now, not on the driver's next wake-up, which on a quiet connection can be a
        // keepalive or a report away.
        if self.flush_turn_relayer_writes().await {
            had_write_failure = true;
        }

        Ok(had_write_failure)
    }

    /// Sends everything the TURN relayer has queued: its own requests (allocations,
    /// permissions, refreshes) and the packets relayed through it.
    async fn flush_turn_relayer_writes(&mut self) -> bool {
        let mut had_write_failure = false;
        while let Some(msg) = self.turn_relayer.poll_write() {
            let key = FiveTuple::from(&msg.transport);
            if let Err(err) = self.handle_write(msg).await {
                error!(
                    "Failed to write packet to {:?} from {:?}: {}",
                    key.peer_addr, key.local_addr, err
                );
                had_write_failure = true;
                if let Err(err) = self
                    .turn_relayer
                    .handle_event(RTCTurnRelayEventIn::SocketWriteFailure(key))
                {
                    error!(
                        "Failed to handle event in turn_relayer to {:?} from {:?}: {}",
                        key.peer_addr, key.local_addr, err
                    );
                }
            }
        }
        had_write_failure
    }

    /// Send a drained batch of outgoing packets, coalescing maximal runs of
    /// consecutive datagrams sharing the same UDP `(local_addr, peer_addr, ecn)`
    /// into a single `UDP_SEGMENT` (GSO) syscall.
    ///
    /// During a bulk transfer the ICE handler stamps every non-STUN packet with the
    /// one selected candidate pair, so these runs are long and homogeneous (each an
    /// MTU-sized DTLS record → equal-size datagram) — the ideal GSO case. A run is
    /// extended while the next datagram has the same 4-tuple and is exactly
    /// `segment_size` bytes (a shorter datagram can only be the run's final segment,
    /// a larger one starts a fresh run), capped by the socket's GSO segment limit and
    /// [`MAX_GSO_BATCH_BYTES`]. Everything the GSO path can't own — TCP, mDNS,
    /// TURN-relayed, or datagrams for an unknown socket — falls back to the
    /// per-packet [`handle_write`](Self::handle_write) path unchanged.
    async fn flush_writes(&mut self, mut writes: Vec<TaggedBytesMut>) {
        // Borrow the reusable concat buffer out of `self` so the sends below don't
        // hold a `&self` borrow across `.await`.
        let mut scratch = std::mem::take(&mut self.gso_scratch);
        let n = writes.len();
        let mut i = 0;
        while i < n {
            let tp = writes[i].transport;
            let seg = writes[i].message.len();

            // Only plain UDP datagrams routed to one of our sockets are GSO-eligible.
            let plain_udp = tp.transport_protocol == TransportProtocol::UDP
                && tp.peer_addr.port() != MDNS_PORT
                && !self.turn_relayer.contains_local_addr(tp.local_addr)
                && self.udp_sockets.contains_key(&tp.local_addr);
            if !plain_udp {
                // TCP / mDNS / TURN-relayed / unknown-socket: owned per-packet path.
                // Move the message out (writes[i] is never read again) rather than
                // cloning it — this runs for every packet on a TURN-relayed connection,
                // so a per-packet deep copy here would be a real cost.
                let msg = TaggedBytesMut::new(
                    writes[i].now,
                    writes[i].transport,
                    std::mem::take(&mut writes[i].message),
                );
                let four_tuple: FourTuple = FourTuple::from(&msg.transport);
                if let Err(err) = self.handle_write(msg).await {
                    error!(
                        "Failed to write packet to {:?} from {:?}: {}",
                        four_tuple.peer_addr, four_tuple.local_addr, err
                    );
                }
                i += 1;
                continue;
            }

            let socket = self.udp_sockets.get(&tp.local_addr).unwrap().clone();
            let ecn = tp.ecn.map(|e| e as u8);
            let src_ip = self.src_ip_for(tp.local_addr);

            // Max datagrams the kernel accepts in one GSO `sendmsg` for this socket
            // (1 = GSO unavailable / empty first datagram → no batching).
            let max_seg = if seg > 0 {
                socket.max_gso_segments().min(MAX_GSO_SEGMENTS)
            } else {
                1
            };

            // Grow the GSO run [i, end) while the 4-tuple matches and the size rule holds.
            let mut end = i + 1;
            if max_seg > 1 {
                let mut total = seg;
                while (end - i) < max_seg && end < n {
                    let w_tp = writes[end].transport;
                    // Same 4-tuple (local, peer) already implies non-mDNS and
                    // non-TURN-relayed here (tp passed the plain_udp gate), so those two
                    // checks are not repeated; protocol/ecn still must match.
                    if w_tp.transport_protocol != TransportProtocol::UDP
                        || w_tp.peer_addr != tp.peer_addr
                        || w_tp.local_addr != tp.local_addr
                        || w_tp.ecn.map(|e| e as u8) != ecn
                    {
                        break;
                    }
                    let wl = writes[end].message.len();
                    // A larger datagram cannot be a GSO segment — it starts the next run.
                    if wl == 0 || wl > seg || total + wl > MAX_GSO_BATCH_BYTES {
                        break;
                    }
                    total += wl;
                    end += 1;
                    // A shorter datagram is only valid as the run's final segment.
                    if wl < seg {
                        break;
                    }
                }
            }

            // GSO only when the run is both worth it and physically batchable. Clamp the
            // threshold to `max_seg` so a socket with a small GSO limit (< MIN_GSO_RUN)
            // still batches rather than degrading to all-singleton sends.
            if max_seg > 1 && end - i >= MIN_GSO_RUN.min(max_seg) {
                // Large run: one GSO sendmsg beats end-i individual send_to syscalls.
                scratch.clear();
                for w in &writes[i..end] {
                    scratch.extend_from_slice(&w.message);
                }
                if let Err(err) =
                    send_datagrams(&*socket, &scratch, seg, tp.peer_addr, ecn, src_ip).await
                {
                    error!(
                        "Failed to GSO-send {} datagrams to {:?} from {:?}: {}",
                        end - i,
                        tp.peer_addr,
                        tp.local_addr,
                        err
                    );
                }
            } else {
                // Small run (or singleton): individual send_to is cheaper than the GSO
                // setup. (ECN is carried only on the GSO run path; inert today since the
                // rtc core always emits ecn: None.)
                for w in &writes[i..end] {
                    if let Err(err) =
                        send_datagrams(&*socket, &w.message, 0, tp.peer_addr, None, src_ip).await
                    {
                        error!(
                            "Failed to write packet to {:?} from {:?}: {}",
                            tp.peer_addr, tp.local_addr, err
                        );
                    }
                }
            }
            i = end;
        }

        scratch.clear();
        self.gso_scratch = scratch;
    }

    async fn poll_transport_events(&mut self) {
        // stun_gatherer poll_event()
        while let Some(event) = self.stun_gatherer.poll_event() {
            self.handle_stun_gather_event(event).await;
        }

        // TURN connections: a loss ends the client using it, and a client the relayer let go
        // of gives its connection back. Before the relayer's events, so what follows is handled
        // in this pass.
        for four_tuple in self.tcp_transport.take_closed_turn_streams() {
            if let Err(err) = self
                .turn_relayer
                .handle_event(RTCTurnRelayEventIn::StreamClosed(FiveTuple::new(
                    four_tuple.local_addr,
                    four_tuple.peer_addr,
                    TransportProtocol::TCP,
                )))
            {
                error!("TURN relayer could not drop {:?}: {}", four_tuple, err);
            }
        }
        // turn_relayer poll_event() (also moves DataIndication/ChannelData into poll_read())
        while let Some(event) = self.turn_relayer.poll_event() {
            self.handle_turn_relay_event(event).await;
        }

        // Drain after polling: a terminal Allocate failure can release a stream
        // in this pass, with no further I/O or timer to wake the driver.
        self.release_turn_streams().await;
    }

    async fn poll_turn_reads(&mut self) -> Result<()> {
        // turn_relayer poll_read() - deliver decapsulated relay data into the core before
        // its events are taken (no need for stun_gatherer poll_read()).
        let mut turn_messages = Vec::new();
        while let Some(message) = self.turn_relayer.poll_read() {
            turn_messages.push(message);
        }
        if !turn_messages.is_empty() {
            let mut core = self.inner.core.lock().await;
            for message in turn_messages {
                core.handle_read(message)?;
            }
        }
        Ok(())
    }

    async fn poll_reads(&mut self) -> Result<()> {
        // Media, unconditionally. It shares nothing with data-channel flow control, and
        // gating it on that was a real defect: a slow signalling consumer froze video on the
        // same connection for as long as it stalled.
        for message in Self::drain_core_media(self.inner.clone()).await {
            self.handle_rtc_message(message).await;
        }

        // Retry anything the application was too slow to take last iteration. While a
        // retained event remains, do NOT pull more data-channel messages out of the core:
        // leaving them there is the whole mechanism. The core's data-channel queue grows, the
        // SCTP handler bounds its drain against it, bytes stay in the reassembly queue,
        // `a_rwnd` falls, and the peer slows down. Draining regardless would move the backlog
        // into this process's heap and throttle nobody.
        if self.flush_pending_data_channel_events().await {
            return Ok(());
        }

        for message in Self::drain_core_data(self.inner.clone()).await {
            self.handle_rtc_message(message).await;
        }

        Ok(())
    }

    async fn poll_timeout(&mut self) -> Instant {
        let core_timeout = {
            let mut core = self.inner.core.lock().await;
            core.poll_timeout()
        };
        let stun_timeout = self.stun_gatherer.poll_timeout();
        let turn_timeout = self.turn_relayer.poll_timeout();

        let mux_timeout = self.mux_ufrag_expiry.front().map(|(at, _)| *at);
        [core_timeout, stun_timeout, turn_timeout, mux_timeout]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or_else(|| self.inner.runtime.now() + DEFAULT_TIMEOUT_DURATION)
    }

    async fn handle_timeout(&mut self, now: Instant) -> Result<()> {
        self.expire_mux_ufrags(now);
        self.stun_gatherer.handle_timeout(now)?;
        self.turn_relayer.handle_timeout(now)?;
        let mut core = self.inner.core.lock().await;
        core.handle_timeout(now)?;
        Ok(())
    }

    /// Drop ufrags whose restart grace period has ended, so the muxes' ufrag tables cannot grow
    /// with every ICE restart. The active ufrag is never expired.
    fn expire_mux_ufrags(&mut self, now: Instant) {
        if self.udp_mux.is_none() && self.tcp_mux.is_none() {
            return;
        }
        while self
            .mux_ufrag_expiry
            .front()
            .is_some_and(|(t, _)| *t <= now)
        {
            let (_, ufrag) = self.mux_ufrag_expiry.pop_front().unwrap();
            if self
                .mux_active_credentials
                .as_ref()
                .is_none_or(|(active, _)| active != &ufrag)
            {
                if let Some(mux) = &self.udp_mux {
                    mux.remove_ufrag(&ufrag);
                }
                if let Some(mux) = &self.tcp_mux {
                    mux.remove_ufrag(&ufrag);
                }
            }
        }
    }
}

impl Drop for PeerConnectionDriver {
    fn drop(&mut self) {
        // Deregister from the mux, whatever exit the driver took — a clean close, an error,
        // or an init failure after registration. Without it the mux would keep routing the
        // ufrag to a conn nobody reads from. The `mux_conn`/`tcp_mux_conn` guards matter for
        // a driver whose build *failed before registering* (e.g. a duplicate ufrag): without
        // them, its drop would evict the live connection that owns the registration. Removal
        // is handle-keyed, so a ufrag a newer connection has since reused is left alone.
        if let (Some(mux), Some((handle, _))) = (&self.udp_mux, &self.mux_conn) {
            mux.remove_conn(*handle);
        }
        if let (Some(mux), Some((handle, _))) = (&self.tcp_mux, &self.tcp_mux_conn) {
            mux.remove_conn(*handle);
        }
    }
}

struct MdnsSocket<S> {
    socket: S,
    // Only a socket explicitly joined and sending on this address may advertise it.
    answer_ip: Option<Ipv4Addr>,
}

impl<S> MdnsSocket<S> {
    fn can_send(&self, local_ip: IpAddr) -> bool {
        // rtc-mdns uses an unspecified source for queries and the A record's
        // address for answers. A fallback socket can still resolve remote names.
        local_ip.is_unspecified() || self.answer_ip.map(IpAddr::V4) == Some(local_ip)
    }
}

/// RFC 6762 §14 requires the advertised address to be valid on the sending link.
/// Try that interface first, including explicitly configured loopback. Otherwise
/// use the default and then other bound interfaces for queries only.
fn bind_mdns_socket_with<S, F>(
    mdns: &MulticastDNS,
    fallback_interfaces: &[Ipv4Addr],
    mut open_on_interface: F,
) -> Option<MdnsSocket<S>>
where
    F: FnMut(Option<Ipv4Addr>) -> std::io::Result<S>,
{
    let mut tried = Vec::new();
    if mdns.mode == MulticastDnsMode::QueryAndGather
        && let Some(IpAddr::V4(ip)) = mdns.local_ip
        && !ip.is_unspecified()
        && fallback_interfaces.contains(&ip)
    {
        tried.push(ip);
        match open_on_interface(Some(ip)) {
            Ok(socket) => {
                return Some(MdnsSocket {
                    socket,
                    answer_ip: Some(ip),
                });
            }
            Err(err) => debug!("Cannot answer mDNS on configured interface {ip}: {err}"),
        }
    }

    // Not a warning yet: on a host where the default interface cannot join the group this
    // happens on every bind and ICE restart, and a fallback below usually succeeds.
    let default_err = match open_on_interface(None) {
        Ok(socket) => {
            return Some(MdnsSocket {
                socket,
                answer_ip: None,
            });
        }
        Err(err) => {
            debug!("Failed to open mDNS socket on the default interface: {err}");
            err
        }
    };

    for &iface in fallback_interfaces {
        if iface.is_unspecified() || iface.is_loopback() || tried.contains(&iface) {
            continue;
        }
        tried.push(iface);
        match open_on_interface(Some(iface)) {
            Ok(socket) => {
                debug!("Initialized mDNS socket on fallback IPv4 interface {iface}");
                return Some(MdnsSocket {
                    socket,
                    answer_ip: None,
                });
            }
            Err(err) => {
                debug!("Skipping mDNS socket on IPv4 interface {iface}: {err}");
            }
        }
    }

    warn!(
        "Continuing without mDNS socket (default interface: {default_err}; {} fallback \
         interface(s) also failed); IP-based ICE transports remain available",
        tried.len()
    );
    None
}

/// Open the mDNS multicast socket, joined on `interface` (`None` = the default interface).
///
/// Joining the group on an interface (`IP_ADD_MEMBERSHIP`) only decides where the socket
/// *receives*. Queries and answers leave through `IP_MULTICAST_IF`, which still points at the
/// OS default unless set, so a socket that joined on a fallback interface would keep sending
/// through the default one, the interface that just failed. It is set here to the same
/// interface. The binding separately checks the address inside each answer.
fn open_mdns_socket(interface: Option<Ipv4Addr>) -> std::io::Result<std::net::UdpSocket> {
    let Some(interface) = interface else {
        return MulticastSocket::new().into_std();
    };
    let socket = MulticastSocket::new()
        .with_interface(interface)
        .into_std()?;
    socket2::SockRef::from(&socket).set_multicast_if_v4(&interface)?;
    Ok(socket)
}

/// `address` and `port` as a socket address, if `address` is an IP address: a candidate's
/// address may be an mDNS name, which exposes no IP address.
fn socket_addr(address: &str, port: u16) -> Option<SocketAddr> {
    address
        .parse::<std::net::IpAddr>()
        .ok()
        .map(|ip| SocketAddr::new(ip, port))
}

/// Clears a candidate error's `address` and `port` unless a local candidate the application
/// was given already shows them. W3C: "If the local IP address value is not already exposed as
/// part of a local candidate, the address attribute will be set to null", and the port with
/// it. With the `relay` policy, or a host address hidden behind mDNS, the local end of a TURN
/// connection is in no candidate, and an error must not reveal it.
fn withhold_unexposed_address(
    error: &mut RTCPeerConnectionIceErrorEvent,
    exposed: &HashSet<SocketAddr>,
) {
    if socket_addr(&error.address, error.port).is_some_and(|local| exposed.contains(&local)) {
        return;
    }
    error.address.clear();
    error.port = 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_channel::RTCDataChannelMessage;
    use crate::runtime::channel;

    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    const ANY_ACTIVE_TCP: ActiveTcp = ActiveTcp {
        ipv4: true,
        ipv6: true,
    };

    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    async fn filtered_tcp_driver() -> PeerConnectionDriver {
        use crate::peer_connection::new_test_peer_connection;
        use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
        let (inner, _events) = new_test_peer_connection().await;
        let settings = SettingEngineBuilder::new()
            .with_ip_filter(|ip| ip.is_loopback())
            .build();
        PeerConnectionDriver::new(
            inner,
            ConfiguredAddrs::default(),
            ConfiguredAddrs::new(vec!["127.0.0.1:0"]),
            None,
            None,
            None,
            MulticastDNS::default(),
            settings.ice_candidate_filters().clone(),
            ANY_ACTIVE_TCP,
            vec![],
            RTCIceTransportPolicy::All,
            rtc::crypto::default_provider().unwrap(),
            false,
            None,
            crate::peer_connection::transport::turn_stream::turn_tls_setting(&Default::default()),
        )
    }

    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    #[test]
    fn packets_of_an_unread_track_are_logged_once_and_when_it_ends() {
        use crate::peer_connection::track_events::tests::{keep_log, take_logged};
        const ID: &str = "unread-track";
        keep_log();
        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.block_on(Box::pin(async {
            let mut driver = filtered_tcp_driver().await;
            let track = MediaStreamTrack::new(
                "stream".to_owned(),
                ID.to_owned(),
                "label".to_owned(),
                rtc::rtp_transceiver::rtp_sender::RtpCodecKind::Video,
                vec![],
            );
            let (evt_tx, evt_rx) = channel(DRIVER_TO_TRACK_REMOTE_EVENT_CHANNEL_CAPACITY);
            let (msg_tx, _msg_rx) = channel(1);
            let receiver_id = RTCRtpReceiverId::default();
            let remote = TrackRemoteStaticRTP::new(track, receiver_id, msg_tx, evt_rx);
            let events = TrackEvents::new(ID.to_owned(), evt_tx);
            (driver.inner.track_remote_events_tx.lock().await)
                .insert(ID.to_owned(), (events, Arc::new(remote)));

            for i in 0..DRIVER_TO_TRACK_REMOTE_EVENT_CHANNEL_CAPACITY + 100 {
                let mut packet = rtp::Packet::default();
                packet.payload = Bytes::from_static(&[0; 1200]);
                let message = if i % 2 == 0 {
                    RTCMessage::RtpPacket(ID.to_owned(), packet)
                } else {
                    RTCMessage::RtcpPacket(ID.to_owned(), vec![])
                };
                driver
                    .handle_rtc_message(TaggedRTCMessage::new(Instant::now(), message))
                    .await;
            }
            assert_eq!(take_logged(ID), [(1, false)]);
            let ended = RTCTrackEvent::OnEnded(ID.to_owned());
            driver
                .handle_rtc_event(RTCPeerConnectionEvent::OnTrack(ended))
                .await;
            assert_eq!(take_logged(ID), [(100, true)]);
        }));
    }

    /// A socket with UDP GSO and Linux's limit on the size of a send over IPv4. It keeps the sizes
    /// of the datagrams it has sent.
    #[derive(Debug, Default)]
    struct GsoSocket(std::sync::Mutex<Vec<usize>>);

    impl AsyncUdpSocket for GsoSocket {
        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(SocketAddr::from(([127, 0, 0, 1], 5000)))
        }

        fn poll_send(
            &self,
            _cx: &mut std::task::Context<'_>,
            transmit: &Transmit<'_>,
        ) -> std::task::Poll<io::Result<usize>> {
            let len = transmit.contents.len();
            if len > 65_535 - 20 - 8 {
                return std::task::Poll::Ready(Err(io::Error::other("EMSGSIZE")));
            }
            let segments = transmit
                .contents
                .chunks(transmit.segment_size.unwrap_or(len));
            self.0.lock().unwrap().extend(segments.map(<[u8]>::len));
            std::task::Poll::Ready(Ok(len))
        }

        fn poll_recv(
            &self,
            _cx: &mut std::task::Context<'_>,
            _bufs: &mut [IoSliceMut<'_>],
            _meta: &mut [RecvMeta],
        ) -> std::task::Poll<io::Result<usize>> {
            std::task::Poll::Pending
        }

        fn max_gso_segments(&self) -> usize {
            64
        }
    }

    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    #[test]
    fn a_gso_batch_fits_in_an_ipv4_packet() {
        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.block_on(Box::pin(async {
            let mut driver = filtered_tcp_driver().await;
            let socket = Arc::new(GsoSocket::default());
            let local = socket.local_addr().unwrap();
            driver.udp_sockets.insert(local, socket.clone());
            let peer = SocketAddr::from(([127, 0, 0, 1], 6000));
            // 56 datagrams of 1170 bytes are 65520 bytes, and 43 of 1523 are 65489.
            for (count, size) in [(56, 1169), (56, 1170), (56, 1171), (43, 1523), (64, 1200)] {
                let transport = TransportContext::new(local, peer, TransportProtocol::UDP);
                let datagram =
                    || TaggedBytesMut::new(Instant::now(), transport, BytesMut::zeroed(size));
                let writes = std::iter::repeat_with(datagram).take(count).collect();
                driver.flush_writes(writes).await;
                let sent = std::mem::take(&mut *socket.0.lock().unwrap());
                assert_eq!(sent, vec![size; count]);
            }
        }));
    }

    // MockRuntime has no TCP listener for the mux.
    #[cfg(all(
        any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"),
        any(feature = "runtime-tokio", feature = "runtime-smol")
    ))]
    #[test]
    fn active_tcp_source_must_match_an_eligible_mux_address() {
        use crate::peer_connection::transport::tcp_mux::TcpMuxDefault;
        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.block_on(Box::pin(async {
            let mut driver = filtered_tcp_driver().await;
            let local: SocketAddr = "127.0.0.1:8443".parse().unwrap();
            let tunnel: SocketAddr = "100.64.0.1:8443".parse().unwrap();
            assert!(driver.active_tcp_ips().is_empty());
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            driver.tcp_mux =
                Some(TcpMuxDefault::new(driver.inner.runtime.clone(), listener).unwrap());
            driver.tcp_mux_addrs = select_bind_addrs(&[local, tunnel], &[], &driver.filters);
            assert_eq!(driver.active_tcp_ips(), BTreeSet::from([local.ip()]));
        }));
    }

    // MockRuntime has no TCP listener or dial support.
    #[cfg(all(
        any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"),
        any(feature = "runtime-tokio", feature = "runtime-smol")
    ))]
    #[test]
    fn active_tcp_checks_require_an_eligible_source_ip() {
        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.block_on(Box::pin(async {
            let mut driver = filtered_tcp_driver().await;
            let rt = driver.inner.runtime.clone();
            driver.bind_tcp_listeners(&rt).unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let remote_addr = listener.local_addr().unwrap();
            for allowed in [false, true] {
                let stream = rt.connect_tcp(remote_addr).await.unwrap();
                let mut local_addr = stream.local_addr().unwrap();
                if !allowed {
                    // Simulate the OS routing this dial over a tunnel.
                    local_addr.set_ip("100.64.0.1".parse().unwrap());
                }
                let generation = driver.tcp_passive.start(remote_addr).unwrap();
                let tuple = FourTuple::new(local_addr, remote_addr);
                driver
                    .handle_driver_event(PeerConnectionDriverEvent::TcpDialFinished {
                        remote_addr,
                        generation,
                        stream: Some((tuple, stream)),
                    })
                    .await;
                assert_eq!(driver.tcp_transport.has_stream_to(remote_addr), allowed);
            }
        }));
    }

    // MockRuntime has no TCP listener or dial support.
    #[cfg(all(
        any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"),
        any(feature = "runtime-tokio", feature = "runtime-smol")
    ))]
    #[test]
    fn a_dial_that_ends_after_a_switch_to_relay_only_is_dropped() {
        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.block_on(Box::pin(async {
            let mut driver = filtered_tcp_driver().await;
            let rt = driver.inner.runtime.clone();
            driver.bind_tcp_listeners(&rt).unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let remote_addr = listener.local_addr().unwrap();
            let generation = driver.tcp_passive.start(remote_addr).unwrap();
            let stream = rt.connect_tcp(remote_addr).await.unwrap();
            let tuple = FourTuple::new(stream.local_addr().unwrap(), remote_addr);
            for event in [
                PeerConnectionDriverEvent::UpdateIceConfiguration {
                    ice_servers: vec![],
                    ice_transport_policy: RTCIceTransportPolicy::Relay,
                },
                PeerConnectionDriverEvent::IceGathering,
                PeerConnectionDriverEvent::TcpDialFinished {
                    remote_addr,
                    generation,
                    stream: Some((tuple, stream)),
                },
            ] {
                driver.handle_driver_event(event).await;
            }
            assert!(!driver.tcp_transport.has_stream_to(remote_addr));
        }));
    }

    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    #[test]
    fn mux_ufrag_expiry_schedules_its_own_wakeup() {
        use crate::peer_connection::{new_test_peer_connection, transport::udp_mux::UdpMuxDefault};
        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.block_on(Box::pin(async {
            let (inner, _events) = new_test_peer_connection().await;
            let provider = rtc::crypto::default_provider().unwrap();
            let mux = UdpMuxDefault::new(
                inner.runtime.clone(),
                std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
                provider.clone(),
            )
            .unwrap();
            let mut driver = PeerConnectionDriver::new(
                inner,
                ConfiguredAddrs::default(),
                ConfiguredAddrs::default(),
                Some(mux.clone()),
                None,
                None,
                MulticastDNS::default(),
                IceCandidateFilters::default(),
                ANY_ACTIVE_TCP,
                vec![],
                RTCIceTransportPolicy::All,
                provider,
                false,
                None,
                crate::peer_connection::transport::turn_stream::turn_tls_setting(
                    &Default::default(),
                ),
            );
            let (handle, socket) = mux.register_conn().unwrap();
            driver.mux_conn = Some((handle, socket));
            mux.add_ufrag(handle, "previous", "previousPassword123456")
                .unwrap();
            mux.add_ufrag(handle, "current", "currentPassword1234567")
                .unwrap();
            driver.mux_active_credentials =
                Some(("current".into(), "currentPassword1234567".into()));
            let unrelated = driver.poll_timeout().await;
            let deadline = unrelated - Duration::from_millis(1);
            driver
                .mux_ufrag_expiry
                .push_back((deadline, "previous".into()));
            assert_eq!(driver.poll_timeout().await, deadline);
            driver.expire_mux_ufrags(deadline - Duration::from_nanos(1));
            assert!(
                mux.add_ufrag(handle, "previous", "previousPassword123456")
                    .is_err()
            );
            driver.expire_mux_ufrags(deadline);
            mux.add_ufrag(handle, "previous", "previousPassword123456")
                .unwrap();
            assert!(
                mux.add_ufrag(handle, "current", "currentPassword1234567")
                    .is_err()
            );
            assert!(driver.poll_timeout().await >= unrelated);
        }));
    }

    /// Closing ends each TLS stream to a TURN server with its allocation's release and then a
    /// clean TLS close, both written before the driver returns.
    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    #[test]
    fn closing_releases_the_allocation_then_closes_its_tls_stream() {
        use crate::peer_connection::new_test_peer_connection;
        use crate::peer_connection::transport::tls_test_support::{TestCa, TestTlsClientState};
        use crate::peer_connection::transport::turn_relayer::tests::tcp_relayer_with_allocation;
        use crate::peer_connection::transport::turn_stream::TurnStreamSecurity;
        use crate::peer_connection::transport::turn_stream::test_support::{
            MemoryStream, established,
        };
        use rtc::stun::message::{Getter, METHOD_REFRESH, Message as StunMessage};
        use rtc::turn::proto::lifetime::Lifetime;

        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.block_on(Box::pin(async {
            let (inner, _events) = new_test_peer_connection().await;
            let mut driver = PeerConnectionDriver::new(
                inner,
                ConfiguredAddrs::default(),
                ConfiguredAddrs::default(),
                None,
                None,
                None,
                MulticastDNS::default(),
                IceCandidateFilters::default(),
                ANY_ACTIVE_TCP,
                vec![],
                RTCIceTransportPolicy::All,
                rtc::crypto::default_provider().unwrap(),
                false,
                None,
                crate::peer_connection::transport::turn_stream::turn_tls_setting(
                    &Default::default(),
                ),
            );
            let (relayer, four_tuple) = tcp_relayer_with_allocation();
            driver.turn_relayer = relayer;
            let (session, mut server) = established(&TestCa::generate());
            let stream = MemoryStream::silent();
            driver.tcp_transport.register_turn_stream(
                four_tuple,
                stream.clone(),
                TurnStreamSecurity::Secured(Box::new(session)),
            );

            driver.release_turn_allocations().await;

            let observed = server.observe(&stream.take_written());
            assert_eq!(observed.client, TestTlsClientState::ClosedCleanly);
            let mut refresh = StunMessage::new();
            refresh.raw = observed.plaintext;
            refresh.decode().expect("the plaintext is one STUN message");
            assert_eq!(refresh.typ.method, METHOD_REFRESH);
            let mut lifetime = Lifetime::default();
            lifetime.get_from(&refresh).expect("a LIFETIME");
            assert_eq!(lifetime.0, Duration::ZERO);
        }));
    }

    /// A renegotiation keeps the local ufrag and must not report a TURN server's candidate error
    /// again; an ICE restart changes it and gathers anew, so the error comes once more.
    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    #[test]
    fn only_an_ice_restart_reports_a_candidate_error_again() {
        use crate::peer_connection::{
            PeerConnectionEventHandler, new_test_peer_connection_with_handler,
        };

        #[derive(Default)]
        struct CountingHandler(std::sync::atomic::AtomicUsize);

        #[async_trait::async_trait]
        impl PeerConnectionEventHandler for CountingHandler {
            async fn on_ice_candidate_error(&self, _event: RTCPeerConnectionIceErrorEvent) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.block_on(Box::pin(async move {
            let handler = Arc::new(CountingHandler::default());
            let (inner, _events) = new_test_peer_connection_with_handler(handler.clone()).await;
            let mut driver = PeerConnectionDriver::new(
                inner.clone(),
                ConfiguredAddrs::default(),
                ConfiguredAddrs::default(),
                None,
                None,
                None,
                MulticastDNS::default().with_mode(MulticastDnsMode::Disabled),
                IceCandidateFilters::default(),
                ANY_ACTIVE_TCP,
                vec![
                    RTCIceServer::default()
                        .with_urls(vec!["turn:127.0.0.1:3478?transport=sctp".to_owned()])
                        .with_username("user".to_owned())
                        .with_credential("pass".to_owned()),
                ],
                RTCIceTransportPolicy::All,
                rtc::crypto::default_provider().unwrap(),
                false,
                None,
                crate::peer_connection::transport::turn_stream::turn_tls_setting(
                    &Default::default(),
                ),
            );
            let negotiate = |restart: bool| {
                let inner = inner.clone();
                async move {
                    let mut core = inner.core.lock().await;
                    if restart {
                        core.restart_ice();
                    }
                    let offer = core.create_offer(None).unwrap();
                    core.set_local_description(Instant::now(), offer).unwrap();
                }
            };
            let errors = || handler.0.load(Ordering::SeqCst);

            inner
                .core
                .lock()
                .await
                .create_data_channel("probe", None)
                .unwrap();
            negotiate(false).await;
            driver
                .handle_driver_event(PeerConnectionDriverEvent::IceGathering)
                .await;
            driver.poll_transport_events().await;
            assert_eq!(errors(), 1, "the first gathering reports the server");

            negotiate(false).await;
            driver
                .handle_driver_event(PeerConnectionDriverEvent::IceGathering)
                .await;
            driver.poll_transport_events().await;
            assert_eq!(errors(), 1, "a renegotiation does not report it again");

            negotiate(true).await;
            driver
                .handle_driver_event(PeerConnectionDriverEvent::IceGathering)
                .await;
            driver.poll_transport_events().await;
            assert_eq!(
                errors(),
                2,
                "an ICE restart gathers anew and reports it once"
            );
        }));
    }

    /// A candidate error keeps its local address only if a local candidate already showed it,
    /// as the candidate's own address or its related address.
    #[test]
    fn a_candidate_error_names_only_an_exposed_local_address() {
        use rtc::peer_connection::event::RTCIceCandidateErrorCause;

        let local: SocketAddr = "192.0.2.7:50000".parse().unwrap();
        let error = || {
            RTCPeerConnectionIceErrorEvent::new(
                "turn:192.0.2.1:3478?transport=udp".to_owned(),
                Some(local),
                RTCIceCandidateErrorCause::AllocationTimedOut,
            )
        };
        let shown = |exposed: &[SocketAddr]| {
            let mut error = error();
            withhold_unexposed_address(&mut error, &exposed.iter().copied().collect());
            (error.address, error.port)
        };

        assert_eq!(shown(&[]), (String::new(), 0), "no candidate shows it");
        let other_port = SocketAddr::new(local.ip(), 50001);
        assert_eq!(
            shown(&[other_port]),
            (String::new(), 0),
            "the IP alone is not the end"
        );
        assert_eq!(shown(&[local]), ("192.0.2.7".to_owned(), 50000));
        assert_eq!(
            socket_addr("4f1b-a2.local", 50000),
            None,
            "an mDNS name exposes no IP"
        );
    }

    /// The driver learns what is exposed from the candidates it hands the application, related
    /// addresses included, and withholds anything else from a TURN candidate error.
    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    #[test]
    fn the_driver_withholds_a_local_address_no_candidate_showed() {
        use crate::peer_connection::{
            PeerConnectionEventHandler, new_test_peer_connection_with_handler,
        };
        use rtc::peer_connection::event::{RTCIceCandidateErrorCause, RTCPeerConnectionIceEvent};
        use rtc::peer_connection::transport::RTCIceCandidate;

        #[derive(Default)]
        struct RecordingHandler(std::sync::Mutex<Vec<RTCPeerConnectionIceErrorEvent>>);

        #[async_trait::async_trait]
        impl PeerConnectionEventHandler for RecordingHandler {
            async fn on_ice_candidate_error(&self, event: RTCPeerConnectionIceErrorEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let host: SocketAddr = "192.0.2.7:50000".parse().unwrap();
        let tcp_end: SocketAddr = "192.0.2.7:61000".parse().unwrap();
        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.block_on(Box::pin(async move {
            let handler = Arc::new(RecordingHandler::default());
            let (inner, _events) = new_test_peer_connection_with_handler(handler.clone()).await;
            let mut driver = PeerConnectionDriver::new(
                inner,
                ConfiguredAddrs::default(),
                ConfiguredAddrs::default(),
                None,
                None,
                None,
                MulticastDNS::default().with_mode(MulticastDnsMode::Disabled),
                IceCandidateFilters::default(),
                ANY_ACTIVE_TCP,
                vec![],
                RTCIceTransportPolicy::All,
                rtc::crypto::default_provider().unwrap(),
                false,
                None,
                crate::peer_connection::transport::turn_stream::turn_tls_setting(
                    &Default::default(),
                ),
            );
            let fail_from = |local| {
                RTCTurnRelayEventOut::IceCandidateError(RTCPeerConnectionIceErrorEvent::new(
                    "turn:192.0.2.1:3478?transport=udp".to_owned(),
                    Some(local),
                    RTCIceCandidateErrorCause::AllocationTimedOut,
                ))
            };

            // Relay-only: the application has seen no candidate on this socket.
            driver.handle_turn_relay_event(fail_from(host)).await;
            // A server-reflexive candidate shows the host end as its related address.
            driver
                .handle_rtc_event(RTCPeerConnectionEvent::OnIceCandidateEvent(
                    RTCPeerConnectionIceEvent::default().with_candidate(
                        RTCIceCandidate::default()
                            .with_address("198.51.100.9".to_owned())
                            .with_port(40000)
                            .with_related_address(host.ip().to_string())
                            .with_related_port(host.port()),
                    ),
                ))
                .await;
            driver.handle_turn_relay_event(fail_from(host)).await;
            // A TURN TCP connection's own end is in no candidate.
            driver.handle_turn_relay_event(fail_from(tcp_end)).await;

            let shown: Vec<_> = handler
                .0
                .lock()
                .unwrap()
                .iter()
                .map(|error| (error.address.clone(), error.port))
                .collect();
            assert_eq!(
                shown,
                [
                    (String::new(), 0),
                    ("192.0.2.7".to_owned(), 50000),
                    (String::new(), 0)
                ]
            );
        }));
    }

    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    #[test]
    fn a_turn_gathering_failure_reaches_the_handler() {
        use crate::peer_connection::{
            PeerConnectionEventHandler, new_test_peer_connection_with_handler,
        };
        use rtc::peer_connection::event::{
            RTCIceCandidateErrorCause, RTCPeerConnectionIceErrorEvent,
        };

        /// Keeps every candidate error it is given.
        #[derive(Default)]
        struct RecordingHandler(std::sync::Mutex<Vec<RTCPeerConnectionIceErrorEvent>>);

        #[async_trait::async_trait]
        impl PeerConnectionEventHandler for RecordingHandler {
            async fn on_ice_candidate_error(&self, event: RTCPeerConnectionIceErrorEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let url = "turn:127.0.0.1:3478?transport=sctp";
        let runtime = crate::runtime::default_runtime().unwrap();
        runtime.block_on(Box::pin(async move {
            let handler = Arc::new(RecordingHandler::default());
            let (inner, _events) = new_test_peer_connection_with_handler(handler.clone()).await;
            let mut driver = PeerConnectionDriver::new(
                inner,
                ConfiguredAddrs::default(),
                ConfiguredAddrs::default(),
                None,
                None,
                None,
                MulticastDNS::default().with_mode(MulticastDnsMode::Disabled),
                IceCandidateFilters::default(),
                ANY_ACTIVE_TCP,
                vec![
                    RTCIceServer::default()
                        .with_urls(vec![url.to_owned()])
                        .with_username("user".to_owned())
                        .with_credential("pass".to_owned()),
                ],
                RTCIceTransportPolicy::All,
                rtc::crypto::default_provider().unwrap(),
                false,
                None,
                crate::peer_connection::transport::turn_stream::turn_tls_setting(
                    &Default::default(),
                ),
            );

            assert!(driver.turn_relayer.begin_gather().unwrap().is_none());
            driver.poll_transport_events().await;

            let recorded = handler.0.lock().unwrap();
            let [error] = recorded.as_slice() else {
                panic!("expected one candidate error, got {recorded:?}");
            };
            assert_eq!(error.url, url);
            assert_eq!(
                error.cause(),
                Some(RTCIceCandidateErrorCause::UnsupportedServerUrl)
            );
            assert_eq!(error.error_code, 701);
            assert_eq!((error.address.as_str(), error.port), ("", 0));
        }));
    }

    #[cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]
    #[test]
    fn a_local_open_cannot_overtake_registration_of_its_event_receiver() {
        use crate::peer_connection::{
            PeerConnection, PeerConnectionImpl, new_test_peer_connection,
        };
        use crate::runtime::{Mutex, default_runtime};
        use futures::FutureExt;

        let runtime = default_runtime().expect("test requires a runtime feature");
        runtime.block_on(Box::pin(async {
            let (inner, _events) = new_test_peer_connection().await;
            let connection = PeerConnectionImpl {
                inner: inner.clone(),
                driver_handle: Mutex::new(None),
                driver_stopped: Mutex::new(None),
                dedicated_reactor: false,
                is_muxed: false,
            };
            let mut driver = PeerConnectionDriver::new(
                inner.clone(),
                ConfiguredAddrs::default(),
                ConfiguredAddrs::default(),
                None,
                None,
                None,
                MulticastDNS::default().with_mode(MulticastDnsMode::Disabled),
                IceCandidateFilters::default(),
                ANY_ACTIVE_TCP,
                vec![],
                RTCIceTransportPolicy::All,
                rtc::crypto::default_provider().unwrap(),
                false,
                None,
                crate::peer_connection::transport::turn_stream::turn_tls_setting(
                    &Default::default(),
                ),
            );

            // Pause registration while another driver task observes the local
            // channel's Open event. Neither side relies on wall-clock timing.
            let registration = inner.data_channel_events_tx.lock().await;
            let mut creating = Box::pin(connection.create_data_channel("local", None));
            assert!(creating.as_mut().now_or_never().is_none());

            let mut opening = Box::pin(async {
                loop {
                    let exists = inner
                        .core
                        .lock()
                        .await
                        .data_channel(RTCDataChannelId::default())
                        .is_some();
                    if exists {
                        break;
                    }
                    futures_lite::future::yield_now().await;
                }
                driver
                    .handle_rtc_event(RTCPeerConnectionEvent::OnDataChannel(
                        RTCDataChannelEvent::OnOpen(RTCDataChannelId::default()),
                    ))
                    .await;
            });
            assert!(opening.as_mut().now_or_never().is_none());
            drop(registration);

            // Give an already-produced Open event its turn before resuming
            // the caller that is registering the receiver.
            let opened_early = opening.as_mut().now_or_never().is_some();
            let channel = creating.await.unwrap();
            if !opened_early {
                opening.await;
            }
            assert!(
                matches!(
                    channel.poll().now_or_never(),
                    Some(Some(DataChannelEvent::OnOpen))
                ),
                "the caller's receiver must retain its local channel's Open event"
            );
        }));
    }

    #[test]
    fn insert_data_channel_event_sender_replaces_closed_sender() {
        let mut map: HashMap<RTCDataChannelId, Sender<DataChannelEvent>> = HashMap::new();
        let channel_id = RTCDataChannelId::default();

        let (old_tx, old_rx) = channel::<DataChannelEvent>(1);
        drop(old_rx);
        map.insert(channel_id, old_tx);

        let (new_tx, _new_rx) = channel::<DataChannelEvent>(1);
        let should_announce = insert_data_channel_event_sender(&mut map, channel_id, new_tx);
        // Before the fix this returns false (Occupied check refuses);
        // after the fix it returns true (closed sender is replaced).
        assert!(should_announce);

        let sender = map.get(&channel_id).cloned().unwrap();
        assert!(!sender.is_closed());
    }

    #[test]
    fn insert_data_channel_event_sender_skips_live_sender() {
        let mut map: HashMap<RTCDataChannelId, Sender<DataChannelEvent>> = HashMap::new();
        let channel_id = RTCDataChannelId::default();

        let (live_tx, _live_rx) = channel::<DataChannelEvent>(1);
        map.insert(channel_id, live_tx);

        let (new_tx, _new_rx) = channel::<DataChannelEvent>(1);
        let should_announce = insert_data_channel_event_sender(&mut map, channel_id, new_tx);
        assert!(!should_announce);

        let sender = map.get(&channel_id).cloned().unwrap();
        assert!(!sender.is_closed());
    }

    #[test]
    fn filters_select_explicit_and_wildcard_addresses_before_deduplication() {
        use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
        use rtc::shared::ifaces::Kind;
        let iface = |name: &str, address: &str| {
            let addr: SocketAddr = address.parse().unwrap();
            Interface::new(
                name.into(),
                if addr.is_ipv4() {
                    Kind::Ipv4
                } else {
                    Kind::Ipv6
                },
                Some(addr),
                None,
                None,
            )
        };
        let interfaces = [
            iface("utun0", "192.0.2.1:0"),
            iface("en0", "192.0.2.1:0"),
            iface("tailscale0", "100.64.0.1:0"),
            iface("utun1", "[2001:db8::1]:0"),
            iface("en0", "[2001:db8::2]:0"),
        ];
        let denied: IpAddr = "100.64.0.1".parse().unwrap();
        let settings = SettingEngineBuilder::new()
            .with_interface_filter(|name| !name.starts_with("utun"))
            .with_ip_filter(move |ip| ip != denied)
            .build();
        let filters = settings.ice_candidate_filters();
        let addresses = [
            "0.0.0.0:4000",
            "[::]:5000",
            "100.64.0.1:9",
            "[2001:db8::1]:9",
            "192.0.2.1:9",
            "192.0.2.99:9",
        ]
        .map(|a| a.parse().unwrap());
        let selected = select_bind_addrs(&addresses, &interfaces, filters);
        assert_eq!(
            selected.iter().map(|b| b.addr).collect::<Vec<_>>(),
            ["192.0.2.1:4000", "[2001:db8::2]:5000", "192.0.2.1:9"]
                .map(|a| a.parse::<SocketAddr>().unwrap())
        );
        assert!(select_bind_addrs(&addresses, &[], filters).is_empty());
        assert!(select_bind_addrs(&addresses[..2], &interfaces[2..4], filters).is_empty());
        assert_eq!(
            select_bind_addrs(&addresses[..2], &[], &IceCandidateFilters::default()).len(),
            2
        );
    }

    #[test]
    fn wildcard_includes_loopback_only_if_asked_to() {
        use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
        use rtc::shared::ifaces::Kind;
        let interfaces = [
            ("lo", Kind::Ipv4, "127.0.0.1:0"),
            ("lo", Kind::Ipv6, "[::1]:0"),
            ("eth0", Kind::Ipv4, "192.0.2.1:0"),
        ]
        .map(|(name, kind, addr)| {
            Interface::new(name.into(), kind, Some(addr.parse().unwrap()), None, None)
        });
        let wildcards = ["0.0.0.0:4000", "[::]:5000"].map(|a| a.parse().unwrap());
        let select = |settings: SettingEngineBuilder| {
            let settings = settings.build();
            select_bind_addrs(&wildcards, &interfaces, settings.ice_candidate_filters())
                .iter()
                .map(|bind| bind.addr.to_string())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            select(SettingEngineBuilder::new()),
            ["192.0.2.1:4000", "[::]:5000"]
        );
        let included = || SettingEngineBuilder::new().with_include_loopback_candidate(true);
        assert_eq!(
            select(included()),
            ["127.0.0.1:4000", "192.0.2.1:4000", "[::1]:5000"]
        );
        assert_eq!(
            select(included().with_interface_filter(|name| name != "lo")),
            ["192.0.2.1:4000"],
            "the filters still apply to loopback"
        );
    }

    #[test]
    fn resolve_bind_addrs_keeps_concrete_addresses_and_deduplicates() {
        let resolved = resolve_bind_addrs(
            &ConfiguredAddrs::new(vec!["127.0.0.1:4444", "127.0.0.1:4444", "[::1]:0"]),
            &IceCandidateFilters::default(),
        )
        .unwrap();

        assert_eq!(
            resolved,
            vec![
                BindAddr {
                    addr: "127.0.0.1:4444".parse().unwrap(),
                    enumerated: false,
                },
                BindAddr {
                    addr: "[::1]:0".parse().unwrap(),
                    enumerated: false,
                },
            ],
            "a configured address is bound as configured — loopback included"
        );
    }

    #[test]
    fn resolve_bind_addrs_reports_an_unresolvable_address() {
        assert!(
            resolve_bind_addrs(
                &ConfiguredAddrs::new(vec!["not a socket address"]),
                &IceCandidateFilters::default()
            )
            .is_err()
        );
    }

    /// A wildcard never reaches `bind()` as a wildcard while the host has a usable interface —
    /// that is the whole point of the expansion (webrtc#874). What the addresses *are* depends on
    /// the machine, so this asserts the properties that must hold on any of them.
    #[test]
    fn resolve_bind_addrs_expands_a_wildcard_into_interface_addresses() {
        let resolved = resolve_bind_addrs(
            &ConfiguredAddrs::new(vec!["0.0.0.0:5555"]),
            &IceCandidateFilters::default(),
        )
        .unwrap();
        assert!(!resolved.is_empty(), "always at least the wildcard itself");

        if resolved.len() == 1 && resolved[0].addr.ip().is_unspecified() {
            // A host with no usable IPv4 interface: the wildcard is kept so the bind still
            // succeeds, and it is *not* marked enumerated — failing to bind it is fatal.
            assert!(!resolved[0].enumerated);
            return;
        }

        for bind in &resolved {
            assert!(bind.enumerated);
            assert_eq!(
                bind.addr.port(),
                5555,
                "the configured port is carried over"
            );
            assert!(bind.addr.is_ipv4(), "IPv4 wildcard expands to IPv4 only");
            assert!(!bind.addr.ip().is_loopback());
            assert!(!bind.addr.ip().is_unspecified());
            assert!(!is_link_local(&bind.addr.ip()));
        }
    }

    #[test]
    fn expand_wildcard_deduplicates_against_configured_addresses() {
        // Whatever the first entry expands to, the second must not add it again: two sockets on
        // one interface is twice the candidates and twice the STUN traffic for one path.
        let resolved = resolve_bind_addrs(
            &ConfiguredAddrs::new(vec!["0.0.0.0:0", "0.0.0.0:0"]),
            &IceCandidateFilters::default(),
        )
        .unwrap();
        let mut unique: Vec<SocketAddr> = resolved.iter().map(|bind| bind.addr).collect();
        let total = unique.len();
        unique.sort();
        unique.dedup();
        assert_eq!(
            unique.len(),
            total,
            "duplicate bind addresses: {resolved:?}"
        );
    }

    /// Deduplication must not be mistaken for "this host has no interface".
    ///
    /// An application that lists one interface explicitly *and* a wildcard expands to a set the
    /// explicit entry already covers. Counting pushes rather than usable interfaces would read
    /// that as an empty expansion and bind the wildcard alongside it — one extra socket, and a
    /// `0.0.0.0` host candidate right next to the real ones.
    #[test]
    fn expand_wildcard_does_not_fall_back_when_deduplicated_away() {
        let expanded = resolve_bind_addrs(
            &ConfiguredAddrs::new(vec!["0.0.0.0:6666"]),
            &IceCandidateFilters::default(),
        )
        .unwrap();
        if expanded.iter().any(|bind| bind.addr.ip().is_unspecified()) {
            return; // No usable IPv4 interface on this host; nothing to deduplicate against.
        }

        let configured = expanded[0].addr.to_string();
        let resolved = resolve_bind_addrs(
            &ConfiguredAddrs::new(vec![configured, "0.0.0.0:6666".to_owned()]),
            &IceCandidateFilters::default(),
        )
        .unwrap();

        assert!(
            !resolved.iter().any(|bind| bind.addr.ip().is_unspecified()),
            "the wildcard came back despite every interface being covered: {resolved:?}"
        );
        assert_eq!(
            resolved.len(),
            expanded.len(),
            "listing an interface explicitly must not change what gets bound"
        );
    }

    #[test]
    fn link_local_addresses_are_recognised() {
        assert!(is_link_local(&"169.254.1.2".parse::<IpAddr>().unwrap()));
        assert!(is_link_local(&"fe80::1".parse::<IpAddr>().unwrap()));
        assert!(is_link_local(&"febf::1".parse::<IpAddr>().unwrap()));
        assert!(!is_link_local(&"10.90.24.129".parse::<IpAddr>().unwrap()));
        assert!(!is_link_local(&"169.253.1.2".parse::<IpAddr>().unwrap()));
        assert!(!is_link_local(&"fec0::1".parse::<IpAddr>().unwrap()));
        assert!(!is_link_local(&"2001:db8::1".parse::<IpAddr>().unwrap()));
    }

    /// The id of the first channel of a connection.
    fn a_channel() -> RTCDataChannelId {
        RTCDataChannelId::default()
    }

    fn test_message(byte: u8) -> DataChannelEvent {
        DataChannelEvent::OnMessage(
            RTCDataChannelMessage::default()
                .with_is_string(false)
                .with_data(bytes::BytesMut::from(&[byte][..])),
        )
    }

    #[test]
    fn stage_retains_event_for_unregistered_channel() {
        let senders = HashMap::new();
        let mut pending = HashMap::new();

        let outcome =
            stage_data_channel_event(&senders, &mut pending, a_channel(), test_message(1));

        assert_eq!(outcome, StageOutcome::Retained);
        assert_eq!(pending.get(&a_channel()).map(VecDeque::len), Some(1));
    }

    #[test]
    fn stage_appends_behind_already_retained_events() {
        let (tx, _rx) = channel::<DataChannelEvent>(4);
        let mut senders = HashMap::new();
        senders.insert(a_channel(), tx);
        let mut pending = HashMap::new();
        pending.insert(a_channel(), VecDeque::from([test_message(1)]));

        // A live sender does not matter: retained events must stay ahead.
        let outcome = stage_data_channel_event(
            &senders,
            &mut pending,
            a_channel(),
            DataChannelEvent::OnClose,
        );

        assert_eq!(outcome, StageOutcome::Retained);
        let queued = pending.get(&a_channel()).unwrap();
        assert_eq!(queued.len(), 2);
        assert!(matches!(queued[0], DataChannelEvent::OnMessage(_)));
        assert!(matches!(queued[1], DataChannelEvent::OnClose));
    }

    #[test]
    fn stage_retains_on_full_queue() {
        let (tx, _rx) = channel::<DataChannelEvent>(1);
        let mut senders = HashMap::new();
        senders.insert(a_channel(), tx);
        let mut pending = HashMap::new();

        assert_eq!(
            stage_data_channel_event(&senders, &mut pending, a_channel(), test_message(1)),
            StageOutcome::Delivered
        );
        assert_eq!(
            stage_data_channel_event(&senders, &mut pending, a_channel(), test_message(2)),
            StageOutcome::Retained
        );
        assert_eq!(pending.get(&a_channel()).map(VecDeque::len), Some(1));
    }

    #[test]
    fn stage_drops_when_receiver_is_gone() {
        let (tx, rx) = channel::<DataChannelEvent>(1);
        drop(rx);
        let mut senders = HashMap::new();
        senders.insert(a_channel(), tx);
        let mut pending = HashMap::new();

        let outcome =
            stage_data_channel_event(&senders, &mut pending, a_channel(), test_message(1));

        assert_eq!(outcome, StageOutcome::NoLiveReceiver);
        assert!(pending.is_empty());
    }

    /// The incident shape: a channel's first message is staged before its `OnOpen`
    /// has registered a receiver (same-pass TURN-relay ingest). The `OnOpen` path
    /// must still deliver open-then-message, in that order.
    #[test]
    fn preregistration_message_is_delivered_after_on_open() {
        let channel_id = RTCDataChannelId::default();
        let mut senders = HashMap::new();
        let mut pending = HashMap::new();

        // Message arrives first, no receiver yet: retained, not dropped.
        assert_eq!(
            stage_data_channel_event(&senders, &mut pending, channel_id, test_message(7)),
            StageOutcome::Retained
        );

        // `OnOpen` is processed: registration, lift retained events out, deliver the
        // open, restage the message behind it — mirroring the `OnDataChannel` arm.
        let (tx, mut rx) = channel::<DataChannelEvent>(4);
        senders.insert(channel_id, tx);
        let retained = pending.remove(&channel_id).unwrap();
        assert_eq!(
            stage_data_channel_event(&senders, &mut pending, channel_id, DataChannelEvent::OnOpen),
            StageOutcome::Delivered
        );
        restage_retained_data_channel_events(&mut pending, channel_id, retained);

        // The consumer sees the open first.
        assert!(matches!(rx.try_recv(), Ok(DataChannelEvent::OnOpen)));

        // A flush delivers the retained message after it.
        let mut queued = pending.remove(&channel_id).unwrap();
        let tx = senders.get(&channel_id).unwrap();
        while let Some(event) = queued.pop_front() {
            tx.try_send(event).unwrap();
        }
        match rx.try_recv() {
            Ok(DataChannelEvent::OnMessage(msg)) => {
                assert_eq!(&msg.data[..], &[7]);
            }
            other => panic!("expected the retained message after OnOpen, got {other:?}"),
        }
    }

    /// The regression this fix exists for: a channel whose sender was removed (the
    /// application dropped its `DataChannel`; `DataChannelImpl::drop` unregisters it
    /// without closing the SCTP stream) must not report back-pressure. Reporting it
    /// would stop `poll_reads` from ever calling `drain_core_data` again, stalling
    /// every data channel on the connection.
    #[test]
    fn unregistered_channel_never_reports_back_pressure() {
        let mut pending = HashMap::new();
        pending.insert(
            a_channel(),
            VecDeque::from(vec![test_message(1), DataChannelEvent::OnClose]),
        );

        let senders = HashMap::new();
        assert!(!flush_staged_data_channel_events(&senders, &mut pending));

        // Retained for a registration that may still be in flight ...
        assert_eq!(2, pending.get(&a_channel()).map(|q| q.len()).unwrap_or(0));
        // ... but repeated flushes keep reporting "not blocked", so the drain runs on.
        assert!(!flush_staged_data_channel_events(&senders, &mut pending));
    }

    /// A registered consumer that is genuinely full still holds the drain — the
    /// back-pressure behavior webrtc#858 added must survive this fix.
    #[test]
    fn registered_full_consumer_still_reports_back_pressure() {
        let channel_id = RTCDataChannelId::default();
        let (tx, _rx) = channel::<DataChannelEvent>(1);
        tx.try_send(test_message(1)).unwrap();

        let mut senders = HashMap::new();
        senders.insert(channel_id, tx);

        let mut pending = HashMap::new();
        pending.insert(channel_id, VecDeque::from(vec![test_message(2)]));

        assert!(flush_staged_data_channel_events(&senders, &mut pending));
        assert_eq!(1, pending.get(&channel_id).map(|q| q.len()).unwrap_or(0));
    }

    /// Events retained before registration are delivered once the sender appears, and
    /// the flush then reports unblocked.
    #[test]
    fn retained_events_are_delivered_once_the_channel_registers() {
        let channel_id = RTCDataChannelId::default();
        let mut pending = HashMap::new();
        pending.insert(
            channel_id,
            VecDeque::from(vec![test_message(1), test_message(2)]),
        );

        // No sender yet: kept, and not blocking.
        let mut senders = HashMap::new();
        assert!(!flush_staged_data_channel_events(&senders, &mut pending));

        // Registration lands; the next flush drains them in order.
        let (tx, mut rx) =
            channel::<DataChannelEvent>(DRIVER_TO_DATA_CHANNEL_EVENT_CHANNEL_CAPACITY);
        senders.insert(channel_id, tx);
        assert!(!flush_staged_data_channel_events(&senders, &mut pending));
        assert!(pending.is_empty());

        for expected in [1u8, 2] {
            match rx.try_recv() {
                Ok(DataChannelEvent::OnMessage(msg)) => assert_eq!(&msg.data[..], &[expected]),
                other => panic!("expected retained message {expected}, got {other:?}"),
            }
        }
    }

    /// Retention for a channel nobody will register again is bounded, so a dropped
    /// handle cannot accumulate events for the life of the connection.
    #[test]
    fn unregistered_retention_is_bounded() {
        let over = MAX_UNREGISTERED_PENDING_DATA_CHANNEL_EVENTS + 10;
        let mut pending = HashMap::new();
        pending.insert(
            a_channel(),
            (0..over)
                .map(|i| test_message(i as u8))
                .collect::<VecDeque<_>>(),
        );

        let senders = HashMap::new();
        assert!(!flush_staged_data_channel_events(&senders, &mut pending));
        assert_eq!(
            MAX_UNREGISTERED_PENDING_DATA_CHANNEL_EVENTS,
            pending.get(&a_channel()).map(|q| q.len()).unwrap_or(0)
        );
    }

    #[test]
    fn mdns_gather_uses_the_advertised_interface_and_rechecks_it_on_restart() {
        use rtc::mdns::{Mdns, MdnsConfig};

        let lan = Ipv4Addr::new(10, 0, 0, 2);
        let wifi = Ipv4Addr::new(192, 168, 1, 25);
        let settings = MulticastDNS::default()
            .with_mode(MulticastDnsMode::QueryAndGather)
            .with_local_ip(wifi.into());
        // Both links work, but only Wi-Fi can advertise the configured A record.
        let binding = bind_mdns_socket_with(&settings, &[lan, wifi], Ok).unwrap();
        assert_eq!(binding.socket, Some(wifi));

        let now = Instant::now();
        let mut client = Mdns::new(now, MdnsConfig::default());
        let mut responder = Mdns::new(
            now,
            MdnsConfig::default()
                .with_local_names(vec!["host.local".to_owned()])
                .with_local_ip(wifi.into()),
        );
        client.query_now(now, "host.local");
        let mut query = client.poll_write().unwrap();
        let query_ip = query.transport.local_addr.ip();
        query.transport.peer_addr = "192.168.1.30:5353".parse().unwrap();
        query.transport.local_addr = SocketAddr::new(wifi.into(), MDNS_PORT);
        responder.handle_read(query).unwrap();
        let answer = responder.poll_write().unwrap();
        let answer_ip = answer.transport.local_addr.ip();
        assert_eq!(answer_ip, IpAddr::V4(wifi));
        assert!(binding.can_send(answer_ip));
        assert!(binding.can_send(query_ip));

        // After a handover the default route is usable but Wi-Fi is gone.
        let rebound = bind_mdns_socket_with(&settings, &[lan], Ok).unwrap();
        assert_eq!(rebound.socket, None);
        assert!(rebound.can_send(query_ip));
        assert!(!rebound.can_send(answer_ip));
    }

    #[test]
    fn mdns_failed_advertised_interface_keeps_fallback_query_only() {
        let lan = Ipv4Addr::new(10, 0, 0, 2);
        let wifi = Ipv4Addr::new(192, 168, 1, 25);
        let settings = MulticastDNS::default()
            .with_mode(MulticastDnsMode::QueryAndGather)
            .with_local_ip(wifi.into());
        let mut attempted = Vec::new();
        let binding = bind_mdns_socket_with(&settings, &[lan, wifi], |iface| {
            attempted.push(iface);
            if iface == Some(lan) {
                Ok(lan)
            } else {
                Err(std::io::Error::from_raw_os_error(10065))
            }
        })
        .unwrap();
        assert_eq!(attempted, [Some(wifi), None, Some(lan)]);
        assert!(binding.can_send(Ipv4Addr::UNSPECIFIED.into()));
        assert!(!binding.can_send(wifi.into()));
    }

    #[test]
    fn mdns_bind_uses_default_interface_when_available() {
        let mut attempted = Vec::new();
        let socket = bind_mdns_socket_with(
            &MulticastDNS::default()
                .with_mode(MulticastDnsMode::QueryOnly)
                .with_local_ip(Ipv4Addr::new(192, 168, 1, 25).into()),
            &[Ipv4Addr::new(192, 168, 1, 25)],
            |iface| {
                attempted.push(iface);
                Ok("default-mdns")
            },
        );

        assert_eq!(socket.unwrap().socket, "default-mdns");
        assert_eq!(attempted, vec![None]);
    }

    #[test]
    fn mdns_bind_falls_back_to_active_ipv4_interface_after_default_error() {
        let wlan = Ipv4Addr::new(192, 168, 1, 25);
        let other = Ipv4Addr::new(10, 0, 0, 2);
        let mut attempted = Vec::new();
        let socket = bind_mdns_socket_with(
            &MulticastDNS::default(),
            &[
                Ipv4Addr::UNSPECIFIED,
                Ipv4Addr::LOCALHOST,
                other,
                other,
                wlan,
            ],
            |iface| {
                attempted.push(iface);
                match iface {
                    None => Err(std::io::Error::from_raw_os_error(10065)),
                    Some(ip) if ip == wlan => Ok(ip),
                    Some(_) => Err(std::io::Error::from_raw_os_error(10065)),
                }
            },
        );

        assert_eq!(socket.unwrap().socket, wlan);
        assert_eq!(attempted, vec![None, Some(other), Some(wlan)]);
    }

    #[test]
    fn mdns_bind_returns_none_when_all_interfaces_fail() {
        let mut attempted = Vec::new();
        let socket: Option<MdnsSocket<()>> = bind_mdns_socket_with(
            &MulticastDNS::default(),
            &[Ipv4Addr::new(192, 168, 1, 25)],
            |iface| {
                attempted.push(iface);
                Err(std::io::Error::from_raw_os_error(10065))
            },
        );

        assert!(socket.is_none());
        assert_eq!(attempted, vec![None, Some(Ipv4Addr::new(192, 168, 1, 25))]);
    }

    /// A fallback socket must also *send* on the interface it joined on: joining alone leaves
    /// `IP_MULTICAST_IF` at the OS default, the interface whose join just failed.
    #[test]
    fn mdns_fallback_socket_sends_on_the_interface_it_joined() {
        let Some(interface) = ifaces()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|interface| interface.addr)
            .find_map(|addr| match addr.ip() {
                IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() => Some(ip),
                _ => None,
            })
        else {
            eprintln!("skipped: no non-loopback IPv4 interface");
            return;
        };
        let socket = match open_mdns_socket(Some(interface)) {
            Ok(socket) => socket,
            Err(err) => {
                eprintln!("skipped: cannot join the mDNS group on {interface}: {err}");
                return;
            }
        };

        assert_eq!(
            socket2::SockRef::from(&socket).multicast_if_v4().unwrap(),
            interface
        );
    }
}
