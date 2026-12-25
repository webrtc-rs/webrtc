use std::sync::Arc;

use bytes::Bytes;
use dtls::extension::extension_use_srtp::SrtpProtectionProfile;
use interceptor::registry::Registry;
use media::Sample;
use portable_atomic::AtomicU32;
use tokio::time::Duration;
use util::vnet::net::{Net, NetConfig};
use util::vnet::router::{Router, RouterConfig};
use waitgroup::WaitGroup;

use super::*;
use crate::api::interceptor_registry::register_default_interceptors;
use crate::api::media_engine::{MediaEngine, MIME_TYPE_VP8};
use crate::api::APIBuilder;
use crate::ice_transport::ice_candidate_pair::RTCIceCandidatePair;
use crate::ice_transport::ice_server::RTCIceServer;
use crate::peer_connection::configuration::RTCConfiguration;
use crate::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use crate::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use crate::stats::StatsReportType;
use crate::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use crate::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use crate::Error;

pub(crate) async fn create_vnet_pair(
) -> Result<(RTCPeerConnection, RTCPeerConnection, Arc<Mutex<Router>>)> {
    // Create a root router
    let wan = Arc::new(Mutex::new(Router::new(RouterConfig {
        cidr: "1.2.3.0/24".to_owned(),
        ..Default::default()
    })?));

    // Create a network interface for offerer
    let offer_vnet = Arc::new(Net::new(Some(NetConfig {
        static_ips: vec!["1.2.3.4".to_owned()],
        ..Default::default()
    })));

    // Add the network interface to the router
    let nic = offer_vnet.get_nic()?;
    {
        let mut w = wan.lock().await;
        w.add_net(Arc::clone(&nic)).await?;
    }
    {
        let n = nic.lock().await;
        n.set_router(Arc::clone(&wan)).await?;
    }

    let mut offer_setting_engine = SettingEngine::default();
    offer_setting_engine.set_vnet(Some(offer_vnet));
    offer_setting_engine.set_ice_timeouts(
        Some(Duration::from_secs(1)),
        Some(Duration::from_secs(1)),
        Some(Duration::from_millis(200)),
    );

    // Create a network interface for answerer
    let answer_vnet = Arc::new(Net::new(Some(NetConfig {
        static_ips: vec!["1.2.3.5".to_owned()],
        ..Default::default()
    })));

    // Add the network interface to the router
    let nic = answer_vnet.get_nic()?;
    {
        let mut w = wan.lock().await;
        w.add_net(Arc::clone(&nic)).await?;
    }
    {
        let n = nic.lock().await;
        n.set_router(Arc::clone(&wan)).await?;
    }

    let mut answer_setting_engine = SettingEngine::default();
    answer_setting_engine.set_vnet(Some(answer_vnet));
    answer_setting_engine.set_ice_timeouts(
        Some(Duration::from_secs(1)),
        Some(Duration::from_secs(1)),
        Some(Duration::from_millis(200)),
    );

    // Start the virtual network by calling Start() on the root router
    {
        let mut w = wan.lock().await;
        w.start().await?;
    }

    let mut offer_media_engine = MediaEngine::default();
    offer_media_engine.register_default_codecs()?;
    let offer_peer_connection = APIBuilder::new()
        .with_setting_engine(offer_setting_engine)
        .with_media_engine(offer_media_engine)
        .build()
        .new_peer_connection(RTCConfiguration::default())
        .await?;

    let mut answer_media_engine = MediaEngine::default();
    answer_media_engine.register_default_codecs()?;
    let answer_peer_connection = APIBuilder::new()
        .with_setting_engine(answer_setting_engine)
        .with_media_engine(answer_media_engine)
        .build()
        .new_peer_connection(RTCConfiguration::default())
        .await?;

    Ok((offer_peer_connection, answer_peer_connection, wan))
}

/// new_pair creates two new peer connections (an offerer and an answerer)
/// *without* using an api (i.e. using the default settings).
pub(crate) async fn new_pair(api: &API) -> Result<(RTCPeerConnection, RTCPeerConnection)> {
    let pca = api.new_peer_connection(RTCConfiguration::default()).await?;
    let pcb = api.new_peer_connection(RTCConfiguration::default()).await?;

    Ok((pca, pcb))
}

pub(crate) async fn signal_pair(
    pc_offer: &mut RTCPeerConnection,
    pc_answer: &mut RTCPeerConnection,
) -> Result<()> {
    // Note(albrow): We need to create a data channel in order to trigger ICE
    // candidate gathering in the background for the JavaScript/Wasm bindings. If
    // we don't do this, the complete offer including ICE candidates will never be
    // generated.
    pc_offer
        .create_data_channel("initial_data_channel", None)
        .await?;

    let offer = pc_offer.create_offer(None).await?;

    let mut offer_gathering_complete = pc_offer.gathering_complete_promise().await;
    pc_offer.set_local_description(offer).await?;

    let _ = offer_gathering_complete.recv().await;

    pc_answer
        .set_remote_description(
            pc_offer
                .local_description()
                .await
                .ok_or(Error::new("non local description".to_owned()))?,
        )
        .await?;

    let answer = pc_answer.create_answer(None).await?;

    let mut answer_gathering_complete = pc_answer.gathering_complete_promise().await;
    pc_answer.set_local_description(answer).await?;

    let _ = answer_gathering_complete.recv().await;

    pc_offer
        .set_remote_description(
            pc_answer
                .local_description()
                .await
                .ok_or(Error::new("non local description".to_owned()))?,
        )
        .await
}

pub(crate) async fn close_pair_now(pc1: &RTCPeerConnection, pc2: &RTCPeerConnection) {
    let mut fail = false;
    if let Err(err) = pc1.close().await {
        log::error!("Failed to close PeerConnection: {err}");
        fail = true;
    }
    if let Err(err) = pc2.close().await {
        log::error!("Failed to close PeerConnection: {err}");
        fail = true;
    }

    assert!(!fail);
}

pub(crate) async fn close_pair(
    pc1: &RTCPeerConnection,
    pc2: &RTCPeerConnection,
    mut done_rx: mpsc::Receiver<()>,
) {
    let timeout = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(timeout);

    tokio::select! {
        _ = timeout.as_mut() =>{
            panic!("close_pair timed out waiting for done signal");
        }
        _ = done_rx.recv() =>{
            close_pair_now(pc1, pc2).await;
        }
    }
}

/*
func offerMediaHasDirection(offer SessionDescription, kind RTPCodecType, direction RTPTransceiverDirection) bool {
    parsed := &sdp.SessionDescription{}
    if err := parsed.Unmarshal([]byte(offer.SDP)); err != nil {
        return false
    }

    for _, media := range parsed.MediaDescriptions {
        if media.MediaName.Media == kind.String() {
            _, exists := media.Attribute(direction.String())
            return exists
        }
    }
    return false
}*/

