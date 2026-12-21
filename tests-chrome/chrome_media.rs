//! Remote tracks sent by Chrome: what `on_track` exposes, and simulcast layers.
use crate::peer::{Peer, browser, js, sdp};
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::time::Duration;
use webrtc::media_stream::track_remote::TrackRemoteEvent;
use webrtc::peer_connection::{MediaEngine, Registry, register_default_interceptors};

use rtc::rtp_transceiver::rtp_sender::{RTCRtpHeaderExtensionCapability, RtpCodecKind};

/// Chrome's outbound video SSRCs once it is sending, by rid ("" without one).
async fn chrome_ssrcs(page: &crate::cdp::Page, layers: usize) -> Result<HashMap<String, u32>> {
    page.wait(
        &format!(
            "pc.getStats().then(r => [...r.values()].filter(s => s.type === 'outbound-rtp' \
             && s.kind === 'video' && s.packetsSent > 0).length >= {layers})"
        ),
        "Chrome sending every layer",
        30,
    )
    .await?;
    let v = page
        .eval(
            "pc.getStats().then(r => [...r.values()].filter(s => s.type === 'outbound-rtp' \
             && s.kind === 'video').map(s => [s.rid || '', s.ssrc]))",
        )
        .await?;
    let pairs: Vec<(String, u32)> = serde_json::from_value(v)?;
    Ok(pairs.into_iter().collect())
}

// The track handed to on_track already knows its SSRC, codec and coding.
chrome_test!(on_track_exposes_ssrcs_and_codec, 60, async {
    let (_chrome, page) = browser("on_track_exposes_ssrcs_and_codec").await?;
    page.eval(
        "window.video = pattern(); \
         prefer(pc.addTransceiver(video.track, {direction: 'sendonly'}), 'video/VP8')",
    )
    .await?;
    let mut peer = Peer::new().await?;
    let offer = sdp(&page, "offer()").await?;
    let answer = peer.answer(&offer).await?;
    page.eval(&format!("accept({})", js(&answer))).await?;
    peer.connected().await?;

    let (seen, track) = peer.remote_track().await?;
    let ssrc = chrome_ssrcs(&page, 1).await?[""];
    ensure!(
        seen.ssrcs == vec![ssrc],
        "on_track saw {:?}, Chrome sends {ssrc}",
        seen.ssrcs
    );
    ensure!(
        seen.codec.as_deref() == Some("video/VP8"),
        "codec {:?}",
        seen.codec
    );
    ensure!(seen.codings == 1, "{} codings", seen.codings);

    // And the media that follows is on that SSRC.
    let mut packets = 0;
    while packets < 30 {
        let event = tokio::time::timeout(Duration::from_secs(10), track.poll())
            .await
            .context("no RTP from Chrome")?
            .context("track ended")?;
        if let TrackRemoteEvent::OnRtpPacket(p) = event {
            ensure!(p.header.ssrc == ssrc, "RTP on SSRC {}", p.header.ssrc);
            packets += 1;
        }
    }
    peer.pc.close().await?;
    page.check_clean(&[])
});

// Chrome sends three rid layers; webrtc opens each with Chrome's SSRC and
// receives media on all of them.
chrome_test!(simulcast_from_chrome, 90, async {
    let (_chrome, page) = browser("simulcast_from_chrome").await?;
    page.eval(
        "window.video = pattern('lime', 1280, 720); \
         prefer(pc.addTransceiver(video.track, {direction: 'sendonly', sendEncodings: [\
             {rid: 'low', scaleResolutionDownBy: 4}, \
             {rid: 'mid', scaleResolutionDownBy: 2}, \
             {rid: 'high'}]}), 'video/VP8')",
    )
    .await?;

    let mut media = MediaEngine::default();
    media.register_default_codecs()?;
    for uri in [
        "urn:ietf:params:rtp-hdrext:sdes:mid",
        "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id",
        "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id",
    ] {
        media.register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: uri.to_owned(),
            },
            RtpCodecKind::Video,
            None,
        )?;
    }
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let mut peer = Peer::with(media, registry).await?;

    let offer = sdp(&page, "offer()").await?;
    ensure!(
        offer.contains("a=simulcast:send low;mid;high"),
        "Chrome offer:\n{offer}"
    );
    let answer = peer.answer(&offer).await?;
    ensure!(
        answer.contains("a=simulcast:recv"),
        "webrtc answer:\n{answer}"
    );
    page.eval(&format!("accept({})", js(&answer))).await?;
    peer.connected().await?;

    // Every layer arrives through the one remote track.
    let (_, track) = peer.remote_track().await?;
    let chrome = chrome_ssrcs(&page, 3).await?;
    let mut opened = HashMap::new();
    let mut packets: HashMap<u32, u32> = HashMap::new();
    let enough = |opened: &HashMap<String, u32>, packets: &HashMap<u32, u32>| {
        opened.len() == 3
            && opened
                .values()
                .all(|s| packets.get(s).is_some_and(|&n| n >= 20))
    };
    tokio::time::timeout(Duration::from_secs(40), async {
        while !enough(&opened, &packets) {
            match track.poll().await.context("track ended")? {
                TrackRemoteEvent::OnOpen(init) => {
                    let rid = init.rid.clone().unwrap_or_default();
                    eprintln!("layer {rid} opened on SSRC {}", init.ssrc);
                    opened.insert(rid, init.ssrc);
                }
                TrackRemoteEvent::OnRtpPacket(p) => {
                    *packets.entry(p.header.ssrc).or_default() += 1;
                }
                _ => {}
            }
        }
        anyhow::Ok(())
    })
    .await
    .with_context(|| format!("layers opened {opened:?}, packets {packets:?}"))??;

    for rid in ["low", "mid", "high"] {
        ensure!(
            opened.get(rid) == chrome.get(rid),
            "{rid}: webrtc opened {:?}, Chrome sends {:?}",
            opened.get(rid),
            chrome.get(rid)
        );
    }
    peer.pc.close().await?;
    page.check_clean(&[])
});
