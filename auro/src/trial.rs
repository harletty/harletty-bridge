// SPDX-License-Identifier: GPL-3.0-or-later
//
// Whether a stream is a carrier: the question every reader of lossless PCM
// asks over its first samples, and the frames held back until it is
// settled.
//
// [`Trial`] runs the detector and says when to stop waiting for it;
// [`Hold`] keeps the frames that wait for its verdict. What is done with
// them then, and how a carrier is unfolded, is each caller's. So is the
// [`Policy`]: the realtime bridge and the offline CLI do not give up at the
// same point.
//
// Nothing here allocates per sample: the detector is allocated on the first
// frame, and a hold grows by one entry per frame until the verdict.

use crate::block::MAX_BLOCK;
use crate::detect::{Detection, Detector};

/// Samples a stream has to declare itself in: past them it is no carrier.
/// Four of the largest blocks: a stream cut mid-block shows its first whole
/// one within two, and the detector latches on the third that agrees.
pub const HOLD_LIMIT: usize = 4 * MAX_BLOCK;

/// Where the callers differ on when a stream is no carrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Samples a stream has to show a first valid block in, on any of its
    /// channels. [`HOLD_LIMIT`] for no limit of its own.
    pub no_block_limit: usize,
    pub wider_frame: WiderFrame,
}

/// What a frame with more channels than its bed says of the stream: one that
/// carries a presentation of another format, which no known carrier does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WiderFrame {
    /// The stream is no carrier, whatever the frame's samples hold.
    NoCarrier,
    /// Nothing: its samples are looked at as any other's.
    Examine,
}

/// What a caller knows of a frame before its samples are looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    /// Channels to detect on: more than the highest channel index the stream
    /// uses. The first frame that has any sets it for the stream.
    pub width: usize,
    /// Samples per channel.
    pub samples: usize,
    /// Whether it has more channels than its bed.
    pub wider_than_bed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Not settled yet.
    Open,
    Carrier(Detection),
    NoCarrier,
}

/// The detector over the first frames of a stream, up to a verdict.
pub struct Trial {
    policy: Policy,
    /// `None` until a frame has channels.
    detector: Option<Detector>,
    samples: usize,
    verdict: Verdict,
}

/// Takes the channels of one frame in, on behalf of a [`Trial`].
pub struct Channels<'a> {
    detector: &'a mut Option<Detector>,
    latched: Option<Detection>,
    any_block: bool,
}

impl Channels<'_> {
    /// The samples of channel `index`, as the integers they were decoded to.
    /// A channel past the stream's width is left out.
    pub fn push(&mut self, index: usize, samples: &[i32]) {
        let Some(detector) = self.detector else {
            return;
        };
        if let Some(detection) = detector.push(index, samples) {
            self.latched = Some(detection);
        }
        self.any_block |= detector.stats(index).valid_blocks > 0;
    }
}

impl Trial {
    pub fn new(policy: Policy) -> Self {
        Self {
            policy,
            detector: None,
            samples: 0,
            verdict: Verdict::Open,
        }
    }

    /// The next frame, whose channels `feed` pushes. Once there is a verdict
    /// it stands, and `feed` is not called.
    pub fn frame(&mut self, shape: Shape, feed: impl FnOnce(&mut Channels)) -> Verdict {
        if self.verdict != Verdict::Open {
            return self.verdict;
        }
        if shape.wider_than_bed && self.policy.wider_frame == WiderFrame::NoCarrier {
            self.verdict = Verdict::NoCarrier;
            return self.verdict;
        }
        if self.detector.is_none() && shape.width > 0 {
            self.detector = Some(Detector::new(shape.width));
        }
        let mut channels = Channels {
            detector: &mut self.detector,
            latched: None,
            any_block: false,
        };
        feed(&mut channels);
        let Channels {
            latched, any_block, ..
        } = channels;
        self.samples = self.samples.saturating_add(shape.samples);
        let limit = if any_block {
            HOLD_LIMIT
        } else {
            self.policy.no_block_limit.min(HOLD_LIMIT)
        };
        if let Some(detection) = latched {
            self.verdict = Verdict::Carrier(detection);
        } else if self.samples > limit {
            self.verdict = Verdict::NoCarrier;
        }
        self.verdict
    }
}

/// A [`Trial`] and the frames that wait for its verdict.
pub struct Hold<T> {
    trial: Trial,
    held: Vec<T>,
}

/// What becomes of the frames of a [`Hold`].
#[derive(Debug, PartialEq, Eq)]
pub enum Settled<T> {
    /// Nothing yet: they are held.
    Open,
    /// Every frame so far, in order, to unfold.
    Carrier(Detection, Vec<T>),
    /// Every frame so far, in order, to play as they are.
    NoCarrier(Vec<T>),
}

