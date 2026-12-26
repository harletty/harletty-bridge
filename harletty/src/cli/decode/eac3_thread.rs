// SPDX-License-Identifier: Apache-2.0
use super::eac3_handler::Eac3FrameMessage;
use crate::input::InputReader;
use anyhow::Result;
use eac3::{
    AccessUnitParseError, ExtractError, Extractor, Frame, FrameInfo, ObjectPcmDecoder, PcmDecoder,
    PcmPushResult, StreamType, inspect_access_unit, merge_core_with_decoded_dependent,
    merge_core_with_dependent,
};
use indicatif::ProgressBar;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::mpsc;
use std::thread;

pub struct Eac3DecoderThreadConfig {
    pub strict_mode: bool,
    /// The input from its first byte (what the probe read comes again).
    pub input: InputReader,
    /// Bounded, so that decoding waits for a writer slower than it instead of
    /// piling the decoded audio up in memory.
    pub tx: mpsc::SyncSender<Result<Eac3FrameMessage>>,
    pub pb_clone: Option<ProgressBar>,
}

/// Cross-frame decode state for one E-AC-3 stream.
///
/// Legacy AC-3 cores and dependent substreams each get a dedicated
/// [`PcmDecoder`] so their bitstream state never mixes with the independent
/// E-AC-3 stream's — as the bridge's `Eac3State` splits `ac3_decoder` and
/// `dependent_pcm_decoder`.
#[derive(Default)]
pub(super) struct DecoderState {
    object_decoder: ObjectPcmDecoder,
    pcm_decoder: PcmDecoder,
    ac3_core_decoder: PcmDecoder,
    dependent_pcm_decoder: PcmDecoder,
    /// The last independent E-AC-3 frame, buffered until the next access unit
    /// shows whether a dependent substream pairs with it.
    pending_independent: Option<PendingIndependent>,
    /// Decoded legacy AC-3 core (bsid <= 10) buffered — not yet emitted —
    /// until we see whether the next access unit is its dependent partner.
    pending_ac3_core: Option<PcmPushResult>,
    /// Whether the last dependent substream looked at carried JOC: a guess at
    /// what the next one is, which [`read_dependent`] acts on and corrects.
    dependents_carry_joc: bool,
    /// Whether the last independent frame went out as objects: a guess at
    /// what the next one is, which `handle_frame` acts on and corrects.
    independents_carry_joc: bool,
}

impl DecoderState {
    /// A fingerprint of everything carried from one frame into the next,
    /// the frame held back included: two states with the same one take what
    /// follows to the same messages.
    pub(super) fn carried_state(&self) -> u64 {
        let Self {
            object_decoder,
            pcm_decoder,
            ac3_core_decoder,
            dependent_pcm_decoder,
            pending_independent,
            pending_ac3_core,
            dependents_carry_joc,
            independents_carry_joc,
        } = self;
        let mut state = DefaultHasher::new();
        object_decoder.carried_state().hash(&mut state);
        for decoder in [pcm_decoder, ac3_core_decoder, dependent_pcm_decoder] {
            decoder.carried_state().hash(&mut state);
        }
        let pending = pending_independent.as_ref().map(|pending| match pending {
            PendingIndependent::UnsentCore(core) => (false, core.carried_state()),
            PendingIndependent::EmittedObject { joc_input } => (true, joc_input.carried_state()),
        });
        let core = pending_ac3_core.as_ref().map(PcmPushResult::carried_state);
        (pending, core, dependents_carry_joc, independents_carry_joc).hash(&mut state);
        state.finish()
    }
}

/// A dependent substream and how it was learned what it carries.
///
/// Its JOC payload sits in a block's skip field, so finding out takes a walk
/// over every audio block either way: an inspection, which stops there, or a
/// decode, which also has the channels a plain extension is merged for.
enum Dependent {
    /// Inspected only. `decode_failed` says a decode was tried first and
    /// rejected the frame, so the merge has nothing to add and must not
    /// push it through the decoder a second time.
    Inspected {
        info: eac3::AccessUnitInfo,
        decode_failed: bool,
    },
    /// Decoded: its channels and its description from the one walk.
    Decoded(PcmPushResult),
}

