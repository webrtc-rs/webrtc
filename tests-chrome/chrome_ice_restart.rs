//! ICE restart in both directions over a live data channel.
use crate::chrome_data_channels::{LABEL, chrome_channel, chrome_channel_to};
use crate::peer::{Channel, Events, Peer, browser, credentials, js, observe, sdp};
use anyhow::{Context, Result, bail, ensure};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use webrtc::data_channel::DataChannel;
use webrtc::peer_connection::transport::udp_mux::{UdpMux, UdpMuxDefault};
use webrtc::peer_connection::{
    PeerConnectionBuilder, RTCPeerConnectionState, SettingEngineBuilder, crypto,
};
use webrtc::runtime::default_runtime;

/// Chrome sends `text`; webrtc must get it and echo it back.
async fn chrome_says(
    page: &crate::cdp::Page,
    dc: &Arc<dyn DataChannel>,
    events: &mut Events,
    text: &str,
) -> Result<()> {
    let before = page.eval("msgs.length").await?.as_u64().unwrap_or(0);
    page.eval(&format!("dc.send({})", js(text))).await?;
    loop {
        match events.next().await? {
            Channel::Open => continue,
            Channel::Message(m) => {
                ensure!(m == text, "webrtc got {m:?}, expected {text:?}");
                break;
            }
            Channel::Close => bail!("channel closed"),
        }
    }
    dc.send_text(&format!("echo: {text}")).await?;
    page.wait(&format!("msgs.length > {before}"), "the echo", 15)
        .await?;
    let last = page.eval_str("msgs[msgs.length - 1]").await?;
    ensure!(last == format!("echo: {text}"), "Chrome got {last:?}");
    Ok(())
}

/// webrtc sends `text`; Chrome must echo it back.
async fn webrtc_says(dc: &Arc<dyn DataChannel>, events: &mut Events, text: &str) -> Result<()> {
    dc.send_text(text).await?;
    loop {
        match events.next().await? {
            Channel::Open => continue,
            Channel::Message(m) => {
                ensure!(m == format!("echo: {text}"), "webrtc got {m:?}");
                return Ok(());
            }
            Channel::Close => bail!("channel closed"),
        }
    }
}

async fn local_ufrag(peer: &Peer) -> Result<String> {
    let desc = peer.pc.local_description().await;
    Ok(credentials(&desc.map(|d| d.sdp).unwrap_or_default()).0)
}

/// Both sides moved to fresh ICE credentials and Chrome's transport uses them.
async fn restarted(page: &crate::cdp::Page, peer: &Peer, before: (String, String)) -> Result<()> {
    let chrome = credentials(&page.eval_str("pc.localDescription.sdp").await?).0;
    let webrtc = local_ufrag(peer).await?;
    ensure!(chrome != before.0, "Chrome kept ufrag {chrome}");
    ensure!(webrtc != before.1, "webrtc kept ufrag {webrtc}");
    page.wait(
        &format!("transportUfrag().then(u => u === {})", js(&chrome)),
        "Chrome's transport on the new ICE session",
        20,
    )
    .await?;
    page.wait(
        "pc.connectionState === 'connected'",
        "Chrome connected again",
        20,
    )
    .await
}

fn still_connected(peer: &Peer) -> Result<()> {
    let state = *peer.state.borrow();
    ensure!(
        state == RTCPeerConnectionState::Connected,
        "webrtc is {state} after the restart"
    );
    Ok(())
}

// Chrome offers the restart; webrtc answers it.
chrome_test!(chrome_restarts_ice, 90, async {
    let (_chrome, page, mut peer, dc) = chrome_channel("chrome_restarts_ice").await?;
    let mut events = observe(dc.clone());
    chrome_says(&page, &dc, &mut events, "Hello before restart!").await?;

    let before = (
        credentials(&page.eval_str("pc.localDescription.sdp").await?).0,
        local_ufrag(&peer).await?,
    );
    let offer = sdp(&page, "restart()").await?;
    let answer = peer.answer(&offer).await?;
    page.eval(&format!("accept({})", js(&answer))).await?;
    restarted(&page, &peer, before).await?;

    chrome_says(&page, &dc, &mut events, "Hello after restart!").await?;
    still_connected(&peer)?;
    peer.pc.close().await?;
    page.check_clean(&[])
});

