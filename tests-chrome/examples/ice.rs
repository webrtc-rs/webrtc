//! ICE examples: restart, trickle ICE, mDNS and ICE-TCP, through each example's own page and
//! signaling, against local STUN and TURN services only.
use crate::{
    cdp::{Chrome, NO_FAKE_MEDIA, Page},
    flows::{Input, fiddle_offer_in, js},
    http::{Capture, free_port, post, wait_listening},
    net::{MappedStun, MdnsSniffer},
    process::Example,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{collections::BTreeSet, net::SocketAddr, time::Duration};

const CONNECTED: &str =
    "window.__pcs.length && window.__pcs.at(-1).connectionState === 'connected'";

/// Messages the page has received in `#inboundDataChannelMessages`.
const INBOUND: &str = "document.querySelectorAll('#inboundDataChannelMessages p').length";

/// The ICE username fragments of the newest peer connection's descriptions and
/// of the credentials its transport is actually using.
async fn credentials(page: &Page) -> Result<Value> {
    page.run(
        r#"
        const pc = window.__pcs.at(-1);
        const ufrag = sdp => (sdp.match(/a=ice-ufrag:(\S+)/) || [])[1];
        const t = (await __stats("transport", pc))[0] || {};
        return {local: ufrag(pc.localDescription.sdp), remote: ufrag(pc.remoteDescription.sdp),
                inUse: t.iceLocalUsernameFragment, dtls: t.dtlsState};
        "#,
    )
    .await
}

/// B01 ice-restart: the page's initial offer and two restarts of the same
/// peer connection through `/doSignaling`.
async fn ice_restart() -> Result<()> {
    let mut ex =
        Example::spawn_with("ice-restart", &[], &["examples/ice-restart/index.html"]).await?;
    wait_listening(8080, 30).await?;
    let chrome = Chrome::launch("b01", &[]).await?;
    let page = chrome.open("http://127.0.0.1:8080/", "").await?;
    page.wait(CONNECTED, "the initial connection", 20).await?;
    page.wait(&format!("{INBOUND} >= 1"), "a server message", 10)
        .await?;
    let mut seen = vec![credentials(&page).await?];
    for round in 1..=2 {
        let before = page.eval(INBOUND).await?.as_u64().unwrap_or(0);
        page.click("button[onclick*='doSignaling(true)']").await?;
        let old = seen.last().unwrap().clone();
        page.wait(
            &format!(
                "window.__pcs[0].remoteDescription.sdp.includes('a=ice-ufrag:') && \
                 !window.__pcs[0].remoteDescription.sdp.includes({})",
                js(format!(
                    "a=ice-ufrag:{}",
                    old["remote"].as_str().unwrap_or("")
                ))
            ),
            "the restarted answer",
            15,
        )
        .await?;
        page.wait(CONNECTED, "the restarted connection", 20).await?;
        let now = credentials(&page).await?;
        ensure!(
            now["inUse"] == now["local"] && now["dtls"] == "connected",
            "round {round}: transport not on the new credentials: {now}"
        );
        page.wait(
            &format!("{INBOUND} >= {}", before + 2),
            "server messages after the restart",
            12,
        )
        .await?;
        seen.push(now);
    }
    let locals: BTreeSet<_> = seen.iter().map(|c| c["local"].to_string()).collect();
    let remotes: BTreeSet<_> = seen.iter().map(|c| c["remote"].to_string()).collect();
    ensure!(
        locals.len() == 3 && remotes.len() == 3,
        "restarts reused credentials: {seen:?}"
    );
    ensure!(
        window_count(&page, "window.__pcs.length").await? == 1,
        "the page replaced its peer connection"
    );
    // The example sends the seconds since it started; they must advance.
    let times: Vec<String> = serde_json::from_value(
        page.eval("[...document.querySelectorAll('#inboundDataChannelMessages p')].map(p => p.textContent)")
            .await?,
    )?;
    let secs: Vec<f64> = times
        .iter()
        .filter_map(|t| t.trim().strip_suffix('s')?.parse().ok())
        .collect();
    ensure!(
        secs.len() == times.len() && secs.windows(2).all(|w| w[0] < w[1]),
        "server time did not advance: {times:?}"
    );
    page.check_clean(&[])?;
    ensure!(ex.interrupt(15).await?.success(), "unclean exit");
    Ok(())
}

async fn window_count(page: &Page, expr: &str) -> Result<u64> {
    Ok(page.eval(expr).await?.as_u64().unwrap_or(0))
}

example_test!(b01_ice_restart, 90, ice_restart());

/// Records what the example sends over the page's WebSocket.
const WS_RECORD: &str = r#"
(() => {
    window.__ws = [];
    const Native = window.WebSocket;
    window.WebSocket = function (...args) {
        const s = new Native(...args);
        s.addEventListener("message", e => window.__ws.push(String(e.data)));
        return s;
    };
    window.WebSocket.prototype = Native.prototype;
    window.WebSocket.OPEN = Native.OPEN;
})();
"#;

/// A trickle-ice family example with its page open in Chrome.
struct Trickle {
    chrome: Chrome,
    page: Page,
    ex: Example,
}

impl Trickle {
    async fn start(case: &str, example: &str, args: &[String]) -> Result<Self> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let ex = Example::spawn(example, &args).await?;
        wait_listening(8080, 30).await?;
        // The example accepts a single WebSocket connection: do not probe it.
        ex.wait_line("WebSocket server listening on", 10).await?;
        // Show Chrome's interface addresses rather than mDNS names.
        let chrome =
            Chrome::launch(case, &["--disable-features=WebRtcHideLocalIpsWithMdns"]).await?;
        let page = chrome.open("http://127.0.0.1:8080/", WS_RECORD).await?;
        page.wait(
            "window.__ws !== undefined && document.readyState === 'complete'",
            "the page",
            10,
        )
        .await?;
        // The socket must be open before Start sends the offer.
        tokio::time::sleep(Duration::from_millis(500)).await;
        page.click("#startBtn").await?;
        Ok(Self { chrome, page, ex })
    }

    /// Wait for the connection and a message from the example.
    async fn exchange(&self, seconds: u64) -> Result<()> {
        self.page
            .wait(CONNECTED, "the connection", seconds)
            .await
            .with_context(|| format!("example output:\n{}", self.ex.transcript()))?;
        self.page
            .wait(&format!("{INBOUND} >= 1"), "a message from the example", 10)
            .await
    }

    /// Candidate types the example trickled to the page, in order.
    async fn signaled(&self) -> Result<Vec<String>> {
        let ws: Vec<String> = serde_json::from_value(self.page.eval("window.__ws").await?)?;
        Ok(ws
            .iter()
            .filter_map(|m| serde_json::from_str::<Value>(m).ok())
            .filter_map(|v| v["candidate"].as_str().map(str::to_owned))
            .filter_map(|c| {
                let mut it = c.split_whitespace();
                it.position(|w| w == "typ")?;
                it.next().map(str::to_owned)
            })
            .collect())
    }

    /// The answer must reach the page before any trickled candidate.
    async fn answer_first(&self) -> Result<()> {
        let ws: Vec<String> = serde_json::from_value(self.page.eval("window.__ws").await?)?;
        let first: Value = serde_json::from_str(ws.first().context("nothing signaled")?)?;
        ensure!(first["type"] == "answer", "first message {first}");
        ensure!(
            ws.iter()
                .filter(|m| m.contains("\"type\":\"answer\""))
                .count()
                == 1,
            "more than one answer"
        );
        Ok(())
    }

    async fn pair(&self) -> Result<Value> {
        self.page.eval("__pair(window.__pcs.at(-1))").await
    }

    async fn finish(mut self) -> Result<()> {
        self.page.check_clean(&[])?;
        let status = self.ex.interrupt(15).await?;
        ensure!(status.success(), "{} exited with {status}", self.ex.name);
        drop(self.chrome);
        Ok(())
    }
}

