//! `SampleWriter::write_samples` against headless Chrome (rtc#323).
//!
//! webrtc sends Chrome Opus silence, three 20 ms frames at a time every 60 ms. Opus has one frame
//! per packet, so each must have its own timestamp: Chrome then plays them without losing or
//! discarding any, and hardly has to conceal a gap.
use crate::peer::{Peer, browser, js, sdp};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_OPUS;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use webrtc::media_stream::track_local::{TrackLocal, static_sample::TrackLocalStaticSample};

/// 20 ms of silence.
const SILENCE: &[u8] = &[0xf8, 0xff, 0xfe];
const SSRC: u32 = 2001;

fn track() -> Result<Arc<TrackLocalStaticSample>> {
    let track = MediaStreamTrack::new(
        "stream".to_owned(),
        "mic".to_owned(),
        "mic".to_owned(),
        RtpCodecKind::Audio,
        vec![
            RTCRtpEncodingParameters::default()
                .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(SSRC))
                .with_codec(
                    RTCRtpCodec::default()
                        .with_mime_type(MIME_TYPE_OPUS.to_owned())
                        .with_clock_rate(48_000)
                        .with_channels(2)
                        .with_sdp_fmtp_line("minptime=10;useinbandfec=1".to_owned()),
                ),
        ],
    );
    Ok(Arc::new(TrackLocalStaticSample::new(
        Instant::now(),
        track,
    )?))
}

async fn run(case: &str) -> Result<()> {
    let (_chrome, page) = browser(case).await?;
    page.eval(
        r#"
        pc.ontrack = ({track}) => {
            const audio = document.createElement("audio");
            audio.autoplay = true;
            audio.srcObject = new MediaStream([track]);
            document.body.append(audio);
        };
        window.__audio = async () => [...(await pc.getStats()).values()]
            .find(s => s.type === "inbound-rtp" && s.kind === "audio") || {};
        true
        "#,
    )
    .await?;

    let mut peer = Peer::new().await?;
    let track = track()?;
    let sender = peer
        .pc
        .add_track(track.clone() as Arc<dyn TrackLocal>)
        .await?;
    let offer = peer.offer(false).await?;
    let answer = sdp(&page, &format!("answer({})", js(&offer))).await?;
    peer.accept(&answer).await?;
    peer.connected().await?;
    let parameters = sender.get_parameters().await?.rtp_parameters;
    let codec = parameters.codecs.first().context("no codec")?;
    let payload_type = codec.payload_type;

    let sending = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(60));
        loop {
            tick.tick().await;
            let sample = || {
                Sample::new(Instant::now())
                    .with_data(Bytes::from_static(SILENCE))
                    .with_duration(Duration::from_millis(20))
            };
            let samples = [sample(), sample(), sample()];
            let writer = track.sample_writer(SSRC, payload_type);
            writer.write_samples(&samples).await?;
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    });

    // Three seconds of audio.
    let received = page
        .wait(
            "__audio().then(s => s.packetsReceived >= 150)",
            "150 Opus packets",
            20,
        )
        .await;
    let stats = page.eval("__audio()").await;
    let ended = sending.is_finished();
    sending.abort();
    ensure!(!ended, "writing failed: {:?}", sending.await);
    let stats = stats?;
    received.with_context(|| format!("{stats}"))?;
    let stat = |name: &str| stats[name].as_f64().unwrap_or(0.0);
    ensure!(stat("packetsLost") == 0.0, "lost: {stats}");
    ensure!(stat("packetsDiscarded") == 0.0, "discarded: {stats}");
    let (concealed, total) = (stat("concealedSamples"), stat("totalSamplesReceived"));
    ensure!(total >= 48_000.0, "not played: {stats}");
    ensure!(concealed < total / 4.0, "concealed: {stats}");
    peer.pc.close().await?;
    page.check_clean(&[])
}

chrome_test!(
    samples_written_together,
    60,
    run("write-samples-samples-written-together")
);
