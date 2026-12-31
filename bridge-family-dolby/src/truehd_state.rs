// SPDX-License-Identifier: Apache-2.0
//! The TrueHD half of the family: the state that codec keeps from one packet
//! to the next, and its two transports. Draining and decoding the access units
//! is `truehd_pipeline`'s.

use abi_stable::std_types::RVec;
use bridge_api::{RChannelLabel, RPushResult};
use decode_session::truehd::LayoutTracker;
#[cfg(feature = "bridge-perf")]
use std::time::Instant;
use truehd::process::decode::{DecodedAccessUnit, Decoder};
use truehd::process::{MAX_PRESENTATIONS, extract::Extractor, parse::Parser};
use truehd::structs::access_unit::AccessUnit;

use crate::dolby::{DolbyCommon, DrcMode};
use crate::logging::bridge_diag_log;
use crate::mat::MatStream;
use crate::metadata::{HeldMetadata, OamdWarnings};
use crate::shared::{AfterPush, SharedState};
use crate::truehd_pipeline::{
    LastShape, configure_parser, process_extractor_input, required_presentations,
};

/// What the TrueHD path keeps between packets: its MAT transport, the units it
/// decodes into, and the stream. The two units are apart from the stream
/// because the drain writes into them while it changes the stream's state.
///
/// Everything large is boxed: see
/// [`DolbyPipeline`](crate::dolby::DolbyPipeline).
pub(crate) struct TrueHdState {
    pub(crate) mat_stream: MatStream,
    /// The access unit every frame is parsed into. Kept from one to the next: a
    /// new one allocates the blocks of each substream and the sample rows of
    /// each block, to free them as soon as the frame is decoded.
    pub(crate) access_unit: Box<AccessUnit>,
    /// The access unit the decoder writes its samples into. Kept from one to the
    /// next: a new one is 10 KiB to build and copy out for every 1/1200 s of
    /// audio, most of it rows the access unit does not use.
    pub(crate) decoded: Box<DecodedAccessUnit>,
    pub(crate) stream: TrueHdStream,
}

/// The TrueHD stream in progress: its decoders, and where it stands.
pub(crate) struct TrueHdStream {
    pub(crate) extractor: Extractor,
    pub(crate) parser: Box<Parser>,
    pub(crate) decoder: Box<Decoder>,
    /// The presentation decoded, as the host configured it.
    pub(crate) presentation: u8,
    /// The layout of the last access unit decoded, to find a change with,
    /// across a loss too. A reset keeps it.
    pub(crate) layout: LayoutTracker,
    pub(crate) recovering_until_major_sync: bool,
    /// Survives parser replacement during recovery, until the pipeline resets.
    pub(crate) warned_tolerance: bool,
    pub(crate) last_shape: Box<LastShape>,
    /// The DRC mode changed which presentations the parser is to be asked for,
    /// and it has not been asked yet: it is at the next major sync.
    pub(crate) presentations_stale: bool,
    /// Access units taken over the life of the bridge: a reset keeps it.
    pub(crate) frame_count: u64,
    /// Fixed-channel labels of the active spatial presentation (bed labels from
    /// the OAMD bed assignment, then `Object` fillers).
    pub(crate) spatial_labels: Option<RVec<RChannelLabel>>,
    /// Object metadata the bridge could not use, since the last reset.
    pub(crate) oamd_warnings: OamdWarnings,
    /// The object metadata for frames still to go out: that of an access unit
    /// whose samples were dropped because it restates the previous one's output
    /// time, and the updates dated past the frames sent so far.
    pub(crate) held: HeldMetadata,
    /// Whether an access unit dropped that way started a new layout, which the
    /// next frame then announces.
    pub(crate) carried_new_segment: bool,
    /// The samples last played, to fill a gap and smooth the join after an
    /// overlap from.
    pub(crate) concealer: conceal::Concealer,
}

impl TrueHdState {
    pub(crate) fn new(fail_level: log::Level, drc_mode: DrcMode) -> Self {
        // Presentation 3 (full Atmos) unless the host says otherwise.
        let presentation = 3u8;

        // Boxed as they are built, never held by value: see `DolbyPipeline`.
        let mut parser = Box::new(Parser::default());
        let mut decoder = Box::new(Decoder::default());
        decoder.set_fail_level(fail_level);
        decoder.set_tolerant_residuals(fail_level == log::Level::Error);
        configure_parser(&mut parser, fail_level, presentation, drc_mode);

        Self {
            mat_stream: MatStream::default(),
            access_unit: Box::default(),
            decoded: Box::default(),
            stream: TrueHdStream {
                extractor: Extractor::default(),
                parser,
                decoder,
                presentation,
                layout: LayoutTracker::default(),
                recovering_until_major_sync: false,
                warned_tolerance: false,
                last_shape: Box::default(),
                presentations_stale: false,
                frame_count: 0,
                spatial_labels: None,
                oamd_warnings: OamdWarnings::default(),
                held: HeldMetadata::default(),
                carried_new_segment: false,
                concealer: conceal::Concealer::default(),
            },
        }
    }

