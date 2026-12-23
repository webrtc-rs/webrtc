//! RTP Transceiver, Sender, and Receiver API
//!
//! This module provides the [`RtpTransceiver`], [`RtpSender`], and [`RtpReceiver`] traits, which
//! manage the sending and receiving of media tracks over a peer connection.
//!
//! # Concepts
//!
//! *   **[`RtpTransceiver`]**: Represents a combination of an RTP sender and receiver that share a
//!     common media ID (MID) and SDP media section (`m=`).
//! *   **[`RtpSender`]**: Manages the transmission of a local media track ([`TrackLocal`])
//!     to the remote peer.
//! *   **[`RtpReceiver`]**: Manages the reception of a remote media track ([`TrackRemote`])
//!     from the remote peer.
//!
//! Senders, receivers, and transceivers are created automatically when adding tracks or transceivers
//! to the peer connection, or when negotiation completes.
//!
//! # Examples
//!
//! ## Controlling Transceiver Direction
//!
//! ```no_run
//! # use webrtc::rtp_transceiver::{RtpTransceiver, RTCRtpTransceiverDirection};
//! # use std::sync::{Arc, Weak};
//! # async fn configure_transceiver(transceiver: Arc<dyn RtpTransceiver>) -> webrtc::error::Result<()> {
//! // Set preferred direction to receive only
//! transceiver.set_direction(RTCRtpTransceiverDirection::Recvonly).await?;
//!
//! // Check the current negotiated direction
//! let current = transceiver.current_direction().await?;
//! println!("Negotiated direction: {:?}", current);
//! # Ok(())
//! # }
//! ```

// Async RTP receiver/sender implementations. Both modules contain only crate-internal
// types (`RtpReceiverImpl`/`RtpSenderImpl`); the public API is the `RtpReceiver` and
// `RtpSender` traits defined below, handed out as `Arc<dyn ...>`.
pub(crate) mod rtp_receiver;
pub(crate) mod rtp_sender;

use crate::error::Error;
use crate::media_stream::track_local::TrackLocalContext;
use crate::media_stream::{track_local::TrackLocal, track_remote::TrackRemote};
use crate::peer_connection::PeerConnectionRef;
use crate::peer_connection::driver::DRIVER_TO_TRACK_LOCAL_EVENT_CHANNEL_CAPACITY;
use crate::peer_connection::transport::DtlsTransport;
use crate::runtime::Mutex;
use crate::runtime::channel;
use rtc::media_stream::MediaStreamId;
use rtc::rtp_transceiver::RTCRtpTransceiverId;
use rtc::rtp_transceiver::rtp_receiver::{RTCRtpContributingSource, RTCRtpSynchronizationSource};
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCapabilities, RTCRtpCodecParameters, RTCRtpReceiveParameters, RTCRtpSendParameters,
    RTCSetParameterOptions, RtpCodecKind,
};
pub use rtc::rtp_transceiver::{
    RTCRtpReceiverId, RTCRtpSenderId, RTCRtpTransceiverDirection, RTCRtpTransceiverInit,
};
use rtc::shared::error::Result;
use rtc::statistics::report::RTCStatsReport;
use std::sync::{Arc, Weak};
use std::time::Instant;

