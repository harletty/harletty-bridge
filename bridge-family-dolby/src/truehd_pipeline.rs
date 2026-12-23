// SPDX-License-Identifier: Apache-2.0
use abi_stable::std_types::RVec;
use bridge_api::{RChannelLabel, RDecodedFrame, RMetadataFrame, RPushResult};
#[cfg(feature = "bridge-perf")]
use std::time::Instant;
use truehd::process::{
    MAX_PRESENTATIONS,
    decode::{DecodedAccessUnit, Decoder},
    extract::{Extractor, Frame},
    parse::Parser,
};
use truehd::structs::access_unit::AccessUnit;
use truehd::structs::oamd::ObjectAudioMetadataPayload;
use truehd::structs::sync::MajorSyncInfo;
use truehd::utils::bitstream_io::BsIoSliceReader;

use crate::dolby::{DolbyPipeline, DrcMode};
use crate::labels::{channel_label_to_r, oamd_speaker_to_label};
use crate::logging::{bridge_diag_log, bridge_log, drc_diag_log_enabled, panic_message};
use crate::metadata::{HeldMetadata, OamdWarnings, build_metadata_frame_from_oamd};
use crate::perf::PerfStats;
use crate::shared::{AfterPush, SharedState};

/// Applies everything a fresh [`Parser`] needs to match this bridge's contract.
///
/// The bridge replaces its parser wholesale in three places — construction, pipeline
/// reset, and parse recovery — and each one used to re-apply the settings itself. A
/// setting applied in two of the three is a setting that silently reverts at the third,
/// so they all come from here.
pub(crate) fn configure_parser(
    parser: &mut Parser,
    fail_level: log::Level,
    presentation: u8,
    drc_mode: DrcMode,
) {
    parser.set_fail_level(fail_level);
    parser.set_tolerant_residuals(fail_level == log::Level::Error);

    // The byte-domain FIFO depth model answers whether a stream is legal to author on a
    // disc. A playback decode never asks that: the samples are the same either way, and
    // the model otherwise accounts every access unit for an answer nothing reads.
    parser.set_check_fifo(false);

    parser.set_required_presentations(&required_presentations(presentation, drc_mode));
}

/// The presentations the parser is asked for, which decide the substreams it
/// reads.
///
/// The one that is decoded, and the parser works out which substreams that
/// takes: a 7.1 presentation often stands on its own substreams, next to those
/// of a stereo one that nothing here listens to.
///
/// Heavy DRC takes every presentation below it as well. Its gain is looked for
/// from the decoded presentation down, and is stated in a substream's restart
/// header, which is only read with the substream. The standard gain is stated
/// in the directory of the access unit, which is read whole whatever is asked
/// for.
pub(crate) fn required_presentations(
    presentation: u8,
    drc_mode: DrcMode,
) -> [bool; MAX_PRESENTATIONS] {
    let mut required = [false; MAX_PRESENTATIONS];

    // The DRC log prints the heavy gain of every substream.
    if drc_mode == DrcMode::Heavy || drc_diag_log_enabled() {
        required[..=presentation as usize].fill(true);
    } else {
        required[presentation as usize] = true;
    }

    required
}

/// How many branch points the parser may hold before the list is dropped.
///
/// The parser records every point the stream's timing restarts at and never forgets
/// one. A pass over a file reads the list at the end, where its size is bounded by the
/// file; playback has no end to read it at, and a stream that restarts its timing on
/// every access unit — a damaged one does — would grow it for as long as it plays.
/// Nothing here reads the list, so it is emptied once it is past any plausible use.
const MAX_RETAINED_BRANCHES: usize = 64;

/// What a major sync states of the layout. The presentations, the substreams they
/// take and their channels follow from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StreamLayout {
    pub(crate) substreams: usize,
    pub(crate) substream_info: u8,
    pub(crate) extended_substream_info: u8,
}

impl StreamLayout {
    fn stated_by(major_sync: &MajorSyncInfo) -> Self {
        Self {
            substreams: major_sync.substreams,
            substream_info: major_sync.substream_info,
            extended_substream_info: major_sync.extended_substream_info,
        }
    }