impl Dependent {
    fn info(&self) -> &eac3::AccessUnitInfo {
        match self {
            Dependent::Inspected { info, .. } => info,
            Dependent::Decoded(push) => &push.info,
        }
    }
}

/// Learn what a dependent substream carries, reading its blocks once where
/// that is enough.
///
/// A dependent with a core to merge it onto is decoded straight away, whatever
/// it carries: a channel extension is merged onto that core for the bed, and a
/// JOC dependent's channels are merged onto it too, because the seven-channel
/// downmix configurations read two of the reconstruction's inputs (the back
/// pair, or the top front pair) from the dependent. The decode also finds the
/// JOC payload, so the frame is walked once either way. Only a dependent with
/// no core waiting - the one after an independent frame that carried JOC and
/// was already emitted - is inspected alone.
///
/// `None` is a frame the inspection rejects, which is then not handled as a
/// dependent at all, as before.
fn read_dependent(bytes: &[u8], state: &mut DecoderState) -> Option<Dependent> {
    let core_waits = state.pending_ac3_core.is_some()
        || matches!(
            state.pending_independent,
            Some(PendingIndependent::UnsentCore(_))
        );
    let mut decode_failed = false;
    if core_waits {
        match state.dependent_pcm_decoder.push_access_unit(bytes) {
            Ok(push) => {
                state.dependents_carry_joc = push.info.joc_payload_count() > 0;
                return Some(Dependent::Decoded(push));
            }
            Err(_) => decode_failed = true,
        }
    }
    let info = inspect_access_unit(bytes).ok()?;
    state.dependents_carry_joc = info.joc_payload_count() > 0;
    Some(Dependent::Inspected {
        info,
        decode_failed,
    })
}

/// An E-AC-3 program larger than 5.1 is carried as an independent frame (the
/// 5.1 core) immediately followed by a dependent frame (the channel extension
/// and/or the JOC objects), and the pair describes ONE span of audio — so a
/// plain independent frame must not be emitted until the next access unit
/// shows it stands alone, exactly as `pending_ac3_core` already holds a legacy
/// AC-3 core back. The exception is an independent frame that itself carried
/// JOC: it is a complete object presentation and is emitted at once; only its
/// undelayed core is kept, as reconstruction input in case a JOC dependent
/// follows.
enum PendingIndependent {
    /// A plain independent frame, not yet emitted. Standalone → sent as-is; a
    /// JOC dependent consumes its core as reconstruction input; a non-JOC
    /// dependent merges its extension channels onto that core.
    UnsentCore(PcmPushResult),
    /// An independent frame with JOC, already emitted. Only the undelayed core
    /// its own reconstruction ran on is kept — a following JOC dependent needs
    /// exactly that form, not the [`eac3::JOC_LATENCY_SAMPLES`]-delayed one
    /// that shipped inside the emitted frame.
    EmittedObject { joc_input: eac3::CorePcmFrame },
}

pub fn spawn_eac3_decoder_thread(
    config: Eac3DecoderThreadConfig,
) -> thread::JoinHandle<Result<()>> {
    thread::spawn(move || -> Result<()> {
        let Eac3DecoderThreadConfig {
            strict_mode,
            mut input,
            tx,
            pb_clone,
        } = config;

        let mut extractor = Extractor::default();
        let mut state = DecoderState::default();
        let mut downstream = Downstream::new(tx, pb_clone);
        // The messages of one frame, handed on before the next.
        let mut out = Vec::new();
        let mut decode = |frame: Result<Frame, ExtractError>| {
            let frame = match frame {
                Ok(frame) => frame,
                Err(ExtractError::InvalidHeader(err)) if strict_mode => {
                    return Err(anyhow::anyhow!("invalid EAC3 header: {err:?}"));
                }
                Err(err) => {
                    log_skipped(&err);
                    return Ok(true);
                }
            };
            let result = handle_frame(
                frame.as_bytes(),
                frame.info(),
                &mut state,
                strict_mode,
                &mut out,
            );
            // A frame that ends a strict decode still flushed the one
            // buffered before it. A writer that has gone does not stop the
            // decode.
            for message in out.drain(..) {
                downstream.send(message);
            }
            result.map(|()| true)
        };

        input.process_chunks(64 * 1024, |chunk| {
            extractor.push_bytes(chunk);
            drain_frames(&mut extractor, &mut decode)
        })?;
        // Final drain after EOF.
        drain_frames(&mut extractor, &mut decode)?;

        finish_stream(&mut state, &mut out);
        for message in out {
            downstream.send(message);
        }
        downstream.finish();
        Ok(())
    })
}