/// An RTP Receiver that receives media from a remote peer.
///
/// Every `async` method here but [`track`](RtpReceiver::track) is a round-trip to the background
/// driver that owns the connection state, so all of them are fallible: they return an error once
/// this receiver or its peer connection is gone. That is the only failure mode unless a method
/// documents another, and it is not repeated on each one. [`id`](RtpReceiver::id) and
/// [`track`](RtpReceiver::track) are infallible, because the handle keeps them itself.
#[async_trait::async_trait]
pub trait RtpReceiver: crate::sealed::Sealed + Send + Sync + 'static {
    /// Returns the unique ID of the RTP receiver.
    fn id(&self) -> RTCRtpReceiverId;
    /// Returns the remote track associated with this receiver.
    async fn track(&self) -> Arc<dyn TrackRemote>;
    /// Returns the capabilities of the receiver for the given codec kind.
    async fn get_capabilities(&self, kind: RtpCodecKind) -> Result<Option<RTCRtpCapabilities>>;
    /// Returns the current parameters configured for this receiver.
    async fn get_parameters(&self) -> Result<RTCRtpReceiveParameters>;
    /// Returns the contributing sources (CSRC) for this receiver.
    async fn get_contributing_sources(&self) -> Result<Vec<RTCRtpContributingSource>>;
    /// Returns the synchronization sources (SSRC) for this receiver.
    async fn get_synchronization_sources(&self) -> Result<Vec<RTCRtpSynchronizationSource>>;
    /// Returns a statistics report for this receiver.
    async fn get_stats(&self, now: Instant) -> Result<RTCStatsReport>;
    /// The DTLS transport over which this receiver's RTP packets are received.
    ///
    /// `Ok(None)` until this receiver's transceiver has been associated by negotiation — the spec
    /// sources this from the per-receiver `[[ReceiverTransport]]` slot, which is filled while
    /// applying a local or remote description. Under bundling every sender and receiver shares
    /// one transport, so all of them compare equal by `id()`.
    ///
    /// `Err` means something different from `Ok(None)`: the receiver itself no longer exists.
    /// Note this is *not* keyed on the DTLS handshake having started — see
    /// [`docs/transport-objects.md`](https://github.com/webrtc-rs/webrtc/blob/master/docs/transport-objects.md).
    ///
    /// # Specification
    ///
    /// * [W3C](https://www.w3.org/TR/webrtc/#dom-rtcrtpreceiver-transport)
    async fn transport(&self) -> Result<Option<Arc<dyn DtlsTransport>>>;
}