/// B02 trickle-ice-host: only host candidates are trickled after the answer,
/// and the selected pair is host to host.
async fn trickle_host() -> Result<()> {
    let t = Trickle::start("b02", "trickle-ice-host", &[]).await?;
    t.exchange(30).await?;
    t.answer_first().await?;
    let types = t.signaled().await?;
    ensure!(
        !types.is_empty() && types.iter().all(|c| c == "host"),
        "signaled {types:?}"
    );
    ensure!(
        t.ex.count("Local ICE candidate: Host") >= 1,
        "no host candidate gathered"
    );
    let pair = t.pair().await?;
    ensure!(
        pair["local"] == "host" && pair["remote"] == "host",
        "pair {pair}"
    );
    t.finish().await
}

example_test!(b02_trickle_ice_host, 60, trickle_host());

/// B03 trickle-ice-srflx against a local STUN service that reports a mapped
/// address: the example trickles that address as its server reflexive
/// candidate and the session connects.
async fn trickle_srflx() -> Result<()> {
    let nat = MappedStun::start().await?;
    let t = Trickle::start(
        "b03",
        "trickle-ice-srflx",
        &["--stun-server".into(), nat.stun.to_string()],
    )
    .await?;
    t.exchange(30).await?;
    t.answer_first().await?;
    ensure!(
        t.signaled().await?.iter().any(|c| c == "srflx"),
        "signaled {:?}",
        t.signaled().await?
    );
    let ws = t.page.eval("window.__ws.join('\\n')").await?;
    ensure!(
        ws.as_str().unwrap_or_default().contains(&format!(
            " {} {} typ srflx",
            nat.public.ip(),
            nat.public.port()
        )),
        "no srflx candidate for the mapped address {}",
        nat.public
    );
    ensure!(
        nat.requests.load(std::sync::atomic::Ordering::Relaxed) >= 1,
        "the STUN service saw no request"
    );
    t.finish().await
}

