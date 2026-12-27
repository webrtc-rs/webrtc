//! `direction`, `set_direction` and `current_direction` of a transceiver from its creation to its
//! end (W3C webrtc-pc, RTCRtpTransceiver).

use std::sync::Arc;
use std::time::Duration;

use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_VP8};
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use webrtc::error::Error;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
};
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection::*, RTCRtpTransceiverInit};

mod common;
use common::{block_on, timeout};

struct Handler;

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {}

async fn peer() -> impl PeerConnection {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
    peer_with(media_engine).await
}

async fn peer_with(media_engine: MediaEngine) -> impl PeerConnection {
    PeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .with_handler(Arc::new(Handler))
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await
        .unwrap()
}

#[test]
fn directions_of_a_transceiver_from_its_creation_to_its_end() {
    block_on(async {
        let (a, b) = (peer().await, peer().await);
        let track = TrackLocalStaticRTP::new(MediaStreamTrack::new(
            "stream".to_owned(),
            "track".to_owned(),
            "label".to_owned(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters::default()],
        ));
        let init = RTCRtpTransceiverInit::default().with_direction(Sendonly);
        let transceiver = a
            .add_transceiver_from_track(Arc::new(track), Some(init))
            .await
            .unwrap();
        assert_eq!(transceiver.mid().await, Ok(None));
        assert_eq!(transceiver.direction().await, Ok(Sendonly));
        assert_eq!(transceiver.current_direction().await, Ok(None));
        assert_eq!(
            transceiver.set_direction(Stopped).await,
            Err(Error::ErrInvalidDirection)
        );
        assert_eq!(transceiver.direction().await, Ok(Sendonly));

        let offer = a.create_offer(None).await.unwrap();
        a.set_local_description(offer.clone()).await.unwrap();
        assert_eq!(transceiver.mid().await, Ok(Some("0".to_owned())));
        assert_eq!(transceiver.current_direction().await, Ok(None));
        b.set_remote_description(offer).await.unwrap();
        let answer = b.create_answer(None).await.unwrap();
        b.set_local_description(answer.clone()).await.unwrap();
        a.set_remote_description(answer).await.unwrap();
        assert_eq!(transceiver.current_direction().await, Ok(Some(Sendonly)));

        transceiver.stop().await.unwrap();
        assert_eq!(transceiver.direction().await, Ok(Stopped));
        assert_eq!(transceiver.current_direction().await, Ok(Some(Inactive)));
        for direction in [Sendrecv, Stopped] {
            assert_eq!(
                transceiver.set_direction(direction).await,
                Err(Error::InvalidStateError)
            );
        }

        // The offer that rejects the section stops the transceiver of the other side.
        let remote = b.get_transceivers().await.remove(0);
        assert_eq!(remote.current_direction().await, Ok(Some(Recvonly)));
        let offer = a.create_offer(None).await.unwrap();
        a.set_local_description(offer.clone()).await.unwrap();
        b.set_remote_description(offer).await.unwrap();
        assert_eq!(remote.direction().await, Ok(Stopped));
        assert_eq!(remote.current_direction().await, Ok(Some(Stopped)));

        a.close().await.unwrap();
        b.close().await.unwrap();
    });
}

/// Applies an offer of `offerer` and the answer of `answerer` to both.
async fn negotiate(offerer: &impl PeerConnection, answerer: &impl PeerConnection) {
    let offer = offerer.create_offer(None).await.unwrap();
    offerer.set_local_description(offer.clone()).await.unwrap();
    answerer.set_remote_description(offer).await.unwrap();
    let answer = answerer.create_answer(None).await.unwrap();
    answerer
        .set_local_description(answer.clone())
        .await
        .unwrap();
    offerer.set_remote_description(answer).await.unwrap();
}

fn vp8_track() -> Arc<TrackLocalStaticRTP> {
    let codec = RTCRtpCodec::default()
        .with_mime_type(MIME_TYPE_VP8.to_owned())
        .with_clock_rate(90000);
    Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "stream".to_owned(),
        "track".to_owned(),
        "label".to_owned(),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters::default().with_codec(codec)],
    )))
}

/// The track can no longer write, and a task that waits for its next event ends.
async fn assert_unbound(track: &TrackLocalStaticRTP) {
    assert!(track.write_rtp(Default::default()).await.is_err());
    assert!(track.write_rtcp(vec![]).await.is_err());
    let extended = track.write_rtp_with_extensions(Default::default(), &[]);
    assert!(extended.await.is_err());
    let event = timeout(Duration::from_secs(5), track.poll())
        .await
        .expect("the event stream of the track ends");
    assert!(event.is_none());
}