/// An RTP Sender that sends media to a remote peer.
///
/// Every `async` method here but [`track`](RtpSender::track) is a round-trip to the background
/// driver that owns the connection state, so all of them are fallible: they return an error once
/// this sender or its peer connection is gone. That is the only failure mode unless a method
/// documents another, and it is not repeated on each one. [`id`](RtpSender::id) and
/// [`track`](RtpSender::track) are infallible, because the handle keeps them itself.
#[async_trait::async_trait]
pub trait RtpSender: crate::sealed::Sealed + Send + Sync + 'static {
    /// Returns the unique ID of the RTP sender.
    fn id(&self) -> RTCRtpSenderId;
    /// Returns the local track this sender was created with.
    ///
    /// It stays the same after [`replace_track`](RtpSender::replace_track): keep the track you
    /// pass there to write to it and read its feedback.
    async fn track(&self) -> Arc<dyn TrackLocal>;
    /// Returns the capabilities of the sender for the given codec kind.
    async fn get_capabilities(&self, kind: RtpCodecKind) -> Result<Option<RTCRtpCapabilities>>;
    /// Sets the parameters for this sender.
    ///
    /// # Errors
    ///
    /// Also returns an error if `parameters` does not match the encodings the transceiver was
    /// created with — the W3C algorithm rejects changes to the number or order of encodings.
    async fn set_parameters(
        &self,
        parameters: RTCRtpSendParameters,
        set_parameter_options: Option<RTCSetParameterOptions>,
    ) -> Result<()>;
    /// Returns the current parameters configured for this sender.
    async fn get_parameters(&self) -> Result<RTCRtpSendParameters>;
    /// Replaces the track currently being sent by this sender, without renegotiation.
    ///
    /// `track` is bound in place of the track it replaces: from then on `track` writes the
    /// sender's media and its [`TrackLocal::poll`] receives the RTCP feedback about it, while the
    /// replaced track is unbound, so writing to it fails and its event stream ends. The new
    /// track goes out on the RTP streams already negotiated, so it must be of the same kind and
    /// have the sender's RIDs, and each SSRC, RTX SSRC and FEC SSRC it sets must be the sender's;
    /// one it leaves unset takes the sender's. The sender's media streams and `a=msid` do not
    /// change, and [`track`](RtpSender::track) keeps returning the track the sender was created
    /// with.
    ///
    /// # Replacing with no track
    ///
    /// There is no `replace_track(None)`: a sender always has a track. To stop sending, as W3C
    /// `replaceTrack(null)` does, remove the sender with
    /// [`PeerConnection::remove_track`](crate::peer_connection::PeerConnection::remove_track)
    /// instead. That unbinds its track and changes the transceiver's direction to `recvonly` (or
    /// `inactive`), which, unlike `replaceTrack(null)`, takes a renegotiation to reach the remote.
    /// To send again later,
    /// [`PeerConnection::add_track`](crate::peer_connection::PeerConnection::add_track) reuses
    /// that transceiver for a track of the same kind, again followed by a renegotiation.
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use webrtc::media_stream::track_local::TrackLocal;
    /// # use webrtc::peer_connection::PeerConnection;
    /// # use webrtc::rtp_transceiver::RtpSender;
    /// # async fn example(
    /// #     peer_connection: &impl PeerConnection,
    /// #     sender: Arc<dyn RtpSender>,
    /// #     track: Arc<dyn TrackLocal>,
    /// # ) -> webrtc::error::Result<()> {
    /// // Instead of `replaceTrack(null)`: stop sending, then renegotiate.
    /// peer_connection.remove_track(&sender).await?;
    /// let offer = peer_connection.create_offer(None).await?;
    /// peer_connection.set_local_description(offer).await?;
    /// // ... send the offer and apply the answer ...
    ///
    /// // To send again, add a track of the same kind and renegotiate.
    /// let sender = peer_connection.add_track(track).await?;
    /// let offer = peer_connection.create_offer(None).await?;
    /// peer_connection.set_local_description(offer).await?;
    /// # let _ = sender;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Also returns `ErrRTPSenderNewTrackHasIncorrectKind` if the new track's kind differs from
    /// the current one, and `ErrRTPSenderNewTrackHasIncorrectEnvelope` if its RIDs differ or it
    /// sets another SSRC, RTX or FEC SSRC: it cannot be sent without renegotiation. The current
    /// track then stays bound.
    async fn replace_track(&self, track: Arc<dyn TrackLocal>) -> Result<()>;
    /// Sets the media streams associated with this sender's track.
    async fn set_streams(&self, streams: Vec<MediaStreamId>) -> Result<()>;
    /// Returns a statistics report for this sender.
    async fn get_stats(&self, now: Instant) -> Result<RTCStatsReport>;
    /// The DTLS transport over which this sender's RTP packets are sent.
    ///
    /// `Ok(None)` until this sender's transceiver has been associated by negotiation — the spec
    /// sources this from the per-sender `[[SenderTransport]]` slot, which is filled while
    /// applying a local or remote description. Under bundling every sender and receiver shares
    /// one transport, so all of them compare equal by `id()`.
    ///
    /// `Err` means something different from `Ok(None)`: the sender itself no longer exists.
    /// Note this is *not* keyed on the DTLS handshake having started — see
    /// [`docs/transport-objects.md`](https://github.com/webrtc-rs/webrtc/blob/master/docs/transport-objects.md).
    ///
    /// # Specification
    ///
    /// * [W3C](https://www.w3.org/TR/webrtc/#dom-rtcrtpsender-transport)
    async fn transport(&self) -> Result<Option<Arc<dyn DtlsTransport>>>;
}

