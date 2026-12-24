// SPDX-License-Identifier: Apache-2.0
//! The E-AC-3 / AC-3 half of the family: the state that codec keeps from one
//! packet to the next, and the assembly of a presentation out of its access
//! units. What one access unit decodes into is `eac3_pipeline`'s.

use bridge_api::RPushResult;
use eac3::{CorePcmFrame, Extractor as RawExtractor, FrameType, ObjectPcmDecoder, PcmDecoder};

use crate::ac3_native::NativeAc3Decoder;
use crate::dolby::DolbyCommon;
use crate::eac3_pipeline::{
    DecodedDependent, Eac3IndependentOutcome, PendingEac3Dependent, build_buffered_core_frame,
    build_legacy_ac3_core_failure_silence, build_standalone_ac3_core_frame,
    decode_eac3_independent, decode_eac3_inspected, diagnose_eac3_frame, eac3_frame_carries_joc,
    inspect_eac3_frame, is_legacy_ac3_frame, is_temporary_eac3_silence_frame,
    resolve_eac3_presentation,
};
use crate::eac3_spdif::Eac3SpdifStream;
use crate::frame_builders::validate_frame_shape;
use crate::logging::{RepeatCounter, bridge_diag_log, bridge_log};
use crate::metadata::Eac3OamdWarnings;
use crate::shared::{AfterPush, SharedState};

#[derive(Debug, Default)]
pub(crate) struct Eac3DiagStats {
    pub(crate) total_frames: u64,
    pub(crate) legacy_ac3_frames: u64,
    pub(crate) independent_frames: u64,
    pub(crate) dependent_frames: u64,
    pub(crate) ac3_convert_frames: u64,
    pub(crate) joc_frames: u64,
    pub(crate) oamd_frames: u64,
    pub(crate) ac3_core_decoded: u64,
    pub(crate) ac3_core_decode_failures: u64,
    pub(crate) dependent_pair_attempts: u64,
    pub(crate) dependent_pair_no_object: u64,
    pub(crate) dependent_pair_failures: u64,
    pub(crate) paired_object_frames: u64,
    /// Non-JOC AC-3-core + dependent pairs emitted as plain channel beds.
    pub(crate) dependent_pair_channel_beds: u64,
    /// Dependents whose channels could not be overlaid onto the core.
    pub(crate) dependent_merge_failures: u64,
    /// Presentations whose JOC configuration declares a downmix the merged bed
    /// is not: a 5-channel configuration reached with dependents overlaid.
    pub(crate) joc_downmix_config_mismatch: u64,
    /// Standalone AC-3 cores (plain AC-3, no dependent) emitted as 5.1 beds.
    pub(crate) standalone_ac3_core_beds: u64,
    pub(crate) short_packet_silence_frames: u64,
    /// Dependent frames evicted because the pending queue hit its bound
    /// (their AC-3 cores kept failing to decode).
    pub(crate) dependent_frames_dropped: u64,
    pub(crate) last_ac3_core_decode_error: Option<String>,
    pub(crate) last_dependent_pair_error: Option<String>,
}

/// E-AC-3 / AC-3 conditions a damaged or unusual stream can show on every
/// access unit, since the last reset. Each is logged on its 1st, 2nd, 4th,
/// 8th... occurrence only; the running totals in [`Eac3DiagStats`] stay.
#[derive(Debug, Default)]
pub(crate) struct Eac3Warnings {
    /// Legacy AC-3 cores that did not decode (silence stands in).
    pub(crate) ac3_core_decode_failures: RepeatCounter,
    /// Decoded frames dropped for an inconsistent shape.
    pub(crate) rejected_frames: RepeatCounter,
    /// Dependents with no core in front of them.
    pub(crate) orphan_dependents: RepeatCounter,
    /// Dependents past the eight one independent may carry.
    pub(crate) dependent_group_overflows: RepeatCounter,
    /// Dependents whose channels could not be overlaid onto the core.
    pub(crate) dependent_merge_failures: RepeatCounter,
    /// JOC payloads declaring a five-channel downmix over a merged bed.
    pub(crate) joc_downmix_mismatches: RepeatCounter,
    /// Dependent object reconstructions that failed (non-strict).
    pub(crate) dependent_object_decode_errors: RepeatCounter,
}