pub(crate) async fn send_video_until_done(
    mut done_rx: mpsc::Receiver<()>,
    tracks: Vec<Arc<TrackLocalStaticSample>>,
    data: Bytes,
    max_sends: Option<usize>,
) -> bool {
    let mut sends = 0;

    loop {
        let timeout = tokio::time::sleep(Duration::from_millis(20));
        tokio::pin!(timeout);

        tokio::select! {
            biased;

            _ = done_rx.recv() =>{
                log::debug!("sendVideoUntilDone received done");
                return false;
            }

            _ = timeout.as_mut() =>{
                if max_sends.map(|s| sends >= s).unwrap_or(false) {
                    continue;
                }

                log::debug!("sendVideoUntilDone timeout");
                for track in &tracks {
                    log::debug!("sendVideoUntilDone track.WriteSample");
                    let result = track.write_sample(&Sample{
                        data: data.clone(),
                        duration: Duration::from_secs(1),
                        ..Default::default()
                    }).await;
                    assert!(result.is_ok());
                    sends += 1;
                }
            }
        }
    }
}

pub(crate) async fn until_connection_state(
    pc: &mut RTCPeerConnection,
    wg: &WaitGroup,
    state: RTCPeerConnectionState,
) {
    let w = Arc::new(Mutex::new(Some(wg.worker())));
    pc.on_peer_connection_state_change(Box::new(move |pcs: RTCPeerConnectionState| {
        let w2 = Arc::clone(&w);
        Box::pin(async move {
            if pcs == state {
                let mut worker = w2.lock().await;
                worker.take();
            }
        })
    }));
}

#[tokio::test]
async fn test_get_stats() -> Result<()> {
    let mut m = MediaEngine::default();
    m.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(m).build();

    let (mut pc_offer, mut pc_answer) = new_pair(&api).await?;

    let (ice_complete_tx, mut ice_complete_rx) = mpsc::channel::<()>(1);
    let ice_complete_tx = Arc::new(Mutex::new(Some(ice_complete_tx)));
    pc_answer.on_ice_connection_state_change(Box::new(move |ice_state: RTCIceConnectionState| {
        let ice_complete_tx2 = Arc::clone(&ice_complete_tx);
        Box::pin(async move {
            if ice_state == RTCIceConnectionState::Connected {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let mut done = ice_complete_tx2.lock().await;
                done.take();
            }
        })
    }));

    let sender_called_candidate_change = Arc::new(AtomicU32::new(0));
    let sender_called_candidate_change2 = Arc::clone(&sender_called_candidate_change);
    pc_offer
        .sctp()
        .transport()
        .ice_transport()
        .on_selected_candidate_pair_change(Box::new(move |_: RTCIceCandidatePair| {
            sender_called_candidate_change2.store(1, Ordering::SeqCst);
            Box::pin(async {})
        }));
    let track = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_VP8.to_owned(),
            ..Default::default()
        },
        "video".to_owned(),
        "webrtc-rs".to_owned(),
    ));
    pc_offer
        .add_track(track.clone())
        .await
        .expect("Failed to add track");
    let (packet_tx, packet_rx) = mpsc::channel(1);

    pc_answer.on_track(Box::new(move |track, _, _| {
        let packet_tx = packet_tx.clone();
        tokio::spawn(async move {
            while let Ok((pkt, _)) = track.read_rtp().await {
                dbg!(&pkt);
                let last = pkt.payload[pkt.payload.len() - 1];

                if last == 0xAA {
                    let _ = packet_tx.send(()).await;
                    break;
                }
            }
        });

        Box::pin(async move {})
    }));

    signal_pair(&mut pc_offer, &mut pc_answer).await?;

    let _ = ice_complete_rx.recv().await;
    send_video_until_done(
        packet_rx,
        vec![track],
        Bytes::from_static(b"\xDE\xAD\xBE\xEF\xAA"),
        Some(1),
    )
    .await;

    let offer_stats = pc_offer.get_stats().await;
    assert!(!offer_stats.reports.is_empty());

    match offer_stats.reports.get("ice_transport") {
        Some(StatsReportType::Transport(ice_transport_stats)) => {
            assert!(ice_transport_stats.bytes_received > 0);
            assert!(ice_transport_stats.bytes_sent > 0);
        }
        Some(_other) => panic!("found the wrong type"),
        None => panic!("missed it"),
    }
    let outbound_stats = offer_stats
        .reports
        .values()
        .find_map(|v| match v {
            StatsReportType::OutboundRTP(d) => Some(d),
            _ => None,
        })
        .expect("Should have produced an RTP Outbound stat");
    assert_eq!(outbound_stats.packets_sent, 1);
    assert_eq!(outbound_stats.kind, "video");
    assert_eq!(outbound_stats.bytes_sent, 8);
    assert_eq!(outbound_stats.header_bytes_sent, 12);

    let answer_stats = pc_answer.get_stats().await;
    let inbound_stats = answer_stats
        .reports
        .values()
        .find_map(|v| match v {
            StatsReportType::InboundRTP(d) => Some(d),
            _ => None,
        })
        .expect("Should have produced an RTP inbound stat");
    assert_eq!(inbound_stats.packets_received, 1);
    assert_eq!(inbound_stats.kind, "video");
    assert_eq!(inbound_stats.bytes_received, 8);
    assert_eq!(inbound_stats.header_bytes_received, 12);

    close_pair_now(&pc_offer, &pc_answer).await;

    Ok(())
}

#[tokio::test]
async fn test_peer_connection_close_is_send() -> Result<()> {
    let handle = tokio::spawn(async move { peer().await });
    tokio::join!(handle).0.unwrap()
}