example_test!(b03_trickle_ice_srflx, 60, trickle_srflx());

/// A free UDP port on loopback.
fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| s.local_addr())
        .map(|a| a.port())
        .expect("a free UDP port")
}

/// A local TURN server, from rtc-turn's own example, with a single relay
/// port. The relay socket binds the wildcard address, so its datagrams reach
/// Chrome from the interface address rather than the advertised loopback one,
/// and Chrome may label the relayed route peer reflexive; the dedicated port
/// still identifies it.
async fn turn_server(user: &str) -> Result<(Example, SocketAddr)> {
    let relay = free_udp_port().to_string();
    let ex = Example::spawn(
        "rtc-turn/turn_server_udp",
        &[
            "--listen",
            "127.0.0.1:0",
            "--user",
            user,
            "--allow-private-peers",
            "--relay-min",
            &relay,
            "--relay-max",
            &relay,
        ],
    )
    .await?;
    let (_, addr) = ex
        .wait_from(0, "the TURN listener", 30, |l| {
            l.text
                .strip_prefix("UDP TURN listening on ")?
                .split(';')
                .next()?
                .parse::<SocketAddr>()
                .ok()
        })
        .await?;
    Ok((ex, addr))
}

fn turn_args(turn: SocketAddr, user: &str) -> Vec<String> {
    vec![
        "--turn-host".into(),
        turn.ip().to_string(),
        "--turn-port".into(),
        turn.port().to_string(),
        "--turn-user".into(),
        user.into(),
    ]
}

/// The relay port the TURN server allocated, from the trickled candidate.
fn relay_port(ws: &str) -> Option<u16> {
    ws.lines()
        .filter(|l| l.contains(" typ relay"))
        .find_map(|l| {
            let words: Vec<&str> = l.split_whitespace().collect();
            let at = words.iter().position(|w| *w == "typ")?;
            words.get(at - 1)?.parse().ok()
        })
}