/// A presentation being assembled: the core, and the dependents that have
/// attached themselves to it so far.
///
/// An independent may be followed by up to eight dependents, and the JOC
/// payload rides in the last of them, so the group is collected rather than
/// resolved on the first arrival - taking the core away from the second
/// dependent would orphan it and lose exactly the payload that matters.
pub(crate) struct PendingEac3Presentation {
    pub(crate) core: PendingEac3Core,
    pub(crate) dependents: Vec<PendingEac3Dependent>,
}

/// ETSI TS 102 366 E.1.3.1.2 allows at most eight dependent substreams behind
/// one independent. More than that is a malformed group, not a longer one.
const MAX_EAC3_DEPENDENTS: usize = 8;

/// A presentation's core, held until its dependent arrives or the next
/// non-dependent access unit ends the presentation without one.
pub(crate) enum PendingEac3Core {
    /// A legacy AC-3 core. AC-3 carries no JOC, so this is only ever the
    /// channel half of a pair. The access unit is kept so a standalone flush
    /// can recover its DRC and dialnorm.
    LegacyAc3 {
        core: CorePcmFrame,
        access_unit: Vec<u8>,
    },
    /// An independent E-AC-3 frame that carried no JOC payload of its own.
    ///
    /// Boxed to keep `Eac3State` pointer-sized per field: see
    /// [`DolbyPipeline`](crate::dolby::DolbyPipeline).
    Independent(Box<eac3::PcmPushResult>),
}

/// What the E-AC-3 / AC-3 path keeps between packets. The decoders are boxed:
/// see [`DolbyPipeline`](crate::dolby::DolbyPipeline).
pub(crate) struct Eac3State {
    pub(crate) spdif: Eac3SpdifStream,
    /// Raw E-AC3 syncframe extractor (used by the `Raw` transport, e.g. mpv).
    pub(crate) raw_extractor: RawExtractor,
    pub(crate) pcm_decoder: Box<PcmDecoder>,
    /// Separate PCM decoder for the dependent substream of a non-JOC 7.1
    /// channel-extension pair (kept apart from the core decoder so their
    /// per-stream state never interferes).
    pub(crate) dependent_pcm_decoder: Box<PcmDecoder>,
    pub(crate) object_decoder: Box<ObjectPcmDecoder>,
    /// Whether the last independent E-AC-3 frame carried JOC its own channels
    /// satisfy, so the next one is decoded by the object decoder first. Only
    /// a guess at the decoder to try: `decode_eac3_independent` confirms it on
    /// every frame.
    pub(crate) expect_self_contained_joc: bool,
    pub(crate) ac3_decoder: Box<NativeAc3Decoder>,
    /// The core of a presentation whose dependent has not arrived yet.
    ///
    /// A dependent substream belongs to the independent it immediately follows,
    /// so at most one core is ever outstanding: the next non-dependent access
    /// unit ends the presentation whether a dependent came or not. Holding it
    /// as an `Option` rather than a queue is what makes a dependent that
    /// arrives with nothing in front of it an orphan to drop, instead of one to
    /// park until some later, unrelated core turns up.
    pub(crate) pending_core: Option<PendingEac3Presentation>,
    /// Access units taken since the last reset.
    pub(crate) frame_count: u64,
    /// The E-AC-3 sample clock. A reset does not turn it back.
    pub(crate) total_samples: u64,
    /// Totals over the life of the bridge: a reset keeps them.
    pub(crate) diag_stats: Eac3DiagStats,
    pub(crate) warnings: Eac3Warnings,
    /// Object metadata the bridge could not use, since the last reset.
    pub(crate) oamd_warnings: Eac3OamdWarnings,
}

