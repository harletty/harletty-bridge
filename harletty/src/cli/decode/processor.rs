// SPDX-License-Identifier: Apache-2.0
use super::payloads::{CarriedUnit, dialogue_level_of, gains_of, payloads_of};
use anyhow::Result;
use decode_session::truehd::{LayoutTracker, StreamLayout};
use indicatif::ProgressBar;
use std::sync::mpsc;
use truehd::process::MAX_PRESENTATIONS;
use truehd::process::decode::{DecodedAccessUnit, Decoder};
use truehd::process::extract::{Extractor, Frame};
use truehd::process::parse::Parser;
use truehd::structs::access_unit::AccessUnit;
use truehd::structs::channel::ChannelLabel;
use truehd::utils::errors::ExtractError;

/// How the TrueHD parser and decoder are set up.
#[derive(Clone, Copy)]
pub struct TruehdSetup {
    presentation: usize,
    /// Hand on the object-metadata payloads as well.
    pub export_payloads: bool,
    /// And the gains of the dynamic range control.
    pub export_gains: bool,
    strict: bool,
}

impl TruehdSetup {
    pub fn new(presentation: u8, strict: bool) -> Self {
        Self {
            presentation: presentation.into(),
            export_payloads: false,
            export_gains: false,
            strict,
        }
    }

    pub fn parser_and_decoder(&self) -> (Parser, Decoder) {
        let fail_level = if self.strict {
            log::Level::Warn
        } else {
            log::Level::Error
        };
        // Only the substreams the presentation is made of are parsed: a 7.1
        // presentation often stands on its own substreams, next to those of a
        // stereo one it has no use for. Strict mode parses those of every
        // presentation below it as well, which is what checks them.
        let mut required = [false; MAX_PRESENTATIONS];
        // A gain may be stated in any of them.
        required[..=self.presentation].fill(self.strict || self.export_gains);
        required[self.presentation] = true;

        let mut parser = Parser::default();
        parser.set_fail_level(fail_level);
        parser.set_tolerant_residuals(!self.strict);
        parser.set_required_presentations(&required);
        let mut decoder = Decoder::default();
        decoder.set_fail_level(fail_level);
        decoder.set_tolerant_residuals(!self.strict);
        (parser, decoder)
    }
}

/// Frames the input, counting its access units.
pub struct FrameReader {
    extractor: Extractor,
    /// Access units framed so far.
    pub count: u64,
    pb: Option<ProgressBar>,
}

impl FrameReader {
    pub fn new(pb: Option<ProgressBar>) -> Self {
        Self {
            extractor: Extractor::default(),
            count: 0,
            pb,
        }
    }

    /// Hands `each` the access units that `bytes` complete, numbered from 1,
    /// until it returns `false`, which this then returns too.
    pub fn push(&mut self, bytes: &[u8], mut each: impl FnMut(u64, &Frame) -> bool) -> bool {
        self.extractor.push_bytes(bytes);
        loop {
            match self.extractor.next() {
                Some(Ok(frame)) => {
                    self.count += 1;
                    if let Some(pb) = &self.pb {
                        pb.set_position(self.count);
                    }
                    if !each(self.count, &frame) {
                        return false;
                    }
                }
                Some(Err(ExtractError::InsufficientData)) | None => return true,
                Some(Err(e)) => {
                    log::error!("Extract error after frame {}: {e}", self.count);
                    if let Some(pb) = &self.pb {
                        pb.set_message("processing (some extraction errors)");
                    }
                }
            }
        }
    }
}

/// What became of one access unit.
pub enum Outcome {
    /// Decoded, with the layout its major sync states, if it has one.
    Decoded {
        layout: Option<StreamLayout>,
    },
    /// Either failure invalidates the predictor until a major sync.
    ParseFailed(anyhow::Error),
    DecodeFailed(anyhow::Error),
    /// Skipped while waiting for that major sync.
    Skipped,
}

