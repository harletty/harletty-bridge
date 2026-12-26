// SPDX-License-Identifier: Apache-2.0
//! E-AC-3 decoded on several threads, one run of frames at a time.
//!
//! An E-AC-3 stream has no point where a decoder starts afresh, but its
//! decoders forget fast: the IMDCT overlap is that of the frame before, and
//! the object decoder's filter banks, the downmix it holds between them and
//! its delay reach one frame further, or several when frames are shorter than
//! six blocks. What can last longer is what a frame may leave as it was:
//! coupling exponents, banding structures, object properties.
//! The [`runs`](super::runs) machinery checks that a run started in the state
//! of the stream, and corrects it when it did not.

use super::eac3_handler::Eac3FrameMessage;
use super::eac3_thread::{
    DecoderState, Downstream, Eac3DecoderThreadConfig, drain_frames, finish_stream, handle_frame,
    log_skipped,
};
use super::runs::{FrameRef, RunCodec, RunSize, Source, Tally, run_on};
use crate::input::InputReader;
use crate::log_mute::{Line, Mute, capture};
use anyhow::Result;
use eac3::{AudioFrameInfo, ExtractError, Extractor, Frame, FrameInfo, ParsedEmdfPayloadData};
use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};
use std::thread;

const RUN_SIZE: RunSize = RunSize {
    // About 2 s of 48 kHz audio, or 1 s when frames come in pairs.
    frames: 64,
    // Two presentations of a stream of pairs, and a run cut inside a pair.
    // Too few for objects in frames of one block, whose runs are then decoded
    // again in order: slower, and the same output.
    warmup: 6,
};

/// The decode on `threads` threads; never strict, which stops at the first
/// error and so decodes in order.
pub fn spawn_eac3_parallel_decoder_thread(
    config: Eac3DecoderThreadConfig,
    threads: usize,
) -> thread::JoinHandle<Result<()>> {
    thread::spawn(move || {
        decode(config, threads, RUN_SIZE.or_from_env("EAC3"))?.log();
        Ok(())
    })
}

fn decode(config: Eac3DecoderThreadConfig, threads: usize, run_size: RunSize) -> Result<Tally> {
    let Eac3DecoderThreadConfig {
        input,
        tx,
        pb_clone,
        ..
    } = config;
    let mut downstream = Downstream::new(tx, pb_clone);
    let skipped = Skipped::default();
    let mut frames = 0;
    let (tally, last) = run_on(
        &Eac3,
        threads,
        run_size,
        |outcome: Outcome, _| {
            skipped.log_before(frames);
            frames += 1;
            outcome.lines.iter().for_each(Line::replay);
            outcome.result?;
            Ok(outcome.messages.into_iter().all(|m| downstream.send(m)))
        },
        |push: Source<FrameInfo>| read_eac3(input, &skipped, push),
    )
    .inspect_err(|_| skipped.log_before(u64::MAX))?;
    // No decoder: the writer is gone.
    if let Some(mut state) = last {
        skipped.log_before(u64::MAX);
        finish_stream(&mut state, &mut |message| {
            downstream.send(message);
        });
        downstream.finish();
    }
    Ok(tally)
}

/// The headers the reader could not read, each with the number of the frame
/// after it: for the collector to log in their place.
#[derive(Default)]
struct Skipped(Mutex<VecDeque<(u64, ExtractError)>>);

impl Skipped {
    fn lock(&self) -> MutexGuard<'_, VecDeque<(u64, ExtractError)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Logs those met before frame `frame`.
    fn log_before(&self, frame: u64) {
        let mut skipped = self.lock();
        while skipped.front().is_some_and(|&(next, _)| next <= frame) {
            if let Some((_, err)) = skipped.pop_front() {
                log_skipped(&err);
            }
        }
    }
}

