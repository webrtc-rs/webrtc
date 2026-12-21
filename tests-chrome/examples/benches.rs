//! F03 data-channels-flow-control-multi and F04 data-channels-stress-bench
//! with Chrome taking one side of every pair. The benches run both sides in
//! process by default; their role knob leaves one side to Chrome, with one
//! base64 SDP line per pair each way.
use crate::{
    cdp::{Chrome, Page},
    flows::no_errors,
    process::{Example, encode_sdp},
};
use anyhow::{Result, ensure};

const PAIRS: usize = 3;

/// Page helpers: flow-controlled senders (pause above 1 MiB buffered,
/// resume at 512 KiB, as the benches do) and counting receivers that close
/// their peer once a channel has delivered `window.__goal` bytes.
const PAGE: &str = r#"
    window.__peers = [];
    window.__got = [];
    window.__pumps = [];
    window.__go = false;
    window.__sender = dc => {
        const chunk = new Uint8Array(1024);
        dc.bufferedAmountLowThreshold = 512 * 1024;
        const pump = () => {
            if (!window.__go) return;
            while (dc.readyState === "open" && dc.bufferedAmount < 1024 * 1024) dc.send(chunk);
        };
        window.__pumps.push(pump);
        dc.onopen = pump;
        dc.onbufferedamountlow = pump;
    };
    window.__receiver = (pc, n) => {
        window.__got[n] = 0;
        pc.ondatachannel = e => {
            const dc = e.channel;
            dc.binaryType = "arraybuffer";
            window.__channel = window.__channel || [];
            window.__channel[n] = {label: dc.label, ordered: dc.ordered, maxRetransmits: dc.maxRetransmits};
            dc.onmessage = m => {
                window.__got[n] += m.data.byteLength;
                if (window.__got[n] >= window.__goal && pc.connectionState !== "closed") pc.close();
            };
        };
    };
"#;

/// Chrome as every pair's requester: offers, sends with flow control, and the
/// example measures.
async fn chrome_requests(ex: &mut Example, page: &Page, pairs: usize) -> Result<()> {
    let mut from = 0;
    for n in 0..pairs {
        let offer = page
            .run(&format!(
                r#"
                const pc = new RTCPeerConnection({{certificates: [window.__cert]}});
                window.__peers[{n}] = pc;
                __sender(pc.createDataChannel("data", {{ordered: false, maxRetransmits: 0}}));
                await pc.setLocalDescription(await pc.createOffer());
                return (await gathered(pc)).toJSON();"#
            ))
            .await?;
        ex.write_line(&encode_sdp(&offer)).await?;
        let (at, answer) = ex.wait_sdp_after(from, "answer", 30).await?;
        from = at + 1;
        page.run(&format!(
            "await window.__peers[{n}].setRemoteDescription({answer});"
        ))
        .await?;
    }
    page.eval("window.__go = true; window.__pumps.forEach(p => p()); true")
        .await?;
    page.wait(
        "window.__peers.every(pc => pc.connectionState === 'connected')",
        "every pair connected",
        20,
    )
    .await
}

/// Chrome as every pair's responder: answers the example's offers and counts
/// what arrives, closing each pair at the goal.
async fn chrome_responds(
    ex: &mut Example,
    page: &Page,
    pairs: usize,
    goal: usize,
    ordered: bool,
) -> Result<()> {
    page.eval(&format!("window.__goal = {goal}; true")).await?;
    let mut from = 0;
    for n in 0..pairs {
        let (at, offer) = ex.wait_sdp_after(from, "offer", 30).await?;
        from = at + 1;
        let answer = page
            .run(&format!(
                r#"
                const pc = new RTCPeerConnection({{certificates: [window.__cert]}});
                window.__peers[{n}] = pc;
                __receiver(pc, {n});
                await pc.setRemoteDescription({offer});
                await pc.setLocalDescription(await pc.createAnswer());
                return (await gathered(pc)).toJSON();"#
            ))
            .await?;
        ex.write_line(&encode_sdp(&answer)).await?;
    }
    page.wait(
        &format!("window.__got.length === {pairs} && window.__got.every(n => n >= {goal})"),
        "every pair delivering its goal",
        60,
    )
    .await?;
    let channels = page.eval("window.__channel").await?;
    for c in channels.as_array().into_iter().flatten() {
        let expected_retransmits = if ordered {
            serde_json::Value::Null
        } else {
            serde_json::json!(0)
        };
        ensure!(
            c["label"] == "data"
                && c["ordered"] == ordered
                && c["maxRetransmits"] == expected_retransmits,
            "channel {c}"
        );
    }
    Ok(())
}

/// Spawns `example` with `env`, launching Chrome to take the other side.
async fn start(case: &str, example: &str, env: &[(&str, &str)]) -> Result<(Example, Page, Chrome)> {
    let ex = Example::spawn_env(example, &[], env).await?;
    let chrome = Chrome::launch(case, &[]).await?;
    let page = chrome.open_local(case, PAGE).await?;
    // Pre-generate one DTLS certificate up front so later peer connections do
    // not race Chrome's asynchronous certificate propagation under data-channel load.
    page.run(
        "window.__cert = await RTCPeerConnection.generateCertificate(\
         {name: 'ECDSA', namedCurve: 'P-256'});",
    )
    .await?;
    Ok((ex, page, chrome))
}

async fn finish(mut ex: Example, page: &Page) -> Result<()> {
    let status = ex.wait_exit(30).await?;
    ensure!(status.success(), "{} exited with {status}", ex.name);
    page.check_clean(&[])?;
    no_errors(&ex)
}

