//! Signaling flows shared by several examples.
use crate::{
    cdp::{Chrome, Page},
    process::{Example, decode_sdp, encode_sdp},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::Path;

/// How the base64 offer reaches an example that reads one.
#[derive(Clone, Copy, PartialEq)]
pub enum Input {
    Stdin,
    /// `--input-sdp-file`, written with the trailing newline an editor adds.
    File,
}

pub struct Session {
    pub chrome: Chrome,
    pub page: Page,
    pub ex: Example,
    pub offer: Value,
    pub answer: Value,
}

/// Hand an offer to an example through stdin or `--input-sdp-file`.
pub async fn start_with_offer(
    example: &str,
    args: &[&str],
    input: Input,
    offer_b64: &str,
) -> Result<Example> {
    let mut args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let dir = std::env::temp_dir().join(format!("webrtc-run-{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&dir)?;
    if input == Input::File {
        let file = dir.join("offer.txt");
        std::fs::write(&file, format!("{offer_b64}\n"))?;
        args.push("--input-sdp-file".into());
        args.push(file.display().to_string());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut ex = Example::spawn_in(example, &refs, dir).await?;
    if input == Input::Stdin {
        ex.write_line(offer_b64).await?;
    }
    Ok(ex)
}

/// Serve the jsfiddle demo for `example` and open it. webrtc checks in a demo
/// for some examples; the others use the same upstream demo checked in at the
/// pinned rtc revision.
pub async fn open_demo(chrome: &Chrome, example: &str, init: &str) -> Result<Page> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // Examples whose README sends the reader to another example's page.
    let demo = match example {
        "simulcast_add_transceiver_from_kind" => "simulcast",
        other => other,
    };
    let src = [root.join("examples"), root.join("rtc/examples")]
        .into_iter()
        .map(|d| d.join(demo).join("jsfiddle"))
        .find(|d| d.join("demo.html").exists())
        .with_context(|| format!("no jsfiddle demo for {example}"))?;
    let read = |f: &str| std::fs::read_to_string(src.join(f));
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><style>{}</style></head>\
         <body>{}<script>{}</script></body></html>",
        read("demo.css").unwrap_or_default(),
        read("demo.html")?,
        read("demo.js")?
    );
    let page = chrome.dir.join(format!("{example}.html"));
    std::fs::write(&page, html)?;
    chrome
        .open(&format!("file://{}", page.display()), init)
        .await
}

/// Load the example's jsfiddle demo, which offers. Paste the offer into the
/// example, paste its answer back and press Start Session.
pub async fn fiddle_offer(
    case: &str,
    example: &str,
    args: &[&str],
    input: Input,
    init: &str,
) -> Result<Session> {
    fiddle_offer_in(case, example, args, input, init, &[]).await
}

/// [`fiddle_offer`] with extra Chrome launch flags.
pub async fn fiddle_offer_in(
    case: &str,
    example: &str,
    args: &[&str],
    input: Input,
    init: &str,
    chrome_args: &[&str],
) -> Result<Session> {
    crate::process::build(example).await?;
    let chrome = Chrome::launch(case, chrome_args).await?;
    let page = open_demo(&chrome, example, init).await?;
    page.wait(
        "document.getElementById('localSessionDescription').value",
        "the demo's browser SDP",
        20,
    )
    .await?;
    let offer_b64 = page
        .eval_str("document.getElementById('localSessionDescription').value")
        .await?;
    let offer = decode_sdp(&offer_b64)
        .ok_or_else(|| anyhow::anyhow!("demo produced an undecodable SDP"))?;
    ensure!(offer["type"] == "offer", "demo did not offer");
    let ex = start_with_offer(example, args, input, &offer_b64).await?;
    let answer = ex.wait_sdp("answer", 30).await?;
    page.set_value("#remoteSessionDescription", &encode_sdp(&answer))
        .await?;
    page.click("[onclick*='startSession']").await?;
    Ok(Session {
        chrome,
        page,
        ex,
        offer,
        answer,
    })
}

/// Like [`fiddle_offer`] for a local page: `page_setup` is the body of an
/// async function that builds `pc`; its gathered offer goes to the example and
/// the answer comes back.
pub async fn local_offer(
    case: &str,
    example: &str,
    args: &[&str],
    input: Input,
    page_setup: &str,
    chrome_args: &[&str],
) -> Result<Session> {
    crate::process::build(example).await?;
    let chrome = Chrome::launch(case, chrome_args).await?;
    let page = chrome.open_local(case, "").await?;
    let offer = page
        .run(&format!(
            "{page_setup}\nawait pc.setLocalDescription(await pc.createOffer());\n\
             await gathered(pc);\nwindow.pc = pc;\nreturn pc.localDescription.toJSON();"
        ))
        .await?;
    ensure!(offer["type"] == "offer", "the page did not offer: {offer}");
    let ex = start_with_offer(example, args, input, &encode_sdp(&offer)).await?;
    let answer = ex.wait_sdp("answer", 30).await?;
    page.run(&format!("await pc.setRemoteDescription({answer});"))
        .await?;
    Ok(Session {
        chrome,
        page,
        ex,
        offer,
        answer,
    })
}

impl Session {
    /// Wait for Chrome's peer to connect.
    pub async fn connected(&self) -> Result<()> {
        self.page
            .wait(
                "window.__pcs[0] && window.__pcs[0].connectionState === 'connected'",
                "Chrome peer connection",
                30,
            )
            .await
    }

    /// Verify both the signaled answer and the role of Chrome's live transport.
    pub async fn check_dtls_role(&self, example_client: bool) -> Result<()> {
        let (setup, role) = if example_client {
            ("active", "server")
        } else {
            ("passive", "client")
        };
        let actual =
            crate::process::setup(self.answer["sdp"].as_str().context("missing answer SDP")?);
        ensure!(actual == setup, "expected setup {setup}, got {actual}");
        let live = self
            .page
            .eval_str("__stats('transport').then(t => t[0].dtlsRole)")
            .await?;
        ensure!(live == role, "expected Chrome DTLS role {role}, got {live}");
        Ok(())
    }

    /// Stop the example with Ctrl-C and require a clean exit.
    pub async fn finish(mut self, allowed: &[&str]) -> Result<()> {
        self.page.check_clean(allowed)?;
        let status = self.ex.interrupt(15).await?;
        ensure!(status.success(), "{} exited with {status}", self.ex.name);
        no_errors(&self.ex)
    }
}

/// Fail on error lines on the example's standard error.
pub fn no_errors(ex: &Example) -> Result<()> {
    let errors: Vec<_> = ex
        .lines()
        .into_iter()
        .filter(|l| l.err && (l.text.contains("ERROR") || l.text.contains("panicked")))
        .map(|l| l.text)
        .collect();
    ensure!(errors.is_empty(), "{} reported errors: {errors:?}", ex.name);
    Ok(())
}

pub fn js(v: impl serde::Serialize) -> String {
    json!(v).to_string()
}
