//! Media routing, feedback and multiple peers.
use crate::{
    cdp::Page,
    flows::{Input, Session, fiddle_offer, local_offer},
};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::time::Duration;

/// A page sending a magenta moving bar and a 523 Hz tone, showing whatever
/// comes back in elements of its own (never the local tracks).
const SEND_AV: &str = r#"
    const pc = new RTCPeerConnection();
    const v = pattern("magenta", 320, 240), a = tone(523);
    const stream = new MediaStream([v.track, a.track]);
    pc.addTrack(v.track, stream);
    pc.addTrack(a.track, stream);
    window.__rx = {};
    pc.ontrack = e => {
        const el = sink(e.track);
        if (e.track.kind === "audio") el.muted = false;
        window.__rx[e.track.kind] = el;
    };
"#;

/// Checks the reflected picture: the sent colour, a moving bar, and the
/// page's own video never shown.
pub async fn check_reflected_video(page: &Page, color: [i64; 3]) -> Result<()> {
    page.wait(
        "window.__rx.video && window.__rx.video.videoWidth > 0 && \
         __sum('inbound-rtp', 'video', 'framesDecoded').then(n => n > 20)",
        "reflected video",
        20,
    )
    .await?;
    let first = page.eval("frameInfo(window.__rx.video)").await?;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let second = page.eval("frameInfo(window.__rx.video)").await?;
    let bg: Vec<i64> = serde_json::from_value(second["bg"].clone())?;
    ensure!(
        bg.iter().zip(color).all(|(a, b)| (a - b).abs() < 60),
        "reflected background {bg:?}, sent {color:?}"
    );
    ensure!(
        first["bar"].as_i64() >= Some(0)
            && second["bar"].as_i64() >= Some(0)
            && first["bar"] != second["bar"],
        "the bar did not move: {first} then {second}"
    );
    let local = page
        .eval("window.__rx.video.srcObject.getTracks()[0].id === window.__pcs[0].getSenders().find(s => s.track && s.track.kind === 'video').track.id")
        .await?;
    ensure!(local == false, "the page shows its own video");
    Ok(())
}

/// Checks the reflected tone.
pub async fn check_reflected_audio(page: &Page, hz: i64) -> Result<()> {
    page.wait(
        "window.__rx.audio && __sum('inbound-rtp', 'audio', 'packetsReceived').then(n => n > 50)",
        "reflected audio",
        20,
    )
    .await?;
    let mut last = Value::Null;
    for _ in 0..10 {
        last = page
            .eval("peakHz(window.__rx.audio.srcObject.getTracks()[0])")
            .await?;
        if (last["hz"].as_i64().unwrap_or(0) - hz).abs() <= 12
            && last["db"].as_i64().unwrap_or(-200) > -70
        {
            return Ok(());
        }
    }
    anyhow::bail!("reflected tone {last}, sent {hz} Hz")
}

/// Chrome's inbound SSRC of `kind`, which the answer must announce as the
/// example's own, distinct from what Chrome sends.
async fn check_ssrc_routing(s: &Session, kind: &str) -> Result<()> {
    let ssrcs = s
        .page
        .eval(&format!(
            "Promise.all([__stats('inbound-rtp'), __stats('outbound-rtp')]).then(([i, o]) => \
             [i.filter(x => x.kind === '{kind}').map(x => x.ssrc), o.filter(x => x.kind === '{kind}').map(x => x.ssrc)])"
        ))
        .await?;
    let inbound = ssrcs[0][0].as_u64().unwrap_or(0);
    let outbound = ssrcs[1][0].as_u64().unwrap_or(0);
    ensure!(inbound != 0 && inbound != outbound, "{kind} SSRCs {ssrcs}");
    let sdp = s.answer["sdp"].as_str().unwrap_or("");
    ensure!(
        sdp.contains(&format!("a=ssrc:{inbound} ")),
        "the answer does not announce {kind} SSRC {inbound}"
    );
    Ok(())
}

/// D01 reflect on a local page: what comes back is what was sent.
async fn reflect(case: &str, audio: bool, video: bool, extra: &[&str]) -> Result<()> {
    let mut args = extra.to_vec();
    if audio {
        args.push("--audio");
    }
    if video {
        args.push("--video");
    }
    let s = local_offer(case, "reflect", &args, Input::Stdin, SEND_AV, &[]).await?;
    let sdp = s.answer["sdp"].as_str().unwrap_or("").to_owned();
    for (kind, wanted) in [("audio", audio), ("video", video)] {
        let section = sdp.split("m=").find(|m| m.starts_with(kind)).unwrap_or("");
        let rejected = section.starts_with(&format!("{kind} 0 ")) || section.contains("a=inactive");
        ensure!(
            wanted != rejected,
            "{kind} section with {args:?}: {section}"
        );
    }
    if !audio && !video {
        // Nothing to reflect: every section is refused, and the example
        // still stops cleanly.
        let mut s = s;
        let status = s.ex.interrupt(10).await?;
        ensure!(status.success(), "exited with {status}");
        return Ok(());
    }
    s.connected().await?;
    if video {
        check_reflected_video(&s.page, [255, 0, 255]).await?;
        check_ssrc_routing(&s, "video").await?;
        // Keyframes on request: the example asks every three seconds.
        let plis = |page: &Page| {
            let page = page.clone();
            async move {
                page.eval("__sum('outbound-rtp', 'video', 'pliCount')")
                    .await
                    .map(|v| v.as_i64().unwrap_or(0))
            }
        };
        let before = plis(&s.page).await?;
        tokio::time::sleep(Duration::from_millis(6500)).await;
        let after = plis(&s.page).await?;
        ensure!(after >= before + 2, "PLIs {before} then {after}");
        let codecs = s.page.eval("__codecs('inbound-rtp')").await?;
        ensure!(codecs.to_string().contains("video/vp8"), "codecs {codecs}");
    }
    if audio {
        check_reflected_audio(&s.page, 523).await?;
        check_ssrc_routing(&s, "audio").await?;
        if !video {
            let plis = s
                .page
                .eval("__sum('outbound-rtp', 'audio', 'pliCount')")
                .await?;
            ensure!(plis == 0, "audio got {plis} PLIs");
        }
    }
    for (kind, wanted) in [("audio", audio), ("video", video)] {
        if !wanted {
            let n = s
                .page
                .eval(&format!(
                    "__sum('inbound-rtp', '{kind}', 'packetsReceived')"
                ))
                .await?;
            ensure!(n == 0, "{n} {kind} packets came back unasked");
        }
    }
    s.finish(&[]).await
}

example_test!(d01_reflect_av, 60, reflect("d01", true, true, &[]));
example_test!(d01_reflect_audio, 60, reflect("d01a", true, false, &[]));
example_test!(d01_reflect_video, 60, reflect("d01v", false, true, &[]));
example_test!(d01_reflect_nothing, 60, reflect("d01n", false, false, &[]));

