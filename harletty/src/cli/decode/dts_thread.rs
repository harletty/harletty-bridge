//! Demux a raw DTS byte stream and decode each frame.
//!
//! DTS elementary streams are a run of `[core]` or `[core][exss]` frames. When
//! an EXSS substream follows the core and carries an XLL asset, the lossless HD
//! decoder reconstructs the 5.1/7.1 bed plus any DTS:X extension feeds;
//! otherwise only the core is decodable (DTS-HD HRA layers lossy detail we do
//! not decode, so its core is rendered and the extension dropped).
//!
//! The frame split is the one the realtime bridge uses too
//! (`decode_session::dts`); what each side does with a frame is its own: the
//! bridge is a streaming push model driven by an audio callback, this one
//! owns a file and can block.

use super::auro_stage::AuroStage;
use super::auro_unfold::Budget;
use super::dts_handler::DtsFrameMessage;
use crate::input::InputReader;
use anyhow::Result;
use dca::{
    ExssKind, HdDecoder, HdError, HdFrame, PcmDecoder, XMetadata, XPresentation, exss_kind,
    exss_substream_size, parse_header,
};
use decode_session::dts::{CoreHeader, Ending, Event, split};
use indicatif::ProgressBar;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

pub struct DtsDecoderThreadConfig {
    pub strict_mode: bool,
    /// The input from its first byte (what the probe read comes again).
    pub input: InputReader,
    /// Bounded, so that decoding waits for a writer slower than it instead of
    /// piling the decoded audio up in memory.
    pub tx: mpsc::SyncSender<Result<DtsFrameMessage>>,
    pub spare: Arc<SpareFrames>,
    pub pb_clone: Option<ProgressBar>,
}

/// Where decoded frames go: the single-threaded path's channel, or the one
/// the parallel path writes through, which notes that the writer is gone.
pub trait FrameSink {
    fn deliver(&self, message: Result<DtsFrameMessage>);
}

impl FrameSink for mpsc::SyncSender<Result<DtsFrameMessage>> {
    fn deliver(&self, message: Result<DtsFrameMessage>) {
        // The receiver hangs up only when it stops for good.
        let _ = self.send(message);
    }
}

pub fn spawn_dts_decoder_thread(config: DtsDecoderThreadConfig) -> thread::JoinHandle<Result<()>> {
    thread::spawn(move || -> Result<()> {
        let DtsDecoderThreadConfig {
            strict_mode,
            input,
            tx,
            spare,
            pb_clone,
        } = config;

        let mut buffer = Vec::new();
        let mut hd = HdDecoder::new();
        let mut downstream = Downstream::new(strict_mode, None);
        let mut decode = |core: &[u8], exss: Option<&[u8]>| {
            let outcome = decode_hd(&mut hd, &spare, core, exss);
            downstream.take(outcome, core, &pb_clone, &tx)
        };

        let mut input_reader = input;
        input_reader.process_chunks(64 * 1024, |chunk| {
            buffer.extend_from_slice(chunk);
            drain_frames(&mut buffer, strict_mode, false, &mut decode)?;
            Ok(true)
        })?;

        // The final frame has nothing after it, so it is only decodable once
        // the demux knows no EXSS can follow.
        drain_frames(&mut buffer, strict_mode, true, &mut decode)?;
        downstream.finish(&tx);
        Ok(())
    })
}

/// Frame every complete frame buffered in `buffer` and hand it to `frame`,
/// as its core bytes and the EXSS substream the HD decoder reads (`None`: the
/// core alone), then drop those bytes, leaving any partial tail.
///
/// `at_eof` says no more input will arrive: a whole core that ends the
/// buffer, or is followed by what is not a whole EXSS, is then decoded alone
/// instead of being held back to look for one ([`Ending::PlayCore`]).
pub(super) fn drain_frames(
    buffer: &mut Vec<u8>,
    strict_mode: bool,
    at_eof: bool,
    frame: &mut impl FnMut(&[u8], Option<&[u8]>) -> Result<()>,
) -> Result<()> {
    let ending = if at_eof {
        Ending::PlayCore
    } else {
        Ending::Open
    };
    let (consumed, flow) = split(buffer, ending, core_header, exss_substream_size, |event| {
        match event {
            Event::Frame { core, exss } => {
                // Nothing beyond the core to reconstruct (an XBR-only lossy
                // extension) means the core, which every such stream still
                // carries; a lossless asset or a lossy carrier's channel
                // sets go through the HD decoder.
                let exss = exss.filter(|exss| exss_kind(exss) != ExssKind::Core);
                match frame(core, exss) {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(err) => ControlFlow::Break(err),
                }
            }
            Event::InvalidHeader(err) => {
                if strict_mode {
                    return ControlFlow::Break(anyhow::anyhow!("invalid DTS header: {err:?}"));
                }
                log::debug!("skipping invalid DTS header: {err:?}");
                ControlFlow::Continue(())
            }
        }
    });
    if let ControlFlow::Break(err) = flow {
        return Err(err);
    }
    buffer.drain(..consumed);
    Ok(())
}

