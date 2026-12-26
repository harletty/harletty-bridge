//! IAMF decoded on several threads.
//!
//! What a stream decoder does with the decoded packets - demixing, gains,
//! positions, trims, what an error drops - runs through the whole stream, and
//! stays on one thread, in iamf-rs's `StreamDecoder`, given the same bytes in
//! the same calls as on the single-threaded path. Two things leave that
//! thread, for the workers:
//!
//! - The codecs. The packets of the data read ahead are decoded beside it, and
//!   the decoders the stream decoder is given ([`Handed`]) only hand their
//!   frames, or their error, over in order. FLAC and PCM packets stand alone:
//!   any worker takes any of them. An Opus packet needs the one before it in
//!   its substream, so a substream goes from one worker to the next with its
//!   decoder: as many run side by side as the stream has substreams.
//! - The audio file's samples, quantised and packed unit by unit once
//!   rendered ([`Task::Pack`]).
//!
//! Cutting an Opus substream in time as well, from decoders started early on
//! a few packets and checked against the one that ran through, does not work:
//! libopus keeps the noise floor of every band, for concealing a loss, as a
//! slowly rising minimum. Decoders that agree on everything else after some
//! 30 packets still differ there after 500, and nothing tells that field from
//! the others without the private layout of the libopus linked.

use super::iamf_handler::{FileLayout, IamfDecodeHandler};
use crate::iamf::{
    BED_CHANNELS, Codecs, Framer, Listener, Pulled, Sequence, SequenceDecoder, Step, Unit,
    cut_stream,
};
use crate::input::InputReader;
use anyhow::{Result, anyhow};
use iamf_codecs::opus_ffi::OpusFfiSubstreamDecoder;
use iamf_dec::element::substream_channels;
use iamf_dec::presentation::Descriptors;
use iamf_dec::stream::DecodedObject;
use iamf_dec::{CodecFactory, DecodeError, DecodedFrame, SubstreamDecoder};
use iamf_obu::descriptors::{CodecConfig, CodecId, DecoderConfig};
use iamf_obu::{AudioFrame, ByteReader, Obu};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak, mpsc};
use std::thread;

/// Packets of a job that any worker can take: about half a millisecond of FLAC.
const BATCH: usize = 32;
/// Samples of a packing job, all channels, unless one unit has more.
const PACK_SAMPLES: usize = 32 * 1024;
/// Decoded samples that may be waiting for the stream decoder, as the packets
/// announce them: 64 MB. A single read past it still goes through, as it does
/// on one thread, alone.
const AHEAD_SAMPLES: usize = 16 << 20;
/// Sample buffers kept of each sort once they have served. More can come back
/// than were taken: a pair of objects comes in one frame and leaves in two.
const SPARE_BUFFERS: usize = 2048;
/// Bytes read at once: a decode error costs what a read brought, so they are
/// those of the single-threaded path.
pub const READ_BYTES: usize = 1 << 20;

pub struct IamfParallelConfig {
    pub threads: usize,
    /// The input from its first byte (what the probe read comes again).
    pub input: InputReader,
    /// Bounded, so that decoding waits for a writer slower than it.
    pub tx: mpsc::SyncSender<Result<IamfMessage>>,
    pub audio: AudioPath,
}

/// What becomes of the rendered samples.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AudioPath {
    /// No audio is written: they are dropped.
    Dropped,
    /// Packed for the audio file by the workers, its layout conformed to an
    /// Atmos bed or not.
    Packed { bed_conform: bool },
    /// Left to the handler.
    Raw,
}

/// What the decoder thread hands the writer, in stream order.
pub enum IamfMessage {
    Log(log::Level, String),
    Sequence(Sequence),
    /// Units, once the workers are done with them.
    Units(mpsc::Receiver<Vec<OwnedUnit>>),
    Discontinuity,
    /// The stream is over.
    Done {
        units: u64,
        skipped: u64,
    },
}

impl IamfMessage {
    /// Tell `handler` of it, as the single-threaded decode does. `Done` is the
    /// caller's.
    pub fn deliver(self, handler: &mut IamfDecodeHandler) -> Result<()> {
        match self {
            Self::Log(level, message) => handler.log(level, message),
            Self::Sequence(sequence) => handler.sequence(&sequence)?,
            Self::Units(units) => {
                for unit in units.recv().map_err(|_| worker_gone())? {
                    handler.take(&unit.borrow(), unit.packed.as_deref())?;
                }
            }
            Self::Discontinuity => handler.discontinuity(),
            Self::Done { .. } => {}
        }
        Ok(())
    }
}

fn worker_gone() -> anyhow::Error {
    anyhow!("IAMF decoder thread panicked")
}

/// A decoded temporal unit on its way to the writer.
pub struct OwnedUnit {
    bed: Option<Vec<f32>>,
    objects: Vec<DecodedObject>,
    samples: usize,
    sample_rate: u32,
    /// The audio file's bytes; the samples above are then gone.
    packed: Option<Vec<u8>>,
}

impl OwnedUnit {
    fn borrow(&self) -> Unit<'_> {
        Unit {
            bed: self.bed.as_deref(),
            objects: &self.objects,
            samples: self.samples,
            sample_rate: self.sample_rate,
        }
    }
}

pub fn spawn_iamf_parallel_decoder_thread(
    config: IamfParallelConfig,
) -> thread::JoinHandle<Result<()>> {
    thread::spawn(move || {
        let tx = config.tx.clone();
        if let Err(error) = decode(config) {
            // Through the channel, which ends the decode before the outputs
            // are completed. Not received when the writer is what failed.
            let _ = tx.send(Err(error));
        }
        Ok(())
    })
}