/// Decodes one access unit after the other. It knows nothing of what came
/// before the first one, so that a stream can be cut into runs: what depends on
/// that is left to a [`Timeline`].
pub struct UnitDecoder {
    pub(super) parser: Parser,
    pub(super) decoder: Decoder,
    setup: TruehdSetup,
    pub(super) recovering_until_major_sync: bool,
}

impl UnitDecoder {
    pub fn new(setup: TruehdSetup) -> Self {
        let (parser, decoder) = setup.parser_and_decoder();
        Self {
            parser,
            decoder,
            setup,
            recovering_until_major_sync: false,
        }
    }

    /// Whether nonstandard prediction data was accepted, since the beginning.
    pub fn used_tolerance(&self) -> bool {
        self.parser.used_tolerant_residuals()
    }

    /// Decodes `frame` into `unit`. What `unit` held is written over or
    /// ignored; where the access unit does not decode, it is not to be read.
    ///
    /// `access_unit` is where every frame is parsed: a new one for each allocates
    /// the blocks of its substreams and the sample rows of each block, to free
    /// them once the frame is decoded.
    pub fn step(
        &mut self,
        number: u64,
        frame: &Frame,
        access_unit: &mut AccessUnit,
        unit: &mut CarriedUnit,
    ) -> Outcome {
        if self.recovering_until_major_sync {
            if !frame.is_major_sync() {
                return Outcome::Skipped;
            }
            log::info!("Major sync found at frame {number}; resuming after recovery");
            self.recovering_until_major_sync = false;
        }

        if let Err(e) = self.parser.parse_into(frame, access_unit) {
            log::error!("Parse error at frame {number}: {e}");
            self.recover();
            return Outcome::ParseFailed(e);
        }
        if let Err(e) = self.decoder.decode_presentation_into(
            access_unit,
            self.setup.presentation,
            &mut unit.decoded,
        ) {
            log::error!("Decode error at frame {number}: {e}");
            self.recover();
            return Outcome::DecodeFailed(e);
        }
        unit.gap = false;
        (unit.payloads, unit.dialogue_level) = if self.setup.export_payloads {
            (payloads_of(access_unit), dialogue_level_of(access_unit))
        } else {
            (Vec::new(), None)
        };
        unit.gains = if self.setup.export_gains {
            gains_of(
                &self.parser,
                access_unit,
                self.setup.presentation,
                unit.decoded.sample_length,
            )
        } else {
            Vec::new()
        };
        let major_sync = access_unit.major_sync_info.as_ref();
        Outcome::Decoded {
            layout: major_sync.map(|sync| StreamLayout {
                substreams: sync.substreams,
                substream_info: sync.substream_info,
                extended_substream_info: sync.extended_substream_info,
            }),
        }
    }

    fn recover(&mut self) {
        self.parser.reset_for_next_major_sync();
        self.decoder.reset_for_next_major_sync();
        self.recovering_until_major_sync = true;
    }
}

/// Shape of the last access unit that came through cleanly.
///
/// Used to size the silence that stands in for one we could not decode: a
/// skipped access unit is a hole in the timeline, and nothing in a frame we
/// failed to parse tells us how long it was meant to be. TrueHD access units
/// run at a fixed 1/1200 s for a given sampling rate, so the previous one is
/// an exact answer in practice rather than an approximation.
#[derive(Default)]
struct AccessUnitShape {
    sampling_frequency: u32,
    sample_length: usize,
    channel_count: usize,
    channel_labels: Vec<ChannelLabel>,
}

impl AccessUnitShape {
    fn note(&mut self, decoded: &DecodedAccessUnit) {
        self.sampling_frequency = decoded.sampling_frequency;
        self.sample_length = decoded.sample_length;
        self.channel_count = decoded.channel_count;
        self.channel_labels.clone_from(&decoded.channel_labels);
    }