#[test]
fn track_is_unbound_when_its_transceiver_stops() {
    block_on(async {
        // Stopped by the application. The track can be added again, and a later description
        // leaves that binding alone.
        let (a, b) = (peer().await, peer().await);
        let track = vp8_track();
        a.add_track(track.clone()).await.unwrap();
        negotiate(&a, &b).await;
        track.write_rtp(Default::default()).await.unwrap();
        a.get_transceivers().await[0].stop().await.unwrap();
        assert_unbound(&track).await;
        a.add_track(track.clone()).await.unwrap();
        negotiate(&a, &b).await;
        track.write_rtp(Default::default()).await.unwrap();

        // Stopped by the remote side.
        let (a, b) = (peer().await, peer().await);
        let track = vp8_track();
        a.add_track(track.clone()).await.unwrap();
        negotiate(&a, &b).await;
        track.write_rtp(Default::default()).await.unwrap();
        b.get_transceivers().await[0].stop().await.unwrap();
        negotiate(&b, &a).await;
        assert_unbound(&track).await;

        // Rejected by the answer, as the remote side has none of the codecs.
        let mut h264_only = MediaEngine::default();
        let h264 = RTCRtpCodec::default()
            .with_mime_type(MIME_TYPE_H264.to_owned())
            .with_clock_rate(90000);
        h264_only
            .register_codec(
                RTCRtpCodecParameters::default()
                    .with_rtp_codec(h264)
                    .with_payload_type(102),
                RtpCodecKind::Video,
            )
            .unwrap();
        let mut vp8_only = MediaEngine::default();
        let vp8 = RTCRtpCodec::default()
            .with_mime_type(MIME_TYPE_VP8.to_owned())
            .with_clock_rate(90000);
        vp8_only
            .register_codec(
                RTCRtpCodecParameters::default()
                    .with_rtp_codec(vp8)
                    .with_payload_type(96),
                RtpCodecKind::Video,
            )
            .unwrap();
        let (a, b) = (peer_with(vp8_only).await, peer_with(h264_only).await);
        let track = vp8_track();
        a.add_track(track.clone()).await.unwrap();
        negotiate(&a, &b).await;
        assert_unbound(&track).await;
    });
}

/// A track belongs to the sender that it was added to last. What happens to the one before does not
/// unbind it.
#[test]
fn track_stays_with_its_new_sender_when_the_old_one_ends() {
    block_on(async {
        let bound = async |track: &TrackLocalStaticRTP| {
            track.write_rtp(Default::default()).await.unwrap();
            let event = timeout(Duration::from_millis(20), track.poll()).await;
            assert!(event.is_err(), "the event stream goes on");
        };

        // The replacement is there before the old transceiver stops.
        let (a, b) = (peer().await, peer().await);
        let track = vp8_track();
        let old = a.add_track(track.clone()).await.unwrap();
        negotiate(&a, &b).await;
        a.add_transceiver_from_track(track.clone(), None)
            .await
            .unwrap();
        a.get_transceivers().await[0].stop().await.unwrap();
        bound(&track).await;
        // The old sender goes as well, before the negotiation and after it.
        a.remove_track(&old).await.unwrap();
        bound(&track).await;
        negotiate(&a, &b).await;
        assert_eq!(a.get_transceivers().await.len(), 1);
        a.remove_track(&old).await.unwrap();
        bound(&track).await;

        // A sender in another connection takes the track from a task that polls it.
        let c = peer().await;
        let old = a.get_senders().await.remove(0);
        let added = timeout(Duration::from_secs(5), c.add_track(track.clone()));
        let polled = timeout(Duration::from_secs(5), track.poll());
        let (event, added) = futures::join!(polled, added);
        assert!(event.expect("the event stream ends").is_none());
        added.expect("not held up").unwrap();
        a.remove_track(&old).await.unwrap();
        bound(&track).await;
        c.get_transceivers().await[0].stop().await.unwrap();
        assert_unbound(&track).await;

        // The senders of two connections may have the same id.
        let (e, f) = (peer().await, peer().await);
        let shared = vp8_track();
        let old = e.add_track(shared.clone()).await.unwrap();
        let new = f.add_track(shared.clone()).await.unwrap();
        assert_eq!(old.id(), new.id());
        e.remove_track(&old).await.unwrap();
        bound(&shared).await;

        // Another track with the same id is not the same track.
        let d = peer().await;
        let (first, second) = (vp8_track(), vp8_track());
        d.add_track(first.clone()).await.unwrap();
        d.add_track(second.clone()).await.unwrap();
        d.get_transceivers().await[0].stop().await.unwrap();
        assert_unbound(&first).await;
        bound(&second).await;
    });
}
