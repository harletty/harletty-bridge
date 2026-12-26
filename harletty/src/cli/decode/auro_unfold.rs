// SPDX-License-Identifier: Apache-2.0
//! The unfolding of a confirmed Auro-3D carrier, on one thread or several.
//!
//! A block is decoded from its own samples alone, so the stream is cut into
//! segments, each unfolded by an [`Unfolder`] of its own that first takes in
//! the samples just before it, output dropped. The results go out in stream
//! order, and frame by frame: they are the messages one unfolder over the
//! whole stream gives, not only the same samples.
//!
//! That holds as long as nothing outlives its block, which the unfolder
//! notes ([`Unfolder::carries_over`]). When something did, the segments
//! within its reach are unfolded again in order, by the unfolder that ran
//! through the one before. So is all that follows a frame whose carrier
//! channels are not all as long: from there on they are out of step with each
//! other, by an amount only that unfolder has. A channel a frame does not have
//! at all is silent for its length, and stays in step.

use super::dts_handler::{AuroFrame, DtsFrameMessage};
use anyhow::{Result, anyhow};
use auro::block::MAX_BLOCK;
use auro::unfold::{MAX_PUSH, MEMORY};
use auro::{StreamId, Unfolder};
use dca::HdFrame;
use std::collections::VecDeque;
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

/// Samples of a segment: about 1.4 s at 48 kHz, against which the samples
/// taken in before it (about 5000) count for little.
const SEGMENT: usize = 1 << 16;

/// Frames and other messages a segment is cut at, however few samples they
/// hold: 128 frames of 512 samples make a segment.
const SEGMENT_FRAMES: usize = 256;

const PCM_SCALE: f32 = 8_388_608.0;

/// The threads of a decode, shared by the workers that decode its frames and
/// those that unfold them: there are as many of each as `threads`, and as
/// many of them at work in all. The thread that puts the runs back in order,
/// and decodes some again, comes on top.
pub struct Budget {
    threads: usize,
    free: Mutex<usize>,
    freed: Condvar,
}

/// A thread's worth of work, given back when dropped.
pub struct Turn<'a>(&'a Budget);

impl Budget {
    pub fn new(threads: usize) -> Arc<Self> {
        Arc::new(Self {
            threads,
            free: Mutex::new(threads),
            freed: Condvar::new(),
        })
    }

    /// Waits for a turn to work. To be held while computing only, never
    /// while waiting for another thread.
    pub fn turn(&self) -> Turn<'_> {
        let free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        let mut free = self
            .freed
            .wait_while(free, |free| *free == 0)
            .unwrap_or_else(|e| e.into_inner());
        *free -= 1;
        Turn(self)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.0.freed.notify_one();
    }
}

/// What there is to unfold, and into what.
pub struct CarrierSpec {
    /// Which channel of a frame each carrier channel is. It is silent over a
    /// frame that does not have it.
    pub channels: Vec<usize>,
    /// The bed stream each carrier channel plays as.
    pub ids: Vec<StreamId>,
    pub outputs: Vec<StreamId>,
    /// The length of its blocks, by which the output lags the input.
    pub block_size: usize,
    pub sample_rate: u32,
}

/// The samples of a frame of the carrier, by channel.
pub enum CarrierFrame {
    Hd(Box<HdFrame>),
    Pcm(Vec<Vec<i32>>),
}

impl CarrierFrame {
    /// The samples of `channel`; `ints` may hold them. Silence if the frame
    /// does not have it: the unfolder puts out what every channel has
    /// reached, so one left behind would hold the others back for good.
    fn channel<'a>(&'a self, channel: usize, ints: &'a mut Vec<i32>) -> &'a [i32] {
        match self {
            Self::Hd(frame) => {
                if let Some(Some(samples)) = frame.samples.get(channel) {
                    to_ints(samples, ints);
                    return ints;
                }
            }
            Self::Pcm(channels) => {
                if let Some(samples) = channels.get(channel) {
                    return samples;
                }
            }
        }
        ints.clear();
        ints.resize(self.sample_count(), 0);
        ints
    }

