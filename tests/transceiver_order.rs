//! `get_transceivers`, `get_senders` and `get_receivers` list what they return in the order the
//! transceivers were added (webrtc#1026; W3C webrtc-pc, "CollectTransceivers"), and a transceiver
//! stays usable when the rollback of a remote offer removes one that was added before it.

use std::sync::Arc;
use std::time::Duration;

use rtc::media_stream::MediaStreamTrack;
use rtc::rtp;
use rtc::rtp_transceiver::RTCRtpTransceiverId;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCIceGatheringState, RTCSessionDescription,
};
use webrtc::runtime::{Receiver, Sender, channel};

mod common;
use common::{block_on, sleep, timeout};

struct Handler {
    gathered_tx: Sender<()>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered_tx.try_send(());
        }
    }
}

async fn peer() -> impl PeerConnection {
    peer_and_gathered().await.0
}

/// A peer, and a channel that tells when it has gathered its candidates.
async fn peer_and_gathered() -> (impl PeerConnection, Receiver<()>) {
    let (gathered_tx, gathered_rx) = channel(1);
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
    let pc = PeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .with_handler(Arc::new(Handler { gathered_tx }))
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await
        .unwrap();
    (pc, gathered_rx)
}

fn video_track(ssrc: u32) -> Arc<dyn TrackLocal> {
    Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "stream".to_owned(),
        format!("track-{ssrc}"),
        "label".to_owned(),
        RtpCodecKind::Video,
        vec![
            RTCRtpEncodingParameters::default()
                .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(ssrc))
                .with_codec(
                    RTCRtpCodec::default()
                        .with_mime_type("video/VP8".to_owned())
                        .with_clock_rate(90000),
                ),
        ],
    )))
}

#[test]
fn transceivers_and_senders_are_listed_in_the_order_they_were_added() {
    block_on(async {
        let pc = peer().await;
        let mut transceivers = vec![];
        let mut senders = vec![];
        // Enough that a random order has a chance of 1 in 10! to be the right one.
        for ssrc in 1..=10 {
            // `add_track` would use a transceiver without a sender, so those are of another kind.
            if ssrc % 2 == 0 {
                let transceiver = pc
                    .add_transceiver_from_kind(RtpCodecKind::Audio, None)
                    .await
                    .unwrap();
                transceivers.push(transceiver.id());
            } else {
                let sender = pc.add_track(video_track(ssrc)).await.unwrap();
                transceivers.push(sender.id().into());
                senders.push(sender.id());
            }
        }

        let listed = pc.get_transceivers().await;
        let listed: Vec<_> = listed.iter().map(|t| t.id()).collect();
        assert_eq!(listed, transceivers);
        let listed = pc.get_senders().await;
        let listed: Vec<_> = listed.iter().map(|sender| sender.id()).collect();
        assert_eq!(listed, senders);

        pc.close().await.unwrap();
    });
}

/// A receiver is listed once its track has opened, so this needs media.
#[test]
fn receivers_are_listed_in_the_order_they_were_added() {
    const TRACKS: u32 = 6;
    block_on(async {
        let (offerer, mut offerer_gathered) = peer_and_gathered().await;
        let (answerer, mut answerer_gathered) = peer_and_gathered().await;
        let tracks: Vec<_> = (1..=TRACKS).map(video_track).collect();
        for track in &tracks {
            offerer.add_track(Arc::clone(track)).await.unwrap();
        }

        let offer = offerer.create_offer(None).await.unwrap();
        offerer.set_local_description(offer).await.unwrap();
        timeout(Duration::from_secs(5), offerer_gathered.recv())
            .await
            .expect("the offerer gathers");
        let offer = offerer.local_description().await.unwrap();
        answerer.set_remote_description(offer).await.unwrap();
        let answer = answerer.create_answer(None).await.unwrap();
        answerer.set_local_description(answer).await.unwrap();
        timeout(Duration::from_secs(5), answerer_gathered.recv())
            .await
            .expect("the answerer gathers");
        let answer = answerer.local_description().await.unwrap();
        offerer.set_remote_description(answer).await.unwrap();

        // The last track first, so that the order the tracks open in is not the expected one.
        let mut sequence_number = 0;
        let receivers = timeout(Duration::from_secs(10), async {
            loop {
                for (ssrc, track) in (1..=TRACKS).rev().zip(tracks.iter().rev()) {
                    let header = rtp::header::Header::default()
                        .with_version(2)
                        .with_payload_type(96)
                        .with_sequence_number(sequence_number)
                        .with_ssrc(ssrc);
                    let payload = vec![0x10, 0x00].into();
                    // Fails until the connection is up.
                    let _ = track
                        .write_rtp(rtp::packet::Packet::new(header, payload))
                        .await;
                }
                sequence_number += 1;
                sleep(Duration::from_millis(20)).await;
                let receivers = answerer.get_receivers().await;
                if receivers.len() == tracks.len() {
                    return receivers;
                }
            }
        })
        .await
        .expect("every track opens");

        let listed: Vec<_> = receivers.iter().map(|receiver| receiver.id()).collect();
        let transceivers = answerer.get_transceivers().await;
        let expected: Vec<_> = transceivers.iter().map(|t| t.id().into()).collect();
        assert_eq!(listed, expected);
        let mut mids = vec![];
        for transceiver in &transceivers {
            mids.push(transceiver.mid().await.unwrap().unwrap());
        }
        let in_offer: Vec<_> = (0..TRACKS).map(|mid| mid.to_string()).collect();
        assert_eq!(mids, in_offer);

        offerer.close().await.unwrap();
        answerer.close().await.unwrap();
    });
}

#[test]
fn rollback_of_a_remote_offer_keeps_a_transceiver_added_after_it() {
    block_on(async {
        let remote = peer().await;
        remote
            .add_transceiver_from_kind(RtpCodecKind::Audio, None)
            .await
            .unwrap();
        let offer = remote.create_offer(None).await.unwrap();

        let pc = peer().await;
        let first = pc.add_track(video_track(1)).await.unwrap();
        pc.set_remote_description(offer).await.unwrap();
        let created_by_offer = pc.get_transceivers().await.pop().unwrap();
        assert_ne!(created_by_offer.id(), RTCRtpTransceiverId::from(first.id()));
        let last = pc
            .add_transceiver_from_track(video_track(2), None)
            .await
            .unwrap();
        let last_sender = last.sender().await.unwrap().unwrap();

        pc.set_remote_description(RTCSessionDescription::rollback(None).unwrap())
            .await
            .unwrap();

        let listed = pc.get_transceivers().await;
        let listed: Vec<_> = listed.iter().map(|t| t.id()).collect();
        assert_eq!(listed, [first.id().into(), last.id()]);
        let listed = pc.get_senders().await;
        let listed: Vec<_> = listed.iter().map(|sender| sender.id()).collect();
        assert_eq!(listed, [first.id(), last_sender.id()]);

        // The handles from before the rollback.
        last.direction().await.expect("the transceiver is there");
        last_sender
            .get_parameters()
            .await
            .expect("the sender is there");
        last_sender
            .replace_track(video_track(2))
            .await
            .expect("the sender can replace its track");
        assert!(created_by_offer.direction().await.is_err());

        remote.close().await.unwrap();
        pc.close().await.unwrap();
    });
}
