// SPDX-License-Identifier: Apache-2.0
//! The files a decode writes: the audio - one interleaved file, or a mono
//! set - and the `.atmos.metadata` beside it when they are a master set.
//!
//! The E-AC-3, DTS and IAMF handlers each hold one [`MasterSetWriter`]. What
//! they keep to themselves is which channel of a frame goes to which channel
//! of the file: that depends on how a codec names its channels, and their
//! file layouts share no more than a channel count. The TrueHD handler has
//! its own writer, for outputs that are split into segments.
//!
//! Where the codecs write the same thing differently, the difference is an
//! argument the handler passes: [`EventDiff`] for the metadata events and
//! [`BedFile`] for what becomes of a plain bed that is rewritten.

use super::output::{AudioWriter, PcmReadBack, create_output_paths, mono_path};
use super::output_files::{OutputFiles, Role};
use crate::cli::command::AudioFormat;
use anyhow::Result;
use damf::caf::ChannelLayout;
use damf::{Configuration, Event};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use truehd::structs::channel::ChannelLabel;

/// Sample frames handled at a time when silence is written or a file is
/// rewritten: bounds the scratch whatever the length of the span.
const CHUNK_FRAMES: usize = 4096;

/// The files an open audio writer fills, kept so that what went into them can
/// be read back if the audio has to be rewritten in another layout.
pub enum AudioTarget {
    /// One interleaved file, in this container.
    File {
        path: PathBuf,
        container: AudioFormat,
    },
    /// `<prefix>_<n>.wav`, one per channel.
    Mono { prefix: PathBuf },
}

/// The audio output to create.
pub struct AudioSpec<'a> {
    pub base_path: &'a Path,
    /// Write one mono WAV per channel, `<prefix>_<n>.wav`, instead of the
    /// interleaved file.
    pub mono_prefix: Option<&'a Path>,
    pub format: AudioFormat,
    pub sample_rate: u32,
    pub channel_count: usize,
    /// The audio of a master set: `.atmos.audio`, CAF whatever `format` is.
    pub spatial: bool,
    /// The speakers of the channels, in file order, for a CAF file to name its layout
    /// from: those of the bed alone where objects follow it. `None` where they are not
    /// known, which leaves the layout to a guess from the channel count.
    pub labels: Option<&'a [ChannelLabel]>,
    /// Whether a Wave64 file states them too, in a channel mask. It has none otherwise.
    pub masked: bool,
}

/// How the events of a metadata payload become the ones written, given those
/// of the payloads before it. The first payload is written whole, and a later
/// one as what it changes; the policies differ in the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventDiff {
    /// The payloads are the stream's own (E-AC-3), and one without update
    /// timing restates what is in force: a ramp it states again is dropped,
    /// and the next payload is compared with what was written. An object of
    /// the master set that payloads leave out stands as last written, and the
    /// first later one that states it again is compared with that. A payload
    /// after one without objects is written whole, after a `sampleRate`
    /// header: the header is written until a payload has had events.
    Payload,
    /// The payloads are made from each decoded frame (DTS). One with fewer
    /// objects than the master set leaves the others as last stated. The
    /// header is written once, with the first payload whether or not it has
    /// events - a fixed bed never has any - and a payload that changes
    /// nothing after it writes nothing.
    Frame,
}

/// What becomes of a plain bed file once it has been rewritten as the audio
/// of a master set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BedFile {
    /// It stays beside the master set, which does not hold all its channels
    /// (E-AC-3). A mono set is removed all the same: the master set has taken
    /// its names.
    Keep,
    /// It is removed: the master set carries its channels on (DTS).
    Remove,
}

/// An audio output being written.
struct OpenAudio {
    writer: AudioWriter,
    target: AudioTarget,
    channel_count: usize,
}

