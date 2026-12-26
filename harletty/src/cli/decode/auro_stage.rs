// SPDX-License-Identifier: Apache-2.0
//! The Auro-3D stage of the DTS decode thread.
//!
//! A lossless DTS-HD track may be an Auro-Codec carrier: the low bits of
//! its PCM then hold the fold of a larger layout. Whether it is one is only
//! known a few blocks in, and unfolding lags input by a block, so the
//! frames decoded so far are held back until the question is settled. If
//! the carrier is confirmed, the held frames are replayed into the
//! unfolder and the output switches to unfolded frames; if it is not, they
//! go out as they are and the stage steps aside.

use super::auro_unfold::{Budget, CarrierFrame, CarrierSpec, Unfolding, to_ints};
use super::dts_handler::DtsFrameMessage;
use super::dts_thread::FrameSink;
use anyhow::Result;
use auro::trial::HOLD_LIMIT;
use auro::{Detection, Hold, Policy, Settled, Shape, StreamId, WiderFrame};
use dca::HdFrame;
use decode_session::speaker::dca_auro_stream;
use std::sync::Arc;

/// When `decode` and `info`, on DTS and on PCM alike, stop waiting for a
/// carrier to declare itself. Playback, where a wait is heard, gives up
/// sooner on a stream that shows no block; here it has the whole limit.
pub(crate) const POLICY: Policy = Policy {
    no_block_limit: HOLD_LIMIT,
    wider_frame: WiderFrame::Examine,
};

/// How many DCA speaker indices there are: one per bit of a frame's mask.
const DCA_SPEAKERS: usize = u32::BITS as usize;

enum Phase {
    /// Detecting: the frames so far are not sent yet.
    Undecided(Hold<HeldFrame>),
    /// Confirmed: everything flows through the unfolder.
    Unfolding(Unfolding),
    /// Not a carrier (or given up): frames pass straight through.
    Plain,
}

struct HeldFrame {
    frame: Box<HdFrame>,
    presentation: Option<dca::XPresentation>,
    metadata: Option<dca::XMetadata>,
}

pub struct AuroStage {
    phase: Phase,
    /// The threads to unfold on: `None` for the caller's.
    budget: Option<Arc<Budget>>,
    /// One channel of a frame as integers, for the detector.
    ints: Vec<i32>,
}

impl AuroStage {
    pub fn new(budget: Option<Arc<Budget>>) -> Self {
        Self {
            phase: Phase::Undecided(Hold::new(POLICY)),
            budget,
            ints: Vec::new(),
        }
    }

    /// One decoded HD frame with lossless output. Sends whatever can go out
    /// now.
    pub fn frame(
        &mut self,
        frame: Box<HdFrame>,
        presentation: Option<dca::XPresentation>,
        metadata: Option<dca::XMetadata>,
        tx: &impl FrameSink,
    ) {
        match &mut self.phase {
            Phase::Plain => {
                tx.deliver(Ok(DtsFrameMessage::Hd {
                    frame,
                    presentation,
                    metadata,
                }));
            }
            Phase::Unfolding(unfolding) => {
                report(
                    unfolding.frame(CarrierFrame::Hd(frame), &mut forward(tx)),
                    tx,
                );
            }
            Phase::Undecided(hold) => {
                let shape = Shape {
                    width: frame.samples.len(),
                    samples: frame.bed_sample_count(),
                    wider_than_bed: presentation.is_some(),
                };
                let held = HeldFrame {
                    frame,
                    presentation,
                    metadata,
                };
                let ints = &mut self.ints;
                let settled = hold.frame(held, shape, |held, channels| {
                    for (speaker, channel) in held.frame.samples.iter().enumerate() {
                        if let Some(channel) = channel {
                            to_ints(channel, ints);
                            channels.push(speaker, ints);
                        }
                    }
                });
                match settled {
                    Settled::Open => {}
                    Settled::Carrier(detection, held) => {
                        tx.deliver(Ok(DtsFrameMessage::Auro(detection)));
                        self.start_unfolding(detection, held, tx);
                    }
                    Settled::NoCarrier(held) => self.play_plain(held, tx),
                }
            }
        }
    }

    /// A frame without lossless output, as the `message` it goes out as: not
    /// a carrier's.
    pub fn not_a_carrier(&mut self, message: DtsFrameMessage, tx: &impl FrameSink) {
        self.give_up(tx);
        match &mut self.phase {
            Phase::Unfolding(unfolding) => {
                report(unfolding.other(message, &mut forward(tx)), tx);
            }
            _ => tx.deliver(Ok(message)),
        }
    }