/// What a decode does with the messages, in stream order: the count of the
/// frames, the progress and the channel to the writer.
pub(super) struct Downstream {
    tx: mpsc::SyncSender<Result<Eac3FrameMessage>>,
    pb: Option<ProgressBar>,
    frame_count: u64,
}

impl Downstream {
    pub(super) fn new(
        tx: mpsc::SyncSender<Result<Eac3FrameMessage>>,
        pb: Option<ProgressBar>,
    ) -> Self {
        Self {
            tx,
            pb,
            frame_count: 0,
        }
    }

    /// Sends one message on, which is one frame of the output; `false` once
    /// the writer has gone.
    pub(super) fn send(&mut self, message: Eac3FrameMessage) -> bool {
        self.frame_count += 1;
        if let Some(pb) = &self.pb {
            pb.inc(1);
        }
        self.tx.send(Ok(message)).is_ok()
    }

    pub(super) fn finish(&self) {
        log::info!("EAC3 decode complete: {} frames", self.frame_count);
    }
}

/// Hands every whole frame in `extractor`, and every header it cannot read,
/// to `frame`, while that says go on; returns whether it still did.
pub(super) fn drain_frames(
    extractor: &mut Extractor,
    frame: &mut impl FnMut(Result<Frame, ExtractError>) -> Result<bool>,
) -> Result<bool> {
    loop {
        let Some(next) = extractor.next_frame().transpose() else {
            return Ok(true);
        };
        if !frame(next)? {
            return Ok(false);
        }
    }
}

pub(super) fn log_skipped(err: &ExtractError) {
    let ExtractError::InvalidHeader(err) = err;
    log::debug!("skipping invalid EAC3 header: {err:?}");
}

/// Input is over: a trailing buffered frame whose dependent partner never
/// arrived (stream truncated mid-pair) goes out as a standalone bed.
pub(super) fn finish_stream(state: &mut DecoderState, out: &mut Vec<Eac3FrameMessage>) {
    flush_pending_independent(state, out);
    flush_pending_ac3_core(state, out);
}