#[tokio::test]
async fn test_set_get_configuration() {
    // initialize MediaEngine and InterceptorRegistry
    let media_engine = MediaEngine::default();
    let registry = Registry::default();

    // create API instance
    let api = APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .build();

    // create configuration
    let initial_config = RTCConfiguration {
        ice_servers: vec![RTCIceServer {
            urls: vec!["stun:stun.l.google.com:19302".to_string()],
            username: "".to_string(),
            credential: "".to_string(),
        }],
        ..Default::default()
    };

    // create RTCPeerConnection instance
    let peer = Arc::new(
        api.new_peer_connection(initial_config.clone())
            .await
            .expect("Failed to create RTCPeerConnection"),
    );

    // get configuration and println
    let config_before = peer.get_configuration().await;
    println!("Initial ICE Servers: {:?}", config_before.ice_servers);
    println!(
        "Initial ICE Transport Policy: {:?}",
        config_before.ice_transport_policy
    );
    println!("Initial Bundle Policy: {:?}", config_before.bundle_policy);
    println!(
        "Initial RTCP Mux Policy: {:?}",
        config_before.rtcp_mux_policy
    );
    println!("Initial Peer Identity: {:?}", config_before.peer_identity);
    println!("Initial Certificates: {:?}", config_before.certificates);
    println!(
        "Initial ICE Candidate Pool Size: {:?}",
        config_before.ice_candidate_pool_size
    );

    // create new configuration
    let new_config = RTCConfiguration {
        ice_servers: vec![RTCIceServer {
            urls: vec![
                "turn:turn.22333.fun".to_string(),
                "turn:cn.22333.fun".to_string(),
            ],
            username: "live777".to_string(),
            credential: "live777".to_string(),
        }],
        ..Default::default()
    };

    // set new configuration
    peer.set_configuration(new_config.clone())
        .await
        .expect("Failed to set configuration");

    // get new configuration and println
    let updated_config = peer.get_configuration().await;
    println!("Updated ICE Servers: {:?}", updated_config.ice_servers);
    println!(
        "Updated ICE Transport Policy: {:?}",
        updated_config.ice_transport_policy
    );
    println!("Updated Bundle Policy: {:?}", updated_config.bundle_policy);
    println!(
        "Updated RTCP Mux Policy: {:?}",
        updated_config.rtcp_mux_policy
    );
    println!("Updated Peer Identity: {:?}", updated_config.peer_identity);
    println!("Updated Certificates: {:?}", updated_config.certificates);
    println!(
        "Updated ICE Candidate Pool Size: {:?}",
        updated_config.ice_candidate_pool_size
    );

    // verify
    assert_eq!(updated_config.ice_servers, new_config.ice_servers);
}

async fn peer() -> Result<()> {
    let mut m = MediaEngine::default();
    m.register_default_codecs()?;
    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut m)?;
    let api = APIBuilder::new()
        .with_media_engine(m)
        .with_interceptor_registry(registry)
        .build();

    let config = RTCConfiguration {
        ice_servers: vec![RTCIceServer {
            urls: vec!["stun:stun.l.google.com:19302".to_owned()],
            ..Default::default()
        }],
        ..Default::default()
    };

    let peer_connection = Arc::new(api.new_peer_connection(config).await?);

    let offer = peer_connection.create_offer(None).await?;
    let mut gather_complete = peer_connection.gathering_complete_promise().await;
    peer_connection.set_local_description(offer).await?;
    let _ = gather_complete.recv().await;

    if peer_connection.local_description().await.is_some() {
        //TODO?
    }

    peer_connection.close().await?;

    Ok(())
}

pub(crate) fn on_connected() -> (OnPeerConnectionStateChangeHdlrFn, mpsc::Receiver<()>) {
    let (done_tx, done_rx) = mpsc::channel::<()>(1);
    let done_tx = Arc::new(Mutex::new(Some(done_tx)));
    let hdlr_fn: OnPeerConnectionStateChangeHdlrFn =
        Box::new(move |state: RTCPeerConnectionState| {
            let done_tx_clone = Arc::clone(&done_tx);
            Box::pin(async move {
                if state == RTCPeerConnectionState::Connected {
                    let mut tx = done_tx_clone.lock().await;
                    tx.take();
                }
            })
        });
    (hdlr_fn, done_rx)
}

// Everytime we receive a new SSRC we probe it and try to determine the proper way to handle it.
// In most cases a Track explicitly declares a SSRC and a OnTrack is fired. In two cases we don't
// know the SSRC ahead of time
// * Undeclared SSRC in a single media section
// * Simulcast
//
// The Undeclared SSRC processing code would run before Simulcast. If a Simulcast Offer/Answer only
// contained one Media Section we would never fire the OnTrack. We would assume it was a failed
// Undeclared SSRC processing. This test asserts that we properly handled this.
#[tokio::test]
async fn test_peer_connection_simulcast_no_data_channel() -> Result<()> {
    let mut m = MediaEngine::default();
    for ext in [
        ::sdp::extmap::SDES_MID_URI,
        ::sdp::extmap::SDES_RTP_STREAM_ID_URI,
    ] {
        m.register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: ext.to_owned(),
            },
            RTPCodecType::Video,
            None,
        )?;
    }
    m.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(m).build();

    let (mut pc_send, mut pc_recv) = new_pair(&api).await?;
    let (send_notifier, mut send_connected) = on_connected();
    let (recv_notifier, mut recv_connected) = on_connected();
    pc_send.on_peer_connection_state_change(send_notifier);
    pc_recv.on_peer_connection_state_change(recv_notifier);
    let (track_tx, mut track_rx) = mpsc::unbounded_channel();
    pc_recv.on_track(Box::new(move |t, _, _| {
        let rid = t.rid().to_owned();
        let _ = track_tx.send(rid);
        Box::pin(async move {})
    }));

    let id = "video";
    let stream_id = "webrtc-rs";
    let track = Arc::new(TrackLocalStaticRTP::new_with_rid(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_VP8.to_owned(),
            ..Default::default()
        },
        id.to_owned(),
        "a".to_owned(),
        stream_id.to_owned(),
    ));
    let track_a = Arc::clone(&track);
    let transceiver = pc_send.add_transceiver_from_track(track, None).await?;
    let sender = transceiver.sender().await;

    let track = Arc::new(TrackLocalStaticRTP::new_with_rid(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_VP8.to_owned(),
            ..Default::default()
        },
        id.to_owned(),
        "b".to_owned(),
        stream_id.to_owned(),
    ));
    let track_b = Arc::clone(&track);
    sender.add_encoding(track).await?;

    let track = Arc::new(TrackLocalStaticRTP::new_with_rid(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_VP8.to_owned(),
            ..Default::default()
        },
        id.to_owned(),
        "c".to_owned(),
        stream_id.to_owned(),
    ));
    let track_c = Arc::clone(&track);
    sender.add_encoding(track).await?;

    // signaling
    signal_pair(&mut pc_send, &mut pc_recv).await?;
    let _ = send_connected.recv().await;
    let _ = recv_connected.recv().await;

    for sequence_number in [0; 100] {
        let pkt = rtp::packet::Packet {
            header: rtp::header::Header {
                version: 2,
                sequence_number,
                payload_type: 96,
                ..Default::default()
            },
            payload: Bytes::from_static(&[0; 2]),
        };

        track_a.write_rtp_with_extensions(&pkt, &[]).await?;
        track_b.write_rtp_with_extensions(&pkt, &[]).await?;
        track_c.write_rtp_with_extensions(&pkt, &[]).await?;
    }

    assert_eq!(track_rx.recv().await.unwrap(), "a".to_owned());
    assert_eq!(track_rx.recv().await.unwrap(), "b".to_owned());
    assert_eq!(track_rx.recv().await.unwrap(), "c".to_owned());

    close_pair_now(&pc_send, &pc_recv).await;

    Ok(())
}