impl OpenAudio {
    fn create(outputs: &OutputFiles, spec: &AudioSpec<'_>) -> Result<Self> {
        let &AudioSpec {
            sample_rate,
            channel_count,
            labels,
            masked,
            ..
        } = spec;
        if let Some(prefix) = spec.mono_prefix {
            log::info!(
                "Creating {channel_count} mono audio files: {}",
                mono_path(prefix, 0).display()
            );
            return Ok(Self {
                writer: AudioWriter::create_mono(outputs, prefix, sample_rate, channel_count)?,
                target: AudioTarget::Mono {
                    prefix: prefix.to_path_buf(),
                },
                channel_count,
            });
        }
        let (path, _) = create_output_paths(spec.base_path, spec.format, spec.spatial);
        // The `.atmos` beside it names the channels of a master set. Its audio file
        // only states a layout for the counts a reader would take for a usual one:
        // the bigger beds have never had one here.
        let count = channel_count as u32;
        let labels =
            labels.filter(|_| !spec.spatial || ChannelLayout::assumed_order(count).is_some());
        log::info!("Creating audio file: {}", path.display());
        let (writer, container) = match (spec.format, spec.spatial) {
            (AudioFormat::Caf, _) | (_, true) => (
                AudioWriter::create_caf(outputs, &path, sample_rate, count, labels)?,
                AudioFormat::Caf,
            ),
            (AudioFormat::W64, false) => (
                AudioWriter::create_w64(
                    outputs,
                    &path,
                    sample_rate,
                    count,
                    labels.filter(|_| masked).unwrap_or_default(),
                )?,
                AudioFormat::W64,
            ),
            (AudioFormat::F32le, false) => anyhow::bail!("f32le requires TrueHD"),
            (AudioFormat::Pcm, false) => {
                (AudioWriter::create_pcm(outputs, &path)?, AudioFormat::Pcm)
            }
        };
        Ok(Self {
            writer,
            target: AudioTarget::File { path, container },
            channel_count,
        })
    }
}

/// The audio written so far, taken from its [`MasterSetWriter`] to be
/// rewritten in another layout.
pub struct WrittenAudio {
    outputs: OutputFiles,
    audio: OpenAudio,
    frames: u64,
}

impl WrittenAudio {
    /// Sample frames written.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn target(&self) -> &AudioTarget {
        &self.audio.target
    }

    /// Close the files, move them aside and create the ones `spec` describes.
    pub fn rewrite_to(self, spec: &AudioSpec<'_>) -> Result<Rewrite> {
        let outputs = &self.outputs;
        let OpenAudio {
            writer,
            target,
            channel_count,
        } = self.audio;
        writer.close_and_drop()?;
        let written = match &target {
            AudioTarget::File { path, container } => {
                PcmReadBack::interleaved(outputs, path, *container, channel_count, self.frames)?
            }
            AudioTarget::Mono { prefix } => {
                PcmReadBack::mono(outputs, prefix, channel_count, self.frames)?
            }
        };
        Ok(Rewrite {
            written,
            written_channels: channel_count,
            written_target: target,
            audio: OpenAudio::create(outputs, spec)?,
        })
    }
}

/// A rewrite under way: the old files moved aside, the new ones created and
/// empty. [`MasterSetWriter::complete_rewrite`] carries the samples over.
pub struct Rewrite {
    written: PcmReadBack,
    written_channels: usize,
    written_target: AudioTarget,
    audio: OpenAudio,
}

/// Writes the audio and the metadata events of one decode.
#[derive(Default)]
pub struct MasterSetWriter {
    outputs: OutputFiles,
    audio: Option<OpenAudio>,
    /// Sample frames written to the audio so far.
    written_frames: u64,
    /// Interleaving scratch, reused across frames.
    interleaved: Vec<i32>,
    /// The `.atmos.metadata` file, once created.
    metadata: Option<BufWriter<File>>,
    /// What the next payload is compared with, object by object in its order.
    prev_events: Vec<Event>,
    /// The objects of the master set: those of the first payload that has
    /// any. Only [`EventDiff::Payload`] keeps them.
    objects: Vec<MasterObject>,
}

/// An object of the master set, as the metadata file has it.
struct MasterObject {
    /// What the events written so far leave it at.
    state: Event,
    /// Whether payloads have left it out and the file has not caught up with
    /// what the later ones state of it.
    behind: bool,
}

impl MasterSetWriter {
    pub fn new(outputs: OutputFiles) -> Self {
        Self {
            outputs,
            ..Self::default()
        }
    }

    /// The files of the decode, for what a handler writes beside the audio.
    pub fn outputs(&self) -> &OutputFiles {
        &self.outputs
    }

