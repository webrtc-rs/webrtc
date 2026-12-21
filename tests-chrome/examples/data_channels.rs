//! Data channel examples and application signaling.
use crate::{
    cdp::{Chrome, Page},
    flows::{Input, fiddle_offer, js, no_errors, start_with_offer},
    http::{Capture, free_port, post, wait_listening},
    process::{Example, encode_sdp},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::time::Duration;

/// The text of each `Sending '...'` line, up to the closing quote.
fn sent_text(ex: &Example) -> Vec<String> {
    ex.stdout()
        .iter()
        .filter_map(|l| l.strip_prefix("Sending '"))
        .filter_map(|r| r.split('\'').next())
        .map(str::to_owned)
        .collect()
}

/// A01 data-channels: the demo offers and creates channel "foo". Chrome's
/// messages reach the example in order, and the example's periodic random
/// messages reach the demo.
async fn data_channels(case: &str, input: Input) -> Result<()> {
    let s = fiddle_offer(case, "data-channels", &[], input, "").await?;
    s.connected().await?;
    s.ex.wait_line("Data channel 'foo'-'", 20).await?;
    let mut from = 0;
    for i in 1..=3 {
        let msg = format!("{case}-{i}");
        s.page.set_value("#message", &msg).await?;
        s.page.click("[onclick*='sendMessage']").await?;
        from =
            s.ex.wait_after(
                from,
                &format!("Message from DataChannel 'foo': '{msg}'"),
                15,
            )
            .await?;
    }
    s.ex.wait_line("Sending '", 15).await?;
    let first = sent_text(&s.ex)[0].clone();
    s.page
        .wait(
            &format!(
                "document.getElementById('logs').innerText.includes({})",
                js(format!("payload '{first}'"))
            ),
            "the example's message",
            15,
        )
        .await?;
    s.finish(&[]).await
}

example_test!(a01_data_channels, 60, data_channels("a01", Input::Stdin));
example_test!(
    a01_data_channels_file,
    60,
    data_channels("a01f", Input::File)
);

/// Chrome answers an offer held in `offer` and records channels and messages
/// in `window.t`.
async fn chrome_answer(page: &Page, offer: &Value) -> Result<Value> {
    page.run(&format!(
        r#"
        const offer = {offer};
        window.t = {{channels: [], messages: [], closes: 0, candidates: []}};
        const pc = new RTCPeerConnection();
        pc.onicecandidate = e => e.candidate && t.candidates.push(e.candidate.toJSON());
        pc.ondatachannel = ({{channel}}) => {{
            t.channels.push({{label: channel.label, id: channel.id, ordered: channel.ordered,
                             maxRetransmits: channel.maxRetransmits}});
            t.dc = channel;
            channel.binaryType = "arraybuffer";
            // Binary messages are recorded as their UTF-8 text.
            channel.onmessage = e => t.messages.push(typeof e.data === "string"
                ? ["string", e.data] : ["binary", new TextDecoder().decode(e.data)]);
            channel.onclose = () => t.closes++;
        }};
        await pc.setRemoteDescription(offer);
        await pc.setLocalDescription(await pc.createAnswer());
        const desc = await gathered(pc);
        return {{type: desc.type, sdp: desc.sdp}};
        "#,
    ))
    .await
}

/// A02 data-channels-create: the example offers its own channel "data".
/// Chrome sees exactly one channel, receives the first message and replies.
async fn data_channels_create(case: &str) -> Result<()> {
    let chrome = Chrome::launch(case, &[]).await?;
    let page = chrome.open_local(case, "").await?;
    let mut ex = Example::spawn("data-channels-create", &[]).await?;
    let offer = ex.wait_sdp("offer", 20).await?;
    let answer = chrome_answer(&page, &offer).await?;
    ex.write_line(&encode_sdp(&answer)).await?;
    page.wait(
        "window.__pcs[0].connectionState === 'connected'",
        "Chrome connection",
        30,
    )
    .await?;
    ex.wait_line("Data channel 'data'-'", 20).await?;
    ex.wait_line("Sending '", 20).await?;
    let sent = sent_text(&ex)[0].clone();
    page.wait(
        &format!("t.messages.some(m => m[1] === {})", js(&sent)),
        "the example's first message",
        10,
    )
    .await?;
    let t = page.eval("t").await?;
    ensure!(
        t["channels"].as_array().map(Vec::len) == Some(1) && t["channels"][0]["label"] == "data",
        "channels {t}"
    );
    ensure!(
        t["messages"][0] == json!(["string", sent]),
        "first message {t}"
    );
    let reply = format!("{case}-reply");
    page.eval(&format!("t.dc.send({})", js(&reply))).await?;
    ex.wait_line(&format!("Message from DataChannel 'data': '{reply}'"), 10)
        .await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    ensure!(
        page.eval("t.channels.length").await? == json!(1),
        "duplicate channel"
    );
    page.check_clean(&[])?;
    ensure!(ex.interrupt(15).await?.success());
    no_errors(&ex)
}

example_test!(a02_data_channels_create, 60, data_channels_create("a02"));

/// A03 data-channels-close: Chrome opens "foo"; the example sends a random
/// string every five seconds and closes after five sends. With
/// `browser_close`, Chrome closes after the first message instead. Either
/// close ends the example.
async fn data_channels_close(case: &str, browser_close: bool, input: Input) -> Result<()> {
    let chrome = Chrome::launch(case, &[]).await?;
    let page = chrome.open_local(case, "").await?;
    let offer = page
        .run(
            r#"
            window.t = {messages: [], closes: 0, opens: 0};
            const pc = new RTCPeerConnection();
            t.dc = pc.createDataChannel("foo");
            t.dc.onopen = () => t.opens++;
            t.dc.onclose = () => t.closes++;
            t.dc.onmessage = e => t.messages.push(e.data);
            await pc.setLocalDescription(await pc.createOffer());
            const desc = await gathered(pc);
            window.pc = pc;
            return encodeSdp(desc);
            "#,
        )
        .await?;
    let mut ex =
        start_with_offer("data-channels-close", &[], input, offer.as_str().unwrap()).await?;
    let answer = ex.wait_sdp("answer", 20).await?;
    page.eval(&format!("pc.setRemoteDescription({answer})"))
        .await?;
    page.wait("t.opens === 1", "channel open", 30).await?;
    ex.wait_line("Random messages will now be sent", 10).await?;
    let sends = if browser_close {
        ex.wait_line("Sending '", 15).await?;
        page.wait("t.messages.length === 1", "first message", 10)
            .await?;
        page.eval("t.dc.close()").await?;
        1
    } else {
        ex.wait_line("Sent times out. Closing data channel", 45)
            .await?;
        5
    };
    page.wait("t.closes === 1", "Chrome close event", 15)
        .await?;
    ex.wait_line("closed.", 15).await?;
    let status = ex.wait_exit(15).await?;
    ensure!(status.success(), "data-channels-close exited with {status}");
    let sent = sent_text(&ex);
    let messages: Vec<String> = serde_json::from_value(page.eval("t.messages").await?)?;
    ensure!(
        messages == sent,
        "Chrome received {messages:?}, example sent {sent:?}"
    );
    ensure!(
        sent.len() == sends,
        "sent {} messages, expected {sends}",
        sent.len()
    );
    page.check_clean(&[])?;
    no_errors(&ex)
}

example_test!(
    a03_data_channels_close_default,
    75,
    data_channels_close("a03", false, Input::Stdin)
);
example_test!(
    a03_data_channels_close_by_browser,
    45,
    data_channels_close("a03b", true, Input::Stdin)
);
example_test!(
    a03_data_channels_close_file,
    45,
    data_channels_close("a03f", true, Input::File)
);

/// The requester's latest buffer event: `High` or `Low`.
fn last_flow_event(ex: &Example) -> Option<&'static str> {
    ex.lines().iter().rev().find_map(|l| {
        if l.text.contains("OnBufferedAmountHigh") {
            Some("High")
        } else if l.text.contains("OnBufferedAmountLow") {
            Some("Low")
        } else {
            None
        }
    })
}

