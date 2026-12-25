//! ICE-TCP candidates of a webrtc peer without a TCP listener (webrtc#1038).
//!
//! Chrome listens on no TCP port, so nothing can connect over TCP here. The cases check that Chrome
//! accepts the active candidates and that the connection comes up as before.
use crate::chrome_data_channels::{LABEL, chrome_channel};
use crate::peer::{Channel, Peer, browser, js, observe, sdp};
use anyhow::{Result, ensure};

/// Active TCP candidates only, next to the one for UDP.
fn only_active_tcp(sdp: &str) -> Result<()> {
    ensure!(sdp.contains(" udp "), "no UDP candidate in:\n{sdp}");
    ensure!(
        sdp.contains(" 127.0.0.1 9 typ host tcptype active"),
        "no active TCP candidate in:\n{sdp}"
    );
    ensure!(
        !sdp.contains("tcptype passive"),
        "a passive TCP candidate without a listener in:\n{sdp}"
    );
    Ok(())
}

// Chrome reads the active candidates from the offer.
chrome_test!(offers_active_candidates, 60, async {
    let (_chrome, page) = browser("offers_active_candidates").await?;
    page.eval("pc.ondatachannel = e => watch(e.channel, true)")
        .await?;
    let mut peer = Peer::new().await?;
    let dc = peer.pc.create_data_channel(LABEL, None).await?;
    let mut events = observe(dc.clone());

    let offer = peer.offer(false).await?;
    only_active_tcp(&offer)?;
    let answer = sdp(&page, &format!("answer({})", js(&offer))).await?;
    only_active_tcp(&page.eval_str("pc.remoteDescription.sdp").await?)?;
    peer.accept(&answer).await?;
    peer.connected().await?;
    events.expect(Channel::Open).await?;
    dc.send_text("hello").await?;
    events
        .expect(Channel::Message("echo: hello".into()))
        .await?;
    peer.pc.close().await?;
    page.check_clean(&[])
});

// Chrome reads the active candidates from the answer.
chrome_test!(answers_with_active_candidates, 60, async {
    let (_chrome, page, peer, _dc) = chrome_channel("answers_with_active_candidates").await?;
    only_active_tcp(&page.eval_str("pc.remoteDescription.sdp").await?)?;
    peer.pc.close().await?;
    page.check_clean(&[])
});