    /// Create the audio output.
    pub fn open_audio(&mut self, spec: &AudioSpec<'_>) -> Result<()> {
        self.audio = Some(OpenAudio::create(&self.outputs, spec)?);
        Ok(())
    }

    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// Write `frames` sample frames of a spatial set, already packed as its CAF
    /// holds them: interleaved, 24 bits, big-endian.
    pub fn write_packed(&mut self, frames: usize, bytes: &[u8]) -> Result<()> {
        let Some(audio) = &mut self.audio else {
            return Ok(());
        };
        self.written_frames += frames as u64;
        match &mut audio.writer {
            AudioWriter::Caf(writer) => Ok(writer.write_data(bytes)?),
            _ => anyhow::bail!("packed samples are for a CAF file"),
        }
    }

    /// Write `frames` sample frames to the audio, if there is one. `fill`
    /// leaves them interleaved in the buffer it is given, which holds what
    /// was written last; it is not called when there is nothing to write.
    pub fn write_frames(&mut self, frames: usize, fill: impl FnOnce(&mut Vec<i32>)) -> Result<()> {
        let Some(audio) = &mut self.audio else {
            return Ok(());
        };
        self.written_frames += frames as u64;
        if audio.channel_count == 0 || frames == 0 {
            return Ok(());
        }
        fill(&mut self.interleaved);
        audio
            .writer
            .write_pcm_samples(&self.interleaved, audio.channel_count)
    }

    /// Write `frames` sample frames of silence to the audio, if there is one.
    pub fn write_silence(&mut self, frames: u64) -> Result<()> {
        let Some(audio) = &mut self.audio else {
            return Ok(());
        };
        self.written_frames += frames;
        let channel_count = audio.channel_count;
        if channel_count == 0 {
            return Ok(());
        }
        self.interleaved.clear();
        self.interleaved
            .resize(frames.min(CHUNK_FRAMES as u64) as usize * channel_count, 0);
        let mut left = frames;
        while left > 0 {
            let chunk = left.min(CHUNK_FRAMES as u64) as usize;
            audio
                .writer
                .write_pcm_samples(&self.interleaved[..chunk * channel_count], channel_count)?;
            left -= chunk as u64;
        }
        Ok(())
    }

    /// Take the audio out to rewrite it in another layout, if there is one.
    pub fn take_audio(&mut self) -> Option<WrittenAudio> {
        self.audio.take().map(|audio| WrittenAudio {
            outputs: self.outputs.clone(),
            audio,
            frames: self.written_frames,
        })
    }

    /// Carry the samples of a rewrite over and go on writing to its files.
    /// `sources` gives, for each channel of the new audio, the one of the old
    /// that goes there: `None` is silent.
    pub fn complete_rewrite(
        &mut self,
        rewrite: Rewrite,
        sources: &[Option<usize>],
        bed_file: BedFile,
    ) -> Result<()> {
        let Rewrite {
            mut written,
            written_channels,
            written_target,
            mut audio,
        } = rewrite;
        let mut samples = Vec::new();
        loop {
            let frames = written.read(CHUNK_FRAMES, &mut samples)?;
            if frames == 0 {
                break;
            }
            self.interleaved.clear();
            self.interleaved.reserve(frames * sources.len());
            for frame in 0..frames {
                let first = frame * written_channels;
                self.interleaved.extend(
                    sources
                        .iter()
                        .map(|source| source.map_or(0, |channel| samples[first + channel])),
                );
            }
            if audio.channel_count > 0 {
                audio
                    .writer
                    .write_pcm_samples(&self.interleaved, audio.channel_count)?;
            }
        }
        match (bed_file, written_target) {
            (BedFile::Keep, AudioTarget::File { path, .. }) => written.restore(&path)?,
            (BedFile::Keep, AudioTarget::Mono { .. }) | (BedFile::Remove, _) => written.remove()?,
        }
        self.audio = Some(audio);
        Ok(())
    }

    /// Create the metadata file, empty.
    pub fn create_metadata(&mut self, base_path: &Path) -> Result<()> {
        let (_, path) = create_output_paths(base_path, AudioFormat::Caf, true);
        log::info!("Creating metadata file: {}", path.display());
        self.metadata = Some(BufWriter::new(self.outputs.create(&path, Role::Decode)?));
        Ok(())
    }

