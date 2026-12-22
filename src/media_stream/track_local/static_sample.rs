//! Local track that accepts raw media samples and packetizes them.
//!
//! [`TrackLocalStaticSample`](crate::media_stream::track_local::static_sample::TrackLocalStaticSample) takes encoded frames — VP8/VP9/H.264 video, Opus audio — as
//! [`Sample`](rtc::media::Sample)s and does the RTP work for you: it packetizes each sample
//! into one or more RTP packets at the codec's MTU, assigns sequence numbers, and sets
//! timestamps from the sample duration.
//!
//! Reach for this when your application holds *media*. If it already holds RTP packets (an
//! RTP forwarder, an SFU, a media server feed), use
//! [`TrackLocalStaticRTP`](crate::media_stream::track_local::static_rtp::TrackLocalStaticRTP) instead and skip the
//! packetizer.
//!
//! # Examples
//!
//! A track is built from a [`MediaStreamTrack`] describing the stream ids, kind, and one
//! encoding per SSRC. Construction fails if a codec has no packetizer (see
//! [`TrackLocalStaticSample::new`](crate::media_stream::track_local::static_sample::TrackLocalStaticSample::new)):
//!
//! ```no_run
//! use rtc::media_stream::MediaStreamTrack;
//! use rtc::rtp_transceiver::rtp_sender::{
//!     RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
//! };
//! use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
//! use std::time::Instant;
//!
//! # fn example(video_codec: RTCRtpCodec, ssrc: u32) -> Result<(), Box<dyn std::error::Error>> {
//! let track = TrackLocalStaticSample::new(Instant::now(), MediaStreamTrack::new( // Exemption: usage in #doctest code
//!     "stream-id".to_owned(),
//!     "track-id".to_owned(),
//!     "track-label".to_owned(),
//!     RtpCodecKind::Video,
//!     vec![RTCRtpEncodingParameters {
//!         rtp_coding_parameters: RTCRtpCodingParameters {
//!             ssrc: Some(ssrc),
//!             ..Default::default()
//!         },
//!         codec: video_codec,
//!         ..Default::default()
//!     }],
//! ))?;
//! # let _ = track;
//! # Ok(())
//! # }
//! ```
//!
//! Write samples either directly with
//! [`write_sample`](crate::media_stream::track_local::static_sample::TrackLocalStaticSample::write_sample), or through
//! [`sample_writer`](crate::media_stream::track_local::static_sample::TrackLocalStaticSample::sample_writer), which returns a
//! [`SampleWriter`](crate::media_stream::track_local::static_sample::SampleWriter) builder for attaching per-packet RTP header extensions such as audio
//! level or video orientation:
//!
//! ```no_run
//! use rtc::media::Sample;
//! use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
//!
//! # async fn example(
//! #     track: &TrackLocalStaticSample,
//! #     ssrc: u32,
//! #     payload_type: u8,
//! #     sample: &Sample,
//! # ) -> Result<(), Box<dyn std::error::Error>> {
//! track
//!     .sample_writer(ssrc, payload_type)
//!     .write_sample(sample)
//!     .await?;
//! # Ok(())
//! # }
//! ```

use crate::error::{Error, Result};
use crate::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use crate::media_stream::track_local::{TrackLocal, TrackLocalContext, TrackLocalEvent};
use crate::runtime::Receiver;
use rtc::media::Sample;
use rtc::media_stream::{
    MediaStreamId, MediaStreamTrack, MediaStreamTrackId, MediaStreamTrackState,
    MediaTrackCapabilities, MediaTrackConstraints, MediaTrackSettings,
};
use rtc::rtp::packetizer::{Frame, Packetizer};
use rtc::rtp::sequence::Sequencer;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpEncodingParameters, RtpCodecKind};
use rtc::rtp_transceiver::{PayloadType, RtpStreamId, SSRC};
use rtc::shared::error::flatten_errs;
use rtc::{rtcp, rtp};
use std::collections::HashMap;
use std::time::Instant;

const RTP_OUTBOUND_MTU: usize = 1200;

/// TrackLocalStaticRTP  is a TrackLocal that has a pre-set codec and accepts RTP Packets.
/// If you wish to send a media.Sample use TrackLocalStaticSample
#[derive(Clone)]
pub struct TrackLocalStaticSample {
    rtp_track: TrackLocalStaticRTP,
    packetizers: HashMap<SSRC, Mutex<Box<dyn Packetizer>>>,
    sequencers: HashMap<SSRC, Box<dyn Sequencer>>,
}

impl TrackLocalStaticSample {
    /// Creates a new `TrackLocalStaticSample` with the given [`MediaStreamTrack`].
    pub fn new(now: Instant, track: MediaStreamTrack) -> Result<Self> {
        let (mut packetizers, mut sequencers) = (HashMap::new(), HashMap::new());
        for ssrc in track.ssrcs() {
            if let Some(codec) = track.codec(ssrc) {
                let payloader = codec.payloader()?;
                let sequencer: Box<dyn Sequencer> = Box::new(rtp::sequence::new_random_sequencer());
                let packetizer: Mutex<Box<dyn Packetizer>> =
                    Mutex::new(Box::new(rtp::packetizer::new_packetizer(
                        now,
                        RTP_OUTBOUND_MTU,
                        0, // Value is handled when writing
                        ssrc,
                        payloader,
                        sequencer.clone(),
                        codec.clock_rate,
                    )));
                packetizers.insert(ssrc, packetizer);
                sequencers.insert(ssrc, sequencer);
            }
        }

        Ok(Self {
            rtp_track: TrackLocalStaticRTP::new(track),
            packetizers,
            sequencers,
        })
    }