/// Decodes one frame, the messages it completes going to `out`: none while
/// it is held back for its partner, two when it also shows that the frame
/// held back before it had none.
pub(super) fn handle_frame(
    bytes: &[u8],
    header: FrameInfo,
    state: &mut DecoderState,
    strict_mode: bool,
    out: &mut Vec<Eac3FrameMessage>,
) -> Result<()> {
    // The extractor has already read the header, and routing needs nothing
    // more: a legacy AC-3 syncframe is `bsid <= 10`, a dependent substream
    // says so in `strmtyp`. Only a dependent is looked into, once, for its
    // JOC payload - and one whose inspection fails is handled as the
    // independent frame it is not, as it always has been: its decode fails
    // and stands in silence after the buffered frame is flushed.
    let is_legacy_ac3 = header.bitstream_id <= 10;
    let dependent = if header.stream_type == StreamType::Dependent && !is_legacy_ac3 {
        read_dependent(bytes, state)
    } else {
        None
    };
    let is_dependent = dependent.is_some();

    // A buffered frame is only ever paired with an *immediately* following
    // dependent access unit. Any other frame type means the buffered frame had
    // no partner — emit it as a standalone bed before handling this unit,
    // otherwise it sits buffered forever and the output is short. (At most one
    // of the two buffers is occupied: both are flushed here before either is
    // refilled below.)
    if !is_dependent {
        flush_pending_independent(state, out);
        flush_pending_ac3_core(state, out);
    }

    // Legacy AC-3 core: decode with the dedicated AC-3 decoder and buffer it
    // until the next access unit tells us whether it has a dependent partner
    // (BD-style DD+ 7.1 delivers [AC-3 5.1 core, E-AC-3 dependent] pairs).
    if is_legacy_ac3 {
        match state.ac3_core_decoder.push_legacy_ac3_access_unit(bytes) {
            Ok(result) => {
                state.pending_ac3_core = Some(result);
                return Ok(());
            }
            Err(err) => {
                return surface_decode_err(err, strict_mode, out, state, header);
            }
        }
    }

    if let Some(dependent) = dependent {
        // Pair a buffered legacy AC-3 core with this dependent substream.
        if let Some(core_result) = state.pending_ac3_core.take() {
            return handle_core_pair(
                core_result,
                bytes,
                header,
                dependent,
                state,
                strict_mode,
                out,
            );
        }

        // Pair the buffered independent E-AC-3 frame with this dependent
        // substream. The pair emits exactly one message.
        if let Some(pending) = state.pending_independent.take() {
            return match pending {
                PendingIndependent::UnsentCore(core_msg) => {
                    handle_core_pair(core_msg, bytes, header, dependent, state, strict_mode, out)
                }
                PendingIndependent::EmittedObject { joc_input } => {
                    handle_emitted_object_pair(joc_input, bytes, header, state, strict_mode, out)
                }
            };
        }

        // A dependent with nothing to pair with (orphaned by a decode error or
        // a stream cut): its extension channels cannot stand alone — skip it
        // rather than emit a bed with only the extension's channel layout.
        log::warn!("skipping E-AC-3 dependent substream with no frame to pair with");
        return Ok(());
    }

    // An independent frame is objects if it carries JOC and a plain core if
    // not, and which it is shows only in an EMDF payload the decode reaches.
    // The object decoder used to be asked first, every time: it decodes the
    // core to find out, hands nothing back when there is no JOC, and the
    // core was then decoded again here - a stream without JOC was decoded
    // twice. Streams do not switch from one frame to the next, so the frame
    // before stands in: after a plain one the core is decoded first, and it
    // is the answer unless it turns out to carry JOC. A stream whose JOC
    // rides in its dependents keeps the old order, the object decoder
    // seeing every frame.
    let mut core = None;
    if !state.independents_carry_joc && !state.dependents_carry_joc {
        match state.pcm_decoder.push_access_unit(bytes) {
            Ok(result) if result.info.joc_payload_count() == 0 => {
                // Not sent yet: see below.
                state.pending_independent = Some(PendingIndependent::UnsentCore(result));
                return Ok(());
            }
            // JOC after all, or a frame the core decoder rejects: over to
            // the object decoder as before, this decode kept for when it
            // finds no objects - the frame is not decoded here a second time.
            decoded => core = Some(decoded),
        }
    }

    match state.object_decoder.push_access_unit(bytes) {
        Ok(Some(obj)) => {
            state.independents_carry_joc = true;
            if core.is_some() {
                // The core decoder was given a frame that went out as
                // objects. Its overlap would carry that frame into the next
                // plain core, whenever that comes: start it clean instead.
                state.pcm_decoder.reset();
            }
            // A following dependent JOC substream needs the core the
            // reconstruction actually ran on, or it decodes from a core that
            // is already late and then gets delayed a second time. The decoder
            // hands it over by value — no copy.
            state.pending_independent = state
                .object_decoder
                .take_joc_input_core()
                .map(|joc_input| PendingIndependent::EmittedObject { joc_input });
            out.push(Eac3FrameMessage::Object(obj));
            return Ok(());
        }
        Ok(None) => {
            // No JOC — fall through to core PCM decode.
            state.independents_carry_joc = false;
        }
        Err(err) => {
            return surface_decode_err(err, strict_mode, out, state, header);
        }
    }

    match core.unwrap_or_else(|| state.pcm_decoder.push_access_unit(bytes)) {
        Ok(result) => {
            // Not sent yet: the next access unit decides whether this frame
            // stands alone (sent as-is) or is one half of a pair — in which
            // case the pair's single message is built from it. No copy is made
            // either way.
            state.pending_independent = Some(PendingIndependent::UnsentCore(result));
        }
        Err(err) => {
            return surface_decode_err(err, strict_mode, out, state, header);
        }
    }
    Ok(())
}

