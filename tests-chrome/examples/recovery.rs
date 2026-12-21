//! E01/E02 FlexFEC. Chrome negotiates FlexFEC only with its field trials on,
//! so these cases enable them and require repair traffic both ways.
use crate::{
    cdp::Chrome,
    flows::{Input, local_offer, no_errors},
    media,
    process::{Example, encode_sdp, fixture},
};
use anyhow::{Result, ensure};
use std::time::Duration;

const PLAY: &str = "play-from-disk-fec";
const SAVE: &str = "save-to-disk-fec";
const FLEXFEC: &str =
    "--force-fieldtrials=WebRTC-FlexFEC-03-Advertised/Enabled/WebRTC-FlexFEC-03/Enabled/";

/// The counters of the last "Stats:" line after `prefix`, as numbers.
fn last_stats(ex: &Example) -> Vec<u64> {
    ex.stdout()
        .iter()
        .rev()
        .find_map(|l| l.strip_prefix("Stats: "))
        .map(|l| {
            l.split(|c: char| !c.is_ascii_digit() && c != '.')
                .filter(|t| !t.is_empty() && !t.contains('.'))
                .filter_map(|t| t.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Checks a recorded VP8 file has frames and decodes.
async fn check_file(ex: &Example) -> Result<()> {
    let path = ex.path("output.ivf");
    let frames = media::check_ivf(&path, b"VP80")?.0;
    ensure!(frames >= 10, "only {frames} VP8 frames recorded");
    let status = tokio::process::Command::new("ffmpeg")
        .args(["-v", "error", "-xerror", "-i"])
        .arg(path)
        .args(["-frames:v", "10", "-f", "null", "-"])
        .kill_on_drop(true)
        .status()
        .await?;
    ensure!(status.success(), "recorded VP8 did not decode");
    Ok(())
}

/// E01 play-from-disk-fec to Chrome: the example offers VP8 with FlexFEC,
/// drops one media packet in `n` (0: none) after the encoder, and Chrome
/// receives the repair stream and keeps decoding.
async fn browser_receive(case: &str, n: u32, file_answer: bool) -> Result<()> {
    let file = fixture("output_vp8.ivf");
    let drop = n.to_string();
    let mut args = vec!["--video", file.to_str().unwrap(), "--drop-one-in", &drop];
    if file_answer {
        args.extend(["--input-sdp-file", "answer.txt"]);
    }
    let mut tx = Example::spawn(PLAY, &args).await?;
    let offer = tx.wait_sdp("offer", 30).await?;
    let sdp = offer["sdp"].as_str().unwrap_or("");
    ensure!(
        sdp.contains("flexfec-03/90000") && sdp.contains("a=ssrc-group:FEC-FR "),
        "the offer does not protect the video: {sdp}"
    );
    let chrome = Chrome::launch(case, &[FLEXFEC]).await?;
    let page = chrome.open_local(case, "").await?;
    let answer = page
        .run(&format!(
            r#"
        window.pc = new RTCPeerConnection();
        pc.ontrack = e => window.video = sink(e.track);
        await pc.setRemoteDescription({offer});
        await pc.setLocalDescription(await pc.createAnswer());
        return (await gathered(pc)).toJSON();"#
        ))
        .await?;
    ensure!(
        answer["sdp"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("flexfec-03/90000"),
        "Chrome did not accept FlexFEC"
    );
    if file_answer {
        std::fs::write(tx.path("answer.txt"), format!("{}\n", encode_sdp(&answer)))?;
        tx.write_line("").await?;
    } else {
        tx.write_line(&encode_sdp(&answer)).await?;
    }
    if n == 0 {
        tx.wait_line("dropping disabled", 10).await?;
    } else {
        tx.wait_line(&format!("dropping 1 media packet in {n} at the wire"), 10)
            .await?;
    }
    tx.wait_line("Connected! Starting media stream.", 20)
        .await?;
    tx.wait_line("Stats: Media: 300,", 20).await?;
    page.wait(
        "window.video && window.video.videoWidth > 0 && \
         __sum('inbound-rtp', 'video', 'framesDecoded').then(n => n >= 30)",
        "VP8 decode",
        15,
    )
    .await?;
    // Media, FEC, Dropped as the example counts them.
    let stats = last_stats(&tx);
    ensure!(stats.len() >= 3, "unparsed stats {stats:?}");
    let (media, fec, dropped) = (stats[0], stats[1], stats[2]);
    ensure!(fec > 0, "no repair packets sent: {stats:?}");
    if n == 0 {
        ensure!(
            dropped == 0,
            "{dropped} packets dropped without induced loss"
        );
    } else {
        let expected = media / n as u64;
        ensure!(
            dropped + 1 >= expected && dropped <= expected + 1,
            "{dropped} dropped of {media} at 1 in {n}"
        );
    }
    let received = page
        .eval("__sum('inbound-rtp', 'video', 'fecPacketsReceived')")
        .await?
        .as_u64()
        .unwrap_or(0);
    ensure!(received > 0, "Chrome counted no FEC packets");
    let lost = page
        .eval("__sum('inbound-rtp', 'video', 'packetsLost')")
        .await?
        .as_i64()
        .unwrap_or(0);
    if n == 0 {
        ensure!(lost <= 2, "{lost} packets lost without induced loss");
    } else {
        // Every drop is either repaired from FEC or retransmitted after a
        // NACK; Chrome must keep decoding through them.
        let before = page
            .eval("__sum('inbound-rtp', 'video', 'framesDecoded')")
            .await?
            .as_f64()
            .unwrap_or(0.0);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let after = page
            .eval("__sum('inbound-rtp', 'video', 'framesDecoded')")
            .await?
            .as_f64()
            .unwrap_or(0.0);
        ensure!(
            after > before + 30.0,
            "decoding stalled: {before} then {after}"
        );
    }
    page.check_clean(&[])?;
    ensure!(
        tx.interrupt(10).await?.success(),
        "{PLAY} did not exit cleanly"
    );
    no_errors(&tx)
}

/// E02 save-to-disk-fec from Chrome: Chrome sends VP8 protected by FlexFEC,
/// the example routes the repair stream and records playable VP8.
async fn browser_send(case: &str, input: Input) -> Result<()> {
    let mut s = local_offer(
        case,
        SAVE,
        &[],
        input,
        r#"
        const pc = new RTCPeerConnection();
        const source = pattern("magenta", 320, 240);
        const t = pc.addTransceiver(source.track, {direction: "sendonly"});
        t.setCodecPreferences(RTCRtpSender.getCapabilities("video").codecs
            .filter(c => /video\/(vp8|flexfec-03)$/i.test(c.mimeType)));
        "#,
        &[FLEXFEC],
    )
    .await?;
    let offer = s.offer["sdp"].as_str().unwrap_or("").to_lowercase();
    ensure!(
        offer.contains("flexfec-03/90000"),
        "Chrome offered no FlexFEC"
    );
    s.connected().await?;
    let ssrcs = s
        .page
        .eval(
            "__stats('outbound-rtp').then(s => s.filter(x => x.kind === 'video').map(x => x.ssrc))",
        )
        .await?;
    let media_ssrc = ssrcs[0].as_u64().unwrap_or(0);
    s.ex.wait_line(
        &format!("FEC negotiated: media SSRC {media_ssrc} protected by repair SSRC "),
        15,
    )
    .await?;
    s.ex.wait_line("Stats: Media: 300 ", 20).await?;
    s.page.check_clean(&[])?;
    let status = s.ex.interrupt(10).await?;
    ensure!(status.success(), "{SAVE} exited with {status}");
    s.ex.wait_line("Done writing output.ivf", 5).await?;
    no_errors(&s.ex)?;
    check_file(&s.ex).await
}

example_test!(e01_play_fec_no_loss, 60, browser_receive("e01", 0, false));
example_test!(e01_play_fec_loss, 60, browser_receive("e01l", 10, false));
example_test!(e01_play_fec_file, 60, browser_receive("e01f", 5, true));
example_test!(e02_save_fec, 60, browser_send("e02", Input::Stdin));
example_test!(e02_save_fec_file, 60, browser_send("e02f", Input::File));