    fn to_silence(&self) -> DecodedAccessUnit {
        DecodedAccessUnit {
            sampling_frequency: self.sampling_frequency,
            sample_length: self.sample_length,
            channel_count: self.channel_count,
            pcm_data: vec![[0; 16]; self.sample_length],
            channel_labels: self.channel_labels.clone(),
            // No object metadata for a span we never decoded: the last
            // positions stay in force, which is what a renderer does anyway
            // between events.
            oamd: Vec::new(),
            is_duplicate: false,
            gap_before: 0,
            substream_info_changed: false,
        }
    }
}

/// What depends on every access unit before: the layout changes, the silence
/// standing in for what did not decode, and the totals.
#[derive(Default)]
pub struct Timeline {
    layout: LayoutTracker,
    /// Shape of the last cleanly decoded access unit, or `None` before the
    /// first one.
    last_shape: Option<AccessUnitShape>,
    pub total_samples: u64,
    /// Access units replaced with silence, and the samples that cost.
    pub gap_access_units: u64,
    pub gap_samples: u64,
}

impl Timeline {
    /// Completes the access unit after the last one, or puts silence in its
    /// place where it did not decode.
    ///
    /// Dropping it instead shortens the output by its duration, which is how a
    /// handful of corrupt frames turns into audio that drifts against the picture
    /// for the rest of the programme — the loss is permanent and accumulates at
    /// every stitch point. Returns `false` where nothing goes out all the same:
    /// before the first one that decodes there is no timeline to hold open and
    /// no channel layout to write.
    pub fn settle(&mut self, outcome: &Outcome, unit: &mut CarriedUnit) -> bool {
        if let Outcome::Decoded { layout } = outcome {
            if let Some(read) = *layout {
                if let Some(last) = self.layout.replaced_by(read) {
                    log::info!("layout changed: {last:02X?} -> {read:02X?}");
                    unit.decoded.substream_info_changed = true;
                }
                self.layout.decoded(read);
            }
            self.last_shape.get_or_insert_default().note(&unit.decoded);
        } else {
            let Some(shape) = &self.last_shape else {
                return false;
            };
            *unit = CarriedUnit::silence(shape.to_silence());
            self.gap_access_units += 1;
            self.gap_samples += unit.decoded.sample_length as u64;
        }
        self.total_samples += unit.decoded.sample_length as u64;
        true
    }

    pub fn sample_rate(&self) -> Option<u32> {
        self.last_shape
            .as_ref()
            .map(|shape| shape.sampling_frequency)
    }
}

pub(super) fn warn_tolerant_residuals() {
    log::warn!("Accepting nonstandard TrueHD prediction data with reconstruction checks enabled");
}

/// Decodes a stream on one thread and sends it to the writer.
pub struct SerialDecoder {
    pub(super) decoder: UnitDecoder,
    access_unit: AccessUnit,
    pub timeline: Timeline,
    warned_tolerance: bool,
    tx: mpsc::SyncSender<Result<CarriedUnit>>,
    /// Access units the writer has finished with, to decode the next ones into.
    /// An access unit is 10 KiB whatever it holds, so one built and moved through
    /// the channel for every 1/1200 s of audio costs more than its samples do.
    spare: mpsc::Receiver<Box<DecodedAccessUnit>>,
}

impl SerialDecoder {
    pub fn new(
        setup: TruehdSetup,
        tx: mpsc::SyncSender<Result<CarriedUnit>>,
        spare: mpsc::Receiver<Box<DecodedAccessUnit>>,
    ) -> Self {
        Self {
            decoder: UnitDecoder::new(setup),
            access_unit: AccessUnit::default(),
            timeline: Timeline::default(),
            warned_tolerance: false,
            tx,
            spare,
        }
    }

