// SPDX-License-Identifier: Apache-2.0
//! The Dolby codec family: TrueHD (raw, and MAT over IEC 61937) and
//! E-AC-3 / AC-3 with their JOC objects (raw and IEC 61937).
//!
//! [`DolbyPipeline`] sends each packet to the codec it is for, settles what
//! the last input left held when the input changes, and answers the host's
//! questions about the stream. What each codec keeps between packets is its
//! own: `TrueHdState` and `Eac3State`. Resetting the whole bridge is
//! `PluginBridge`'s job: a path says when it is needed ([`AfterPush`]).

use abi_stable::std_types::{RString, RVec};
use bridge_api::{RPushResult, RSourceFamily};
use bridge_common::family::{FamilyPipeline, source_family};
#[cfg(feature = "bridge-perf")]
use std::env;
use truehd::process::MAX_PRESENTATIONS;

use crate::eac3_spdif::Eac3SpdifStream;
use crate::eac3_state::Eac3State;
use crate::logging::{bridge_diag_log, bridge_log};
use crate::mat::MatStream;
use crate::perf::PerfStats;
use crate::shared::{AfterPush, SharedState};
use crate::truehd_pipeline::process_extractor_input;
use crate::truehd_state::TrueHdState;

/// The source family every Dolby stream reports
/// (`FormatBridge::source_family`).
pub const FAMILY_DOLBY: &str = "dolby";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DrcMode {
    #[default]
    Off,
    Standard,
    Heavy,
}

/// Where a Dolby packet came from: the transport, and for IEC 61937 the burst
/// data type. Every byte the family holds from one packet to the next (a
/// frame cut across bursts, a MAT chunk, an access unit the TrueHD extractor
/// is still reassembling, an E-AC-3 core waiting for its dependent) belongs
/// to the input that fed it, and goes when the input changes: a burst of
/// another type is another stream, and the bytes after it never continue
/// what came before it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DolbyInput {
    RawTrueHd,
    RawEac3,
    /// An IEC 61937 burst of this data type: 0x16 (TrueHD in MAT), 0x15
    /// (E-AC-3) or 0x01 (AC-3).
    Iec61937(u8),
}

/// Decoder state for the Dolby codecs: TrueHD (raw, and MAT over IEC 61937)
/// and E-AC-3 / AC-3 with their JOC objects (raw and IEC 61937).
///
/// Each codec keeps its own state, and is handed only that and what it shares
/// with the other ([`DolbyCommon`]).
///
/// Every decoder field is boxed on purpose. Their inline state is large (the
/// TrueHD `Decoder` alone is ~126 KiB, the whole set ~210 KiB), and a host may
/// well create the bridge on a thread with a small stack: mpv's macOS playback
/// thread is a plain `pthread_create` with no attributes, so 512 KiB. Held by
/// value, the struct is copied two to three times on the way to the heap
/// (`new()`'s locals → the return temporary → `RBox::new` inside
/// `FormatBridge_TO::from_value`) and overflows that stack before the first
/// packet is ever pushed.
///
/// Boxing keeps the two states, this struct and the bridge holding it
/// pointer-sized per field, so the largest transient is a single `Decoder` in a
/// leaf frame. The cost is one pointer hop per pipeline entry — never per
/// sample — so hot loops are unaffected.
/// `the_bridge_stack_footprint_stays_small`, in the plugin's `host_contract`
/// tests, guards the invariant.
pub struct DolbyPipeline {
    pub(crate) truehd: TrueHdState,
    pub(crate) eac3: Eac3State,
    pub(crate) common: DolbyCommon,
    /// True when the most recent Dolby packet took the E-AC-3 path rather
    /// than TrueHD's.
    pub(crate) eac3_active: bool,
    /// The input the last Dolby packet came from, `None` after a reset or
    /// once the stream moved to another family. See [`DolbyInput`].
    pub(crate) last_input: Option<DolbyInput>,
}

/// What both codecs read or write, whichever the packet is for.
#[derive(Default)]
pub(crate) struct DolbyCommon {
    /// The dialogue level last stated, by either codec: a frame that states
    /// none goes out with it. A reset keeps it, the recovery from a damaged
    /// TrueHD access unit does not.
    pub(crate) current_dialogue_level: Option<i8>,
    pub(crate) drc_mode: DrcMode,
    pub(crate) perf: PerfStats,
}