    /// The samples in the first channel the frame has, of the carrier or not:
    /// in each of them, but for a frame that is not even.
    fn sample_count(&self) -> usize {
        match self {
            Self::Hd(frame) => frame.bed_sample_count(),
            Self::Pcm(channels) => channels.first().map_or(0, Vec::len),
        }
    }

    fn channel_len(&self, channel: usize) -> Option<usize> {
        match self {
            Self::Hd(frame) => Some(frame.samples.get(channel)?.as_ref()?.len()),
            Self::Pcm(channels) => channels.get(channel).map(Vec::len),
        }
    }

    /// The samples in each channel of `carrier`, if all the frame has are as
    /// long, and short enough for the unfolder's ring to hold them beside
    /// those it lags by.
    fn len(&self, carrier: &CarrierSpec) -> Option<usize> {
        let count = self.sample_count();
        let mut lens = carrier.channels.iter().map(|&c| self.channel_len(c));
        // One it does not have is silent for `count` samples.
        let even = lens.all(|len| len.is_none_or(|len| len == count));
        (count <= MEMORY - 2 * MAX_BLOCK && even).then_some(count)
    }
}

/// `channel` as the 24-bit integers it was decoded from: a lossless frame's
/// floats are them over 2^23, exactly, so the side channel in their low bits
/// survives the round trip, with nothing to round.
pub(super) fn to_ints(channel: &[f32], ints: &mut Vec<i32>) {
    ints.clear();
    ints.extend(channel.iter().map(|&v| (v * PCM_SCALE) as i32));
}

/// Where the messages go; an error stops the decode.
type Sink<'a> = &'a mut dyn FnMut(DtsFrameMessage) -> Result<()>;

/// The unfolding of a carrier: frames in, messages out, in order.
pub struct Unfolding {
    carrier: Arc<CarrierSpec>,
    way: Way,
}

enum Way {
    /// On the caller's thread.
    Here(Run),
    Pool(Box<Pool>),
}

impl Unfolding {
    /// On as many threads as `budget` has, or on the caller's without one.
    pub fn new(carrier: CarrierSpec, budget: Option<Arc<Budget>>) -> Self {
        Self::cut_every(SEGMENT, carrier, budget)
    }

    fn cut_every(segment: usize, carrier: CarrierSpec, budget: Option<Arc<Budget>>) -> Self {
        let carrier = Arc::new(carrier);
        let way = match budget {
            None => Way::Here(Run::new(carrier.clone())),
            Some(budget) => Way::Pool(Box::new(Pool::new(segment, carrier.clone(), budget))),
        };
        Self { carrier, way }
    }

    /// The next frame of the carrier. Sends what is ready.
    pub fn frame(&mut self, frame: CarrierFrame, sink: Sink) -> Result<()> {
        match &mut self.way {
            Way::Here(run) => send(&self.carrier, run.push(&frame), sink),
            Way::Pool(pool) => {
                pool.push(frame);
                pool.release(false, sink)
            }
        }
    }

    /// A message for after what the frames so far give.
    pub fn other(&mut self, message: DtsFrameMessage, sink: Sink) -> Result<()> {
        match &mut self.way {
            Way::Here(_) => sink(message),
            Way::Pool(pool) => {
                pool.frames.push(None);
                pool.others.push(message);
                pool.cut_if_full();
                pool.release(false, sink)
            }
        }
    }

    /// Waits for what the frames so far give, and sends it.
    pub fn flush(&mut self, sink: Sink) -> Result<()> {
        match &mut self.way {
            Way::Here(_) => Ok(()),
            Way::Pool(pool) => {
                pool.cut(false);
                pool.release(true, sink)
            }
        }
    }

