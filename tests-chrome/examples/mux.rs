//! F01/F02 udp-mux and tcp-mux: several Chrome sessions share the one port
//! the example binds, each with its own data channel.
use crate::{
    cdp::{Chrome, Page},
    flows::{js, no_errors},
    http::{post, wait_listening},
    process::Example,
};
use anyhow::{Result, ensure};
use serde_json::json;
use std::time::Duration;

const PORT: u16 = 9002;

/// Text the demo page has logged.
async fn log(page: &Page) -> Result<String> {
    page.eval_str("document.getElementById('log').textContent")
        .await
}

/// Sends `text` from a tab and waits for the example to log it under that
/// tab's session.
async fn send(ex: &Example, page: &Page, text: &str) -> Result<()> {
    let id = page.eval_str("sessionId").await?;
    page.set_value("#msg", text).await?;
    page.click("#sendBtn").await?;
    ex.wait_line(&format!("[session {id}] 'chat': {text}"), 10)
        .await?;
    Ok(())
}

/// Checks that `page` connected over the shared port, by `protocol`.
///
/// Every candidate the example signaled is on that port, active TCP candidates aside (RFC 6544
/// signals those on the discard port 9, as they only dial out), and Chrome's selected pair ends
/// there.
///
/// The remote end of a peer-reflexive pair is the source of a check Chrome received, though,
/// which a NAT on the host can rewrite: Docker masquerades traffic from its bridge address on
/// CI runners, so a check the example sends from that address can reach Chrome from another
/// port, and Chrome hides a peer-reflexive address. Such a pair is accepted over UDP, as the
/// example has no other socket to have sent the check from.
async fn check_pair(page: &Page, protocol: &str, what: &str) -> Result<()> {
    let sdp = page.eval_str("pc.remoteDescription.sdp").await?;
    let candidates: Vec<Vec<&str>> = sdp
        .lines()
        .filter_map(|line| line.strip_prefix("a=candidate:"))
        .map(|candidate| candidate.split_whitespace().collect::<Vec<_>>())
        .filter(|fields| !fields.windows(2).any(|w| w == ["tcptype", "active"]))
        .collect();
    ensure!(
        !candidates.is_empty()
            && candidates.iter().all(|fields| {
                fields
                    .get(2)
                    .is_some_and(|t| t.eq_ignore_ascii_case(protocol))
                    && fields.get(5) == Some(&PORT.to_string().as_str())
            }),
        "{what} was signaled candidates off the shared port: {sdp}"
    );
    let pair = page.eval("__pair()").await?;
    ensure!(
        pair["protocol"] == protocol
            && (pair["remotePort"] == PORT || (protocol == "udp" && pair["remote"] == "prflx")),
        "{what} connected over {pair}"
    );
    if protocol == "tcp" {
        ensure!(pair["remote"] == "host", "{what} pair {pair}");
    }
    Ok(())
}