    /// Append events to the metadata file as they are, if there is one,
    /// after the `sampleRate` header or without it.
    pub fn write_events(&mut self, events: &mut Configuration, header: bool) -> Result<()> {
        if let Some(writer) = &mut self.metadata {
            write!(writer, "{}", events.serialize_events(!header))?;
        }
        Ok(())
    }

    /// Add to `changes`, what `payload` changes from the one before it, what
    /// is missing of the objects that come back after payloads that left them
    /// out, and note what the file then says of each object.
    ///
    /// Such an object is found by its ID, its rank differs if the bed changed,
    /// and compared with its state in the file, until the file has caught up
    /// with it: a restated ramp is no event, but the next move needs it.
    fn follow_objects(&mut self, payload: &[Event], restated: bool, changes: &mut Vec<Event>) {
        if self.objects.is_empty() {
            let objects = changes.iter().cloned();
            self.objects = objects
                .map(|state| MasterObject {
                    state,
                    behind: false,
                })
                .collect();
            return;
        }
        // The comparison of the payloads stops where the one before did.
        changes.resize(payload.len(), Event::default());
        for object in &mut self.objects {
            let rank = payload.iter().position(|e| e.id() == object.state.id());
            let Some(rank) = rank else {
                object.behind = true;
                continue;
            };
            if object.behind {
                let mut missing = [object.state.diff(&payload[rank])];
                if restated {
                    Event::drop_re_asserted_ramps(&mut missing);
                }
                changes[rank].apply(&missing[0]);
            }
            object.state.apply(&changes[rank]);
            object.behind &= object.state.diff(&payload[rank]) != Event::default();
        }
    }

    /// Append what a payload changes to the metadata file, creating the file
    /// on the first one.
    pub fn write_payload(
        &mut self,
        mut payload: Configuration,
        base_path: &Path,
        diff: EventDiff,
    ) -> Result<()> {
        let first = self.prev_events.is_empty();
        let mut changes = if first {
            payload.events.clone()
        } else {
            Event::compare_event_vectors(&self.prev_events, &payload.events)
        };
        let header_written = match diff {
            EventDiff::Payload => {
                // An object whose restatement was dropped keeps its last
                // written state: the restatement zeroed its ramp without the
                // file saying so, and a zero-ramp move diffed against it
                // would come out without a ramp.
                let restated = payload.restates_current_state && !first;
                let kept = restated.then(|| {
                    Event::drop_re_asserted_ramps(&mut changes);
                    Event::baseline_after(&self.prev_events, &payload.events, &changes)
                });
                self.follow_objects(&payload.events, restated, &mut changes);
                self.prev_events = kept.unwrap_or(payload.events);
                !first
            }
            EventDiff::Frame => {
                let stated = payload.events.len();
                if stated < self.prev_events.len() {
                    self.prev_events[..stated].clone_from_slice(&payload.events);
                } else {
                    self.prev_events = std::mem::take(&mut payload.events);
                }
                let header_written = self.metadata.is_some();
                if changes.is_empty() && header_written {
                    return Ok(());
                }
                header_written
            }
        };
        payload.events = changes;
        if self.metadata.is_none() {
            self.create_metadata(base_path)?;
        }
        self.write_events(&mut payload, !header_written)?;
        if let Some(writer) = &mut self.metadata {
            writer.flush()?;
        }
        Ok(())
    }

