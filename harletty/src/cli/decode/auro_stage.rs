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
use auro::{Detector, StreamId};
use dca::HdFrame;
use decode_session::speaker::dca_auro_stream;
use std::collections::VecDeque;
use std::sync::Arc;

/// Samples to hold back while waiting for a verdict: three of the largest
/// blocks, which is what the detector needs to latch.
pub(crate) const HOLD_LIMIT: usize = 3 * auro::block::MAX_BLOCK + 4096;

enum Phase {
    /// Detecting; `held` accumulates the frames not yet sent.
    Undecided {
        detector: Detector,
        held: VecDeque<HeldFrame>,
        held_samples: usize,
    },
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
            phase: Phase::Undecided {
                detector: Detector::new(0),
                held: VecDeque::new(),
                held_samples: 0,
            },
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
        let ints = &mut self.ints;
        let channels = frame
            .samples
            .iter()
            .enumerate()
            .filter_map(|(speaker, channel)| channel.as_deref().map(|c| (speaker, c)));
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
            Phase::Undecided {
                detector,
                held,
                held_samples,
            } => {
                if detector.channel_count() == 0 {
                    *detector = Detector::new(frame.samples.len());
                }
                let n = frame.bed_sample_count();
                let mut latched = None;
                for (speaker, channel) in channels {
                    to_ints(channel, ints);
                    if let Some(d) = detector.push(speaker, ints) {
                        latched = Some(d);
                    }
                }
                held.push_back(HeldFrame {
                    frame,
                    presentation,
                    metadata,
                });
                *held_samples += n;
                if let Some(detection) = latched {
                    tx.deliver(Ok(DtsFrameMessage::Auro(detection)));
                    self.start_unfolding(detection, tx);
                } else if *held_samples > HOLD_LIMIT {
                    self.give_up(tx);
                }
            }
        }
    }

    /// A frame without lossless output, as the `message` it goes out as: not
    /// a carrier's.
    pub fn not_a_carrier(&mut self, message: DtsFrameMessage, tx: &impl FrameSink) {
        if matches!(self.phase, Phase::Undecided { .. }) {
            self.give_up(tx);
        }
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
            Phase::Undecided { .. } => self.give_up(tx),
            Phase::Plain => {}
        }
    }

    fn give_up(&mut self, tx: &impl FrameSink) {
        let phase = std::mem::replace(&mut self.phase, Phase::Plain);
        if let Phase::Undecided { held, .. } = phase {
            for h in held {
                tx.deliver(Ok(DtsFrameMessage::Hd {
                    frame: h.frame,
                    presentation: h.presentation,
                    metadata: h.metadata,
                }));
            }
        }
    }

    fn start_unfolding(&mut self, detection: auro::Detection, tx: &impl FrameSink) {
        let phase = std::mem::replace(&mut self.phase, Phase::Plain);
        let Phase::Undecided { held, .. } = phase else {
            return;
        };
        let Some(first) = held.front() else {
            return;
        };
        let channels: Vec<usize> = (0..first.frame.samples.len())
            .filter(|&s| first.frame.samples[s].is_some())
            .collect();
        let ids: Vec<StreamId> = channels
            .iter()
            .map(|&s| StreamId(dca_auro_stream(s)))
            .collect();
        let outputs: Vec<StreamId> = match detection.original.streams() {
            Some(streams) => streams.as_slice().iter().map(|&id| StreamId(id)).collect(),
            None => {
                log::warn!(
                    "Auro-3D layout {:?} has no known stream list; keeping the carrier as is",
                    detection.original
                );
                self.give_up_with(held, tx);
                return;
            }
        };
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

    fn give_up_with(&mut self, held: VecDeque<HeldFrame>, tx: &impl FrameSink) {
        self.phase = Phase::Plain;
        for h in held {
            tx.deliver(Ok(DtsFrameMessage::Hd {
                frame: h.frame,
                presentation: h.presentation,
                metadata: h.metadata,
            }));
        }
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