async fn mux(case: &str, example: &str, protocol: &str, greeting: &str) -> Result<()> {
    let mut ex = Example::spawn(example, &[]).await?;
    wait_listening(8080, 60).await?;
    ex.wait_line(&format!("mux: all sessions share 0.0.0.0:{PORT}"), 10)
        .await?;
    let chrome = Chrome::launch(case, &[]).await?;
    let mut tabs = vec![];
    let sessions = if std::env::var("CHROME_TEST_LOAD").as_deref() == Ok("extended") {
        6
    } else {
        3
    };
    for _ in 0..sessions {
        tabs.push(chrome.open("http://127.0.0.1:8080/", "").await?);
    }
    let mut ids = vec![];
    for (n, page) in tabs.iter().enumerate() {
        page.wait(
            &format!(
                "document.getElementById('log').textContent.includes({})",
                js(format!("Server: {greeting}"))
            ),
            &format!("the greeting in tab {n}"),
            20,
        )
        .await?;
        check_pair(page, protocol, &format!("tab {n}")).await?;
        ids.push(page.eval_str("sessionId").await?);
    }
    ids.sort();
    ids.dedup();
    ensure!(ids.len() == sessions, "session ids {ids:?}");

    // Each session's messages arrive under its own id.
    for (n, page) in tabs.iter().enumerate() {
        send(&ex, page, &format!("message from tab {n}")).await?;
    }
    for id in &ids {
        ensure!(
            ex.count(&format!("[session {id}] data channel 'chat' open")) == 1,
            "session {id} opened its channel {} times",
            ex.count(&format!("[session {id}] data channel 'chat' open"))
        );
    }

    // Exercise HTTP validation on `/offer` and `/candidate`: invalid session
    // IDs are rejected with 400, and a duplicate live session ID is rejected
    // without disturbing the existing session.
    let overlong = "a".repeat(129);
    for (variant, bad_id) in [
        ("empty", ""),
        ("newline", "bad\nid"),
        ("overlong", overlong.as_str()),
    ] {
        let offer_body = json!({
            "session_id": bad_id,
            "offer": {"type": "offer", "sdp": "v=0\r\n"}
        })
        .to_string();
        let (status, _) = post("http://127.0.0.1:8080/offer", &offer_body).await?;
        ensure!(status == 400, "/offer with {bad_id:?} returned {status}");

        let cand_body = json!({
            "session_id": bad_id,
            "candidate": {"candidate": ""}
        })
        .to_string();
        let (status, _) = post("http://127.0.0.1:8080/candidate", &cand_body).await?;
        ensure!(
            status == 400,
            "/candidate with {bad_id:?} returned {status}"
        );
        eprintln!("CHROME_VARIANT invalid-{variant}");
    }
    let dup_body = json!({
        "session_id": ids[0],
        "offer": {"type": "offer", "sdp": "v=0\r\n"}
    })
    .to_string();
    let (status, body) = post("http://127.0.0.1:8080/offer", &dup_body).await?;
    ensure!(
        status == 500 && body.contains("session ID already exists"),
        "duplicate /offer returned {status}: {body}"
    );

    // Candidate-before-offer: queue a Chrome peer's real candidate on a fresh
    // session ID before posting its offer, then verify the session connects.
    let early = chrome.open_local(&format!("{case}-early"), "").await?;
    let early_data = early
        .run(
            r#"
            window.t = {messages: [], candidates: []};
            const pc = window.pc = new RTCPeerConnection();
            pc.onicecandidate = e => {
                if (e.candidate && e.candidate.candidate) t.candidates.push(e.candidate.toJSON());
            };
            const dc = window.dc = pc.createDataChannel("chat");
            dc.onmessage = e => t.messages.push(e.data);
            await pc.setLocalDescription(await pc.createOffer());
            const desc = await gathered(pc);
            const strip = s => s.replace(/^a=(?:candidate:.*|end-of-candidates)\r\n/gm, "");
            return {offer: {type: desc.type, sdp: strip(desc.sdp)}, candidates: t.candidates};
            "#,
        )
        .await?;
    let early_id = format!("{case}-early-session");
    let early_candidates = early_data["candidates"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        !early_candidates.is_empty(),
        "Chrome gathered no candidates for early-candidate check"
    );
    for cand in &early_candidates {
        let body = json!({"session_id": early_id, "candidate": cand}).to_string();
        let (status, _) = post("http://127.0.0.1:8080/candidate", &body).await?;
        ensure!(status == 202, "early /candidate returned {status}");
    }
    let offer_body = json!({"session_id": early_id, "offer": early_data["offer"]}).to_string();
    let (status, answer_body) = post("http://127.0.0.1:8080/offer", &offer_body).await?;
    ensure!(
        status == 200,
        "early-candidate /offer returned {status}: {answer_body}"
    );
    early
        .run(&format!("await pc.setRemoteDescription({answer_body});"))
        .await?;
    early
        .wait(
            &format!("t.messages.includes({})", js(greeting)),
            "greeting on candidate-before-offer session",
            20,
        )
        .await?;
    early.eval("dc.send('early-candidate-hello'); true").await?;
    ex.wait_line(
        &format!("[session {early_id}] 'chat': early-candidate-hello"),
        10,
    )
    .await?;
    early.check_clean(&[])?;
    early.eval("pc.close(); true").await?;

    // One session leaving does not disturb the others.
    let gone = tabs.remove(0);
    let gone_id = gone.eval_str("sessionId").await?;
    gone.eval("pc.close(); true").await?;
    ex.wait_line(&format!("[session {gone_id}] removed; "), 60)
        .await?;
    for (n, page) in tabs.iter().enumerate() {
        send(&ex, page, &format!("still here, tab {}", n + 1)).await?;
        let text = log(page).await?;
        ensure!(
            !text.contains("Connection state: disconnected") && !text.contains("failed"),
            "tab {} after one session left: {text}",
            n + 1
        );
    }

    // A late session joins on the same port.
    let late = chrome.open("http://127.0.0.1:8080/", "").await?;
    late.wait(
        &format!(
            "document.getElementById('log').textContent.includes({})",
            js(format!("Server: {greeting}"))
        ),
        "the greeting in the late tab",
        20,
    )
    .await?;
    check_pair(&late, protocol, "the late tab").await?;
    send(&ex, &late, "late message").await?;

    for page in tabs.iter().chain([&late]) {
        page.check_clean(&[])?;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let status = ex.interrupt(15).await?;
    ensure!(status.success(), "{example} exited with {status}");
    no_errors(&ex)
}

example_test!(
    f01_udp_mux,
    120,
    mux("f01", "udp-mux", "udp", "Hello from the shared UDP port!")
);
example_test!(
    f02_tcp_mux,
    120,
    mux("f02", "tcp-mux", "tcp", "Hello from the shared TCP port!")
);
