// SPDX-License-Identifier: Apache-2.0
// `harletty info` on a DTS stream: what the first seconds establish about
// it, without decoding the rest. Reads a pipe as well as a file, so a
// player or a front end can ask `ffmpeg … -f dts - | harletty info -` what
// a track carries before committing to a full extraction.
//
// Reported: the codec (core only, or DTS-HD MA when an XLL substream
// follows), the bed, the spatial presentation the extension declares (the
// DTS:X profile, or an Auro-3D carrier found in the low bits), and how many
// frames were needed to say so.

use anyhow::Result;
use auro::{Shape, Trial, Verdict};
use dca::{
    ExssKind, HdDecoder, HdError, PcmDecoder, XPresentation, exss_kind, exss_substream_size,
};
use decode_session::dts::{Ending, Event, split};
use std::ops::ControlFlow;

use super::command::InfoArgs;
use super::decode::auro_stage::POLICY;
use super::decode::dts_handler::presentation_label;
use super::decode::dts_thread::core_header;
use super::info_report::{AuroFacts, InfoReport, Spatial};
use crate::input::InputReader;

/// Seconds of audio inspected at most, for a stream whose lossless frames
/// are slow to come (peak-bitrate buffering), unless `--max-seconds` says
/// otherwise.
pub(super) const DEFAULT_MAX_SECONDS: f64 = 20.0;
/// Bytes read at most, whatever the sample rate says.
const MAX_BYTES: usize = 96 * 1024 * 1024;

/// Whether a survey for Auro-3D can stop: a carrier was found, or the
/// verdict is in that there is none and two seconds went by (a plain track
/// is called plain only then), or the bound was reached. The rule for DTS
/// and for PCM alike.
pub(super) fn auro_settled(found: bool, decided: bool, seconds: f64, max_seconds: f64) -> bool {
    found || (decided && seconds >= 2.0) || seconds >= max_seconds
}

struct Survey {
    /// Seconds of audio to read at most.
    max_seconds: f64,
    frames: u64,
    samples: u64,
    sample_rate: u32,
    lossless: bool,
    /// A lossy DTS-HD carrier (XXCH and/or a DTS:X extension after the
    /// asset) went through the HD decoder.
    lossy_hd: bool,
    bed_channels: usize,
    presentation: Option<XPresentation>,
    auro: Option<auro::Detection>,
    auro_decided: bool,
    /// The stage that unfolds a carrier in `decode` gives it as long to declare
    /// itself; past that it is played as it is.
    trial: Trial,
}

impl Survey {
    fn new(max_seconds: f64) -> Self {
        Self {
            max_seconds,
            frames: 0,
            samples: 0,
            sample_rate: 0,
            lossless: false,
            lossy_hd: false,
            bed_channels: 0,
            presentation: None,
            auro: None,
            auro_decided: false,
            trial: Trial::new(POLICY),
        }
    }

    /// A DTS:X presentation shows on the first lossless frame and an Auro-3D
    /// carrier declares itself within its first blocks, and a stream is one
    /// or the other; a plain track is called plain once the carrier verdict
    /// is in and two seconds went by without a presentation.
    fn done(&self) -> bool {
        self.presentation.is_some()
            || auro_settled(
                self.auro.is_some(),
                self.auro_decided,
                self.seconds(),
                self.max_seconds,
            )
    }

    fn seconds(&self) -> f64 {
        self.samples as f64 / f64::from(self.sample_rate.max(1))
    }

    /// The same facts as [`Self::print`], for `--json`.
    fn report(&self) -> InfoReport {
        let mut report = InfoReport::new();
        report.codec = Some(self.codec_name());
        report.channels = Some(self.bed_channels as u32);
        report.sample_rate = Some(self.sample_rate);
        report.frames_seen = self.frames;
        report.seconds_seen = self.seconds();
        if let Some(presentation) = self.presentation {
            report.spatial = Some(Spatial {
                label: presentation_label(presentation).to_string(),
                kind: "dtsx",
                objects: Some(presentation.object_feeds().len() as u32),
                fixed: Some(presentation.fixed_feeds().len() as u32),
                experimental: presentation.is_experimental(),
                presentation: Some(format!("{presentation:?}")),
            });
        } else if let Some(detection) = &self.auro {
            report.spatial = Some(Spatial {
                label: detection.original.source_codec_label().to_string(),
                kind: "auro",
                objects: Some(0),
                fixed: None,
                experimental: false,
                presentation: None,
            });
            report.auro = Some(AuroFacts {
                carrier: detection.carrier.name(),
                original: detection.original.name(),
            });
        }
        report
    }