fn throughputs(ex: &Example) -> Vec<f64> {
    ex.stdout()
        .iter()
        .filter_map(|l| l.strip_prefix("Throughput is about "))
        .filter_map(|r| r.split(' ').next()?.parse().ok())
        .collect()
}

/// A04 with Chrome as the receiving responder: the example's requester sends
/// unordered, zero-retransmit 1 KiB messages under its buffer thresholds.
async fn flow_control_browser_responder() -> Result<()> {
    let chrome = Chrome::launch("a04r", &[]).await?;
    let page = chrome.open_local("a04r", "").await?;
    let mut ex = Example::spawn("data-channels-flow-control", &["--role", "requester"]).await?;
    let offer = ex.wait_sdp("offer", 20).await?;
    page.eval("window.bytes = 0; window.chunks = 0; window.sizes = {}")
        .await?;
    let answer = chrome_answer(&page, &offer).await?;
    ex.write_line(&encode_sdp(&answer)).await?;
    page.wait("t.channels.length === 1", "the requester's channel", 30)
        .await?;
    page.eval("t.dc.onmessage = e => { const n = e.data.byteLength ?? e.data.length ?? e.data.size; window.bytes += n; window.chunks++; window.sizes[n] = (window.sizes[n] || 0) + 1; }; 0")
        .await?;
    let ch = page.eval("t.channels[0]").await?;
    ensure!(
        ch["label"] == "data" && ch["ordered"] == json!(false) && ch["maxRetransmits"] == json!(0),
        "channel parameters {ch}"
    );
    page.wait(
        "window.bytes > 4 * 1024 * 1024",
        "4 MiB delivered to Chrome",
        30,
    )
    .await?;
    // Stall Chrome so nothing is acknowledged: the requester must pause at
    // the high-water mark rather than queue without bound. It may already be
    // paused when the stall starts. The channel allows no retransmission, so
    // SCTP may abandon unacknowledged chunks (RFC 3758) and drain the buffer
    // even while Chrome is stopped.
    chrome.freeze(true)?;
    let paused = ex
        .wait_from(0, "a paused requester", 10, |_| {
            (last_flow_event(&ex) == Some("High")).then_some(())
        })
        .await;
    chrome.freeze(false)?;
    paused.context("the requester never paused at the high-water mark")?;
    let resumed_at = page.eval("window.bytes").await?.as_u64().unwrap_or(0);
    page.wait(
        &format!("window.bytes > {resumed_at} + 1024 * 1024"),
        "delivery after Chrome resumed",
        15,
    )
    .await?;
    ensure!(
        ex.count("OnBufferedAmountLow") > 0,
        "the requester never resumed below the low-water mark"
    );
    // One snapshot: messages keep arriving between separate evaluations.
    let snap = page
        .eval("({bytes: window.bytes, chunks: window.chunks, sizes: window.sizes})")
        .await?;
    let (bytes, chunks) = (
        snap["bytes"].as_u64().unwrap_or(0),
        snap["chunks"].as_u64().unwrap_or(0),
    );
    ensure!(
        bytes == chunks * 1024 && snap["sizes"].as_object().map(|m| m.len()) == Some(1),
        "message boundaries lost: {snap}"
    );
    eprintln!("delivered {chunks} messages of 1 KiB to Chrome");
    page.check_clean(&[])?;
    ensure!(ex.interrupt(15).await?.success());
    no_errors(&ex)
}