fn decode(config: IamfParallelConfig) -> Result<()> {
    let IamfParallelConfig {
        threads,
        mut input,
        tx,
        audio,
    } = config;
    let pool = Pool::default();
    thread::scope(|scope| {
        // Lets the workers go however this ends, or the scope waits for them.
        let _closer = Closer(&pool);
        for _ in 0..threads {
            scope.spawn(|| work(&pool));
        }
        let mut framer = Framer::new(false);
        let mut stream = Stream {
            pool: &pool,
            decoder: SequenceDecoder::new(false),
            outlet: Outlet {
                pool: &pool,
                tx,
                audio,
                layout: None,
                batch: Vec::new(),
                batched: 0,
            },
            lanes: Arc::default(),
            handed: Rc::default(),
            fresh: false,
            reads: VecDeque::new(),
            max_reads: threads + 2,
        };
        let read = input
            .process_chunks(READ_BYTES, |chunk| {
                framer.push(chunk, &mut |step| stream.step(step))?;
                Ok(true)
            })
            .and_then(|()| framer.finish(&mut |step| stream.step(step)));
        // What came before an error is decoded before it is reported.
        stream.settle()?;
        stream.outlet.flush()?;
        read?;
        stream.outlet.send(IamfMessage::Done {
            units: stream.decoder.units,
            skipped: framer.skipped,
        })
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// The workers.

/// A decoded packet, or the error it gave.
type Frame = Result<DecodedFrame, DecodeError>;

enum Task {
    /// Decode these packets of a read, which stand alone.
    Batch {
        lanes: Arc<Vec<Lane>>,
        /// Gone when the stream decoder dropped the read: nothing to do.
        read: Weak<Read>,
        packets: Range<usize>,
        frames: mpsc::Sender<Vec<Frame>>,
    },
    /// Decode the next job of a lane of packets that need the ones before.
    Lane { lanes: Arc<Vec<Lane>>, lane: usize },
    /// Quantise and pack units for the audio file.
    Pack {
        layout: Arc<FileLayout>,
        units: Vec<OwnedUnit>,
        done: mpsc::Sender<Vec<OwnedUnit>>,
    },
}

#[derive(Default)]
struct Pool {
    /// The tasks waiting, and whether no more will come.
    tasks: Mutex<(VecDeque<Task>, bool)>,
    ready: Condvar,
    /// Sample buffers of frames and of beds that have served, for the next.
    frames: Mutex<Vec<Vec<f32>>>,
    beds: Mutex<Vec<Vec<f32>>>,
}

impl Pool {
    fn push(&self, task: Task) {
        let mut tasks = lock(&self.tasks);
        match task {
            // Decoded already: out of memory first.
            Task::Pack { .. } => tasks.0.push_front(task),
            _ => tasks.0.push_back(task),
        }
        drop(tasks);
        self.ready.notify_one();
    }

    fn next(&self) -> Option<Task> {
        let mut tasks = lock(&self.tasks);
        loop {
            if let Some(task) = tasks.0.pop_front() {
                return Some(task);
            }
            if tasks.1 {
                return None;
            }
            tasks = self.ready.wait(tasks).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// `count` buffers to decode frames into, new ones where none is left.
    fn frame_buffers(&self, count: usize) -> Vec<Vec<f32>> {
        let mut spare = lock(&self.frames);
        let from = spare.len().saturating_sub(count);
        let mut buffers = spare.split_off(from);
        drop(spare);
        buffers.resize_with(count, Vec::new);
        buffers
    }
}

/// Keeps `buffers` for later, as far as there is room among the `spare`.
fn keep(spare: &Mutex<Vec<Vec<f32>>>, buffers: impl IntoIterator<Item = Vec<f32>>) {
    let mut spare = lock(spare);
    let room = SPARE_BUFFERS.saturating_sub(spare.len());
    spare.extend(buffers.into_iter().take(room));
}

struct Closer<'a>(&'a Pool);

impl Drop for Closer<'_> {
    fn drop(&mut self) {
        lock(&self.0.tasks).1 = true;
        self.0.ready.notify_all();
    }
}

fn work(pool: &Pool) {
    let mut worker = Worker::default();
    while let Some(task) = pool.next() {
        // A panic drops the task, and with it the way back of what it was to
        // give: whoever waits for that finds out. The worker goes on, or the
        // tasks left in the pool would be waited for without end.
        if catch_unwind(AssertUnwindSafe(|| worker.run(task, pool))).is_err() {
            worker = Worker::default();
        }
    }
}

#[derive(Default)]
struct Worker {
    /// Decoders of packets that stand alone, by `Lane::kind`, for the sequence
    /// whose lanes these are.
    decoders: Vec<(usize, Box<dyn SubstreamDecoder>)>,
    sequence: Arc<Vec<Lane>>,
    interleaved: Vec<i32>,
}

impl Worker {
    fn run(&mut self, task: Task, pool: &Pool) {
        let Self {
            decoders,
            sequence,
            interleaved,
        } = self;
        match task {
            Task::Batch {
                lanes,
                read,
                packets,
                frames,
            } => {
                let Some(read) = read.upgrade() else { return };
                if !Arc::ptr_eq(&lanes, sequence) {
                    decoders.clear();
                    *sequence = lanes;
                }
                let buffers = pool.frame_buffers(packets.len());
                let alone = read.packets[packets]
                    .iter()
                    .filter(|p| p.ahead == Ahead::Alone);
                let decoded = alone.zip(buffers);
                let decoded = decoded.map(|(packet, buffer)| {
                    let kind = sequence[packet.lane].kind;
                    let at = match decoders.iter().position(|(k, _)| *k == kind) {
                        Some(at) => at,
                        None => {
                            let lane = &sequence[kind];
                            let decoder = Codecs.create(&lane.config, lane.channels)?;
                            decoders.push((kind, decoder));
                            decoders.len() - 1
                        }
                    };
                    decode_packet(
                        &mut *decoders[at].1,
                        &read.bytes[packet.data.clone()],
                        buffer,
                    )
                });
                let _ = frames.send(decoded.collect());
            }
            Task::Lane { lanes, lane } => {
                if lanes[lane].run_next(pool, lane) {
                    pool.push(Task::Lane { lanes, lane });
                }
            }
            Task::Pack {
                layout,
                mut units,
                done,
            } => {
                for unit in &mut units {
                    layout.interleave(&unit.borrow(), interleaved);
                    let mut packed = Vec::with_capacity(interleaved.len() * 3);
                    packed.extend(interleaved.iter().flat_map(|sample| {
                        let [_, high, middle, low] = sample.to_be_bytes();
                        [high, middle, low]
                    }));
                    unit.packed = Some(packed);
                    unit.drop_samples(pool);
                }
                let _ = done.send(units);
            }
        }
    }
}

fn decode_packet(decoder: &mut dyn SubstreamDecoder, packet: &[u8], buffer: Vec<f32>) -> Frame {
    let mut frame = DecodedFrame {
        samples: buffer,
        ..DecodedFrame::default()
    };
    decoder.decode(packet, &mut frame)?;
    Ok(frame)
}

impl OwnedUnit {
    /// Only what the unit says of its objects is still needed.
    fn drop_samples(&mut self, pool: &Pool) {
        keep(&pool.beds, self.bed.take());
        let objects = self.objects.iter_mut();
        keep(
            &pool.frames,
            objects.map(|o| std::mem::take(&mut o.samples)),
        );
    }
}

// ---------------------------------------------------------------------------
// The substreams.

/// How the packets of a substream can be decoded ahead.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ahead {
    /// Each on its own.
    Alone,
    /// One after the other.
    InOrder,
    /// Not at all: the stream decoder has the codec's own decoder.
    Never,
}

/// One substream of the selected mix.
struct Lane {
    substream_id: u32,
    channels: u8,
    config: CodecConfig,
    ahead: Ahead,
    /// The first lane with the same codec config and channels: their packets
    /// that stand alone share decoders.
    kind: usize,
    in_order: Mutex<InOrder>,
}

/// The jobs of a lane whose packets are decoded one after the other.
#[derive(Default)]
struct InOrder {
    jobs: VecDeque<LaneJob>,
    /// A task for the lane is in the pool or at a worker: at most one is.
    scheduled: bool,
    /// Where the last job left it; `None`, a new one.
    decoder: Option<OpusFfiSubstreamDecoder>,
}

/// The packets of one lane in one read.
struct LaneJob {
    read: Weak<Read>,
    /// Start from a new decoder: the stream starts, or was reset.
    fresh: bool,
    frames: mpsc::Sender<Vec<Frame>>,
}

impl Lane {
    /// Decode the oldest job; whether another waits.
    fn run_next(&self, pool: &Pool, lane: usize) -> bool {
        let mut state = lock(&self.in_order);
        let Some(job) = state.jobs.pop_front() else {
            state.scheduled = false;
            return false;
        };
        let mut decoder = state.decoder.take().filter(|_| !job.fresh);
        drop(state);
        if let Some(read) = job.read.upgrade() {
            let packets = read.packets.iter().filter(|packet| packet.lane == lane);
            let mut buffers = pool.frame_buffers(packets.clone().count());
            let mut frames = Vec::with_capacity(buffers.len());
            for packet in packets {
                let frame = match &mut decoder {
                    Some(decoder) => Ok(decoder),
                    none => OpusFfiSubstreamDecoder::new(self.channels).map(|new| none.insert(new)),
                }
                .and_then(|decoder| {
                    let buffer = buffers.pop().unwrap_or_default();
                    decode_packet(decoder, &read.bytes[packet.data.clone()], buffer)
                });
                let failed = frame.is_err();
                frames.push(frame);
                if failed {
                    // The stream decoder stops there, or before.
                    break;
                }
            }
            let _ = job.frames.send(frames);
        }
        let mut state = lock(&self.in_order);
        state.decoder = decoder;
        state.scheduled = !state.jobs.is_empty();
        state.scheduled
    }
}

/// The substreams of the mix `mix_id`, in the order the stream decoder looks
/// a packet's up.
fn lanes_of(descriptors: &[u8], mix_id: u32) -> Result<Vec<Lane>> {
    let parsed = Descriptors::collect(descriptors)?;
    let mix = parsed
        .mix_presentations
        .iter()
        .find(|mix| mix.mix_presentation_id == mix_id);
    let elements = mix.and_then(|mix| mix.sub_mixes.first());
    let mut lanes: Vec<Lane> = Vec::new();
    for sub_element in elements.iter().flat_map(|sub_mix| &sub_mix.elements) {
        let id = sub_element.audio_element_id;
        let element = parsed
            .audio_elements
            .iter()
            .find(|e| e.audio_element_id == id);
        let Some(element) = element else { continue };
        let id = element.codec_config_id;
        let config = parsed
            .codec_configs
            .iter()
            .find(|c| c.codec_config_id == id);
        let Some(config) = config else { continue };
        let channels = substream_channels(&element.config);
        for (&substream_id, channels) in element.substream_ids.iter().zip(channels) {
            let same = |lane: &Lane| {
                lane.config.codec_config_id == config.codec_config_id && lane.channels == channels
            };
            lanes.push(Lane {
                substream_id,
                channels,
                config: config.clone(),
                ahead: match config.codec_id {
                    CodecId::Flac | CodecId::Lpcm => Ahead::Alone,
                    CodecId::Opus => Ahead::InOrder,
                    _ => Ahead::Never,
                },
                kind: lanes.iter().position(same).unwrap_or(lanes.len()),
                in_order: Mutex::default(),
            });
        }
    }
    Ok(lanes)
}

impl Lane {
    /// Whether `packet` decodes to the same samples whatever was decoded
    /// before it. A FLAC frame does, unless it has fewer channels than its
    /// substream: the decoder then leaves in the others what an earlier frame
    /// put there. Asked of the header the decoder would find first, which
    /// is not at the start of a damaged packet.
    fn stands_alone(&self, packet: &[u8]) -> bool {
        self.config.codec_id != CodecId::Flac
            || matches!(packet, [0xFF, 0xF8..=0xFB, _, layout, ..]
                if match layout >> 4 {
                    8..=10 => 2,
                    channels => channels + 1,
                } == self.channels)
    }

    /// Samples `packet` announces, all channels.
    fn announced(&self, packet: &[u8]) -> usize {
        let frames = match &self.config.decoder_config {
            DecoderConfig::Opus { .. } => opus_frames(packet),
            DecoderConfig::Lpcm { sample_size, .. } => {
                return packet.len() * 8 / usize::from((*sample_size).max(8));
            }
            DecoderConfig::Flac { streaminfo, .. } => match streaminfo[..] {
                [_, _, high, low, ..] => usize::from(u16::from_be_bytes([high, low])),
                _ => 0,
            },
            _ => self.config.num_samples_per_frame as usize,
        };
        frames * usize::from(self.channels)
    }
}

/// Samples per channel at 48 kHz an Opus packet states (RFC 6716, 3.1).
fn opus_frames(packet: &[u8]) -> usize {
    let Some(&toc) = packet.first() else { return 0 };
    let config = usize::from(toc >> 3);
    let frame = match config {
        0..=11 => [480, 960, 1920, 2880][config & 3],
        12..=15 => 480 << (config & 1),
        _ => 120 << (config & 3),
    };
    let count = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => packet.get(1).map_or(0, |byte| usize::from(byte & 0x3F)),
    };
    // At most 120 ms.
    (frame * count).min(5760)
}

// ---------------------------------------------------------------------------
// The stream decoder's side.

/// The data OBUs of one call of the stream decoder, and the packets in them
/// it will ask its codecs for.
struct Read {
    bytes: Arc<Vec<u8>>,
    packets: Vec<Packet>,
}

struct Packet {
    lane: usize,
    data: Range<usize>,
    /// Its lane's, but for what [`Lane::stands_alone`] finds.
    ahead: Ahead,
}

/// A read whose packets are being decoded.
struct Pending {
    read: Arc<Read>,
    /// Where the frames come: of these packets, or of this lane.
    alone: Vec<(Range<usize>, mpsc::Receiver<Vec<Frame>>)>,
    in_order: Vec<(usize, mpsc::Receiver<Vec<Frame>>)>,
    /// Decoded samples it announces.
    samples: usize,
}

/// The frames decoded ahead for one lane, on their way through the decoder
/// the stream decoder knows.
#[derive(Default)]
struct HandedLane {
    frames: VecDeque<Frame>,
    /// What the packets it has asked for in this read gave: samples per
    /// channel, or `None` for an error.
    given: Vec<Option<usize>>,
    /// The codec's own decoder, for what is not decoded ahead.
    own: Option<Box<dyn SubstreamDecoder>>,
    /// For FLAC, the packets decoded elsewhere since `own` last decoded that
    /// it needs to be left as if they had gone through it.
    missed: Vec<Missed>,
    /// Whether the packets being read go through it.
    here: bool,
}

/// A packet whose samples, or some of them, a decoder that had taken it would
/// still hold.
struct Missed {
    packet: Vec<u8>,
    /// Samples per channel; `None` for one that failed, part of the way
    /// through a frame of a length not known.
    len: Option<usize>,
}

/// Packets kept in [`HandedLane::missed`] before `own` takes them. One is
/// usual: there are more only while frames get shorter, or fail.
const MAX_MISSED: usize = 64;

impl HandedLane {
    /// `packets` were decoded elsewhere, in order; no frame has more than
    /// `longest` samples per channel.
    ///
    /// A whole frame replaces the first `len` samples of every channel, and a
    /// decoder keeps the others from before: a packet counts until a frame at
    /// least as long comes.
    fn missed<'a>(
        &mut self,
        packets: impl Iterator<Item = (&'a [u8], Option<usize>)>,
        longest: usize,
    ) {
        let outlives = |len: Option<usize>, next: usize| len.unwrap_or(longest) > next;
        let mut kept: Vec<(&[u8], Option<usize>)> = Vec::new();
        for (packet, len) in packets {
            if let Some(next) = len {
                kept.retain(|&(_, len)| outlives(len, next));
                self.missed.retain(|missed| outlives(missed.len, next));
            }
            kept.push((packet, len));
            if self.missed.len() + kept.len() > MAX_MISSED {
                self.keep(&mut kept);
                self.catch_up();
            }
        }
        self.keep(&mut kept);
    }

    fn keep(&mut self, packets: &mut Vec<(&[u8], Option<usize>)>) {
        let missed = packets.drain(..).map(|(packet, len)| Missed {
            packet: packet.to_vec(),
            len,
        });
        self.missed.extend(missed);
    }

    /// Brings `own` to where the packets decoded elsewhere would have left it.
    fn catch_up(&mut self) {
        let mut out = DecodedFrame::default();
        for missed in self.missed.drain(..) {
            if let Some(own) = &mut self.own {
                let _ = own.decode(&missed.packet, &mut out);
            }
        }
    }
}

/// What the stream decoder and the thread it runs on share.
#[derive(Default)]
struct HandedLanes {
    lanes: Vec<HandedLane>,
    /// Buffers the stream decoder gave in exchange.
    emptied: Vec<Vec<f32>>,
}

/// The decoder of one substream as the stream decoder sees it.
struct Handed {
    lane: usize,
    shared: Rc<RefCell<HandedLanes>>,
}

impl SubstreamDecoder for Handed {
    fn decode(&mut self, packet: &[u8], out: &mut DecodedFrame) -> Result<(), DecodeError> {
        let shared = &mut *self.shared.borrow_mut();
        let lane = &mut shared.lanes[self.lane];
        if let (true, Some(own)) = (lane.here, &mut lane.own) {
            return own.decode(packet, out);
        }
        let frame = lane.frames.pop_front();
        let len = |frame: &DecodedFrame| frame.samples.len() / usize::from(frame.channels.max(1));
        let given = frame.as_ref().and_then(|frame| frame.as_ref().ok());
        lane.given.push(given.map(len));
        let frame = frame.unwrap_or_else(|| {
            let lost = "packet not decoded ahead".to_owned();
            Err(DecodeError::CorruptPacket(lost))
        })?;
        let emptied = std::mem::replace(out, frame).samples;
        // Not the empty ones it makes when its own run out.
        if emptied.capacity() > 0 {
            shared.emptied.push(emptied);
        }
        Ok(())
    }

    /// The decoders of the workers are reset by [`Stream::restart`].
    fn reset(&mut self) {
        if let Some(own) = &mut self.shared.borrow_mut().lanes[self.lane].own {
            own.reset();
        }
    }
}

/// Makes [`Handed`] decoders, in the order of [`lanes_of`].
struct HandedFactory(Rc<RefCell<HandedLanes>>);

impl CodecFactory for HandedFactory {
    fn supports(&self, config: &CodecConfig) -> bool {
        Codecs.supports(config)
    }

    fn create(
        &self,
        config: &CodecConfig,
        channels: u8,
    ) -> Result<Box<dyn SubstreamDecoder>, DecodeError> {
        // Made in any case, for the error it may give.
        let own = Codecs.create(config, channels)?;
        let lanes = &mut self.0.borrow_mut().lanes;
        lanes.push(HandedLane {
            own: Some(own),
            ..HandedLane::default()
        });
        Ok(Box::new(Handed {
            lane: lanes.len() - 1,
            shared: Rc::clone(&self.0),
        }))
    }
}

/// The thread of the stream decoder: takes the framed stream, has its packets
/// decoded ahead, and decodes it in order.
struct Stream<'a> {
    pool: &'a Pool,
    decoder: SequenceDecoder,
    outlet: Outlet<'a>,
    lanes: Arc<Vec<Lane>>,
    handed: Rc<RefCell<HandedLanes>>,
    /// The next packet of every lane is for a new decoder.
    fresh: bool,
    /// What it has still to be given, oldest first.
    reads: VecDeque<Pending>,
    max_reads: usize,
}