    /// Input is over: release what the latency held back. Returns how many
    /// blocks passed their checks and did not decode.
    pub fn finish(&mut self, sink: Sink) -> Result<u64> {
        match &mut self.way {
            Way::Here(run) => {
                send(&self.carrier, run.finish(), sink)?;
                Ok(run.unfolder.decode_errors())
            }
            Way::Pool(pool) => {
                pool.cut(true);
                pool.release(true, sink)?;
                log::debug!(
                    "{} segments unfolded, {} of them again in order",
                    pool.segments,
                    pool.again
                );
                Ok(pool.errors)
            }
        }
    }
}

fn send(carrier: &CarrierSpec, samples: Vec<i32>, sink: Sink) -> Result<()> {
    if samples.is_empty() {
        return Ok(());
    }
    sink(DtsFrameMessage::AuroFrame(Box::new(AuroFrame {
        sample_rate: carrier.sample_rate,
        streams: carrier.outputs.clone(),
        samples,
    })))
}

/// An unfolder run through a stretch of the stream.
struct Run {
    carrier: Arc<CarrierSpec>,
    unfolder: Unfolder,
    ints: Vec<i32>,
}

impl Run {
    fn new(carrier: Arc<CarrierSpec>) -> Self {
        let mut unfolder = Unfolder::new(&carrier.ids, &carrier.outputs);
        unfolder.set_latency(carrier.block_size);
        Self {
            carrier,
            unfolder,
            ints: Vec::new(),
        }
    }

    /// Takes a frame in; what can go out then, interleaved.
    fn push(&mut self, frame: &CarrierFrame) -> Vec<i32> {
        for (index, &channel) in self.carrier.channels.iter().enumerate() {
            for chunk in frame.channel(channel, &mut self.ints).chunks(MAX_PUSH) {
                self.unfolder.push(index, chunk);
            }
        }
        self.ready()
    }

    fn finish(&mut self) -> Vec<i32> {
        self.unfolder.finish();
        self.ready()
    }

    fn ready(&mut self) -> Vec<i32> {
        let outputs = &self.carrier.outputs;
        let mut samples = vec![0; self.unfolder.ready() * outputs.len()];
        self.unfolder.take(outputs, &mut samples);
        samples
    }

    /// Takes the frames of `segment` in: what each gives, and how many blocks
    /// failed to decode.
    fn segment(&mut self, segment: &Segment) -> (Vec<Vec<i32>>, u64) {
        let before = self.unfolder.decode_errors();
        let frames = segment.frames.iter();
        let mut out: Vec<_> = frames
            .map(|frame| frame.as_ref().map_or_else(Vec::new, |f| self.push(f)))
            .collect();
        if segment.last {
            out.push(self.finish());
        }
        (out, self.unfolder.decode_errors() - before)
    }
}

/// A stretch of the stream to unfold on its own.
struct Segment {
    /// The frames before it that its blocks may start in.
    lead: Vec<Arc<CarrierFrame>>,
    /// Its frames; `None` where another message comes between them.
    frames: Vec<Option<Arc<CarrierFrame>>>,
    /// The samples before its first frame, and up to the end of its last.
    start: u64,
    end: u64,
    /// Whether the input ends with it.
    last: bool,
    /// How even the channels are kept up to its end.
    even: Even,
}

#[derive(Clone, Copy, PartialEq)]
enum Even {
    Yes,
    /// Up to a frame of this segment.
    UpToHere,
    /// Not since an earlier segment: there is no unfolding it on its own.
    No,
}

/// What a worker made of a segment.
#[derive(Default)]
struct Unfolded {
    out: Vec<Vec<i32>>,
    errors: u64,
    /// The unfolder, when what follows may depend on it.
    run: Option<Run>,
}

