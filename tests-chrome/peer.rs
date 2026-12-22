//! The async webrtc peer under test, with its callbacks forwarded to queues
//! the cases read in order.
use anyhow::{Context, Result, bail, ensure};
use rtc::peer_connection::configuration::RTCOfferOptions;
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCIceGatheringState, RTCPeerConnectionState, RTCSessionDescription, Registry,
    register_default_interceptors,
};

/// What a remote track exposed from inside `on_track`, before any packet.
#[derive(Debug, Clone)]
pub struct TrackSeen {
    pub ssrcs: Vec<u32>,
    pub codec: Option<String>,
    pub codings: usize,
}

struct Handler {
    gathered: mpsc::UnboundedSender<()>,
    state: watch::Sender<RTCPeerConnectionState>,
    channels: mpsc::UnboundedSender<Arc<dyn DataChannel>>,
    tracks: mpsc::UnboundedSender<(TrackSeen, Arc<dyn TrackRemote>)>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        eprintln!("webrtc {state}");
        let _ = self.state.send(state);
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let _ = self.channels.send(dc);
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let ssrcs = track.ssrcs().await;
        let codec = match ssrcs.first() {
            Some(&ssrc) => track.codec(ssrc).await.map(|c| c.mime_type),
            None => None,
        };
        let codings = track.codings().await.len();
        let seen = TrackSeen {
            ssrcs,
            codec,
            codings,
        };
        let _ = self.tracks.send((seen, track));
    }
}

pub struct Peer {
    pub pc: Arc<dyn PeerConnection>,
    gathered: mpsc::UnboundedReceiver<()>,
    pub state: watch::Receiver<RTCPeerConnectionState>,
    pub channels: mpsc::UnboundedReceiver<Arc<dyn DataChannel>>,
    pub tracks: mpsc::UnboundedReceiver<(TrackSeen, Arc<dyn TrackRemote>)>,
}

impl Peer {
    /// A peer with the default codecs and interceptors on a loopback socket.
    pub async fn new() -> Result<Self> {
        let mut media = MediaEngine::default();
        media.register_default_codecs()?;
        let registry = register_default_interceptors(Registry::new(), &mut media)?;
        Self::with(media, registry).await
    }

    pub async fn with(media: MediaEngine, registry: Registry) -> Result<Self> {
        let builder = PeerConnectionBuilder::new()
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .with_udp_addrs(vec!["127.0.0.1:0"]);
        Self::build(builder).await
    }

    /// Builds the connection with the handler that this peer reports from.
    pub async fn build(builder: PeerConnectionBuilder<&'static str>) -> Result<Self> {
        let (gathered_tx, gathered) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(RTCPeerConnectionState::New);
        let (channels_tx, channels) = mpsc::unbounded_channel();
        let (tracks_tx, tracks) = mpsc::unbounded_channel();
        let pc = builder
            .with_handler(Arc::new(Handler {
                gathered: gathered_tx,
                state: state_tx,
                channels: channels_tx,
                tracks: tracks_tx,
            }))
            .build()
            .await?;
        Ok(Self {
            pc: Arc::new(pc),
            gathered,
            state,
            channels,
            tracks,
        })
    }

    /// Applies a local description and returns it once gathering for it has
    /// completed, so the SDP carries the candidates (no trickle).
    async fn apply_local(&mut self, desc: RTCSessionDescription) -> Result<String> {
        while self.gathered.try_recv().is_ok() {}
        self.pc.set_local_description(desc).await?;
        // A description that keeps the current ICE session gathers nothing
        // new, so only a missing candidate is an error.
        let _ = timeout(Duration::from_secs(5), self.gathered.recv()).await;
        let sdp = self
            .pc
            .local_description()
            .await
            .context("no local description")?
            .sdp;
        ensure!(
            sdp.contains("a=candidate:"),
            "no webrtc candidate in:\n{sdp}"
        );
        Ok(sdp)
    }

    pub async fn offer(&mut self, ice_restart: bool) -> Result<String> {
        let offer = self
            .pc
            .create_offer(Some(
                RTCOfferOptions::default().with_ice_restart(ice_restart),
            ))
            .await?;
        self.apply_local(offer).await
    }