impl DolbyPipeline {
    pub fn new(shared: &SharedState) -> Self {
        let fail_level = shared.fail_level();
        #[allow(unused_mut)]
        let mut common = DolbyCommon::default();

        #[cfg(feature = "bridge-perf")]
        {
            let enabled = env::var("TRUEHD_BRIDGE_PERF_PROFILE")
                .ok()
                .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "on" | "yes"));
            let interval = env::var("TRUEHD_BRIDGE_PERF_REPORT_EVERY")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&v| v > 0)
                .unwrap_or(120);
            common.perf.configure(enabled, interval);
        }

        Self {
            truehd: TrueHdState::new(fail_level, common.drc_mode),
            eac3: Eac3State::new(fail_level),
            common,
            eac3_active: false,
            last_input: None,
        }
    }

    /// Forget the stream (seek, sync loss), then re-apply the configuration
    /// to the fresh parser and decoders. The running counters stay.
    pub fn reset(&mut self, shared: &SharedState) {
        let fail_level = shared.fail_level();
        self.truehd.reset(fail_level, self.common.drc_mode);
        self.eac3.reset(fail_level);
        self.eac3_active = false;
        self.last_input = None;
    }

    /// Raw transport, TrueHD: access units as they come in the elementary
    /// stream.
    pub fn push_raw_truehd(
        &mut self,
        shared: &mut SharedState,
        data: &[u8],
        result: &mut RPushResult,
    ) -> AfterPush {
        self.eac3_active = false;
        if self
            .enter_input(DolbyInput::RawTrueHd, shared, result)
            .is_err()
        {
            return AfterPush::ResetPipeline;
        }
        process_extractor_input(&mut self.truehd, &mut self.common, shared, data, result)
    }

    /// Raw transport, E-AC-3 / AC-3: syncframes as they come in the
    /// elementary stream.
    pub fn push_raw_eac3(
        &mut self,
        shared: &mut SharedState,
        data: &[u8],
        result: &mut RPushResult,
    ) -> AfterPush {
        self.eac3_active = true;
        if self
            .enter_input(DolbyInput::RawEac3, shared, result)
            .is_err()
        {
            return AfterPush::ResetPipeline;
        }
        self.eac3.push_raw(&mut self.common, shared, data, result)
    }

    /// The IEC 61937 data types this family decodes: TrueHD in MAT (0x16),
    /// E-AC-3 (0x15) and AC-3 (0x01).
    pub fn accepts_data_type(data_type: u8) -> bool {
        MatStream::accepts_data_type(data_type) || Eac3SpdifStream::accepts_data_type(data_type)
    }

    /// IEC 61937 transport: one burst payload of one of the data types
    /// [`Self::accepts_data_type`] takes.
    pub fn push_iec61937(
        &mut self,
        shared: &mut SharedState,
        data: &[u8],
        data_type: u8,
        result: &mut RPushResult,
    ) -> AfterPush {
        if self
            .enter_input(DolbyInput::Iec61937(data_type), shared, result)
            .is_err()
        {
            return AfterPush::ResetPipeline;
        }

        // ── TrueHD (data type 0x16) ───────────────────────────
        if MatStream::accepts_data_type(data_type) {
            self.eac3_active = false;
            return self.truehd.push_mat(&mut self.common, shared, data, result);
        }

        // ── E-AC3 (data type 0x15), AC-3 (0x01) ───────────────
        self.eac3_active = true;
        self.eac3.push_burst(&mut self.common, shared, data, result)
    }

    /// Count a raw-transport packet in the `bridge-perf` statistics: they are
    /// the bridge's only timing profile.
    #[cfg(feature = "bridge-perf")]
    pub(crate) fn note_raw_packet(&mut self, len: usize) {
        self.common.perf.note_raw_packet(len);
    }

    /// The stream moved to another family, or to a burst type no family
    /// decodes: no Dolby codec is the current one until a Dolby packet says
    /// which, and nothing the last Dolby packet left held is kept for the
    /// next ([`Self::drop_carry_over`]). An E-AC-3 core still held is whole:
    /// it goes out on its own into `result`, ahead of anything the packet of
    /// the other stream gives, as at a change of Dolby input
    /// ([`Self::enter_input`]). Only bytes of a frame not yet whole are lost.
    /// One test of the last input when the family was already left.
    ///
    /// [`AfterPush::ResetPipeline`] when that core fails to decode, as
    /// [`Eac3State::finish_presentation`] reports it.
    pub fn leave(&mut self, shared: &mut SharedState, result: &mut RPushResult) -> AfterPush {
        if self.last_input.is_none() {
            self.eac3_active = false;
            return AfterPush::Continue;
        }
        let finished = self
            .eac3
            .finish_presentation(&mut self.common, shared, result);
        self.eac3_active = false;
        self.drop_carry_over(None);
        self.last_input = None;
        if finished.is_err() {
            return AfterPush::ResetPipeline;
        }
        AfterPush::Continue
    }

    /// Note the input of the packet about to be handled. When it differs
    /// from the last one, what the last one left held is dropped
    /// ([`Self::drop_carry_over`]), and an E-AC-3 core still held goes out
    /// on its own, ahead of anything the packet gives: no access unit of the
    /// new input can complete it, and nothing of the new input has come out
    /// yet. One comparison when the input is unchanged.
    ///
    /// `Err` when that core fails to decode, as
    /// [`Eac3State::finish_presentation`] reports it: the caller resets the
    /// pipeline.
    fn enter_input(
        &mut self,
        input: DolbyInput,
        shared: &mut SharedState,
        result: &mut RPushResult,
    ) -> Result<(), ()> {
        if self.last_input == Some(input) {
            return Ok(());
        }
        self.drop_carry_over(Some(input));
        self.last_input = Some(input);
        self.eac3
            .finish_presentation(&mut self.common, shared, result)
    }

    /// Drop the bytes the last input left held across packets, so none of
    /// them is stitched to the first packet of `next`: the frame or header
    /// fragment the IEC 61937 E-AC-3 parser holds, the MAT chunk in progress,
    /// the access unit the TrueHD extractor is reassembling with the object
    /// metadata and the overlap it carries to the next TrueHD frame, the raw
    /// E-AC-3 extractor's bytes. A held E-AC-3 core is dropped too when the
    /// stream leaves the family (`next` is `None`), after [`Self::leave`] has
    /// emitted it; otherwise [`Self::enter_input`] emits it.
    ///
    /// Decoder state stays: the decoders resynchronise on the next stream's
    /// headers, as across a seamless switch, and a reset of the pipeline is
    /// not called for.
    fn drop_carry_over(&mut self, next: Option<DolbyInput>) {
        let Some(last) = self.last_input else {
            return;
        };
        match last {
            DolbyInput::RawTrueHd => self.truehd.drop_carry_over(),
            DolbyInput::RawEac3 => self.eac3.raw_extractor = Default::default(),
            DolbyInput::Iec61937(data_type) if MatStream::accepts_data_type(data_type) => {
                self.truehd.mat_stream.reset();
                self.truehd.drop_carry_over();
            }
            DolbyInput::Iec61937(_) => self.eac3.spdif.reset(),
        }
        if next.is_none() {
            self.eac3.pending_core = None;
        }
    }

    pub fn is_ready(&self) -> bool {
        self.truehd.is_ready() || self.eac3.is_ready()
    }

    pub fn has_objects(&self) -> bool {
        if self.eac3_active {
            self.eac3.has_objects()
        } else {
            self.truehd.has_objects()
        }
    }

    /// The host's configuration keys this family answers: `presentation`
    /// (TrueHD), and the `bridge-perf` keys. `None` for any other key.
    pub fn configure(&mut self, key: &str, value: &str) -> Option<bool> {
        Some(match key {
            "presentation" => {
                let p = match value {
                    "best" => (MAX_PRESENTATIONS as u8) - 1,
                    s => match s.parse::<u8>() {
                        Ok(p) if p < MAX_PRESENTATIONS as u8 => p,
                        Ok(p) => {
                            bridge_log!(
                                log::Level::Warn,
                                "atmos-bridge: presentation {p} out of range (0–{})",
                                MAX_PRESENTATIONS - 1
                            );
                            return Some(false);
                        }
                        Err(_) => {
                            bridge_log!(
                                log::Level::Warn,
                                "atmos-bridge: cannot parse presentation value {:?}",
                                s
                            );
                            return Some(false);
                        }
                    },
                };
                self.truehd.set_presentation(p, self.common.drc_mode);
                bridge_log!(log::Level::Debug, "atmos-bridge: presentation set to {p}");
                true
            }
            #[cfg(feature = "bridge-perf")]
            "perf_profile" => {
                let enabled = matches!(value, "1" | "true" | "on" | "yes");
                let report_every = self.common.perf.configure_profile(enabled);
                eprintln!(
                    "harletty-bridge perf profiling {} (report_every_frames={})",
                    if enabled { "enabled" } else { "disabled" },
                    report_every
                );
                true
            }
            #[cfg(feature = "bridge-perf")]
            "perf_report_every" => match value.parse::<u64>() {
                Ok(interval) if interval > 0 => {
                    self.common.perf.configure_report_every(interval);
                    eprintln!(
                        "harletty-bridge perf reporting interval set to {} frames",
                        interval
                    );
                    true
                }
                _ => {
                    bridge_log!(
                        log::Level::Warn,
                        "atmos-bridge: invalid perf_report_every value {:?}",
                        value
                    );
                    false
                }
            },
            #[cfg(not(feature = "bridge-perf"))]
            "perf_profile" | "perf_report_every" => false,
            _ => return None,
        })
    }

    pub fn supported_drc_modes() -> RVec<RString> {
        vec![
            RString::from("Off"),
            RString::from("standard/line"),
            RString::from("heavy/RF"),
        ]
        .into()
    }

    pub fn set_drc_mode(&mut self, mode: &str) -> bool {
        let new_mode = match mode {
            "Off" => DrcMode::Off,
            "Standard" | "Line" | "standard/line" => DrcMode::Standard,
            "Heavy" | "RF" | "heavy/RF" => DrcMode::Heavy,
            _ => {
                bridge_diag_log(
                    log::Level::Warn,
                    &format!("[harletty][drc] unknown drc_mode {:?}", mode),
                );
                return false;
            }
        };
        bridge_log!(
            log::Level::Info,
            "[harletty][drc] set_drc_mode {:?} -> {:?}",
            self.common.drc_mode,
            new_mode
        );
        self.truehd.note_drc_mode(self.common.drc_mode, new_mode);
        self.common.drc_mode = new_mode;
        true
    }

    /// The carrier, then the spatial layer decoded over it.
    pub fn source_label(&self, label: &mut String) {
        if self.eac3_active {
            self.eac3.source_label(label);
        } else {
            self.truehd.source_label(label);
        }
    }
}

/// The Dolby paths as the bridge drives them, for this crate's tests: the
/// same `dolby` and `shared` fields, the raw codec sniffed and locked the way
/// the bridge does for a Dolby stream, and the whole pipeline reset when a
/// path asks.
#[cfg(test)]
pub(crate) mod test_bridge {
    use super::*;
    use abi_stable::std_types::{RSlice, RStr};
    use bridge_api::RInputTransport;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum RawCodec {
        TrueHd,
        Eac3,
    }

    pub(crate) struct TestBridge {
        pub(crate) dolby: DolbyPipeline,
        pub(crate) shared: SharedState,
        forced: Option<RawCodec>,
        locked: Option<RawCodec>,
    }

    impl TestBridge {
        pub(crate) fn new(strict: bool) -> Self {
            let shared = SharedState::new(strict);
            Self {
                dolby: DolbyPipeline::new(&shared),
                shared,
                forced: None,
                locked: None,
            }
        }

        fn raw_codec(&mut self, data: &[u8]) -> RawCodec {
            if let Some(codec) = self.locked.or(self.forced) {
                self.locked = Some(codec);
                return codec;
            }
            if data.len() >= 8 && data[4..8] == [0xF8, 0x72, 0x6F, 0xBA] {
                self.locked = Some(RawCodec::TrueHd);
                return RawCodec::TrueHd;
            }
            if data.len() >= 2 && (data[..2] == [0x0B, 0x77] || data[..2] == [0x77, 0x0B]) {
                self.locked = Some(RawCodec::Eac3);
                return RawCodec::Eac3;
            }
            RawCodec::TrueHd
        }

        pub(crate) fn push_packet(
            &mut self,
            data: RSlice<'_, u8>,
            transport: RInputTransport,
            data_type: u8,
        ) -> RPushResult {
            let mut result = RPushResult {
                frames: RVec::new(),
                error_message: RString::new(),
                did_reset: false,
            };
            let data = data.as_slice();
            let after = match transport {
                RInputTransport::Raw => match self.raw_codec(data) {
                    RawCodec::TrueHd => {
                        self.dolby
                            .push_raw_truehd(&mut self.shared, data, &mut result)
                    }
                    RawCodec::Eac3 => self
                        .dolby
                        .push_raw_eac3(&mut self.shared, data, &mut result),
                },
                RInputTransport::Iec61937 => {
                    assert!(DolbyPipeline::accepts_data_type(data_type));
                    self.dolby
                        .push_iec61937(&mut self.shared, data, data_type, &mut result)
                }
            };
            if after == AfterPush::ResetPipeline {
                self.dolby.reset(&self.shared);
                self.shared.declared_object_channels = None;
                self.locked = None;
            }
            result
        }

        pub(crate) fn configure(&mut self, key: RStr<'_>, value: RStr<'_>) -> bool {
            if key.as_str() == "input_codec" {
                self.forced = match value.as_str() {
                    "truehd" => Some(RawCodec::TrueHd),
                    "eac3" => Some(RawCodec::Eac3),
                    other => panic!("the test bridge takes no input_codec {other:?}"),
                };
                self.locked = None;
                return true;
            }
            self.dolby
                .configure(key.as_str(), value.as_str())
                .unwrap_or(false)
        }