#[tokio::test]
async fn test_answer_accepts_single_unbundled_audio() -> Result<()> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(media_engine).build();
    let (offerer, answerer) = new_pair(&api).await?;

    offerer
        .add_transceiver_from_kind(RTPCodecType::Audio, None)
        .await?;
    let offer = offerer.create_offer(None).await?;
    assert!(offer
        .sdp
        .lines()
        .any(|line| line.starts_with("a=group:BUNDLE ")));

    let unbundled_offer = offer
        .sdp
        .split_inclusive('\n')
        .filter(|line| !line.starts_with("a=group:BUNDLE "))
        .collect();
    let offer = RTCSessionDescription::offer(unbundled_offer)?;
    let offered_sdp = offer.unmarshal()?;
    assert_eq!(offered_sdp.media_descriptions.len(), 1);
    let offered_mid = get_mid_value(&offered_sdp.media_descriptions[0]).expect("offered audio MID");

    answerer.set_remote_description(offer).await?;
    let answer = answerer.create_answer(None).await?.unmarshal()?;
    close_pair_now(&offerer, &answerer).await;

    assert_eq!(answer.media_descriptions.len(), 1);
    let audio = &answer.media_descriptions[0];
    assert_eq!(audio.media_name.media, "audio");
    assert_ne!(audio.media_name.port.value, 0, "audio must remain active");
    assert_eq!(get_mid_value(audio), Some(offered_mid));
    assert!(audio.attribute("ice-ufrag").flatten().is_some());
    assert!(answer.attribute("group").is_none());
    Ok(())
}

/// Offers from `offerer` to `answerer` with the BUNDLE group removed, as an
/// endpoint without BUNDLE support would send, and applies the answer on both
/// sides. Returns the answer.
async fn negotiate_unbundled(
    offerer: &RTCPeerConnection,
    answerer: &RTCPeerConnection,
) -> Result<SessionDescription> {
    let offer = offerer.create_offer(None).await?;
    let mut gathered = offerer.gathering_complete_promise().await;
    offerer.set_local_description(offer).await?;
    let _ = gathered.recv().await;
    let offer = offerer.local_description().await.expect("local offer");
    let unbundled: String = offer
        .sdp
        .split_inclusive('\n')
        .filter(|line| !line.starts_with("a=group:BUNDLE "))
        .collect();
    answerer
        .set_remote_description(RTCSessionDescription::offer(unbundled)?)
        .await?;

    let answer = answerer.create_answer(None).await?;
    let mut gathered = answerer.gathering_complete_promise().await;
    answerer.set_local_description(answer).await?;
    let _ = gathered.recv().await;
    let answer = answerer.local_description().await.expect("local answer");
    offerer.set_remote_description(answer.clone()).await?;
    answer.unmarshal()
}

fn active_media(answer: &SessionDescription) -> Vec<(String, bool)> {
    answer
        .media_descriptions
        .iter()
        .map(|m| (m.media_name.media.clone(), m.media_name.port.value != 0))
        .collect()
}

#[tokio::test]
async fn test_unbundled_audio_connects_and_survives_renegotiation() -> Result<()> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(media_engine).build();
    let (offerer, answerer) = new_pair(&api).await?;
    let (connected_tx, mut connected_rx) = mpsc::channel(1);
    answerer.on_peer_connection_state_change(Box::new(move |state| {
        let connected_tx = connected_tx.clone();
        Box::pin(async move {
            if state == RTCPeerConnectionState::Connected {
                let _ = connected_tx.try_send(());
            }
        })
    }));

    offerer
        .add_transceiver_from_kind(RTPCodecType::Audio, None)
        .await?;
    let answer = negotiate_unbundled(&offerer, &answerer).await?;
    assert_eq!(active_media(&answer), [("audio".to_owned(), true)]);
    tokio::time::timeout(Duration::from_secs(10), connected_rx.recv())
        .await
        .expect("unbundled audio did not connect");

    // Adding a section must not reject the one already in use. The new one
    // would need a second transport, so it is rejected instead.
    offerer
        .add_transceiver_from_kind(RTPCodecType::Video, None)
        .await?;
    let answer = negotiate_unbundled(&offerer, &answerer).await?;
    assert_eq!(
        active_media(&answer),
        [("audio".to_owned(), true), ("video".to_owned(), false)]
    );
    assert!(answer.attribute("group").is_none());
    assert_eq!(
        answerer.connection_state(),
        RTCPeerConnectionState::Connected
    );

    close_pair_now(&offerer, &answerer).await;
    Ok(())
}

#[tokio::test]
async fn test_unbundled_data_channel_opens() -> Result<()> {
    let api = APIBuilder::new().build();
    let (offerer, answerer) = new_pair(&api).await?;
    let (open_tx, mut open_rx) = mpsc::channel(1);
    let channel = offerer.create_data_channel("unbundled", None).await?;
    channel.on_open(Box::new(move || {
        let _ = open_tx.try_send(());
        Box::pin(async {})
    }));

    let answer = negotiate_unbundled(&offerer, &answerer).await?;
    assert_eq!(active_media(&answer), [("application".to_owned(), true)]);
    tokio::time::timeout(Duration::from_secs(10), open_rx.recv())
        .await
        .expect("unbundled data channel did not open");

    close_pair_now(&offerer, &answerer).await;
    Ok(())
}