/// D01 through the demo page with the fake camera and microphone.
async fn reflect_fiddle() -> Result<()> {
    let args = ["-a", "-v"];
    let s = fiddle_offer("d01f", "reflect", &args, Input::File, "").await?;
    s.connected().await?;
    s.page
        .wait(
            "__sum('inbound-rtp', 'video', 'framesDecoded').then(n => n > 30)",
            "reflected camera",
            20,
        )
        .await?;
    s.page
        .wait(
            "__sum('inbound-rtp', 'audio', 'totalSamplesReceived').then(n => n > 48000)",
            "reflected microphone",
            20,
        )
        .await?;
    let shown = s
        .page
        .eval("document.querySelectorAll('#remoteVideos video, #remoteVideos audio').length")
        .await?;
    ensure!(shown == 2, "{shown} remote elements");
    s.finish(&[]).await
}

example_test!(d01_reflect_fiddle, 60, reflect_fiddle());

/// Posts a base64 offer to an example's /sdp endpoint and returns the next
/// base64 answer it prints after `header`.
async fn post_offer(
    ex: &crate::process::Example,
    port: u16,
    offer_b64: &str,
    header: &str,
) -> Result<Value> {
    let from = ex.lines().len();
    let (status, _) = crate::http::post(&format!("http://127.0.0.1:{port}/sdp"), offer_b64).await?;
    ensure!(status == 200, "/sdp answered {status}");
    let at = ex.wait_after(from, header, 20).await?;
    Ok(ex.wait_sdp_after(at, "answer", 10).await?.1)
}

/// A broadcast viewer on the demo page: joins, signals and shows the video.
async fn join_viewer(
    chrome: &crate::cdp::Chrome,
    ex: &crate::process::Example,
    port: u16,
    n: usize,
) -> Result<Page> {
    let page = crate::flows::open_demo(chrome, "broadcast", "").await?;
    page.click("button[onclick='window.createSession(false)']")
        .await?;
    page.wait(
        "document.getElementById('localSessionDescription').value.length > 0",
        "the viewer offer",
        15,
    )
    .await?;
    let offer = page
        .eval_str("document.getElementById('localSessionDescription').value")
        .await?;
    let from = ex.count("Viewer answer:");
    ensure!(from == n - 1, "{from} viewers before viewer {n}");
    let answer = post_offer(ex, port, &offer, "Viewer answer:").await?;
    page.set_value(
        "#remoteSessionDescription",
        &crate::process::encode_sdp(&answer),
    )
    .await?;
    page.click("button[onclick='window.startSession()']")
        .await?;
    Ok(page)
}

/// Frames decoded by a page's (only) peer.
async fn decoded(page: &Page) -> Result<f64> {
    Ok(page
        .eval("__sum('inbound-rtp', 'video', 'framesDecoded')")
        .await?
        .as_f64()
        .unwrap_or(0.0))
}

/// Whether a page keeps decoding over a second.
async fn still_decoding(page: &Page) -> Result<bool> {
    let a = decoded(page).await?;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    Ok(decoded(page).await? > a + 10.0)
}

/// Waits for a viewer page to show the publisher's magenta picture.
async fn viewer_shows_publisher(page: &Page, what: &str) -> Result<()> {
    page.wait(
        "document.getElementById('video1').videoWidth > 0 && \
         __sum('inbound-rtp', 'video', 'framesDecoded').then(n => n > 10)",
        what,
        20,
    )
    .await?;
    let info = page
        .eval("frameInfo(document.getElementById('video1'))")
        .await?;
    let bg: Vec<i64> = serde_json::from_value(info["bg"].clone())?;
    ensure!(
        bg.iter()
            .zip([255, 0, 255])
            .all(|(a, b)| (a - b).abs() < 60),
        "{what} shows {info}"
    );
    Ok(())
}

/// Bytes a page's peers sent or received over a second.
async fn byte_rate(page: &Page, field: &str, kind: &str) -> Result<f64> {
    let expr = format!("__sum('{kind}', 'video', '{field}')");
    let a = page.eval(&expr).await?.as_f64().unwrap_or(0.0);
    tokio::time::sleep(Duration::from_secs(2)).await;
    Ok((page.eval(&expr).await?.as_f64().unwrap_or(0.0) - a) / 2.0)
}

/// D02 broadcast: a publisher, two viewers, a late one, a viewer leaving and
/// the publisher leaving.
async fn broadcast() -> Result<()> {
    let port = crate::http::free_port();
    let p = port.to_string();
    let mut ex = crate::process::Example::spawn("broadcast", &["--port", &p]).await?;
    crate::http::wait_listening(port, 30).await?;
    let r = broadcast_steps(&mut ex, port).await;
    r.with_context(|| ex.transcript())
}

use anyhow::Context;

async fn broadcast_steps(ex: &mut crate::process::Example, port: u16) -> Result<()> {
    let chrome = crate::cdp::Chrome::launch("d02", &[]).await?;
    let publisher = chrome.open_local("d02-publisher", "").await?;
    let offer = publisher
        .run(
            "const pc = new RTCPeerConnection(); const v = pattern('magenta', 320, 240);\
             pc.addTrack(v.track, new MediaStream([v.track]));\
             await pc.setLocalDescription(); await gathered(pc); window.pc = pc;\
             return encodeSdp(pc.localDescription);",
        )
        .await?;
    let answer = post_offer(
        ex,
        port,
        offer.as_str().unwrap_or(""),
        "Broadcaster answer:",
    )
    .await?;
    publisher
        .run(&format!("await pc.setRemoteDescription({answer});"))
        .await?;
    publisher
        .wait("pc.connectionState === 'connected'", "the publisher", 20)
        .await?;

    let v1 = join_viewer(&chrome, ex, port, 1).await?;
    let v2 = join_viewer(&chrome, ex, port, 2).await?;
    viewer_shows_publisher(&v1, "viewer 1").await?;
    viewer_shows_publisher(&v2, "viewer 2").await?;

    // One upload however many watch.
    let up = byte_rate(&publisher, "bytesSent", "outbound-rtp").await?;
    let down = byte_rate(&v1, "bytesReceived", "inbound-rtp").await?;
    let streams = publisher
        .eval("__stats('outbound-rtp').then(s => s.length)")
        .await?;
    ensure!(streams == 1, "the publisher sends {streams} streams");
    ensure!(
        up > 0.0 && up < down * 1.6,
        "publisher sends {up:.0} B/s for a viewer receiving {down:.0} B/s"
    );

    // A late viewer gets a keyframe and starts quickly.
    let joined = std::time::Instant::now();
    let v3 = join_viewer(&chrome, ex, port, 3).await?;
    let signaled = joined.elapsed().as_secs_f64();
    v3.wait(
        "window.__pcs[0].connectionState === 'connected'",
        "the late viewer's connection",
        15,
    )
    .await?;
    let connected = joined.elapsed().as_secs_f64();
    viewer_shows_publisher(&v3, "the late viewer").await?;
    let took = joined.elapsed().as_secs_f64();
    ensure!(
        took - connected < 5.0,
        "the late viewer: signaled {signaled:.1} s, connected {connected:.1} s, decoding {took:.1} s"
    );
    let plis = publisher
        .eval("__sum('outbound-rtp', 'video', 'pliCount')")
        .await?;
    ensure!(
        plis.as_i64().unwrap_or(0) > 0,
        "no keyframe requests reached the publisher"
    );

    // A viewer leaving does not disturb the others.
    v1.eval("window.__pcs[0].close(); true").await?;
    ensure!(
        still_decoding(&v2).await?,
        "viewer 2 stalled after viewer 1 left"
    );
    ensure!(
        still_decoding(&v3).await?,
        "viewer 3 stalled after viewer 1 left"
    );

    // The publisher leaving stops the picture everywhere and ends the
    // example, without errors.
    publisher.eval("pc.close(); true").await?;
    ex.wait_line("Broadcaster disconnected, shutting down.", 60)
        .await?;
    let status = ex.wait_exit(15).await?;
    ensure!(status.success(), "exited with {status}");
    ensure!(!still_decoding(&v2).await?, "viewer 2 kept getting video");
    for page in [&v2, &v3] {
        page.check_clean(&[])?;
    }
    crate::flows::no_errors(ex)
}