impl Unfolded {
    fn of(carrier: &Arc<CarrierSpec>, segment: &Segment) -> Self {
        if segment.even == Even::No {
            return Self::default();
        }
        let mut run = Run::new(carrier.clone());
        for frame in &segment.lead {
            run.push(frame);
        }
        let (out, errors) = run.segment(segment);
        let needed = run.unfolder.carries_over() || segment.even != Even::Yes;
        Self {
            out,
            errors,
            run: needed.then_some(run),
        }
    }
}

struct Task {
    segment: Arc<Segment>,
    to: mpsc::SyncSender<Unfolded>,
}

/// A segment on its way through the workers.
struct Waiting {
    segment: Arc<Segment>,
    /// The messages that go where `segment.frames` has none.
    others: Vec<DtsFrameMessage>,
    unfolded: mpsc::Receiver<Unfolded>,
}

struct Pool {
    carrier: Arc<CarrierSpec>,
    /// `None` once the pool is being dropped.
    tasks: Option<mpsc::Sender<Task>>,
    workers: Vec<thread::JoinHandle<()>>,
    segment_len: u64,

    // The segment being filled, as in `Segment` and `Waiting`.
    lead: Vec<Arc<CarrierFrame>>,
    frames: Vec<Option<Arc<CarrierFrame>>>,
    others: Vec<DtsFrameMessage>,
    start: u64,
    end: u64,
    even: Even,

    waiting: VecDeque<Waiting>,
    /// The unfolder that ran through the last segment sent, and the sample up
    /// to which segments may start and still depend on it.
    in_order: Option<(Run, u64)>,
    errors: u64,
    segments: u64,
    again: u64,
}

impl Pool {
    fn new(segment_len: usize, carrier: Arc<CarrierSpec>, budget: Arc<Budget>) -> Self {
        let (tasks, queue) = mpsc::channel::<Task>();
        let queue = Arc::new(Mutex::new(queue));
        let workers = (0..budget.threads)
            .map(|_| {
                let (queue, carrier, budget) = (queue.clone(), carrier.clone(), budget.clone());
                thread::spawn(move || {
                    loop {
                        let task = queue.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        let Ok(Task { segment, to }) = task else {
                            return;
                        };
                        let turn = budget.turn();
                        let unfolded = Unfolded::of(&carrier, &segment);
                        drop(turn);
                        let _ = to.send(unfolded);
                    }
                })
            })
            .collect();
        Self {
            carrier,
            tasks: Some(tasks),
            workers,
            segment_len: segment_len as u64,
            lead: Vec::new(),
            frames: Vec::new(),
            others: Vec::new(),
            start: 0,
            end: 0,
            even: Even::Yes,
            waiting: VecDeque::new(),
            in_order: None,
            errors: 0,
            segments: 0,
            again: 0,
        }
    }

    fn push(&mut self, frame: CarrierFrame) {
        match frame.len(&self.carrier) {
            Some(0) => return,
            Some(len) => self.end += len as u64,
            None if self.even == Even::Yes => self.even = Even::UpToHere,
            None => {}
        }
        self.frames.push(Some(Arc::new(frame)));
        self.cut_if_full();
    }

    fn cut_if_full(&mut self) {
        if self.end - self.start >= self.segment_len || self.frames.len() >= SEGMENT_FRAMES {
            self.cut(false);
        }
    }

    /// Hands the segment being filled to the workers.
    fn cut(&mut self, last: bool) {
        // The next segment gives its samples from a block length before it
        // starts, and blocks that hold them start up to `MAX_BLOCK` earlier.
        let reach = MAX_BLOCK + self.carrier.block_size;
        let mut len = 0;
        let before = self.frames.iter().flatten().rev();
        let mut lead: Vec<_> = before
            .chain(self.lead.iter().rev())
            .take_while(|frame| {
                let wanted = len < reach;
                len += frame.len(&self.carrier).unwrap_or(0);
                wanted && self.even == Even::Yes
            })
            .cloned()
            .collect();
        lead.reverse();

        let segment = Arc::new(Segment {
            lead: std::mem::replace(&mut self.lead, lead),
            frames: std::mem::take(&mut self.frames),
            start: self.start,
            end: self.end,
            last,
            even: self.even,
        });
        self.start = self.end;
        if self.even == Even::UpToHere {
            self.even = Even::No;
        }
        let (to, unfolded) = mpsc::sync_channel(1);
        self.waiting.push_back(Waiting {
            segment: segment.clone(),
            others: std::mem::take(&mut self.others),
            unfolded,
        });
        let tasks = self.tasks.as_ref().expect("held until the drop");
        // Without a worker left to take it, `release` finds no result.
        let _ = tasks.send(Task { segment, to });
    }