/// Decode a dependent substream against the buffered, not-yet-emitted core it
/// belongs to — a legacy AC-3 core (BD-style pairs) or an independent E-AC-3
/// frame's core. JOC dependents (DD+ Atmos with a backward-compatible core)
/// go through the object decoder; non-JOC pairs are a plain channel-extension
/// bed, merged into a full 7.1 frame (falling back to the 5.1 core alone if
/// the merge fails — never silent). Exactly one message is emitted per pair.
fn handle_core_pair(
    core_result: PcmPushResult,
    bytes: &[u8],
    header: FrameInfo,
    dependent: Dependent,
    state: &mut DecoderState,
    strict_mode: bool,
    out: &mut Vec<Eac3FrameMessage>,
) -> Result<()> {
    if dependent.info().joc_payload_count() > 0 {
        // The dependent's channels go onto the core first: for the
        // seven-channel JOC downmix configurations the reconstruction reads
        // two of its inputs from them, and a bed without them is refused as
        // a layout it cannot read. This is what the bridge feeds it too.
        let (merged, dep_info) = match dependent {
            Dependent::Decoded(push) => (
                merge_core_with_decoded_dependent(&core_result.pcm, &push.pcm, &push.info),
                push.info,
            ),
            Dependent::Inspected {
                info,
                decode_failed: true,
            } => (None, info),
            Dependent::Inspected {
                info,
                decode_failed: false,
            } => (
                merge_core_with_dependent(
                    &mut state.dependent_pcm_decoder,
                    &core_result.pcm,
                    bytes,
                ),
                info,
            ),
        };
        let merged_any = merged.is_some();
        let bed = merged.unwrap_or(core_result.pcm);

        // A configuration that declares a five-channel downmix is the
        // independent substream on its own: with a dependent overlaid the bed
        // is a different signal from the one its matrices were written for.
        // Every stream measured that carries a dependent declares seven
        // channels, so this guards an assumption rather than a live path.
        if merged_any
            && let Some(joc) = dep_info.first_joc_payload()
            && joc.channel_count == 5
        {
            let message = format!(
                "E-AC3 JOC declares a {}-channel downmix (joc_dmx_config_idx {}) but the bed carries an overlaid dependent",
                joc.channel_count, joc.downmix_config
            );
            if strict_mode {
                return Err(anyhow::anyhow!("EAC3 decode error: {message}"));
            }
            log::warn!("{message}");
            state.object_decoder.note_non_joc_presentation();
            out.push(Eac3FrameMessage::Core(PcmPushResult {
                frames_seen: core_result.frames_seen,
                info: dep_info,
                pcm: bed,
            }));
            return Ok(());
        }

        match state
            .object_decoder
            .push_access_unit_with_core(bytes, bed.clone())
        {
            Ok(Some(obj)) => {
                out.push(Eac3FrameMessage::Object(obj));
                return Ok(());
            }
            Ok(None) => {
                // No object payload after all: the merged bed is the answer.
                state.object_decoder.note_non_joc_presentation();
                out.push(Eac3FrameMessage::Core(PcmPushResult {
                    frames_seen: core_result.frames_seen,
                    info: dep_info,
                    pcm: bed,
                }));
                return Ok(());
            }
            Err(err) => {
                return surface_decode_err(err, strict_mode, out, state, header);
            }
        }
    }

    // Resolved the other way: the pair is complete and neither half produced
    // objects, so this presentation carried no JOC either.
    state.object_decoder.note_non_joc_presentation();
    let (merged, dep_info) = match dependent {
        Dependent::Decoded(push) => (
            merge_core_with_decoded_dependent(&core_result.pcm, &push.pcm, &push.info),
            push.info,
        ),
        Dependent::Inspected {
            info,
            decode_failed: true,
        } => (None, info),
        Dependent::Inspected {
            info,
            decode_failed: false,
        } => (
            merge_core_with_dependent(&mut state.dependent_pcm_decoder, &core_result.pcm, bytes),
            info,
        ),
    };
    let bed = merged.unwrap_or(core_result.pcm);
    let push = PcmPushResult {
        frames_seen: core_result.frames_seen,
        info: dep_info,
        pcm: bed,
    };
    out.push(Eac3FrameMessage::Core(push));
    Ok(())
}

