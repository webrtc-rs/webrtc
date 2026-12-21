//! Media from and to files: playback from disk, recording to disk, renegotiation, playlist
//! control and insertable streams.
use crate::{
    cdp::{Chrome, Page},
    flows::{Input, Session, fiddle_offer, js, local_offer},
    media,
    process::fixture,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// A temporary directory for inputs or outputs of one case.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Result<Self> {
        let dir =
            std::env::temp_dir().join(format!("webrtc-media-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&dir)?;
        Ok(Self(dir))
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What a playback case sends.
#[derive(Clone, Copy)]
struct Play {
    /// The expected video MIME type and the fixture to send.
    video: Option<(&'static str, &'static str)>,
    audio: bool,
}

/// Wait until Chrome decodes the requested kinds with the expected codecs,
/// and check that nothing else arrives.
async fn check_playback(page: &Page, play: Play) -> Result<()> {
    if let Some((mime, _)) = play.video {
        page.wait(
            "__sum('inbound-rtp', 'video', 'framesDecoded').then(n => n > 30)",
            "decoded video frames",
            30,
        )
        .await?;
        let codecs: Vec<String> =
            serde_json::from_value(page.eval("__codecs('inbound-rtp')").await?)?;
        ensure!(
            codecs.iter().any(|c| c == mime),
            "Chrome decoded {codecs:?}, expected {mime}"
        );
        let size = page
            .eval(
                "__stats('inbound-rtp').then(s => s.filter(x => x.kind === 'video')\
                 .map(x => [x.frameWidth, x.frameHeight])[0])",
            )
            .await?;
        ensure!(size == serde_json::json!([176, 144]), "frame size {size}");
        let first = page
            .eval("__sum('inbound-rtp', 'video', 'framesDecoded')")
            .await?
            .as_f64()
            .unwrap_or(0.0);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let later = page
            .eval("__sum('inbound-rtp', 'video', 'framesDecoded')")
            .await?
            .as_f64()
            .unwrap_or(0.0);
        ensure!(later > first + 10.0, "video stalled at {first}..{later}");
    } else {
        let packets = page
            .eval("__sum('inbound-rtp', 'video', 'packetsReceived')")
            .await?;
        ensure!(packets == 0, "unrequested video arrived: {packets} packets");
    }
    if play.audio {
        page.wait(
            "__sum('inbound-rtp', 'audio', 'totalSamplesReceived').then(n => n > 48000)",
            "a second of audio",
            30,
        )
        .await?;
        let energy = page
            .eval("__sum('inbound-rtp', 'audio', 'totalAudioEnergy')")
            .await?;
        ensure!(energy.as_f64().unwrap_or(0.0) > 0.0, "silent audio");
        let codecs: Vec<String> =
            serde_json::from_value(page.eval("__codecs('inbound-rtp')").await?)?;
        ensure!(
            codecs.iter().any(|c| c == "audio/opus"),
            "audio codecs {codecs:?}"
        );
    } else {
        let packets = page
            .eval("__sum('inbound-rtp', 'audio', 'packetsReceived')")
            .await?;
        ensure!(packets == 0, "unrequested audio arrived: {packets} packets");
    }
    Ok(())
}

/// Arguments selecting the inputs, with a short audio prefix so a case can
/// reach end of stream.
fn play_args(play: Play, scratch: &Scratch) -> Result<Vec<String>> {
    let mut args = vec![];
    if let Some((_, file)) = play.video {
        args.push("--video".into());
        args.push(fixture(file).display().to_string());
    }
    if play.audio {
        let short = scratch.path("audio.ogg");
        media::ogg_prefix(&fixture("output.ogg"), 4.0, &short)?;
        args.push("--audio".into());
        args.push(short.display().to_string());
    }
    Ok(args)
}

/// Playback must end on its own once every requested stream reaches its end.
async fn finish_at_eof(mut s: Session) -> Result<()> {
    s.ex.wait_line("All media streaming completed", 40)
        .await
        .context("the example never finished its streams")?;
    let status = s.ex.wait_exit(10).await?;
    ensure!(status.success(), "exited with {status}");
    s.page.check_clean(&[])?;
    Ok(())
}

/// C01 play-from-disk-vpx through its demo page.
async fn play_vpx(case: &str, play: Play, input: Input) -> Result<()> {
    let scratch = Scratch::new()?;
    let mut args = play_args(play, &scratch)?;
    if matches!(play.video, Some(("video/vp9", _))) {
        args.push("--vp9".into());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let s = fiddle_offer(case, "play-from-disk-vpx", &args, input, "").await?;
    s.connected().await?;
    check_playback(&s.page, play).await?;
    finish_at_eof(s).await
}

const VP8: Option<(&str, &str)> = Some(("video/vp8", "output_vp8.ivf"));
const VP9: Option<(&str, &str)> = Some(("video/vp9", "output_vp9.ivf"));
const H264: Option<(&str, &str)> = Some(("video/h264", "output.264"));
const H265: Option<(&str, &str)> = Some(("video/h265", "output.265"));

macro_rules! play_case {
    ($name:ident, $f:ident, $case:expr, $video:expr, $audio:expr) => {
        example_test!(
            $name,
            60,
            $f(
                $case,
                Play {
                    video: $video,
                    audio: $audio
                },
                Input::Stdin
            )
        );
    };
}

play_case!(c01_play_vp8_opus, play_vpx, "c01", VP8, true);
play_case!(c01_play_vp9_opus, play_vpx, "c01v9", VP9, true);
play_case!(c01_play_vp8_only, play_vpx, "c01v", VP8, false);
play_case!(c01_play_vp9_only, play_vpx, "c01v9o", VP9, false);
play_case!(c01_play_opus_only, play_vpx, "c01a", None, true);

/// A page that offers to receive one audio and one video stream.
const RECV_AV: &str = r#"
    const pc = new RTCPeerConnection();
    // Chrome counts received audio, and its energy, only while an unmuted
    // element plays it.
    pc.ontrack = e => { const el = sink(e.track); el.muted = false; };
    pc.addTransceiver("video", {direction: "recvonly"});
    pc.addTransceiver("audio", {direction: "recvonly"});
"#;

/// Whether this Chrome can receive HEVC.
async fn chrome_hevc() -> Result<bool> {
    let chrome = Chrome::launch("hevc-probe", &[]).await?;
    let page = chrome.open_local("hevc-probe", "").await?;
    Ok(page
        .eval(
            "RTCRtpReceiver.getCapabilities('video').codecs.some(c => c.mimeType === 'video/H265')",
        )
        .await?
        == true)
}

/// C02 play-from-disk-h26x through a local page.
async fn play_h26x(case: &str, play: Play, input: Input) -> Result<()> {
    let scratch = Scratch::new()?;
    let mut args = play_args(play, &scratch)?;
    let hevc = matches!(play.video, Some(("video/h265", _)));
    if hevc {
        args.push("--hevc".into());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if hevc && !chrome_hevc().await? {
        // Without HEVC in the offer the example must not answer with H.264.
        match local_offer(case, "play-from-disk-h26x", &args, input, RECV_AV, &[]).await {
            Ok(s) => {
                let video = s.answer["sdp"]
                    .as_str()
                    .unwrap_or("")
                    .split("m=")
                    .find(|m| m.starts_with("video"))
                    .unwrap_or("")
                    .to_owned();
                ensure!(
                    !video.to_lowercase().contains("h264/90000"),
                    "answered HEVC playback with H.264: {video}"
                );
            }
            Err(e) => {
                // A timeout, broken Chrome session or startup failure is not
                // evidence of codec rejection.
                if !format!("{e:#}").contains("RTPSender created with no codecs") {
                    return Err(e);
                }
            }
        }
        eprintln!("{case}: CHROME_UNSUPPORTED this Chrome cannot receive HEVC");
        return Ok(());
    }
    let s = local_offer(case, "play-from-disk-h26x", &args, input, RECV_AV, &[]).await?;
    s.connected().await?;
    check_playback(&s.page, play)
        .await
        .with_context(|| s.ex.transcript())?;
    finish_at_eof(s).await
}

play_case!(c02_play_h264_opus, play_h26x, "c02", H264, true);
play_case!(c02_play_h264_only, play_h26x, "c02v", H264, false);
play_case!(c02_play_hevc_opus, play_h26x, "c02h", H265, true);
play_case!(c02_play_hevc_only, play_h26x, "c02ho", H265, false);
play_case!(c02_play_opus_only, play_h26x, "c02a", None, true);

/// C01 with an IVF cut inside a frame: the example stops at the damage and
/// still finishes.
async fn play_vpx_truncated() -> Result<()> {
    let scratch = Scratch::new()?;
    let video = scratch.path("video.ivf");
    let data = std::fs::read(fixture("output_vp8.ivf"))?;
    std::fs::write(&video, &data[..data.len() / 3 + 7])?;
    let video = video.display().to_string();
    let args = ["--video", video.as_str()];
    let mut s = fiddle_offer("c01t", "play-from-disk-vpx", &args, Input::Stdin, "").await?;
    s.connected().await?;
    s.page
        .wait(
            "__sum('inbound-rtp', 'video', 'framesDecoded').then(n => n > 30)",
            "frames before the cut",
            30,
        )
        .await?;
    s.ex.wait_line("All video frames parsed and sent", 30)
        .await?;
    s.ex.wait_line("All media streaming completed", 30).await?;
    ensure!(s.ex.wait_exit(10).await?.success(), "unclean exit");
    Ok(())
}

example_test!(c01_play_truncated_ivf, 60, play_vpx_truncated());

// Decode independently of the writer and the structural checks below.
async fn decode_recording(path: &str) -> Result<()> {
    let status = tokio::process::Command::new("ffmpeg")
        .args([
            "-nostdin", "-v", "error", "-xerror", "-i", path, "-t", "0.5", "-f", "null", "-",
        ])
        .kill_on_drop(true)
        .status()
        .await?;
    ensure!(status.success(), "unable to decode {path}");
    Ok(())
}

/// Chrome's outbound counters after recording for a while.
async fn record(s: &Session, video: bool, audio: bool) -> Result<Value> {
    s.connected().await?;
    if video {
        s.page
            .wait(
                "__sum('outbound-rtp', 'video', 'framesEncoded').then(n => n > 60)",
                "encoded video",
                30,
            )
            .await?;
    }
    if audio {
        s.page
            .wait(
                "__sum('outbound-rtp', 'audio', 'packetsSent').then(n => n > 100)",
                "sent audio",
                30,
            )
            .await?;
    }
    s.page
        .run(
            r#"
            const out = (await __stats("outbound-rtp")).filter(s => s.kind === "video");
            return {frames: out.reduce((n, s) => n + (s.framesEncoded || 0), 0),
                    width: out[0] && out[0].frameWidth, height: out[0] && out[0].frameHeight,
                    audioPackets: await __sum("outbound-rtp", "audio", "packetsSent")};
            "#,
        )
        .await
}

/// Stop recording with Ctrl-C; the example must close its files.
async fn stop_recording(s: &mut Session) -> Result<()> {
    let status = s.ex.interrupt(15).await?;
    ensure!(status.success(), "exited with {status}");
    s.page.check_clean(&[])?;
    Ok(())
}

/// Checks the recorded IVF against what Chrome encoded.
fn check_recorded_ivf(path: &Path, fourcc: &[u8; 4], sent: &Value) -> Result<()> {
    let (frames, size) = media::check_ivf(path, fourcc)?;
    let encoded = sent["frames"].as_u64().unwrap_or(0) as usize;
    ensure!(
        frames >= 30 && frames <= encoded + 5,
        "{}: {frames} frames, Chrome encoded {encoded}",
        path.display()
    );
    if let Some((w, h)) = size {
        ensure!(
            sent["width"] == w && sent["height"] == h,
            "keyframe {w}x{h}, Chrome sent {sent}"
        );
    }
    eprintln!("{}: {frames} frames of {encoded}", path.display());
    Ok(())
}

/// Send only Opus. The async recorders enable tracks from the supplied paths.
async fn audio_only(case: &str, target: &str) -> Result<()> {
    let dir = Scratch::new()?;
    let audio = dir.path("audio.ogg");
    let path = audio.to_str().context("invalid audio path")?;
    let mut s = local_offer(
        case,
        target,
        &["--audio", path],
        Input::File,
        r#"
        const pc = new RTCPeerConnection();
        const stream = await navigator.mediaDevices.getUserMedia({audio:true});
        pc.addTrack(stream.getAudioTracks()[0], stream);
    "#,
        &[],
    )
    .await?;
    let sent = record(&s, false, true).await?;
    ensure!(sent["frames"] == 0 && !s.answer["sdp"].as_str().unwrap().contains("m=video"));
    s.ex.wait_line("Got Opus track", 5).await?;
    stop_recording(&mut s).await?;
    s.ex.wait_line("Audio track ended, file closed.", 1).await?;
    ensure!(media::check_ogg_opus(&audio)? > 1.0);
    decode_recording(path).await
}

example_test!(
    c03_save_audio_only_file,
    60,
    audio_only("c03a", "save-to-disk-vpx")
);
example_test!(
    c04_save_audio_only_file,
    60,
    audio_only("c04a", "save-to-disk-h26x")
);

/// C03 save-to-disk-vpx through its demo page (fake camera and microphone).
async fn save_vpx(case: &str, vp9: bool, audio: bool) -> Result<()> {
    let scratch = Scratch::new()?;
    let video = scratch.path("video.ivf").display().to_string();
    let ogg = scratch.path("audio.ogg").display().to_string();
    let mut args = vec!["--video", video.as_str()];
    if audio {
        args.extend(["--audio", ogg.as_str()]);
    }
    if vp9 {
        args.push("--vp9");
    }
    let mut s = fiddle_offer(case, "save-to-disk-vpx", &args, Input::Stdin, "").await?;
    let sent = record(&s, true, audio).await?;
    let codec = if vp9 { "VP9" } else { "VP8" };
    s.ex.wait_line(&format!("Got {codec} track, saving to disk"), 5)
        .await?;
    stop_recording(&mut s).await?;
    s.ex.wait_line("Video track ended, file closed.", 1).await?;
    check_recorded_ivf(
        Path::new(&video),
        if vp9 { b"VP90" } else { b"VP80" },
        &sent,
    )?;
    if audio {
        s.ex.wait_line("Audio track ended, file closed.", 1).await?;
        let seconds = media::check_ogg_opus(Path::new(&ogg))?;
        ensure!(seconds > 1.0, "{seconds} s of audio");
    } else {
        ensure!(!Path::new(&ogg).exists(), "audio written unasked");
    }
    decode_recording(&video).await
}

example_test!(c03_save_vp8_opus, 60, save_vpx("c03", false, true));
example_test!(c03_save_vp9_opus, 60, save_vpx("c03v9", true, true));
example_test!(c03_save_vp8_only, 60, save_vpx("c03v", false, false));
example_test!(c03_save_vp9_only, 60, save_vpx("c03v9o", true, false));

/// A page sending the fake camera, optionally the fake microphone, with the
/// video codec pinned to `mime`.
fn send_page(mime: &str, audio: bool) -> String {
    format!(
        r#"
        const pc = new RTCPeerConnection();
        const stream = await navigator.mediaDevices.getUserMedia({{video: true, audio: {audio}}});
        for (const t of stream.getTracks()) {{
            const tr = pc.addTransceiver(t, {{direction: "sendonly", streams: [stream]}});
            if (t.kind === "video") prefer(tr, {mime});
        }}
        "#,
        mime = js(mime)
    )
}

/// A VP8-only offer must never be routed into another codec's writer.
async fn reject_vp8(case: &str, target: &str, options: &[&str]) -> Result<()> {
    let scratch = Scratch::new()?;
    let video = scratch.path("video.bin");
    let mut args = options.to_vec();
    args.extend(["--video", video.to_str().unwrap()]);
    let mut s = local_offer(
        case,
        target,
        &args,
        Input::Stdin,
        &send_page("video/VP8", false),
        &[],
    )
    .await?;
    let answer = s.answer["sdp"].as_str().unwrap_or("").to_owned();
    let video_section = answer
        .split("m=")
        .find(|m| m.starts_with("video"))
        .unwrap_or("");
    ensure!(
        video_section.starts_with("video 0 ") || video_section.contains("a=inactive"),
        "VP8 was accepted by {target}: {video_section}"
    );
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    ensure!(
        s.ex.count("track, saving to disk") == 0,
        "a mismatched track was recorded"
    );
    stop_recording(&mut s).await?;
    if video.exists() {
        let data = std::fs::read(video)?;
        ensure!(
            data.is_empty() || (data.starts_with(b"DKIF") && data.len() == 32),
            "unexpected media in rejected recording"
        );
    }
    Ok(())
}

example_test!(
    c03_save_codec_mismatch,
    60,
    reject_vp8("c03m", "save-to-disk-vpx", &["--vp9"])
);
example_test!(
    c04_save_codec_mismatch,
    60,
    reject_vp8("c04m", "save-to-disk-h26x", &[])
);
example_test!(
    c05_save_codec_mismatch,
    60,
    reject_vp8("c05m", "save-to-disk-av1", &[])
);

/// Whether this Chrome can send `mime`.
async fn chrome_sends(mime: &str) -> Result<bool> {
    let chrome = Chrome::launch("send-probe", &[]).await?;
    let page = chrome.open_local("send-probe", "").await?;
    Ok(page
        .eval(&format!(
            "RTCRtpSender.getCapabilities('video').codecs.some(c => c.mimeType.toLowerCase() === {})",
            js(mime.to_lowercase())
        ))
        .await?
        == true)
}

/// C04 save-to-disk-h26x: Chrome sends H.264 (or HEVC where it can).
async fn save_h26x(case: &str, hevc: bool, audio: bool) -> Result<()> {
    let mime = if hevc { "video/H265" } else { "video/H264" };
    if !chrome_sends(mime).await? {
        eprintln!(
            "{case}: CHROME_UNSUPPORTED this Chrome cannot send {mime}; checking rejection only"
        );
        let options: &[&str] = if hevc { &["--hevc"] } else { &[] };
        return reject_vp8(case, "save-to-disk-h26x", options).await;
    }
    let scratch = Scratch::new()?;
    let video = scratch.path("video.bin").display().to_string();
    let ogg = scratch.path("audio.bin").display().to_string();
    let mut args = vec!["--video", video.as_str()];
    if audio {
        args.extend(["--audio", ogg.as_str()]);
    }
    if hevc {
        args.push("--hevc");
    }
    let mut s = local_offer(
        case,
        "save-to-disk-h26x",
        &args,
        Input::Stdin,
        &send_page(mime, audio),
        &[],
    )
    .await?;
    record(&s, true, audio).await?;
    s.ex.wait_line(
        &format!(
            "Got {} track, saving to disk",
            if hevc { "H265" } else { "H264" }
        ),
        5,
    )
    .await?;
    stop_recording(&mut s).await?;
    s.ex.wait_line("Video track ended, file closed.", 1).await?;
    let data = std::fs::read(&video)?;
    let types = media::annexb_nal_types(&data, hevc);
    let (sps, pps, idr): (&[u8], &[u8], &[u8]) = if hevc {
        (&[33], &[34], &[19, 20])
    } else {
        (&[7], &[8], &[5])
    };
    let first_idr = types.iter().position(|t| idr.contains(t));
    ensure!(
        first_idr.is_some()
            && types[..first_idr.unwrap()].iter().any(|t| sps.contains(t))
            && types[..first_idr.unwrap()].iter().any(|t| pps.contains(t)),
        "no parameter sets before the first random-access frame: {:?}",
        &types[..types.len().min(12)]
    );
    // Keyframes exceed one packet, so a whole one proves reassembly.
    let largest = data
        .windows(4)
        .enumerate()
        .filter(|(_, w)| w[..3] == [0, 0, 1])
        .map(|(i, _)| i)
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| w[1] - w[0])
        .max()
        .unwrap_or(0);
    ensure!(largest > 1500, "largest NAL unit {largest} bytes");
    if audio {
        s.ex.wait_line("Audio track ended, file closed.", 1).await?;
        media::check_ogg_opus(Path::new(&ogg))?;
    }
    eprintln!("{case}: {} NAL units, largest {largest} bytes", types.len());
    decode_recording(&video).await
}

example_test!(c04_save_h264_opus, 60, save_h26x("c04", false, true));
example_test!(c04_save_h264_only, 60, save_h26x("c04v", false, false));
example_test!(c04_save_hevc_opus, 60, save_h26x("c04h", true, true));
example_test!(c04_save_hevc_only, 60, save_h26x("c04ho", true, false));

/// OBU types in an AV1 temporal unit.
fn obu_types(mut tu: &[u8]) -> Vec<u8> {
    let mut types = vec![];
    while let Some(&header) = tu.first() {
        types.push((header >> 3) & 0x0f);
        let ext = header & 0x04 != 0;
        let mut at = 1 + ext as usize;
        if header & 0x02 == 0 {
            break;
        }
        let (mut size, mut shift) = (0usize, 0);
        loop {
            let Some(&b) = tu.get(at) else { return types };
            size |= ((b & 0x7f) as usize) << shift;
            at += 1;
            shift += 7;
            if b & 0x80 == 0 {
                break;
            }
        }
        let Some(rest) = tu.get(at + size..) else {
            break;
        };
        tu = rest;
    }
    types
}

/// C05 save-to-disk-av1: Chrome must send AV1, and the IVF must start with a
/// sequence header. Without `--video` the example writes output.ivf in its
/// working directory.
async fn save_av1(case: &str, default_path: bool, client: bool) -> Result<()> {
    if !chrome_sends("video/AV1").await? {
        eprintln!(
            "{case}: CHROME_UNSUPPORTED this Chrome cannot send AV1; checking rejection only"
        );
        return reject_vp8(case, "save-to-disk-av1", &[]).await;
    }
    let scratch = Scratch::new()?;
    let video = scratch.path("video.av1").display().to_string();
    let mut args: Vec<&str> = if default_path {
        vec![]
    } else {
        vec!["--video", video.as_str()]
    };
    if client {
        args.push("--client");
    }
    let mut s = local_offer(
        case,
        "save-to-disk-av1",
        &args,
        if client { Input::File } else { Input::Stdin },
        &send_page("video/AV1", false),
        &[],
    )
    .await?;
    let sent = record(&s, true, false).await?;
    s.check_dtls_role(client).await?;
    s.ex.wait_line("Got AV1 track, saving to disk", 5).await?;
    stop_recording(&mut s).await?;
    s.ex.wait_line("Video track ended, file closed.", 1).await?;
    let path = if default_path {
        s.ex.path("output.ivf")
    } else {
        PathBuf::from(&video)
    };
    let (frames, _) = media::check_ivf(&path, b"AV01")?;
    let ivf = media::read_ivf(&path)?;
    let first = obu_types(&ivf.frames[0].1);
    ensure!(
        first.contains(&1),
        "first temporal unit has OBU types {first:?}, no sequence header"
    );
    let encoded = sent["frames"].as_u64().unwrap_or(0) as usize;
    ensure!(
        frames >= 30 && frames <= encoded + 5,
        "{frames} of {encoded}"
    );
    decode_recording(path.to_str().unwrap()).await
}

example_test!(c05_save_av1, 60, save_av1("c05", false, false));
example_test!(c05_save_av1_default_path, 60, save_av1("c05d", true, false));

example_test!(c05_save_av1_client_file, 60, save_av1("c05c", false, true));

/// Counts answers the renegotiation page applies, as a signaling barrier.
const RENEG_INIT: &str = r#"
    window.__answers = 0;
    const srd = RTCPeerConnection.prototype.setRemoteDescription;
    RTCPeerConnection.prototype.setRemoteDescription = function (...a) {
        return srd.apply(this, a).then(v => { window.__answers++; return v; });
    };
"#;

/// The page's video transceivers with media flowing to Chrome, their
/// decoded frames, and the connection state.
async fn reneg_state(page: &Page) -> Result<Value> {
    page.run(
        r##"
        const pc = window.__pcs[0];
        const decoded = async () => Object.fromEntries((await __stats("inbound-rtp", pc))
            .filter(s => s.kind === "video").map(s => [s.mid, s.framesDecoded || 0]));
        const before = await decoded();
        await new Promise(r => setTimeout(r, 1500));
        const after = await decoded();
        const tr = pc.getTransceivers();
        return {
            transceivers: tr.length,
            directions: tr.map(t => [t.mid, t.direction, t.currentDirection]),
            receiving: tr.filter(t => /recv/.test(t.currentDirection || "")).map(t => t.mid),
            live: Object.keys(after).filter(m => after[m] > (before[m] || 0) + 10),
            state: pc.connectionState,
        };
        "##,
    )
    .await
}

/// Clicks a button and waits until the page applied the answer.
async fn reneg_click(page: &Page, button: &str, answers: &mut u64) -> Result<()> {
    page.click(&format!("button[onclick*='{button}']")).await?;
    *answers += 1;
    page.wait(
        &format!("window.__answers >= {answers} && window.__pcs[0].signalingState === 'stable'"),
        &format!("the answer to {button}"),
        15,
    )
    .await
}

fn mids(v: &Value) -> Vec<String> {
    let mut m: Vec<String> = serde_json::from_value(v.clone()).unwrap_or_default();
    m.sort();
    m
}

/// C06 play-from-disk-renegotiation through its own page on port 8080.
async fn renegotiation() -> Result<()> {
    let scratch = Scratch::new()?;
    let video = scratch.path("long.ivf");
    media::ivf_repeat(&fixture("output_vp8.ivf"), 6, &video)?;
    let video = video.display().to_string();
    let mut ex = crate::process::Example::spawn_with(
        "play-from-disk-renegotiation",
        &["--video", &video],
        &["examples/play-from-disk-renegotiation/index.html"],
    )
    .await?;
    crate::http::wait_listening(8080, 30).await?;
    let chrome = Chrome::launch("c06", &[]).await?;
    let page = chrome.open("http://127.0.0.1:8080/", RENEG_INIT).await?;
    page.wait("window.__answers >= 1", "the first answer", 15)
        .await?;
    page.wait(
        "window.__pcs[0].connectionState === 'connected'",
        "the noop connection",
        20,
    )
    .await?;
    let result = renegotiation_steps(&page).await;
    result.with_context(|| ex.transcript())?;
    page.check_clean(&[])?;
    let status = ex.interrupt(10).await?;
    ensure!(status.success(), "exited with {status}");
    crate::flows::no_errors(&ex)
}

async fn renegotiation_steps(page: &Page) -> Result<()> {
    let mut answers = 1;
    // Two videos: both decode.
    reneg_click(page, "addVideo", &mut answers).await?;
    reneg_click(page, "addVideo", &mut answers).await?;
    page.wait(
        "__stats('inbound-rtp', window.__pcs[0]).then(s => \
         s.filter(x => x.kind === 'video' && x.framesDecoded > 15).length === 2)",
        "two decoding videos",
        20,
    )
    .await?;
    let two = reneg_state(page).await?;
    ensure!(
        mids(&two["receiving"]).len() == 2 && mids(&two["live"]) == mids(&two["receiving"]),
        "two videos: {two}"
    );

    // Remove one: that section stops receiving and the other keeps playing.
    reneg_click(page, "removeVideo", &mut answers).await?;
    let one = reneg_state(page).await?;
    ensure!(
        mids(&one["receiving"]).len() == 1 && mids(&one["live"]) == mids(&one["receiving"]),
        "after one removal: {one}"
    );

    // Add again: two receiving sections.
    reneg_click(page, "addVideo", &mut answers).await?;
    page.wait(
        "__stats('inbound-rtp', window.__pcs[0]).then(s => \
         s.filter(x => x.kind === 'video' && x.framesDecoded > 15).length >= 2)",
        "the re-added video",
        20,
    )
    .await?;
    let again = reneg_state(page).await?;
    ensure!(
        mids(&again["receiving"]).len() == 2 && mids(&again["live"]) == mids(&again["receiving"]),
        "after adding again: {again}"
    );

    // Remove everything.
    reneg_click(page, "removeVideo", &mut answers).await?;
    reneg_click(page, "removeVideo", &mut answers).await?;
    let none = reneg_state(page).await?;
    ensure!(
        mids(&none["receiving"]).is_empty() && mids(&none["live"]).is_empty(),
        "after removing all: {none}"
    );
    ensure!(none["state"] == "connected", "after removing all: {none}");
    Ok(())
}

example_test!(c06_renegotiation, 120, renegotiation());

/// Records playlist channel messages and measures the received tone.
const PLAYLIST_INIT: &str = r#"
    window.__msgs = [];
    const desc = Object.getOwnPropertyDescriptor(RTCPeerConnection.prototype, "ondatachannel");
    Object.defineProperty(RTCPeerConnection.prototype, "ondatachannel", {
        configurable: true,
        get() { return desc.get.call(this); },
        set(fn) {
            desc.set.call(this, e => {
                e.channel.addEventListener("message",
                    m => window.__msgs.push({t: performance.now(), data: m.data}));
                return fn && fn(e);
            });
        },
    });
    // The loudest frequency of the received audio and its level.
    window.__tone = async () => {
        const pc = window.__pcs.at(-1);
        const track = pc.getReceivers().find(r => r.track.kind === "audio").track;
        if (!window.__an || window.__anTrack !== track) {
            const ctx = new AudioContext();
            await ctx.resume();
            const an = ctx.createAnalyser();
            an.fftSize = 8192;
            ctx.createMediaStreamSource(new MediaStream([track])).connect(an);
            Object.assign(window, {__an: an, __ctx: ctx, __anTrack: track});
            await new Promise(r => setTimeout(r, 500));
        }
        const d = new Float32Array(__an.frequencyBinCount);
        __an.getFloatFrequencyData(d);
        let m = 1;
        for (let i = 2; i < d.length; i++) if (d[i] > d[m]) m = i;
        return {hz: Math.round(m * __ctx.sampleRate / __an.fftSize), db: Math.round(d[m])};
    };
"#;

/// What the page shows: playlist entries (text, current) and now playing.
async fn playlist_view(page: &Page) -> Result<Value> {
    page.eval(
        "({items: [...document.querySelectorAll('#playlist li')]\
           .map(li => [li.innerText, li.classList.contains('current')]),\
          now: document.getElementById('nowPlaying').innerText,\
          msgs: window.__msgs.length})",
    )
    .await
}

/// The index of the track a `now` line or playlist reports as current.
async fn last_now(page: &Page) -> Result<Option<i64>> {
    let v = page
        .eval(
            "(() => { for (const m of [...window.__msgs].reverse()) {\
               const now = m.data.split('\\n').find(l => l.startsWith('now|'));\
               if (now) return Number(now.split('|')[1]); } return null; })()",
        )
        .await?;
    Ok(v.as_i64())
}

/// Sends a command through the page's text box and waits for the track
/// `expect` (0-based) to be announced, or for silence when `None`.
async fn command(page: &Page, text: &str, expect: Option<i64>) -> Result<()> {
    let before = page
        .eval("window.__msgs.length")
        .await?
        .as_u64()
        .unwrap_or(0);
    page.set_value("#commandInput", text).await?;
    page.click("button[onclick='sendCommand()']").await?;
    match expect {
        Some(index) => {
            page.wait(
                &format!(
                    "window.__msgs.slice({before}).some(m => m.data.split('\\n')\
                     .some(l => l.startsWith('now|{index}|')))"
                ),
                &format!("track {} after {text:?}", index + 1),
                5,
            )
            .await
        }
        None => {
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            let after = page
                .eval("window.__msgs.length")
                .await?
                .as_u64()
                .unwrap_or(0);
            ensure!(after == before, "{text:?} changed something");
            Ok(())
        }
    }
}

struct Playlist {
    _scratch: Scratch,
    ex: crate::process::Example,
    chrome: Chrome,
    page: Page,
    addr: String,
}

/// Starts the example on `ogg` and a session through its page.
async fn playlist(case: &str, ogg: Vec<u8>) -> Result<Playlist> {
    let scratch = Scratch::new()?;
    let file = scratch.path("playlist.ogg");
    std::fs::write(&file, ogg)?;
    let port = crate::http::free_port();
    let addr = format!("127.0.0.1:{port}");
    let file = file.display().to_string();
    let ex = crate::process::Example::spawn(
        "play-from-disk-playlist-control",
        &["--addr", &addr, "--playlist-file", &file],
    )
    .await?;
    crate::http::wait_listening(port, 30).await?;
    let chrome = Chrome::launch(case, &[]).await?;
    let page = chrome
        .open(&format!("http://{addr}/"), PLAYLIST_INIT)
        .await?;
    page.click("#startButton").await?;
    page.wait("window.__msgs.length >= 1", "the playlist", 20)
        .await?;
    Ok(Playlist {
        _scratch: scratch,
        ex,
        chrome,
        page,
        addr,
    })
}

/// Waits for a steady tone, other than `from` when given, and returns its
/// frequency.
async fn tone(page: &Page, from: Option<i64>) -> Result<i64> {
    let mut last = 0;
    for _ in 0..40 {
        let t = page.eval("__tone()").await?;
        let hz = t["hz"].as_i64().unwrap_or(0);
        let moved = from.is_none_or(|f| (hz - f).abs() > f / 5);
        if t["db"].as_i64().unwrap_or(-200) > -60 && hz > 0 && moved && (hz - last).abs() <= 6 {
            return Ok(hz);
        }
        last = hz;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    anyhow::bail!("no steady tone other than {from:?}, last {last} Hz")
}

/// C07 on the two-track tagged playlist: metadata, every command form,
/// audible switching, automatic advance and wraparound.
async fn playlist_two_tracks() -> Result<()> {
    let ogg = std::fs::read(fixture("playlist.ogg"))?;
    let mut p = playlist("c07", ogg).await?;
    let r = playlist_two_tracks_steps(&mut p).await;
    r.with_context(|| p.ex.transcript())
}

async fn playlist_two_tracks_steps(p: &mut Playlist) -> Result<()> {
    let page = &p.page;
    let view = playlist_view(page).await?;
    let items: Vec<(String, bool)> = serde_json::from_value(view["items"].clone())?;
    ensure!(items.len() == 2, "playlist {view}");
    ensure!(
        items[0]
            .0
            .starts_with("1. Fake Intro — WebRTC-rs Artist (0:08)")
            && items[0].1,
        "first entry {view}"
    );
    ensure!(
        items[1]
            .0
            .starts_with("2. Fake Outro — Open-Source Friend (0:08)")
            && !items[1].1,
        "second entry {view}"
    );
    let now = view["now"].as_str().unwrap_or("");
    ensure!(
        now.contains("Fake Intro") && now.contains("WebRTC-rs Artist") && now.contains("Lavf"),
        "now playing {now}"
    );
    let first = tone(page, None).await?;

    // The page's buttons and every alias.
    page.click("button[onclick='sendNext()']").await?;
    page.wait(
        "document.getElementById('nowPlaying').innerText.includes('Fake Outro')",
        "the second track shown",
        5,
    )
    .await?;
    let second = tone(page, Some(first)).await?;
    ensure!(
        (second as f64 / first as f64 - 2.0).abs() < 0.1,
        "tones {first} Hz then {second} Hz"
    );
    eprintln!("c07: tones {first} Hz and {second} Hz");
    let current = page
        .eval("[...document.querySelectorAll('#playlist li')].findIndex(li => li.classList.contains('current'))")
        .await?;
    ensure!(current == 1, "highlighted entry {current}");
    page.click("button[onclick='sendPrev()']").await?;
    page.wait(
        "document.getElementById('nowPlaying').innerText.includes('Fake Intro')",
        "the first track shown again",
        5,
    )
    .await?;
    command(page, "n", Some(1)).await?;
    command(page, "forward", Some(0)).await?; // wraps past the end
    command(page, "p", Some(1)).await?; // wraps before the start
    command(page, "previous", Some(0)).await?;
    command(page, "  NEXT  ", Some(1)).await?;
    command(page, "back", Some(0)).await?;

    // One-based selection, repeats, clamping and nonsense.
    command(page, "2", Some(1)).await?;
    command(page, "2", None).await?;
    command(page, "1", Some(0)).await?;
    command(page, "99", Some(1)).await?;
    command(page, "0", Some(0)).await?;
    command(page, "-3", None).await?;
    command(page, "bogus", None).await?;
    command(page, "", None).await?;
    let listed = page
        .eval("window.__msgs.length")
        .await?
        .as_u64()
        .unwrap_or(0);
    page.set_value("#commandInput", "list").await?;
    page.click("button[onclick='sendCommand()']").await?;
    page.wait(
        &format!("window.__msgs.length > {listed} && window.__msgs.at(-1).data.startsWith('playlist|0\\n')"),
        "the listed playlist",
        5,
    )
    .await?;
    ensure!(
        (tone(page, None).await? - first).abs() <= 12,
        "the first track does not sound"
    );

    // Automatic advance at the end of a track, wrapping to the first.
    command(page, "2", Some(1)).await?;
    let started = std::time::Instant::now();
    let announced = page
        .eval("window.__msgs.length")
        .await?
        .as_u64()
        .unwrap_or(0);
    page.wait(
        &format!("window.__msgs.slice({announced}).some(m => m.data.startsWith('now|0|'))"),
        "the automatic advance",
        15,
    )
    .await?;
    let took = started.elapsed().as_secs_f64();
    ensure!(
        (6.5..10.0).contains(&took),
        "advanced after {took:.1} s of an 8 s track"
    );
    ensure!(
        (tone(page, Some(second)).await? - first).abs() <= 12,
        "the advance did not switch audio"
    );
    ensure!(
        last_now(page).await? == Some(0),
        "now playing after the advance"
    );
    page.check_clean(&[])?;
    ensure!(
        page.eval("window.__pcs[0].connectionState").await? == "connected",
        "connection dropped"
    );

    // A second session while the first plays, then Ctrl-C ends both.
    let other = p
        .chrome
        .open(&format!("http://{}/", p.addr), PLAYLIST_INIT)
        .await?;
    other.click("#startButton").await?;
    other
        .wait(
            "window.__msgs.length >= 1",
            "a second session's playlist",
            15,
        )
        .await?;
    let status = p.ex.interrupt(10).await?;
    ensure!(status.success(), "exited with {status}");
    page.wait(
        "['closed', 'failed', 'disconnected'].includes(window.__pcs[0].connectionState) || \
         window.__pcs[0].sctp.state === 'closed'",
        "the browser to see the session end",
        10,
    )
    .await?;
    Ok(())
}

example_test!(c07_playlist_two_tracks, 120, playlist_two_tracks());

/// C07 on a single untagged stream: default names, no-op navigation and
/// the restart at its end.
async fn playlist_single() -> Result<()> {
    let ogg = media::ogg_stream(&fixture("output.ogg"), 0, 3.0)?;
    let p = playlist("c07s", ogg).await?;
    let page = &p.page;
    let view = playlist_view(page).await?;
    let items: Vec<(String, bool)> = serde_json::from_value(view["items"].clone())?;
    ensure!(
        items.len() == 1 && items[0].0.starts_with("1. Track 1 — unknown artist (0:03)"),
        "playlist {view}"
    );
    command(page, "next", None).await?;
    command(page, "prev", None).await?;
    let before = page
        .eval("window.__msgs.length")
        .await?
        .as_u64()
        .unwrap_or(0);
    page.wait(
        &format!("window.__msgs.slice({before}).some(m => m.data.startsWith('now|0|'))"),
        "the restart at the end",
        8,
    )
    .await?;
    page.wait(
        "__sum('inbound-rtp', 'audio', 'totalAudioEnergy').then(e => e > 0)",
        "audible audio",
        5,
    )
    .await?;
    page.check_clean(&[])?;
    Ok(())
}

example_test!(c07_playlist_single_untagged, 60, playlist_single());

/// C07 on a chained file: an untagged stream followed by a tagged one.
async fn playlist_chained() -> Result<()> {
    let mut ogg = media::ogg_stream(&fixture("output.ogg"), 0, 2.0)?;
    ogg.extend(media::ogg_stream(&fixture("playlist.ogg"), 1, 2.0)?);
    let p = playlist("c07c", ogg).await?;
    let page = &p.page;
    let view = playlist_view(page).await?;
    let items: Vec<String> = serde_json::from_value::<Vec<(String, bool)>>(view["items"].clone())?
        .into_iter()
        .map(|i| i.0)
        .collect();
    ensure!(
        items.len() == 2
            && items[0].starts_with("1. Track 1 — unknown artist (0:02)")
            && items[1].starts_with("2. Fake Outro — Open-Source Friend (0:02)"),
        "playlist {items:?}"
    );
    // Track 1 ends and the chained one follows.
    page.wait(
        "window.__msgs.some(m => m.data.startsWith('now|1|'))",
        "the chained track",
        6,
    )
    .await?;
    page.wait(
        "document.getElementById('nowPlaying').innerText.includes('Fake Outro')",
        "its metadata",
        2,
    )
    .await?;
    page.check_clean(&[])?;
    Ok(())
}

example_test!(c07_playlist_chained, 60, playlist_chained());
/// Hashes (FNV-1a) of every encoded frame a page's insertable stream reads
/// and writes back.
const ENCODED_INIT: &str = r#"
    window.__enc = {read: [], written: []};
    const fnv = u8 => {
        let h = 0x811c9dc5;
        for (const b of u8) { h ^= b; h = Math.imul(h, 0x01000193) >>> 0; }
        return h;
    };
    const rr = ReadableStreamDefaultReader.prototype.read;
    ReadableStreamDefaultReader.prototype.read = function () {
        return rr.call(this).then(r => {
            if (r.value && r.value.data instanceof ArrayBuffer)
                __enc.read.push(fnv(new Uint8Array(r.value.data)));
            return r;
        });
    };
    const ww = WritableStreamDefaultWriter.prototype.write;
    WritableStreamDefaultWriter.prototype.write = function (v) {
        if (v && v.data instanceof ArrayBuffer)
            __enc.written.push(fnv(new Uint8Array(v.data)));
        return ww.call(this, v);
    };
"#;

fn fnv(data: &[u8]) -> u32 {
    data.iter().fold(0x811c9dc5u32, |h, &b| {
        (h ^ b as u32).wrapping_mul(0x01000193)
    })
}

/// Hashes of the source frames, plain and as the example sends them.
fn source_hashes() -> Result<(
    std::collections::HashSet<u32>,
    std::collections::HashSet<u32>,
)> {
    let ivf = media::read_ivf(&fixture("output_vp8.ivf"))?;
    let plain = ivf.frames.iter().map(|f| fnv(&f.1)).collect();
    let sent = ivf
        .frames
        .iter()
        .map(|f| fnv(&f.1.iter().map(|b| b ^ 0xAA).collect::<Vec<_>>()))
        .collect();
    Ok((plain, sent))
}

/// The page's recorded hashes after `frames` arrived.
async fn encoded(page: &Page, frames: usize) -> Result<(Vec<u32>, Vec<u32>)> {
    page.wait(
        &format!("window.__enc.written.length >= {frames}"),
        "encoded frames through the transform",
        20,
    )
    .await?;
    let v = page.eval("window.__enc").await?;
    Ok((
        serde_json::from_value(v["read"].clone())?,
        serde_json::from_value(v["written"].clone())?,
    ))
}

/// C08 insertable-streams through its demo page, which reverses the XOR.
/// Without the page's decryption Chrome cannot decode anything.
async fn insertable(case: &str, decrypt: bool, input: Input) -> Result<()> {
    let video = fixture("output_vp8.ivf").display().to_string();
    let args = ["--video", video.as_str()];
    let mut s = fiddle_offer(case, "insertable-streams", &args, input, ENCODED_INIT).await?;
    if !decrypt {
        s.page.click("input[type=checkbox]").await?;
    }
    s.connected().await?;
    let (read, written) = encoded(&s.page, 40).await?;
    let (plain, sent) = source_hashes()?;
    ensure!(
        read.iter().all(|h| sent.contains(h)),
        "frames arrived that the example did not encrypt"
    );
    if decrypt {
        ensure!(
            written.iter().all(|h| plain.contains(h)),
            "the transform did not restore the source frames"
        );
        s.page
            .wait(
                "__sum('inbound-rtp', 'video', 'framesDecoded').then(n => n > 30)",
                "decoded frames",
                20,
            )
            .await?;
        let size = s
            .page
            .eval("[document.getElementById('remote-video').videoWidth, document.getElementById('remote-video').videoHeight]")
            .await?;
        ensure!(size == serde_json::json!([176, 144]), "picture {size}");
    } else {
        ensure!(
            written.iter().all(|h| !plain.contains(h)),
            "undecrypted frames matched the source"
        );
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let n = s
            .page
            .eval("__sum('inbound-rtp', 'video', 'framesDecoded')")
            .await?
            .as_f64()
            .unwrap_or(0.0);
        ensure!(n == 0.0, "Chrome decoded {n} encrypted frames");
    }
    eprintln!(
        "{case}: {} frames read, {} written",
        read.len(),
        written.len()
    );
    // The example ends with its file.
    s.ex.wait_line("video streaming completed.", 40).await?;
    ensure!(s.ex.wait_exit(10).await?.success(), "unclean exit");
    s.page.check_clean(&[])?;
    crate::flows::no_errors(&s.ex)
}

example_test!(
    c08_insertable_decrypt,
    60,
    insertable("c08", true, Input::Stdin)
);
example_test!(
    c08_insertable_no_decrypt,
    60,
    insertable("c08n", false, Input::Stdin)
);

example_test!(
    c08_insertable_file,
    60,
    insertable("c08f", true, Input::File)
);
example_test!(
    c01_play_vp8_opus_file,
    60,
    play_vpx(
        "c01f",
        Play {
            video: VP8,
            audio: true
        },
        Input::File
    )
);
example_test!(
    c02_play_h264_opus_file,
    60,
    play_h26x(
        "c02f",
        Play {
            video: H264,
            audio: true
        },
        Input::File
    )
);