#[tokio::test]
async fn test_peer_connection_state() -> Result<()> {
    let mut m = MediaEngine::default();
    m.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(m).build();
    let pc = api.new_peer_connection(RTCConfiguration::default()).await?;

    assert_eq!(pc.connection_state(), RTCPeerConnectionState::New);

    RTCPeerConnection::update_connection_state(
        &pc.internal.on_peer_connection_state_change_handler,
        &pc.internal.is_closed,
        &pc.internal.peer_connection_state,
        RTCIceConnectionState::Checking,
        RTCDtlsTransportState::New,
    )
    .await;
    assert_eq!(pc.connection_state(), RTCPeerConnectionState::Connecting);

    RTCPeerConnection::update_connection_state(
        &pc.internal.on_peer_connection_state_change_handler,
        &pc.internal.is_closed,
        &pc.internal.peer_connection_state,
        RTCIceConnectionState::Connected,
        RTCDtlsTransportState::New,
    )
    .await;
    assert_eq!(pc.connection_state(), RTCPeerConnectionState::Connecting);

    RTCPeerConnection::update_connection_state(
        &pc.internal.on_peer_connection_state_change_handler,
        &pc.internal.is_closed,
        &pc.internal.peer_connection_state,
        RTCIceConnectionState::Connected,
        RTCDtlsTransportState::Connecting,
    )
    .await;
    assert_eq!(pc.connection_state(), RTCPeerConnectionState::Connecting);

    RTCPeerConnection::update_connection_state(
        &pc.internal.on_peer_connection_state_change_handler,
        &pc.internal.is_closed,
        &pc.internal.peer_connection_state,
        RTCIceConnectionState::Connected,
        RTCDtlsTransportState::Connected,
    )
    .await;
    assert_eq!(pc.connection_state(), RTCPeerConnectionState::Connected);

    RTCPeerConnection::update_connection_state(
        &pc.internal.on_peer_connection_state_change_handler,
        &pc.internal.is_closed,
        &pc.internal.peer_connection_state,
        RTCIceConnectionState::Completed,
        RTCDtlsTransportState::Connected,
    )
    .await;
    assert_eq!(pc.connection_state(), RTCPeerConnectionState::Connected);

    RTCPeerConnection::update_connection_state(
        &pc.internal.on_peer_connection_state_change_handler,
        &pc.internal.is_closed,
        &pc.internal.peer_connection_state,
        RTCIceConnectionState::Connected,
        RTCDtlsTransportState::Closed,
    )
    .await;
    assert_eq!(pc.connection_state(), RTCPeerConnectionState::Connected);

    RTCPeerConnection::update_connection_state(
        &pc.internal.on_peer_connection_state_change_handler,
        &pc.internal.is_closed,
        &pc.internal.peer_connection_state,
        RTCIceConnectionState::Disconnected,
        RTCDtlsTransportState::Connected,
    )
    .await;
    assert_eq!(pc.connection_state(), RTCPeerConnectionState::Disconnected);

    RTCPeerConnection::update_connection_state(
        &pc.internal.on_peer_connection_state_change_handler,
        &pc.internal.is_closed,
        &pc.internal.peer_connection_state,
        RTCIceConnectionState::Failed,
        RTCDtlsTransportState::Connected,
    )
    .await;
    assert_eq!(pc.connection_state(), RTCPeerConnectionState::Failed);

    RTCPeerConnection::update_connection_state(
        &pc.internal.on_peer_connection_state_change_handler,
        &pc.internal.is_closed,
        &pc.internal.peer_connection_state,
        RTCIceConnectionState::Connected,
        RTCDtlsTransportState::Failed,
    )
    .await;
    assert_eq!(pc.connection_state(), RTCPeerConnectionState::Failed);

    pc.close().await?;
    assert_eq!(pc.connection_state(), RTCPeerConnectionState::Closed);

    Ok(())
}