/// B04 trickle-ice-relay: the relay policy trickles only the relay candidate
/// and the selected route is the relay.
async fn trickle_relay() -> Result<()> {
    let (_turn, addr) = turn_server("user=pass").await?;
    let t = Trickle::start("b04", "trickle-ice-relay", &turn_args(addr, "user=pass")).await?;
    t.exchange(30).await?;
    t.answer_first().await?;
    ensure!(
        t.signaled().await? == ["relay"],
        "signaled {:?}",
        t.signaled().await?
    );
    let ws = t.page.eval("window.__ws.join('\\n')").await?;
    let relay = relay_port(ws.as_str().unwrap_or_default()).context("relay port")?;
    let pair = t.pair().await?;
    ensure!(
        (pair["remote"] == "relay" || pair["remote"] == "prflx") && pair["remotePort"] == relay,
        "pair {pair} is not the relay port {relay}"
    );
    t.finish().await
}

example_test!(b04_trickle_ice_relay, 60, trickle_relay());

/// B05 trickle-ice with a set of candidate flags: H host, S server reflexive
/// from a local STUN service, R relay from a local TURN server. Each enabled
/// type is trickled. The example only stops host gathering for relay alone,
/// through the relay transport policy, so host candidates also go out
/// whenever S is enabled, although the example reports host as disabled.
async fn trickle_flags(case: &str, flags: &str) -> Result<()> {
    let nat = MappedStun::start().await?;
    let (_turn, turn) = turn_server("user=pass").await?;
    let mut args = vec!["--stun-server".into(), nat.stun.to_string()];
    args.extend(turn_args(turn, "user=pass"));
    for (flag, name) in [('H', "host"), ('S', "srflx"), ('R', "relay")] {
        if flags.contains(flag) {
            args.push(format!("--enable-{name}"));
        }
    }
    let t = Trickle::start(case, "trickle-ice", &args).await?;
    t.exchange(30).await?;
    t.answer_first().await?;
    // Late candidates may still be on their way after the connection.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let types: BTreeSet<String> = t.signaled().await?.into_iter().collect();
    let host = flags.contains('H') || flags.contains('S');
    let expected: BTreeSet<String> = [
        (host, "host"),
        (flags.contains('S'), "srflx"),
        (flags.contains('R'), "relay"),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .map(|(_, n)| n.to_owned())
    .collect();
    ensure!(
        types == expected,
        "{case}: signaled {types:?}, expected {expected:?}"
    );
    let pair = t.pair().await?;
    if flags == "R" {
        let ws = t.page.eval("window.__ws.join('\\n')").await?;
        let relay = relay_port(ws.as_str().unwrap_or_default()).context("relay port")?;
        ensure!(pair["remotePort"] == relay, "{case}: pair {pair}");
    }
    eprintln!("{case}: selected {pair}");
    t.finish().await
}

example_test!(b05_trickle_ice_h, 60, trickle_flags("b05h", "H"));
example_test!(b05_trickle_ice_s, 60, trickle_flags("b05s", "S"));
example_test!(b05_trickle_ice_r, 60, trickle_flags("b05r", "R"));
example_test!(b05_trickle_ice_hs, 60, trickle_flags("b05hs", "HS"));
example_test!(b05_trickle_ice_hr, 60, trickle_flags("b05hr", "HR"));
example_test!(b05_trickle_ice_sr, 60, trickle_flags("b05sr", "SR"));
example_test!(b05_trickle_ice_hsr, 60, trickle_flags("b05hsr", "HSR"));

/// No flags at all falls back to host candidates.
async fn trickle_default() -> Result<()> {
    let t = Trickle::start("b05d", "trickle-ice", &[]).await?;
    t.ex.wait_line(
        "All candidate types are disabled! Let's fallback to use Host type",
        5,
    )
    .await?;
    t.exchange(30).await?;
    let types = t.signaled().await?;
    ensure!(
        !types.is_empty() && types.iter().all(|c| c == "host"),
        "signaled {types:?}"
    );
    t.finish().await
}

example_test!(b05_trickle_ice_default_host, 60, trickle_default());

const MDNS_NAME: &str = "webrtc-rs-hides-local-ip-by-mdns.local";

/// The `.local` names in an SDP's candidates.
fn local_names(sdp: &str) -> Vec<String> {
    sdp.lines()
        .filter(|l| l.starts_with("a=candidate:"))
        .filter_map(|l| l.split_whitespace().nth(4))
        .filter(|a| a.ends_with(".local"))
        .map(str::to_owned)
        .collect()
}

/// B06 mdns-query-and-gather against the mDNS demo page, which echoes like
/// the data-channels demo. Chrome hides its hosts behind .local names; the
/// queries and answers are captured on the multicast group.
async fn mdns(case: &str, args: &[&str], input: Input) -> Result<()> {
    let query_only = args.contains(&"--query-only");
    let sniffer = MdnsSniffer::start()?;
    let s = fiddle_offer_in(
        case,
        "mdns-query-and-gather",
        args,
        input,
        "",
        &[NO_FAKE_MEDIA],
    )
    .await?;
    let chrome_names = local_names(s.offer["sdp"].as_str().unwrap_or(""));
    ensure!(!chrome_names.is_empty(), "Chrome did not hide its hosts");
    let answer_sdp = s.answer["sdp"].as_str().unwrap_or("").to_owned();
    let candidates: Vec<&str> = answer_sdp
        .lines()
        .filter(|l| l.starts_with("a=candidate:"))
        .filter(|l| l.contains(" typ host"))
        .collect();
    let hidden = candidates
        .iter()
        .all(|c| c.split_whitespace().nth(4) == Some(MDNS_NAME));
    ensure!(
        !candidates.is_empty() && hidden != query_only,
        "answer host candidates {candidates:?}"
    );
    s.connected().await?;
    s.check_dtls_role(args.contains(&"--client")).await?;
    let msg = format!("{case}-echo");
    s.page.set_value("#message", &msg).await?;
    s.page.click("[onclick*='sendMessage']").await?;
    s.ex.wait_line(
        &format!("Message from DataChannel 'foo': '{msg}', Echoing back"),
        15,
    )
    .await?;
    s.page
        .wait(
            &format!(
                "document.getElementById('logs').innerText.includes({})",
                js(format!("payload '{msg}'"))
            ),
            "the echo",
            15,
        )
        .await?;
    let pair = s.page.eval("__pair()").await?;
    if query_only {
        // The example must have asked for one of Chrome's names, and the
        // name must have been answered on the group.
        let asked: Vec<_> = chrome_names
            .iter()
            .filter(|n| !sniffer.queried(n).is_empty())
            .collect();
        ensure!(
            !asked.is_empty(),
            "no query for Chrome's names {chrome_names:?}"
        );
        ensure!(
            asked.iter().any(|n| !sniffer.answered(n).is_empty()),
            "no answer for {asked:?}"
        );
    } else {
        // Chrome only knows the example by its advertised name: a host pair
        // and an answer on the group show the name was resolved.
        ensure!(pair["remote"] == "host", "{case}: {pair}");
        ensure!(
            !sniffer.queried(MDNS_NAME).is_empty(),
            "nobody asked for {MDNS_NAME}"
        );
        ensure!(
            !sniffer.answered(MDNS_NAME).is_empty(),
            "the example never answered for {MDNS_NAME}"
        );
    }
    eprintln!("{case}: selected {pair}");
    s.finish(&[]).await
}

example_test!(
    b06_mdns_query_and_gather,
    60,
    mdns("b06", &[], Input::Stdin)
);
example_test!(
    b06_mdns_query_and_gather_client,
    60,
    mdns("b06c", &["--client"], Input::Stdin)
);
example_test!(
    b06_mdns_query_only_client_file,
    60,
    mdns("b06f", &["--client", "--query-only"], Input::File)
);
example_test!(
    b06_mdns_query_only,
    60,
    mdns("b06q", &["--query-only"], Input::Stdin)
);

/// Keeps every data channel the page creates in `window.__dcs`.
const KEEP_CHANNELS: &str = r#"
(() => {
    window.__dcs = [];
    const create = RTCPeerConnection.prototype.createDataChannel;
    RTCPeerConnection.prototype.createDataChannel = function (...args) {
        const dc = create.apply(this, args);
        window.__dcs.push(dc);
        return dc;
    };
})();
"#;

/// B07 ice-tcp: the page offers and the example answers with a passive TCP
/// candidate on its fixed port; Chrome connects actively over TCP.
async fn ice_tcp() -> Result<()> {
    let mut ex = Example::spawn_with("ice-tcp", &[], &["examples/ice-tcp/index.html"]).await?;
    wait_listening(8080, 30).await?;
    ex.wait_line("Listening for ICE TCP connections on ", 10)
        .await?;
    let chrome = Chrome::launch("b07", &[]).await?;
    let page = chrome.open("http://127.0.0.1:8080/", KEEP_CHANNELS).await?;
    page.wait(CONNECTED, "the TCP connection", 30).await?;
    let pair = page.eval("__pair()").await?;
    ensure!(
        pair["protocol"] == "tcp" && pair["tcpType"] == "active" && pair["remotePort"] == 8443,
        "pair {pair}"
    );
    page.wait(
        "[...document.querySelectorAll('#inboundDataChannelMessages .msg')]\
         .filter(e => e.textContent.includes('[Server]: ')).length >= 2",
        "server messages",
        10,
    )
    .await?;
    // Vary message boundaries reproducibly on repeat runs.
    let seed = std::env::var("CHROME_TEST_SEED")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let extended = std::env::var("CHROME_TEST_LOAD").as_deref() == Ok("extended");
    let stride = if extended {
        640 + (seed % 193) as usize
    } else {
        700
    };
    for i in 0..if extended { 8 } else { 3 } {
        // Messages up to several TCP frames long.
        let text = format!("b07-{i}-{}", "x".repeat(stride * i));
        page.eval(&format!("window.__dcs[0].send({})", js(&text)))
            .await?;
        ex.wait_line(&format!("Message from DataChannel 'data': '{text}'"), 10)
            .await?;
    }
    page.check_clean(&[])?;
    ensure!(ex.interrupt(15).await?.success(), "unclean exit");
    Ok(())
}

example_test!(b07_ice_tcp, 60, ice_tcp());

/// B08 and B09 together on dynamic addresses: the active offer dials the
/// passive answer's listener. Chrome cannot take the passive role the active
/// offer needs, so this is the suite's one pair of native peers.
async fn ice_tcp_native_pair() -> Result<()> {
    let (offer_http, answer_http) = (free_port(), free_port());
    let tcp = free_port();
    let mut answer = Example::spawn(
        "ice-tcp-passive-answer",
        &[
            "--tcp-address",
            &format!("127.0.0.1:{tcp}"),
            "--http-address",
            &format!("127.0.0.1:{answer_http}"),
            "--offer-address",
            &format!("127.0.0.1:{offer_http}"),
        ],
    )
    .await?;
    answer
        .wait_line(
            &format!("[Answer] TCP passive listener at 127.0.0.1:{tcp}"),
            30,
        )
        .await?;
    wait_listening(answer_http, 10).await?;
    let mut offer = Example::spawn(
        "ice-tcp-active-offer",
        &[
            "--http-address",
            &format!("127.0.0.1:{offer_http}"),
            "--answer-address",
            &format!("127.0.0.1:{answer_http}"),
        ],
    )
    .await?;
    offer
        .wait_line("[Offer] Received answer from remote peer", 30)
        .await?;
    answer
        .wait_line("[Answer] Peer Connection State: connected", 30)
        .await?;
    offer
        .wait_line("[Offer] Peer Connection State: connected", 30)
        .await?;
    offer
        .wait_line("[Offer] Message from DataChannel '", 15)
        .await?;
    answer
        .wait_line("[Answer] Message from DataChannel '", 15)
        .await?;
    ensure!(
        offer.count("Received remote candidate: ") >= 1,
        "the offer never received the passive candidate"
    );
    ensure!(offer.interrupt(15).await?.success(), "offer exit");
    ensure!(answer.interrupt(15).await?.success(), "answer exit");
    Ok(())
}

example_test!(b08_b09_ice_tcp_native_pair, 60, ice_tcp_native_pair());

/// B09 ice-tcp-passive-answer with Chrome as the active offerer; the harness
/// carries the offer, answer and trickled candidate.
async fn ice_tcp_passive_chrome() -> Result<()> {
    let mut cap = Capture::bind().await?;
    let (http, tcp) = (free_port(), free_port());
    let mut ex = Example::spawn(
        "ice-tcp-passive-answer",
        &[
            "--tcp-address",
            &format!("127.0.0.1:{tcp}"),
            "--http-address",
            &format!("127.0.0.1:{http}"),
            "--offer-address",
            &cap.addr().to_string(),
        ],
    )
    .await?;
    ex.wait_line("[Answer] TCP passive listener at", 30).await?;
    wait_listening(http, 10).await?;
    let chrome = Chrome::launch("b09", &[]).await?;
    let page = chrome.open_local("b09", "").await?;
    let offer = page
        .run(
            r#"
            const pc = new RTCPeerConnection();
            window.t = {messages: []};
            const dc = pc.createDataChannel("data");
            window.dc = dc;
            dc.onmessage = e => t.messages.push(e.data);
            await pc.setLocalDescription(await pc.createOffer());
            await gathered(pc);
            return pc.localDescription.toJSON();
            "#,
        )
        .await?;
    let (status, body) = post(&format!("http://127.0.0.1:{http}/sdp"), &offer.to_string()).await?;
    ensure!(status == 200, "/sdp answered {status}: {body}");
    page.run(&format!(
        "await window.__pcs[0].setRemoteDescription({body});"
    ))
    .await?;
    // The answer also trickles an active candidate, on the discard port.
    let passive = format!(" {tcp} typ host tcptype passive");
    let mut candidate = String::new();
    for _ in 0..8 {
        candidate = cap.next("/candidate", 10).await?;
        if candidate.contains(&passive) {
            break;
        }
    }
    ensure!(
        candidate.contains(&passive),
        "no passive candidate; last {candidate}"
    );
    page.run(&format!(
        "await window.__pcs[0].addIceCandidate({{candidate: {}, sdpMid: '0', sdpMLineIndex: 0}});",
        js(&candidate)
    ))
    .await?;
    page.wait(CONNECTED, "the TCP connection", 30).await?;
    let pair = page.eval("__pair()").await?;
    ensure!(
        pair["protocol"] == "tcp" && pair["remotePort"] == tcp,
        "pair {pair}"
    );
    page.wait("t.messages.length >= 1", "a message from the example", 10)
        .await?;
    page.eval("dc.send('b09-hello')").await?;
    ex.wait_line("[Answer] Message from DataChannel 'data': 'b09-hello'", 10)
        .await?;
    page.check_clean(&[])?;
    ensure!(ex.interrupt(15).await?.success(), "unclean exit");
    Ok(())
}

example_test!(
    b09_ice_tcp_passive_answer_chrome,
    60,
    ice_tcp_passive_chrome()
);