    /// Forget the stream, then re-apply the configuration to the fresh parser
    /// and decoder. The access unit count and the last layout stay.
    pub(crate) fn reset(&mut self, fail_level: log::Level, drc_mode: DrcMode) {
        self.mat_stream.reset();
        let stream = &mut self.stream;
        stream.extractor = Extractor::default();
        // Assign through the boxes: the fresh state lands in the existing
        // allocations instead of being copied around the stack.
        *stream.parser = Parser::default();
        *stream.decoder = Decoder::default();
        stream.decoder.set_fail_level(fail_level);
        stream
            .decoder
            .set_tolerant_residuals(fail_level == log::Level::Error);
        configure_parser(
            &mut stream.parser,
            fail_level,
            stream.presentation,
            drc_mode,
        );
        stream.presentations_stale = false;
        stream.spatial_labels = None;
        stream.oamd_warnings = OamdWarnings::default();
        stream.held.clear();
        stream.carried_new_segment = false;
        stream.concealer.reset();
        stream.warned_tolerance = false;
        *stream.last_shape = LastShape::default();
        stream.recovering_until_major_sync = false;
    }

    /// IEC 61937 transport: one MAT burst payload.
    pub(crate) fn push_mat(
        &mut self,
        common: &mut DolbyCommon,
        shared: &mut SharedState,
        data: &[u8],
        result: &mut RPushResult,
    ) -> AfterPush {
        #[cfg(feature = "bridge-perf")]
        let mat_started = Instant::now();
        #[cfg(feature = "bridge-perf")]
        common.perf.note_mat_packet(data.len());
        self.mat_stream.push_payload(data);
        let mut after = AfterPush::Continue;
        loop {
            #[cfg(feature = "bridge-perf")]
            let chunk_extract_started = Instant::now();
            let chunk = self.mat_stream.next_chunk();
            #[cfg(feature = "bridge-perf")]
            common
                .perf
                .record_mat_chunk_extract(chunk_extract_started.elapsed());
            match chunk {
                Ok(Some(chunk)) => {
                    #[cfg(feature = "bridge-perf")]
                    common.perf.note_mat_chunk(chunk.len());
                    after = process_extractor_input(self, common, shared, &chunk, result);
                    if after == AfterPush::ResetPipeline {
                        break;
                    }
                }
                Ok(None) => break,
                Err(msg) => {
                    bridge_diag_log(log::Level::Warn, &msg);
                    result.did_reset = true;
                    if shared.strict {
                        result.error_message = msg.into();
                    }
                    return AfterPush::ResetPipeline;
                }
            }
        }
        #[cfg(feature = "bridge-perf")]
        common.perf.record_mat(mat_started.elapsed());
        after
    }

    /// What the path carries from one access unit to the next on the way out:
    /// the extractor's partial access unit, the object metadata of an access
    /// unit dropped as an overlap, the object updates held for a later frame,
    /// and the samples the concealer smooths the next join from.
    pub(crate) fn drop_carry_over(&mut self) {
        self.stream.extractor = Extractor::default();
        self.stream.held.clear();
        self.stream.carried_new_segment = false;
        self.stream.concealer.reset();
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.stream.frame_count > 0
    }

    /// Presentations 0–(MAX-2) are pure downmixes; the top presentation carries
    /// objects.
    pub(crate) fn has_objects(&self) -> bool {
        self.stream.presentation >= (MAX_PRESENTATIONS as u8) - 1
    }

    /// The carrier, then the spatial layer decoded over it.
    pub(crate) fn source_label(&self, label: &mut String) {
        label.push_str("Dolby TrueHD");
        if self.stream.spatial_labels.is_some() {
            label.push_str(" + Dolby Atmos");
        }
    }

    /// Decode `presentation` from now on, a number under `MAX_PRESENTATIONS`.
    pub(crate) fn set_presentation(&mut self, presentation: u8, drc_mode: DrcMode) {
        let stream = &mut self.stream;
        stream.presentation = presentation;
        stream
            .parser
            .set_required_presentations(&required_presentations(presentation, drc_mode));
        stream.presentations_stale = false;
    }

    /// The DRC mode goes from `old` to `new`: the parser is asked for what the
    /// new one takes at the next major sync, if that is anything else.
    pub(crate) fn note_drc_mode(&mut self, old: DrcMode, new: DrcMode) {
        let presentation = self.stream.presentation;
        if required_presentations(presentation, new) != required_presentations(presentation, old) {
            self.stream.presentations_stale = true;
        }
    }
}