example_test!(d02_broadcast, 180, broadcast());

/// D02 entirely through the demo page: fake camera publisher and a viewer.
async fn broadcast_pages() -> Result<()> {
    let port = crate::http::free_port();
    let p = port.to_string();
    let mut ex = crate::process::Example::spawn("broadcast", &["--port", &p]).await?;
    crate::http::wait_listening(port, 30).await?;
    let chrome = crate::cdp::Chrome::launch("d02p", &[]).await?;
    let publisher = crate::flows::open_demo(&chrome, "broadcast", "").await?;
    publisher
        .click("button[onclick='window.createSession(true)']")
        .await?;
    publisher
        .wait(
            "document.getElementById('localSessionDescription').value.length > 0",
            "the publisher offer",
            15,
        )
        .await?;
    let offer = publisher
        .eval_str("document.getElementById('localSessionDescription').value")
        .await?;
    let answer = post_offer(&ex, port, &offer, "Broadcaster answer:").await?;
    publisher
        .set_value(
            "#remoteSessionDescription",
            &crate::process::encode_sdp(&answer),
        )
        .await?;
    publisher
        .click("button[onclick='window.startSession()']")
        .await?;
    let viewer = join_viewer(&chrome, &ex, port, 1).await?;
    viewer
        .wait(
            "__sum('inbound-rtp', 'video', 'framesDecoded').then(n => n > 30)",
            "the camera at the viewer",
            20,
        )
        .await?;
    publisher.check_clean(&[])?;
    viewer.check_clean(&[])?;
    let status = ex.interrupt(15).await?;
    ensure!(status.success(), "exited with {status}");
    Ok(())
}

example_test!(d02_broadcast_pages, 60, broadcast_pages());

/// The demo page's canvas colours, in the order it adds their tracks.
const SWAP_COLORS: [[i64; 3]; 3] = [[0x00, 0x66, 0x99], [0xcf, 0x63, 0x5f], [0x46, 0xc2, 0x40]];

/// One sample of the swap-tracks page: which canvas the returned video
/// shows, and the receiving side's stream identity and counters.
async fn swap_sample(page: &Page) -> Result<(Option<usize>, Value)> {
    let v = page
        .run(
            r#"
            const el = document.getElementById("serverVideo");
            const px = el.videoWidth ? __pixel(el, el.videoWidth / 2, el.videoHeight / 2) : null;
            const s = (await __stats("inbound-rtp")).filter(x => x.kind === "video");
            return {px, streams: s.length, ssrc: s[0] && s[0].ssrc, keys: s[0] && s[0].keyFramesDecoded,
                    lost: s[0] && s[0].packetsLost, decoded: s[0] && s[0].framesDecoded,
                    tracks: window.__ontracks};
            "#,
        )
        .await?;
    let px: Option<Vec<i64>> = serde_json::from_value(v["px"].clone()).ok();
    let which = px.and_then(|px| {
        SWAP_COLORS
            .iter()
            .position(|c| c.iter().zip(&px).all(|(a, b)| (a - b).abs() < 45))
    });
    Ok((which, v))
}