example_test!(
    a04_flow_control_browser_responder,
    75,
    flow_control_browser_responder()
);

/// A04 with Chrome as the sending requester, applying the same thresholds.
async fn flow_control_browser_requester() -> Result<()> {
    let chrome = Chrome::launch("a04q", &[]).await?;
    let page = chrome.open_local("a04q", "").await?;
    let offer = page
        .run(
            r#"
            window.t = {high: 0, low: 0, sent: 0, open: false};
            const pc = window.pc = new RTCPeerConnection();
            const dc = t.dc = pc.createDataChannel("data", {ordered: false, maxRetransmits: 0});
            dc.bufferedAmountLowThreshold = 512 * 1024;
            const chunk = new Uint8Array(1024);
            let paused = false;
            const pump = () => {
                while (dc.readyState === "open" && dc.bufferedAmount < 1024 * 1024) {
                    dc.send(chunk);
                    t.sent++;
                }
                if (dc.readyState === "open" && !paused) { paused = true; t.high++; }
            };
            dc.onbufferedamountlow = () => { if (paused) { paused = false; t.low++; pump(); } };
            dc.onopen = () => { t.open = true; pump(); };
            await pc.setLocalDescription(await pc.createOffer());
            return encodeSdp(await gathered(pc));
            "#,
        )
        .await?;
    let mut ex = start_with_offer(
        "data-channels-flow-control",
        &["--role", "responder"],
        Input::Stdin,
        offer.as_str().unwrap(),
    )
    .await?;
    let answer = ex.wait_sdp("answer", 20).await?;
    page.eval(&format!("pc.setRemoteDescription({answer})"))
        .await?;
    page.wait("t.open", "channel open", 30).await?;
    ex.wait_line("[responder] Data channel open", 20).await?;
    page.wait(
        "t.high >= 3 && t.low >= 3",
        "three pause and resume cycles",
        30,
    )
    .await?;
    ex.wait_from(0, "three throughput reports", 20, |_| {
        (throughputs(&ex).len() >= 3).then_some(())
    })
    .await?;
    let rates = throughputs(&ex);
    ensure!(
        rates.iter().skip(1).all(|v| *v > 0.0),
        "throughput {rates:?}"
    );
    page.check_clean(&[])?;
    ensure!(ex.interrupt(15).await?.success());
    no_errors(&ex)
}