        pub(crate) fn set_drc_mode(&mut self, mode: RStr<'_>) -> bool {
            self.dolby.set_drc_mode(mode.as_str())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_bridge::TestBridge;
    use super::*;
    use crate::dolby::DrcMode;
    use abi_stable::std_types::RSlice;
    use bridge_api::{RChannelLabel, RInputTransport};

    /// The label names the carrier and the spatial layer decoded over it.
    #[test]
    fn source_label_names_the_carrier_and_its_spatial_layer() {
        let mut dolby = DolbyPipeline::new(&SharedState::new(false));
        let label = |dolby: &DolbyPipeline| {
            let mut label = String::new();
            dolby.source_label(&mut label);
            label
        };
        dolby.eac3_active = true;
        dolby.eac3.diag_stats.total_frames = 1;
        dolby.eac3.diag_stats.legacy_ac3_frames = 1;
        assert_eq!(label(&dolby), "Dolby Digital");
        dolby.eac3.diag_stats.total_frames = 2;
        assert_eq!(label(&dolby), "Dolby Digital Plus");
        dolby.eac3.diag_stats.joc_frames = 1;
        assert_eq!(label(&dolby), "Dolby Digital Plus + Dolby Atmos");

        dolby.eac3_active = false;
        assert_eq!(label(&dolby), "Dolby TrueHD");
        dolby.truehd.stream.spatial_labels = Some(RVec::new());
        assert_eq!(label(&dolby), "Dolby TrueHD + Dolby Atmos");
    }

    #[test]
    fn failed_legacy_ac3_core_becomes_silence_in_decoder_channel_order() {
        // 44.1 kHz frmsizecod=29 header (1672-byte frame) handed over two
        // bytes short: the core decoder rejects it, and the access unit must
        // still advance the stream by one frame of silence whose channel list
        // is the one decoded frames carry (fullband order, then LFE) — not a
        // second, differently ordered list that would make the renderer
        // replan the bed twice around every dropped frame.
        let mut frame = vec![0u8; 1670];
        frame[..7].copy_from_slice(&[0x0B, 0x77, 0x00, 0x00, 0x5D, 0x40, 0xE1]);
        let mut bridge = TestBridge::new(false);
        let mut result = RPushResult {
            frames: RVec::new(),
            error_message: RString::new(),
            did_reset: false,
        };
        let mut temporary_silence_pushed = false;

        bridge
            .dolby
            .eac3
            .process_access_unit(
                &mut bridge.dolby.common,
                &mut bridge.shared,
                &frame,
                &mut result,
                &mut temporary_silence_pushed,
            )
            .expect("a failed core is not a pipeline error");

        assert!(result.error_message.is_empty(), "{}", result.error_message);
        assert!(!result.did_reset);
        assert_eq!(bridge.dolby.eac3.diag_stats.ac3_core_decode_failures, 1);
        assert_eq!(bridge.dolby.eac3.diag_stats.legacy_ac3_frames, 1);
        assert_eq!(bridge.dolby.eac3.total_samples, 1536);
        assert_eq!(result.frames.len(), 1);
        let silence = &result.frames[0];
        assert_eq!(silence.sampling_frequency, 44_100);
        assert_eq!(silence.sample_count, 1536);
        assert_eq!(silence.channel_count, 6);
        assert_eq!(
            silence.channel_labels.as_slice(),
            &[
                RChannelLabel::L,
                RChannelLabel::C,
                RChannelLabel::R,
                RChannelLabel::Ls,
                RChannelLabel::Rs,
                RChannelLabel::LFE,
            ]
        );
        assert_eq!(silence.pcm.len(), 1536 * 6);
        assert!(silence.pcm.iter().all(|sample| *sample == 0));
        assert!(silence.metadata.is_empty());
    }

    /// The two codecs share one dialogue level: a frame that states none goes
    /// out with the last one known, whichever codec stated it, and across a
    /// reset.
    #[test]
    fn a_frame_without_a_dialogue_level_takes_the_last_one_of_either_codec() {
        let mut bridge = TestBridge::new(false);
        let truehd = bridge.push_packet(
            RSlice::from_slice(truehd::process::EXAMPLE_DATA),
            RInputTransport::Raw,
            0,
        );
        let stated: Option<i8> = truehd.frames[0].dialogue_level.into();
        assert!(stated.is_some());

        // An AC-3 core that does not decode: silence, which states no level.
        let mut frame = vec![0u8; 1670];
        frame[..7].copy_from_slice(&[0x0B, 0x77, 0x00, 0x00, 0x5D, 0x40, 0xE1]);
        for _ in 0..2 {
            let mut result = RPushResult {
                frames: RVec::new(),
                error_message: RString::new(),
                did_reset: false,
            };
            let _ = bridge
                .dolby
                .push_raw_eac3(&mut bridge.shared, &frame, &mut result);
            let _ = bridge
                .dolby
                .push_raw_eac3(&mut bridge.shared, &frame, &mut result);
            let silence = result.frames.first().expect("silence for the core");
            assert_eq!(Option::<i8>::from(silence.dialogue_level), stated);
            bridge.dolby.reset(&bridge.shared);
        }
    }

    /// A stream of AC-3 cores that do not decode plays silence for each and
    /// is counted, not logged on every frame; a reset starts the count over.
    #[test]
    fn failed_legacy_ac3_cores_are_counted_across_frames() {
        let mut frame = vec![0u8; 1670];
        frame[..7].copy_from_slice(&[0x0B, 0x77, 0x00, 0x00, 0x5D, 0x40, 0xE1]);
        let mut bridge = TestBridge::new(false);
        for failures in 1..=20 {
            let mut result = RPushResult {
                frames: RVec::new(),
                error_message: RString::new(),
                did_reset: false,
            };
            let mut temporary_silence_pushed = false;
            bridge
                .dolby
                .eac3
                .process_access_unit(
                    &mut bridge.dolby.common,
                    &mut bridge.shared,
                    &frame,
                    &mut result,
                    &mut temporary_silence_pushed,
                )
                .expect("a failed core is not a pipeline error");
            assert_eq!(result.frames.len(), 1);
            assert_eq!(
                bridge.dolby.eac3.warnings.ac3_core_decode_failures.count(),
                failures
            );
        }
        bridge.dolby.reset(&bridge.shared);
        assert_eq!(
            bridge.dolby.eac3.warnings.ac3_core_decode_failures.count(),
            0
        );
        assert_eq!(bridge.dolby.eac3.diag_stats.ac3_core_decode_failures, 20);
    }

    #[test]
    fn truehd_resumes_at_the_next_buffered_major_sync_after_decode_failure() {
        let data = &truehd::process::EXAMPLE_DATA[16..];
        let first = (u16::from_be_bytes([data[0], data[1]]) & 0x0fff) as usize * 2;
        let (major, dependent) = data.split_at(first);
        let push = |b: &mut TestBridge, bytes: &[u8]| {
            b.push_packet(RSlice::from_slice(bytes), RInputTransport::Raw, 0)
        };
        let expected = push(&mut TestBridge::new(false), data);
        assert_eq!(expected.frames.len(), 2);

        for (strict, split, parse_error) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (false, true, true),
        ] {
            let mut b = TestBridge::new(strict);
            let start = push(&mut b, major);
            assert_eq!(start.frames.len(), 1, "{}", start.error_message);
            // Losing only decoder state lets the parser read the dependent
            // unit. Losing parser state exercises the earlier failure path.
            if parse_error {
                b.dolby.truehd.stream.parser.reset_for_next_major_sync();
            } else {
                b.dolby.truehd.stream.decoder.reset_for_next_major_sync();
            }
            let result = if split {
                let failed = push(&mut b, dependent);
                assert_eq!(failed.frames.len(), 1);
                assert!(failed.frames[0].pcm.iter().all(|&x| x == 0));
                assert!(b.dolby.truehd.stream.recovering_until_major_sync);
                push(&mut b, &[dependent, data].concat())
            } else {
                push(&mut b, &[dependent, dependent, data].concat())
            };
            if strict {
                assert!(result.did_reset);
                assert!(result.error_message.starts_with("Decode error"));
                assert!(result.frames.is_empty());
            } else {
                assert!(!result.did_reset);
                assert!(result.error_message.is_empty());
                let gaps = if split { 1 } else { 2 };
                assert_eq!(result.frames.len(), gaps + expected.frames.len());
                assert_eq!(
                    b.shared.total_samples,
                    5 * u64::from(start.frames[0].sample_count)
                );
                for gap in &result.frames[..gaps] {
                    assert_eq!(gap.channel_labels, start.frames[0].channel_labels);
                    assert_eq!(gap.pcm.len(), start.frames[0].pcm.len());
                    assert!(gap.pcm.iter().all(|&x| x == 0));
                    assert!(gap.metadata.is_empty());
                }
                for (got, want) in result.frames[gaps..].iter().zip(expected.frames.iter()) {
                    assert_eq!(got.pcm, want.pcm);
                    assert_eq!(got.channel_labels, want.channel_labels);
                    assert_eq!(got.sample_count, want.sample_count);
                }
                assert!(!b.dolby.truehd.stream.recovering_until_major_sync);
            }
        }
    }