    /// The layout `frame` states, if it has a major sync whose CRC is right. For an
    /// access unit that does not parse, of which the parser keeps nothing.
    fn of_unparsed(frame: &Frame) -> Option<Self> {
        if !frame.is_major_sync() {
            return None;
        }
        // Behind the access unit's length and input timing.
        let mut reader = BsIoSliceReader::from_slice(frame.as_ref().get(4..)?);
        let major_sync = MajorSyncInfo::read(&mut Box::default(), &mut reader).ok()?;
        Some(Self::stated_by(&major_sync))
    }
}

/// Shape of the last frame sent to the host. A failed decode may already
/// have overwritten the reusable decoded unit.
#[derive(Default)]
pub(crate) struct LastShape {
    rate: u32,
    samples: u32,
    channels: u32,
    labels: RVec<RChannelLabel>,
    gain: f32,
    dialogue: Option<i8>,
}

impl LastShape {
    fn remember(&mut self, frame: &RDecodedFrame) {
        self.rate = frame.sampling_frequency;
        self.samples = frame.sample_count;
        self.channels = frame.channel_count;
        if self.labels != frame.channel_labels {
            self.labels = frame.channel_labels.clone();
        }
        self.gain = frame.drc_gain;
        self.dialogue = frame.dialogue_level.into();
    }
}

struct DrainContext<'a> {
    warned_tolerance: &'a mut bool,
    last_shape: &'a mut LastShape,
    extractor: &'a mut Extractor,
    parser: &'a mut Parser,
    decoder: &'a mut Decoder,
    frame_count: &'a mut u64,
    strict: bool,
    presentation: u8,
    /// See [`DolbyPipeline::truehd_layout`].
    layout: &'a mut Option<StreamLayout>,
    current_dialogue_level: &'a mut Option<i8>,
    recovering_until_major_sync: &'a mut bool,
    drc_mode: DrcMode,
    /// See [`DolbyPipeline::truehd_presentations_stale`].
    presentations_stale: &'a mut bool,
    total_samples: &'a mut u64,
    declared_object_channels: &'a mut Option<RVec<bridge_api::RObjectChannel>>,
    spatial_labels: &'a mut Option<RVec<RChannelLabel>>,
    oamd_warnings: &'a mut OamdWarnings,
    /// See [`DolbyPipeline::truehd_held`].
    held: &'a mut HeldMetadata,
    /// See [`DolbyPipeline::truehd_carried_new_segment`].
    carried_new_segment: &'a mut bool,
    /// See [`DolbyPipeline::truehd_concealer`].
    concealer: &'a mut conceal::Concealer,
    perf: &'a mut PerfStats,
}

impl DrainContext<'_> {
    /// Hold one access unit's time, even at EOF. As in the CLI there is
    /// no layout or clock to preserve until the first good frame.
    fn emit_gap(&mut self, frames: &mut Vec<RDecodedFrame>) {
        let shape = &*self.last_shape;
        if shape.samples == 0 {
            return;
        }
        let start = *self.total_samples;
        *self.total_samples += u64::from(shape.samples);
        frames.push(RDecodedFrame {
            sampling_frequency: shape.rate,
            sample_count: shape.samples,
            channel_count: shape.channels,
            pcm: vec![0; shape.samples as usize * shape.channels as usize].into(),
            channel_labels: shape.labels.clone(),
            metadata: self.held.take_due(start, *self.total_samples),
            drc_gain: shape.gain,
            drc_ramp_duration: 0,
            dialogue_level: shape.dialogue.into(),
            is_new_segment: std::mem::take(self.carried_new_segment),
        });
    }

    /// Another stream takes over with an access unit that fails: the gap held in
    /// its place is that stream's time, and what the outgoing one states for it, or
    /// for later, is dropped as where the access unit decodes.
    fn end_outgoing_updates(&mut self) {
        self.held.drop_updates_from(*self.total_samples);
    }

    fn reset_recovery_state(&mut self) {
        let fail_level = if self.strict {
            log::Level::Warn
        } else {
            log::Level::Error
        };

        *self.parser = Parser::default();
        *self.decoder = Decoder::default();
        self.decoder.set_fail_level(fail_level);
        self.decoder
            .set_tolerant_residuals(fail_level == log::Level::Error);
        configure_parser(self.parser, fail_level, self.presentation, self.drc_mode);
        *self.presentations_stale = false;

        *self.current_dialogue_level = None;
        *self.declared_object_channels = None;
        *self.spatial_labels = None;
        // What is held stays: the gap that follows plays the time it is for. So does
        // the layout, for the major sync the stream resumes on to be compared with.
        self.concealer.reset();
        *self.recovering_until_major_sync = true;
    }
}