    /// The carrier's name, as ffprobe reports the profile.
    fn codec_name(&self) -> &'static str {
        if self.lossless {
            "DTS-HD MA"
        } else if self.lossy_hd {
            "DTS-HD HRA"
        } else {
            "DTS"
        }
    }

    fn hd_frame(&mut self, frame: &dca::HdFrame, decoder: &HdDecoder) {
        self.frames += 1;
        if frame.lossless {
            self.lossless = true;
        } else {
            self.lossy_hd = true;
        }
        self.sample_rate = frame.sample_rate;
        self.bed_channels = frame.samples.iter().filter(|s| s.is_some()).count();
        let n = frame.bed_sample_count() as u64;
        let presentation = XPresentation::detect(frame);
        if presentation.is_some() {
            self.presentation = presentation;
        }
        if !self.auro_decided {
            let shape = Shape {
                width: frame.samples.len(),
                samples: frame.bed_sample_count(),
                wider_than_bed: presentation.is_some(),
            };
            let verdict = self.trial.frame(shape, |channels| {
                for (speaker, samples) in decoder.lossless_samples() {
                    channels.push(speaker, samples);
                }
            });
            if let Verdict::Carrier(detection) = verdict {
                self.auro = Some(detection);
            }
            self.auro_decided = verdict != Verdict::Open;
        }
        self.samples += n;
    }

    fn core_frame(&mut self, push: &dca::PcmPushResult) {
        self.frames += 1;
        self.auro_decided = true;
        if self.sample_rate == 0 {
            self.sample_rate = push.pcm.sample_rate;
        }
        if self.bed_channels == 0 {
            self.bed_channels =
                push.pcm.fullband_channels.len() + usize::from(push.pcm.lfe_channel.is_some());
        }
        self.samples += push
            .pcm
            .fullband_channels
            .first()
            .map_or(0, |channel| channel.len() as u64);
    }

    fn print(&self) {
        println!("Codec        : {}", self.codec_name());
        println!("Channels     : {}", self.bed_channels);
        println!("Sample rate  : {} Hz", self.sample_rate);
        let spatial = if let Some(presentation) = self.presentation {
            let objects = presentation.object_feeds().len();
            let fixed = presentation.fixed_feeds().len();
            format!(
                "{} ({presentation:?}: {objects} object{}, {fixed} fixed height{})",
                presentation_label(presentation),
                if objects == 1 { "" } else { "s" },
                if fixed == 1 { "" } else { "s" }
            )
        } else if let Some(detection) = &self.auro {
            format!(
                "{} ({} carried in {})",
                detection.original.source_codec_label(),
                detection.original.name().unwrap_or("?"),
                detection.carrier.name().unwrap_or("?")
            )
        } else {
            "none".to_string()
        };
        println!("Spatial      : {spatial}");
        println!(
            "Frames seen  : {} ({:.1} s)",
            self.frames,
            self.samples as f64 / f64::from(self.sample_rate.max(1))
        );
    }
}

pub fn cmd_info_dts(mut reader: InputReader, args: &InfoArgs) -> Result<()> {
    log::info!("Analyzing DTS stream: {}", args.input.display());
    let mut buffer = Vec::new();
    let mut core = PcmDecoder::new();
    let mut hd = HdDecoder::new();
    let mut survey = Survey::new(args.max_seconds.unwrap_or(DEFAULT_MAX_SECONDS));
    let mut total = 0usize;
    let mut chunk = vec![0u8; 256 * 1024];
    loop {
        drain(&mut buffer, &mut core, &mut hd, &mut survey);
        if survey.done() || total >= MAX_BYTES {
            break;
        }
        let read = reader.read_chunk(&mut chunk)?;
        if read == 0 {
            break;
        }
        total += read;
        buffer.extend_from_slice(&chunk[..read]);
    }
    if survey.frames == 0 {
        if args.json {
            return InfoReport::not_found("no DTS frame found in the input").print();
        }
        println!("No DTS frame found in the input.");
        return Ok(());
    }
    if args.json {
        return survey.report().print();
    }
    survey.print();
    Ok(())
}

/// Decode every complete frame in `buffer`, then drop the consumed bytes.
/// The survey reads no end of stream: a frame the buffer does not complete
/// waits ([`Ending::Open`]).
fn drain(buffer: &mut Vec<u8>, core: &mut PcmDecoder, hd: &mut HdDecoder, survey: &mut Survey) {
    let (consumed, _) = split(
        buffer,
        Ending::Open,
        core_header,
        exss_substream_size,
        |event| {
            let Event::Frame {
                core: core_frame,
                exss,
            } = event
            else {
                return ControlFlow::Continue(());
            };
            let exss = exss.filter(|exss| exss_kind(exss) != ExssKind::Core);
            let decoded_hd = match exss.map(|exss| hd.decode(core_frame, exss)) {
                Some(Ok(frame)) => {
                    survey.hd_frame(&frame, hd);
                    true
                }
                Some(Err(HdError::Pending)) => true,
                Some(Err(_)) | None => false,
            };
            if !decoded_hd {
                if let Ok(push) = core.push_access_unit(core_frame) {
                    survey.core_frame(&push);
                }
            }
            if survey.done() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    );
    buffer.drain(..consumed);
}