/// An RTP Transceiver that represents a combination of an RTP Sender and Receiver.
///
/// Every `async` method here is a round-trip to the background driver that owns the connection
/// state, so all of them are fallible: they return an error once this transceiver or its peer
/// connection is gone. That is the only failure mode unless a method documents another, and it
/// is not repeated on each one. [`id`](RtpTransceiver::id) is infallible, because the handle
/// caches it.
#[async_trait::async_trait]
pub trait RtpTransceiver: crate::sealed::Sealed + Send + Sync + 'static {
    /// Returns the unique ID of the transceiver.
    fn id(&self) -> RTCRtpTransceiverId;
    /// Returns the media ID (MID) assigned to this transceiver.
    async fn mid(&self) -> Result<Option<String>>;
    /// Returns the sender associated with this transceiver, if any.
    async fn sender(&self) -> Result<Option<Arc<dyn RtpSender>>>;
    /// Returns the receiver associated with this transceiver, if any.
    async fn receiver(&self) -> Result<Option<Arc<dyn RtpReceiver>>>;
    /// Returns the preferred direction configured for this transceiver.
    async fn direction(&self) -> Result<RTCRtpTransceiverDirection>;
    /// Sets the preferred direction for this transceiver.
    ///
    /// Takes effect at the next negotiation; read the negotiated value back with
    /// [`current_direction`](RtpTransceiver::current_direction).
    ///
    /// # Errors
    ///
    /// Also returns an error if the transceiver has been stopped.
    async fn set_direction(&self, direction: RTCRtpTransceiverDirection) -> Result<()>;
    /// Returns the current direction negotiated for this transceiver.
    async fn current_direction(&self) -> Result<RTCRtpTransceiverDirection>;
    /// Permanently stops the transceiver.
    ///
    /// Irreversible: the transceiver sends and receives no further media. Triggers
    /// renegotiation.
    async fn stop(&self) -> Result<()>;
    /// Sets the preferred codecs for this transceiver.
    ///
    /// # Errors
    ///
    /// Also returns an error if any codec is not registered in the media engine, or does not
    /// match the transceiver's kind.
    async fn set_codec_preferences(&self, codecs: Vec<RTCRtpCodecParameters>) -> Result<()>;
}

/// Concrete async rtp transceiver implementation (generic over interceptor type).
///
/// This wraps a rtp transceiver and provides async send/receive APIs.
pub(crate) struct RtpTransceiverImpl {
    /// Unique identifier for this rtp transceiver
    id: RTCRtpTransceiverId,

    /// Inner PeerConnection Reference
    inner: Weak<PeerConnectionRef>,

    sender: Mutex<Option<Arc<dyn RtpSender>>>,
    /// The local track bound to the driver for the sender: the sender's own track, or the one
    /// [`RtpSender::replace_track`] last put in its place.
    bound_track: Mutex<Option<Arc<dyn TrackLocal>>>,
    receiver: Mutex<Option<Arc<dyn RtpReceiver>>>,
}

impl RtpTransceiverImpl {
    /// The owning connection, or `ErrConnectionClosed` once it is gone. The back-reference is
    /// `Weak` because `PeerConnectionRef` owns this object: a strong one would form a cycle that
    /// keeps the whole connection alive after `close()` and drop (webrtc#906).
    fn peer_connection(&self) -> Result<Arc<PeerConnectionRef>> {
        self.inner.upgrade().ok_or(Error::ErrConnectionClosed)
    }
    /// Create a new rtp transceiver wrapper
    pub(crate) fn new(id: RTCRtpTransceiverId, inner: Arc<PeerConnectionRef>) -> Self {
        Self {
            id,
            inner: Arc::downgrade(&inner),
            sender: Mutex::new(None),
            bound_track: Mutex::new(None),
            receiver: Mutex::new(None),
        }
    }

    /// Replace this transceiver's sender, wiring the new sender's track to the driver.
    ///
    /// # Errors
    ///
    /// - [`Error::ErrConnectionClosed`] once the owning connection is gone.
    /// - Whatever the new sender's `get_parameters` fails with. Nothing changes in that case:
    ///   the parameters are resolved before the current sender is unbound, so the transceiver
    ///   keeps the sender it had rather than being left with none.
    pub(crate) async fn set_sender(&self, rtp_sender: Option<Arc<dyn RtpSender>>) -> Result<()> {
        let pc = self.peer_connection()?;
        if let Some(rtp_sender) = &rtp_sender {
            rtp_sender.get_parameters().await?;
        }

        let mut sender = self.sender.lock().await;
        let mut bound_track = self.bound_track.lock().await;

        sender.take();
        if let Some(old_track) = bound_track.take() {
            Self::unbind_track(&pc, &old_track).await;
        }

        if let Some(rtp_sender) = rtp_sender {
            let track = rtp_sender.track().await;
            self.bind_track(&pc, &track).await;
            *bound_track = Some(track);
            *sender = Some(rtp_sender);
        }

        Ok(())
    }