// ---------------------------------------------------------------------------
// TrueHD drain_frames.
// ---------------------------------------------------------------------------

/// `access_unit` is where each frame is parsed and `decoded` where it is
/// decoded: what they held is written over, and nothing of it is read past the
/// frame's own blocks and samples.
fn drain_frames(
    ctx: &mut DrainContext<'_>,
    access_unit: &mut AccessUnit,
    decoded: &mut DecodedAccessUnit,
) -> (Vec<RDecodedFrame>, Option<String>) {
    let mut frames = Vec::new();

    loop {
        #[cfg(feature = "bridge-perf")]
        let extract_started = Instant::now();
        let next_frame = ctx.extractor.next();
        #[cfg(feature = "bridge-perf")]
        ctx.perf.record_extract(extract_started.elapsed());

        match next_frame {
            Some(Ok(raw_frame)) => {
                *ctx.frame_count += 1;

                if *ctx.recovering_until_major_sync {
                    if !raw_frame.is_major_sync() {
                        ctx.emit_gap(&mut frames);
                        continue;
                    }

                    bridge_log!(
                        log::Level::Info,
                        "Major sync found at frame {}; resuming after recovery",
                        ctx.frame_count
                    );
                    *ctx.recovering_until_major_sync = false;
                }

                // A substream the parser takes up in mid-stream is read without the
                // restart header it started from. A major sync brings one for
                // every substream.
                if *ctx.presentations_stale && raw_frame.is_major_sync() {
                    ctx.parser
                        .set_required_presentations(&required_presentations(
                            ctx.presentation,
                            ctx.drc_mode,
                        ));
                    *ctx.presentations_stale = false;
                }

                #[cfg(feature = "bridge-perf")]
                let parse_started = Instant::now();
                let known_branches = ctx.parser.branches().len();
                let parsed = ctx.parser.parse_into(&raw_frame, access_unit);
                // A branch is found before the rest of the access unit is read, which
                // can still fail.
                let after_branch = ctx.parser.branches()[known_branches..]
                    .iter()
                    .any(|branch| branch.is_valid());
                if !*ctx.warned_tolerance && ctx.parser.used_tolerant_residuals() {
                    *ctx.warned_tolerance = true;
                    bridge_diag_log(
                        log::Level::Warn,
                        "Accepting nonstandard TrueHD prediction data with reconstruction checks enabled",
                    );
                }
                if let Err(e) = parsed {
                    let msg = format!("Parse error at frame {}: {e}", ctx.frame_count);
                    bridge_diag_log(log::Level::Error, &msg);
                    if ctx.strict {
                        return (frames, Some(msg));
                    }
                    let last = *ctx.layout;
                    let other_layout = || {
                        StreamLayout::of_unparsed(&raw_frame)
                            .is_some_and(|read| last.is_some_and(|last| last != read))
                    };
                    if after_branch || other_layout() {
                        ctx.end_outgoing_updates();
                    }
                    ctx.reset_recovery_state();
                    ctx.emit_gap(&mut frames);
                    continue;
                }
                #[cfg(feature = "bridge-perf")]
                {
                    ctx.perf.record_parse(parse_started.elapsed());
                    ctx.perf
                        .record_parse_substats(ctx.parser.last_parse_stats());
                }

                // Reading the length is a slice length; the list is only ever taken
                // once it has actually grown, which a stream with no splice in it
                // never does.
                if ctx.parser.branches().len() > MAX_RETAINED_BRANCHES {
                    let dropped = ctx.parser.take_branches().len();
                    bridge_log!(
                        log::Level::Debug,
                        "dropped {dropped} recorded branch points at frame {}",
                        ctx.frame_count
                    );
                }

                // Track layout changes and extract dialogue level.
                let mut layout = *ctx.layout;
                let mut layout_changed = false;
                if let Some(major_sync) = &access_unit.major_sync_info {
                    let read = StreamLayout::stated_by(major_sync);
                    if let Some(last) = layout
                        && last != read
                    {
                        bridge_log!(log::Level::Info, "layout changed: {last:02X?} -> {read:02X?}");
                        layout_changed = true;
                    }
                    layout = Some(read);

                    // Extract dialogue level. The other syntax puts an entirely
                    // different structure in those bits, so a stream carrying one
                    // states no dialogue level rather than one read from fields that
                    // mean nothing of the sort.
                    if let Some(cm) = major_sync.channel_meaning.fba() {
                        let dialogue_level: i8 = match ctx.presentation {
                            0 => -(cm.twoch_dialogue_norm as i8),
                            1 => -(cm.sixch_dialogue_norm as i8),
                            3 => match major_sync.channel_meaning.extra_channel_meaning() {
                                Some(extra) => -(extra.sixteench_dialogue_norm as i8),
                                None => -(cm.eightch_dialogue_norm as i8),
                            },
                            _ => -(cm.eightch_dialogue_norm as i8),
                        };
                        *ctx.current_dialogue_level = Some(dialogue_level);
                        bridge_log!(
                            log::Level::Debug,
                            "Dialogue level: {} dBFS (presentation {})",
                            dialogue_level,
                            ctx.presentation
                        );
                    }
                }

                #[cfg(feature = "bridge-perf")]
                let decode_started = Instant::now();
                match ctx.decoder.decode_presentation_into(
                    access_unit,
                    ctx.presentation as usize,
                    decoded,
                ) {
                    // Not before: a change announced by an access unit that fails is
                    // still to be announced by the next one that decodes.
                    Ok(()) => *ctx.layout = layout,
                    Err(e) => {
                        let msg = format!("Decode error at frame {}: {e}", ctx.frame_count);
                        bridge_diag_log(log::Level::Error, &msg);
                        if ctx.strict {
                            return (frames, Some(msg));
                        }
                        if after_branch || layout_changed {
                            ctx.end_outgoing_updates();
                        }
                        // A failed decode may have changed the predictor state.
                        // Keep the extractor: the next sync can already be queued.
                        ctx.reset_recovery_state();
                        ctx.emit_gap(&mut frames);
                        continue;
                    }
                };
                #[cfg(feature = "bridge-perf")]
                ctx.perf.record_decode(decode_started.elapsed());

                // Extract DRC parameters based on active mode. DRC updates are
                // typically authored on substream 0 (the 2-channel downmix),
                // even for full Atmos presentations, so scan from the active
                // presentation down to 0 and use the first substream that has
                // a DRC update for the selected mode.
                let mut drc_gain = 1.0f32;
                let mut drc_ramp_duration = 0u32;
                let mut drc_source_ss: Option<usize> = None;
                for i in (0..=ctx.presentation as usize).rev() {
                    let Some(ss_state) = ctx.parser.substream_state(i) else {
                        continue;
                    };
                    match ctx.drc_mode {
                        DrcMode::Standard if ss_state.drc_active => {
                            drc_gain = (ss_state.drc_gain_update as f32 * 0.015625).exp2();
                            drc_ramp_duration =
                                ((1 << ss_state.drc_time_update) * decoded.sample_length) as u32;
                            drc_source_ss = Some(i);
                            break;
                        }
                        DrcMode::Heavy if ss_state.heavy_drc_active || ss_state.drc_active => {
                            if ss_state.heavy_drc_active {
                                drc_gain = (ss_state.heavy_drc_gain_update as f32 * 0.03125).exp2();
                                drc_ramp_duration = ((1 << ss_state.heavy_drc_time_update)
                                    * decoded.sample_length)
                                    as u32;
                            } else {
                                drc_gain = (ss_state.drc_gain_update as f32 * 0.015625).exp2();
                                drc_ramp_duration = ((1 << ss_state.drc_time_update)
                                    * decoded.sample_length)
                                    as u32;
                            }
                            drc_source_ss = Some(i);
                            break;
                        }
                        _ => {}
                    }
                }
                if drc_diag_log_enabled() && *ctx.frame_count % 96 == 0 {
                    let probe: Vec<_> = (0..=ctx.presentation as usize)
                        .filter_map(|i| {
                            ctx.parser.substream_state(i).map(|s| {
                                (
                                    i,
                                    s.drc_active,
                                    s.drc_gain_update,
                                    s.heavy_drc_active,
                                    s.heavy_drc_gain_update,
                                )
                            })
                        })
                        .collect();
                    bridge_log!(
                        log::Level::Info,
                        "[harletty][drc] mode={:?} src_ss={:?} gain={:.4} ramp={} state={:?}",
                        ctx.drc_mode,
                        drc_source_ss,
                        drc_gain,
                        drc_ramp_duration,
                        probe
                    );
                }

                place_decoded(
                    ctx,
                    decoded,
                    layout_changed,
                    after_branch,
                    drc_gain,
                    drc_ramp_duration,
                    &mut frames,
                );
            }

            Some(Err(ref e))
                if matches!(e, truehd::utils::errors::ExtractError::InsufficientData) =>
            {
                break;
            }

            Some(Err(extract_error)) => {
                let msg = format!(
                    "Extract error at frame {}: {extract_error}",
                    ctx.frame_count
                );
                bridge_diag_log(log::Level::Error, &msg);
                if ctx.strict {
                    return (frames, Some(msg));
                }
                // The extractor has moved past what it could not frame and
                // goes on from the next major sync: the frames behind it in
                // this packet are still due.
            }

            None => break,
        }
    }

    (frames, None)
}

