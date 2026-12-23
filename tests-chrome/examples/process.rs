//! Build an example with Cargo and drive the resulting executable.
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::Notify,
    time::{Instant, sleep, timeout},
};

/// The value of `--dtls` for the examples in this run, or `None` for their default.
pub fn dtls_mode() -> Option<String> {
    std::env::var("CHROME_EXAMPLES_DTLS")
        .ok()
        .filter(|mode| !mode.is_empty())
}

/// What Chrome has to report as `tlsVersion` in this run. It supports DTLS 1.3, so an example that
/// allows both versions gets that one. The Chrome driver of rtc calls this.
pub fn expected_tls_version() -> &'static str {
    match dtls_mode().as_deref() {
        None | Some("dtls12") => "FEFD",
        Some(_) => "FEFC",
    }
}

static BUILT: OnceLock<tokio::sync::Mutex<HashMap<String, PathBuf>>> = OnceLock::new();

/// Build the named example target once per test process and return the path
/// Cargo reports in its `compiler-artifact` record. A bare name is a webrtc
/// example, built with the default runtime and crypto provider; `package/name`
/// names an example of a package in the pinned rtc workspace.
pub async fn build(target: &str) -> Result<PathBuf> {
    let mut built = BUILT.get_or_init(Default::default).lock().await;
    if let Some(p) = built.get(target) {
        return Ok(p.clone());
    }
    let (manifest, package, name) = match target.split_once('/') {
        Some((package, name)) => ("rtc/Cargo.toml", package, name),
        None => ("Cargo.toml", "webrtc", target),
    };
    let out = Command::new(env!("CARGO"))
        .args([
            "build",
            "--manifest-path",
            manifest,
            "-p",
            package,
            "--example",
            name,
        ])
        .arg("--message-format=json-render-diagnostics")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .kill_on_drop(true)
        .stderr(Stdio::inherit())
        .output()
        .await
        .context("running cargo build")?;
    ensure!(out.status.success(), "cargo build --example {name} failed");
    let path = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == name)
        .find_map(|v| v["executable"].as_str().map(PathBuf::from))
        .with_context(|| format!("no executable artifact for example {name}"))?;
    built.insert(target.to_owned(), path.clone());
    Ok(path)
}

/// One captured output line. `err` marks standard error.
#[derive(Clone, Debug)]
pub struct Line {
    pub err: bool,
    pub text: String,
}

pub struct Example {
    pub name: String,
    child: Child,
    readers: Vec<tokio::task::JoinHandle<()>>,
    stdin: Option<ChildStdin>,
    lines: Arc<Mutex<Vec<Line>>>,
    notify: Arc<Notify>,
    pub dir: PathBuf,
}

impl Example {
    /// Start the example from a fresh working directory.
    pub async fn spawn(name: &str, args: &[&str]) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("webrtc-run-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&dir)?;
        Self::spawn_in(name, args, dir).await
    }