    /// Finish the files.
    pub fn finish(&mut self) -> Result<()> {
        if let Some(mut audio) = self.audio.take() {
            audio.writer.finish()?;
        }
        if let Some(mut metadata) = self.metadata.take() {
            metadata.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A payload stating objects 10, 11, … at these x positions.
    fn payload(sample: u64, positions: &[f64]) -> Configuration {
        let objects: Vec<_> = (10..).zip(positions).map(|(id, &x)| (id, x, 0)).collect();
        stating(sample, &objects, false)
    }

    /// A payload stating these objects: ID, x position, ramp.
    fn stating(
        sample: u64,
        objects: &[(u32, f64, u32)],
        restates_current_state: bool,
    ) -> Configuration {
        let event = |&(id, x, ramp): &(u32, f64, u32)| {
            Event::position_update(id, sample, [x, 0.0, 0.0], ramp)
        };
        Configuration {
            sample_rate: Some(48_000),
            events: objects.iter().map(event).collect(),
            restates_current_state,
        }
    }

    /// The metadata file made by payloads of these positions, at samples 0,
    /// 1, …
    fn written(test: &str, diff: EventDiff, payloads: &[&[f64]]) -> String {
        let payloads = (0..).zip(payloads);
        written_from(test, diff, payloads.map(|(sample, xs)| payload(sample, xs)))
    }

    /// The metadata file these payloads make.
    fn written_from(
        test: &str,
        diff: EventDiff,
        payloads: impl IntoIterator<Item = Configuration>,
    ) -> String {
        let dir = std::env::temp_dir().join(format!("harletty-set-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = MasterSetWriter::default();
        for payload in payloads {
            files
                .write_payload(payload, &dir.join("out"), diff)
                .unwrap();
        }
        files.finish().unwrap();
        let text = std::fs::read_to_string(dir.join("out.atmos.metadata")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        text
    }

    /// Payloads without events, then one with: the DTS policy writes the
    /// header once, the E-AC-3 one until there has been an event.
    #[test]
    fn the_header_is_written_once_or_until_the_first_event() {
        let payloads: &[&[f64]] = &[&[], &[], &[0.5], &[0.5]];
        let headers = |text: &str| text.matches("sampleRate").count();
        let events = |text: &str| text.matches("samplePos").count();
        let frame = written("header-frame", EventDiff::Frame, payloads);
        assert_eq!((headers(&frame), events(&frame)), (1, 1), "{frame}");
        let stated = written("header-payload", EventDiff::Payload, payloads);
        assert_eq!((headers(&stated), events(&stated)), (3, 1), "{stated}");
    }

    /// The events of a metadata file that carry a position: object, sample, x.
    fn positions(text: &str) -> Vec<(u32, u64, f64)> {
        let field = |event: &str, name: &str| {
            let (_, value) = event.split_once(name)?;
            Some(value.lines().next()?.trim().to_owned())
        };
        text.split("- ")
            .skip(1)
            .filter_map(|event| {
                let pos = field(event, "pos: [")?;
                Some((
                    field(event, "ID: ")?.parse().unwrap(),
                    field(event, "samplePos: ")?.parse().unwrap(),
                    pos.split(',').next()?.parse().unwrap(),
                ))
            })
            .collect()
    }

    /// The first payload is written whole. An object a later one leaves out
    /// and a third states elsewhere gets an event for the move, whichever the
    /// policy.
    #[test]
    fn an_object_stated_again_elsewhere_gets_an_event() {
        for diff in [EventDiff::Payload, EventDiff::Frame] {
            let payloads: &[&[f64]] = &[&[0.25, 0.5], &[0.25], &[0.25, 0.75]];
            let text = written(&format!("elsewhere-{diff:?}"), diff, payloads);
            assert_eq!(
                positions(&text),
                [(10, 0, 0.25), (11, 0, 0.5), (11, 2, 0.75)],
                "{diff:?}: {text}"
            );
        }
    }

    /// Stated again where it was, an object has not changed.
    #[test]
    fn an_object_stated_again_in_place_gets_no_event() {
        let payloads: &[&[f64]] = &[&[0.25, 0.5], &[0.25], &[0.25, 0.5], &[0.25, 0.75]];
        let text = written("in-place", EventDiff::Payload, payloads);
        assert_eq!(
            positions(&text),
            [(10, 0, 0.25), (11, 0, 0.5), (11, 3, 0.75)],
            "{text}"
        );
        assert_eq!(text.matches("ID: ").count(), 3, "{text}");
    }

    /// Several objects, left out of several payloads in a row and not of the
    /// same ones: each is compared with its own last state.
    #[test]
    fn objects_left_out_for_long_keep_their_last_states() {
        let payloads: &[&[f64]] = &[
            &[0.1, 0.2, 0.3, 0.4],
            &[0.1, 0.25],
            &[0.15],
            &[0.15],
            &[0.15, 0.25, 0.35, 0.4],
        ];
        let text = written("for-long", EventDiff::Payload, payloads);
        assert_eq!(
            positions(&text)[4..],
            [(11, 1, 0.25), (10, 2, 0.15), (12, 4, 0.35)],
            "{text}"
        );
        assert_eq!(text.matches("ID: ").count(), 7, "{text}");
    }

    /// A payload without objects leaves them all out. The next one is written
    /// whole, and an object it does not have yet is still known.
    #[test]
    fn an_object_is_known_across_a_payload_without_objects() {
        let payloads: &[&[f64]] = &[&[0.25, 0.5], &[], &[0.25], &[0.25, 0.75]];
        let text = written("across", EventDiff::Payload, payloads);
        assert_eq!(
            positions(&text),
            [(10, 0, 0.25), (11, 0, 0.5), (10, 2, 0.25), (11, 3, 0.75)],
            "{text}"
        );
    }

    /// An object the first payload does not have is not one of the master
    /// set, whose header is made from that payload: it gets no event when it
    /// comes back, not even where a payload without objects had the next one
    /// written whole.
    #[test]
    fn an_object_never_declared_gets_no_event_on_its_return() {
        let payloads: &[&[f64]] = &[&[0.25], &[0.25, 0.5], &[0.25], &[0.25, 0.75]];
        let text = written("undeclared", EventDiff::Payload, payloads);
        assert_eq!(positions(&text), [(10, 0, 0.25)], "{text}");

        let payloads: &[&[f64]] = &[&[0.25], &[], &[0.25, 0.5], &[0.25], &[0.25, 0.75]];
        let text = written("undeclared-whole", EventDiff::Payload, payloads);
        assert_eq!(
            positions(&text),
            [(10, 0, 0.25), (10, 2, 0.25), (11, 2, 0.5)],
            "{text}"
        );
    }

    /// An object is known by its ID: when the bed changes, another object
    /// takes its rank - here at the very place it comes back to - also in a
    /// payload that restates what is in force.
    #[test]
    fn an_object_left_out_is_known_by_its_id() {
        let bed_and_objects = [(0, 0.5, 0), (3, 0.5, 0), (10, 0.5, 0)];
        let without_bed = [(10, 0.75, 0)];
        let bed_moved = [(0, 0.75, 0), (3, 0.5, 0), (10, 0.75, 0)];
        for (restates, second) in [
            (false, &bed_and_objects[1..]),
            (true, &bed_and_objects[1..2]),
        ] {
            let text = written_from(
                &format!("by-id-{restates}"),
                EventDiff::Payload,
                [
                    stating(0, &bed_and_objects, false),
                    stating(1, second, restates),
                    stating(2, &without_bed, false),
                    stating(3, &bed_moved, false),
                    stating(4, &bed_and_objects, false),
                ],
            );
            let of_the_bed: Vec<_> = positions(&text)
                .into_iter()
                .filter(|&(id, ..)| id < 10)
                .collect();
            assert_eq!(
                of_the_bed,
                [(0, 0, 0.5), (3, 0, 0.5), (0, 3, 0.75), (0, 4, 0.5)],
                "{text}"
            );
        }
    }

    /// The event of an object that comes back has what changed of it, and
    /// nothing of what the file already says.
    #[test]
    fn an_object_coming_back_states_only_what_changed() {
        let text = written_from(
            "partial",
            EventDiff::Payload,
            [
                stating(0, &[(10, 0.1, 64), (11, 0.5, 64)], false),
                stating(1, &[(10, 0.1, 64), (11, 0.6, 64)], false),
                stating(2, &[(10, 0.1, 64)], false),
                stating(3, &[(10, 0.1, 64), (11, 0.5, 64)], false),
                stating(4, &[(10, 0.1, 64)], false),
                stating(5, &[(10, 0.1, 64), (11, 0.5, 0)], false),
            ],
        );
        let (_, back) = text.split_once("samplePos: 3").expect(&text);
        let (moved, ramped) = back.split_once("samplePos: 5").expect(&text);
        assert!(moved.contains("pos: [0.5"), "{text}");
        assert!(!moved.contains("rampLength"), "{text}");
        assert!(!ramped.contains("pos:"), "{text}");
        assert!(ramped.contains("rampLength: 0"), "{text}");
    }

    /// Where another object had the rank of one that comes back, the events
    /// that comparing the two gives stay, although this one did not move.
    #[test]
    fn a_change_of_bed_keeps_its_events() {
        let both = |ramp| [(3, 0.1, ramp), (10, 0.2, 0)];
        for (ramp, stated) in [(0, "rampLength"), (64, "rampLength: 64")] {
            let text = written_from(
                &format!("bed-{ramp}"),
                EventDiff::Payload,
                [
                    stating(0, &both(0), false),
                    stating(1, &both(0)[1..], false),
                    stating(2, &both(ramp), false),
                ],
            );
            assert_eq!(positions(&text)[2..], [(10, 1, 0.2), (3, 2, 0.1)], "{text}");
            let (_, back) = text.split_once("samplePos: 2").expect(&text);
            assert_eq!(back.contains(stated), ramp != 0, "{text}");
        }
    }

    /// The payloads themselves are still compared by rank, and what is added
    /// for an object that comes back does not change that comparison.
    #[test]
    fn the_payloads_stay_compared_by_rank() {
        // 10 came back, and stays while 3 does: it is past the end of the
        // payload before, which leaves its new ramp unsaid.
        let text = written_from(
            "stays",
            EventDiff::Payload,
            [
                stating(0, &[(3, 0.1, 64), (10, 0.2, 64)], false),
                stating(1, &[(3, 0.1, 64)], false),
                stating(2, &[(3, 0.1, 64), (10, 0.2, 64)], false),
                stating(3, &[(10, 0.2, 64)], false),
                stating(4, &[(3, 0.1, 0), (10, 0.2, 0)], false),
            ],
        );
        let (_, last) = text.split_once("samplePos: 4").expect(&text);
        assert!(!last.contains("ID: 10"), "{text}");

        // 3 comes back at the rank and the place of 0, which had a ramp. The
        // move of 3 is added, and the ramp of 0 stays the reference.
        let text = written_from(
            "reference",
            EventDiff::Payload,
            [
                stating(0, &[(0, 0.5, 64), (3, 0.1, 64)], false),
                stating(1, &[(0, 0.5, 64)], false),
                stating(2, &[(3, 0.5, 0)], true),
                stating(3, &[(3, 0.5, 0)], false),
            ],
        );
        assert_eq!(positions(&text)[2..], [(3, 2, 0.5)], "{text}");
        let (_, last) = text.split_once("samplePos: 3").expect(&text);
        assert!(last.contains("rampLength: 0"), "{text}");
    }

    /// A payload that restates an object left out of the one before it, and
    /// zeroes its ramp, says nothing new of it either. The jump after it
    /// states the ramp, whether or not the object was left out once more.
    #[test]
    fn a_ramp_restated_after_an_absence_is_no_event() {
        for second_absence in [false, true] {
            let mut payloads = vec![
                stating(0, &[(10, 0.1, 0), (11, 0.5, 100)], false),
                stating(512, &[(10, 0.1, 0)], true),
                stating(1024, &[(10, 0.1, 0), (11, 0.5, 0)], true),
            ];
            if second_absence {
                payloads.push(stating(1280, &[(10, 0.1, 0)], true));
            }
            payloads.push(stating(1536, &[(10, 0.1, 0), (11, 0.75, 0)], false));
            let text = written_from(
                &format!("ramp-after-absence-{second_absence}"),
                EventDiff::Payload,
                payloads,
            );
            assert!(!text.contains("samplePos: 1024"), "{text}");
            let (_, jump) = text.split_once("samplePos: 1536").expect(&text);
            assert!(jump.contains("rampLength: 0"), "{text}");
        }
    }

    /// A payload that restates an object under a ramp zeroes the ramp: that is
    /// no event. The ramp in force stays the reference, so the jump after it
    /// says that it has none.
    #[test]
    fn a_restated_ramp_is_no_event_and_the_next_jump_states_its_own() {
        let dir = std::env::temp_dir().join(format!("harletty-set-ramp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = MasterSetWriter::default();
        for (sample, x, ramp, restates_current_state) in [
            (0, 0.5, 100, false),
            (512, 0.5, 0, true),
            (1024, 0.75, 0, false),
        ] {
            let payload = Configuration {
                sample_rate: Some(48_000),
                events: vec![Event::position_update(10, sample, [x, 0.0, 0.0], ramp)],
                restates_current_state,
            };
            files
                .write_payload(payload, &dir.join("out"), EventDiff::Payload)
                .unwrap();
        }
        files.finish().unwrap();
        let text = std::fs::read_to_string(dir.join("out.atmos.metadata")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!text.contains("samplePos: 512"), "{text}");
        let (_, jump) = text.split_once("samplePos: 1024").expect(&text);
        assert!(jump.contains("rampLength: 0"), "{text}");
    }
}