/// Puts a decoded access unit on the bridge's timeline where the stream dates it.
///
/// At a seamless branch the stream's restart headers can disagree with the
/// access units a remux kept:
///
/// - an access unit dated at the previous one's output time covers time already
///   played: the outgoing stream ran one access unit past the splice, as Blu-ray
///   titles that branch between clips do at many splices. Playing it would repeat
///   those samples and put every frame after it one access unit late. Its samples
///   are dropped and the clock stays where it is; its metadata, the new stream
///   restating its objects, goes out with the next frame, a filled or held gap
///   included, and so does a layout change it announced;
/// - an access unit dated past the end of the previous one follows time a remux
///   dropped. That time goes out in the access unit's layout, interpolated
///   between the samples played and the access unit's own, so the frames after
///   it are not early.
///
/// After an overlap, the access unit played next follows on from the rendering
/// that was dropped: its start is evened out to where the kept one ended.
///
/// An object update dated past the access unit it came with is held until the
/// frame that plays its sample. The updates still held where another stream takes
/// over, at an overlap, at a seamless branch (`after_branch`) or at a new layout,
/// are for time the outgoing stream does not play, and are dropped: applied, they
/// would undo what the incoming stream states. Time missing ahead of a branch is
/// still the outgoing stream's.
fn place_decoded(
    ctx: &mut DrainContext<'_>,
    decoded: &mut DecodedAccessUnit,
    layout_changed: bool,
    after_branch: bool,
    drc_gain: f32,
    drc_ramp_duration: u32,
    frames: &mut Vec<RDecodedFrame>,
) {
    let new_layout = layout_changed || decoded.substream_info_changed;
    if new_layout {
        *ctx.declared_object_channels = None;
        *ctx.spatial_labels = None;
        ctx.held.clear();
    } else if decoded.is_duplicate || after_branch {
        // Time missing ahead of a branch is still the outgoing stream's.
        ctx.held
            .drop_updates_from(*ctx.total_samples + decoded.gap_before as u64);
    }

    let length = decoded.sample_length.min(decoded.pcm_data.len());
    if decoded.is_duplicate {
        ctx.concealer
            .note_overlap(&decoded.pcm_data[..length], decoded.channel_count);
        // It covers the time of the access unit before it, which the clock has
        // just counted. The two can differ in length: a terminator trims either.
        let start = ctx
            .total_samples
            .saturating_sub(u64::from(ctx.last_shape.samples));
        // The next frame starts where the clock stands, be it this stream's next
        // access unit or time it lost, held or filled in: the metadata is made
        // for that frame now, and a held gap takes the layout from here.
        let next = *ctx.total_samples;
        for oamd in &decoded.oamd {
            let evo_base = start + oamd.evo_sample_offset;
            let meta = payload_metadata(ctx, oamd, evo_base, next, decoded.channel_count);
            ctx.held
                .carry(next + u64::from(decoded.sampling_frequency), meta);
        }
        ctx.last_shape.labels = frame_labels(ctx.spatial_labels, decoded);
        ctx.last_shape.rate = decoded.sampling_frequency;
        ctx.last_shape.channels = decoded.channel_count as u32;
        *ctx.carried_new_segment |= new_layout;
        #[cfg(feature = "bridge-perf")]
        ctx.perf.note_duplicate_frame();
        ctx.perf.maybe_report(*ctx.frame_count);
        return;
    }
    decoded.substream_info_changed = std::mem::take(ctx.carried_new_segment) || new_layout;

    let gap = decoded.gap_before;
    let fill = if gap > 0 {
        let mut rows = vec![[0; conceal::MAX_CHANNELS]; gap];
        ctx.concealer.fill(
            &mut rows,
            &decoded.pcm_data[..length],
            decoded.channel_count,
        );
        ctx.concealer.push(&rows, decoded.channel_count);
        rows
    } else {
        Vec::new()
    };
    if ctx.concealer.has_overlap() {
        ctx.concealer
            .smooth(&mut decoded.pcm_data[..length], decoded.channel_count);
    }
    ctx.concealer
        .push(&decoded.pcm_data[..length], decoded.channel_count);

    let base_sample_pos = *ctx.total_samples + gap as u64;
    *ctx.total_samples = base_sample_pos + decoded.sample_length as u64;

    #[cfg(feature = "bridge-perf")]
    let build_started = Instant::now();
    let mut frame = build_thd_frame(ctx, decoded, base_sample_pos, drc_gain, drc_ramp_duration);
    if gap > 0 {
        push_fill(
            frames,
            &mut frame,
            &fill,
            decoded.sample_length,
            base_sample_pos - gap as u64,
            ctx.held,
        );
    }
    // Ahead of the frame's own metadata: they came first.
    let mut due = ctx.held.take_due(base_sample_pos, *ctx.total_samples);
    if !due.is_empty() {
        due.extend(std::mem::take(&mut frame.metadata));
        frame.metadata = due;
    }
    ctx.last_shape.remember(&frame);
    frames.push(frame);
    #[cfg(feature = "bridge-perf")]
    ctx.perf.record_build(build_started.elapsed());
    ctx.perf.maybe_report(*ctx.frame_count);
}