impl<T> Hold<T> {
    pub fn new(policy: Policy) -> Self {
        Self {
            trial: Trial::new(policy),
            held: Vec::new(),
        }
    }

    /// Takes the next frame in; `feed` pushes its channels, if they are to
    /// be looked at.
    pub fn frame(
        &mut self,
        frame: T,
        shape: Shape,
        feed: impl FnOnce(&T, &mut Channels),
    ) -> Settled<T> {
        let verdict = self.trial.frame(shape, |channels| feed(&frame, channels));
        self.held.push(frame);
        match verdict {
            Verdict::Open => Settled::Open,
            Verdict::Carrier(detection) => {
                Settled::Carrier(detection, std::mem::take(&mut self.held))
            }
            Verdict::NoCarrier => Settled::NoCarrier(std::mem::take(&mut self.held)),
        }
    }

    /// The caller knows the stream is no carrier, or that it is over: the
    /// frames held, in order, to play as they are.
    pub fn give_up(&mut self) -> Vec<T> {
        self.trial.verdict = Verdict::NoCarrier;
        std::mem::take(&mut self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_blocks::{Lcg, build_block};

    /// Gives up early on a stream without a block, and on a wide frame.
    const HASTY: Policy = Policy {
        no_block_limit: 2 * MAX_BLOCK,
        wider_frame: WiderFrame::NoCarrier,
    };
    /// Looks at everything up to the limit.
    const PATIENT: Policy = Policy {
        no_block_limit: HOLD_LIMIT,
        wider_frame: WiderFrame::Examine,
    };

    const FRAME: usize = 512;

    /// `lead` samples of noise with no sync run in them, then `blocks` valid
    /// blocks of `size` samples, each of configuration `config(n)`.
    fn stream(lead: usize, blocks: u32, size: usize, config: impl Fn(u32) -> u8) -> Vec<i32> {
        let mut lcg = Lcg(9);
        let mut s: Vec<i32> = (0..lead).map(|_| lcg.next() & !1).collect();
        for n in 0..blocks {
            s.extend(build_block(100 + n, size, 3, config(n), 0, &[]));
        }
        s
    }

    fn shape(samples: usize) -> Shape {
        Shape {
            width: 2,
            samples,
            wider_than_bed: false,
        }
    }

    /// Runs `s` through a hold frame by frame, on channel 1 beside a silent
    /// channel 0: how it settled, and after how many samples.
    fn settle(policy: Policy, s: &[i32]) -> (Settled<usize>, usize) {
        let mut hold = Hold::new(policy);
        let silence = [0; FRAME];
        for (n, frame) in s.chunks_exact(FRAME).enumerate() {
            let settled = hold.frame(n, shape(FRAME), |_, channels| {
                channels.push(0, &silence);
                channels.push(1, frame);
            });
            if settled != Settled::Open {
                return (settled, (n + 1) * FRAME);
            }
        }
        (Settled::Open, s.len())
    }

    fn all_up_to(samples: usize) -> Vec<usize> {
        (0..samples / FRAME).collect()
    }

    #[test]
    fn a_carrier_gives_its_frames_back_in_order_under_either_policy() {
        let s = stream(0, 20, 1000, |_| 62);
        for policy in [HASTY, PATIENT] {
            let (settled, at) = settle(policy, &s);
            let Settled::Carrier(detection, frames) = settled else {
                panic!("{settled:?}");
            };
            assert_eq!(detection.block_size, 1000);
            // Three blocks, to the end of the frame that completes the third.
            assert_eq!(at, 3 * 1024);
            assert_eq!(frames, all_up_to(at));
        }
    }

    /// The first valid block ends between the two limits: the policies part.
    #[test]
    fn a_first_block_between_the_limits_is_only_waited_for_by_the_patient() {
        let s = stream(2 * MAX_BLOCK + 1000, 10, 1000, |_| 62);
        let (settled, at) = settle(PATIENT, &s);
        assert!(matches!(settled, Settled::Carrier(..)), "{settled:?}");
        assert!(at > 2 * MAX_BLOCK && at <= HOLD_LIMIT, "{at}");

        let (settled, at) = settle(HASTY, &s);
        assert_eq!(at, 2 * MAX_BLOCK + FRAME);
        assert_eq!(settled, Settled::NoCarrier(all_up_to(at)));
    }

    /// A block that ends on the very last sample of the shorter limit still
    /// counts.
    #[test]
    fn a_first_block_that_ends_at_the_shorter_limit_is_waited_for() {
        let s = stream(2 * MAX_BLOCK - 1024, 10, 1024, |_| 62);
        let (settled, _) = settle(HASTY, &s);
        assert!(matches!(settled, Settled::Carrier(..)), "{settled:?}");
    }

    /// The frame that passes the limit is looked at first: a carrier it
    /// confirms is one.
    #[test]
    fn a_carrier_confirmed_by_the_frame_that_passes_the_limit_is_one() {
        let s = stream(HOLD_LIMIT + 100 - 3000, 10, 1000, |_| 62);
        let (settled, at) = settle(PATIENT, &s);
        assert_eq!(at, HOLD_LIMIT + FRAME);
        assert!(matches!(settled, Settled::Carrier(..)), "{settled:?}");
    }

    /// Valid blocks that never agree on a layout: both wait for the full
    /// limit, and no longer.
    #[test]
    fn blocks_that_do_not_agree_hold_the_stream_up_to_the_limit() {
        let s = stream(0, 40, 1000, |n| if n % 2 == 0 { 62 } else { 50 });
        for policy in [HASTY, PATIENT] {
            let (settled, at) = settle(policy, &s);
            assert_eq!(at, HOLD_LIMIT + FRAME, "{policy:?}");
            assert_eq!(settled, Settled::NoCarrier(all_up_to(at)));
        }
    }

    #[test]
    fn a_stream_without_a_block_is_given_up_on_at_each_policys_limit() {
        let s = stream(3 * HOLD_LIMIT, 0, 1000, |_| 62);
        assert_eq!(settle(HASTY, &s).1, 2 * MAX_BLOCK + FRAME);
        assert_eq!(settle(PATIENT, &s).1, HOLD_LIMIT + FRAME);
    }

    /// A frame wider than its bed: the end of it for one policy, which does
    /// not look at the samples, and a frame like any other for the other.
    #[test]
    fn a_frame_wider_than_its_bed_settles_one_policy_only() {
        let wide = Shape {
            wider_than_bed: true,
            ..shape(FRAME)
        };
        let mut hold = Hold::new(HASTY);
        assert_eq!(hold.frame(0, shape(FRAME), |_, _| ()), Settled::Open);
        let settled = hold.frame(1, wide, |_, _| panic!("looked at"));
        assert_eq!(settled, Settled::NoCarrier(vec![0, 1]));

        let s = stream(0, 20, 1000, |_| 62);
        let mut trial = Trial::new(PATIENT);
        let verdict = s
            .chunks_exact(FRAME)
            .map(|frame| trial.frame(wide, |channels| channels.push(1, frame)))
            .find(|&v| v != Verdict::Open);
        assert!(matches!(verdict, Some(Verdict::Carrier(_))), "{verdict:?}");
    }

    #[test]
    fn a_verdict_stands() {
        let s = stream(0, 4, 1000, |_| 62);
        let mut trial = Trial::new(HASTY);
        let whole = shape(s.len());
        let verdict = trial.frame(whole, |channels| channels.push(1, &s));
        assert!(matches!(verdict, Verdict::Carrier(_)));
        for _ in 0..10 {
            assert_eq!(trial.frame(whole, |_| panic!("looked at")), verdict);
        }
    }

    #[test]
    fn giving_up_returns_what_is_held_and_settles_the_rest() {
        let mut hold = Hold::new(PATIENT);
        for n in 0..3 {
            assert_eq!(hold.frame(n, shape(FRAME), |_, _| ()), Settled::Open);
        }
        assert_eq!(hold.give_up(), [0, 1, 2]);
        assert_eq!(hold.give_up(), []);
        let settled = hold.frame(3, shape(FRAME), |_, _| panic!("looked at"));
        assert_eq!(settled, Settled::NoCarrier(vec![3]));
    }

    /// The width is that of the first frame that has channels; a channel
    /// past it is left out, not a panic. So are shapes no decoder gives.
    #[test]
    fn odd_shapes_are_taken_without_a_panic() {
        let s = stream(0, 4, 1000, |_| 62);
        let mut trial = Trial::new(PATIENT);
        let empty = Shape {
            width: 0,
            ..shape(0)
        };
        assert_eq!(trial.frame(empty, |c| c.push(0, &s)), Verdict::Open);
        assert_eq!(trial.frame(shape(0), |c| c.push(2, &s)), Verdict::Open);
        let verdict = trial.frame(shape(0), |c| c.push(1, &s));
        assert!(matches!(verdict, Verdict::Carrier(_)));

        let mut trial = Trial::new(PATIENT);
        assert_eq!(trial.frame(shape(1), |_| ()), Verdict::Open);
        assert_eq!(trial.frame(shape(usize::MAX), |_| ()), Verdict::NoCarrier);
    }
}