example_test!(
    a04_flow_control_browser_requester,
    75,
    flow_control_browser_requester()
);

/// A05 data-channels-offer with Chrome as the answering side. The harness is
/// the answer service: it receives the gathered offer and returns Chrome's
/// gathered answer to the example's `/sdp` route.
async fn data_channels_offer() -> Result<()> {
    let chrome = Chrome::launch("a05", &[]).await?;
    let page = chrome.open_local("a05", "").await?;
    let mut answer_service = Capture::bind().await?;
    let offer_port = free_port();
    let offer_addr = format!("127.0.0.1:{offer_port}");
    let mut ex = Example::spawn(
        "data-channels-offer",
        &[
            "--offer-address",
            &offer_addr,
            "--answer-address",
            &answer_service.addr().to_string(),
        ],
    )
    .await?;
    let offer: Value = serde_json::from_str(&answer_service.next("/sdp", 30).await?)?;
    ensure!(offer["type"] == "offer", "posted {offer}");
    ensure!(
        offer["sdp"].as_str().unwrap().contains("a=candidate"),
        "the gathered offer carries no candidates"
    );
    let answer = chrome_answer(&page, &offer).await?;
    wait_listening(offer_port, 10).await?;
    let (status, _) = post(&format!("http://{offer_addr}/sdp"), &answer.to_string()).await?;
    ensure!(status == 200, "answer returned {status}");
    page.wait(
        "window.__pcs[0].connectionState === 'connected'",
        "connection",
        30,
    )
    .await?;
    page.wait("t.channels.length === 1", "the offerer's channel", 15)
        .await?;
    ex.wait_line("Data channel 'data'-'", 15).await?;
    ex.wait_line("Sending '", 15).await?;
    let sent = sent_text(&ex)[0].clone();
    page.wait(
        &format!(
            "t.messages.some(m => m[0] === 'binary' && m[1] === {})",
            js(&sent)
        ),
        "the offerer's binary message",
        10,
    )
    .await?;
    page.eval("t.dc.send('from-chrome')").await?;
    ex.wait_line("Message from DataChannel 'data': 'from-chrome'", 10)
        .await?;
    page.check_clean(&[])?;
    ensure!(ex.interrupt(15).await?.success());
    no_errors(&ex)
}