/// Frames the input as the single-threaded path does, while `push` takes
/// the frames.
fn read_eac3(mut input: InputReader, skipped: &Skipped, push: Source<FrameInfo>) -> Result<()> {
    let mut extractor = Extractor::default();
    let mut more = true;
    let mut frames = 0;
    let mut take = |frame: Result<Frame, ExtractError>| {
        let frame = match frame {
            Ok(frame) => frame,
            Err(err) => {
                // Kept only to be logged.
                if log::max_level() >= log::Level::Debug {
                    skipped.lock().push_back((frames, err));
                }
                return Ok(more);
            }
        };
        frames += 1;
        more = more
            && push(FrameRef {
                header: frame.info(),
                core: frame.as_bytes(),
                exss: None,
            });
        Ok(more)
    };
    input.process_chunks(64 * 1024, |chunk| {
        extractor.push_bytes(chunk);
        drain_frames(&mut extractor, &mut take)
    })?;
    // Final drain after EOF.
    drain_frames(&mut extractor, &mut take)?;
    Ok(())
}

/// What became of one frame: the messages it completed, and what it logged.
struct Outcome {
    messages: Vec<Eac3FrameMessage>,
    lines: Vec<Line>,
    result: Result<()>,
}

/// Frees what the writer has no use for: the description of the coding, and
/// the JOC matrices. They are up to hundreds of small vectors a frame, cheap
/// to free on the thread they were made on. On the writer's, each takes the
/// lock of a heap the workers allocate from, which took longer than all the
/// rest of its work: from 4 threads on the workers waited for it.
fn trim(message: &mut Eac3FrameMessage) {
    let info = match message {
        Eac3FrameMessage::Object(frame) => {
            frame.pcm.joc.objects = Vec::new();
            &mut frame.info
        }
        Eac3FrameMessage::Core(frame) => &mut frame.info,
        Eac3FrameMessage::Silence { .. } => return,
    };
    info.audio_frame = AudioFrameInfo::default();
    info.block_drc = Vec::new();
    info.skip_fields = Vec::new();
    for payload in info.emdf_blocks.iter_mut().flat_map(|b| &mut b.payloads) {
        if let ParsedEmdfPayloadData::Joc(joc) = &mut payload.parsed {
            joc.objects = Vec::new();
        }
    }
}

struct Eac3;

impl RunCodec for Eac3 {
    const NAME: &'static str = "EAC3";
    type Header = FrameInfo;
    type Decoder = DecoderState;
    type Outcome = Outcome;

    fn fresh(&self) -> DecoderState {
        DecoderState::default()
    }

    fn warm_up(&self, decoder: &mut DecoderState, frame: FrameRef<'_, FrameInfo>) {
        let _mute = Mute::new();
        let _ = handle_frame(frame.core, frame.header, decoder, false, &mut drop);
    }

    fn decode(&self, decoder: &mut DecoderState, frame: FrameRef<'_, FrameInfo>) -> Outcome {
        let mut messages = Vec::new();
        let (result, lines) = capture(|| {
            handle_frame(
                frame.core,
                frame.header,
                decoder,
                false,
                &mut |mut message| {
                    trim(&mut message);
                    messages.push(message);
                },
            )
        });
        Outcome {
            messages,
            lines,
            result,
        }
    }

    fn carried_state(&self, decoder: &DecoderState) -> u64 {
        decoder.carried_state()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// The object decoder is in step after two frames, so the fingerprint
    /// holds nothing of what it no longer reads: a run whose start it took
    /// for wrong would be decoded twice, unnoticed.
    #[test]
    fn a_warm_up_of_two_frames_is_enough_for_objects() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/joc_atmos_1s.eac3"
        );
        for (warmup, out_of_step) in [(0, true), (2, false)] {
            let (tx, rx) = mpsc::sync_channel(4);
            let config = Eac3DecoderThreadConfig {
                strict_mode: false,
                input: InputReader::new(path).unwrap(),
                tx,
                pb_clone: None,
            };
            let writer = thread::spawn(move || rx.iter().count());
            let tally = decode(config, 3, RunSize { frames: 5, warmup }).unwrap();
            assert!(writer.join().unwrap() > 20);
            assert_eq!(tally.out_of_step > 0, out_of_step, "{warmup}: {tally:?}");
        }
    }
}