    /// Answers a remote offer.
    pub async fn answer(&mut self, offer: &str) -> Result<String> {
        self.pc
            .set_remote_description(RTCSessionDescription::offer(offer.to_owned())?)
            .await?;
        let answer = self.pc.create_answer(None).await?;
        self.apply_local(answer).await
    }

    pub async fn accept(&self, answer: &str) -> Result<()> {
        self.pc
            .set_remote_description(RTCSessionDescription::answer(answer.to_owned())?)
            .await?;
        Ok(())
    }

    /// Waits for `state`, failing on a terminal state on the way.
    pub async fn reach(&mut self, state: RTCPeerConnectionState) -> Result<()> {
        timeout(Duration::from_secs(20), async {
            loop {
                let now = *self.state.borrow_and_update();
                if now == state {
                    return Ok(());
                }
                if now == RTCPeerConnectionState::Failed && state != now {
                    bail!("webrtc peer connection failed");
                }
                self.state.changed().await?;
            }
        })
        .await
        .with_context(|| format!("webrtc never reached {state}"))?
    }

    pub async fn connected(&mut self) -> Result<()> {
        self.reach(RTCPeerConnectionState::Connected).await
    }

    /// The next data channel the remote peer announced.
    pub async fn remote_channel(&mut self) -> Result<Arc<dyn DataChannel>> {
        timeout(Duration::from_secs(15), self.channels.recv())
            .await
            .context("no remote data channel")?
            .context("handler gone")
    }

    /// The next remote track, with what it exposed inside `on_track`.
    pub async fn remote_track(&mut self) -> Result<(TrackSeen, Arc<dyn TrackRemote>)> {
        timeout(Duration::from_secs(15), self.tracks.recv())
            .await
            .context("no remote track")?
            .context("handler gone")
    }
}

/// A data channel's events, as the one consumer of its `poll()`.
#[derive(Debug, PartialEq)]
pub enum Channel {
    Open,
    Message(String),
    Close,
}

pub struct Events(mpsc::UnboundedReceiver<Channel>);

/// Starts the single reader of `dc`'s events.
pub fn observe(dc: Arc<dyn DataChannel>) -> Events {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(event) = dc.poll().await {
            let event = match event {
                DataChannelEvent::OnOpen => Channel::Open,
                DataChannelEvent::OnMessage(msg) => {
                    Channel::Message(String::from_utf8_lossy(&msg.data).into_owned())
                }
                DataChannelEvent::OnClose => Channel::Close,
                _ => continue,
            };
            let close = event == Channel::Close;
            if tx.send(event).is_err() || close {
                break;
            }
        }
    });
    Events(rx)
}

impl Events {
    pub async fn next(&mut self) -> Result<Channel> {
        timeout(Duration::from_secs(15), self.0.recv())
            .await
            .context("no data channel event")?
            .context("data channel events ended")
    }

    /// Requires exactly `expected` next.
    pub async fn expect(&mut self, expected: Channel) -> Result<()> {
        let got = self.next().await?;
        ensure!(got == expected, "expected {expected:?}, got {got:?}");
        Ok(())
    }
}

/// The ICE credentials of a description.
pub fn credentials(sdp: &str) -> (String, String) {
    let get = |key: &str| {
        sdp.lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    (get("a=ice-ufrag:"), get("a=ice-pwd:"))
}

/// A JavaScript literal.
pub fn js(v: impl serde::Serialize) -> String {
    serde_json::json!(v).to_string()
}

/// Launches Chrome with one local page holding the case's peer connection.
pub async fn browser(case: &str) -> Result<(crate::cdp::Chrome, crate::cdp::Page)> {
    let chrome = crate::cdp::Chrome::launch(case, &[]).await?;
    let page = chrome.open_local(case, "").await?;
    page.eval(crate::PAGE).await?;
    Ok((chrome, page))
}

/// Chrome's text, read back from a JavaScript string expression.
pub async fn sdp(page: &crate::cdp::Page, expr: &str) -> Result<String> {
    let sdp = page.eval_str(expr).await?;
    ensure!(sdp.starts_with("v=0"), "not a description: {sdp:?}");
    Ok(sdp)
}