/// `rows`, the samples filling a gap, in the layout of `next`, the frame that
/// follows them, as frames of at most `step` samples. A new layout `next`
/// announces is announced by the first of them, the first frame in it. The first
/// sample is `start`, and what `held` has due goes out with them.
fn push_fill(
    frames: &mut Vec<RDecodedFrame>,
    next: &mut RDecodedFrame,
    rows: &[conceal::Row],
    step: usize,
    mut start: u64,
    held: &mut HeldMetadata,
) {
    let channels = (next.channel_count as usize).min(conceal::MAX_CHANNELS);
    for chunk in rows.chunks(step.max(1)) {
        let mut pcm = Vec::with_capacity(chunk.len() * channels);
        for row in chunk {
            pcm.extend_from_slice(&row[..channels]);
        }
        let end = start + chunk.len() as u64;
        let metadata = held.take_due(start, end);
        start = end;
        frames.push(RDecodedFrame {
            sampling_frequency: next.sampling_frequency,
            sample_count: chunk.len() as u32,
            channel_count: next.channel_count,
            pcm: pcm.into(),
            channel_labels: next.channel_labels.clone(),
            metadata,
            drc_gain: next.drc_gain,
            drc_ramp_duration: 0,
            dialogue_level: next.dialogue_level,
            is_new_segment: std::mem::take(&mut next.is_new_segment),
        });
    }
}