/// The core header parser, as the frame split asks for it.
pub(crate) fn core_header(data: &[u8]) -> CoreHeader<dca::HeaderParseError> {
    match parse_header(data) {
        Ok(info) => CoreHeader::Frame(info.frame_size),
        Err(dca::HeaderParseError::InsufficientData) => CoreHeader::Short,
        Err(err) => CoreHeader::Invalid(err),
    }
}

/// What the HD decoder made of a frame: the part of a frame's decode that
/// depends on nothing but the HD decoder's own state.
pub(super) enum Outcome {
    Decoded {
        frame: Box<HdFrame>,
        presentation: Option<XPresentation>,
        metadata: Option<XMetadata>,
        /// Whether the decoder had integer output for it: false for a lossy
        /// carrier.
        lossless: bool,
    },
    /// Peak-bitrate buffering: this packet yields no frame, which is normal
    /// and not an error.
    Pending,
    /// The HD decoder could not decode the frame: its core plays instead.
    Failed(HdError),
    /// No EXSS for the HD decoder: the core alone.
    CoreOnly,
}

/// Frames the writer has finished with, for the decoders to fill again. A
/// frame is ten to twenty buffers of a few kilobytes, allocated on a decoding
/// thread and freed on the writer's: every one of them through the lock of
/// the allocator arena that thread allocates from. Shared by all the decoders,
/// as the frames of a stream decoded on several threads go round among them.
#[derive(Default)]
#[allow(clippy::vec_box)] // they travel boxed: nothing to unbox them for
pub struct SpareFrames(Mutex<Vec<Box<HdFrame>>>);

/// The spare frames kept: as many as wait for the writer at most.
const MAX_SPARE_FRAMES: usize = 256;

impl SpareFrames {
    /// Takes back a frame that has been written.
    pub(super) fn recycle(&self, frame: Box<HdFrame>) {
        let mut spare = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if spare.len() < MAX_SPARE_FRAMES {
            spare.push(frame);
        }
    }

    fn take(&self) -> Box<HdFrame> {
        let spare = self.0.lock().unwrap_or_else(|e| e.into_inner()).pop();
        spare.unwrap_or_default()
    }
}

/// Decodes a frame in the HD decoder, when it has an EXSS for it.
pub(super) fn decode_hd(
    hd: &mut HdDecoder,
    spare: &SpareFrames,
    core: &[u8],
    exss: Option<&[u8]>,
) -> Outcome {
    let Some(exss) = exss else {
        return Outcome::CoreOnly;
    };
    let mut frame = spare.take();
    match hd.decode_into(core, exss, &mut frame) {
        Ok(()) => {
            let presentation = XPresentation::detect(&frame);
            // Unreadable metadata is reported by the handler once; the
            // frame still plays with its bed as authored.
            let metadata =
                presentation.and_then(|p| XMetadata::parse(&frame.x_payload, p.feed_count()).ok());
            let lossless = hd.lossless_samples().next().is_some();
            Outcome::Decoded {
                frame,
                presentation,
                metadata,
                lossless,
            }
        }
        Err(HdError::Pending) => Outcome::Pending,
        Err(err) => Outcome::Failed(err),
    }
}

/// What a frame's decode does past the HD decoder, in stream order: the
/// core-only decoder for a frame without one, the Auro-3D stage, the count.
/// Each depends on the frames before it.
pub(super) struct Downstream {
    core: PcmDecoder,
    /// Auro-Codec detection and unfolding over the lossless output; owns
    /// the frames it holds back while deciding.
    auro: AuroStage,
    frame_count: u64,
    strict_mode: bool,
}

impl Downstream {
    /// `budget` is what an Auro-3D carrier is unfolded on; `None`: the
    /// caller's thread.
    pub(super) fn new(strict_mode: bool, budget: Option<Arc<Budget>>) -> Self {
        Self {
            core: PcmDecoder::new(),
            auro: AuroStage::new(budget),
            frame_count: 0,
            strict_mode,
        }
    }

