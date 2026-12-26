//! DTS decoded on several threads, one run of frames at a time.
//!
//! Unlike TrueHD, a DTS stream has no point where a decoder starts afresh.
//! The core's subband ADPCM predicts from the previous frame's samples, and
//! the streams we have never erase that history (every frame header sets the
//! predictor-history flag). A decoder started part-way through a stream
//! therefore decodes differently at first. It falls in step once every
//! subband has had a frame coded without prediction and the filter banks
//! have been refilled: on the streams we have, within 3 to 12 frames
//! (median), 26 for 99 starts out of 100, and 47 at most.
//!
//! The [`runs`](super::runs) machinery checks which starts did, and corrects
//! the others. Its workers run the HD decoder. Its collector does what
//! depends on the whole history ([`Downstream`]): the core-only decoder that
//! stands in for a frame the HD decoder cannot decode, the Auro-3D stage, and
//! the frame count.
//!
//! The output and the log match the single-threaded path byte for byte.
//! `--strict` keeps the single-threaded path, since it stops at the first
//! error. A stream of core frames alone gains nothing: the HD decoder has
//! nothing to do, and the core-only decoder, which depends on the frames
//! before it, runs on the collector. An Auro-3D carrier is unfolded on
//! threads of its own ([`super::auro_unfold`]), and the workers share their
//! number of turns to work with them.

use super::auro_unfold::{Budget, Turn};
use super::dts_handler::DtsFrameMessage;
use super::dts_thread::{Downstream, FrameSink, Outcome, SpareFrames, decode_hd, drain_frames};
use super::runs::{FrameRef, RunCodec, RunSize, Source, Tally, run_on};
use crate::input::InputReader;
use anyhow::Result;
use dca::{HdDecoder, HdFrame};
use indicatif::ProgressBar;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;

const RUN_SIZE: RunSize = RunSize {
    // About 2.7 s of 48 kHz audio in frames of 512 samples. The warm-up adds a
    // tenth to the decode; runs twice as long would halve that, for twice the
    // memory (some 35 KiB a frame of 17 channels).
    frames: 256,
    // Enough for 99 starts out of 100 to fall in step. The collector corrects
    // the others: on the streams we have, up to 1 run in 40, by a few frames
    // each.
    warmup: 24,
};

pub struct DtsParallelConfig {
    pub threads: usize,
    /// The input from its first byte (what the probe read comes again).
    pub input: InputReader,
    /// Bounded: decoding now outruns the writer.
    pub tx: mpsc::SyncSender<Result<DtsFrameMessage>>,
    pub spare: Arc<SpareFrames>,
    pub pb_clone: Option<ProgressBar>,
}

pub fn spawn_dts_parallel_decoder_thread(
    config: DtsParallelConfig,
) -> thread::JoinHandle<Result<()>> {
    thread::spawn(move || {
        let DtsParallelConfig {
            threads,
            input,
            tx,
            spare,
            pb_clone,
        } = config;
        let tally = decode(
            input,
            threads,
            RUN_SIZE.or_from_env("DTS"),
            tx,
            spare,
            &pb_clone,
        )?;
        tally.log();
        Ok(())
    })
}

/// The decode of the stream `input` on `threads` threads, frames out
/// through `tx`.
fn decode(
    input: InputReader,
    threads: usize,
    run_size: RunSize,
    tx: mpsc::SyncSender<Result<DtsFrameMessage>>,
    spare: Arc<SpareFrames>,
    pb: &Option<ProgressBar>,
) -> Result<Tally> {
    let out = Out {
        tx,
        gone: AtomicBool::new(false),
    };
    let budget = Budget::new(threads);
    let mut downstream = Downstream::new(false, Some(budget.clone()));
    let decoded = run_on(
        &Dts { budget, spare },
        threads,
        run_size,
        |outcome, frame| {
            downstream.take(outcome, frame.core, pb, &out)?;
            Ok(!out.gone())
        },
        |push: Source| read_dts(input, push),
    );
    let (tally, _) = decoded.inspect_err(|_| {
        // What came before the error goes out all the same.
        if !out.gone() {
            downstream.flush(&out);
        }
    })?;
    if !out.gone() {
        downstream.finish(&out);
    }
    Ok(tally)
}

/// Frames the input as the single-threaded path does, while `push` takes
/// the frames.
fn read_dts(mut input: InputReader, push: Source) -> Result<()> {
    let mut buffer = Vec::new();
    let mut more = true;
    input.process_chunks(64 * 1024, |chunk| {
        buffer.extend_from_slice(chunk);
        drain_frames(&mut buffer, false, false, &mut |core, exss| {
            more = more
                && push(FrameRef {
                    header: (),
                    core,
                    exss,
                });
            Ok(())
        })?;
        Ok(more)
    })?;
    if more {
        // The final frame has nothing after it, so it is only decodable once
        // the demux knows no EXSS can follow.
        drain_frames(&mut buffer, false, true, &mut |core, exss| {
            more = more
                && push(FrameRef {
                    header: (),
                    core,
                    exss,
                });
            Ok(())
        })?;
    }
    Ok(())
}