/// [`place_decoded`] on a bridge's state, for tests that hand it access units
/// no stream they can build would decode to.
#[cfg(test)]
pub(crate) fn place_decoded_for_test(
    bridge: &mut DolbyPipeline,
    shared: &mut SharedState,
    decoded: &mut DecodedAccessUnit,
    after_branch: bool,
) -> Vec<RDecodedFrame> {
    let mut ctx = DrainContext {
        extractor: &mut bridge.extractor,
        parser: &mut bridge.parser,
        decoder: &mut bridge.decoder,
        frame_count: &mut bridge.frame_count,
        strict: shared.strict,
        presentation: bridge.presentation,
        layout: &mut bridge.truehd_layout,
        current_dialogue_level: &mut bridge.current_dialogue_level,
        recovering_until_major_sync: &mut bridge.recovering_until_major_sync,
        warned_tolerance: &mut bridge.truehd_warned_tolerance,
        last_shape: &mut bridge.truehd_last_shape,
        drc_mode: bridge.drc_mode,
        presentations_stale: &mut bridge.truehd_presentations_stale,
        total_samples: &mut shared.total_samples,
        declared_object_channels: &mut shared.declared_object_channels,
        spatial_labels: &mut bridge.truehd_spatial_labels,
        oamd_warnings: &mut bridge.truehd_oamd_warnings,
        held: &mut bridge.truehd_held,
        carried_new_segment: &mut bridge.truehd_carried_new_segment,
        concealer: &mut bridge.truehd_concealer,
        perf: &mut bridge.perf,
    };
    let mut frames = Vec::new();
    place_decoded(&mut ctx, decoded, false, after_branch, 1.0, 0, &mut frames);
    frames
}