    /// Takes the frame whose core is `core` on from `outcome`.
    pub(super) fn take(
        &mut self,
        outcome: Outcome,
        core: &[u8],
        pb: &Option<ProgressBar>,
        tx: &impl FrameSink,
    ) -> Result<()> {
        match outcome {
            Outcome::Decoded {
                frame,
                presentation,
                metadata,
                lossless,
            } => {
                self.frame_count += 1;
                tick(pb);
                if !lossless {
                    // A lossy carrier: no side channel to read, the frame
                    // goes out as it is.
                    let message = DtsFrameMessage::Hd {
                        frame,
                        presentation,
                        metadata,
                    };
                    self.auro.not_a_carrier(message, tx);
                } else {
                    // The stage decides whether the frame goes out as it is
                    // or unfolded.
                    self.auro.frame(frame, presentation, metadata, tx);
                }
                Ok(())
            }
            Outcome::Pending => Ok(()),
            Outcome::Failed(err) => {
                if self.strict_mode {
                    return Err(anyhow::anyhow!("DTS-HD decode error: {err:?}"));
                }
                log::warn!("DTS-HD decode error, falling back to the core: {err:?}");
                self.core_only(core, pb, tx)
            }
            Outcome::CoreOnly => self.core_only(core, pb, tx),
        }
    }

    fn core_only(
        &mut self,
        core: &[u8],
        pb: &Option<ProgressBar>,
        tx: &impl FrameSink,
    ) -> Result<()> {
        match self.core.push_access_unit(core) {
            Ok(push) => {
                self.frame_count += 1;
                tick(pb);
                // A lossy core frame cannot carry the side channel.
                self.auro
                    .not_a_carrier(DtsFrameMessage::Core(Box::new(push)), tx);
            }
            Err(err) => {
                if self.strict_mode {
                    return Err(anyhow::anyhow!("DTS core decode error: {err:?}"));
                }
                log::warn!("DTS core decode error (dropping frame): {err:?}");
            }
        }
        Ok(())
    }

    /// Sends what the frames so far give, without ending the stream.
    pub(super) fn flush(&mut self, tx: &impl FrameSink) {
        self.auro.flush(tx);
    }

    /// Input is over: releases what the Auro stage held back.
    pub(super) fn finish(&mut self, tx: &impl FrameSink) {
        self.auro.finish(tx);
        log::info!("DTS decode complete: {} frames", self.frame_count);
    }
}

fn tick(pb: &Option<ProgressBar>) {
    if let Some(pb) = pb {
        pb.inc(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../../../tests/fixtures/dts_core_tone_10f.dts");
    const CORE_SYNC: [u8; 4] = dca::SYNCWORD_CORE_BE.to_be_bytes();
    const SUBSTREAM_SYNC: [u8; 4] = dca::SYNCWORD_SUBSTREAM.to_be_bytes();

    /// The core sizes `drain_frames` hands out, with what it leaves.
    fn drained(mut buffer: Vec<u8>, strict: bool, at_eof: bool) -> Result<(Vec<usize>, usize)> {
        let mut cores = Vec::new();
        drain_frames(&mut buffer, strict, at_eof, &mut |core, exss| {
            assert!(exss.is_none());
            cores.push(core.len());
            Ok(())
        })?;
        Ok((cores, buffer.len()))
    }

    /// At the end of the input, `decode` plays a whole last core whatever
    /// follows it, the head of an extension substream included; the
    /// realtime bridge drops that frame instead.
    #[test]
    fn the_last_core_plays_at_the_end_whatever_follows_it() {
        let size = parse_header(FIXTURE).expect("fixture header").frame_size;
        for tail in [&[][..], &SUBSTREAM_SYNC[..3], &SUBSTREAM_SYNC[..]] {
            let mut stream = FIXTURE[..size].to_vec();
            stream.extend_from_slice(tail);
            assert_eq!(
                drained(stream.clone(), false, false).unwrap(),
                (vec![], stream.len())
            );
            let (cores, _) = drained(stream, false, true).unwrap();
            assert_eq!(cores, [size], "followed by {tail:02x?}");
        }
    }

    /// An invalid core header fails a strict decode, and is skipped
    /// otherwise.
    #[test]
    fn an_invalid_header_fails_a_strict_decode_only() {
        let size = parse_header(FIXTURE).expect("fixture header").frame_size;
        let mut stream = CORE_SYNC.to_vec();
        stream.extend([0xFF; 28]);
        assert!(matches!(
            parse_header(&stream),
            Err(err) if err != dca::HeaderParseError::InsufficientData
        ));
        stream.extend_from_slice(&FIXTURE[..size]);
        let error = drained(stream.clone(), true, true).unwrap_err().to_string();
        assert!(error.contains("invalid DTS header"), "{error}");
        assert_eq!(drained(stream, false, true).unwrap().0, [size]);
    }
}