impl Eac3State {
    pub(crate) fn new(fail_level: log::Level) -> Self {
        let mut pcm_decoder = Box::new(PcmDecoder::new());
        pcm_decoder.set_debug_log_level(fail_level);
        let mut dependent_pcm_decoder = Box::new(PcmDecoder::new());
        dependent_pcm_decoder.set_debug_log_level(fail_level);
        let mut object_decoder = Box::new(ObjectPcmDecoder::new());
        object_decoder.set_debug_log_level(fail_level);
        Self {
            spdif: Eac3SpdifStream::default(),
            raw_extractor: RawExtractor::default(),
            pcm_decoder,
            dependent_pcm_decoder,
            object_decoder,
            expect_self_contained_joc: false,
            ac3_decoder: Box::default(),
            pending_core: None,
            frame_count: 0,
            total_samples: 0,
            diag_stats: Eac3DiagStats::default(),
            warnings: Eac3Warnings::default(),
            oamd_warnings: Eac3OamdWarnings::default(),
        }
    }

    /// Forget the stream. The sample clock and the running totals stay, and so
    /// does the guess at the decoder the next frame calls for.
    pub(crate) fn reset(&mut self, fail_level: log::Level) {
        self.spdif.reset();
        self.raw_extractor = RawExtractor::default();
        self.pcm_decoder.reset();
        self.dependent_pcm_decoder.reset();
        self.object_decoder.reset();
        self.ac3_decoder.reset();
        self.pending_core = None;
        self.frame_count = 0;
        self.warnings = Eac3Warnings::default();
        self.oamd_warnings = Eac3OamdWarnings::default();
        self.pcm_decoder.set_debug_log_level(fail_level);
        self.object_decoder.set_debug_log_level(fail_level);
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.frame_count > 0
    }

    /// E-AC3/AC-3 is spatial only when it actually carries JOC object payloads
    /// (Atmos). `frame_count` counts every access unit, so it is true for plain
    /// AC-3 / E-AC3 multichannel too — gating on it would wrongly mark
    /// non-object streams as spatial, and host mode could then never hand them
    /// back to the native decoder (it would render silence instead).
    /// `joc_frames` only increments on frames with a JOC payload, so it is the
    /// correct "has real objects" probe.
    pub(crate) fn has_objects(&self) -> bool {
        self.diag_stats.joc_frames > 0
    }

    /// The carrier, then the spatial layer decoded over it.
    pub(crate) fn source_label(&self, label: &mut String) {
        let stats = &self.diag_stats;
        label.push_str(if stats.total_frames > stats.legacy_ac3_frames {
            "Dolby Digital Plus"
        } else {
            "Dolby Digital"
        });
        if stats.joc_frames > 0 {
            label.push_str(" + Dolby Atmos");
        }
    }