/// Decode a dependent substream that follows an independent frame which
/// carried JOC and was therefore already emitted. Only a JOC dependent
/// produces output here: reconstruction runs on the undelayed core the
/// independent's own JOC consumed. A dependent without JOC has only
/// channel-extension audio to offer, and the frame's bed is already sent —
/// merging would write the bed twice, so the extension is dropped instead.
fn handle_emitted_object_pair(
    joc_input: eac3::CorePcmFrame,
    bytes: &[u8],
    header: FrameInfo,
    state: &mut DecoderState,
    strict_mode: bool,
    out: &mut Vec<Eac3FrameMessage>,
) -> Result<()> {
    match state
        .object_decoder
        .push_access_unit_with_core(bytes, joc_input)
    {
        Ok(Some(obj)) => {
            out.push(Eac3FrameMessage::Object(obj));
            Ok(())
        }
        Ok(None) => {
            log::warn!(
                "dropping E-AC-3 dependent substream without JOC after an already-emitted object frame"
            );
            Ok(())
        }
        Err(err) => surface_decode_err(err, strict_mode, out, state, header),
    }
}

/// Send a buffered independent E-AC-3 frame that turned out to have no
/// dependent partner. An `EmittedObject` (or empty) buffer holds nothing left
/// to send — clearing it is all that happens.
fn flush_pending_independent(state: &mut DecoderState, out: &mut Vec<Eac3FrameMessage>) {
    if let Some(PendingIndependent::UnsentCore(msg)) = state.pending_independent.take() {
        // Resolved: this independent had no dependent partner and carried no
        // JOC, so a whole presentation has gone by without the object decoder
        // running. Its filter banks would otherwise carry the programme from
        // before the gap into whatever JOC frame comes next.
        state.object_decoder.note_non_joc_presentation();
        out.push(Eac3FrameMessage::Core(msg));
    }
}

/// Emit a buffered legacy AC-3 core that had no dependent partner as a plain
/// 5.1 bed.
fn flush_pending_ac3_core(state: &mut DecoderState, out: &mut Vec<Eac3FrameMessage>) {
    if let Some(core) = state.pending_ac3_core.take() {
        // AC-3 never carries JOC, so a core emitted on its own is one more
        // presentation the object decoder did not see.
        state.object_decoder.note_non_joc_presentation();
        out.push(Eac3FrameMessage::Core(core));
    }
}

fn surface_decode_err(
    err: AccessUnitParseError,
    strict_mode: bool,
    out: &mut Vec<Eac3FrameMessage>,
    state: &mut DecoderState,
    info: FrameInfo,
) -> Result<()> {
    // The frame that failed is dropped from every decoder's point of view, so
    // this is a stream discontinuity: cross-frame state (IMDCT overlap-add
    // delay, coupling/SPX reuse flags, JOC differential state) must not be
    // carried into the frames that follow, and buffered partial pairs are
    // stale.
    state.object_decoder.reset();
    state.pcm_decoder.reset();
    state.ac3_core_decoder.reset();
    state.dependent_pcm_decoder.reset();
    state.pending_independent = None;
    state.pending_ac3_core = None;

    let msg = format!("{err:?}");
    if strict_mode {
        return Err(anyhow::anyhow!("EAC3 decode error: {msg}"));
    }
    log::warn!("EAC3 decode error (substituting silence): {msg}");
    out.push(Eac3FrameMessage::Silence {
        sample_count: info.samples as usize,
        sample_rate: info.sample_rate,
        channel_count: info.channels() as usize,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frame held back is output still to come, and the guesses decide
    /// which decoder sees the next frame: a state that differs in one of them
    /// is another state.
    #[test]
    fn the_fingerprint_holds_the_frame_held_back_and_the_guesses() {
        let mut extractor = Extractor::default();
        extractor.push_bytes(include_bytes!("../../../tests/fixtures/ac3_tone_11f.ac3"));
        let mut state = DecoderState::default();
        while let Some(frame) = extractor.next_frame().unwrap() {
            let mut out = Vec::new();
            handle_frame(frame.as_bytes(), frame.info(), &mut state, false, &mut out).unwrap();
        }
        let whole = state.carried_state();
        let held = state.pending_ac3_core.take().expect("the last frame");
        let without = state.carried_state();
        assert_ne!(without, whole);
        state.pending_independent = Some(PendingIndependent::UnsentCore(held.clone()));
        assert_ne!(state.carried_state(), without);
        state.pending_independent = None;
        state.pending_ac3_core = Some(held);
        assert_eq!(state.carried_state(), whole);
        state.independents_carry_joc = true;
        assert_ne!(state.carried_state(), whole);
    }
}