    /// The input failed: sends what the frames so far give, as one thread has
    /// by then.
    pub fn flush(&mut self, tx: &impl FrameSink) {
        if let Phase::Unfolding(unfolding) = &mut self.phase {
            report(unfolding.flush(&mut forward(tx)), tx);
        }
    }

    /// Input is over: release what the latency held back.
    pub fn finish(&mut self, tx: &impl FrameSink) {
        match &mut self.phase {
            Phase::Unfolding(unfolding) => {
                let finished = unfolding.finish(&mut forward(tx));
                report(finished.map(log_complete), tx);
            }
            Phase::Undecided(_) => self.give_up(tx),
            Phase::Plain => {}
        }
    }

    /// Undecided, the stream is no carrier.
    fn give_up(&mut self, tx: &impl FrameSink) {
        if let Phase::Undecided(hold) = &mut self.phase {
            let held = hold.give_up();
            self.play_plain(held, tx);
        }
    }

    fn play_plain(&mut self, held: Vec<HeldFrame>, tx: &impl FrameSink) {
        self.phase = Phase::Plain;
        for h in held {
            tx.deliver(Ok(DtsFrameMessage::Hd {
                frame: h.frame,
                presentation: h.presentation,
                metadata: h.metadata,
            }));
        }
    }

    fn start_unfolding(&mut self, detection: Detection, held: Vec<HeldFrame>, tx: &impl FrameSink) {
        let (Some(first), Some(outputs)) = (held.first(), detection.outputs()) else {
            log::warn!(
                "Auro-3D layout {:?} has no known stream list; keeping the carrier as is",
                detection.original
            );
            self.play_plain(held, tx);
            return;
        };
        // Every channel of the held frames, not only the first one's, and
        // those of the carrier's layout that none has yet: a channel that
        // starts later plays from there on, but for one that starts after the
        // verdict and is not in the layout.
        let layout = detection.carrier.streams();
        let in_layout = |speaker| {
            let stream = dca_auro_stream(speaker);
            layout.is_some_and(|streams| streams.as_slice().contains(&stream))
        };
        let in_a_frame = |speaker| {
            let mut frames = held.iter().map(|h| &h.frame.samples);
            frames.any(|samples| matches!(samples.get(speaker), Some(Some(_))))
        };
        let channels: Vec<usize> = (0..DCA_SPEAKERS)
            .filter(|&speaker| in_a_frame(speaker) || in_layout(speaker))
            .collect();
        let ids: Vec<StreamId> = channels
            .iter()
            .map(|&s| StreamId(dca_auro_stream(s)))
            .collect();
        let carrier = CarrierSpec {
            channels,
            ids,
            outputs,
            block_size: usize::from(detection.block_size),
            sample_rate: first.frame.sample_rate,
        };
        let mut unfolding = Unfolding::new(carrier, self.budget.clone());
        // Replay what was held.
        for h in held {
            report(
                unfolding.frame(CarrierFrame::Hd(h.frame), &mut forward(tx)),
                tx,
            );
        }
        self.phase = Phase::Unfolding(unfolding);
    }
}

fn log_complete(errors: u64) {
    log::info!("Auro-3D unfold complete: {errors} blocks failed to decode");
}

/// `tx` as the unfolding's sink.
fn forward(tx: &impl FrameSink) -> impl FnMut(DtsFrameMessage) -> Result<()> + '_ {
    |message| {
        tx.deliver(Ok(message));
        Ok(())
    }
}

/// Sends the unfolding's error on, if it failed: the writer stops at it.
fn report(result: Result<()>, tx: &impl FrameSink) {
    if let Err(err) = result {
        tx.deliver(Err(err));
    }
}

#[cfg(test)]
mod tests {
    use super::super::auro_unfold::test_blocks::{Lcg, build_block};
    use super::*;
    use std::sync::mpsc;

    const FRAME: usize = 512;