    /// Start the example from a fresh directory holding copies of the given
    /// repository files at the same relative paths, for examples that serve
    /// pages relative to the working directory.
    pub async fn spawn_with(name: &str, args: &[&str], assets: &[&str]) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("webrtc-run-{:032x}", rand::random::<u128>()));
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        for asset in assets {
            let to = dir.join(asset);
            std::fs::create_dir_all(to.parent().unwrap())?;
            std::fs::copy(root.join(asset), &to).with_context(|| format!("copying {asset}"))?;
        }
        std::fs::create_dir_all(&dir)?;
        Self::spawn_in(name, args, dir).await
    }

    /// Start the example from a fresh working directory with extra
    /// environment variables, for examples configured through them.
    pub async fn spawn_env(name: &str, args: &[&str], env: &[(&str, &str)]) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("webrtc-run-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&dir)?;
        Self::start(name, args, env, dir).await
    }

    /// Start the example in `dir`, which is removed when the example is dropped.
    pub async fn spawn_in(name: &str, args: &[&str], dir: PathBuf) -> Result<Self> {
        Self::start(name, args, &[], dir).await
    }

    async fn start(name: &str, args: &[&str], env: &[(&str, &str)], dir: PathBuf) -> Result<Self> {
        let exe = build(name).await?;
        let mode = dtls_mode();
        let mut args = args.to_vec();
        // An example of another package, such as the TURN server, has no DTLS.
        if let Some(mode) = mode.as_deref().filter(|_| !name.contains('/')) {
            args.extend(["--dtls", mode]);
        }
        let shown: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        eprintln!("running {} {name} {}", shown.join(" "), args.join(" "));
        let mut child = Command::new(&exe)
            // Readiness and application assertions depend on the example's default log level.
            .env_remove("RUST_LOG")
            .envs(env.iter().copied())
            .args(args)
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting {}", exe.display()))?;
        let lines: Arc<Mutex<Vec<Line>>> = Arc::default();
        let notify = Arc::new(Notify::new());
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut readers = Vec::new();
        for (err, reader) in [
            (
                false,
                Box::new(stdout) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
            ),
            (true, Box::new(stderr)),
        ] {
            let (lines, notify) = (lines.clone(), notify.clone());
            readers.push(tokio::spawn(async move {
                let mut r = BufReader::new(reader).lines();
                while let Ok(Some(text)) = r.next_line().await {
                    lines.lock().unwrap().push(Line { err, text });
                    notify.notify_waiters();
                }
                notify.notify_waiters();
            }));
        }
        Ok(Self {
            name: name.to_owned(),
            stdin: child.stdin.take(),
            child,
            readers,
            lines,
            notify,
            dir,
        })
    }

    pub fn lines(&self) -> Vec<Line> {
        self.lines.lock().unwrap().clone()
    }

    /// The output without SDP bodies, to attach to a failure.
    pub fn transcript(&self) -> String {
        self.lines()
            .into_iter()
            .filter(|l| {
                let t = l.text.trim_start();
                !(t.len() > 2 && t.as_bytes()[1] == b'=' && t.as_bytes()[0].is_ascii_lowercase())
            })
            .map(|l| format!("{}{}", if l.err { "! " } else { "  " }, l.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn stdout(&self) -> Vec<String> {
        self.lines()
            .into_iter()
            .filter(|l| !l.err)
            .map(|l| l.text)
            .collect()
    }

    pub fn count(&self, needle: &str) -> usize {
        self.lines()
            .iter()
            .filter(|l| l.text.contains(needle))
            .count()
    }

    fn tail(&self) -> String {
        let lines = self.lines();
        let start = lines.len().saturating_sub(25);
        lines[start..]
            .iter()
            .map(|l| format!("{}{}", if l.err { "! " } else { "  " }, l.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Wait for the first line, starting at index `from`, that satisfies `f`.
    pub async fn wait_from<T>(
        &self,
        from: usize,
        what: &str,
        seconds: u64,
        f: impl Fn(&Line) -> Option<T>,
    ) -> Result<(usize, T)> {
        let until = Instant::now() + Duration::from_secs(seconds);
        loop {
            let notified = self.notify.notified();
            // Predicates may read the output again, so test a snapshot.
            let lines = self.lines();
            for (i, l) in lines.iter().enumerate().skip(from) {
                if let Some(v) = f(l) {
                    return Ok((i, v));
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!(
                    "{} did not print {what} within {seconds}s. Output:\n{}",
                    self.name,
                    self.tail()
                );
            }
            let _ = timeout(left.min(Duration::from_millis(200)), notified).await;
        }
    }

    /// Wait for a line containing `needle`; returns its index.
    pub async fn wait_line(&self, needle: &str, seconds: u64) -> Result<usize> {
        self.wait_after(0, needle, seconds).await
    }

    pub async fn wait_after(&self, from: usize, needle: &str, seconds: u64) -> Result<usize> {
        Ok(self
            .wait_from(from, &format!("{needle:?}"), seconds, |l| {
                l.text.contains(needle).then_some(())
            })
            .await?
            .0)
    }

    /// Wait for a base64 session description of the given type on stdout.
    pub async fn wait_sdp(&self, kind: &str, seconds: u64) -> Result<Value> {
        Ok(self
            .wait_from(0, &format!("a base64 {kind}"), seconds, |l| {
                (!l.err)
                    .then(|| decode_sdp(&l.text))
                    .flatten()
                    .filter(|v| v["type"] == kind)
            })
            .await?
            .1)
    }

    /// Wait for a base64 session description of the given type on stdout
    /// after line `from`; returns its line index too.
    pub async fn wait_sdp_after(
        &self,
        from: usize,
        kind: &str,
        seconds: u64,
    ) -> Result<(usize, Value)> {
        self.wait_from(from, &format!("a base64 {kind}"), seconds, |l| {
            (!l.err)
                .then(|| decode_sdp(&l.text))
                .flatten()
                .filter(|v| v["type"] == kind)
        })
        .await
    }

    pub async fn write_line(&mut self, text: &str) -> Result<()> {
        let stdin = self.stdin.as_mut().context("stdin closed")?;
        stdin.write_all(text.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok(())
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Wait for the process to exit within the bound.
    pub async fn wait_exit(&mut self, seconds: u64) -> Result<std::process::ExitStatus> {
        timeout(Duration::from_secs(seconds), async {
            let status = self.child.wait().await?;
            // The process can exit before the reader tasks see its last lines.
            for reader in self.readers.drain(..) {
                reader.await?;
            }
            Ok(status)
        })
        .await
        .with_context(|| {
            format!(
                "{} did not exit within {seconds}s. Output:\n{}",
                self.name,
                self.tail()
            )
        })?
    }

    /// Deliver SIGINT, as Ctrl-C would, and wait for a clean exit.
    pub async fn interrupt(&mut self, seconds: u64) -> Result<std::process::ExitStatus> {
        let pid = self.pid().context("example already exited")?;
        let ok = std::process::Command::new("kill")
            .args(["-INT", &pid.to_string()])
            .status()?
            .success();
        ensure!(ok, "kill -INT {pid} failed");
        self.wait_exit(seconds).await
    }

    pub fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    pub fn path(&self, file: &str) -> PathBuf {
        self.dir.join(file)
    }
}

impl Drop for Example {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Decode an example's base64 session description line.
pub fn decode_sdp(line: &str) -> Option<Value> {
    let json = signal::decode(line.trim()).ok()?;
    let v: Value = serde_json::from_str(&json).ok()?;
    v["sdp"].is_string().then_some(v)
}

pub fn encode_sdp(desc: &Value) -> String {
    signal::encode(&desc.to_string())
}

/// The DTLS role an SDP advertises in its first `a=setup` line.
pub fn setup(sdp: &str) -> &str {
    sdp.lines()
        .find_map(|l| l.trim().strip_prefix("a=setup:"))
        .unwrap_or("")
}

/// Pause between polls in example-driving loops.
pub async fn tick() {
    sleep(Duration::from_millis(100)).await;
}

/// A media fixture from the pinned rtc checkout.
pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("rtc/examples/test-data")
        .join(name)
}