    /// Sends what is done, in order. Waits for the oldest segment while there
    /// are more than enough to keep the workers busy, or for `all` of them.
    fn release(&mut self, all: bool, sink: Sink) -> Result<()> {
        while let Some(oldest) = self.waiting.front() {
            let unfolded = if all || self.waiting.len() > self.workers.len() + 2 {
                oldest.unfolded.recv().ok()
            } else {
                match oldest.unfolded.try_recv() {
                    Ok(unfolded) => Some(unfolded),
                    Err(TryRecvError::Empty) => return Ok(()),
                    Err(TryRecvError::Disconnected) => None,
                }
            };
            let unfolded = unfolded.ok_or_else(|| anyhow!("Auro-3D unfolding thread panicked"))?;
            let Some(Waiting {
                segment, others, ..
            }) = self.waiting.pop_front()
            else {
                return Ok(());
            };

            let mut others = others.into_iter();
            let mut out = self.in_step(&segment, unfolded).into_iter();
            for frame in &segment.frames {
                let samples = out.next().unwrap_or_default();
                match frame {
                    Some(_) => send(&self.carrier, samples, sink)?,
                    None => others.next().map_or(Ok(()), &mut *sink)?,
                }
            }
            out.try_for_each(|samples| send(&self.carrier, samples, sink))?;
        }
        Ok(())
    }