/// The metadata frame of `oamd`, dated from `evo_base`, for the frame that starts
/// on `frame_start`. The fixed-channel labels of the spatial presentation come
/// with it: bed labels from the OAMD bed assignment, then `Object` for the object
/// channels.
fn payload_metadata(
    ctx: &mut DrainContext<'_>,
    oamd: &ObjectAudioMetadataPayload,
    evo_base: u64,
    frame_start: u64,
    channel_count: usize,
) -> RMetadataFrame {
    let mut labels: RVec<RChannelLabel> = oamd
        .program_assignment
        .bed_assignment
        .first()
        .map(|bed| bed.to_index_vec())
        .unwrap_or_default()
        .iter()
        .map(|&idx| oamd_speaker_to_label(idx))
        .collect();
    while labels.len() < channel_count {
        labels.push(RChannelLabel::Object);
    }
    if ctx.spatial_labels.as_ref() != Some(&labels) {
        *ctx.spatial_labels = Some(labels);
    }
    build_metadata_frame_from_oamd(
        oamd,
        evo_base,
        frame_start,
        ctx.declared_object_channels,
        ctx.oamd_warnings,
        #[cfg(feature = "bridge-perf")]
        ctx.perf,
    )
}

/// The channel labels of `decoded`. In a spatial presentation they come from the
/// OAMD bed assignment, kept across frames without a payload.
fn frame_labels(
    spatial_labels: &Option<RVec<RChannelLabel>>,
    decoded: &DecodedAccessUnit,
) -> RVec<RChannelLabel> {
    match spatial_labels {
        Some(labels) => labels.clone(),
        None => decoded
            .channel_labels
            .iter()
            .map(channel_label_to_r)
            .collect(),
    }
}