impl Stream<'_> {
    fn step(&mut self, step: Step) -> Result<()> {
        match step {
            Step::Open(descriptors) => {
                self.handed = Rc::default();
                let factory = HandedFactory(Rc::clone(&self.handed));
                self.decoder.open(descriptors, &factory, &mut self.outlet)?;
                let decoder = self.decoder.decoder.as_ref();
                let mix = decoder.map_or(0, |decoder| decoder.selected_mix().0);
                self.lanes = Arc::new(lanes_of(descriptors, mix)?);
                anyhow::ensure!(
                    self.lanes.len() == self.handed.borrow().lanes.len(),
                    "iamf: the mix's substreams are not those decoded"
                );
                self.fresh = false;
                Ok(())
            }
            Step::Data(obus) => {
                self.read_ahead(Arc::new(obus.to_vec()));
                while self.reads.len() > self.max_reads
                    || (self.reads.len() > 1
                        && self.reads.iter().map(|read| read.samples).sum::<usize>()
                            > AHEAD_SAMPLES)
                {
                    self.settle_one()?;
                }
                Ok(())
            }
            Step::End => {
                self.settle()?;
                self.decoder.signal_end();
                self.pull()?;
                self.decoder.decoder = None;
                Ok(())
            }
            Step::Cut(bytes) => {
                self.settle()?;
                self.outlet.log(log::Level::Warn, cut_stream(bytes));
                Ok(())
            }
        }
    }

    /// Finds the packets the stream decoder will ask for in `bytes`, and gives
    /// them to the workers.
    fn read_ahead(&mut self, bytes: Arc<Vec<u8>>) {
        let packets = self.packets_of(&bytes);
        let announced = |p: &Packet| self.lanes[p.lane].announced(&bytes[p.data.clone()]);
        let samples = packets.iter().map(announced).sum();
        let count = packets.len();
        let read = Arc::new(Read { bytes, packets });
        let mut alone = Vec::new();
        if read.packets.iter().any(|p| p.ahead == Ahead::Alone) {
            for start in (0..count).step_by(BATCH) {
                let packets = start..count.min(start + BATCH);
                let (tx, rx) = mpsc::channel();
                self.pool.push(Task::Batch {
                    lanes: Arc::clone(&self.lanes),
                    read: Arc::downgrade(&read),
                    packets: packets.clone(),
                    frames: tx,
                });
                alone.push((packets, rx));
            }
        }
        let mut in_order = Vec::new();
        for (index, lane) in self.lanes.iter().enumerate() {
            if lane.ahead != Ahead::InOrder {
                continue;
            }
            let (tx, rx) = mpsc::channel();
            let mut state = lock(&lane.in_order);
            state.jobs.push_back(LaneJob {
                read: Arc::downgrade(&read),
                fresh: self.fresh,
                frames: tx,
            });
            if !std::mem::replace(&mut state.scheduled, true) {
                self.pool.push(Task::Lane {
                    lanes: Arc::clone(&self.lanes),
                    lane: index,
                });
            }
            in_order.push((index, rx));
        }
        self.fresh = false;
        self.reads.push_back(Pending {
            read,
            alone,
            in_order,
            samples,
        });
    }

    /// The packets the stream decoder will find in `bytes`, as it reads them:
    /// up to the first OBU it cannot parse. After one that is whole but ends
    /// too early, it asks for nothing more until it is reset: what is then
    /// decoded ahead is dropped.
    fn packets_of(&self, bytes: &[u8]) -> Vec<Packet> {
        let mut packets = Vec::new();
        let mut reader = ByteReader::new(bytes);
        while !reader.is_empty() {
            let Ok(obu) = Obu::parse(&mut reader) else {
                break;
            };
            let Ok(frame) = AudioFrame::from_obu(&obu) else {
                break;
            };
            let Some(frame) = frame else { continue };
            let id = frame.substream_id;
            // One of an element the mix does not have is not decoded.
            if let Some(lane) = self.lanes.iter().position(|lane| lane.substream_id == id) {
                let end = reader.position();
                packets.push(Packet {
                    lane,
                    data: end - frame.data.len()..end,
                    ahead: self.lanes[lane].ahead,
                });
            }
        }
        for (index, lane) in self.lanes.iter().enumerate() {
            let alone = |p: &Packet| p.lane != index || lane.stands_alone(&bytes[p.data.clone()]);
            if lane.ahead == Ahead::Alone && !packets.iter().all(alone) {
                for packet in packets.iter_mut().filter(|p| p.lane == index) {
                    packet.ahead = Ahead::Never;
                }
            }
        }
        packets
    }

    fn settle(&mut self) -> Result<()> {
        while !self.reads.is_empty() {
            self.settle_one()?;
        }
        Ok(())
    }

    /// Decodes the oldest read, once its packets are. When it cannot, a worker
    /// having panicked, those after it are given up too.
    fn settle_one(&mut self) -> Result<()> {
        let Some(pending) = self.reads.pop_front() else {
            return Ok(());
        };
        let settled = self.settle_read(pending);
        if settled.is_err() {
            self.reads.clear();
        }
        settled
    }

    fn settle_read(&mut self, pending: Pending) -> Result<()> {
        let read = &pending.read;
        {
            let lanes = &mut self.handed.borrow_mut().lanes;
            for packet in &read.packets {
                let lane = &mut lanes[packet.lane];
                let here = packet.ahead == Ahead::Never;
                if here {
                    lane.catch_up();
                }
                lane.here = here;
            }
            for (packets, frames) in pending.alone {
                let frames = frames.recv().map_err(|_| worker_gone())?;
                let alone = read.packets[packets]
                    .iter()
                    .filter(|p| p.ahead == Ahead::Alone);
                for (packet, frame) in alone.zip(frames) {
                    lanes[packet.lane].frames.push_back(frame);
                }
            }
            for (lane, frames) in pending.in_order {
                lanes[lane].frames = frames.recv().map_err(|_| worker_gone())?.into();
            }
        }
        let decoded = self.decoder.decode(&read.bytes, &mut self.outlet)?;
        let in_step = decoded && self.pull()?;
        {
            let handed = &mut *self.handed.borrow_mut();
            for (index, (handed, lane)) in handed.lanes.iter_mut().zip(&*self.lanes).enumerate() {
                handed.frames.clear();
                let given = std::mem::take(&mut handed.given);
                if lane.config.codec_id == CodecId::Flac {
                    let packets = read.packets.iter().filter(|p| p.lane == index);
                    let packets = packets.map(|p| &read.bytes[p.data.clone()]);
                    let longest = lane.announced(&[]) / usize::from(lane.channels.max(1));
                    handed.missed(packets.zip(given), longest);
                }
            }
            keep(&self.pool.frames, handed.emptied.drain(..));
        }
        if !in_step {
            self.restart();
        }
        Ok(())
    }

    /// The stream decoder was reset, with its codecs: what was read ahead of
    /// it is decoded again from there.
    fn restart(&mut self) {
        self.fresh = true;
        for lane in self.lanes.iter() {
            lock(&lane.in_order).jobs.clear();
        }
        for pending in std::mem::take(&mut self.reads) {
            self.read_ahead(Arc::clone(&pending.read.bytes));
        }
    }

    /// Hands on the units the stream decoder completed; `false` when one did
    /// not render, which resets it.
    fn pull(&mut self) -> Result<bool> {
        loop {
            let (samples, bed) = match self.decoder.next_unit(&mut self.outlet)? {
                Pulled::Unit { samples, bed } => (samples, bed),
                Pulled::Nothing => return Ok(true),
                Pulled::Dropped => return Ok(false),
            };
            let Some(decoder) = &mut self.decoder.decoder else {
                return Ok(true);
            };
            let bed = bed.then(|| {
                let next = lock(&self.pool.beds).pop().unwrap_or_default();
                let mut bed = std::mem::replace(&mut self.decoder.unit, next);
                bed.truncate(samples * BED_CHANNELS);
                bed
            });
            self.outlet.unit(OwnedUnit {
                bed,
                objects: decoder.take_objects(),
                samples,
                sample_rate: decoder.sample_rate(),
                packed: None,
            })?;
        }
    }
}