example_test!(a05_data_channels_offer, 60, data_channels_offer());

/// A06 data-channels-answer with Chrome as the offering side. The harness is
/// the offer service: it posts Chrome's gathered offer and receives the
/// example's answer.
async fn data_channels_answer() -> Result<()> {
    let chrome = Chrome::launch("a06", &[]).await?;
    let page = chrome.open_local("a06", "").await?;
    let mut offer_service = Capture::bind().await?;
    let answer_port = free_port();
    let answer_addr = format!("127.0.0.1:{answer_port}");
    let mut ex = Example::spawn(
        "data-channels-answer",
        &[
            "--offer-address",
            &offer_service.addr().to_string(),
            "--answer-address",
            &answer_addr,
        ],
    )
    .await?;
    let offer = page
        .run(
            r#"
            window.t = {messages: [], opens: 0};
            const pc = window.pc = new RTCPeerConnection();
            t.dc = pc.createDataChannel("chrome");
            t.dc.onopen = () => t.opens++;
            t.dc.binaryType = "arraybuffer";
            t.dc.onmessage = e => t.messages.push(typeof e.data === "string"
                ? "string:" + e.data : "binary:" + new TextDecoder().decode(e.data));
            await pc.setLocalDescription(await pc.createOffer());
            const desc = await gathered(pc);
            return {type: desc.type, sdp: desc.sdp};
            "#,
        )
        .await?;
    ex.wait_line("Waiting for offer", 20).await?;
    wait_listening(answer_port, 10).await?;
    let (status, _) = post(&format!("http://{answer_addr}/sdp"), &offer.to_string()).await?;
    ensure!(status == 200, "offer returned {status}");
    let answer: Value = serde_json::from_str(&offer_service.next("/sdp", 30).await?)?;
    ensure!(answer["type"] == "answer", "posted {answer}");
    page.eval(&format!("pc.setRemoteDescription({answer})"))
        .await?;
    page.wait("t.opens === 1", "channel open", 30).await?;
    ex.wait_line("Data channel 'chrome'-'", 15).await?;
    page.eval("t.dc.send('from-chrome')").await?;
    ex.wait_line("Message from DataChannel 'chrome': 'from-chrome'", 10)
        .await?;
    ex.wait_line("Sending '", 15).await?;
    let sent = sent_text(&ex)[0].clone();
    page.wait(
        &format!("t.messages.includes({})", js(format!("binary:{sent}"))),
        "the answerer's binary message",
        10,
    )
    .await?;
    page.check_clean(&[])?;
    ensure!(ex.interrupt(15).await?.success());
    no_errors(&ex)
}

example_test!(a06_data_channels_answer, 60, data_channels_answer());

/// A07 data-channels-simple: the example serves its demo page on port 8080
/// and answers the page's offer and trickled candidates over HTTP. The page
/// gets the greeting and the example logs the page's message.
async fn data_channels_simple() -> Result<()> {
    let mut ex = Example::spawn("data-channels-simple", &[]).await?;
    wait_listening(8080, 20).await?;
    let chrome = Chrome::launch("a07", &[]).await?;
    let page = chrome.open("http://127.0.0.1:8080/", "").await?;
    page.wait(
        "document.getElementById('log').textContent.includes('DataChannel opened')",
        "the demo's channel",
        30,
    )
    .await?;
    page.wait(
        "document.getElementById('log').textContent.includes('Server: Hello from Rust server!')",
        "the example's greeting",
        15,
    )
    .await?;
    page.set_value("#msg", "a07-hello").await?;
    page.click("#sendBtn").await?;
    ex.wait_line("Received from 'chat': a07-hello", 10).await?;
    ensure!(
        ex.count("New DataChannel: 'chat'") == 1,
        "channel announced {} times",
        ex.count("New DataChannel: 'chat'")
    );
    page.check_clean(&[])?;
    // The example has no Ctrl-C handler; stop it and check it logged no error.
    ex.interrupt(15).await.ok();
    no_errors(&ex)
}

example_test!(a07_data_channels_simple, 60, data_channels_simple());
