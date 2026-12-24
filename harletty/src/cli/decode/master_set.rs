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
use crate::cli::command::AudioFormat;
use anyhow::Result;
use damf::{Configuration, Event};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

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
}

/// How the events of a metadata payload become the ones written, given those
/// of the payloads before it. The first payload is written whole, and a later
/// one as what it changes; the policies differ in the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventDiff {
    /// The payloads are the stream's own (E-AC-3), and one without update
    /// timing restates what is in force: a ramp it states again is dropped,
    /// and the next payload is compared with what was written. Each payload
    /// replaces the one before it as the reference: an object it leaves out
    /// gets no event from the first later one that states it again, only
    /// from what changes after that. The `sampleRate` header is written until
    /// a payload has had events.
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
    fn create(spec: &AudioSpec<'_>) -> Result<Self> {
        let &AudioSpec {
            sample_rate,
            channel_count,
            ..
        } = spec;
        if let Some(prefix) = spec.mono_prefix {
            log::info!(
                "Creating {channel_count} mono audio files: {}",
                mono_path(prefix, 0).display()
            );
            return Ok(Self {
                writer: AudioWriter::create_mono(prefix, sample_rate, channel_count)?,
                target: AudioTarget::Mono {
                    prefix: prefix.to_path_buf(),
                },
                channel_count,
            });
        }
        let (path, _) = create_output_paths(spec.base_path, spec.format, spec.spatial);
        log::info!("Creating audio file: {}", path.display());
        let (writer, container) = match (spec.format, spec.spatial) {
            (AudioFormat::Caf, _) | (_, true) => (
                AudioWriter::create_caf(path.clone(), sample_rate, channel_count as u32, &[])?,
                AudioFormat::Caf,
            ),
            (AudioFormat::W64, false) => (
                AudioWriter::create_w64(path.clone(), sample_rate, channel_count as u32)?,
                AudioFormat::W64,
            ),
            (AudioFormat::F32le, false) => anyhow::bail!("f32le requires TrueHD"),
            (AudioFormat::Pcm, false) => (AudioWriter::create_pcm(path.clone())?, AudioFormat::Pcm),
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
        let OpenAudio {
            writer,
            target,
            channel_count,
        } = self.audio;
        writer.close_and_drop()?;
        let written = match &target {
            AudioTarget::File { path, container } => {
                PcmReadBack::interleaved(path, *container, channel_count, self.frames)?
            }
            AudioTarget::Mono { prefix } => PcmReadBack::mono(prefix, channel_count, self.frames)?,
        };
        Ok(Rewrite {
            written,
            written_channels: channel_count,
            written_target: target,
            audio: OpenAudio::create(spec)?,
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
    audio: Option<OpenAudio>,
    /// Sample frames written to the audio so far.
    written_frames: u64,
    /// Interleaving scratch, reused across frames.
    interleaved: Vec<i32>,
    /// The `.atmos.metadata` file, once created.
    metadata: Option<BufWriter<File>>,
    /// What the next payload is compared with.
    prev_events: Vec<Event>,
}

impl MasterSetWriter {
    /// Create the audio output.
    pub fn open_audio(&mut self, spec: &AudioSpec<'_>) -> Result<()> {
        self.audio = Some(OpenAudio::create(spec)?);
        Ok(())
    }

    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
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
        self.metadata = Some(BufWriter::new(File::create(path)?));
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
                self.prev_events = if payload.restates_current_state && !first {
                    Event::drop_re_asserted_ramps(&mut changes);
                    Event::baseline_after(&self.prev_events, &payload.events, &changes)
                } else {
                    std::mem::take(&mut payload.events)
                };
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
    fn payload(positions: &[f64]) -> Configuration {
        Configuration {
            sample_rate: Some(48_000),
            events: (10..)
                .zip(positions)
                .map(|(id, &x)| Event::position_update(id, 0, [x, 0.0, 0.0], 0))
                .collect(),
            restates_current_state: false,
        }
    }

    /// The metadata file these payloads make.
    fn written(test: &str, diff: EventDiff, payloads: &[&[f64]]) -> String {
        let dir = std::env::temp_dir().join(format!("harletty-set-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = MasterSetWriter::default();
        for positions in payloads {
            files
                .write_payload(payload(positions), &dir.join("out"), diff)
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

    /// An object a payload leaves out, then states elsewhere: the DTS policy
    /// writes the move, the E-AC-3 one no longer has the object to compare.
    #[test]
    fn an_object_left_out_stands_or_is_forgotten() {
        let payloads: &[&[f64]] = &[&[0.25, 0.5], &[0.25], &[0.25, 0.75]];
        let second = |text: &str| text.matches("ID: 11\n").count();
        let frame = written("left-out-frame", EventDiff::Frame, payloads);
        assert_eq!(second(&frame), 2, "{frame}");
        let stated = written("left-out-payload", EventDiff::Payload, payloads);
        assert_eq!(second(&stated), 1, "{stated}");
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