    /// Creates a new [`SampleWriter`] for writing media samples to the specified SSRC and PayloadType.
    pub fn sample_writer(&self, ssrc: SSRC, payload_type: PayloadType) -> SampleWriter<'_> {
        SampleWriter::new(self, ssrc, payload_type)
    }

    /// Packetizes and writes a media [`Sample`] to the track with the specified SSRC, PayloadType and header extensions.
    pub async fn write_sample(
        &self,
        ssrc: SSRC,
        payload_type: PayloadType,
        sample: &Sample,
        extensions: &[rtp::extension::HeaderExtension],
    ) -> Result<()> {
        self.write_samples(ssrc, payload_type, std::slice::from_ref(sample), extensions)
            .await
    }

    /// Packetizes and writes consecutive samples that are ready together.
    ///
    /// If the codec's payload format allows it, a packet carries as many of them as fit.
    /// Otherwise this is the same as [`write_sample`](Self::write_sample) for each. All packets
    /// have the header extensions.
    pub async fn write_samples(
        &self,
        ssrc: SSRC,
        payload_type: PayloadType,
        samples: &[Sample],
        extensions: &[rtp::extension::HeaderExtension],
    ) -> Result<()> {
        let clock_rate = if let Some(codec) = self.codec(ssrc).await {
            codec.clock_rate as f64
        } else {
            return Err(Error::CodecNotFound);
        };

        let mut packets = vec![];
        let mut failed = None;
        if let Some(packetizer) = self.packetizers.get(&ssrc) {
            // Held for all samples, so that no other writer numbers packets in between.
            let mut packetizer = packetizer.lock().await;
            // A packet can't carry samples from before and after dropped packets.
            for run in samples.chunk_by(|_, next| next.prev_dropped_packets == 0) {
                match self.packetize(packetizer.as_mut(), ssrc, clock_rate, run) {
                    Ok(made) => packets.extend(made),
                    Err(err) => {
                        failed = Some(err);
                        break;
                    }
                }
            }
        }

        // Packets made before a failure have their sequence numbers, so they are still sent.
        let mut write_errs = vec![];
        for mut pkt in packets {
            pkt.header.payload_type = payload_type;
            if let Err(err) = self
                .rtp_track
                .write_rtp_with_extensions(pkt, extensions)
                .await
            {
                write_errs.push(err);
            }
        }

        match failed {
            Some(err) if write_errs.is_empty() => Err(err),
            failed => {
                write_errs.extend(failed);
                flatten_errs(write_errs)
            }
        }
    }

    /// The packets for samples of which only the first can follow dropped packets.
    fn packetize(
        &self,
        packetizer: &mut dyn Packetizer,
        ssrc: SSRC,
        clock_rate: f64,
        samples: &[Sample],
    ) -> Result<Vec<rtp::Packet>> {
        let frames: Vec<Frame> = samples
            .iter()
            .map(|sample| {
                // Rounded: a duration rarely is a whole number of nanoseconds.
                let units = (sample.duration.as_secs_f64() * clock_rate).round() as u32;
                Frame::new(sample.data.clone(), units)
            })
            .collect();
        let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
            return Ok(vec![]);
        };

        // skip packets by the number of previously dropped packets, which are missing even if
        // these samples can't be packetized
        if let Some(sequencer) = self.sequencers.get(&ssrc) {
            for _ in 0..first.prev_dropped_packets {
                sequencer.next_sequence_number();
            }
        }

        if first.prev_dropped_packets > 0 {
            let dropped = first.prev_dropped_packets as u32;
            packetizer.skip_samples(frames[0].samples.wrapping_mul(dropped));
        }
        // The sample's own instant: when the frame was generated, which is what the
        // absolute-send-time extension should carry — not when this task got round to it.
        packetizer.packetize_frames(last.timestamp, &frames)
    }
}

#[async_trait::async_trait]
impl Track for TrackLocalStaticSample {
    async fn stream_id(&self) -> MediaStreamId {
        self.rtp_track.stream_id().await
    }

    async fn track_id(&self) -> MediaStreamTrackId {
        self.rtp_track.track_id().await
    }

    async fn label(&self) -> String {
        self.rtp_track.label().await
    }

    async fn kind(&self) -> RtpCodecKind {
        self.rtp_track.kind().await
    }

    async fn rid(&self, ssrc: SSRC) -> Option<RtpStreamId> {
        self.rtp_track.rid(ssrc).await
    }

    async fn codec(&self, ssrc: SSRC) -> Option<RTCRtpCodec> {
        self.rtp_track.codec(ssrc).await
    }

