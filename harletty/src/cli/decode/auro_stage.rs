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
        let channels: Vec<usize> = (0..first.frame.samples.len())
            .filter(|&s| first.frame.samples[s].is_some())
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
}
