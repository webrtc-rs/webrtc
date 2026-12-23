//! `direction`, `set_direction` and `current_direction` of a transceiver from its creation to its
//! end (W3C webrtc-pc, RTCRtpTransceiver).

use std::sync::Arc;

use rtc::media_stream::MediaStreamTrack;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpEncodingParameters, RtpCodecKind};
use webrtc::error::Error;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
};
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection::*, RTCRtpTransceiverInit};

mod common;
use common::block_on;

struct Handler;

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {}

async fn peer() -> impl PeerConnection {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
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
