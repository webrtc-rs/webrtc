//! G06 custom-runtime: a peer connection on the example's own runtime,
//! neither Tokio nor smol, answering Chrome and echoing its data channel.
use crate::flows::{Input, js, local_offer, no_errors};
use anyhow::{Result, ensure};

async fn custom_runtime() -> Result<()> {
    let setup = r#"
        const pc = new RTCPeerConnection();
        window.__dc = pc.createDataChannel("rt");
        window.__echo = [];
        __dc.onmessage = e => window.__echo.push(e.data);
    "#;
    let mut s = local_offer(
        "g06",
        "custom-runtime",
        &["--answer"],
        Input::Stdin,
        setup,
        &[],
    )
    .await?;
    // The capability walk-through runs first, all on the custom runtime.
    for line in [
        "running on a custom runtime: my-runtime",
        "tick 2",
        "timeout on a pending future => Err(Elapsed)",
        "hello from a spawned task",
        "udp: received \"ping\" from 127.0.0.1:",
    ] {
        s.ex.wait_line(line, 5).await?;
    }
    s.connected().await?;
    s.page
        .wait("window.__dc.readyState === 'open'", "the data channel", 15)
        .await?;
    s.ex.wait_line("data channel 'rt' open on my-runtime", 10)
        .await?;
    let messages = ["one", "two", "three"];
    for m in messages {
        s.page
            .eval(&format!("window.__dc.send({}); true", js(m)))
            .await?;
    }
    let expected: Vec<String> = messages
        .iter()
        .map(|m| format!("echo from my-runtime: {m}"))
        .collect();
    s.page
        .wait(
            &format!("JSON.stringify(window.__echo) === {}", js(js(&expected))),
            "the echoes",
            10,
        )
        .await?;
    for m in messages {
        ensure!(
            s.ex.count(&format!("data channel 'rt' got '{m}'")) == 1,
            "the example did not log '{m}' once"
        );
    }
    // Chrome hanging up ends the example.
    s.page.check_clean(&[])?;
    s.page.eval("pc.close(); true").await?;
    s.ex.wait_line("answer done", 60).await?;
    let status = s.ex.wait_exit(10).await?;
    ensure!(status.success(), "custom-runtime exited with {status}");
    no_errors(&s.ex)
}

example_test!(g06_custom_runtime, 120, custom_runtime());
