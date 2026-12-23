//! DTLS 1.3, its post-quantum key exchange, and certificates that a side refuses.
use crate::chrome_data_channels::{LABEL, chrome_channel_to};
use crate::peer::{Channel, Peer, browser, js, observe, sdp};
use crate::process::expect_dtls13;
use anyhow::{Context, Result, ensure};
use std::time::Duration;
use webrtc::data_channel::DataChannelEvent;
use webrtc::peer_connection::{
    DtlsVersion, NamedCurve, PeerConnectionBuilder, RTCPeerConnectionState, SettingEngineBuilder,
};

/// A peer that allows DTLS 1.2 and 1.3, with these groups or, if there are none, the default ones.
async fn dtls13_peer(groups: Vec<NamedCurve>) -> Result<Peer> {
    expect_dtls13();
    let settings = SettingEngineBuilder::new()
        .with_dtls_version_range(DtlsVersion::V1_2, DtlsVersion::V1_3)
        .with_dtls_named_curves(groups);
    let builder = PeerConnectionBuilder::new()
        .with_setting_engine(settings.build())
        .with_udp_addrs(vec!["127.0.0.1:0"]);
    Peer::build(builder).await
}

/// Waits until Chrome reports DTLS 1.3. Its statistics can lag behind the handshake.
async fn uses_dtls13(page: &crate::cdp::Page) -> Result<()> {
    let version = "pc.getStats().then(r => \
        [...r.values()].some(s => s.type === 'transport' && s.tlsVersion === 'FEFC'))";
    page.wait(version, "DTLS 1.3 in Chrome's statistics", 15)
        .await
}

/// webrtc offers, so Chrome is the DTLS client.
async fn webrtc_offers(case: &str, groups: Vec<NamedCurve>) -> Result<()> {
    let (_chrome, page) = browser(case).await?;
    page.eval("pc.ondatachannel = e => watch(e.channel, true)")
        .await?;
    let mut peer = dtls13_peer(groups).await?;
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
    uses_dtls13(&page).await?;
    peer.pc.close().await?;
    page.check_clean(&[])
}

/// Chrome offers, so webrtc is the DTLS client.
async fn chrome_offers(case: &str, groups: Vec<NamedCurve>) -> Result<()> {
    let peer = dtls13_peer(groups).await?;
    let (_chrome, page, peer, dc) = chrome_channel_to(case, peer).await?;
    dc.send_text("Hello from webrtc").await?;
    page.wait("msgs.length === 1", "the message", 15).await?;
    ensure!(page.eval("msgs").await? == serde_json::json!(["Hello from webrtc"]));
    uses_dtls13(&page).await?;
    peer.pc.close().await?;
    page.check_clean(&[])
}

chrome_test!(dtls13_webrtc_offers, 60, async {
    webrtc_offers("dtls13_webrtc_offers", vec![]).await
});

chrome_test!(dtls13_chrome_offers, 60, async {
    chrome_offers("dtls13_chrome_offers", vec![]).await
});

// webrtc allows no other key exchange, so a connection proves that Chrome uses it too.
chrome_test!(dtls13_hybrid_webrtc_offers, 60, async {
    let groups = vec![NamedCurve::X25519MlKem768];
    webrtc_offers("dtls13_hybrid_webrtc_offers", groups).await
});

chrome_test!(dtls13_hybrid_chrome_offers, 60, async {
    let groups = vec![NamedCurve::X25519MlKem768];
    chrome_offers("dtls13_hybrid_chrome_offers", groups).await
});

/// The description with a fingerprint that does not match the certificate.
fn with_wrong_fingerprint(sdp: &str) -> Result<String> {
    let (before, fingerprint) = sdp.split_once("sha-256 ").context("no fingerprint")?;
    let other = if fingerprint.starts_with("00") {
        "11"
    } else {
        "00"
    };
    Ok(format!("{before}sha-256 {other}{}", &fingerprint[2..]))
}

/// One side gets a wrong fingerprint and refuses the certificate of the other. Both have to fail.
async fn refused(case: &str, by_chrome: bool) -> Result<()> {
    let (_chrome, page) = browser(case).await?;
    let mut peer = dtls13_peer(vec![]).await?;
    let dc = peer.pc.create_data_channel(LABEL, None).await?;
    let mut offer = peer.offer(false).await?;
    if by_chrome {
        offer = with_wrong_fingerprint(&offer)?;
    }
    let mut answer = sdp(&page, &format!("answer({})", js(&offer))).await?;
    if !by_chrome {
        answer = with_wrong_fingerprint(&answer)?;
    }
    peer.accept(&answer).await?;
    peer.reach(RTCPeerConnectionState::Failed).await?;
    let events = tokio::time::timeout(Duration::from_secs(5), async {
        [dc.poll().await, dc.poll().await]
    });
    let events = events.await.context("no events of the data channel")?;
    ensure!(
        matches!(
            events,
            [
                Some(DataChannelEvent::OnError),
                Some(DataChannelEvent::OnClose)
            ]
        ),
        "the data channel had {events:?}"
    );
    page.wait("pc.connectionState === 'failed'", "Chrome to fail", 15)
        .await?;
    peer.pc.close().await.map_err(Into::into)
}

chrome_test!(refused_by_chrome, 60, async {
    refused("refused_by_chrome", true).await
});

chrome_test!(refused_by_webrtc, 60, async {
    refused("refused_by_webrtc", false).await
});