    /// Sends `track` in place of the sender's current one (webrtc#1006): the core switches to it,
    /// then the track it replaces is unbound and `track` is bound, so `track` can write and RTCP
    /// feedback about the sender reaches it.
    ///
    /// # Errors
    ///
    /// - [`Error::ErrConnectionClosed`] once the owning connection is gone.
    /// - [`Error::ErrRTPSenderNotExisted`] if the transceiver has no sender that can send.
    /// - Whatever the core's `replace_track` fails with. Nothing changes in that case: the
    ///   current track stays bound.
    pub(crate) async fn replace_track(&self, track: Arc<dyn TrackLocal>) -> Result<()> {
        let pc = self.peer_connection()?;
        let media_stream_track = track.track().await;
        let mut bound_track = self.bound_track.lock().await;
        {
            let mut core = pc.core.lock().await;
            core.rtp_sender(self.id.into())
                .ok_or(Error::ErrRTPSenderNotExisted)?
                .replace_track(media_stream_track)?;
        }

        if let Some(old_track) = bound_track.take() {
            Self::unbind_track(&pc, &old_track).await;
        }
        self.bind_track(&pc, &track).await;
        *bound_track = Some(track);
        Ok(())
    }

    /// Wires `track` to the driver: an event channel so RTCP feedback the remote sends about it
    /// (Receiver Reports, PLI/FIR) can be read via `TrackLocal::poll`, and the context it writes
    /// through. The driver routes inbound RTCP tagged with the track's id to that channel.
    async fn bind_track(&self, pc: &PeerConnectionRef, track: &Arc<dyn TrackLocal>) {
        let track_id = track.track_id().await;
        let (evt_tx, evt_rx) = channel(DRIVER_TO_TRACK_LOCAL_EVENT_CHANNEL_CAPACITY);
        {
            let mut track_locals = pc.track_local_events_tx.lock().await;
            // Checked under the map's lock; see `PeerConnectionRef::end_event_streams`.
            if !pc.is_closing() {
                track_locals.insert(track_id, evt_tx);
            }
        }
        track
            .bind(
                TrackLocalContext {
                    rtp_sender_id: self.id.into(),
                    driver_event_tx: pc.driver_event_tx.clone(),
                },
                evt_rx,
            )
            .await;
    }

    /// Undoes [`bind_track`](Self::bind_track): the track can no longer write, and its event
    /// stream ends.
    async fn unbind_track(pc: &PeerConnectionRef, track: &Arc<dyn TrackLocal>) {
        let track_id = track.track_id().await;
        pc.track_local_events_tx.lock().await.remove(&track_id);
        track.unbind().await;
    }

    pub(crate) async fn set_receiver(&self, rtp_receiver: Option<Arc<dyn RtpReceiver>>) {
        let mut receiver = self.receiver.lock().await;
        *receiver = rtp_receiver;
    }
}

impl crate::sealed::Sealed for RtpTransceiverImpl {}

#[async_trait::async_trait]
impl RtpTransceiver for RtpTransceiverImpl {
    fn id(&self) -> RTCRtpTransceiverId {
        self.id
    }