// test_kind: bug_reproducer(issue-749)
/// # Bug Reproducer: Receiver Reuse During Renegotiation in Mesh Topology
///
/// ## Root Cause
///
/// The `start_rtp_receivers()` function in `peer_connection_internal.rs` skipped
/// transceivers that were already receiving (`have_received()=true`) during SDP
/// renegotiation, causing tracks to be marked as "NOT HANDLED" despite receivers
/// being active and media flowing correctly.
///
/// The bug occurred because the code didn't distinguish between two contexts:
/// - **Initial negotiation**: Skipping active receivers prevents duplicate starts (CORRECT)
/// - **Renegotiation**: Skipping active receivers breaks RFC 8829 compliance (BUG)
///
/// During renegotiation in mesh topologies, the same tracks (SSRCs) legitimately
/// reappear in the SDP per RFC 8829 Section 3.7's requirement to "reuse existing
/// media descriptions". The code incorrectly treated these as duplicates to skip
/// rather than existing flows to preserve.
///
/// ## Why Not Caught
///
/// No automated tests covered SDP renegotiation scenarios in mesh topologies.
/// Existing tests only validated the initial negotiation path with simple 1-to-1
/// peer connections.
///
/// The bug only manifests when:
/// 1. Multiple negotiation rounds occur (initial + renegotiation)
/// 2. The same SSRCs appear in subsequent SDPs (expected per RFC 8829)
/// 3. Receivers are already active when renegotiation begins
///
/// Single-round negotiation tests passed because `have_received()` returns `false`
/// during initial setup, so the skip logic was never triggered.
///
/// ## Fix Applied
///
/// Added `is_renegotiation: bool` parameter to `start_rtp_receivers()` to enable
/// context-aware handling:
///
/// ```rust
/// if already_receiving {
///     if !is_renegotiation {
///         continue; // Initial: skip to prevent duplicates (safety)
///     } else {
///         track_handled = true; // Renegotiation: mark as handled (RFC 8829)
///         break;
///     }
/// }
/// ```
///
/// Additionally, SSRC filtering is skipped during renegotiation since existing
/// SSRCs are expected to reappear per the specification.
///
/// ## Prevention
///
/// All WebRTC renegotiation code must:
/// 1. Distinguish between initial negotiation and renegotiation contexts
/// 2. Test multi-round negotiation scenarios, not just initial setup
/// 3. Verify compliance with RFC 8829 Section 3.7 (reuse of media descriptions)
/// 4. Consider mesh topology scenarios where renegotiation is common
///
/// Any code checking receiver state (`have_received()`, transceiver status, etc.)
/// during SDP processing should consider whether the behavior differs between
/// initial and subsequent negotiations.
///
/// ## Pitfall
///
/// **Never assume `have_received()=true` always means "skip this receiver".**
///
/// Context matters critically:
/// - Initial negotiation: `have_received()=true` indicates a safety issue (duplicate)
/// - Renegotiation: `have_received()=true` indicates RFC 8829 compliance (reuse)
///
/// The same receiver state has opposite meanings in different contexts. Always
/// check whether the current operation is initial negotiation or renegotiation
/// before making flow control decisions based on receiver state.
///
/// Failing to consider context leads to either:
/// - False positives (marking valid reused tracks as "NOT HANDLED")
/// - False negatives (allowing duplicate receivers during initial setup)
#[tokio::test]
async fn test_receiver_reuse_during_renegotiation_issue_749() -> Result<()> {
    // Setup: Create peer connection pair with media engine
    let mut m = MediaEngine::default();
    m.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(m).build();

    let (mut pc_offer, mut pc_answer) = new_pair(&api).await?;

    // Track receiver counts
    let initial_track_count = Arc::new(AtomicU32::new(0));
    let renegotiation_track_count = Arc::new(AtomicU32::new(0));

    let initial_count_clone = Arc::clone(&initial_track_count);
    let renegotiation_count_clone = Arc::clone(&renegotiation_track_count);
    let negotiation_phase = Arc::new(AtomicU32::new(0)); // 0=initial, 1=renegotiation
    let phase_clone = Arc::clone(&negotiation_phase);

    pc_answer.on_track(Box::new(move |_track, _receiver, _transceiver| {
        let phase = phase_clone.load(Ordering::SeqCst);
        if phase == 0 {
            initial_count_clone.fetch_add(1, Ordering::SeqCst);
        } else {
            renegotiation_count_clone.fetch_add(1, Ordering::SeqCst);
        }
        Box::pin(async move {})
    }));

    // Step 1: Add initial tracks (video + audio) to offerer
    let video_track = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_VP8.to_owned(),
            ..Default::default()
        },
        "video_initial".to_owned(),
        "stream_initial".to_owned(),
    ));

    let audio_track = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: "audio/opus".to_owned(),
            ..Default::default()
        },
        "audio_initial".to_owned(),
        "stream_initial".to_owned(),
    ));

    pc_offer
        .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await?;
    pc_offer
        .add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await?;

    // Step 2: Perform initial negotiation
    signal_pair(&mut pc_offer, &mut pc_answer).await?;

    // Wait for ICE connection
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Step 3: Verify initial tracks were handled
    let initial_transceivers = pc_answer.get_transceivers().await;
    assert_eq!(
        initial_transceivers.len(),
        2,
        "Should have 2 transceivers after initial negotiation"
    );

    // Verify receivers are active
    for (idx, t) in initial_transceivers.iter().enumerate() {
        let receiver = t.receiver().await;
        assert!(
            receiver.have_received().await,
            "Receiver {} should be active after initial negotiation",
            idx
        );
    }

    // Capture initial SSRCs for verification
    let mut initial_ssrcs = Vec::new();
    for t in &initial_transceivers {
        let receiver = t.receiver().await;
        let tracks = receiver.tracks().await;
        if !tracks.is_empty() {
            initial_ssrcs.push(tracks[0].ssrc());
        }
    }
    assert_eq!(
        initial_ssrcs.len(),
        2,
        "Should have captured 2 initial SSRCs"
    );

    // Step 4: Add new track to trigger renegotiation
    negotiation_phase.store(1, Ordering::SeqCst); // Mark as renegotiation phase

    let new_video_track = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_VP8.to_owned(),
            ..Default::default()
        },
        "video_new".to_owned(),
        "stream_new".to_owned(),
    ));

    pc_offer
        .add_track(new_video_track as Arc<dyn TrackLocal + Send + Sync>)
        .await?;

    // Step 5: Perform renegotiation
    let reoffer = pc_offer.create_offer(None).await?;

    // Verify the SDP includes existing SSRCs (per RFC 8829 Section 3.7)
    let offer_sdp = reoffer.sdp.clone();
    for ssrc in &initial_ssrcs {
        assert!(
            offer_sdp.contains(&ssrc.to_string()),
            "Renegotiation SDP should include existing SSRC {} (RFC 8829 requirement)",
            ssrc
        );
    }

    let mut offer_gathering_complete = pc_offer.gathering_complete_promise().await;
    pc_offer.set_local_description(reoffer).await?;
    let _ = offer_gathering_complete.recv().await;

    pc_answer
        .set_remote_description(
            pc_offer
                .local_description()
                .await
                .ok_or(Error::new("no local description".to_owned()))?,
        )
        .await?;

    let reanswer = pc_answer.create_answer(None).await?;
    let mut answer_gathering_complete = pc_answer.gathering_complete_promise().await;
    pc_answer.set_local_description(reanswer).await?;
    let _ = answer_gathering_complete.recv().await;

    pc_offer
        .set_remote_description(
            pc_answer
                .local_description()
                .await
                .ok_or(Error::new("no local description".to_owned()))?,
        )
        .await?;

    // Wait for renegotiation to complete
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Step 6: CRITICAL ASSERTION - Verify existing receivers marked as HANDLED
    // This is where the bug manifested: existing receivers were skipped and
    // marked as "NOT HANDLED" despite being active.
    let transceivers_after = pc_answer.get_transceivers().await;
    assert_eq!(
        transceivers_after.len(),
        3,
        "Should have 3 transceivers after renegotiation (2 existing + 1 new)"
    );

    // Verify existing tracks still active with same SSRCs (receiver reused, not restarted)
    for (idx, expected_ssrc) in initial_ssrcs.iter().enumerate() {
        let receiver = transceivers_after[idx].receiver().await;
        assert!(
            receiver.have_received().await,
            "Existing receiver {} should still be active after renegotiation",
            idx
        );

        let tracks = receiver.tracks().await;
        assert_eq!(
            tracks.len(),
            1,
            "Existing receiver {} should have 1 track",
            idx
        );
        assert_eq!(
            tracks[0].ssrc(),
            *expected_ssrc,
            "SSRC should match original (receiver reused, not duplicated)"
        );
    }

    // Verify new receiver also started
    let new_receiver = transceivers_after[2].receiver().await;
    assert!(
        new_receiver.have_received().await,
        "New receiver should be active"
    );

    // Cleanup
    close_pair_now(&pc_offer, &pc_answer).await;

    Ok(())
}

/// setConfiguration's new ICE servers reach the gatherer, and its agent once there is one, so the next
/// gathering (an ICE restart's) uses them: for example TURN credentials renewed before the first expire.
#[tokio::test]
async fn test_set_configuration_ice_servers_reach_the_gatherer() -> Result<()> {
    let api = APIBuilder::new().build();
    let server = |username: &str| RTCIceServer {
        urls: vec!["turn:127.0.0.1:3478".to_owned()],
        username: username.to_owned(),
        credential: "secret".to_owned(),
    };
    let pc = api
        .new_peer_connection(RTCConfiguration {
            ice_servers: vec![server("1000:first")],
            ..Default::default()
        })
        .await?;
    // The first local description starts gathering, which creates the agent.
    pc.create_data_channel("data", None).await?;
    let offer = pc.create_offer(None).await?;
    pc.set_local_description(offer).await?;
    assert!(pc.internal.ice_gatherer.get_agent().await.is_some());

    let mut config = pc.get_configuration().await;
    config.ice_servers = vec![server("2000:renewed")];
    pc.set_configuration(config).await?;
    {
        let servers = pc.internal.ice_gatherer.validated_servers.lock().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].username, "2000:renewed");
    }
    assert_eq!(
        pc.get_configuration().await.ice_servers[0].username,
        "2000:renewed"
    );

    pc.close().await?;
    Ok(())
}

struct RecordingTurnAuth(Arc<std::sync::Mutex<Vec<String>>>);

impl turn::auth::AuthHandler for RecordingTurnAuth {
    fn auth_handle(
        &self,
        username: &str,
        _realm: &str,
        _src_addr: std::net::SocketAddr,
    ) -> std::result::Result<Vec<u8>, turn::Error> {
        self.0.lock().unwrap().push(username.to_owned());
        Ok(turn::auth::generate_auth_key(
            username,
            "webrtc.rs",
            "secret",
        ))
    }
}

