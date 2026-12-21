//! A remote track's life after it opens, with Chrome sending (rtc#382): Chrome pausing it mutes
//! it, resuming unmutes it, and stopping it or closing the connection ends it.
use crate::peer::{Peer, browser, js, sdp};
use anyhow::{Context, Result, bail, ensure};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::RTCSessionDescription;

/// A remote track's lifecycle events, as the one reader of its `poll()` saw them.
#[derive(Debug, PartialEq)]
enum Life {
    Mute,
    Unmute,
    Ended,
    /// `poll()` returned `None`.
    Gone,
}

struct Lifecycle(mpsc::UnboundedReceiver<Life>);

/// Reads `track` until its stream ends, keeping the lifecycle events and dropping media.
fn watch(track: Arc<dyn TrackRemote>) -> Lifecycle {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let life = match track.poll().await {
                Some(TrackRemoteEvent::OnMute) => Life::Mute,
                Some(TrackRemoteEvent::OnUnmute) => Life::Unmute,
                Some(TrackRemoteEvent::OnEnded) => Life::Ended,
                Some(_) => continue,
                None => {
                    let _ = tx.send(Life::Gone);
                    return;
                }
            };
            if tx.send(life).is_err() {
                return;
            }
        }
    });
    Lifecycle(rx)
}

impl Lifecycle {
    async fn expect(&mut self, expected: Life, what: &str) -> Result<()> {
        let got = tokio::time::timeout(Duration::from_secs(15), self.0.recv())
            .await
            .with_context(|| format!("no track event for {what}"))?
            .context("track reader gone")?;
        ensure!(
            got == expected,
            "{what}: expected {expected:?}, got {got:?}"
        );
        Ok(())
    }

    /// Requires nothing more to have arrived in `ms`.
    async fn quiet(&mut self, ms: u64, what: &str) -> Result<()> {
        if let Ok(Some(got)) = tokio::time::timeout(Duration::from_millis(ms), self.0.recv()).await
        {
            bail!("{what}: unexpected {got:?}");
        }
        Ok(())
    }
}

/// Chrome sending VP8 to a connected webrtc peer, and the reader of the track it opened.
async fn sending(case: &str) -> Result<(crate::cdp::Chrome, crate::cdp::Page, Peer, Lifecycle)> {
    let (chrome, page) = browser(case).await?;
    page.eval(
        "window.video = pattern(); \
         window.tr = pc.addTransceiver(video.track, {direction: 'sendonly'}); \
         prefer(tr, 'video/VP8')",
    )
    .await?;
    let mut peer = Peer::new().await?;
    let offer = sdp(&page, "offer()").await?;
    let answer = peer.answer(&offer).await?;
    page.eval(&format!("accept({})", js(&answer))).await?;
    peer.connected().await?;
    let (_, track) = peer.remote_track().await?;
    let life = watch(track);
    Ok((chrome, page, peer, life))
}

/// Chrome offers what its transceivers now say; webrtc answers.
async fn renegotiate(page: &crate::cdp::Page, peer: &mut Peer) -> Result<String> {
    let offer = sdp(page, "offer()").await?;
    let answer = peer.answer(&offer).await?;
    page.eval(&format!("accept({})", js(&answer))).await?;
    Ok(offer)
}

// Chrome pausing the track mutes it; resuming it unmutes it once media flows again.
chrome_test!(chrome_pauses_and_resumes_a_track, 90, async {
    let (_chrome, page, mut peer, mut life) = sending("chrome_pauses_and_resumes_a_track").await?;

    page.eval("tr.direction = 'inactive'").await?;
    let offer = renegotiate(&page, &mut peer).await?;
    ensure!(offer.contains("a=inactive"), "Chrome offer:\n{offer}");
    life.expect(Life::Mute, "Chrome set the transceiver inactive")
        .await?;

    page.eval("tr.direction = 'sendonly'").await?;
    renegotiate(&page, &mut peer).await?;
    life.expect(Life::Unmute, "Chrome resumed sending").await?;
    life.quiet(1000, "after resuming").await?;
    peer.pc.close().await?;
    page.check_clean(&[])
});

// Chrome stopping its transceiver rejects the section, which ends the track and its stream.
chrome_test!(chrome_stops_a_track, 60, async {
    let (_chrome, page, peer, mut life) = sending("chrome_stops_a_track").await?;
    page.eval("tr.stop()").await?;
    // Its only media section is rejected, so the answer has no transport and no candidates.
    let offer = sdp(&page, "offer()").await?;
    ensure!(offer.contains("m=video 0 "), "Chrome offer:\n{offer}");
    peer.pc
        .set_remote_description(RTCSessionDescription::offer(offer)?)
        .await?;
    let answer = peer.pc.create_answer(None).await?;
    peer.pc.set_local_description(answer.clone()).await?;
    page.eval(&format!("accept({})", js(&answer.sdp))).await?;
    life.expect(Life::Ended, "Chrome stopped the transceiver")
        .await?;
    life.expect(Life::Gone, "the ended track").await?;
    peer.pc.close().await?;
    page.check_clean(&[])
});

// Closing the connection ends a remote track, then its stream.
chrome_test!(closing_ends_a_remote_track, 60, async {
    let (_chrome, page, peer, mut life) = sending("closing_ends_a_remote_track").await?;
    peer.pc.close().await?;
    life.expect(Life::Ended, "closing the connection").await?;
    life.expect(Life::Gone, "the closed connection's track")
        .await?;
    page.check_clean(&[])
});