    /// Returns `false` once there is no point in going on: the writer is gone,
    /// or a strict decode has met an error.
    pub fn frame(&mut self, number: u64, frame: &Frame) -> bool {
        let mut unit = CarriedUnit {
            decoded: self.spare.try_recv().unwrap_or_default(),
            ..CarriedUnit::default()
        };
        let outcome = self
            .decoder
            .step(number, frame, &mut self.access_unit, &mut unit);
        if !self.warned_tolerance && self.decoder.used_tolerance() {
            warn_tolerant_residuals();
            self.warned_tolerance = true;
        }
        match outcome {
            Outcome::ParseFailed(e) | Outcome::DecodeFailed(e) if self.decoder.setup.strict => {
                let _ = self.tx.send(Err(e));
                false
            }
            outcome => !self.timeline.settle(&outcome, &mut unit) || self.tx.send(Ok(unit)).is_ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use truehd::process::EXAMPLE_DATA;

    struct Run {
        access_units: Vec<DecodedAccessUnit>,
        total_samples: u64,
        gap_access_units: u64,
        gap_samples: u64,
    }

    /// `EXAMPLE_DATA` is one major sync plus one continuation access unit, 40
    /// samples each. Repeating it gives a stream with the sync cadence a
    /// recovery needs in order to resume.
    fn stream(copies: usize) -> Vec<u8> {
        EXAMPLE_DATA.repeat(copies)
    }

    fn run(bytes: &[u8]) -> Run {
        run_in_chunks(bytes, bytes.len().max(1))
    }

    fn run_in_chunks(bytes: &[u8], chunk_len: usize) -> Run {
        run_with_spares(bytes, chunk_len, Vec::new())
    }

    /// Pushes `bytes` to the extractor `chunk_len` bytes at a time and drains it
    /// after every push, the way the file and pipe readers do.
    /// `spares` are what the writer would have handed back: the access units
    /// decoded first are decoded into them.
    fn run_with_spares(bytes: &[u8], chunk_len: usize, spares: Vec<Box<DecodedAccessUnit>>) -> Run {
        // Read only once everything is decoded: room for all of it.
        let (tx, rx) = mpsc::sync_channel(1 << 12);
        let (spare_tx, spare) = mpsc::channel();
        for unit in spares {
            spare_tx.send(unit).unwrap();
        }
        let mut reader = FrameReader::new(None);
        let mut decoder = SerialDecoder::new(TruehdSetup::new(3, false), tx, spare);
        for chunk in bytes.chunks(chunk_len) {
            assert!(reader.push(chunk, |number, frame| decoder.frame(number, frame)));
        }
        let timeline = std::mem::take(&mut decoder.timeline);
        drop(decoder);

        Run {
            access_units: rx
                .into_iter()
                .map(|r| *r.expect("no error sent").decoded)
                .collect(),
            total_samples: timeline.total_samples,
            gap_access_units: timeline.gap_access_units,
            gap_samples: timeline.gap_samples,
        }
    }

    /// An access unit decoded into one the writer handed back reads as one
    /// decoded into a new one, whatever the old one held: the samples, labels and
    /// metadata of another access unit, of another stream.
    #[test]
    fn a_reused_access_unit_keeps_nothing_of_its_last_use() {
        let fresh = run(&stream(4));
        let stale = || {
            Box::new(DecodedAccessUnit {
                sampling_frequency: 192_000,
                sample_length: 160,
                channel_count: 16,
                pcm_data: vec![[0x5a5a5a; 16]; 160],
                channel_labels: vec![ChannelLabel::LFE; 16],
                oamd: fresh
                    .access_units
                    .iter()
                    .flat_map(|unit| unit.oamd.clone())
                    .collect(),
                is_duplicate: true,
                gap_before: 40,
                substream_info_changed: true,
            })
        };
        let reused = run_with_spares(&stream(4), usize::MAX, (0..8).map(|_| stale()).collect());

        assert_eq!(reused.access_units.len(), fresh.access_units.len());
        for (reused, fresh) in reused.access_units.iter().zip(&fresh.access_units) {
            assert_eq!(reused.sampling_frequency, fresh.sampling_frequency);
            assert_eq!(reused.sample_length, fresh.sample_length);
            assert_eq!(reused.channel_count, fresh.channel_count);
            assert_eq!(
                reused.pcm_data[..reused.sample_length],
                fresh.pcm_data[..fresh.sample_length]
            );
            assert_eq!(reused.channel_labels, fresh.channel_labels);
            assert_eq!(format!("{:?}", reused.oamd), format!("{:?}", fresh.oamd));
            assert_eq!(reused.is_duplicate, fresh.is_duplicate);
            assert_eq!(reused.gap_before, fresh.gap_before);
            assert_eq!(reused.substream_info_changed, fresh.substream_info_changed);
        }
    }

    #[test]
    fn clean_stream_fills_no_gaps() {
        let run = run(&stream(4));

        assert_eq!(run.access_units.len(), 8);
        assert_eq!(run.total_samples, 320);
        assert_eq!(run.gap_access_units, 0, "nothing to recover from");
    }

    /// A pipe hands `decode -` whatever it has, which can be a few bytes at a
    /// time, and the extractor must lock on all the same. With truehd 0.7.1 it
    /// never did: a failed resync scan kept only four trailing bytes, so a sync
    /// word arriving in pieces of 23 bytes or fewer settled below the index the
    /// scan starts at and was never found again — a valid stream pushed a byte
    /// at a time extracted nothing at all. Fixed in truehd 0.7.2
    /// (truehdd/truehdd#33); this pins the fix for the CLI and the realtime
    /// bridge alike, which drain the same extractor.
    #[test]
    fn a_stream_pushed_a_byte_at_a_time_extracts_every_access_unit() {
        let whole = run(&stream(4));
        let trickled = run_in_chunks(&stream(4), 1);

        assert_eq!(
            trickled.access_units.len(),
            whole.access_units.len(),
            "the extractor lost access units it was fed piecemeal"
        );
        assert_eq!(trickled.total_samples, whole.total_samples);
        assert_eq!(trickled.gap_access_units, 0, "nothing to recover from");
    }

    /// An access unit we cannot decode has to leave silence behind, not
    /// nothing. Dropping it shortens the output by its duration, so the rest of
    /// the programme slides earlier against the picture — and the error is
    /// permanent, accumulating at every corrupt stitch point. This is the drift
    /// reported upstream as truehdd/truehdd#19 and #25.
    #[test]
    fn undecodable_access_unit_becomes_silence_of_the_same_length() {
        let clean = run(&stream(4));

        // Scramble the payload of the second copy's continuation access unit,
        // past the length field so framing still holds.
        let mut damaged = stream(4);
        let frame_len = EXAMPLE_DATA.len() / 2;
        for byte in damaged
            .iter_mut()
            .skip(EXAMPLE_DATA.len() + frame_len + 12)
            .take(16)
        {
            *byte ^= 0xFF;
        }

        let run = run(&damaged);

        // Checked before the "did it actually break" guard below, so that
        // removing the gap fill fails here with the sample count rather than
        // on a counter the fill itself maintains.
        assert_eq!(
            run.total_samples,
            clean.total_samples,
            "recovery lost {} samples against the intact stream",
            clean.total_samples as i64 - run.total_samples as i64
        );
        assert_eq!(
            run.access_units.len(),
            clean.access_units.len(),
            "an access unit went missing from the timeline"
        );
        assert!(
            run.gap_access_units > 0,
            "the corruption no longer trips a parse failure, so this test is \
             not exercising recovery any more"
        );
        assert_eq!(run.gap_samples, 40 * run.gap_access_units);

        // The stand-in has to look like its neighbours, or the writer sees a
        // format change mid-file.
        let silent: Vec<_> = run
            .access_units
            .iter()
            .filter(|au| {
                au.pcm_data
                    .iter()
                    .take(au.sample_length)
                    .all(|s| s == &[0; 16])
            })
            .collect();
        assert_eq!(silent.len() as u64, run.gap_access_units);
        for au in silent {
            assert_eq!(au.sample_length, 40);
            assert_eq!(au.channel_count, clean.access_units[0].channel_count);
            assert_eq!(
                au.sampling_frequency,
                clean.access_units[0].sampling_frequency
            );
            assert!(!au.is_duplicate, "silence must not be discarded downstream");
        }
    }
}