// webrtc offers the restart; Chrome answers it.
chrome_test!(webrtc_restarts_ice, 90, async {
    let (_chrome, page) = browser("webrtc_restarts_ice").await?;
    page.eval("pc.ondatachannel = e => watch(e.channel, true)")
        .await?;
    let mut peer = Peer::new().await?;
    let dc = peer.pc.create_data_channel(LABEL, None).await?;
    let mut events = observe(dc.clone());
    let offer = peer.offer(false).await?;
    let answer = sdp(&page, &format!("answer({})", js(&offer))).await?;
    peer.accept(&answer).await?;
    peer.connected().await?;
    events.expect(Channel::Open).await?;
    webrtc_says(&dc, &mut events, "Hello before restart!").await?;

    let before = (credentials(&answer).0, credentials(&offer).0);
    let offer = peer.offer(true).await?;
    let answer = sdp(&page, &format!("reanswer({})", js(&offer))).await?;
    peer.accept(&answer).await?;
    restarted(&page, &peer, before).await?;

    webrtc_says(&dc, &mut events, "Hello after restart!").await?;
    still_connected(&peer)?;
    peer.pc.close().await?;
    page.check_clean(&[])
});

// The application provides webrtc's credentials, the first ones and those of each restart, whoever
// offers it, and webrtc shares a UDP socket.
chrome_test!(pinned_credentials_restart, 90, async {
    const PINNED: (&str, &str) = ("pinnedufrag", "pinnedPasswordForTestingOnly");
    let runtime = default_runtime().context("no runtime")?;
    let socket = std::net::UdpSocket::bind("127.0.0.1:0")?;
    let mux = UdpMuxDefault::new(runtime, socket, crypto::default_provider()?)?;
    let provided = |n| (format!("{}{n}", PINNED.0), format!("{}{n}", PINNED.1));
    let restarts = AtomicUsize::new(0);
    let settings = SettingEngineBuilder::new()
        .with_ice_credentials(PINNED.0.into(), PINNED.1.into())
        .with_ice_restart_credentials(move || {
            provided(restarts.fetch_add(1, Ordering::Relaxed) + 1)
        });
    let builder = PeerConnectionBuilder::new()
        .with_setting_engine(settings.build())
        .with_udp_mux(mux.clone());
    let peer = Peer::build(builder).await?;
    let (_chrome, page, mut peer, dc) =
        chrome_channel_to("pinned_credentials_restart", peer).await?;
    let mut events = observe(dc.clone());
    chrome_says(&page, &dc, &mut events, "Hello before restart!").await?;
    let webrtc_before = local_ufrag(&peer).await?;
    ensure!(webrtc_before == PINNED.0, "webrtc has {webrtc_before}");

    let chrome_before = credentials(&page.eval_str("pc.localDescription.sdp").await?).0;
    let offer = sdp(&page, "restart()").await?;
    let answer = peer.answer(&offer).await?;
    ensure!(credentials(&answer) == provided(1), "answer: {answer}");
    page.eval(&format!("accept({})", js(&answer))).await?;
    restarted(&page, &peer, (chrome_before, webrtc_before)).await?;
    chrome_says(&page, &dc, &mut events, "Hello after Chrome's restart!").await?;

    let before = (credentials(&offer).0, credentials(&answer).0);
    let offer = peer.offer(true).await?;
    ensure!(credentials(&offer) == provided(2), "offer: {offer}");
    let answer = sdp(&page, &format!("reanswer({})", js(&offer))).await?;
    peer.accept(&answer).await?;
    restarted(&page, &peer, before).await?;
    chrome_says(&page, &dc, &mut events, "Hello after webrtc's restart!").await?;
    still_connected(&peer)?;
    peer.pc.close().await?;
    mux.close();
    page.check_clean(&[])
});