/// The bounded channel to the writer, noting when the writer has gone.
struct Out {
    tx: mpsc::SyncSender<Result<DtsFrameMessage>>,
    gone: AtomicBool,
}

impl Out {
    fn gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }
}

impl FrameSink for Out {
    fn deliver(&self, message: Result<DtsFrameMessage>) {
        if self.tx.send(message).is_err() {
            self.gone.store(true, Ordering::Relaxed);
        }
    }
}

struct Dts {
    /// The threads, shared with the Auro-3D unfolding.
    budget: Arc<Budget>,
    spare: Arc<SpareFrames>,
}

/// The HD decoder, and a frame for the warm-up to decode into.
struct DtsDecoder {
    hd: Box<HdDecoder>,
    scratch: HdFrame,
}

impl RunCodec for Dts {
    const NAME: &'static str = "DTS";
    type Header = ();
    type Decoder = DtsDecoder;
    type Outcome = Outcome;

    fn fresh(&self) -> DtsDecoder {
        DtsDecoder {
            hd: Box::new(HdDecoder::new()),
            scratch: HdFrame::default(),
        }
    }

    fn warm_up(&self, decoder: &mut DtsDecoder, frame: FrameRef<'_>) {
        // As `decode_hd` does: the core alone does not reach the HD decoder.
        if let Some(exss) = frame.exss {
            let _ = decoder
                .hd
                .decode_into(frame.core, exss, &mut decoder.scratch);
        }
    }

    fn decode(&self, decoder: &mut DtsDecoder, frame: FrameRef<'_>) -> Outcome {
        decode_hd(&mut decoder.hd, &self.spare, frame.core, frame.exss)
    }

    fn carried_state(&self, decoder: &DtsDecoder) -> u64 {
        decoder.hd.carried_state()
    }

    fn turn(&self) -> Option<Turn<'_>> {
        Some(self.budget.turn())
    }
}

#[cfg(test)]
mod tests {
    use super::super::dts_thread::{DtsDecoderThreadConfig, spawn_dts_decoder_thread};
    use super::*;

    /// Every message of a decode, as the bits of the samples it carries.
    fn messages(rx: mpsc::Receiver<Result<DtsFrameMessage>>) -> Vec<Vec<u32>> {
        rx.iter()
            .map(|message| match message.unwrap() {
                DtsFrameMessage::Core(push) => push
                    .pcm
                    .fullband_channels
                    .iter()
                    .chain(&push.pcm.lfe_channel)
                    .flatten()
                    .map(|s| s.to_bits())
                    .collect(),
                DtsFrameMessage::Hd { frame, .. } => frame
                    .samples
                    .iter()
                    .flatten()
                    .chain(&frame.x_samples)
                    .flatten()
                    .map(|s| s.to_bits())
                    .collect(),
                DtsFrameMessage::Auro(_) | DtsFrameMessage::AuroFrame(_) => {
                    panic!("no Auro-3D in the fixtures")
                }
            })
            .collect()
    }

    /// The fixtures hold core frames only: that HD frames decode the same is
    /// checked against a corpus that is not in the repository.
    #[test]
    fn the_fixtures_decode_as_on_one_thread() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for name in ["dts_core_tone_10f.dts", "dts_core_96k_mono_tone_10f.dts"] {
            let path = root.join(name);
            // Read only once the decode is over: room for all of it.
            let (tx, rx) = mpsc::sync_channel(16);
            spawn_dts_decoder_thread(DtsDecoderThreadConfig {
                strict_mode: false,
                input: InputReader::new(&path).unwrap(),
                tx,
                spare: Arc::default(),
                pb_clone: None,
            })
            .join()
            .unwrap()
            .unwrap();
            let expected = messages(rx);
            assert_eq!(expected.len(), 10, "{name}");
            for (threads, frames, warmup) in [(1, 128, 24), (3, 2, 1), (4, 3, 0)] {
                let (tx, rx) = mpsc::sync_channel(4);
                let reader = thread::spawn(move || messages(rx));
                let run_size = RunSize { frames, warmup };
                let input = InputReader::new(&path).unwrap();
                decode(input, threads, run_size, tx, Arc::default(), &None).unwrap();
                assert!(
                    reader.join().unwrap() == expected,
                    "{name}: {threads} threads, runs of {frames}, warm-up {warmup}"
                );
            }
        }
    }
}