/// A TURN server on 127.0.0.1 that records the usernames it authenticates: its port, and the usernames.
async fn recording_turn_server() -> (
    turn::server::Server,
    u16,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    let socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let port = socket.local_addr().unwrap().port();
    let usernames = Arc::new(std::sync::Mutex::new(vec![]));
    let server = turn::server::Server::new(turn::server::config::ServerConfig {
        conn_configs: vec![turn::server::config::ConnConfig {
            conn: socket,
            relay_addr_generator: Box::new(
                turn::relay::relay_static::RelayAddressGeneratorStatic {
                    relay_address: std::net::IpAddr::from([127, 0, 0, 1]),
                    address: "127.0.0.1".to_owned(),
                    net: Arc::new(Net::new(None)),
                },
            ),
        }],
        realm: "webrtc.rs".to_owned(),
        auth_handler: Arc::new(RecordingTurnAuth(Arc::clone(&usernames))),
        channel_bind_timeout: Duration::from_secs(0),
        alloc_close_notify: None,
    })
    .await
    .unwrap();
    (server, port, usernames)
}

/// TURN credentials renewed with setConfiguration are the ones an ICE restart allocates with, rather than the
/// ones the first gathering used, which may have expired by then. The renewed credentials are for a second
/// server: on Windows, the first server's socket can stop reading once the restart closes the first relay (an
/// ICMP port unreachable surfaces there as a receive error, which ends `turn`'s read loop).
#[tokio::test]
async fn test_ice_restart_allocates_with_renewed_turn_credentials() -> Result<()> {
    let (first_server, first_port, first_usernames) = recording_turn_server().await;
    let (renewed_server, renewed_port, renewed_usernames) = recording_turn_server().await;
    let server = |port: u16, username: &str| RTCIceServer {
        urls: vec![format!("turn:127.0.0.1:{port}")],
        username: username.to_owned(),
        credential: "secret".to_owned(),
    };

    let api = APIBuilder::new().build();
    let pc = api
        .new_peer_connection(RTCConfiguration {
            ice_servers: vec![server(first_port, "first")],
            ..Default::default()
        })
        .await?;
    pc.create_data_channel("data", None).await?;
    let offer = pc.create_offer(None).await?;
    let mut gathered = pc.gathering_complete_promise().await;
    pc.set_local_description(offer).await?;
    tokio::time::timeout(Duration::from_secs(5), gathered.recv())
        .await
        .expect("the first gathering completes");
    assert!(
        first_usernames.lock().unwrap().iter().any(|u| u == "first"),
        "the first gathering allocates with the first credentials"
    );
    assert!(renewed_usernames.lock().unwrap().is_empty());

    let mut config = pc.get_configuration().await;
    config.ice_servers = vec![server(renewed_port, "renewed")];
    pc.set_configuration(config).await?;
    // The restart gathers again, with the renewed credentials.
    pc.restart_ice().await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !renewed_usernames
            .lock()
            .unwrap()
            .iter()
            .any(|u| u == "renewed")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the restart allocates with the renewed credentials");

    pc.close().await?;
    first_server.close().await.unwrap();
    renewed_server.close().await.unwrap();
    Ok(())
}

/// An ICE-lite agent gathers no server candidates, but setConfiguration still takes its servers, as before:
/// W3C has no error for them.
#[tokio::test]
async fn test_set_configuration_ice_servers_on_ice_lite() -> Result<()> {
    let mut setting_engine = SettingEngine::default();
    setting_engine.set_lite(true);
    let api = APIBuilder::new()
        .with_setting_engine(setting_engine)
        .build();
    let pc = api.new_peer_connection(RTCConfiguration::default()).await?;
    pc.create_data_channel("data", None).await?;
    let offer = pc.create_offer(None).await?;
    pc.set_local_description(offer).await?;
    assert!(pc.internal.ice_gatherer.get_agent().await.is_some());

    let mut config = pc.get_configuration().await;
    config.ice_servers = vec![RTCIceServer {
        urls: vec!["stun:127.0.0.1:3478".to_owned()],
        ..Default::default()
    }];
    pc.set_configuration(config).await?;
    assert_eq!(pc.get_configuration().await.ice_servers.len(), 1);

    pc.close().await?;
    Ok(())
}

