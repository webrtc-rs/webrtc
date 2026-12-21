//! F01/F02 udp-mux and tcp-mux: several Chrome sessions share the one port
//! the example binds, each with its own data channel.
use crate::{
    cdp::{Chrome, Page},
    flows::{js, no_errors},
    http::wait_listening,
    process::Example,
};
use anyhow::{Result, ensure};
use std::time::Duration;

const PORT: u16 = 9002;
const TABS: usize = 3;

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

async fn mux(case: &str, example: &str, protocol: &str, greeting: &str) -> Result<()> {
    let mut ex = Example::spawn(example, &[]).await?;
    wait_listening(8080, 60).await?;
    ex.wait_line(&format!("mux: all sessions share 0.0.0.0:{PORT}"), 10)
        .await?;
    let chrome = Chrome::launch(case, &[]).await?;
    let mut tabs = vec![];
    for _ in 0..TABS {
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
        let pair = page.eval("__pair()").await?;
        ensure!(
            pair["protocol"] == protocol && pair["remotePort"] == PORT,
            "tab {n} connected over {pair}"
        );
        if protocol == "tcp" {
            ensure!(pair["remote"] == "host", "tab {n} pair {pair}");
        }
        ids.push(page.eval_str("sessionId").await?);
    }
    ids.sort();
    ids.dedup();
    ensure!(ids.len() == TABS, "session ids {ids:?}");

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
    let pair = late.eval("__pair()").await?;
    ensure!(
        pair["protocol"] == protocol && pair["remotePort"] == PORT,
        "the late tab connected over {pair}"
    );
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