    /// What one unfolder over the whole stream makes of `segment`, the next
    /// in order: what the worker made of it, unless the segments before it
    /// show in it.
    fn in_step(&mut self, segment: &Segment, unfolded: Unfolded) -> Vec<Vec<i32>> {
        self.segments += 1;
        let Unfolded {
            mut out,
            mut errors,
            run,
        } = unfolded;
        let reach = match (segment.even, &run) {
            (Even::Yes, None) => 0,
            (Even::Yes, Some(_)) => segment.end + MEMORY as u64,
            _ => u64::MAX,
        };
        let in_order = self.in_order.take();
        self.in_order = match in_order.filter(|&(_, until)| segment.start < until) {
            Some((mut run, until)) => {
                self.again += 1;
                (out, errors) = run.segment(segment);
                Some((run, until.max(reach)))
            }
            None => run.map(|run| (run, reach)),
        };
        self.errors += errors;
        out
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.tasks = None;
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
#[path = "../../../../auro/tests/blocks/mod.rs"]
pub(super) mod test_blocks;

#[cfg(test)]
mod tests {
    use super::test_blocks::{Lcg, rough_carrier};
    use super::*;
    use auro::{ChannelConfig, Detection, Layout};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn spec() -> CarrierSpec {
        CarrierSpec {
            channels: vec![0, 1, 2],
            ids: vec![StreamId(0), StreamId(1), StreamId(2)],
            outputs: vec![StreamId(0), StreamId(1), StreamId(2), StreamId(9)],
            block_size: 1000,
            sample_rate: 48_000,
        }
    }

    /// Three channels of a carrier, `wild` over the lengths it is true for.
    fn channels(seed: u32, stretches: &[(usize, bool)]) -> Vec<Vec<i32>> {
        let len = stretches.iter().map(|s| s.0).sum();
        (0..3)
            .map(|channel| {
                let stretches = stretches.iter().enumerate();
                let mut samples: Vec<i32> = stretches
                    .flat_map(|(i, &(len, wild))| {
                        rough_carrier(100 * seed + 10 * i as u32 + channel, len, wild)
                    })
                    .collect();
                samples.truncate(len);
                samples
            })
            .collect()
    }

    enum Input {
        Frame(Vec<Vec<i32>>),
        /// A message of another kind, told from the others by a number.
        Other(u16),
    }

    /// `channels` in frames of `frame` samples, other messages here and there.
    fn input(channels: &[Vec<i32>], frame: usize) -> Vec<Input> {
        let mut lcg = Lcg(frame as u32);
        let mut input = Vec::new();
        for start in (0..channels[0].len()).step_by(frame) {
            let end = (start + frame).min(channels[0].len());
            let columns = channels.iter().map(|c| c[start..end].to_vec()).collect();
            input.push(Input::Frame(columns));
            while lcg.next() >> 8 & 15 == 0 {
                input.push(Input::Other(input.len() as u16));
            }
        }
        input
    }

    /// A message out: the samples, or the number of another message.
    type Sent = Result<Vec<i32>, u16>;

    /// Every message of an unfolding of `input`, the blocks that failed, and
    /// of the segments how many there were and how many were unfolded again.
    fn unfold(input: &[Input], threads: usize, segment: usize) -> (Vec<Sent>, u64, (u64, u64)) {
        let mut sent = Vec::new();
        let sink: Sink = &mut |message| {
            sent.push(match message {
                DtsFrameMessage::AuroFrame(frame) => Ok(frame.samples),
                DtsFrameMessage::Auro(other) => Err(other.block_size),
                _ => unreachable!("not put in"),
            });
            Ok(())
        };
        let budget = (threads > 1).then(|| Budget::new(threads));
        let mut unfolding = Unfolding::cut_every(segment, spec(), budget);
        for item in input {
            match item {
                Input::Frame(columns) => unfolding
                    .frame(CarrierFrame::Pcm(columns.clone()), sink)
                    .unwrap(),
                &Input::Other(block_size) => {
                    let other = DtsFrameMessage::Auro(Detection {
                        config: ChannelConfig(0),
                        original: Layout(0),
                        carrier: Layout(0),
                        block_size,
                    });
                    unfolding.other(other, sink).unwrap();
                }
            }
            if let Way::Pool(pool) = &unfolding.way {
                assert!(pool.waiting.len() <= threads + 2, "more and more waits");
            }
        }
        let errors = unfolding.finish(sink).unwrap();
        let segments = match &unfolding.way {
            Way::Here(_) => (0, 0),
            Way::Pool(pool) => (pool.segments, pool.again),
        };
        (sent, errors, segments)
    }

    /// Checks that `input` unfolds in segments of several lengths as it does
    /// in one go; returns the shares of the segments unfolded again.
    fn agree(input: &[Input]) -> Vec<(u64, u64)> {
        let (expected, errors, _) = unfold(input, 1, 0);
        assert!(errors > 10, "{errors} blocks that do not decode");
        [(2, 1), (3, 700), (5, 9000), (2, 40_000)]
            .into_iter()
            .map(|(threads, segment)| {
                let (sent, failed, segments) = unfold(input, threads, segment);
                assert!(sent == expected, "segments of {segment}");
                assert_eq!(failed, errors, "segments of {segment}");
                segments
            })
            .collect()
    }

    #[test]
    fn segments_unfold_as_one_stream_does() {
        for (seed, frame) in [(1, 512), (2, 1024), (3, 4096), (4, 333)] {
            for (segments, again) in agree(&input(&channels(seed, &[(150_000, false)]), frame)) {
                assert!(segments > 2);
                assert_eq!(again, 0, "nothing outlives its block here");
            }
        }
    }

    /// The parts that outlive their block are caught, and the segments after
    /// them stand on their own again.
    #[test]
    fn what_outlives_its_block_is_unfolded_in_order() {
        let stretches = [(30_000, false), (30_000, true), (150_000, false)];
        for (seed, frame) in [(5, 512), (6, 1024), (7, 2048), (8, 333)] {
            for (segments, again) in agree(&input(&channels(seed, &stretches), frame)) {
                assert!(0 < again && again < segments, "{again} of {segments}");
            }
        }
    }

    #[test]
    fn a_frame_short_of_a_channel_puts_the_rest_in_order() {
        for missing in [0, 2] {
            let mut input = input(&channels(9, &[(120_000, false)]), 512);
            let frames = input.iter_mut().filter_map(|item| match item {
                Input::Frame(columns) => Some(columns),
                Input::Other(_) => None,
            });
            for columns in frames.skip(100).step_by(90) {
                columns[missing].truncate(200);
            }
            for (segments, again) in agree(&input) {
                assert!(0 < again && again < segments, "{again} of {segments}");
            }
        }
    }

    /// Frames without a channel unfold as if it were there and silent, and no
    /// segment waits for the one before it.
    #[test]
    fn a_frame_without_a_channel_leaves_the_segments_on_their_own() {
        for (seed, frame) in [(10, 512), (11, 1024), (12, 333)] {
            let whole = input(&channels(seed, &[(250_000, false)]), frame);
            let short = |filled: bool| -> Vec<Input> {
                let mut frames = 0;
                let items = whole.iter().map(|item| match item {
                    &Input::Other(n) => Input::Other(n),
                    Input::Frame(columns) => {
                        frames += 1;
                        let mut columns = columns.clone();
                        let len = columns[0].len();
                        // Two channels or one, for a while or for long.
                        let has = match frames {
                            40..60 => 2,
                            60..70 => 1,
                            90..95 => 2,
                            120..200 => 2,
                            _ => 3,
                        };
                        columns.truncate(has);
                        if filled {
                            columns.resize(3, vec![0; len]);
                        }
                        Input::Frame(columns)
                    }
                });
                items.collect()
            };
            let input = short(false);
            for (segments, again) in agree(&input) {
                assert!(segments > 2);
                assert_eq!(again, 0, "every frame is even");
            }
            assert!(unfold(&input, 1, 0) == unfold(&short(true), 1, 0));
        }
    }

    /// A channel missing from a frame does not hide that the others are not all
    /// as long: what follows still goes in order.
    #[test]
    fn an_uneven_frame_without_a_channel_puts_the_rest_in_order() {
        let mut input = input(&channels(13, &[(120_000, false)]), 512);
        let mut frames = input.iter_mut().filter_map(|item| match item {
            Input::Frame(columns) => Some(columns),
            Input::Other(_) => None,
        });
        let columns = frames.nth(100).unwrap();
        columns.truncate(2);
        columns[1].truncate(200);
        for (segments, again) in agree(&input) {
            assert!(0 < again && again < segments, "{again} of {segments}");
        }
    }

    #[test]
    fn a_panic_on_a_thread_is_an_error() {
        let mut spec = spec();
        spec.ids.pop(); // no unfolder for the third channel
        let mut unfolding = Unfolding::new(spec, Some(Budget::new(2)));
        let sink: Sink = &mut |_| Ok(());
        let frame = CarrierFrame::Pcm(vec![vec![0; 512]; 3]);
        unfolding.frame(frame, sink).unwrap();
        let err = unfolding.finish(sink).unwrap_err();
        assert!(err.to_string().contains("panicked"), "{err}");
    }

    #[test]
    fn no_more_than_the_budget_work_at_once() {
        let budget = Budget::new(3);
        let (working, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..50 {
                        let _turn = budget.turn();
                        most.fetch_max(
                            working.fetch_add(1, Ordering::SeqCst) + 1,
                            Ordering::SeqCst,
                        );
                        thread::sleep(std::time::Duration::from_micros(50));
                        working.fetch_sub(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(most.into_inner(), 3);
    }
}