    async fn mid(&self) -> Result<Option<String>> {
        let pc = self.peer_connection()?;
        let mut peer_connection = pc.core.lock().await;

        Ok(peer_connection
            .rtp_transceiver(self.id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?
            .mid()
            .clone())
    }

    async fn sender(&self) -> Result<Option<Arc<dyn RtpSender>>> {
        {
            let pc = self.peer_connection()?;
            let mut peer_connection = pc.core.lock().await;
            let _ = peer_connection
                .rtp_transceiver(self.id)
                .ok_or(Error::ErrRTPTransceiverNotExisted)?;
        }

        let sender = self.sender.lock().await;
        Ok(sender.clone())
    }

    async fn receiver(&self) -> Result<Option<Arc<dyn RtpReceiver>>> {
        {
            let pc = self.peer_connection()?;
            let mut peer_connection = pc.core.lock().await;

            let _ = peer_connection
                .rtp_transceiver(self.id)
                .ok_or(Error::ErrRTPTransceiverNotExisted)?;
        }

        let receiver = self.receiver.lock().await;
        Ok(receiver.clone())
    }

    async fn direction(&self) -> Result<RTCRtpTransceiverDirection> {
        let pc = self.peer_connection()?;
        let mut peer_connection = pc.core.lock().await;

        Ok(peer_connection
            .rtp_transceiver(self.id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?
            .direction())
    }

    async fn set_direction(&self, direction: RTCRtpTransceiverDirection) -> Result<()> {
        let pc = self.peer_connection()?;
        let mut peer_connection = pc.core.lock().await;

        peer_connection
            .rtp_transceiver(self.id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?
            .set_direction(direction);

        Ok(())
    }

    async fn current_direction(&self) -> Result<RTCRtpTransceiverDirection> {
        let pc = self.peer_connection()?;
        let mut peer_connection = pc.core.lock().await;

        Ok(peer_connection
            .rtp_transceiver(self.id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?
            .current_direction())
    }

    async fn stop(&self) -> Result<()> {
        let pc = self.peer_connection()?;
        let mut peer_connection = pc.core.lock().await;

        peer_connection
            .rtp_transceiver(self.id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?
            .stop()
    }

    async fn set_codec_preferences(&self, codecs: Vec<RTCRtpCodecParameters>) -> Result<()> {
        let pc = self.peer_connection()?;
        let mut peer_connection = pc.core.lock().await;

        peer_connection
            .rtp_transceiver(self.id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?
            .set_codec_preferences(codecs)
    }
}

// A built-in provider is required: `new_test_peer_connection` builds a real core.
#[cfg(all(test, any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")))]
mod tests {
    use super::*;
    use crate::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
    use crate::peer_connection::new_test_peer_connection;
    use crate::rtp_transceiver::rtp_sender::RtpSenderImpl;
    use crate::runtime::default_runtime;
    use rtc::media_stream::MediaStreamTrack;
    use rtc::peer_connection::RTCPeerConnectionBuilder;
    use rtc::peer_connection::configuration::media_engine::MediaEngine;
    use rtc::rtp_transceiver::rtp_sender::{
        RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    };

    /// A sender whose `get_parameters` fails, as a sender unknown to the core does. `set_sender`
    /// reads only its track and parameters.
    struct FailingSender {
        track: Arc<dyn TrackLocal>,
    }

    impl crate::sealed::Sealed for FailingSender {}

    #[async_trait::async_trait]
    impl RtpSender for FailingSender {
        fn id(&self) -> RTCRtpSenderId {
            unreachable!("not used by set_sender")
        }
        async fn track(&self) -> Arc<dyn TrackLocal> {
            Arc::clone(&self.track)
        }
        async fn get_capabilities(&self, _: RtpCodecKind) -> Result<Option<RTCRtpCapabilities>> {
            unreachable!("not used by set_sender")
        }
        async fn set_parameters(
            &self,
            _: RTCRtpSendParameters,
            _: Option<RTCSetParameterOptions>,
        ) -> Result<()> {
            unreachable!("not used by set_sender")
        }
        async fn get_parameters(&self) -> Result<RTCRtpSendParameters> {
            Err(Error::ErrRTPSenderNotExisted)
        }
        async fn replace_track(&self, _: Arc<dyn TrackLocal>) -> Result<()> {
            unreachable!("not used by set_sender")
        }
        async fn set_streams(&self, _: Vec<MediaStreamId>) -> Result<()> {
            unreachable!("not used by set_sender")
        }
        async fn get_stats(&self, _: Instant) -> Result<RTCStatsReport> {
            unreachable!("not used by set_sender")
        }
        async fn transport(&self) -> Result<Option<Arc<dyn DtlsTransport>>> {
            unreachable!("not used by set_sender")
        }
    }

    /// A transceiver with a sender the core knows. The test core has no codecs, so it is rebuilt
    /// with the defaults and given a VP8 track, as `PeerConnectionImpl::add_track` would.
    async fn core_transceiver(
        inner: &Arc<PeerConnectionRef>,
    ) -> (RTCRtpTransceiverId, MediaStreamTrack) {
        let mut media_engine = MediaEngine::default();
        media_engine
            .register_default_codecs()
            .expect("register default codecs");
        let mut core = inner.core.lock().await;
        *core = RTCPeerConnectionBuilder::new()
            .with_media_engine(media_engine)
            .build(Instant::now())
            .expect("build a core with codecs");

        let track = MediaStreamTrack::new(
            "stream".to_owned(),
            "current".to_owned(),
            "current".to_owned(),
            RtpCodecKind::Video,
            vec![
                RTCRtpEncodingParameters::default()
                    .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(1234))
                    .with_codec(
                        RTCRtpCodec::default()
                            .with_mime_type("video/VP8".to_owned())
                            .with_clock_rate(90000),
                    ),
            ],
        );
        let id: RTCRtpTransceiverId = core
            .add_track(track.clone())
            .expect("add a video track to the core")
            .into();
        (id, track)
    }

    fn same_sender(a: &Arc<dyn RtpSender>, b: &Arc<dyn RtpSender>) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
    }

    // Replacing a sender used to unbind the current one before asking the new one for its
    // parameters, and then dropped the new one silently when that failed: the transceiver was
    // left with no sender, its track's RTCP channel removed, while the caller saw success.
    #[test]
    fn a_failing_new_sender_leaves_the_current_one_in_place() {
        let rt = default_runtime().expect("test requires a runtime feature");
        rt.block_on(Box::pin(async {
            let (inner, _driver_event_rx) = new_test_peer_connection().await;
            let (id, track) = core_transceiver(&inner).await;
            let transceiver = RtpTransceiverImpl::new(id, Arc::clone(&inner));

            let current: Arc<dyn RtpSender> = Arc::new(RtpSenderImpl::new(
                id.into(),
                Arc::clone(&inner),
                Arc::new(TrackLocalStaticRTP::new(track)),
            ));
            transceiver
                .set_sender(Some(Arc::clone(&current)))
                .await
                .expect("attach a sender the core knows");
            let current_track_id = current.track().await.track_id().await;

            let failing: Arc<dyn RtpSender> = Arc::new(FailingSender {
                track: Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
                    "stream".to_owned(),
                    "failing".to_owned(),
                    "failing".to_owned(),
                    RtpCodecKind::Video,
                    vec![],
                ))),
            });
            let err = transceiver
                .set_sender(Some(failing))
                .await
                .expect_err("a sender whose parameters cannot be read must be reported");
            assert!(
                matches!(err, Error::ErrRTPSenderNotExisted),
                "unexpected error: {err:?}"
            );

            let kept = transceiver
                .sender
                .lock()
                .await
                .clone()
                .expect("the transceiver must keep its current sender");
            assert!(
                same_sender(&kept, &current),
                "the current sender was replaced"
            );
            assert!(
                inner
                    .track_local_events_tx
                    .lock()
                    .await
                    .contains_key(&current_track_id),
                "the current track's RTCP feedback channel must stay wired"
            );
        }));
    }

    // The back-reference is `Weak` (webrtc#906): once the connection is gone, attaching or
    // detaching a sender is an error rather than a silent no-op.
    #[test]
    fn set_sender_reports_a_connection_that_is_gone() {
        let rt = default_runtime().expect("test requires a runtime feature");
        rt.block_on(Box::pin(async {
            let (inner, driver_event_rx) = new_test_peer_connection().await;
            let (id, _) = core_transceiver(&inner).await;
            let transceiver = RtpTransceiverImpl::new(id, Arc::clone(&inner));
            drop(driver_event_rx);
            drop(inner);

            let err = transceiver
                .set_sender(None)
                .await
                .expect_err("the connection is gone");
            assert!(
                matches!(err, Error::ErrConnectionClosed),
                "unexpected error: {err:?}"
            );
        }));
    }
}