    /// The presentations asked of the TrueHD parser follow the DRC mode, and a
    /// mode set in mid-stream reaches the parser at the next major sync, where
    /// every substream can be taken up, with the frames a bridge in that mode
    /// from the start hands out.
    #[test]
    fn truehd_presentations_follow_the_drc_mode_at_a_major_sync() {
        use crate::truehd_pipeline::required_presentations;

        // The DRC log asks for every presentation whatever the mode.
        if crate::logging::drc_diag_log_enabled() {
            return;
        }

        assert_eq!(
            required_presentations(2, DrcMode::Off),
            [false, false, true, false]
        );
        assert_eq!(
            required_presentations(2, DrcMode::Standard),
            [false, false, true, false]
        );
        assert_eq!(
            required_presentations(2, DrcMode::Heavy),
            [true, true, true, false]
        );

        // One major sync and one access unit after it, four times over.
        let unit = truehd::process::EXAMPLE_DATA;
        let push = |bridge: &mut TestBridge, copies: usize| {
            let bytes = unit.repeat(copies);
            let result = bridge.push_packet(RSlice::from_slice(&bytes), RInputTransport::Raw, 0);

            assert!(result.error_message.is_empty(), "{}", result.error_message);
            assert!(!result.did_reset);
            result
                .frames
                .into_iter()
                .map(|f| (f.pcm.to_vec(), f.drc_gain.to_bits(), f.drc_ramp_duration))
                .collect::<Vec<_>>()
        };

        let mut heavy = TestBridge::new(false);
        heavy.configure("input_codec".into(), "truehd".into());
        assert!(heavy.set_drc_mode("heavy/RF".into()));
        let mut expected = push(&mut heavy, 1);
        expected.extend(push(&mut heavy, 3));
        assert!(!heavy.dolby.truehd.stream.presentations_stale);

        let mut bridge = TestBridge::new(false);
        bridge.configure("input_codec".into(), "truehd".into());
        let mut frames = push(&mut bridge, 1);
        assert!(!bridge.dolby.truehd.stream.presentations_stale);

        // Nothing is asked of the parser between two major syncs.
        assert!(bridge.set_drc_mode("standard/line".into()));
        assert!(!bridge.dolby.truehd.stream.presentations_stale);
        assert!(bridge.set_drc_mode("heavy/RF".into()));
        assert!(bridge.dolby.truehd.stream.presentations_stale);

        frames.extend(push(&mut bridge, 3));
        assert!(!bridge.dolby.truehd.stream.presentations_stale);

        assert!(frames.len() >= 6, "{} frames", frames.len());
        assert_eq!(frames.len(), expected.len());
        for (i, (frame, expected)) in frames.iter().zip(&expected).enumerate() {
            assert_eq!(frame.0, expected.0, "samples of frame {i}");
        }
        // From the major sync after the mode was set, the gains too.
        assert_eq!(frames[4..], expected[4..]);
    }

    /// A major-sync access unit sent twice: the copy restates the output time
    /// of the access unit before it, as the first access unit of a clip does
    /// on a title that branches between clips. Its samples are not played and
    /// the clock does not count them, so what comes out, and where the clock
    /// stands, is what the stream without the copy gives.
    #[test]
    fn an_access_unit_that_restates_the_previous_output_time_is_not_played() {
        // `EXAMPLE_DATA` is a 16-byte timestamp, a major-sync access unit and
        // one access unit after it.
        let data = truehd::process::EXAMPLE_DATA;
        let length =
            |at: usize| (u16::from_be_bytes([data[at], data[at + 1]]) & 0x0FFF) as usize * 2;
        let sync = &data[16..16 + length(16)];
        let next = &data[16 + sync.len()..];
        assert_eq!(next.len(), length(16 + sync.len()));

        let run = |units: &[&[u8]]| {
            let mut bridge = TestBridge::new(false);
            bridge.configure("input_codec".into(), "truehd".into());
            let bytes = units.concat();
            let result = bridge.push_packet(RSlice::from_slice(&bytes), RInputTransport::Raw, 0);
            assert!(result.error_message.is_empty(), "{}", result.error_message);
            assert!(!result.did_reset);
            let frames: Vec<_> = result.frames.iter().map(|f| f.pcm.to_vec()).collect();
            (frames, bridge.shared.total_samples)
        };

        let clean = run(&[sync, next, sync, next, sync, next]);
        let overlapped = run(&[sync, sync, next, sync, next, sync, next]);

        assert!(clean.0.len() >= 4, "{} frames", clean.0.len());
        assert_eq!(overlapped.0, clean.0, "the copy's samples are not played");
        assert_eq!(overlapped.1, clean.1, "nor counted on the clock");
    }

    fn synthetic_unit(value: i32) -> truehd::process::decode::DecodedAccessUnit {
        let mut row = [0; 16];
        row[..2].fill(value);
        truehd::process::decode::DecodedAccessUnit {
            sampling_frequency: 48000,
            sample_length: 40,
            channel_count: 2,
            pcm_data: vec![row; 40],
            ..Default::default()
        }
    }

    fn rows_of(unit: &truehd::process::decode::DecodedAccessUnit) -> Vec<conceal::Row> {
        unit.pcm_data[..unit.sample_length].to_vec()
    }

    fn samples_of(rows: &[conceal::Row]) -> Vec<i32> {
        rows.iter().flat_map(|r| r[..2].to_vec()).collect()
    }

    /// What the stream's timing says of an access unit decides where it goes:
    /// one that overlaps the previous one is not played even when its samples
    /// differ (separate encodes of the same time), and the time a remux dropped
    /// ahead of one goes out interpolated from both sides, in its layout,
    /// opening the new layout it announces.
    #[test]
    fn the_bridge_keeps_to_the_timeline_the_stream_states() {
        use crate::truehd_pipeline::place_decoded_for_test;
        use truehd::process::decode::DecodedAccessUnit;

        let overlap = DecodedAccessUnit {
            is_duplicate: true,
            ..synthetic_unit(2)
        };
        let after_gap = DecodedAccessUnit {
            gap_before: 80,
            substream_info_changed: true,
            ..synthetic_unit(3)
        };

        let mut bridge = TestBridge::new(false);
        let mut frames = Vec::new();
        for mut decoded in [
            synthetic_unit(1),
            overlap.clone(),
            after_gap.clone(),
            synthetic_unit(4),
        ] {
            frames.extend(place_decoded_for_test(
                &mut bridge.dolby,
                &mut bridge.shared,
                &mut decoded,
                false,
            ));
        }

        // The fill joins both sides by itself: the overlap leaves nothing to
        // even out after it.
        let mut reference = conceal::Concealer::default();
        reference.push(&rows_of(&synthetic_unit(1)), 2);
        reference.note_overlap(&rows_of(&overlap), 2);
        let mut fill = vec![[0; conceal::MAX_CHANNELS]; 80];
        reference.fill(&mut fill, &rows_of(&after_gap), 2);

        let pcm: Vec<i32> = frames.iter().flat_map(|f| f.pcm.iter().copied()).collect();
        let mut expected = vec![1; 80];
        expected.extend(samples_of(&fill));
        expected.extend(vec![3; 80]);
        expected.extend(vec![4; 80]);
        assert_eq!(pcm, expected);
        assert!(
            fill.iter().all(|r| (1..=3).contains(&r[0])),
            "between both sides"
        );
        // 40 + 80 filled + 40 + 40: the overlap adds nothing.
        assert_eq!(bridge.shared.total_samples, 200);

        // unit(1), two frames of fill, unit(3), unit(4).
        let new_segment: Vec<bool> = frames.iter().map(|f| f.is_new_segment).collect();
        assert_eq!(new_segment, [false, true, false, false, false]);
        assert!(frames.iter().all(|f| f.channel_count == 2));
    }