/// A configuration that fails a check changes nothing, not even the fields before the one that failed.
#[tokio::test]
async fn test_set_configuration_that_fails_changes_nothing() -> Result<()> {
    let api = APIBuilder::new().build();
    let pc = api.new_peer_connection(RTCConfiguration::default()).await?;

    let before = pc.get_configuration().await.ice_transport_policy;
    assert_ne!(before, RTCIceTransportPolicy::Relay);
    let mut config = pc.get_configuration().await;
    config.ice_transport_policy = RTCIceTransportPolicy::Relay;
    config.ice_servers = vec![RTCIceServer {
        urls: vec!["turn:127.0.0.1:3478".to_owned()],
        ..Default::default()
    }];
    assert_eq!(
        pc.set_configuration(config).await,
        Err(Error::ErrNoTurnCredentials)
    );
    let after = pc.get_configuration().await;
    assert_eq!(after.ice_transport_policy, before);
    assert!(after.ice_servers.is_empty());

    pc.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_data_channel_optional_srtp() -> Result<()> {
    for (audio, disable_srtp, shared_profile) in [
        (false, true, true),
        (true, false, false),
        // SRTP stays on for a connection with media.
        (true, true, true),
        (true, false, true),
    ] {
        tokio::time::timeout(
            Duration::from_secs(15),
            check_optional_srtp(audio, disable_srtp, shared_profile),
        )
        .await
        .expect("data channel or media timed out")?;
    }
    Ok(())
}

async fn check_optional_srtp(audio: bool, disable_srtp: bool, shared_profile: bool) -> Result<()> {
    use crate::api::media_engine::MIME_TYPE_OPUS;
    use crate::track::track_local::TrackLocalWriter;
    use rtcp::receiver_report::ReceiverReport;

    let peer = |settings| {
        let mut media = MediaEngine::default();
        media.register_default_codecs()?;
        Ok::<_, Error>(
            APIBuilder::new()
                .with_media_engine(media)
                .with_setting_engine(settings)
                .build(),
        )
    };
    let mut settings = SettingEngine::default();
    settings.set_answering_dtls_role(DTLSRole::Server)?;
    settings.disable_srtp(disable_srtp);
    let mut client_settings = SettingEngine::default();
    if !shared_profile {
        let [a, b] = mismatched_srtp_profiles();
        client_settings.set_srtp_protection_profiles(a);
        settings.set_srtp_protection_profiles(b);
    }
    let no_srtp = !shared_profile || (disable_srtp && !audio);
    let mut client = peer(client_settings)?
        .new_peer_connection(Default::default())
        .await?;
    let mut server = peer(settings)?
        .new_peer_connection(Default::default())
        .await?;

    let (tx, mut rx) = mpsc::unbounded_channel();
    server.on_data_channel(Box::new(move |dc| {
        if dc.label() == "test" {
            let _ = tx.send(dc);
        }
        Box::pin(async {})
    }));
    let channel = client.create_data_channel("test", None).await?;
    let (opened, ready) = tokio::sync::oneshot::channel();
    channel.on_open(Box::new(move || {
        Box::pin(async move {
            let _ = opened.send(());
        })
    }));

    let (audio_tx, mut audio_rx) = mpsc::unbounded_channel();
    let track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48000,
            channels: 2,
            ..Default::default()
        },
        "audio".into(),
        "stream".into(),
    ));
    if audio {
        client.add_track(track.clone()).await?;
        server.on_track(Box::new(move |track, _, _| {
            let tx = audio_tx.clone();
            Box::pin(async move {
                let _ = tx.send(track.read_rtp().await.unwrap().0.payload);
            })
        }));
    }
    if audio && no_srtp {
        let sender = &client.get_senders().await[0];
        let receiver = &client.get_receivers().await[0];
        let (sent, received, signaled) = tokio::join!(
            sender.read_rtcp(),
            receiver.read_rtcp(),
            signal_pair(&mut client, &mut server)
        );
        signaled?;
        assert!(matches!(sent, Err(Error::ErrNoSRTPProtectionProfile)));
        assert!(matches!(received, Err(Error::ErrNoSRTPProtectionProfile)));
    } else {
        signal_pair(&mut client, &mut server).await?;
    }
    ready.await.unwrap();
    let remote = rx.recv().await.unwrap();
    for pc in [&client, &server] {
        let dtls = pc.dtls_transport();
        assert_eq!(dtls.state(), RTCDtlsTransportState::Connected);
        assert_eq!(dtls.get_srtp_session().await.is_none(), no_srtp);
        assert_eq!(dtls.get_srtcp_session().await.is_none(), no_srtp);
        if no_srtp {
            assert_eq!(
                pc.write_rtcp(&[Box::new(ReceiverReport::default())]).await,
                Err(Error::ErrNoSRTPProtectionProfile)
            );
        }
    }
    if audio {
        let mut packet = rtp::packet::Packet::default();
        packet.header.version = 2;
        packet.payload = Bytes::from_static(b"audio");
        let written = track.write_rtp(&packet).await;
        if no_srtp {
            assert_eq!(written, Err(Error::ErrNoSRTPProtectionProfile));
            assert!(matches!(
                client.get_senders().await[0].read_rtcp().await,
                Err(Error::ErrNoSRTPProtectionProfile)
            ));
            assert!(matches!(
                server.get_senders().await[0].read_rtcp().await,
                Err(Error::ErrNoSRTPProtectionProfile)
            ));
            let receiver = &server.get_receivers().await[0];
            assert!(matches!(
                receiver.read_rtcp().await,
                Err(Error::ErrNoSRTPProtectionProfile)
            ));
            assert!(matches!(
                receiver.read_rtp(&mut [0; 1500], 0).await,
                Err(Error::ErrNoSRTPProtectionProfile)
            ));
        } else {
            assert!(written? > 0);
            assert_eq!(audio_rx.recv().await.unwrap(), "audio");
        }
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    for dc in [&channel, &remote] {
        let tx = tx.clone();
        dc.on_message(Box::new(move |message| {
            let _ = tx.send(message.data);
            Box::pin(async {})
        }));
    }
    channel.send_text("ping").await?;
    assert_eq!(rx.recv().await.unwrap(), "ping");
    remote.send_text("pong").await?;
    assert_eq!(rx.recv().await.unwrap(), "pong");
    assert!(audio_rx.try_recv().is_err());
    close_pair_now(&client, &server).await;
    Ok(())
}

fn mismatched_srtp_profiles() -> [Vec<SrtpProtectionProfile>; 2] {
    [
        vec![SrtpProtectionProfile::Srtp_Aead_Aes_128_Gcm],
        vec![SrtpProtectionProfile::Srtp_Aes128_Cm_Hmac_Sha1_80],
    ]
}

/// A connection for media only fails without SRTP, whichever side finds out: the one that rejects
/// the peer's profiles, or a DTLS server whose client does not offer `use_srtp`.
#[tokio::test]
async fn test_media_only_requires_srtp() -> Result<()> {
    for client_offers_srtp in [true, false] {
        let peer = |profiles, disable_srtp| {
            let mut media = MediaEngine::default();
            media.register_default_codecs()?;
            let mut settings = SettingEngine::default();
            settings.set_srtp_protection_profiles(profiles);
            settings.disable_srtp(disable_srtp);
            Ok::<_, Error>(
                APIBuilder::new()
                    .with_media_engine(media)
                    .with_setting_engine(settings)
                    .build(),
            )
        };
        let [a, b] = mismatched_srtp_profiles();
        let offerer = peer(a, false)?
            .new_peer_connection(Default::default())
            .await?;
        // The answerer is the DTLS client.
        let answerer = peer(b, !client_offers_srtp)?
            .new_peer_connection(Default::default())
            .await?;
        let (state_tx, mut state_rx) = mpsc::unbounded_channel();
        offerer.on_peer_connection_state_change(Box::new(move |state| {
            let _ = state_tx.send(state);
            Box::pin(async {})
        }));

        offerer
            .add_transceiver_from_kind(RTPCodecType::Audio, None)
            .await?;
        let offer = offerer.create_offer(None).await?;
        let mut gathered = offerer.gathering_complete_promise().await;
        offerer.set_local_description(offer).await?;
        let _ = gathered.recv().await;
        answerer
            .set_remote_description(offerer.local_description().await.unwrap())
            .await?;
        if !client_offers_srtp {
            // As a peer that leaves out use_srtp although there is media.
            answerer
                .dtls_transport()
                .set_negotiated_sections(false, false);
        }
        let answer = answerer.create_answer(None).await?;
        let mut gathered = answerer.gathering_complete_promise().await;
        answerer.set_local_description(answer).await?;
        let _ = gathered.recv().await;
        offerer
            .set_remote_description(answerer.local_description().await.unwrap())
            .await?;

        let state = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let state = state_rx.recv().await.unwrap();
                if matches!(
                    state,
                    RTCPeerConnectionState::Connected | RTCPeerConnectionState::Failed
                ) {
                    break state;
                }
            }
        })
        .await
        .expect("the connection did not settle");
        assert_eq!(state, RTCPeerConnectionState::Failed);
        assert_eq!(
            offerer.dtls_transport().state(),
            RTCDtlsTransportState::Failed
        );
        let _ = offerer.close().await;
        let _ = answerer.close().await;
    }
    Ok(())
}
