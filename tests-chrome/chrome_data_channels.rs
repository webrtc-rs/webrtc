//! Data channel creation, messaging and closing with Chrome on the other end.
use crate::peer::{Channel, Peer, browser, js, observe, sdp};
use anyhow::{Result, ensure};

pub(crate) const LABEL: &str = "test-channel";
const COUNT: usize = 5;

// webrtc offers and opens the channel; Chrome answers and echoes.
chrome_test!(webrtc_creates_channel, 60, async {
    let (_chrome, page) = browser("webrtc_creates_channel").await?;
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

    dc.send_text("Hello from webrtc").await?;
    events
        .expect(Channel::Message("echo: Hello from webrtc".into()))
        .await?;
    ensure!(page.eval_str("dc.label").await? == LABEL);
    ensure!(page.eval("msgs").await? == serde_json::json!(["Hello from webrtc"]));
    peer.pc.close().await?;
    page.check_clean(&[])
});

// Chrome offers and opens the channel; webrtc answers and echoes.
chrome_test!(chrome_creates_channel, 60, async {
    let (_chrome, page, peer, dc) = chrome_channel("chrome_creates_channel").await?;
    ensure!(dc.label().await? == LABEL);
    let mut events = observe(dc.clone());
    page.eval("dc.send('Hello from Chrome')").await?;
    loop {
        match events.next().await? {
            Channel::Open => continue,
            Channel::Message(m) => {
                ensure!(m == "Hello from Chrome", "webrtc got {m:?}");
                dc.send_text(&format!("echo: {m}")).await?;
                break;
            }
            Channel::Close => anyhow::bail!("channel closed early"),
        }
    }
    page.wait("msgs.length === 1", "the echo", 15).await?;
    ensure!(page.eval("msgs").await? == serde_json::json!(["echo: Hello from Chrome"]));
    peer.pc.close().await?;
    page.check_clean(&[])
});

/// A Chrome-created channel, open on both sides.
pub(crate) async fn chrome_channel(case: &str) -> Result<ChromeChannel> {
    chrome_channel_to(case, Peer::new().await?).await
}

pub(crate) type ChromeChannel = (
    crate::cdp::Chrome,
    crate::cdp::Page,
    Peer,
    std::sync::Arc<dyn webrtc::data_channel::DataChannel>,
);

pub(crate) async fn chrome_channel_to(case: &str, mut peer: Peer) -> Result<ChromeChannel> {
    let (chrome, page) = browser(case).await?;
    page.eval(&format!("watch(pc.createDataChannel({}))", js(LABEL)))
        .await?;
    let offer = sdp(&page, "offer()").await?;
    let answer = peer.answer(&offer).await?;
    page.eval(&format!("accept({})", js(&answer))).await?;
    peer.connected().await?;
    let dc = peer.remote_channel().await?;
    page.wait("opens === 1", "Chrome channel open", 15).await?;
    Ok((chrome, page, peer, dc))
}

// Chrome sends a few messages and closes; webrtc sees them, then the close.
chrome_test!(chrome_closes_channel, 60, async {
    let (_chrome, page, peer, dc) = chrome_channel("chrome_closes_channel").await?;
    let mut events = observe(dc.clone());
    page.eval(&format!(
        "for (let i = 0; i < {COUNT}; i++) dc.send('message ' + i); dc.close()"
    ))
    .await?;
    let mut got = Vec::new();
    loop {
        match events.next().await? {
            Channel::Open => continue,
            Channel::Message(m) => got.push(m),
            Channel::Close => break,
        }
    }
    let sent: Vec<_> = (0..COUNT).map(|i| format!("message {i}")).collect();
    ensure!(got == sent, "webrtc got {got:?}");
    page.wait("closes === 1", "Chrome close event", 15).await?;
    peer.pc.close().await?;
    page.check_clean(&[])
});

// webrtc sends a few messages and closes; Chrome sees them, then the close.
chrome_test!(webrtc_closes_channel, 60, async {
    let (_chrome, page, peer, dc) = chrome_channel("webrtc_closes_channel").await?;
    let mut events = observe(dc.clone());
    for i in 0..COUNT {
        dc.send_text(&format!("message {i}")).await?;
    }
    dc.close().await?;
    page.wait("closes === 1", "Chrome close event", 15).await?;
    let sent: Vec<_> = (0..COUNT).map(|i| format!("message {i}")).collect();
    ensure!(page.eval("msgs").await? == serde_json::json!(sent));
    loop {
        if events.next().await? == Channel::Close {
            break;
        }
    }
    ensure!(page.eval_str("pc.connectionState").await? == "connected");
    peer.pc.close().await?;
    page.check_clean(&[])
});