    async fn ssrcs(&self) -> Vec<SSRC> {
        self.rtp_track.ssrcs().await
    }

    async fn enabled(&self) -> bool {
        self.rtp_track.enabled().await
    }

    async fn set_enabled(&self, enabled: bool) {
        self.rtp_track.set_enabled(enabled).await;
    }

    async fn muted(&self) -> bool {
        self.rtp_track.muted().await
    }

    async fn set_muted(&self, muted: bool) {
        self.rtp_track.set_muted(muted).await;
    }

    async fn ready_state(&self) -> MediaStreamTrackState {
        self.rtp_track.ready_state().await
    }

    async fn stop(&self) {
        self.rtp_track.stop().await;
    }

    async fn get_capabilities(&self) -> MediaTrackCapabilities {
        self.rtp_track.get_capabilities().await
    }

    async fn get_constraints(&self) -> MediaTrackConstraints {
        self.rtp_track.get_constraints().await
    }

    async fn get_settings(&self) -> MediaTrackSettings {
        self.rtp_track.get_settings().await
    }

    async fn apply_constraints(&self, constraints: Option<MediaTrackConstraints>) {
        self.rtp_track.apply_constraints(constraints).await;
    }

    async fn codings(&self) -> Vec<RTCRtpEncodingParameters> {
        self.rtp_track.codings().await
    }

    async fn add_coding(&self, coding: RTCRtpEncodingParameters) {
        self.rtp_track.add_coding(coding).await;
    }
}

#[async_trait::async_trait]
impl TrackLocal for TrackLocalStaticSample {
    async fn track(&self) -> MediaStreamTrack {
        self.rtp_track.track().await
    }

    async fn bind(&self, ctx: TrackLocalContext, evt_rx: Receiver<TrackLocalEvent>) {
        self.rtp_track.bind(ctx, evt_rx).await;
    }

    async fn unbind(&self) {
        self.rtp_track.unbind().await;
    }

    async fn write_rtp(&self, packet: rtp::Packet) -> Result<()> {
        self.rtp_track.write_rtp(packet).await
    }

    async fn write_rtcp(&self, packets: Vec<Box<dyn rtcp::Packet>>) -> Result<()> {
        self.rtp_track.write_rtcp(packets).await
    }

    async fn poll(&self) -> Option<TrackLocalEvent> {
        self.rtp_track.poll().await
    }
}

mod sample_writer {
    use super::TrackLocalStaticSample;
    use crate::error::Result;
    use rtc::media::Sample;
    use rtc::rtp::extension::HeaderExtension;
    use rtc::rtp::extension::audio_level_extension::AudioLevelExtension;
    use rtc::rtp::extension::video_orientation_extension::VideoOrientationExtension;
    use rtc::rtp_transceiver::{PayloadType, SSRC};

    /// Helper for writing Samples via [`TrackLocalStaticSample`] that carry extra RTP data.
    ///
    /// Created via [`TrackLocalStaticSample::sample_writer`].
    pub struct SampleWriter<'track> {
        ssrc: SSRC,
        payload_type: PayloadType,
        track: &'track TrackLocalStaticSample,
        extensions: Vec<HeaderExtension>,
    }

    impl<'track> SampleWriter<'track> {
        pub(super) fn new(
            track: &'track TrackLocalStaticSample,
            ssrc: SSRC,
            payload_type: PayloadType,
        ) -> Self {
            Self {
                ssrc,
                payload_type,
                track,
                extensions: vec![],
            }
        }

        /// Add a RTP audio level extension to all packets written for the sample.
        ///
        /// This overwrites any previously configured audio level extension.
        pub fn with_audio_level(self, ext: AudioLevelExtension) -> Self {
            self.with_extension(HeaderExtension::AudioLevel(ext))
        }

        /// Add a RTP video orientation extension to all packets written for the sample.
        ///
        /// This overwrites any previously configured video orientation extension.
        pub fn with_video_orientation(self, ext: VideoOrientationExtension) -> Self {
            self.with_extension(HeaderExtension::VideoOrientation(ext))
        }

        /// Add any RTP extension to all packets written for the sample.
        pub fn with_extension(mut self, ext: HeaderExtension) -> Self {
            self.extensions.retain(|e| !e.is_same(&ext));

            self.extensions.push(ext);

            self
        }

        /// Write the sample to the track.
        ///
        /// Creates one or more RTP packets with any extensions specified for each packet and sends
        /// them.
        pub async fn write_sample(self, sample: &Sample) -> Result<()> {
            self.write_samples(std::slice::from_ref(sample)).await
        }

        /// Write consecutive samples that are ready together to the track.
        ///
        /// If the codec's payload format allows it, a packet carries as many of them as fit. Any
        /// extensions specified are on every packet.
        pub async fn write_samples(self, samples: &[Sample]) -> Result<()> {
            self.track
                .write_samples(self.ssrc, self.payload_type, samples, &self.extensions)
                .await
        }
    }
}

use crate::media_stream::Track;
use crate::runtime::Mutex;
pub use sample_writer::SampleWriter;