/// Build an [`RDecodedFrame`] from a TrueHD decoded access unit.
fn build_thd_frame(
    ctx: &mut DrainContext<'_>,
    decoded: &DecodedAccessUnit,
    base_sample_pos: u64,
    drc_gain: f32,
    drc_ramp_duration: u32,
) -> RDecodedFrame {
    #[cfg(feature = "bridge-perf")]
    let pcm_started = Instant::now();
    // Interleaved PCM, [s0c0, s0c1, …, s(M-1)c(N-1)], is the decoder's rows end to
    // end, each cut to the channels the presentation has: a copy per row, where a
    // push per sample checks the capacity every time.
    let rows = &decoded.pcm_data[..decoded.sample_length];
    let mut pcm = Vec::with_capacity(rows.len() * decoded.channel_count);
    match decoded.channel_count {
        16 => pcm.extend_from_slice(rows.as_flattened()),
        12 => rows.iter().for_each(|row| pcm.extend_from_slice(&row[..12])),
        8 => rows.iter().for_each(|row| pcm.extend_from_slice(&row[..8])),
        width => rows.iter().for_each(|row| pcm.extend_from_slice(&row[..width])),
    }
    let pcm: RVec<i32> = pcm.into();
    #[cfg(feature = "bridge-perf")]
    ctx.perf.record_build_pcm(pcm_started.elapsed());

    // Metadata: one RMetadataFrame per parsed OAMD payload.
    #[cfg(feature = "bridge-perf")]
    let metadata_started = Instant::now();
    let mut metadata: RVec<RMetadataFrame> = RVec::new();
    #[cfg(feature = "bridge-perf")]
    let mut metadata_events = 0usize;
    for oamd in &decoded.oamd {
        let evo_base = base_sample_pos + oamd.evo_sample_offset;
        let mut meta =
            payload_metadata(ctx, oamd, evo_base, base_sample_pos, decoded.channel_count);
        #[cfg(feature = "bridge-perf")]
        {
            metadata_events += meta.events.len();
        }
        ctx.held.hold_from(
            *ctx.total_samples,
            base_sample_pos + u64::from(decoded.sampling_frequency),
            &mut meta,
        );
        metadata.push(meta);
    }
    #[cfg(feature = "bridge-perf")]
    {
        ctx.perf.record_build_metadata(metadata_started.elapsed());
        ctx.perf.note_built_frame(metadata.len(), metadata_events);
    }

    // Channel labels.
    #[cfg(feature = "bridge-perf")]
    let labels_started = Instant::now();
    let channel_labels = frame_labels(ctx.spatial_labels, decoded);
    #[cfg(feature = "bridge-perf")]
    ctx.perf.record_build_labels(labels_started.elapsed());

    RDecodedFrame {
        sampling_frequency: decoded.sampling_frequency,
        sample_count: decoded.sample_length as u32,
        channel_count: decoded.channel_count as u32,
        pcm,
        channel_labels,
        metadata,
        drc_gain,
        drc_ramp_duration,
        dialogue_level: (*ctx.current_dialogue_level).into(),
        is_new_segment: decoded.substream_info_changed,
    }
}

pub(crate) fn process_extractor_input(
    bridge: &mut DolbyPipeline,
    shared: &mut SharedState,
    input: &[u8],
    result: &mut RPushResult,
) -> AfterPush {
    if input.is_empty() {
        return AfterPush::Continue;
    }

    #[cfg(feature = "bridge-perf")]
    let push_started = Instant::now();
    bridge.extractor.push_bytes(input);
    #[cfg(feature = "bridge-perf")]
    bridge.perf.record_extractor_push(push_started.elapsed());

    let panic_result = {
        let mut ctx = DrainContext {
            extractor: &mut bridge.extractor,
            parser: &mut bridge.parser,
            decoder: &mut bridge.decoder,
            frame_count: &mut bridge.frame_count,
            strict: shared.strict,
            presentation: bridge.presentation,
            layout: &mut bridge.truehd_layout,
            current_dialogue_level: &mut bridge.current_dialogue_level,
            recovering_until_major_sync: &mut bridge.recovering_until_major_sync,
            warned_tolerance: &mut bridge.truehd_warned_tolerance,
            last_shape: &mut bridge.truehd_last_shape,
            drc_mode: bridge.drc_mode,
            presentations_stale: &mut bridge.truehd_presentations_stale,
            total_samples: &mut shared.total_samples,
            declared_object_channels: &mut shared.declared_object_channels,
            spatial_labels: &mut bridge.truehd_spatial_labels,
            oamd_warnings: &mut bridge.truehd_oamd_warnings,
            held: &mut bridge.truehd_held,
            carried_new_segment: &mut bridge.truehd_carried_new_segment,
            concealer: &mut bridge.truehd_concealer,
            perf: &mut bridge.perf,
        };
        #[cfg(feature = "bridge-perf")]
        let drain_started = Instant::now();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drain_frames(
                &mut ctx,
                &mut bridge.truehd_access_unit,
                &mut bridge.truehd_decoded,
            )
        }));
        #[cfg(feature = "bridge-perf")]
        bridge.perf.record_drain(drain_started.elapsed());
        result
    };

    match panic_result {
        Ok((frames, err)) => {
            result.frames.extend(frames);
            if let Some(msg) = err {
                result.error_message = msg.into();
                result.did_reset = true;
                return AfterPush::ResetPipeline;
            }
            AfterPush::Continue
        }
        Err(panic_info) => {
            let msg = panic_message(&panic_info);
            bridge_log!(
                log::Level::Warn,
                "Panic caught during frame processing: {}. Resetting pipeline.",
                msg
            );
            result.did_reset = true;
            if shared.strict {
                result.error_message = msg.into();
            }
            AfterPush::ResetPipeline
        }
    }
}