/// The way to the writer.
struct Outlet<'a> {
    pool: &'a Pool,
    tx: mpsc::SyncSender<Result<IamfMessage>>,
    audio: AudioPath,
    /// The audio file's, fixed by the first sequence as the handler does.
    layout: Option<Arc<FileLayout>>,
    /// Units to pack together, and their samples.
    batch: Vec<OwnedUnit>,
    batched: usize,
}

impl Outlet<'_> {
    fn unit(&mut self, mut unit: OwnedUnit) -> Result<()> {
        if self.audio == AudioPath::Dropped {
            unit.drop_samples(self.pool);
        }
        self.batched += unit.samples * (BED_CHANNELS + unit.objects.len());
        self.batch.push(unit);
        if self.batched >= PACK_SAMPLES {
            self.flush()?;
        }
        Ok(())
    }

    /// Sends the units collected.
    fn flush(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        self.batched = 0;
        let units = std::mem::take(&mut self.batch);
        let (done, packed) = mpsc::channel();
        match &self.layout {
            Some(layout) => self.pool.push(Task::Pack {
                layout: Arc::clone(layout),
                units,
                done,
            }),
            None => done.send(units).map_err(|_| worker_gone())?,
        }
        self.send(IamfMessage::Units(packed))
    }

    /// Sends `message`, after the units before it.
    fn tell(&mut self, message: IamfMessage) -> Result<()> {
        self.flush()?;
        self.send(message)
    }

    fn send(&self, message: IamfMessage) -> Result<()> {
        let sent = self.tx.send(Ok(message));
        sent.map_err(|_| anyhow!("the writer has stopped"))
    }
}

