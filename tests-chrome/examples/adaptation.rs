//! E03. Shape the actual SRTP path. Chrome's TWCC reports return untouched.
//! The example binds its LAN address, so the relay stands in for that
//! candidate in the answer Chrome sees.
use crate::{
    cdp::Chrome,
    process::{Example, encode_sdp},
};
use anyhow::{Context, Result, ensure};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{net::UdpSocket, process::Command};
const TARGET: &str = "bandwidth-estimation-from-disk";

struct Files(PathBuf);
impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
impl Files {
    fn new() -> Result<Self> {
        let dir =
            std::env::temp_dir().join(format!("webrtc-renditions-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
    async fn generate(&self) -> Result<()> {
        for (name, size, rate) in [
            ("low", "160x90", "80k"),
            ("med", "320x180", "1000k"),
            ("high", "640x360", "2500k"),
        ] {
            let status = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=640x360:rate=20",
                    "-t",
                    "12",
                    "-s",
                    size,
                    "-c:v",
                    "libvpx",
                    "-threads",
                    "1",
                    "-deadline",
                    "realtime",
                    "-cpu-used",
                    "8",
                    "-g",
                    "10",
                    "-b:v",
                    rate,
                ])
                .arg(self.0.join(format!("{name}.ivf")))
                .kill_on_drop(true)
                .status()
                .await?;
            ensure!(status.success(), "cannot encode {name} with libvpx");
        }
        Ok(())
    }
    async fn start(&self) -> Result<Example> {
        Example::spawn(TARGET, &["--video-dir", self.0.to_str().unwrap()]).await
    }
}

// Only the encrypted video forward path is constrained. Keep one socket
// throughout to prevent a fresh ICE pair from resetting the estimator.
async fn relay(socket: UdpSocket, server: SocketAddr, limited: Arc<AtomicBool>) -> Result<()> {
    let mut buf = [0; 65536];
    let mut browser = None;
    let mut last = None;
    // One 3,800-byte budget per 100 ms (304 kbit/s). Neither RTCP nor
    // ICE/DTLS is subject to the media budget.
    let mut budget = 0usize;
    let mut start = std::time::Instant::now();
    loop {
        let (n, src) = socket.recv_from(&mut buf).await?;
        // Chrome may bind its local interface even for a loopback destination.
        if src != server {
            browser = Some(src);
            socket.send_to(&buf[..n], server).await?;
        } else if let Some(addr) = browser {
            if n >= 12 && buf[0] >> 6 == 2 && buf[1] & 127 == 96 {
                let ts = u32::from_be_bytes(buf[4..8].try_into().unwrap());
                let seq = u16::from_be_bytes([buf[2], buf[3]]);
                // Retransmissions retain their original sequence and timestamp.
                if let Some((prev, previous_seq)) = last {
                    if seq.wrapping_sub(previous_seq) > 32767 {
                        socket.send_to(&buf[..n], addr).await?;
                        continue;
                    }
                    let delta = ts.wrapping_sub(prev);
                    ensure!(
                        delta == 0 || delta == 4500,
                        "unexpected RTP timestamp step {delta}"
                    );
                }
                last = Some((ts, seq));
                if limited.load(Ordering::Relaxed) {
                    if start.elapsed().as_millis() >= 100 {
                        budget = 0;
                        start = std::time::Instant::now();
                    }
                    budget += n;
                    if budget > 3800 {
                        continue;
                    }
                }
            }
            socket.send_to(&buf[..n], addr).await?;
        }
    }
}
async fn adaptation() -> Result<()> {
    let files = Files::new()?;
    files.generate().await?;
    let mut ex = files.start().await?;
    let chrome = Chrome::launch("e03", &[]).await?;
    let page = chrome.open_local("bwe", "").await?;
    let offer = page
        .run(
            r#"
        window.pc=new RTCPeerConnection();
        pc.ontrack=e=>window.video=sink(e.track);
        prefer(pc.addTransceiver("video",{direction:"recvonly"}),"video/VP8");
        const offer=await pc.createOffer();
        // Isolate congestion feedback. Retransmissions have a separate
        // recovery suite and must not refill the constrained path.
        offer.sdp=offer.sdp.replace(/^a=rtcp-fb:\d+ nack.*\r\n/gm,"");
        await pc.setLocalDescription(offer);
        return {type:"offer",sdp:pc.localDescription.sdp.replace(/^a=candidate:.*\r\n/gm,"")};
    "#,
        )
        .await?;
    ex.write_line(&encode_sdp(&offer)).await?;
    let mut answer = ex.wait_sdp("answer", 20).await?;
    let sdp = answer["sdp"].as_str().unwrap();
    ensure!(sdp.contains("transport-cc") && !sdp.contains(" nack\r\n"));
    let candidate = sdp
        .lines()
        .find(|l| l.starts_with("a=candidate:") && l.contains(" udp ") && l.contains(" typ host"))
        .context("no host candidate")?;
    let fields: Vec<&str> = candidate.split_whitespace().collect();
    let (ip, port) = (fields[4], fields[5]);
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let server: SocketAddr = format!("{ip}:{port}").parse()?;
    // Only the relayed candidate, so Chrome cannot go around the relay.
    let relayed = candidate.replace(
        &format!(" {ip} {port} typ"),
        &format!(" 127.0.0.1 {} typ", socket.local_addr()?.port()),
    );
    answer["sdp"] = sdp
        .split("\r\n")
        .filter(|l| !l.starts_with("a=candidate:") || *l == candidate)
        .map(|l| if l == candidate { relayed.as_str() } else { l })
        .collect::<Vec<_>>()
        .join("\r\n")
        .into();
    let limited = Arc::new(AtomicBool::new(false));
    let check = async {
        page.run(&format!("await pc.setRemoteDescription({answer});"))
            .await?;
        ex.wait_line("Connected! Starting media stream.", 20)
            .await?;
        ex.wait_line("starting with low.ivf", 10).await?;
        for (i, width) in [160, 320, 640, 160, 320, 640].into_iter().enumerate() {
            page.wait(
                &format!("window.video?.videoWidth==={width}"),
                "decoded rendition",
                65,
            )
            .await
            .with_context(|| {
                format!(
                    "expected width {width}, recent feedback {:?}",
                    ex.stdout()
                        .iter()
                        .rev()
                        .filter(|l| l.contains("Switching"))
                        .take(4)
                        .collect::<Vec<_>>()
                )
            })?;
            eprintln!("decoded width {width}");
            if i == 2 {
                limited.store(true, Ordering::Relaxed);
                ex.wait_line("Switching from med.ivf to low.ivf", 20)
                    .await?;
                limited.store(false, Ordering::Relaxed);
                eprintln!("restored link");
            }
        }
        let mut mark = 0;
        for step in [
            "low.ivf to med.ivf",
            "med.ivf to high.ivf",
            "high.ivf to med.ivf",
            "med.ivf to low.ivf",
            "low.ivf to med.ivf",
            "med.ivf to high.ivf",
        ] {
            mark = ex.wait_after(mark, step, 2).await? + 1;
        }
        ensure!(ex.interrupt(10).await?.success());
        page.check_clean(&[])?;
        crate::flows::no_errors(&ex)
    };
    tokio::select! {r=relay(socket,server,limited.clone())=>r,r=check=>r}
}
example_test!(e03_adaptation, 200, adaptation());

async fn client_file() -> Result<()> {
    let files = Files::new()?;
    for name in ["low", "med", "high"] {
        std::fs::copy(
            crate::process::fixture("output_vp8.ivf"),
            files.0.join(format!("{name}.ivf")),
        )?;
    }
    let args = ["--video-dir", files.0.to_str().unwrap()];
    let s = crate::flows::local_offer(
        "e03file",
        TARGET,
        &args,
        crate::flows::Input::File,
        r#"
        const pc=new RTCPeerConnection();
        pc.ontrack=e=>sink(e.track);
        prefer(pc.addTransceiver("video",{direction:"recvonly"}),"video/VP8");
    "#,
        &[],
    )
    .await?;
    s.connected().await?;
    s.ex.wait_line("starting with low.ivf", 10).await?;
    s.page
        .wait(
            "__sum('inbound-rtp','video','framesDecoded').then(n=>n>20)",
            "VP8 playback",
            10,
        )
        .await?;
    s.finish(&[]).await
}
example_test!(e03_file, 60, client_file());