/// F03 with the example measuring what Chrome sends.
async fn flow_multi_responder() -> Result<()> {
    let pairs = PAIRS.to_string();
    let env = [
        ("FLOW_ROLE", "responder"),
        ("FLOW_PAIRS", pairs.as_str()),
        ("FLOW_WARMUP_MB", "1"),
        ("FLOW_STOP_MB", "4"),
    ];
    let (mut ex, page, _chrome) = start("f03r", "data-channels-flow-control-multi", &env).await?;
    chrome_requests(&mut ex, &page, PAIRS).await?;
    let at = ex
        .wait_line(&format!(" Mbps aggregate over {PAIRS} pairs"), 60)
        .await?;
    let line = &ex.stdout()[at];
    let mbps: f64 = line
        .strip_prefix("FINAL ")
        .and_then(|l| l.split(' ').next())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    ensure!(mbps > 1.0, "aggregate {line}");
    let sent = page
        .eval(
            "Promise.all(window.__peers.map(pc => pc.getStats())).then(rs => rs.map(r => \
               [...r.values()].find(s => s.type === 'data-channel').bytesSent))",
        )
        .await?;
    for b in sent.as_array().into_iter().flatten() {
        ensure!(
            b.as_u64().unwrap_or(0) >= 5 << 20,
            "a pair sent only {b} bytes"
        );
    }
    finish(ex, &page).await
}

/// F03 with the example's flow-controlled requesters sending to Chrome.
async fn flow_multi_requester() -> Result<()> {
    let pairs = PAIRS.to_string();
    let env = [("FLOW_ROLE", "requester"), ("FLOW_PAIRS", pairs.as_str())];
    let (mut ex, page, _chrome) = start("f03q", "data-channels-flow-control-multi", &env).await?;
    chrome_responds(&mut ex, &page, PAIRS, 8 << 20, false).await?;
    ex.wait_line(
        &format!("FINAL requester: the remote peer closed all {PAIRS} pairs"),
        30,
    )
    .await?;
    finish(ex, &page).await
}

/// F03 with ordered/reliable 64 KiB messages and shared reactor (`FLOW_DEDICATED_REACTOR=0`).
async fn flow_multi_ordered_64k_shared() -> Result<()> {
    let pairs = 2usize;
    let pairs_s = pairs.to_string();
    let env = [
        ("FLOW_ROLE", "requester"),
        ("FLOW_PAIRS", pairs_s.as_str()),
        ("FLOW_ORDERED", "1"),
        ("FLOW_MSG_KB", "64"),
        ("FLOW_DEDICATED_REACTOR", "0"),
    ];
    let (mut ex, page, _chrome) = start("f03o", "data-channels-flow-control-multi", &env).await?;
    chrome_responds(&mut ex, &page, pairs, 4 << 20, true).await?;
    ex.wait_line(
        &format!("FINAL requester: the remote peer closed all {pairs} pairs"),
        30,
    )
    .await?;
    finish(ex, &page).await
}

/// F04 with the example counting what Chrome sends.
async fn stress_responder(case: &str, pairs: usize, dedicated: bool) -> Result<()> {
    let pairs_s = pairs.to_string();
    let mut env = vec![
        ("STRESS_ROLE", "responder"),
        ("STRESS_PAIRS", pairs_s.as_str()),
        ("STRESS_MB_PER_PAIR", "4"),
    ];
    if !dedicated {
        env.push(("STRESS_DEDICATED_REACTOR", "0"));
    }
    let (mut ex, page, _chrome) = start(case, "data-channels-stress-bench", &env).await?;
    chrome_requests(&mut ex, &page, pairs).await?;
    let at = ex
        .wait_line(
            &format!("STRESS pairs={pairs} mb_per_pair=4 dedicated={dedicated} "),
            60,
        )
        .await?;
    let line = ex.lines()[at].text.clone();
    let total: f64 = line
        .split_once("total_MB=")
        .and_then(|(_, v)| v.split(' ').next())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    ensure!(total >= (pairs * 4) as f64, "{line}");
    finish(ex, &page).await
}

/// F04 with the example's requesters sending to Chrome, with and without
/// their own flow control.
async fn stress_requester(case: &str, naive: bool) -> Result<()> {
    let pairs = PAIRS.to_string();
    let mut env = vec![
        ("STRESS_ROLE", "requester"),
        ("STRESS_PAIRS", pairs.as_str()),
        ("STRESS_MB_PER_PAIR", "4"),
    ];
    if naive {
        // The library's send-buffer limit paces a sender that never looks at
        // bufferedAmount.
        env.extend([
            ("STRESS_NAIVE_SENDER", "1"),
            ("STRESS_SEND_BUFFER_LIMIT", "4194304"),
        ]);
    }
    let (mut ex, page, _chrome) = start(case, "data-channels-stress-bench", &env).await?;
    chrome_responds(&mut ex, &page, PAIRS, 4 << 20, false).await?;
    ex.wait_line(
        &format!("STRESS requester pairs={PAIRS} mb_per_pair=4 "),
        30,
    )
    .await?;
    finish(ex, &page).await
}

example_test!(f03_flow_multi_example_responds, 90, flow_multi_responder());
example_test!(f03_flow_multi_example_requests, 90, flow_multi_requester());
example_test!(
    f03_flow_multi_ordered_64k_shared,
    90,
    flow_multi_ordered_64k_shared()
);
example_test!(
    f04_stress_example_responds,
    90,
    stress_responder("f04r", PAIRS, true)
);
example_test!(
    f04_stress_shared_reactor,
    90,
    stress_responder("f04s", 2, false)
);
example_test!(
    f04_stress_example_requests,
    90,
    stress_requester("f04q", false)
);
example_test!(
    f04_stress_example_requests_naive,
    90,
    stress_requester("f04n", true)
);