/// Samples for `seconds` and returns the shown sources as (start, source)
/// runs, checking that the stream stays the same one.
async fn swap_runs(
    page: &Page,
    seconds: f64,
    stop_after: Option<usize>,
    ssrc: &mut Option<u64>,
) -> Result<(Vec<(f64, usize)>, Value)> {
    let start = std::time::Instant::now();
    let mut runs: Vec<(f64, usize)> = vec![];
    let mut last = Value::Null;
    while start.elapsed().as_secs_f64() < seconds {
        let (which, v) = swap_sample(page).await?;
        ensure!(v["streams"] == 1, "{} inbound streams", v["streams"]);
        let now = v["ssrc"].as_u64();
        ensure!(
            ssrc.is_none() || *ssrc == now,
            "the outgoing SSRC changed: {ssrc:?} then {now:?}"
        );
        *ssrc = now;
        if let Some(w) = which
            && runs.last().is_none_or(|r| r.1 != w)
        {
            runs.push((start.elapsed().as_secs_f64(), w));
        }
        last = v;
        if stop_after == Some(runs.len()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok((runs, last))
}

/// D03 swap-tracks through its demo page.
async fn swap_tracks(input: Input) -> Result<()> {
    let init = "window.__ontracks = 0; addEventListener('DOMContentLoaded', () => \
                window.__pcs[0] && window.__pcs[0].addEventListener('track', () => window.__ontracks++));";
    let s = fiddle_offer("d03", "swap-tracks", &[], input, init).await?;
    s.connected().await?;
    s.page
        .wait(
            "__sum('inbound-rtp', 'video', 'framesDecoded').then(n => n > 10)",
            "the returned video",
            20,
        )
        .await?;
    let mut ssrc = None;
    let (runs, last) = swap_runs(&s.page, 23.0, Some(4), &mut ssrc).await?;
    let order: Vec<usize> = runs.iter().map(|r| r.1).collect();
    ensure!(order.len() >= 4, "sources shown {runs:?}");
    // A fixed cycle through all three, in the example's receiver order.
    let step = (order[1] + 3 - order[0]) % 3;
    for w in order.windows(2) {
        ensure!(
            step != 0 && w[1] == (w[0] + step) % 3,
            "out of order: {runs:?}"
        );
    }
    for w in runs.windows(2).skip(1) {
        let held = w[1].0 - w[0].0;
        ensure!(
            (3.8..6.5).contains(&held),
            "a source held {held:.1} s: {runs:?}"
        );
    }
    let keys = last["keys"].as_u64().unwrap_or(0);
    ensure!(
        keys as usize >= runs.len(),
        "{keys} keyframes for {} switches",
        runs.len()
    );
    ensure!(
        last["lost"].as_i64().unwrap_or(0) <= 3,
        "sequence gaps: {last}"
    );
    ensure!(s.ex.count("Switched from track") >= 3, "no switches logged");

    // One source stops: the rotation skips it and the picture keeps going.
    let gone = (order.last().unwrap() + step) % 3;
    s.page
        .eval(&format!("streams[{gone}].getVideoTracks()[0].stop(); true"))
        .await?;
    let (runs, _) = swap_runs(&s.page, 13.0, None, &mut ssrc).await?;
    ensure!(
        runs.iter().all(|r| r.1 != gone) && runs.len() >= 2,
        "after source {gone} stopped: {runs:?}"
    );
    ensure!(still_decoding(&s.page).await?, "the picture stopped");
    s.finish(&[]).await
}

example_test!(d03_swap_tracks, 90, swap_tracks(Input::Stdin));
example_test!(d03_swap_tracks_file, 90, swap_tracks(Input::File));

/// One RTP packet as a sink received it.
#[derive(Clone, Debug)]
pub struct Rtp {
    pub at: std::time::Instant,
    pub pt: u8,
    pub seq: u16,
    pub ts: u32,
    pub ssrc: u32,
    pub marker: bool,
    pub payload: Vec<u8>,
}

pub fn parse_rtp(b: &[u8]) -> Option<Rtp> {
    if b.len() < 12 || b[0] >> 6 != 2 {
        return None;
    }
    let cc = (b[0] & 0x0f) as usize;
    let mut at = 12 + cc * 4;
    if b[0] & 0x10 != 0 {
        let len = u16::from_be_bytes([*b.get(at + 2)?, *b.get(at + 3)?]) as usize;
        at += 4 + len * 4;
    }
    let mut end = b.len();
    if b[0] & 0x20 != 0 {
        end = end.checked_sub(*b.last()? as usize)?;
    }
    Some(Rtp {
        at: std::time::Instant::now(),
        pt: b[1] & 0x7f,
        marker: b[1] & 0x80 != 0,
        seq: u16::from_be_bytes([b[2], b[3]]),
        ts: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
        ssrc: u32::from_be_bytes([b[8], b[9], b[10], b[11]]),
        payload: b.get(at..end)?.to_vec(),
    })
}

/// A UDP port collecting RTP packets.
pub struct Sink {
    pub packets: std::sync::Arc<std::sync::Mutex<Vec<Rtp>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Sink {
    pub async fn bind(addr: &str) -> Result<Self> {
        let socket = tokio::net::UdpSocket::bind(addr)
            .await
            .with_context(|| format!("binding {addr}"))?;
        let packets: std::sync::Arc<std::sync::Mutex<Vec<Rtp>>> = Default::default();
        let store = packets.clone();
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok(n) = socket.recv(&mut buf).await {
                if let Some(p) = parse_rtp(&buf[..n]) {
                    store.lock().unwrap().push(p);
                }
            }
        });
        Ok(Self { packets, task })
    }

    pub fn snapshot(&self) -> Vec<Rtp> {
        self.packets.lock().unwrap().clone()
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Checks one forwarded stream: a single SSRC, the expected payload type,
/// sequence numbers in order with few gaps, and a media clock of `rate`.
pub fn check_stream(packets: &[Rtp], what: &str, pt: u8, rate: f64) -> Result<u32> {
    ensure!(packets.len() > 50, "{what}: {} packets", packets.len());
    let ssrcs: std::collections::BTreeSet<u32> = packets.iter().map(|p| p.ssrc).collect();
    ensure!(ssrcs.len() == 1, "{what}: SSRCs {ssrcs:?}");
    let pts: std::collections::BTreeSet<u8> = packets.iter().map(|p| p.pt).collect();
    ensure!(
        pts == [pt].into(),
        "{what}: payload types {pts:?}, expected {pt}"
    );
    let mut gaps = 0;
    for w in packets.windows(2) {
        let step = w[1].seq.wrapping_sub(w[0].seq);
        ensure!(
            step != 0 && step < 0x8000,
            "{what}: sequence {} then {}",
            w[0].seq,
            w[1].seq
        );
        gaps += (step - 1) as usize;
    }
    ensure!(
        gaps * 50 <= packets.len(),
        "{what}: {gaps} missing of {}",
        packets.len()
    );
    let (first, last) = (&packets[0], packets.last().unwrap());
    let ticks = last.ts.wrapping_sub(first.ts) as f64;
    let secs = last.at.duration_since(first.at).as_secs_f64();
    let clock = ticks / secs;
    ensure!(
        (clock / rate - 1.0).abs() < 0.2,
        "{what}: timestamps advance {clock:.0}/s, expected {rate}"
    );
    Ok(first.ssrc)
}

/// Whether a VP8 RTP payload starts a keyframe of the given size
/// (RFC 7741 §4.2 descriptor, RFC 6386 §9.1 frame header).
pub fn vp8_keyframe(payload: &[u8]) -> Option<(u16, u16)> {
    let x = payload.first()? & 0x80 != 0;
    let start = payload.first()? & 0x10 != 0;
    let pid = payload.first()? & 0x07;
    if !start || pid != 0 {
        return None;
    }
    let mut at = 1;
    if x {
        let ext = *payload.get(1)?;
        at = 2;
        if ext & 0x80 != 0 {
            at += if payload.get(at)? & 0x80 != 0 { 2 } else { 1 };
        }
        if ext & 0x40 != 0 {
            at += 1;
        }
        if ext & 0x30 != 0 {
            at += 1;
        }
    }
    let f = payload.get(at..at + 10)?;
    (f[0] & 1 == 0 && f[3..6] == [0x9d, 0x01, 0x2a]).then(|| {
        (
            u16::from_le_bytes([f[6], f[7]]) & 0x3fff,
            u16::from_le_bytes([f[8], f[9]]) & 0x3fff,
        )
    })
}

/// The sink ports the shipped rtp-forwarder.sdp describes.
fn forwarder_ports() -> Result<(u16, u16)> {
    let sdp = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples/rtp-forwarder/rtp-forwarder.sdp"),
    )?;
    let port = |kind: &str| -> Result<u16> {
        sdp.lines()
            .find_map(|l| l.strip_prefix(&format!("m={kind} ")))
            .and_then(|l| l.split(' ').next())
            .context(format!("no {kind} line"))?
            .parse()
            .map_err(Into::into)
    };
    Ok((port("audio")?, port("video")?))
}

/// Remap payload identifiers only. A global numeric substitution can also
/// alter ICE credentials, candidate addresses and the DTLS fingerprint.
fn swap_pt(sdp: &str, a: u8, b: u8) -> String {
    let mut out = String::new();
    let swap = |n: u8| {
        if n == a {
            b
        } else if n == b {
            a
        } else {
            n
        }
    };
    for line in sdp.split_inclusive('\n') {
        for (idx, token) in line.split_inclusive(char::is_whitespace).enumerate() {
            let field = token.trim_end();
            // RED's parameters are the redundant encodings' payload types,
            // as in `a=fmtp:63 111/111` (RFC 2198 section 5).
            if line.starts_with("a=fmtp:")
                && idx == 1
                && field.contains('/')
                && let Ok(pts) = field
                    .split('/')
                    .map(str::parse::<u8>)
                    .collect::<Result<Vec<_>, _>>()
            {
                let remapped: Vec<String> = pts.iter().map(|&n| swap(n).to_string()).collect();
                out.push_str(&token.replacen(field, &remapped.join("/"), 1));
                continue;
            }
            let pt = if line.starts_with("m=") && idx >= 3 {
                Some(field)
            } else if idx == 0 {
                ["a=rtpmap:", "a=fmtp:", "a=rtcp-fb:"]
                    .iter()
                    .find_map(|prefix| field.strip_prefix(prefix))
            } else if line.starts_with("a=fmtp:") {
                field.strip_prefix("apt=").map(|v| v.trim_end_matches(';'))
            } else {
                None
            };
            if let Some(pt) = pt
                && let Ok(n) = pt.parse::<u8>()
                && (n == a || n == b)
            {
                let replacement = if n == a { b } else { a };
                out.push_str(&token.replacen(pt, &replacement.to_string(), 1));
            } else {
                out.push_str(token);
            }
        }
    }
    out
}

/// D04 rtp-forwarder: Chrome's media arrives on the ports of the shipped SDP
/// with that SDP's payload types.
async fn rtp_forwarder(case: &str, munge: bool) -> Result<()> {
    crate::process::build("rtp-forwarder").await?;
    let (audio_port, video_port) = forwarder_ports()?;
    let audio = Sink::bind(&format!("127.0.0.1:{audio_port}")).await?;
    let video = Sink::bind(&format!("127.0.0.1:{video_port}")).await?;
    let s = if munge {
        // The example sees VP8 as 98 and Opus as 110, answers with those
        // numbers, and Chrome sends with them.
        let chrome = crate::cdp::Chrome::launch(case, &[]).await?;
        let page = chrome.open_local(case, "").await?;
        let offer = page
            .run(
                r#"
                const pc = new RTCPeerConnection();
                const v = pattern("magenta", 320, 240), a = tone(523);
                const stream = new MediaStream([v.track, a.track]);
                for (const t of stream.getTracks()) {
                    const tr = pc.addTransceiver(t, {direction: "sendonly", streams: [stream]});
                    if (t.kind === "video") prefer(tr, "video/VP8");
                }
                await pc.setLocalDescription(await pc.createOffer());
                await gathered(pc);
                window.pc = pc;
                return pc.localDescription.toJSON();
                "#,
            )
            .await?;
        let sdp = offer["sdp"].as_str().unwrap_or("");
        ensure!(
            sdp.contains("a=rtpmap:96 VP8/90000") && sdp.contains("a=rtpmap:111 opus/48000/2"),
            "Chrome's own payload types changed"
        );
        let remapped =
            serde_json::json!({"type": "offer", "sdp": swap_pt(&swap_pt(sdp, 96, 98), 111, 110)});
        let ex = crate::flows::start_with_offer(
            "rtp-forwarder",
            &[],
            Input::File,
            &crate::process::encode_sdp(&remapped),
        )
        .await?;
        let answer = ex.wait_sdp("answer", 30).await?;
        page.run(&format!("await pc.setRemoteDescription({answer});"))
            .await?;
        Session {
            chrome,
            page,
            ex,
            offer: remapped,
            answer,
        }
    } else {
        fiddle_offer(case, "rtp-forwarder", &[], Input::Stdin, "").await?
    };
    s.connected().await?;
    if munge {
        let offer = s.offer["sdp"].as_str().unwrap_or("");
        ensure!(
            offer.contains("a=rtpmap:98 VP8/90000") && offer.contains("a=rtpmap:110 opus/48000/2"),
            "the offer kept Chrome's payload types"
        );
        let sent = s
            .page
            .run(
                "const r = await pc.getStats(); return [...r.values()].filter(x => x.type === 'outbound-rtp')\
                 .map(x => [x.kind, r.get(x.codecId).payloadType]);",
            )
            .await?;
        ensure!(
            sent.to_string().contains(r#"["video",98]"#)
                && sent.to_string().contains(r#"["audio",110]"#),
            "Chrome sends with payload types {sent}"
        );
    }
    s.page
        .wait(
            "__sum('outbound-rtp', 'video', 'framesEncoded').then(n => n > 90)",
            "three seconds of video",
            20,
        )
        .await?;
    let sent = s
        .page
        .eval("__stats('outbound-rtp').then(s => Object.fromEntries(s.map(x => [x.kind, x.ssrc])))")
        .await?;
    let a = audio.snapshot();
    let v = video.snapshot();
    let audio_ssrc = check_stream(&a, "audio sink", 111, 48_000.0)?;
    let video_ssrc = check_stream(&v, "video sink", 96, 90_000.0)?;
    ensure!(
        sent["audio"] == audio_ssrc && sent["video"] == video_ssrc,
        "sinks got SSRCs audio {audio_ssrc} video {video_ssrc}, Chrome sent {sent}"
    );
    let key = v.iter().find_map(|p| vp8_keyframe(&p.payload));
    ensure!(key.is_some(), "no VP8 keyframe reached the video sink");
    if munge {
        ensure!(key == Some((320, 240)), "keyframe {key:?}");
    }
    // Padding-only packets (bandwidth probes) carry nothing; Opus does.
    let empty = a.iter().filter(|p| p.payload.is_empty()).count();
    ensure!(
        empty * 10 < a.len(),
        "{empty} of {} audio packets empty",
        a.len()
    );

    // Nothing more once the browser hangs up.
    s.page.eval("window.__pcs[0].close(); true").await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (na, nv) = (audio.snapshot().len(), video.snapshot().len());
    tokio::time::sleep(Duration::from_secs(2)).await;
    ensure!(
        audio.snapshot().len() == na && video.snapshot().len() == nv,
        "packets kept coming after close"
    );
    let mut ex = s.ex;
    let status = ex.interrupt(10).await?;
    ensure!(status.success(), "exited with {status}");
    ensure!(ex.count("error") == 0, "{}", ex.transcript());
    Ok(())
}

example_test!(d04_rtp_forwarder, 60, rtp_forwarder("d04", false));
example_test!(
    d04_rtp_forwarder_remapped_pt,
    60,
    rtp_forwarder("d04m", true)
);

/// Sends the VP8 fixture as RTP (RFC 7741 descriptor, payload type `pt`) to
/// `to`, looping, at 30 fps. Setting `gap` drops the rest of the stream up
/// to the next keyframe, leaving a hole in the sequence numbers.
fn vp8_sender(
    to: &'static str,
    pt: u8,
    gap: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<tokio::task::JoinHandle<()>> {
    use std::sync::atomic::Ordering;
    let ivf = crate::media::read_ivf(&crate::process::fixture("output_vp8.ivf"))?;
    Ok(tokio::spawn(async move {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut seq, mut ts, ssrc) =
            (rand::random::<u16>(), rand::random::<u32>(), 0x1234_5678u32);
        let mut tick = tokio::time::interval(Duration::from_millis(33));
        let mut skipping = false;
        for (_, frame) in ivf.frames.iter().cycle() {
            tick.tick().await;
            if gap.swap(false, Ordering::SeqCst) {
                skipping = true;
            }
            if skipping && frame[0] & 1 == 0 {
                skipping = false;
            }
            let chunks: Vec<&[u8]> = frame.chunks(1000).collect();
            for (i, chunk) in chunks.iter().enumerate() {
                let mut p = vec![0x80, pt | if i + 1 == chunks.len() { 0x80 } else { 0 }];
                p.extend_from_slice(&seq.to_be_bytes());
                p.extend_from_slice(&ts.to_be_bytes());
                p.extend_from_slice(&ssrc.to_be_bytes());
                p.push(if i == 0 { 0x10 } else { 0x00 });
                p.extend_from_slice(chunk);
                seq = seq.wrapping_add(1);
                if !skipping {
                    let _ = socket.send_to(&p, to).await;
                }
            }
            ts = ts.wrapping_add(3000);
        }
    }))
}

/// D05 rtp-to-webrtc: VP8 RTP from outside reaches Chrome and survives junk
/// and a gap. The example forwards the input's payload type unchanged, so the
/// input uses 96, the type it negotiates for VP8 and the one the README's
/// GStreamer and ffmpeg pipelines send.
async fn rtp_to_webrtc(input: Input) -> Result<()> {
    let setup = r#"
        const pc = new RTCPeerConnection();
        pc.addTransceiver("video", {direction: "recvonly"});
        pc.ontrack = e => { window.__rx = {video: sink(e.track)}; };
    "#;
    let s = local_offer("d05", "rtp-to-webrtc", &[], input, setup, &[]).await?;
    s.ex.wait_line("Listening for RTP on 127.0.0.1:5004", 5)
        .await?;
    let gap = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sender = vp8_sender("127.0.0.1:5004", 96, gap.clone())?;
    let r = async {
        s.connected().await?;
        s.page
            .wait(
                "__sum('inbound-rtp', 'video', 'framesDecoded').then(n => n > 30)",
                "the forwarded video",
                20,
            )
            .await?;
        let size = s
            .page
            .eval("[window.__rx.video.videoWidth, window.__rx.video.videoHeight]")
            .await?;
        ensure!(size == serde_json::json!([176, 144]), "picture {size}");
        let pt = s
            .page
            .run(
                "const r = await window.__pcs[0].getStats(); \
                 const i = [...r.values()].find(x => x.type === 'inbound-rtp'); \
                 return r.get(i.codecId).payloadType;",
            )
            .await?;
        let answer = s.answer["sdp"].as_str().unwrap_or("");
        ensure!(
            pt == 96 && answer.contains("a=rtpmap:96 VP8/90000"),
            "Chrome decodes payload type {pt}"
        );

        // Junk on the RTP port is ignored.
        let junk = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        for b in [
            &b""[..],
            b"\x00",
            b"not rtp at all",
            &[0x80, 100, 0, 1][..],
            &[0xff; 40][..],
        ] {
            junk.send_to(b, "127.0.0.1:5004").await?;
        }
        ensure!(
            still_decoding(&s.page).await?,
            "the video stopped after junk"
        );

        // A hole in the stream, then a keyframe: decoding resumes.
        gap.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let before = decoded(&s.page).await?;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let after = decoded(&s.page).await?;
        ensure!(
            after > before + 30.0,
            "decoded {before} then {after} after the gap"
        );
        let lost = s
            .page
            .eval("__sum('inbound-rtp', 'video', 'packetsLost')")
            .await?;
        ensure!(
            lost.as_i64().unwrap_or(0) > 0,
            "the gap was not seen as loss"
        );
        s.page.check_clean(&[])?;
        Ok(())
    }
    .await;
    sender.abort();
    r?;
    s.finish(&[]).await
}

example_test!(d05_rtp_to_webrtc, 60, rtp_to_webrtc(Input::Stdin));
example_test!(d05_rtp_to_webrtc_file, 60, rtp_to_webrtc(Input::File));

/// D06 rtcp-processing: the example's interceptor hands the application only
/// keyframe requests (PLI and FIR) and leaves every other inbound RTCP packet
/// to the chain. Its transceivers only receive, and a browser sends keyframe
/// requests only for streams it receives (RFC 4585 section 6.3.1), so Chrome's
/// RTCP here is sender reports: they must drive the example's receiver
/// reports, and none of them may reach the application.
async fn rtcp_processing(input: Input) -> Result<()> {
    let s = fiddle_offer("d06", "rtcp-processing", &[], input, "").await?;
    s.connected().await?;
    for (kind, codec) in [("audio", "audio/opus"), ("video", "video/VP8")] {
        s.ex.wait_line(&format!("Kind: {kind}, Codec: {codec}"), 15)
            .await?;
    }
    // Chrome sends a sender report for video about every second and for audio
    // about every five; the example answers each stream with receiver
    // reports, which Chrome shows as remote-inbound-rtp.
    s.page
        .wait(
            "__stats('remote-inbound-rtp').then(s => ['audio', 'video'].every(k => \
             s.some(x => x.kind === k && x.packetsLost !== undefined && x.jitter !== undefined)))",
            "receiver reports for both streams",
            30,
        )
        .await?;
    let reports = s
        .page
        .eval(
            "Promise.all([__stats('remote-inbound-rtp'), __stats('outbound-rtp')]).then(([r, o]) => \
             ['audio', 'video'].map(k => [k, (r.find(x => x.kind === k) || {}).ssrc, (o.find(x => x.kind === k) || {}).ssrc]))",
        )
        .await?;
    for r in reports.as_array().into_iter().flatten() {
        ensure!(
            r[1].as_u64().is_some() && r[1] == r[2],
            "receiver report SSRC against what Chrome sends: {r}"
        );
    }
    // More sender reports, none handed to the application.
    tokio::time::sleep(Duration::from_secs(6)).await;
    ensure!(
        s.ex.count("=== Keyframe request #") == 0,
        "sender reports reached the application: {}",
        s.ex.transcript()
    );
    let mut s = s;
    s.page.check_clean(&[])?;
    let status = s.ex.interrupt(15).await?;
    ensure!(status.success(), "exited with {status}");
    s.ex.wait_line("Total RTCP packets received: 0", 5).await?;
    crate::flows::no_errors(&s.ex)
}

example_test!(d06_rtcp_processing, 90, rtcp_processing(Input::Stdin));
example_test!(d06_rtcp_processing_file, 90, rtcp_processing(Input::File));

/// The stats example's reports: each a list of (heading, JSON object).
fn printed_stats(lines: &[String]) -> Vec<Vec<(String, Value)>> {
    let mut reports = vec![];
    let mut current: Option<Vec<(String, Value)>> = None;
    let mut heading = String::new();
    let mut json = String::new();
    for l in lines {
        if l.starts_with("=== WebRTC Stats ===") {
            current = Some(vec![]);
            heading = "peer-connection".into();
        } else if l.starts_with("====================") {
            if let Some(r) = current.take() {
                reports.push(r);
            }
        } else if let Some(r) = current.as_mut() {
            if l == "{" || !json.is_empty() {
                json.push_str(l);
                if l == "}" {
                    if let Ok(v) = serde_json::from_str(&json) {
                        r.push((heading.clone(), v));
                    }
                    json.clear();
                }
            } else if !l.trim().is_empty() {
                heading = l.trim().trim_end_matches(':').to_string();
            }
        }
    }
    reports
}

/// D07 stats: the example's reports match what Chrome sends.
async fn stats(args: &[&str], input: Input) -> Result<()> {
    let s = local_offer("d07", "stats", args, input, SEND_AV, &[]).await?;
    s.connected().await?;
    let chrome_out = |page: &Page| {
        let page = page.clone();
        async move {
            page.run(
                r#"
                const r = await window.__pcs[0].getStats();
                const out = {};
                for (const x of r.values()) if (x.type === "outbound-rtp")
                    out[x.kind] = {ssrc: x.ssrc, packets: x.packetsSent, bytes: x.bytesSent, mid: x.mid,
                                   pt: r.get(x.codecId).payloadType, mime: r.get(x.codecId).mimeType.toLowerCase()};
                return out;
                "#,
            )
            .await
        }
    };
    // Two reports during traffic, with Chrome's counters at each. The
    // example reports on a timer from the start, so the first reports can
    // come before any media.
    let inbound_streams =
        |r: &Vec<(String, Value)>| r.iter().filter(|(_, v)| v["type"] == "inbound-rtp").count();
    let mut samples = vec![];
    let mut next = 0;
    let started = std::time::Instant::now();
    while samples.len() < 2 {
        let all = printed_stats(&s.ex.stdout());
        if all.len() > next {
            let at = next;
            next += 1;
            if samples.is_empty() && inbound_streams(&all[at]) < 2 {
                continue;
            }
            samples.push((all[at].clone(), chrome_out(&s.page).await?));
            continue;
        }
        ensure!(
            started.elapsed() < Duration::from_secs(30),
            "no report with both streams in {all:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let pair = s.page.eval("__pair()").await?;
    for (report, chrome) in &samples {
        ensure!(
            report[0].1["type"] == "peer-connection",
            "first entry {}",
            report[0].1
        );
        let inbound: Vec<&(String, Value)> = report
            .iter()
            .filter(|(_, v)| v["type"] == "inbound-rtp")
            .collect();
        ensure!(
            inbound.len() == 2,
            "{} inbound streams in {report:?}",
            inbound.len()
        );
        for (heading, v) in &inbound {
            let kind = v["kind"].as_str().unwrap_or("");
            let sent = &chrome[kind];
            ensure!(
                v["ssrc"] == sent["ssrc"],
                "{kind} SSRC {} vs Chrome's {}",
                v["ssrc"],
                sent["ssrc"]
            );
            ensure!(
                v["mid"] == sent["mid"],
                "{kind} mid {} vs Chrome's {}",
                v["mid"],
                sent["mid"]
            );
            let mime = sent["mime"].as_str().unwrap_or("");
            ensure!(
                heading == &format!("Inbound RTP Stats for: {mime}"),
                "{heading} for {mime}"
            );
            ensure!(
                v["codecId"]
                    .as_str()
                    .unwrap_or("")
                    .ends_with(&format!("_PT{}", sent["pt"])),
                "{kind} codec {} vs Chrome's PT {}",
                v["codecId"],
                sent["pt"]
            );
        }
        let remote: Vec<&Value> = report
            .iter()
            .filter(|(_, v)| v["type"] == "remote-candidate")
            .map(|(_, v)| v)
            .collect();
        let used = remote
            .iter()
            .find(|c| c["address"] == pair["localAddress"] && c["port"] == pair["localPort"])
            .with_context(|| format!("Chrome's {pair} is not among the remote candidates"))?;
        ensure!(
            inbound
                .iter()
                .all(|(_, v)| v["transportId"] == used["transportId"]),
            "streams and candidate on different transports"
        );
    }
    // Both sides count the same traffic between the two reports.
    let (r1, c1) = &samples[0];
    let (r2, c2) = &samples[1];
    for kind in ["audio", "video"] {
        let get = |r: &Vec<(String, Value)>, f: &str| {
            r.iter()
                .find(|(_, v)| v["type"] == "inbound-rtp" && v["kind"] == kind)
                .and_then(|(_, v)| v[f].as_f64())
                .unwrap_or(0.0)
        };
        let ours = get(r2, "packetsReceived") - get(r1, "packetsReceived");
        let bytes = get(r2, "bytesReceived") - get(r1, "bytesReceived");
        let theirs = c2[kind]["packets"].as_f64().unwrap_or(0.0)
            - c1[kind]["packets"].as_f64().unwrap_or(0.0);
        ensure!(ours > 0.0 && bytes > 0.0, "{kind} counters did not grow");
        ensure!(
            (ours / theirs - 1.0).abs() < 0.25,
            "{kind}: example counted {ours} packets, Chrome sent {theirs}"
        );
        ensure!(
            get(r2, "timestamp") > get(r1, "timestamp"),
            "{kind} timestamps did not advance"
        );
    }

    // After the page stops sending, the next report stands still.
    s.page
        .eval("window.__pcs[0].getSenders().forEach(s => s.track && s.track.stop()); true")
        .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let base = printed_stats(&s.ex.stdout()).len();
    let mut stopped = vec![];
    for _ in 0..2 {
        let at = stopped.len() + base + 1;
        loop {
            let all = printed_stats(&s.ex.stdout());
            if all.len() >= at {
                stopped.push(all[at - 1].clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let count = |r: &Vec<(String, Value)>| -> f64 {
        r.iter()
            .filter(|(_, v)| v["type"] == "inbound-rtp")
            .map(|(_, v)| v["packetsReceived"].as_f64().unwrap_or(0.0))
            .sum()
    };
    let idle = count(&stopped[1]) - count(&stopped[0]);
    ensure!(
        idle <= 5.0,
        "{idle} packets counted after the page stopped sending"
    );
    ensure!(
        stopped[1]
            .iter()
            .any(|(_, v)| v["type"] == "peer-connection"),
        "no peer connection stats after stopping"
    );
    s.finish(&[]).await
}

example_test!(d07_stats, 60, stats(&[], Input::Stdin));
example_test!(d07_stats_file, 60, stats(&[], Input::File));

/// Per simulcast layer: what Chrome sends and what comes back on the track
/// the example labels with that rid.
async fn layers(page: &Page) -> Result<Value> {
    page.run(
        r#"
        const r = await window.__pcs[0].getStats();
        const out = {}, back = {};
        for (const x of r.values()) {
            if (x.type === "outbound-rtp" && x.rid)
                out[x.rid] = {ssrc: x.ssrc, width: x.frameWidth, active: x.active, frames: x.framesEncoded};
            if (x.type === "inbound-rtp" && x.kind === "video") {
                const rid = window.__layer(x);
                back[rid] = {width: x.frameWidth, decoded: x.framesDecoded || 0, ssrc: x.ssrc};
            }
        }
        return {out, back};
        "#,
    )
    .await
}

/// How the page tells which layer came back on an inbound stream `x`.
#[derive(Clone, Copy)]
enum Layer {
    /// simulcast labels each returned layer's stream `webrtc-rs_<rid>`.
    ByStream,
    /// simulcast_add_transceiver_from_kind sends the layers from transceivers
    /// without streams, added in q, h, f order after the receiving one, so
    /// they answer the demo page's three receive m-lines in that order.
    ByMid,
}

/// D08 simulcast and F05 simulcast_add_transceiver_from_kind through the
/// simulcast demo page.
async fn simulcast(case: &str, example: &str, layer: Layer, input: Input) -> Result<()> {
    let layer_of = match layer {
        Layer::ByStream => {
            "x => (window.__streamOf[x.trackIdentifier] || '').replace('webrtc-rs_', '')"
        }
        Layer::ByMid => "x => ({'1': 'q', '2': 'h', '3': 'f'})[x.mid] || ''",
    };
    let init = format!(
        "window.__streamOf = {{}}; window.__layer = {layer_of}; \
         addEventListener('DOMContentLoaded', () => \
         window.__pcs[0].addEventListener('track', e => \
         window.__streamOf[e.track.id] = e.streams[0] && e.streams[0].id));"
    );
    let s = fiddle_offer(case, example, &[], input, &init).await?;
    let offer = s.offer["sdp"].as_str().unwrap_or("");
    let answer = s.answer["sdp"].as_str().unwrap_or("");
    ensure!(
        offer.contains("a=simulcast:send f;h;q"),
        "offer without simulcast"
    );
    ensure!(
        answer.contains("a=simulcast:recv f;h;q"),
        "answer does not receive f;h;q"
    );
    s.connected().await?;
    s.page
        .wait(
            "__stats('inbound-rtp').then(s => s.filter(x => x.kind === 'video' && x.framesDecoded > 20).length === 3)",
            "three reflected layers",
            30,
        )
        .await?;
    let l = layers(&s.page).await?;
    for rid in ["f", "h", "q"] {
        let (out, back) = (&l["out"][rid], &l["back"][rid]);
        ensure!(
            back["width"] == out["width"] && out["width"].as_u64().unwrap_or(0) > 0,
            "layer {rid}: sent {out}, came back {back}"
        );
        ensure!(
            s.ex.count(&format!(
                "Simulcast track opened with rid={rid}, ssrc={}",
                out["ssrc"]
            )) == 1,
            "no track for {rid} on its SSRC {}",
            out["ssrc"]
        );
    }
    // The example asks each layer for keyframes every three seconds.
    let plis = |rid: &'static str| {
        let page = s.page.clone();
        async move {
            page.eval(&format!(
                "__stats('outbound-rtp').then(s => s.find(x => x.rid === '{rid}').pliCount || 0)"
            ))
            .await
            .map(|v| v.as_u64().unwrap_or(0))
        }
    };
    let before = [plis("f").await?, plis("h").await?, plis("q").await?];
    tokio::time::sleep(Duration::from_millis(6500)).await;
    let after = [plis("f").await?, plis("h").await?, plis("q").await?];
    ensure!(
        before.iter().zip(after).all(|(b, a)| a >= b + 2),
        "keyframe requests per layer {before:?} then {after:?}"
    );
    let width = |rid: &str| l["out"][rid]["width"].as_f64().unwrap_or(0.0);
    ensure!(
        width("f") >= 1.8 * width("h") && width("h") >= 1.8 * width("q"),
        "layer widths {}",
        l["out"]
    );

    // Pause the middle layer; the others keep going; resume it.
    let set_active = |on: bool| {
        format!(
            "(async () => {{ const s = window.__pcs[0].getSenders().find(s => s.track); \
             const p = s.getParameters(); p.encodings.find(e => e.rid === 'h').active = {on}; \
             await s.setParameters(p); return true; }})()"
        )
    };
    s.page.eval(&set_active(false)).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let a = layers(&s.page).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let b = layers(&s.page).await?;
    let grew = |rid: &str| {
        b["back"][rid]["decoded"].as_f64().unwrap_or(0.0)
            - a["back"][rid]["decoded"].as_f64().unwrap_or(0.0)
    };
    ensure!(
        grew("h") <= 2.0,
        "the paused layer kept arriving: {}",
        grew("h")
    );
    ensure!(
        grew("f") > 10.0 && grew("q") > 10.0,
        "other layers stalled: f {} q {}",
        grew("f"),
        grew("q")
    );
    s.page.eval(&set_active(true)).await?;
    let resumed = a["back"]["h"]["decoded"].as_f64().unwrap_or(0.0) + 15.0;
    s.page
        .wait(
            &format!(
                "__stats('inbound-rtp').then(s => s.some(x => window.__layer(x) === 'h' && x.framesDecoded > {resumed}))"
            ),
            "the resumed layer decoding",
            15,
        )
        .await?;
    s.finish(&[]).await
}

example_test!(
    d08_simulcast,
    90,
    simulcast("d08", "simulcast", Layer::ByStream, Input::Stdin)
);
example_test!(
    f05_simulcast_add_transceiver_from_kind,
    90,
    simulcast(
        "f05",
        "simulcast_add_transceiver_from_kind",
        Layer::ByMid,
        Input::Stdin
    )
);

example_test!(
    d08_simulcast_file,
    90,
    simulcast("d08f", "simulcast", Layer::ByStream, Input::File)
);
example_test!(
    f05_simulcast_add_transceiver_from_kind_file,
    90,
    simulcast(
        "f05f",
        "simulcast_add_transceiver_from_kind",
        Layer::ByMid,
        Input::File
    )
);