    /// Sends `lead` samples of noise without a sync run, then a carrier,
    /// through the stage: whether it was unfolded, and the samples out.
    fn decode_after(lead: usize, presentation: Option<dca::XPresentation>) -> (bool, usize, usize) {
        let mut lcg = Lcg(9);
        let mut stream: Vec<i32> = (0..lead).map(|_| lcg.next() & !1).collect();
        for n in 0..12 {
            stream.extend(build_block(100 + n, 1000, 3, 62, 0, &[]));
        }
        stream.truncate(stream.len() / FRAME * FRAME);
        let (tx, rx) = mpsc::sync_channel(1000);
        let mut stage = AuroStage::new(None);
        for samples in stream.chunks(FRAME) {
            let channel: Vec<f32> = samples.iter().map(|&s| s as f32 / 8_388_608.0).collect();
            let frame = HdFrame {
                sample_rate: 48_000,
                // L and R.
                samples: vec![None, Some(channel.clone()), Some(channel)],
                lossless: true,
                ..HdFrame::default()
            };
            stage.frame(Box::new(frame), presentation, None, &tx);
        }
        stage.finish(&tx);
        drop(tx);
        let (mut unfolded, mut out) = (false, 0);
        for message in rx {
            match message.unwrap() {
                DtsFrameMessage::Auro(_) => unfolded = true,
                DtsFrameMessage::AuroFrame(frame) => {
                    assert!(unfolded);
                    out += frame.samples.len() / frame.streams.len();
                }
                DtsFrameMessage::Hd { frame, .. } => {
                    assert!(!unfolded);
                    out += frame.bed_sample_count();
                }
                DtsFrameMessage::Core(_) => unreachable!(),
            }
        }
        (unfolded, out, stream.len())
    }

    /// `decode` has the time playback has not: a carrier whose first block
    /// comes after two of the largest blocks is unfolded, from its first
    /// sample on, and one past the limit is not.
    #[test]
    fn a_carrier_is_waited_for_up_to_the_limit() {
        for (lead, carrier) in [(0, true), (10_000, true), (HOLD_LIMIT, false)] {
            let (unfolded, out, samples) = decode_after(lead, None);
            assert_eq!((unfolded, out), (carrier, samples), "after {lead}");
        }
    }

    /// A frame that carries a presentation is looked at as any other.
    #[test]
    fn a_presentation_does_not_settle_it() {
        let (unfolded, out, samples) = decode_after(0, Some(dca::XPresentation::Height));
        assert_eq!((unfolded, out), (true, samples));
    }

    /// The DCA speakers of a 4.0 carrier: L, R, Ls and Rs.
    const FOUR: &[usize] = &[1, 2, 3, 4];

    /// The frame the verdict on [`FOUR`] comes with is before this one.
    const DECIDED: usize = 12;

    /// Frames enough for more than two segments.
    const FRAMES: usize = 300;

    /// What came out of the stage: the messages, as rows of eight channels.
    type Unfolded = Vec<Vec<[i32; 8]>>;

    /// Decodes a 4.0 carrier (4.0_4H) whose frames have the channels `present`
    /// lists, those of [`FOUR`] or C, on `threads` threads. The frames are of
    /// three lengths in turn. Every channel's blocks run on whether a frame has
    /// it or not. With `filled`, a frame has as zeros the channels that only
    /// others have. Returns the samples put in, the frame the verdict came
    /// with, and what came out.
    fn decode_changing(
        present: &[&[usize]],
        filled: bool,
        threads: usize,
    ) -> (usize, usize, Unfolded) {
        let lengths = || [512usize, 256, 1024].into_iter().cycle();
        let total: usize = lengths().take(present.len()).sum();
        // The blocks of each hold its own stream and its height's in turn.
        let carrier: Vec<Vec<f32>> = [[2u8, 9], [0, 9], [1, 10], [4, 13], [5, 14]]
            .iter()
            .map(|ids| {
                (0..total.div_ceil(1000))
                    .flat_map(|n| {
                        let seed = 1000 * u32::from(ids[0]) + n as u32;
                        build_block(seed, 1000, 3, 20, ids[n % 2], &[])
                    })
                    .map(|s| s as f32 / 8_388_608.0)
                    .collect()
            })
            .collect();
        let (tx, rx) = mpsc::sync_channel(1000);
        let mut stage = AuroStage::new((threads > 1).then(|| Budget::new(threads)));
        let (mut start, mut verdict) = (0, usize::MAX);
        for (n, (has, len)) in present.iter().zip(lengths()).enumerate() {
            let mut samples = vec![None; 32];
            for (speaker, channel) in carrier.iter().enumerate() {
                let elsewhere = present.iter().any(|has| has.contains(&speaker));
                samples[speaker] = match has.contains(&speaker) {
                    true => Some(channel[start..start + len].to_vec()),
                    false => (filled && elsewhere).then(|| vec![0.0; len]),
                };
            }
            let frame = HdFrame {
                sample_rate: 48_000,
                samples,
                lossless: true,
                ..HdFrame::default()
            };
            stage.frame(Box::new(frame), None, None, &tx);
            if matches!(stage.phase, Phase::Unfolding(_)) {
                verdict = verdict.min(n);
            }
            start += len;
        }
        stage.finish(&tx);
        drop(tx);
        let mut out = Vec::new();
        for message in rx {
            match message.unwrap() {
                DtsFrameMessage::Auro(_) => {}
                DtsFrameMessage::AuroFrame(frame) => {
                    assert_eq!(frame.streams.len(), 8);
                    let rows = frame.samples.chunks_exact(8);
                    out.push(rows.map(|row| row.try_into().unwrap()).collect());
                }
                _ => panic!("not unfolded"),
            }
        }
        (total, verdict, out)
    }