    /// A payload of one LFE bed object and one dynamic object, its update
    /// `32 x factor` samples after the access unit's start.
    fn update_payload(factor: u8) -> truehd::structs::oamd::ObjectAudioMetadataPayload {
        use truehd::structs::oamd::{
            BedAssignment, BlockUpdateInfo, MDUpdateInfo, ObjectAudioMetadataPayload,
            ObjectElement, ObjectInfoBlock, ProgramAssignment,
        };

        let bed = ObjectInfoBlock {
            b_object_in_bed_or_isf: true,
            ..Default::default()
        };
        ObjectAudioMetadataPayload {
            object_count: 2,
            program_assignment: ProgramAssignment {
                bed_assignment: vec![BedAssignment::with_lfe_only()],
                ..Default::default()
            },
            object_element: Some(ObjectElement {
                md_update_info: MDUpdateInfo {
                    num_obj_info_blocks: 1,
                    block_update_info: vec![BlockUpdateInfo {
                        block_offset_factor_bits: factor,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                object_data: vec![vec![bed], vec![ObjectInfoBlock::default()]],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// `synthetic_unit(1)` of `length` samples, with the updates of `factors`.
    fn unit_with_updates(
        length: usize,
        factors: &[u8],
    ) -> truehd::process::decode::DecodedAccessUnit {
        truehd::process::decode::DecodedAccessUnit {
            sample_length: length,
            oamd: factors.iter().map(|&f| update_payload(f)).collect(),
            ..synthetic_unit(1)
        }
    }

    /// The updates each frame comes with, as (first sample of the frame, sample
    /// of the update), for units placed in turn, some of them after a branch.
    fn updates_of(
        units: impl IntoIterator<Item = (truehd::process::decode::DecodedAccessUnit, bool)>,
    ) -> Vec<(u64, u64)> {
        let mut bridge = TestBridge::new(false);
        let mut updates = Vec::new();
        let mut start = 0;
        for (mut decoded, after_branch) in units {
            for frame in crate::truehd_pipeline::place_decoded_for_test(
                &mut bridge.dolby,
                &mut bridge.shared,
                &mut decoded,
                after_branch,
            ) {
                for meta in &frame.metadata {
                    assert_eq!(meta.sample_pos, start);
                    updates.extend(meta.events.iter().map(|event| (start, event.sample_pos)));
                }
                start += u64::from(frame.sample_count);
            }
        }
        updates
    }

    /// The updates of a dropped access unit are dated from the time it restates,
    /// not from the frame they go out with, and one whose time has passed is due
    /// on that frame's first sample.
    #[test]
    fn a_dropped_access_units_updates_keep_their_time() {
        use truehd::process::decode::DecodedAccessUnit;

        // The dropped unit restates samples 40..80; the frame after it is 80..120.
        for (factor, frame, at) in [(0, 80, 80), (1, 80, 80), (2, 80, 104), (63, 2040, 2056)] {
            let overlap = DecodedAccessUnit {
                is_duplicate: true,
                ..unit_with_updates(40, &[factor])
            };
            let mut units = vec![unit_with_updates(40, &[]); 60];
            units[2] = overlap;
            assert_eq!(
                updates_of(units.into_iter().map(|unit| (unit, false))),
                [(frame, at)],
                "factor {factor}"
            );
        }
    }

    /// A terminator can trim either access unit of an overlap: the dropped one
    /// starts where the one before it did, whatever its own length.
    #[test]
    fn a_dropped_access_unit_starts_with_the_one_before_it() {
        use truehd::process::decode::DecodedAccessUnit;

        for (kept, dropped, expected) in [(20, 40, 72), (40, 20, 80)] {
            let overlap = DecodedAccessUnit {
                is_duplicate: true,
                ..unit_with_updates(dropped, &[1])
            };
            let units = [
                unit_with_updates(40, &[]),
                unit_with_updates(kept, &[]),
                overlap,
                unit_with_updates(40, &[]),
            ];
            let frame = 40 + kept as u64;
            assert_eq!(
                updates_of(units.map(|unit| (unit, false))),
                [(frame, expected)],
                "{kept} then {dropped}"
            );
        }
    }

    /// An update dated past its access unit goes out with the frame that plays
    /// its sample, in time order, frames filling a gap included. A date a second
    /// or more ahead is not waited for.
    #[test]
    fn a_later_update_goes_out_with_the_frame_that_plays_it() {
        use truehd::process::decode::DecodedAccessUnit;

        let units = [
            unit_with_updates(40, &[3, 0, 2, 5]),
            unit_with_updates(40, &[1]),
            DecodedAccessUnit {
                gap_before: 80,
                ..unit_with_updates(40, &[0])
            },
        ];
        assert_eq!(
            updates_of(units.map(|unit| (unit, false))),
            [(0, 0), (40, 64), (40, 72), (80, 96), (160, 160), (160, 160)]
        );

        let mut far = unit_with_updates(40, &[0]);
        far.oamd[0].evo_sample_offset = 48_000;
        assert_eq!(updates_of([(far, false)]), [(0, 48_000)]);
    }

    /// A gap held after damage plays the updates due in it.
    #[test]
    fn a_held_gap_brings_the_updates_due_in_it() {
        let mut bridge = TestBridge::new(false);
        bridge.configure("input_codec".into(), "truehd".into());
        let data = truehd::process::EXAMPLE_DATA;
        let good = bridge.push_packet(RSlice::from_slice(data), RInputTransport::Raw, 0);
        assert!(!good.frames.is_empty());

        let start = bridge.shared.total_samples;
        hold_update(&mut bridge, start + 8);
        bridge.dolby.truehd.stream.recovering_until_major_sync = true;
        let length = (u16::from_be_bytes([data[16], data[17]]) & 0x0FFF) as usize * 2;
        let next = &data[16 + length..];
        let gap = bridge.push_packet(RSlice::from_slice(next), RInputTransport::Raw, 0);
        let events: Vec<(u64, u64)> = gap
            .frames
            .iter()
            .flat_map(|frame| &frame.metadata)
            .map(|meta| (meta.sample_pos, meta.events[0].sample_pos))
            .collect();
        assert_eq!(events, [(start, start + 8)]);
    }

    /// What the outgoing stream states for time past a splice is dropped with
    /// that time: it would undo what the incoming stream states.
    #[test]
    fn a_splice_drops_the_outgoing_updates_past_it() {
        use truehd::process::decode::DecodedAccessUnit;

        let outgoing = || unit_with_updates(40, &[2]);
        let incoming = || unit_with_updates(40, &[0]);

        let overlap = DecodedAccessUnit {
            is_duplicate: true,
            ..incoming()
        };
        let after_overlap = [outgoing(), overlap, unit_with_updates(40, &[])];
        assert_eq!(
            updates_of(after_overlap.map(|unit| (unit, false))),
            [(40, 40)]
        );

        assert_eq!(
            updates_of([(outgoing(), false), (incoming(), true)]),
            [(40, 40)]
        );

        let new_layout = DecodedAccessUnit {
            substream_info_changed: true,
            ..incoming()
        };
        assert_eq!(
            updates_of([(outgoing(), false), (new_layout, false)]),
            [(40, 40)]
        );

        // No splice: both are played.
        assert_eq!(
            updates_of([(outgoing(), false), (incoming(), false)]),
            [(40, 64), (40, 40)]
        );
    }

    /// The frame after an overlap can be one that fills a gap: the dropped access
    /// unit's metadata goes out with it, and its updates when they are due.
    #[test]
    fn a_dropped_access_units_updates_reach_a_filled_gap() {
        use truehd::process::decode::DecodedAccessUnit;

        let overlap = || DecodedAccessUnit {
            is_duplicate: true,
            ..unit_with_updates(40, &[0, 2, 4])
        };
        let after_gap = || DecodedAccessUnit {
            gap_before: 80,
            ..unit_with_updates(40, &[0])
        };
        // The overlap restates 0..40, the fill is 40..120. At a branch, the
        // outgoing stream still has the fill, and nothing from 120 on.
        let filled = [(40, 40), (40, 64), (120, 120)];
        for (after_branch, late) in [(false, Some((120, 128))), (true, None)] {
            let units = [
                (unit_with_updates(40, &[]), false),
                (overlap(), false),
                (after_gap(), after_branch),
            ];
            let mut expected = filled.to_vec();
            if let Some(late) = late {
                expected.insert(2, late);
            }
            assert_eq!(updates_of(units), expected, "branch {after_branch}");
        }
    }

    /// The access unit after an overlap can fail to decode: the gap held in its
    /// place brings the dropped one's metadata, in the layout that one announced.
    #[test]
    fn a_dropped_access_units_metadata_reaches_a_held_gap() {
        use truehd::process::decode::DecodedAccessUnit;

        let data = truehd::process::EXAMPLE_DATA;
        let length = (u16::from_be_bytes([data[16], data[17]]) & 0x0FFF) as usize * 2;
        let mut damaged = data[16 + length..].to_vec();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 0xFF;

        for new_layout in [false, true] {
            let mut bridge = TestBridge::new(false);
            bridge.configure("input_codec".into(), "truehd".into());
            let good = bridge.push_packet(RSlice::from_slice(data), RInputTransport::Raw, 0);
            assert!(!good.frames.is_empty());

            // The overlap restates the 40 samples before `start`.
            let start = bridge.shared.total_samples;
            let mut overlap = DecodedAccessUnit {
                is_duplicate: true,
                substream_info_changed: new_layout,
                ..unit_with_updates(40, &[2])
            };
            let dropped = crate::truehd_pipeline::place_decoded_for_test(
                &mut bridge.dolby,
                &mut bridge.shared,
                &mut overlap,
                false,
            );
            assert!(dropped.is_empty());

            let gap = bridge.push_packet(RSlice::from_slice(&damaged), RInputTransport::Raw, 0);
            assert!(bridge.dolby.truehd.stream.recovering_until_major_sync);
            assert_eq!(gap.frames.len(), 1);
            let frame = &gap.frames[0];
            assert!(frame.pcm.iter().all(|&sample| sample == 0));
            assert_eq!(frame.is_new_segment, new_layout);
            assert_eq!(frame.channel_count, 2);
            assert_eq!(
                frame.channel_labels.to_vec(),
                [RChannelLabel::LFE, RChannelLabel::Object]
            );
            assert_eq!(frame.metadata.len(), 2);
            assert_eq!(frame.metadata[0].object_channels.len(), 1);
            assert_eq!(frame.metadata[0].channel_gains.len(), 1);
            assert_eq!(frame.metadata[1].events[0].sample_pos, start + 24);
            assert!(frame.metadata.iter().all(|meta| meta.sample_pos == start));
        }
    }

    /// The major-sync access unit of `EXAMPLE_DATA`, `sync`, stating another
    /// `extended_substream_info`, its CRC to match.
    fn in_another_layout(sync: &[u8]) -> Vec<u8> {
        let mut unit = sync.to_vec();
        unit[20] ^= 0x01;
        let crc = unit[4..28].iter().fold(0u16, |crc, &byte| {
            (0..8).fold(crc ^ (u16::from(byte) << 8), |crc, _| {
                (crc << 1) ^ if crc & 0x8000 != 0 { 0x2D } else { 0 }
            })
        });
        let crc = crc ^ u16::from_be_bytes([unit[28], unit[29]]);
        unit[30..32].copy_from_slice(&crc.to_be_bytes());
        unit
    }

    /// That access unit with residuals that parse, parity and CRC to match, but
    /// saturate the decoder.
    fn undecodable(sync: &[u8]) -> Vec<u8> {
        let mut unit = sync.to_vec();
        unit[65] = 0xF1;
        unit[76] = 0xB2;
        unit[82] = 0x78;
        unit[83] = 0xA3;
        unit
    }

    /// A stream can resume in another layout after a loss. That is announced as it
    /// is without a loss, and the updates of the layout before it go no further;
    /// in the same layout, they do, unless the access unit lost stated another.
    #[test]
    fn a_layout_change_is_found_across_a_loss() {
        let data = truehd::process::EXAMPLE_DATA;
        let length = (u16::from_be_bytes([data[16], data[17]]) & 0x0FFF) as usize * 2;
        let (sync, next) = data[16..].split_at(length);
        let other = &in_another_layout(sync)[..];
        let mut unreadable = next.to_vec();
        let middle = unreadable.len() / 2;
        unreadable[middle] ^= 0xFF;
        // Major syncs that read, ahead of a substream that does not.
        let cut_short = |unit: &[u8]| {
            let mut unit = unit.to_vec();
            *unit.last_mut().unwrap() ^= 0xFF;
            unit
        };
        // One that does not read states nothing.
        let mut garbled = sync.to_vec();
        garbled[20] ^= 0x01;

        for (lost, resumed, changed, held_after_loss) in [
            (&unreadable[..], sync, false, true),
            (&unreadable[..], other, true, true),
            (&undecodable(sync)[..], sync, false, true),
            (&undecodable(sync)[..], other, true, true),
            (&cut_short(sync)[..], sync, false, true),
            (&garbled[..], sync, false, true),
            // The change is announced by the access unit that is lost.
            (&cut_short(other)[..], other, true, false),
            (&cut_short(other)[..], sync, false, false),
            (&undecodable(other)[..], other, true, false),
            (&undecodable(other)[..], sync, false, false),
        ] {
            let mut bridge = TestBridge::new(false);
            bridge.configure("input_codec".into(), "truehd".into());
            let push = |bridge: &mut TestBridge, unit: &[u8]| {
                let result = bridge.push_packet(RSlice::from_slice(unit), RInputTransport::Raw, 0);
                assert_eq!(result.frames.len(), 1);
                result.frames[0].is_new_segment
            };
            assert!(!push(&mut bridge, sync));
            assert!(!push(&mut bridge, next));
            hold_update(&mut bridge, 1 << 20);

            assert!(!push(&mut bridge, lost));
            assert!(bridge.dolby.truehd.stream.recovering_until_major_sync);
            assert_eq!(
                bridge.dolby.truehd.stream.held.has_updates(),
                held_after_loss
            );

            assert_eq!(push(&mut bridge, resumed), changed);
            assert!(!bridge.dolby.truehd.stream.recovering_until_major_sync);
            assert_eq!(
                bridge.dolby.truehd.stream.held.has_updates(),
                held_after_loss && !changed
            );
        }
    }

    /// The access unit a seamless branch starts with can fail to parse, past the
    /// restart header that shows the branch, or to decode. The outgoing stream ends
    /// there all the same: none of its updates reach the gap or what follows. At a
    /// jump that is no seamless branch they do.
    #[test]
    fn a_branch_in_a_lost_access_unit_drops_the_held_updates() {
        let data = truehd::process::EXAMPLE_DATA;
        let length = (u16::from_be_bytes([data[16], data[17]]) & 0x0FFF) as usize * 2;
        let (sync, next) = data[16..].split_at(length);
        let mut unreadable = sync.to_vec();
        *unreadable.last_mut().unwrap() ^= 0xFF;

        for lost in [unreadable, undecodable(sync)] {
            for (arrival, seamless) in [(0xFFAC, false), (0xFFD0, true)] {
                let mut bridge = TestBridge::new(false);
                bridge.configure("input_codec".into(), "truehd".into());
                let push = |bridge: &mut TestBridge, unit: &[u8]| {
                    let result =
                        bridge.push_packet(RSlice::from_slice(unit), RInputTransport::Raw, 0);
                    assert_eq!(result.frames.len(), 1);
                    let frame = &result.frames[0];
                    frame
                        .metadata
                        .iter()
                        .map(|meta| (meta.sample_pos, meta.events[0].sample_pos))
                        .collect::<Vec<_>>()
                };
                push(&mut bridge, sync);
                push(&mut bridge, next);
                hold_update(&mut bridge, 104);
                hold_update(&mut bridge, 136);

                let in_gap = push(&mut bridge, &arriving_at(&lost, arrival));
                assert!(bridge.dolby.truehd.stream.recovering_until_major_sync);
                let resumed = push(&mut bridge, sync);
                assert!(!bridge.dolby.truehd.stream.recovering_until_major_sync);
                if seamless {
                    assert!(in_gap.is_empty() && resumed.is_empty());
                } else {
                    assert_eq!((in_gap, resumed), (vec![(80, 104)], vec![(120, 136)]));
                }
            }
        }
    }

    /// Holds one object update for sample `at`, as a payload dated there would.
    fn hold_update(bridge: &mut TestBridge, at: u64) {
        let mut meta = bridge_api::RMetadataFrame {
            events: vec![bridge_api::REvent {
                id: 10,
                sample_pos: at,
                has_pos: false,
                pos: [0.0; 3],
                gain_db: 0,
                size: [0.0; 3],
                ramp_duration: 0,
            }]
            .into(),
            object_channels: Default::default(),
            channel_gains: Default::default(),
            name_updates: Default::default(),
            sample_pos: 0,
            ramp_duration: 0,
        };
        bridge
            .dolby
            .truehd
            .stream
            .held
            .hold_from(0, u64::MAX, &mut meta);
        assert!(meta.events.is_empty());
    }

    /// `unit` with `arrival` for its input timing, and its check nibble to match.
    fn arriving_at(unit: &[u8], arrival: u16) -> Vec<u8> {
        let mut unit = unit.to_vec();
        let changed = u16::from_be_bytes([unit[2], unit[3]]) ^ arrival;
        unit[2..4].copy_from_slice(&arrival.to_be_bytes());
        let nibble = (0..4).fold(0, |x, i| x ^ (changed >> (4 * i)) & 0xF);
        unit[0] ^= (nibble as u8) << 4;
        unit
    }

    /// The seamless branch the parser finds in the stream is what drops the held
    /// updates. An access unit that follows on leaves them, and so does a jump
    /// that is no seamless branch, as lost access units make.
    #[test]
    fn a_branch_in_the_stream_drops_the_held_updates() {
        let data = truehd::process::EXAMPLE_DATA;
        let length = (u16::from_be_bytes([data[16], data[17]]) & 0x0FFF) as usize * 2;
        let (sync, next) = data[16..].split_at(length);

        // `sync` again restarts the output clock two access units back. As it
        // stands it arrives too early for a seamless branch; at 0xFFD0 it does not.
        for (arrival, seamless) in [(0xFFAC, false), (0xFFD0, true)] {
            let mut bridge = TestBridge::new(false);
            bridge.configure("input_codec".into(), "truehd".into());
            let push = |bridge: &mut TestBridge, unit: &[u8]| {
                let result = bridge.push_packet(RSlice::from_slice(unit), RInputTransport::Raw, 0);
                assert!(result.error_message.is_empty(), "{}", result.error_message);
                assert_eq!(result.frames.len(), 1);
            };
            push(&mut bridge, sync);
            hold_update(&mut bridge, 1 << 20);
            push(&mut bridge, next);
            assert!(bridge.dolby.truehd.stream.held.has_updates());
            push(&mut bridge, &arriving_at(sync, arrival));
            let branches = bridge.dolby.truehd.stream.parser.branches();
            assert_eq!(branches.len(), 1);
            assert_eq!(branches[0].is_valid(), seamless);
            assert_eq!(bridge.dolby.truehd.stream.held.has_updates(), !seamless);
        }
    }

    /// The frame after an overlap follows on from the rendering that was
    /// dropped: it starts where the kept one ended and eases into its own.
    #[test]
    fn the_frame_after_an_overlap_starts_where_the_kept_rendering_ended() {
        use crate::truehd_pipeline::place_decoded_for_test;
        use truehd::process::decode::DecodedAccessUnit;

        let overlap = DecodedAccessUnit {
            is_duplicate: true,
            ..synthetic_unit(2)
        };
        let mut bridge = TestBridge::new(false);
        let mut frames = Vec::new();
        for mut decoded in [synthetic_unit(1), overlap.clone(), synthetic_unit(3)] {
            frames.extend(place_decoded_for_test(
                &mut bridge.dolby,
                &mut bridge.shared,
                &mut decoded,
                false,
            ));
        }

        let mut reference = conceal::Concealer::default();
        reference.push(&rows_of(&synthetic_unit(1)), 2);
        reference.note_overlap(&rows_of(&overlap), 2);
        let mut after = rows_of(&synthetic_unit(3));
        reference.smooth(&mut after, 2);

        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].pcm.to_vec(), samples_of(&after));
        assert_eq!(
            frames[1].pcm[0], 2,
            "next to the kept 1, as the dropped 2 was"
        );
        assert_eq!(*frames[1].pcm.last().unwrap(), 3, "and into its own 3");
    }
}

/// The two raw-transport codecs of the Dolby family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DolbyCodec {
    TrueHd,
    /// E-AC-3, and AC-3 frames among or instead of them.
    Eac3,
}

/// The TrueHD (FBA) and MLP (FBB) major sync words, four bytes into the
/// access unit that carries one.
const MAJOR_SYNC_PREFIX: [u8; 3] = [0xF8, 0x72, 0x6F];

impl FamilyPipeline for DolbyPipeline {
    type Codec = DolbyCodec;
    const INPUT_CODECS: &'static [&'static str] = &["truehd", "mlp", "eac3", "ac3", "ec3", "e-ac3"];

    fn probe_raw(data: &[u8]) -> bridge_api::RProbe {
        crate::probe::probe_raw(data)
    }

    fn new(shared: &SharedState) -> Self {
        DolbyPipeline::new(shared)
    }

    fn input_codec(name: &str) -> Option<DolbyCodec> {
        match name {
            "truehd" | "mlp" => Some(DolbyCodec::TrueHd),
            "eac3" | "ec3" | "e-ac3" | "ac3" => Some(DolbyCodec::Eac3),
            _ => None,
        }
    }

    /// A major sync four bytes in is TrueHD (or MLP); the E-AC-3 / AC-3 sync
    /// word at the first byte, in either byte order, is E-AC-3.
    fn sniff(data: &[u8]) -> Option<DolbyCodec> {
        if data.len() >= 8 && data[4..7] == MAJOR_SYNC_PREFIX && matches!(data[7], 0xBA | 0xBB) {
            return Some(DolbyCodec::TrueHd);
        }
        if data.len() >= 2 && matches!((data[0], data[1]), (0x0B, 0x77) | (0x77, 0x0B)) {
            return Some(DolbyCodec::Eac3);
        }
        None
    }

    /// TrueHD access units without a major sync carry nothing to sniff: an
    /// unrecognised packet is TrueHD's, for that packet only.
    fn unsniffed(&self) -> Option<DolbyCodec> {
        Some(DolbyCodec::TrueHd)
    }

    fn push_raw(
        &mut self,
        codec: Option<DolbyCodec>,
        shared: &mut SharedState,
        data: &[u8],
        out: &mut RPushResult,
    ) -> AfterPush {
        #[cfg(feature = "bridge-perf")]
        self.note_raw_packet(data.len());
        match codec {
            Some(DolbyCodec::Eac3) => self.push_raw_eac3(shared, data, out),
            Some(DolbyCodec::TrueHd) | None => self.push_raw_truehd(shared, data, out),
        }
    }

    fn accepts_data_type(data_type: u8) -> bool {
        DolbyPipeline::accepts_data_type(data_type)
    }

    fn push_iec61937(
        &mut self,
        shared: &mut SharedState,
        data: &[u8],
        data_type: u8,
        out: &mut RPushResult,
    ) -> AfterPush {
        DolbyPipeline::push_iec61937(self, shared, data, data_type, out)
    }

    fn reset(&mut self, shared: &SharedState) {
        DolbyPipeline::reset(self, shared);
    }

    /// What one Dolby input holds across bursts: [`DolbyPipeline::leave`].
    fn leave_stream(&mut self, shared: &mut SharedState, out: &mut RPushResult) -> AfterPush {
        DolbyPipeline::leave(self, shared, out)
    }

    fn configure(&mut self, key: &str, value: &str) -> Option<bool> {
        DolbyPipeline::configure(self, key, value)
    }

    fn is_ready(&self) -> bool {
        DolbyPipeline::is_ready(self)
    }

    fn has_objects(&self) -> bool {
        DolbyPipeline::has_objects(self)
    }

    fn source_family(&self) -> &'static str {
        FAMILY_DOLBY
    }

    fn source_label(&self, label: &mut String) {
        DolbyPipeline::source_label(self, label);
    }

    fn supported_drc_modes() -> RVec<RString> {
        DolbyPipeline::supported_drc_modes()
    }

    fn set_drc_mode(&mut self, mode: &str) -> bool {
        DolbyPipeline::set_drc_mode(self, mode)
    }

    /// Dolby's codecs share the room-cube bed.
    fn source_families(out: &mut RVec<RSourceFamily>) {
        out.push(source_family(FAMILY_DOLBY, "Dolby", "room"));
    }
}

/// A change of IEC 61937 burst type, or of transport, is a change of stream:
/// nothing the last input left held may be stitched to the next one's first
/// bytes. Each case compares what comes out with what the same bursts give
/// without the bytes the old input left behind, and fails when a frame is
/// assembled from two streams.
#[cfg(test)]
mod input_switch {
    use crate::dolby::test_bridge::TestBridge;
    use crate::mat::MAT_START_CODE;
    use crate::shared::AfterPush;
    use abi_stable::std_types::{RSlice, RString, RVec};
    use bridge_api::{RInputTransport, RPushResult};

    /// A real independent E-AC-3 access unit, 2/0, carrying no JOC.
    const EAC3: &[u8] = include_bytes!("../../eac3/tests/data/aht_independent_stereo.bin");
    /// Two real TrueHD access units, the first a major sync.
    const TRUEHD: &[u8] = include_bytes!("../../harletty/tests/fixtures/wide_residual.thd");

    const AC3_TYPE: u8 = 0x01;
    const EAC3_TYPE: u8 = 0x15;
    const MAT_TYPE: u8 = 0x16;

    /// An E-AC-3 / AC-3 burst payload: the length code in bits, then the
    /// frame.
    fn eac3_burst(frame: &[u8]) -> Vec<u8> {
        let mut payload = ((frame.len() * 8) as u16).to_le_bytes().to_vec();
        payload.extend_from_slice(frame);
        payload
    }

    /// A MAT burst payload: the start code, then the TrueHD bytes in 16-bit
    /// little-endian words.
    fn mat_burst(truehd: &[u8]) -> Vec<u8> {
        let mut payload = MAT_START_CODE.to_vec();
        for word in truehd.chunks(2) {
            payload.extend(word.iter().rev());
        }
        payload
    }

    /// The same frame with `strmtyp` set to dependent.
    fn dependent(frame: &[u8]) -> Vec<u8> {
        let mut frame = frame.to_vec();
        frame[2] = (frame[2] & 0x3F) | 0x40;
        frame
    }

    /// One burst. None of these resets the pipeline: a reset would drop
    /// the stale bytes too, and hide what the cases look for.
    fn push(bridge: &mut TestBridge, payload: &[u8], data_type: u8) -> RPushResult {
        let result = bridge.push_packet(
            RSlice::from_slice(payload),
            RInputTransport::Iec61937,
            data_type,
        );
        assert!(
            !result.did_reset,
            "0x{data_type:02X}: {}",
            result.error_message
        );
        result
    }

    /// The stream leaves the family, as a burst of another family or of a
    /// type no family decodes says. Nothing here fails to decode.
    fn leave(bridge: &mut TestBridge) -> RPushResult {
        let mut result = RPushResult {
            frames: RVec::new(),
            error_message: RString::new(),
            did_reset: false,
        };
        let after = bridge.dolby.leave(&mut bridge.shared, &mut result);
        assert!(after == AfterPush::Continue, "{}", result.error_message);
        result
    }

    /// The PCM of every frame the bursts give, in order.
    fn pcm_of(bridge: &mut TestBridge, bursts: &[(&[u8], u8)]) -> Vec<Vec<i32>> {
        let mut pcm = Vec::new();
        for &(payload, data_type) in bursts {
            let result = push(bridge, payload, data_type);
            assert!(result.error_message.is_empty(), "{}", result.error_message);
            pcm.extend(result.frames.iter().map(|frame| frame.pcm.to_vec()));
        }
        pcm
    }

    // Every bridge here is lenient: the TrueHD fixture's residuals are wider
    // than the standard allows, which strict decoding answers with a reset.

    /// Three whole E-AC-3 bursts from a fresh bridge, the reference the
    /// cases below must give after their stale bytes.
    fn three_clean_frames(data_type: u8) -> Vec<Vec<i32>> {
        let burst = eac3_burst(EAC3);
        let mut bridge = TestBridge::new(false);
        let pcm = pcm_of(&mut bridge, &[(burst.as_slice(), data_type); 3]);
        assert_eq!(pcm.len(), 2, "the third frame is held for a dependent");
        pcm
    }

    /// An E-AC-3 frame cut across two bursts with a TrueHD burst between
    /// them: the next E-AC-3 burst starts another frame, and must not be
    /// read as the end of the one cut.
    #[test]
    fn a_truehd_burst_drops_an_eac3_frame_cut_before_it() {
        let burst = eac3_burst(EAC3);
        let mut bridge = TestBridge::new(false);
        assert!(pcm_of(&mut bridge, &[(&burst[..burst.len() / 2], EAC3_TYPE)]).is_empty());
        push(&mut bridge, &mat_burst(TRUEHD), MAT_TYPE);
        assert_eq!(
            pcm_of(&mut bridge, &[(burst.as_slice(), EAC3_TYPE); 3]),
            three_clean_frames(EAC3_TYPE)
        );
    }

    /// Leaving the family emits a held core, a whole frame, on its own: it
    /// takes no dependent from the bursts after.
    #[test]
    fn leaving_the_family_emits_a_held_core() {
        let burst = eac3_burst(EAC3);
        let mut bridge = TestBridge::new(false);
        assert!(push(&mut bridge, &burst, EAC3_TYPE).frames.is_empty());
        let left = leave(&mut bridge);
        assert!(bridge.dolby.eac3.pending_core.is_none());
        // What the core gives on its own: the first frame of two whole
        // bursts.
        let mut reference = TestBridge::new(false);
        let core = pcm_of(&mut reference, &[(burst.as_slice(), EAC3_TYPE); 2]);
        assert_eq!(left.frames.len(), 1);
        assert_eq!(left.frames[0].pcm.to_vec(), core[0]);
        let result = push(&mut bridge, &eac3_burst(&dependent(EAC3)), EAC3_TYPE);
        assert!(result.frames.is_empty());
        assert_eq!(bridge.dolby.eac3.diag_stats.dependent_pair_attempts, 0);
        // Left once, the family emits nothing more.
        assert!(leave(&mut bridge).frames.is_empty());
    }

    /// The same when the stream moves to another family and back.
    #[test]
    fn leaving_the_family_drops_an_eac3_frame_cut_before_it() {
        let burst = eac3_burst(EAC3);
        let mut bridge = TestBridge::new(false);
        assert!(pcm_of(&mut bridge, &[(&burst[..burst.len() / 2], EAC3_TYPE)]).is_empty());
        assert!(leave(&mut bridge).frames.is_empty());
        assert_eq!(
            pcm_of(&mut bridge, &[(burst.as_slice(), EAC3_TYPE); 3]),
            three_clean_frames(EAC3_TYPE)
        );
    }

    /// A frame cut in an AC-3 burst is not finished by an E-AC-3 burst, nor
    /// the reverse. The parser sizes both the same way, so the frame cut
    /// here is E-AC-3 in both directions: only the burst type changes.
    #[test]
    fn a_frame_cut_in_one_burst_type_is_not_finished_by_the_other() {
        let burst = eac3_burst(EAC3);
        for (from, to) in [(AC3_TYPE, EAC3_TYPE), (EAC3_TYPE, AC3_TYPE)] {
            let mut bridge = TestBridge::new(false);
            assert!(pcm_of(&mut bridge, &[(&burst[..burst.len() / 2], from)]).is_empty());
            assert_eq!(
                pcm_of(&mut bridge, &[(burst.as_slice(), to); 3]),
                three_clean_frames(to),
                "0x{from:02X} then 0x{to:02X}"
            );
        }
    }

    /// The head of a raw syncframe too short to size, left at the end of a
    /// burst, is not put in front of a burst of another type.
    #[test]
    fn a_header_fragment_is_dropped_at_a_type_change() {
        let mut with_fragment = EAC3.to_vec();
        with_fragment.extend_from_slice(&EAC3[..5]);
        for (to, between) in [(AC3_TYPE, None), (EAC3_TYPE, Some(MAT_TYPE))] {
            let first = if to == EAC3_TYPE { AC3_TYPE } else { EAC3_TYPE };
            let mut bridge = TestBridge::new(false);
            let mut pcm = pcm_of(&mut bridge, &[(&with_fragment, first)]);
            if let Some(between) = between {
                push(&mut bridge, &mat_burst(TRUEHD), between);
            }
            pcm.extend(pcm_of(&mut bridge, &[(EAC3, to); 2]));

            let mut reference = TestBridge::new(false);
            let mut expected = pcm_of(&mut reference, &[(EAC3, first)]);
            if between.is_some() {
                // The held core goes out here, as it does into the MAT
                // burst's result above; neither is counted.
                leave(&mut reference);
            }
            expected.extend(pcm_of(&mut reference, &[(EAC3, to); 2]));
            assert_eq!(pcm, expected, "0x{first:02X} then 0x{to:02X}");
        }
    }

    /// A core held from AC-3 bursts takes no dependent from E-AC-3 bursts:
    /// it goes out on its own at the change, and the dependent, which has
    /// nothing of its own stream to join, is dropped.
    #[test]
    fn a_core_held_in_one_burst_type_takes_no_dependent_from_the_other() {
        let mut bridge = TestBridge::new(false);
        assert!(
            push(&mut bridge, &eac3_burst(EAC3), AC3_TYPE)
                .frames
                .is_empty()
        );
        assert!(bridge.dolby.eac3.pending_core.is_some());
        let result = push(&mut bridge, &eac3_burst(&dependent(EAC3)), EAC3_TYPE);
        assert_eq!(result.frames.len(), 1, "the core goes out at the change");
        let stats = &bridge.dolby.eac3.diag_stats;
        assert_eq!(stats.dependent_pair_attempts, 0);
        assert_eq!(stats.dependent_frames_dropped, 1);
        assert!(bridge.dolby.eac3.pending_core.is_none());
    }

    /// A core held before a TrueHD burst goes out first, ahead of the
    /// TrueHD frames, and takes no dependent from the E-AC-3 bursts after.
    #[test]
    fn a_truehd_burst_emits_a_held_core_first() {
        let burst = eac3_burst(EAC3);
        let mut bridge = TestBridge::new(false);
        assert!(push(&mut bridge, &burst, EAC3_TYPE).frames.is_empty());
        let truehd = push(&mut bridge, &mat_burst(TRUEHD), MAT_TYPE);
        assert!(bridge.dolby.eac3.pending_core.is_none());
        // What the core gives on its own: the first frame of two whole
        // bursts.
        let mut reference = TestBridge::new(false);
        let core = pcm_of(&mut reference, &[(burst.as_slice(), EAC3_TYPE); 2]);
        assert!(truehd.frames.len() > 1, "the TrueHD frames follow");
        assert_eq!(truehd.frames[0].pcm.to_vec(), core[0]);
        let result = push(&mut bridge, &eac3_burst(&dependent(EAC3)), EAC3_TYPE);
        assert!(result.frames.is_empty());
        let stats = &bridge.dolby.eac3.diag_stats;
        assert_eq!(stats.dependent_pair_attempts, 0);
        assert_eq!(stats.dependent_frames_dropped, 1);
    }

    /// The mirror case for MAT: a TrueHD access unit cut at the end of a MAT
    /// burst is not continued by the next MAT burst once an E-AC-3 burst
    /// came between them. That burst starts at a major sync of its own, which
    /// the extractor must read whole.
    #[test]
    fn an_eac3_burst_drops_a_mat_chunk_cut_before_it() {
        let first_unit = usize::from(u16::from_be_bytes([TRUEHD[0], TRUEHD[1]]) & 0x0FFF) * 2;
        assert!(
            first_unit < TRUEHD.len(),
            "the fixture holds two access units"
        );
        let cut = first_unit + (TRUEHD.len() - first_unit) / 2 & !1;
        let mut bridge = TestBridge::new(false);
        push(&mut bridge, &mat_burst(&TRUEHD[..cut]), MAT_TYPE);
        push(&mut bridge, &eac3_burst(EAC3), EAC3_TYPE);
        let errors = bridge.dolby.truehd.stream.extractor.error_count();
        let frames_before = bridge.dolby.truehd.stream.frame_count;
        push(&mut bridge, &mat_burst(TRUEHD), MAT_TYPE);
        assert_eq!(bridge.dolby.truehd.stream.extractor.error_count(), errors);
        assert!(
            bridge.dolby.truehd.stream.frame_count > frames_before,
            "the burst after the E-AC-3 one decodes"
        );
    }
}
