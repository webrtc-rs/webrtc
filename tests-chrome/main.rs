//! Async webrtc API integration tests with headless Chrome as the remote peer.
//! See tests-chrome/README.md.

// Browser control comes from the pinned rtc checkout.
#[path = "../rtc/tests-chrome/examples/cdp.rs"]
#[allow(dead_code)]
mod cdp;
#[path = "../rtc/tests-chrome/chrome_bin.rs"]
mod chrome_bin;
mod peer;
mod process;

/// Declare a browser-driven case with its own deadline.
macro_rules! chrome_test {
    ($case:ident, $seconds:expr, $body:expr) => {
        #[tokio::test]
        #[ignore = "requires Google Chrome"]
        async fn $case() -> anyhow::Result<()> {
            tokio::time::timeout(std::time::Duration::from_secs($seconds), $body)
                .await
                .map_err(|_| {
                    anyhow::anyhow!("{} exceeded {} seconds", stringify!($case), $seconds)
                })?
        }
    };
}

mod chrome_data_channels;
mod chrome_dtls_versions;
mod chrome_ice_restart;
mod chrome_ice_tcp;
mod chrome_media;
mod chrome_replace_track;
mod chrome_track_lifecycle;
mod chrome_transceiver_stop;
mod chrome_write_samples;

/// Page state every case starts from: one peer connection and a record of
/// the data channel it uses.
const PAGE: &str = r#"
    window.pc = new RTCPeerConnection();
    window.msgs = []; window.opens = 0; window.closes = 0;
    window.watch = (dc, echo) => {
        window.dc = dc;
        dc.onopen = () => window.opens++;
        dc.onclose = () => window.closes++;
        dc.onmessage = m => {
            window.msgs.push(m.data);
            if (echo) dc.send('echo: ' + m.data);
        };
    };
    window.answer = async sdp => {
        await pc.setRemoteDescription({type: 'offer', sdp});
        await pc.setLocalDescription(await pc.createAnswer());
        return (await gathered(pc)).sdp;
    };
    window.offer = async () => {
        await pc.setLocalDescription(await pc.createOffer());
        return (await gathered(pc)).sdp;
    };
    window.accept = sdp => pc.setRemoteDescription({type: 'answer', sdp});
    // ICE restarts: wait for the new generation's gathering, not the old one.
    const regathered = () => new Promise(r => pc.addEventListener(
        'icegatheringstatechange', () => pc.iceGatheringState === 'complete' && r()));
    window.restart = async () => {
        const done = regathered();
        await pc.setLocalDescription(await pc.createOffer({iceRestart: true}));
        await done;
        return pc.localDescription.sdp;
    };
    window.reanswer = async sdp => {
        const done = regathered();
        await pc.setRemoteDescription({type: 'offer', sdp});
        await pc.setLocalDescription(await pc.createAnswer());
        await done;
        return pc.localDescription.sdp;
    };
    // The username fragment of the ICE session the transport uses now.
    window.transportUfrag = async () => {
        for (const s of (await pc.getStats()).values())
            if (s.type === 'transport') return s.iceLocalUsernameFragment || '';
        return '';
    };
    true
"#;