    /// Checks that a carrier with the channels `present` lists comes out
    /// whole, on one thread and on several, and message for message as if each
    /// frame had the channels it lacks, silent: none is out of step with the
    /// others. Returns the frame the verdict came with, and the samples out.
    fn unfolds_as_if_silent(present: &[&[usize]]) -> (usize, Vec<[i32; 8]>) {
        let (total, _, expected) = decode_changing(present, true, 1);
        let mut decided = 0;
        for threads in [1, 4] {
            let (_, verdict, out) = decode_changing(present, false, threads);
            let samples: usize = out.iter().map(Vec::len).sum();
            assert_eq!(samples, total, "{threads} threads");
            let differs = out.iter().zip(&expected).position(|(a, b)| a != b);
            assert_eq!(
                differs, None,
                "{threads} threads: first message that differs"
            );
            assert_eq!(out.len(), expected.len(), "{threads} threads");
            decided = verdict;
        }
        (decided, expected.concat())
    }

    /// Whether output channel `channel` plays anywhere in `rows`.
    fn plays(rows: &[[i32; 8]], channel: usize) -> bool {
        rows.iter().any(|row| row[channel] != 0)
    }

    /// What is left of `rows` past the first `frames` frames.
    fn past(rows: &[[i32; 8]], frames: usize) -> &[[i32; 8]] {
        let lengths = [512, 256, 1024].into_iter().cycle();
        &rows[lengths.take(frames).sum::<usize>()..]
    }

    /// Channels lost before the verdict, or after it: the others play on, the
    /// heights they carry too.
    #[test]
    fn a_lost_channel_holds_nothing_back() {
        for lost in [1, 100] {
            let mut present = vec![FOUR; FRAMES];
            present[lost..].fill(&[1, 2]);
            let (verdict, rows) = unfolds_as_if_silent(&present);
            assert!(verdict < DECIDED && (lost < verdict) == (lost == 1));
            let rest = past(&rows, lost + 4);
            assert!((0..2).chain(4..6).all(|channel| plays(rest, channel)));
            assert!((2..4).chain(6..8).all(|channel| !plays(rest, channel)));
        }
    }

    /// Channels lost and back: both before the verdict, on either side of it,
    /// and both after it.
    #[test]
    fn a_channel_that_comes_back_plays_in_step() {
        for gone in [1..2, 1..40, 100..103, 100..200] {
            let mut present = vec![FOUR; FRAMES];
            present[gone.clone()].fill(&[1]);
            let (verdict, rows) = unfolds_as_if_silent(&present);
            assert!(verdict < DECIDED);
            assert_eq!(gone.end <= verdict, gone.end == 2);
            let back = past(&rows, gone.end + 4);
            assert!((0..8).all(|channel| plays(back, channel)), "{gone:?}");
        }
    }

    /// Channels the first frame does not have, or no frame before the verdict,
    /// play from where they start.
    #[test]
    fn a_channel_that_starts_late_plays() {
        for starts in [1, 100] {
            let mut present = vec![FOUR; FRAMES];
            present[..starts].fill(&[1, 2]);
            let (verdict, rows) = unfolds_as_if_silent(&present);
            assert!(verdict < DECIDED && (starts < verdict) == (starts == 1));
            let started = past(&rows, starts + 4);
            assert!((0..8).all(|channel| plays(started, channel)));
        }
    }

    /// So does one that is not in the carrier's layout, if it starts before the
    /// verdict: here C, which holds a part of L's height.
    #[test]
    fn a_channel_outside_the_layout_plays_once_seen() {
        let mut present = vec![&[0usize, 1, 2, 3, 4][..]; FRAMES];
        present[0] = FOUR;
        let (_, with) = unfolds_as_if_silent(&present);
        let (_, without) = unfolds_as_if_silent(&[FOUR; FRAMES]);
        assert!(past(&with, 4) != past(&without, 4));
    }

    /// Frames that share no channel with the one before, on either side of the
    /// verdict.
    #[test]
    fn frames_with_no_channel_in_common_stay_in_step() {
        let mut present = vec![FOUR; FRAMES];
        present[0] = &[1];
        present[1] = &[4];
        present[150] = &[3];
        present[151] = &[2];
        let (_, rows) = unfolds_as_if_silent(&present);
        assert!((0..8).all(|channel| plays(past(&rows, 6), channel)));
    }
}