    /// Raw transport: syncframes as they come in the elementary stream. Every
    /// access unit now complete goes through [`Self::process_access_unit`].
    pub(crate) fn push_raw(
        &mut self,
        common: &mut DolbyCommon,
        shared: &mut SharedState,
        data: &[u8],
        result: &mut RPushResult,
    ) -> AfterPush {
        self.raw_extractor.push_bytes(data);
        let mut temporary_silence_pushed = false;
        loop {
            match self.raw_extractor.next_frame() {
                Ok(Some(frame)) => {
                    if self
                        .process_access_unit(
                            common,
                            shared,
                            frame.as_bytes(),
                            result,
                            &mut temporary_silence_pushed,
                        )
                        .is_err()
                    {
                        return AfterPush::ResetPipeline;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let msg = format!("eac3_raw_extract_error={err:?}");
                    bridge_diag_log(log::Level::Warn, &msg);
                    result.did_reset = true;
                    result.error_message = msg.into();
                    return AfterPush::ResetPipeline;
                }
            }
        }
        AfterPush::Continue
    }

    /// IEC 61937 transport: one burst payload, E-AC-3 (0x15) or AC-3 (0x01).
    pub(crate) fn push_burst(
        &mut self,
        common: &mut DolbyCommon,
        shared: &mut SharedState,
        data: &[u8],
        result: &mut RPushResult,
    ) -> AfterPush {
        self.spdif.push_payload(data);
        let mut temporary_silence_pushed = false;
        loop {
            match self.spdif.next_frame() {
                Ok(Some(frame)) => {
                    if self
                        .process_access_unit(
                            common,
                            shared,
                            &frame,
                            result,
                            &mut temporary_silence_pushed,
                        )
                        .is_err()
                    {
                        return AfterPush::ResetPipeline;
                    }
                }
                Ok(None) => {
                    break;
                }
                Err(msg) => {
                    bridge_log!(log::Level::Warn, "eac3_error={msg}");
                    result.did_reset = true;
                    result.error_message = msg.into();
                    return AfterPush::ResetPipeline;
                }
            }
        }
        AfterPush::Continue
    }

    /// Resolve the pending presentation, applying the pipeline's failure
    /// policy: strict mode surfaces the error and resets, as every other decode
    /// failure here does.
    pub(crate) fn finish_presentation(
        &mut self,
        common: &mut DolbyCommon,
        shared: &mut SharedState,
        result: &mut RPushResult,
    ) -> Result<(), ()> {
        match self.resolve_pending_presentation(common, shared, result) {
            Ok(()) => Ok(()),
            Err(msg) => {
                bridge_diag_log(log::Level::Warn, &msg);
                result.did_reset = true;
                result.error_message = msg.as_str().into();
                Err(())
            }
        }
    }

    /// Resolve the presentation in hand into exactly one emitted frame.
    ///
    /// Any non-dependent access unit ends the group, because a dependent
    /// belongs to the unit it immediately follows. The dependents are merged
    /// onto the core in bitstream order, and the last of them decides what
    /// comes out: a JOC payload there means objects reconstructed from the
    /// merged bed, and its absence means the bed itself.
    ///
    /// Returns the decode error rather than swallowing it, so strict mode can
    /// reset the pipeline; the caller decides whether to fall back.
    fn resolve_pending_presentation(
        &mut self,
        common: &mut DolbyCommon,
        shared: &mut SharedState,
        result: &mut RPushResult,
    ) -> Result<(), String> {
        let Some(pending) = self.pending_core.take() else {
            return Ok(());
        };
        let PendingEac3Presentation { core, dependents } = pending;

        // A presentation with no JOC anywhere in it is a gap in object
        // carriage, and the object decoder cannot see one from the inside: its
        // sequence counter only advances on frames that carry a payload, so the
        // next JOC frame would otherwise interpolate away from a matrix
        // belonging to whatever played before the gap.
        let joc_dependent = dependents
            .last()
            .filter(|dependent| eac3_frame_carries_joc(&dependent.info));
        if joc_dependent.is_none() {
            self.object_decoder.note_non_joc_presentation();
        }

        // Nothing attached: the core stands on its own.
        if dependents.is_empty() {
            match core {
                PendingEac3Core::LegacyAc3 { core, access_unit } => {
                    result.frames.push(build_standalone_ac3_core_frame(
                        self,
                        common,
                        &core,
                        &access_unit,
                    ));
                }
                PendingEac3Core::Independent(push) => {
                    result
                        .frames
                        .push(build_buffered_core_frame(self, common, shared, &push));
                }
            }
            return Ok(());
        }

        self.diag_stats.dependent_pair_attempts += 1;
        let core_pcm = match core {
            PendingEac3Core::LegacyAc3 { core, .. } => core,
            PendingEac3Core::Independent(push) => push.pcm,
        };
        match resolve_eac3_presentation(self, common, shared, core_pcm, &dependents) {
            Ok(frame) => {
                result.frames.push(frame);
                Ok(())
            }
            Err(err) => {
                self.diag_stats.dependent_pair_failures += 1;
                self.diag_stats.last_dependent_pair_error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Process one extracted E-AC3 access unit, shared by the IEC 61937 and raw
    /// transports. Returns `Err(())` on a fatal decode error, in which case the
    /// pipeline has been reset and `result` already carries the error — the
    /// caller must stop draining and return.
    pub(crate) fn process_access_unit(
        &mut self,
        common: &mut DolbyCommon,
        shared: &mut SharedState,
        frame: &[u8],
        result: &mut RPushResult,
        temporary_silence_pushed: &mut bool,
    ) -> Result<(), ()> {
        self.frame_count += 1;
        // A dependent substream belongs to the access unit it immediately
        // follows, so any other kind of unit ends the group in hand. Only a
        // dependent is looked into here. One the presentation in hand can
        // take is decoded at once and held with its channels and what the
        // decode found - an inspection used to come first, and the merge then
        // walked the same blocks again. One the decode rejects, or that has
        // no presentation to join, is inspected as before: it is held (or
        // dropped) on what the inspection found, and one whose inspection
        // fails is handled as the frame of unknown type it then is.
        let header = eac3::parse_header(frame).ok();
        let is_legacy = is_legacy_ac3_frame(frame);
        let is_dependent =
            header.is_some_and(|header| header.stream_type == eac3::StreamType::Dependent);
        if is_dependent
            && !is_legacy
            && self
                .pending_core
                .as_ref()
                .is_some_and(|pending| pending.dependents.len() < MAX_EAC3_DEPENDENTS)
        {
            match self.dependent_pcm_decoder.push_access_unit(frame) {
                Ok(push) if push.info.frame_type == FrameType::Dependent => {
                    return self.push_dependent(
                        common,
                        shared,
                        frame,
                        push.info,
                        DecodedDependent::Channels(push.pcm),
                        result,
                    );
                }
                _ => {}
            }
        }
        let inspection = if is_legacy || is_dependent {
            match inspect_eac3_frame(frame) {
                Ok(info) if info.frame_type == FrameType::Dependent => {
                    // Either the decode above rejected it, or it has no
                    // presentation to join and is dropped before its
                    // channels are asked for.
                    return self.push_dependent(
                        common,
                        shared,
                        frame,
                        info,
                        DecodedDependent::Failed,
                        result,
                    );
                }
                inspection => Some(inspection),
            }
        } else {
            None
        };

        if let Err(()) = self.finish_presentation(common, shared, result) {
            return Err(());
        }

        let decode_result = if is_legacy {
            let inspection = inspection.unwrap_or_else(|| inspect_eac3_frame(frame));
            match self.ac3_decoder.decode_frame(frame) {
                Ok(core) => {
                    diagnose_eac3_frame(self, frame, &inspection);
                    self.diag_stats.ac3_core_decoded += 1;
                    self.pending_core = Some(PendingEac3Presentation {
                        core: PendingEac3Core::LegacyAc3 {
                            core,
                            access_unit: frame.to_vec(),
                        },
                        dependents: Vec::new(),
                    });
                    return Ok(());
                }
                Err(err) => {
                    diagnose_eac3_frame(self, frame, &inspection);
                    self.diag_stats.ac3_core_decode_failures += 1;
                    if let Some(failures) = self.warnings.ac3_core_decode_failures.note() {
                        bridge_log!(
                            log::Level::Warn,
                            "ac3_core_decode_failed index={} error={} ({failures} frame(s) so far)",
                            self.frame_count,
                            err
                        );
                    }
                    self.diag_stats.last_ac3_core_decode_error = Some(err.clone());
                    // Stand in one frame of silence for the core and stop here.
                    // This used to fall through to the E-AC-3 decoders, which
                    // can only reject an AC-3 syncframe ("not-eac3") and then
                    // substituted silence labelled in WAV order (L R C LFE Ls
                    // Rs) — a different channel list from the decoded frames
                    // (fullband order, LFE last), so the renderer replanned
                    // its bed on every dropped frame and Studio reordered its
                    // virtual speakers. The silence now carries the labels
                    // the core decoder would have produced for this header.
                    build_legacy_ac3_core_failure_silence(self, common, frame)
                        .ok_or_else(|| format!("AC-3 core decode error: {err}"))
                }
            }
        } else {
            // A plain independent core might be the first half of a group, and
            // nothing in it says whether a dependent follows: it is held until
            // the next access unit answers that. A converted-AC-3 frame cannot
            // carry dependents (ETSI allows it none), and an independent whose
            // JOC payload its own channels satisfy is a complete presentation:
            // both are emitted at once, which keeps the common 5.1-core Atmos
            // stream free of the access unit of latency buffering would add.
            // An independent whose JOC declares a wider downmix than it carries
            // is held like a plain core, so its dependents reach the bed.
            let outcome = match &inspection {
                Some(inspection) => decode_eac3_inspected(self, common, shared, frame, inspection),
                None => {
                    let can_carry_dependents = header
                        .is_some_and(|header| header.stream_type == eac3::StreamType::Independent);
                    decode_eac3_independent(self, common, shared, frame, can_carry_dependents)
                }
            };
            match outcome {
                Eac3IndependentOutcome::Hold(push) => {
                    self.pending_core = Some(PendingEac3Presentation {
                        core: PendingEac3Core::Independent(Box::new(push)),
                        dependents: Vec::new(),
                    });
                    return Ok(());
                }
                Eac3IndependentOutcome::Emit(decoded) => decoded,
            }
        };

        match decode_result {
            Ok(decoded_frame) => {
                if let Err(reason) = validate_frame_shape(&decoded_frame) {
                    if let Some(frames) = self.warnings.rejected_frames.note() {
                        bridge_log!(
                            log::Level::Warn,
                            "eac3_frame_rejected index={} reason={} sr={} samples={} ch={} pcm_len={} ({frames} frame(s) so far)",
                            self.frame_count,
                            reason,
                            decoded_frame.sampling_frequency,
                            decoded_frame.sample_count,
                            decoded_frame.channel_count,
                            decoded_frame.pcm.len()
                        );
                    }
                    return Ok(());
                }
                if is_temporary_eac3_silence_frame(&decoded_frame) {
                    if *temporary_silence_pushed {
                        return Ok(());
                    }
                    *temporary_silence_pushed = true;
                }
                result.frames.push(decoded_frame);
                Ok(())
            }
            Err(msg) => {
                bridge_diag_log(log::Level::Warn, &msg);
                result.did_reset = true;
                result.error_message = msg.as_str().into();
                Err(())
            }
        }
    }

    /// Attach a dependent access unit to the presentation in hand, resolving
    /// the presentation once its group is complete.
    fn push_dependent(
        &mut self,
        common: &mut DolbyCommon,
        shared: &mut SharedState,
        frame: &[u8],
        info: eac3::AccessUnitInfo,
        decoded: DecodedDependent,
        result: &mut RPushResult,
    ) -> Result<(), ()> {
        let Some(pending) = self.pending_core.as_mut() else {
            // Nothing in front of it: this dependent belongs to nothing. It
            // used to be parked for some later, unrelated core to claim,
            // which put one programme's extension channels on another's bed.
            self.diag_stats.dependent_frames_dropped += 1;
            if let Some(orphans) = self.warnings.orphan_dependents.note() {
                bridge_log!(
                    log::Level::Warn,
                    "eac3_orphan_dependent no core precedes this dependent access unit ({orphans} so far)"
                );
            }
            return Ok(());
        };
        if pending.dependents.len() >= MAX_EAC3_DEPENDENTS {
            // More than the eight ETSI allows behind one independent: the
            // group is malformed rather than longer, so resolve what is
            // valid and drop the excess instead of growing without bound.
            self.diag_stats.dependent_frames_dropped += 1;
            if let Some(groups) = self.warnings.dependent_group_overflows.note() {
                bridge_log!(
                    log::Level::Warn,
                    "eac3_dependent_group_overflow more than eight dependents behind one independent ({groups} so far)"
                );
            }
            return self.finish_presentation(common, shared, result);
        }
        let carries_joc = eac3_frame_carries_joc(&info);
        pending.dependents.push(PendingEac3Dependent {
            access_unit: frame.to_vec(),
            info,
            decoded,
        });
        // The JOC payload rides in the last dependent, so one that carries
        // it ends the group with no need to wait for the next access unit.
        if carries_joc {
            return self.finish_presentation(common, shared, result);
        }
        Ok(())
    }
}