impl Listener for Outlet<'_> {
    fn sequence(&mut self, sequence: &Sequence) -> Result<()> {
        if let (AudioPath::Packed { bed_conform }, None) = (self.audio, &self.layout) {
            self.layout = Some(Arc::new(FileLayout::of(sequence, bed_conform)));
        }
        self.tell(IamfMessage::Sequence(sequence.clone()))
    }

    // A writer that has stopped is found out by the next unit.

    fn discontinuity(&mut self) {
        let _ = self.tell(IamfMessage::Discontinuity);
    }

    fn log(&mut self, level: log::Level, message: String) {
        let _ = self.tell(IamfMessage::Log(level, message));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iamf::{IamfReader, Sink};
    use std::io::Cursor;

    const FRAME: u32 = 960;

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Codec {
        Pcm,
        Opus,
        Flac,
    }

    fn leb(mut value: u32) -> Vec<u8> {
        let mut out = Vec::new();
        while value > 0x7F {
            out.push(value as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    fn obu(first: u8, body: &[u8]) -> Vec<u8> {
        [&[first][..], &leb(body.len() as u32), body].concat()
    }

    /// An audio frame of substream `id`, its unit cut by `trim` samples at
    /// its start.
    fn frame(id: u8, trim: u32, packet: &[u8]) -> Vec<u8> {
        if trim == 0 {
            return obu((6 + id) << 3, packet);
        }
        let body = [&leb(0)[..], &leb(trim), packet].concat();
        obu((6 + id) << 3 | 2, &body)
    }

    /// A mix gain, 0 dB unless parameter blocks say otherwise.
    fn gain(id: u32) -> Vec<u8> {
        [&leb(id)[..], &leb(48_000), &[0x80, 0, 0]].concat()
    }

    /// A channel-based element of one layer.
    fn element(id: u8, substreams: &[u8], coupled: u8, layout: u8) -> Vec<u8> {
        let count = substreams.len() as u8;
        let layer = [0, 1 << 5, layout << 4, count, coupled];
        obu(
            1 << 3,
            &[&[id, 0, 0, count][..], substreams, &layer].concat(),
        )
    }

    /// A 5.1 element of substreams 0 to 3, two of them pairs, in the mix, and
    /// a mono one of substream 9 that is not.
    fn descriptors(codec: Codec) -> Vec<u8> {
        let (name, config) = match codec {
            Codec::Pcm => (b"ipcm", vec![1, 16, 0, 0, 0xBB, 0x80]),
            Codec::Opus => (b"Opus", vec![1, 2, 0, 0, 0, 0, 0xBB, 0x80, 0, 0, 0]),
            Codec::Flac => {
                let block = (FRAME as u16).to_be_bytes();
                let format: u32 = (48_000 << 12) | (1 << 9) | (23 << 4);
                let mut info = vec![0x80, 0, 0, 34];
                info.extend([block, block].concat());
                info.extend([0; 6]);
                info.extend(format.to_be_bytes());
                info.extend([0; 20]);
                (b"fLaC", info)
            }
        };
        let config = [&[0][..], name, &leb(FRAME), &[0, 0], &config].concat();
        let mix = [
            &[42, 0, 1, 1, 1, 0, 0][..],
            &gain(100),
            &gain(101),
            &[1, 0x80 | (1 << 2), 0, 0, 0, 0, 0],
        ];
        [
            obu(31 << 3, b"iamf\x01\x01"),
            obu(0, &config),
            element(1, &[0, 1, 2, 3], 2, 2),
            element(2, &[9], 0, 0),
            obu(2 << 3, &mix.concat()),
        ]
        .concat()
    }

    /// A packet of its own for each `seed`.
    fn packet(codec: Codec, channels: u8, seed: u32) -> Vec<u8> {
        packet_of(codec, channels, seed, FRAME)
    }

    /// The same, of `len` samples if FLAC.
    fn packet_of(codec: Codec, channels: u8, seed: u32, len: u32) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9) | 1;
        let mut byte = || {
            state = state.wrapping_mul(0x0019_660D).wrapping_add(0x3C6E_F35F);
            (state >> 24) as u8
        };
        match codec {
            Codec::Pcm => (0..FRAME * u32::from(channels) * 2)
                .map(|_| byte())
                .collect(),
            // CELT, 20 ms: any bytes decode, each frame from the last one's.
            Codec::Opus => {
                let toc = (31 << 3) | (channels - 1) << 2;
                std::iter::once(toc)
                    .chain((0..80).map(|_| byte()))
                    .collect()
            }
            // Constant subframes, of 24 bits: a sample left there is shifted
            // again, and one of 16 would be shifted out.
            Codec::Flac => {
                let mut header = vec![0xFF, 0xF8, 0x7A, (channels - 1) << 4 | 0x0C, 0];
                header.extend((len as u16 - 1).to_be_bytes());
                let crc = header.iter().fold(0u8, |crc, &byte| {
                    (0..8).fold(crc ^ byte, |crc, _| {
                        (crc << 1) ^ if crc & 0x80 == 0 { 0 } else { 7 }
                    })
                });
                header.push(crc);
                for _ in 0..channels {
                    header.extend([0, byte(), byte(), byte()]);
                }
                header.extend([0, 0]);
                header
            }
        }
    }

    /// Temporal unit `n`: what each substream decodes, a frame of the element
    /// left out, and now and then a gain ramp.
    fn unit(codec: Codec, n: u32) -> Vec<Vec<u8>> {
        unit_of(codec, n, FRAME)
    }

    /// The same, of `len` samples if FLAC.
    fn unit_of(codec: Codec, n: u32, len: u32) -> Vec<Vec<u8>> {
        let mut obus = vec![obu(4 << 3, &[])];
        if n % 5 == 1 {
            // A ramp over one unit and a half, to -6 dB.
            let length = leb(FRAME * 3 / 2);
            let ramp = [&leb(100)[..], &length, &length, &[1, 0, 0, 0xFA, 0]].concat();
            obus.push(obu(3 << 3, &ramp));
        }
        let trim = if n == 0 { 312 } else { 0 };
        for (id, channels) in [(0, 2), (1, 2), (2, 1), (3, 1)] {
            let seed = n * 4 + u32::from(id);
            obus.push(frame(id, trim, &packet_of(codec, channels, seed, len)));
        }
        obus.push(frame(9, trim, &[0xFF; 3]));
        obus
    }

    /// Everything a decode says, in order. Samples as bits: they are to be
    /// the same, not close.
    #[derive(PartialEq, Debug)]
    enum Said {
        Sequence(Sequence),
        Log(log::Level, String),
        Unit(Vec<u32>, usize, u32),
        Packed(Vec<u8>, usize),
        Discontinuity,
        Error(String),
        Done(u64, u64),
    }

    #[derive(Default)]
    struct Record(Vec<Said>);

    impl Listener for Record {
        fn sequence(&mut self, sequence: &Sequence) -> Result<()> {
            self.0.push(Said::Sequence(sequence.clone()));
            Ok(())
        }
        fn discontinuity(&mut self) {
            self.0.push(Said::Discontinuity);
        }
        fn log(&mut self, level: log::Level, message: String) {
            self.0.push(Said::Log(level, message));
        }
    }

    impl Sink for Record {
        fn unit(&mut self, unit: Unit<'_>) -> Result<()> {
            let bits = unit.bed.unwrap_or_default().iter().map(|s| s.to_bits());
            let said = Said::Unit(bits.collect(), unit.samples, unit.sample_rate);
            self.0.push(said);
            Ok(())
        }
    }

    /// A few units a read, whatever is asked for: many reads are ahead.
    struct Trickle(Cursor<Vec<u8>>, usize);

    impl std::io::Read for Trickle {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let len = buffer.len().min(self.1);
            self.0.read(&mut buffer[..len])
        }
    }

    fn input(stream: &[u8], read: usize) -> InputReader {
        InputReader::from_reader(Box::new(Trickle(Cursor::new(stream.to_vec()), read)), true)
    }

    fn on_one_thread(stream: &[u8], read: usize) -> Vec<Said> {
        let mut record = Record::default();
        let mut reader = IamfReader::new(false);
        let mut decode = || {
            input(stream, read).process_chunks(READ_BYTES, |chunk| {
                reader.push(chunk, &mut record)?;
                Ok(true)
            })?;
            reader.finish(&mut record)
        };
        let said = match decode() {
            Ok(()) => Said::Done(reader.units(), reader.skipped()),
            Err(error) => Said::Error(format!("{error:#}")),
        };
        record.0.push(said);
        record.0
    }

    fn on_threads(stream: &[u8], read: usize, threads: usize, audio: AudioPath) -> Vec<Said> {
        let (tx, rx) = mpsc::sync_channel(4);
        let thread = spawn_iamf_parallel_decoder_thread(IamfParallelConfig {
            threads,
            input: input(stream, read),
            tx,
            audio,
        });
        let mut record = Record::default();
        for message in rx {
            match message {
                Ok(IamfMessage::Log(level, message)) => record.log(level, message),
                Ok(IamfMessage::Sequence(sequence)) => record.sequence(&sequence).unwrap(),
                Ok(IamfMessage::Discontinuity) => record.discontinuity(),
                Ok(IamfMessage::Units(units)) => {
                    for unit in units.recv().unwrap() {
                        match &unit.packed {
                            Some(packed) => {
                                record.0.push(Said::Packed(packed.clone(), unit.samples));
                            }
                            None => record.unit(unit.borrow()).unwrap(),
                        }
                    }
                }
                Ok(IamfMessage::Done { units, skipped }) => {
                    record.0.push(Said::Done(units, skipped));
                }
                Err(error) => record.0.push(Said::Error(format!("{error:#}"))),
            }
        }
        thread.join().unwrap().unwrap();
        record.0
    }

    /// The decode of `stream` is the same on one thread and on several. What
    /// one thread says of it.
    fn check(name: &str, stream: &[u8]) -> Vec<Said> {
        let mut last = Vec::new();
        // The first: about one unit a read.
        for read in [stream.len() / 50, 50_000, READ_BYTES] {
            let expected = on_one_thread(stream, read);
            for threads in [2, 3, 8] {
                let got = on_threads(stream, read, threads, AudioPath::Raw);
                // Not `assert_eq`: thousands of samples.
                let at = expected.iter().zip(&got).position(|(a, b)| a != b);
                assert!(
                    at.is_none() && expected.len() == got.len(),
                    "{name}, reads of {read}, {threads} threads: {} said, {} expected, first \
                     difference at {at:?}",
                    got.len(),
                    expected.len(),
                );
            }
            last = expected;
        }
        last
    }

    fn units_in(said: &[Said]) -> usize {
        let unit = |said: &&Said| matches!(said, Said::Unit(..));
        said.iter().filter(unit).count()
    }

    fn stream(codec: Codec, units: impl IntoIterator<Item = Vec<Vec<u8>>>) -> Vec<u8> {
        let units: Vec<u8> = units.into_iter().flatten().flatten().collect();
        [descriptors(codec), units].concat()
    }

    const CODECS: [Codec; 3] = [Codec::Pcm, Codec::Opus, Codec::Flac];

    #[test]
    fn several_threads_decode_what_one_does() {
        for codec in CODECS {
            let one = stream(codec, (0..60).map(|n| unit(codec, n)));
            let said = check(&format!("{codec:?}"), &one);
            assert_eq!(units_in(&said), 60, "{codec:?}");
            // Another sequence, of another codec, then a cut OBU.
            let next = if codec == Codec::Opus {
                Codec::Pcm
            } else {
                Codec::Opus
            };
            let other = stream(next, (0..20).map(|n| unit(next, n)));
            let both = [&[4 << 3, 0], &one[..], &other, &[6 << 3, 9, 1]].concat();
            let said = check(&format!("{codec:?}, two sequences"), &both);
            assert_eq!(units_in(&said), 80, "{codec:?}");
            assert_eq!(said.last(), Some(&Said::Done(80, 2)));
        }
    }

    /// What the workers pack is what the handler packs of the units.
    #[test]
    fn the_workers_pack_the_audio_file_s_samples() {
        let stream = stream(Codec::Pcm, (0..30).map(|n| unit(Codec::Pcm, n)));
        let audio = AudioPath::Packed { bed_conform: false };
        let packed = on_threads(&stream, 20_000, 3, audio);
        let said = on_one_thread(&stream, 20_000);
        let Said::Sequence(sequence) = &said[1] else {
            panic!("{:?}", said[1]);
        };
        let layout = FileLayout::of(sequence, false);
        let mut interleaved = Vec::new();
        for (said, packed) in said.iter().zip(&packed) {
            let (Said::Unit(bits, samples, sample_rate), Said::Packed(bytes, _)) = (said, packed)
            else {
                assert_eq!(said, packed);
                continue;
            };
            let bed: Vec<f32> = bits.iter().map(|&bits| f32::from_bits(bits)).collect();
            let unit = Unit {
                bed: Some(&bed),
                objects: &[],
                samples: *samples,
                sample_rate: *sample_rate,
            };
            layout.interleave(&unit, &mut interleaved);
            let expected: Vec<u8> = interleaved
                .iter()
                .flat_map(|sample| sample.to_be_bytes()[1..].to_vec())
                .collect();
            assert_eq!(bytes.len(), samples * 6 * 3);
            assert!(*bytes == expected);
        }
    }

    /// A damaged stream loses the same units, for the same reasons, and the
    /// decoders start again from the same state.
    #[test]
    fn a_damaged_stream_loses_the_same_units() {
        for codec in CODECS {
            let refused: &[u8] = match codec {
                Codec::Pcm => &[1; 5],
                // As many frames as the count byte says: none.
                Codec::Opus => &[0xFF, 0],
                Codec::Flac => &[0xFF, 0xF8, 0, 0],
            };
            let damages: [(&str, &str, Vec<u8>); 5] = [
                (
                    "a packet its codec refuses",
                    "decode error",
                    frame(2, 0, refused),
                ),
                (
                    "an audio frame without its id",
                    "decode error",
                    obu(5 << 3, &[0x80]),
                ),
                (
                    "a frame too many",
                    "decode error",
                    frame(1, 0, &packet(codec, 2, 7)),
                ),
                (
                    "frames trimmed apart",
                    "render error",
                    frame(2, 5, &packet(codec, 1, 7)),
                ),
                // Reads as an OBU still arriving: nothing decodes any more.
                ("a frame cut in its trims", "", obu((6 << 3) | 2, &[0x80])),
            ];
            for (name, error, damage) in damages {
                let mut units: Vec<_> = (0..90).map(|n| unit(codec, n)).collect();
                // In place of the third substream's, but for the frame too many.
                let third = units[40].len() - 3;
                if name == "a frame too many" {
                    units[40].push(damage);
                } else {
                    units[40][third] = damage;
                }
                let said = check(&format!("{codec:?}, {name}"), &stream(codec, units));
                let errors = said.iter().filter(|said| {
                    matches!(said, Said::Log(log::Level::Warn, text) if text.contains(error))
                });
                assert_eq!(errors.count() > 0, !error.is_empty(), "{codec:?}, {name}");
                assert!(units_in(&said) < 90, "{codec:?}, {name}");
            }
        }
    }

    /// A FLAC frame of one channel in a pair's substream leaves the other as
    /// the frame before had it, which only the lane's own packets tell.
    #[test]
    fn a_flac_frame_short_of_a_channel_is_decoded_after_the_one_before() {
        for at in [0, 1, 30, 31] {
            let mut units: Vec<_> = (0..60).map(|n| unit(Codec::Flac, n)).collect();
            let pair = units[at].len() - 5;
            let trim = if at == 0 { 312 } else { 0 };
            units[at][pair] = frame(0, trim, &packet(Codec::Flac, 1, 99));
            let said = check(&format!("unit {at}"), &stream(Codec::Flac, units));
            assert_eq!(units_in(&said), 60);
        }
    }

    /// So does one after a frame that failed half way: what is left is that
    /// frame's in part, and the one's before it.
    #[test]
    fn a_flac_frame_short_of_a_channel_is_decoded_after_a_failed_one() {
        for apart in [1, 2, 40] {
            let mut units: Vec<_> = (0..90).map(|n| unit(Codec::Flac, n)).collect();
            let mut cut = packet(Codec::Flac, 2, 98);
            cut.truncate(cut.len() - 5);
            for (n, packet) in [(20, cut), (20 + apart, packet(Codec::Flac, 1, 99))] {
                let pair = units[n].len() - 5;
                units[n][pair] = frame(0, 0, &packet);
            }
            check(&format!("{apart} apart"), &stream(Codec::Flac, units));
        }
    }

    /// What it is left with may be that of a longer frame, however far back.
    #[test]
    fn a_flac_frame_short_of_a_channel_is_decoded_after_shorter_ones() {
        let lengths = |n| match n {
            0..10 => FRAME,
            // Ever shorter, for longer than the packets kept.
            10..100 => FRAME - 8 * (n - 9),
            _ => 200,
        };
        for at in [50, 150, 170] {
            let mut units: Vec<_> = (0..180)
                .map(|n| unit_of(Codec::Flac, n, if n == at { FRAME } else { lengths(n) }))
                .collect();
            let unit = &mut units[at as usize];
            let pair = unit.len() - 5;
            unit[pair] = frame(0, 0, &packet(Codec::Flac, 1, 99));
            let said = check(&format!("unit {at}"), &stream(Codec::Flac, units));
            assert_eq!(units_in(&said), 180);
        }
    }

    /// The FLAC decoder panics on a frame longer than announced, or with a
    /// channel too many: a damaged packet like another, however many of them.
    #[test]
    fn packets_the_decoder_panics_on_are_refused() {
        let long = packet_of(Codec::Flac, 2, 97, FRAME + 1);
        let wide = packet(Codec::Flac, 2, 97);
        for (id, packet) in [(0, long), (2, wide)] {
            let mut units: Vec<_> = (0..90).map(|n| unit(Codec::Flac, n)).collect();
            for n in (10..80).step_by(7) {
                let at = units[n].len() - 5 + usize::from(id);
                units[n][at] = frame(id, 0, &packet);
            }
            let said = check(&format!("substream {id}"), &stream(Codec::Flac, units));
            assert!(matches!(said.last(), Some(Said::Done(..))));
            assert!(units_in(&said) < 90);
        }
    }

    /// A task that panics loses what it was to give, not the worker.
    #[test]
    fn a_worker_outlives_the_tasks_that_panic() {
        let pool = Pool::default();
        let layout = |sequence| Arc::new(FileLayout::of(sequence, false));
        let said = on_one_thread(&stream(Codec::Pcm, [unit(Codec::Pcm, 0)]), READ_BYTES);
        let Said::Sequence(sequence) = &said[1] else {
            panic!("{:?}", said[1]);
        };
        // Samples, and a bed without channels.
        let short = || OwnedUnit {
            bed: Some(Vec::new()),
            objects: Vec::new(),
            samples: 2,
            sample_rate: 48_000,
            packed: None,
        };
        let lost: Vec<_> = (0..3)
            .map(|_| {
                let (done, packed) = mpsc::channel();
                pool.push(Task::Pack {
                    layout: layout(sequence),
                    units: vec![short()],
                    done,
                });
                packed
            })
            .collect();
        thread::scope(|scope| {
            let _closer = Closer(&pool);
            scope.spawn(|| work(&pool));
            assert!(lost.iter().all(|packed| packed.recv().is_err()));
        });
    }

    /// Buffers that come back in greater number than they leave do not pile up.
    #[test]
    fn spare_buffers_are_bounded() {
        let pool = Pool::default();
        for _ in 0..3 {
            keep(&pool.frames, (0..SPARE_BUFFERS).map(|_| vec![0.0]));
        }
        assert_eq!(lock(&pool.frames).len(), SPARE_BUFFERS);
        assert_eq!(
            pool.frame_buffers(SPARE_BUFFERS + 5).len(),
            SPARE_BUFFERS + 5
        );
    }

    /// A writer that stops ends the decode instead of leaving it waiting.
    #[test]
    fn the_decode_ends_with_its_writer() {
        let stream = stream(Codec::Pcm, (0..200).map(|n| unit(Codec::Pcm, n)));
        let (tx, rx) = mpsc::sync_channel(1);
        let thread = spawn_iamf_parallel_decoder_thread(IamfParallelConfig {
            threads: 2,
            input: input(&stream, 3000),
            tx,
            audio: AudioPath::Packed { bed_conform: false },
        });
        assert!(rx.recv().unwrap().is_ok());
        drop(rx);
        thread.join().unwrap().unwrap();
    }
}
