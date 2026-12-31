// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;
use damf::caf::{CAFWriter, Endianness};
use damf::wav::{WAVWriter, channel_mask};
use damf::{FILE_BUFFER, pack_24bit};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use truehd::structs::channel::ChannelLabel;

use super::super::command::AudioFormat;
use super::output_files::{OutputFiles, Role};

pub fn create_path_with_suffix(base_path: &Path, suffix: &str) -> PathBuf {
    let mut path = base_path.to_path_buf();
    let new_name = format!(
        "{}.{}",
        base_path.file_name().unwrap().to_string_lossy(),
        suffix
    );
    path.set_file_name(new_name);
    path
}

pub fn create_path_with_extension(base_path: &Path, expected_ext: &str) -> PathBuf {
    if let Some(existing_ext) = base_path.extension() {
        if existing_ext == expected_ext {
            base_path.to_path_buf()
        } else {
            let mut path = base_path.to_path_buf();
            let new_name = format!(
                "{}.{}",
                base_path.file_name().unwrap().to_string_lossy(),
                expected_ext
            );
            path.set_file_name(new_name);
            path
        }
    } else {
        let mut path = base_path.to_path_buf();
        path.set_extension(expected_ext);
        path
    }
}

pub fn create_output_paths(
    base_path: &Path,
    format: AudioFormat,
    has_atmos: bool,
) -> (PathBuf, PathBuf) {
    let audio_ext = match (format, has_atmos) {
        (AudioFormat::Caf, false) => "caf",
        (AudioFormat::Pcm, false) => "pcm",
        (AudioFormat::F32le, false) => "f32le",
        (AudioFormat::W64, false) => "wav",
        (_, true) => "atmos.audio",
    };

    let audio_path = create_path_with_extension(base_path, audio_ext);

    let metadata_path = if has_atmos {
        create_path_with_extension(base_path, "atmos.metadata")
    } else {
        PathBuf::new() // Empty path for non-atmos
    };

    (audio_path, metadata_path)
}

/// `file`, buffered for audio.
pub fn file_writer(file: File) -> BufWriter<File> {
    BufWriter::with_capacity(FILE_BUFFER, file)
}

pub enum AudioWriter {
    Pcm(BufWriter<File>, Vec<u8>),
    F32le(BufWriter<File>, Vec<u8>),
    Caf(CAFWriter<BufWriter<File>>),
    W64(WAVWriter<File>),
    /// One mono RIFF WAV per channel, `<prefix>_<n>.wav`, n from 0 in the
    /// order the interleaved file would have had.
    Mono(MonoWavSet),
}

/// A set of mono 24-bit RIFF WAV files written in lockstep, one per channel.
/// Plain RIFF rather than Wave64: a mono channel of a feature film is under
/// a gigabyte, and the readers these files are for expect RIFF.
pub struct MonoWavSet {
    files: Vec<BufWriter<File>>,
    /// Bytes of PCM written to each file so far.
    data_bytes: u64,
    /// Scratch, one per channel, reused across calls: no allocation per frame.
    scratch: Vec<Vec<u8>>,
}

impl MonoWavSet {
    const HEADER: u64 = 44;

    /// Create `<prefix>_<n>.wav` for n in 0..channel_count, headers written
    /// with placeholder sizes that `finish` fills in.
    pub fn create(
        outputs: &OutputFiles,
        prefix: &Path,
        sample_rate: u32,
        channel_count: usize,
    ) -> Result<Self> {
        let mut files = Vec::with_capacity(channel_count);
        for n in 0..channel_count {
            let path = mono_path(prefix, n);
            let mut file = file_writer(outputs.create(&path, Role::Decode)?);
            write_riff_header(&mut file, sample_rate, 0)?;
            files.push(file);
        }
        Ok(Self {
            files,
            data_bytes: 0,
            scratch: vec![Vec::new(); channel_count],
        })
    }

    pub fn channel_count(&self) -> usize {
        self.files.len()
    }

    /// De-interleave `samples` (24-bit values in i32) into the files.
    pub fn write_interleaved(&mut self, samples: &[i32], channel_count: usize) -> Result<()> {
        if channel_count != self.files.len() {
            anyhow::bail!(
                "mono export: {} channels written to a set of {}",
                channel_count,
                self.files.len()
            );
        }
        let frames = samples.len() / channel_count;
        for (channel, scratch) in self.scratch.iter_mut().enumerate() {
            scratch.clear();
            scratch.reserve(frames * 3);
            for frame in 0..frames {
                let bytes = samples[frame * channel_count + channel].to_le_bytes();
                scratch.extend_from_slice(&bytes[..3]);
            }
            self.files[channel].write_all(scratch)?;
        }
        self.data_bytes += (frames * 3) as u64;
        Ok(())
    }

    /// Patch the RIFF and data sizes and flush every file.
    pub fn finish(&mut self) -> Result<()> {
        for file in &mut self.files {
            file.flush()?;
            let end = file.stream_position()?;
            let data = end.saturating_sub(Self::HEADER).min(u64::from(u32::MAX));
            file.seek(std::io::SeekFrom::Start(4))?;
            file.write_all(&((data + Self::HEADER - 8) as u32).to_le_bytes())?;
            file.seek(std::io::SeekFrom::Start(40))?;
            file.write_all(&(data as u32).to_le_bytes())?;
            file.flush()?;
            file.seek(std::io::SeekFrom::Start(end))?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        for file in &mut self.files {
            file.flush()?;
        }
        Ok(())
    }
}

/// `<prefix>_<n>.wav`.
pub fn mono_path(prefix: &Path, n: impl std::fmt::Display) -> PathBuf {
    let mut name = prefix
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(format!("_{n}.wav"));
    prefix.with_file_name(name)
}

/// A 44-byte canonical RIFF header for mono 24-bit PCM.
fn write_riff_header(w: &mut impl Write, sample_rate: u32, data_bytes: u32) -> Result<()> {
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + data_bytes).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?; // PCM
    w.write_all(&1u16.to_le_bytes())?; // mono
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&(sample_rate * 3).to_le_bytes())?;
    w.write_all(&3u16.to_le_bytes())?; // block align
    w.write_all(&24u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_bytes.to_le_bytes())?;
    Ok(())
}

impl AudioWriter {
    pub fn create_pcm(outputs: &OutputFiles, path: &Path) -> Result<Self> {
        let file = outputs.create(path, Role::Decode)?;
        Ok(Self::Pcm(file_writer(file), Vec::new()))
    }

    pub fn create_f32le(outputs: &OutputFiles, path: &Path) -> Result<Self> {
        let file = outputs.create(path, Role::Decode)?;
        Ok(Self::F32le(file_writer(file), Vec::new()))
    }

    /// `labels` are the speakers of the channels, from which the file's channel layout
    /// is named: those of the bed alone where objects follow it, and the file then
    /// states no layout. `None` where they are not known: the layout is then guessed
    /// from the channel count.
    pub fn create_caf(
        outputs: &OutputFiles,
        path: &Path,
        sample_rate: u32,
        channel_count: u32,
        labels: Option<&[ChannelLabel]>,
    ) -> Result<Self> {
        let mut caf_writer = CAFWriter::new(file_writer(outputs.create(path, Role::Decode)?));
        caf_writer.configure_audio_format(sample_rate, channel_count, 24, labels)?;
        caf_writer.write_header()?;
        Ok(AudioWriter::Caf(caf_writer))
    }

    pub fn create_mono(
        outputs: &OutputFiles,
        prefix: &Path,
        sample_rate: u32,
        channel_count: usize,
    ) -> Result<Self> {
        Ok(AudioWriter::Mono(MonoWavSet::create(
            outputs,
            prefix,
            sample_rate,
            channel_count,
        )?))
    }

    /// `labels` name the channels, for the file's channel mask. Pass an empty slice for
    /// a file that states no layout; one also results from labels that do not describe
    /// the channels, or that a mask cannot give in this order.
    pub fn create_w64(
        outputs: &OutputFiles,
        path: &Path,
        sample_rate: u32,
        channel_count: u32,
        labels: &[ChannelLabel],
    ) -> Result<Self> {
        let mut w64_writer = WAVWriter::new(outputs.create(path, Role::Decode)?);
        w64_writer.configure_audio_format(sample_rate, channel_count, 24)?;
        if !labels.is_empty() && labels.len() == channel_count as usize {
            w64_writer.set_channel_mask(channel_mask(labels));
        }
        w64_writer.write_header()?;
        Ok(AudioWriter::W64(w64_writer))
    }

    pub fn write_pcm_samples(&mut self, samples: &[i32], channel_count: usize) -> Result<()> {
        match self {
            AudioWriter::Pcm(pcm_writer, bytes) => {
                let whole = samples.len() / channel_count * channel_count;
                pack_24bit(&samples[..whole], Endianness::LittleEndian, bytes);
                pcm_writer.write_all(bytes)?;
            }
            AudioWriter::F32le(writer, bytes) => {
                // TrueHD downmix peaks can use a 25th signed bit. A float
                // holds every such integer exactly, including above unity.
                const FULL_SCALE: f32 = (1 << 23) as f32;
                bytes.clear();
                bytes.reserve(std::mem::size_of_val(samples));
                for &sample in samples {
                    let value = sample as f32;
                    anyhow::ensure!(
                        value as i64 == i64::from(sample),
                        "sample {sample} cannot be represented exactly as f32"
                    );
                    bytes.extend_from_slice(&(value / FULL_SCALE).to_le_bytes());
                }
                writer.write_all(bytes)?;
            }
            AudioWriter::Caf(caf_writer) => {
                caf_writer.write_pcm_24bit_as_packed(samples)?;
            }
            AudioWriter::W64(w64_writer) => {
                w64_writer.write_pcm_24bit_as_packed(samples)?;
            }
            AudioWriter::Mono(set) => {
                set.write_interleaved(samples, channel_count)?;
            }
        }
        Ok(())
    }

    pub fn close_and_drop(self) -> Result<()> {
        match self {
            AudioWriter::Pcm(mut w, _) | AudioWriter::F32le(mut w, _) => {
                w.flush()?;
                drop(w);
            }
            AudioWriter::W64(mut w) => {
                w.finish()?;
                drop(w);
            }
            AudioWriter::Caf(mut w) => {
                w.finish()?;
                drop(w);
            }
            AudioWriter::Mono(mut set) => {
                set.finish()?;
                drop(set);
            }
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        match self {
            AudioWriter::Caf(caf_writer) => {
                caf_writer.finish()?;
            }
            AudioWriter::Pcm(pcm_writer, _) | AudioWriter::F32le(pcm_writer, _) => {
                pcm_writer.flush()?;
            }
            AudioWriter::W64(w64_writer) => {
                w64_writer.finish()?;
            }
            AudioWriter::Mono(set) => {
                set.finish()?;
            }
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        match self {
            AudioWriter::Mono(set) => {
                set.flush()?;
            }
            AudioWriter::Pcm(pcm_writer, _) | AudioWriter::F32le(pcm_writer, _) => {
                pcm_writer.flush()?;
            }
            AudioWriter::Caf(_) => {
                // CAF writer doesn't need explicit flush for our use case
            }
            AudioWriter::W64(_) => {
                // W64 writer handles flushing internally
            }
        }
        Ok(())
    }
}

/// The samples of audio files an [`AudioWriter`] wrote and has closed, read
/// back in the order they were written.
///
/// What rewriting an output in another channel layout starts from. The files
/// are moved aside under a `.tmp` name on opening, so that the rewrite can
/// take their names. Once read, [`PcmReadBack::remove`] deletes them, or
/// [`PcmReadBack::restore`] puts an interleaved one back.
pub struct PcmReadBack {
    outputs: OutputFiles,
    /// One file for an interleaved container, one per channel for a mono set.
    files: Vec<(PathBuf, BufReader<File>)>,
    channel_count: usize,
    big_endian: bool,
    frames_left: u64,
    /// Scratch, reused across calls.
    bytes: Vec<u8>,
}

impl PcmReadBack {
    /// The `frames` sample frames of `channel_count` channels that were
    /// written to the interleaved file at `path`, a `format` container.
    pub fn interleaved(
        outputs: &OutputFiles,
        path: &Path,
        format: AudioFormat,
        channel_count: usize,
        frames: u64,
    ) -> Result<Self> {
        anyhow::ensure!(
            format != AudioFormat::F32le,
            "layout rewrite requires 24-bit PCM"
        );
        let aside = create_path_with_suffix(path, "tmp");
        outputs.rename(path, &aside)?;
        let mut file = File::open(&aside)?;
        let data_len = frames * channel_count as u64 * 3;
        let file_len = file.metadata()?.len();
        let (data_start, big_endian) = match format {
            AudioFormat::Pcm | AudioFormat::F32le => (0, false),
            AudioFormat::Caf => {
                let info = damf::caf::parse_caf_file(&mut file)?;
                (
                    info.data_chunk_start,
                    matches!(info.endianness, damf::caf::Endianness::BigEndian),
                )
            }
            // Wave64: the data chunk is the last one and nothing follows the
            // samples, so they are the tail of the file.
            AudioFormat::W64 => (file_len.saturating_sub(data_len), false),
        };
        if file_len < data_start + data_len {
            anyhow::bail!(
                "{}: {} bytes of audio expected from byte {}, in a file of {}",
                aside.display(),
                data_len,
                data_start,
                file_len
            );
        }
        file.seek(SeekFrom::Start(data_start))?;
        Ok(Self {
            outputs: outputs.clone(),
            files: vec![(aside, BufReader::new(file))],
            channel_count,
            big_endian,
            frames_left: frames,
            bytes: Vec::new(),
        })
    }

    /// The `frames` samples that were written to each of the `channel_count`
    /// files of the mono set at `prefix`.
    pub fn mono(
        outputs: &OutputFiles,
        prefix: &Path,
        channel_count: usize,
        frames: u64,
    ) -> Result<Self> {
        let mut files = Vec::with_capacity(channel_count);
        for n in 0..channel_count {
            let path = mono_path(prefix, n);
            let aside = create_path_with_suffix(&path, "tmp");
            outputs.rename(&path, &aside)?;
            let mut file = File::open(&aside)?;
            file.seek(SeekFrom::Start(MonoWavSet::HEADER))?;
            files.push((aside, BufReader::new(file)));
        }
        Ok(Self {
            outputs: outputs.clone(),
            files,
            channel_count,
            big_endian: false,
            frames_left: frames,
            bytes: Vec::new(),
        })
    }

    /// Read up to `max_frames` sample frames into `samples`, interleaved, and
    /// return how many there were: 0 once everything has been read.
    pub fn read(&mut self, max_frames: usize, samples: &mut Vec<i32>) -> Result<usize> {
        let frames = self.frames_left.min(max_frames as u64) as usize;
        self.frames_left -= frames as u64;
        samples.clear();
        samples.resize(frames * self.channel_count, 0);
        if self.channel_count == 0 {
            return Ok(frames);
        }
        // An interleaved file holds every channel of a frame side by side; a
        // mono set holds one channel per file, which is a stride of the
        // interleaved frame.
        let channels_per_file = self.channel_count / self.files.len().max(1);
        let big_endian = self.big_endian;
        for (file_index, (_, file)) in self.files.iter_mut().enumerate() {
            self.bytes.resize(frames * channels_per_file * 3, 0);
            file.read_exact(&mut self.bytes)?;
            for (frame, bytes) in self.bytes.chunks_exact(channels_per_file * 3).enumerate() {
                let first = frame * self.channel_count + file_index;
                for (sample, b) in samples[first..first + channels_per_file]
                    .iter_mut()
                    .zip(bytes.chunks_exact(3))
                {
                    let unsigned = if big_endian {
                        i32::from_be_bytes([0, b[0], b[1], b[2]])
                    } else {
                        i32::from_le_bytes([b[0], b[1], b[2], 0])
                    };
                    // Sign-extend the 24 bits.
                    *sample = (unsigned << 8) >> 8;
                }
            }
        }
        Ok(frames)
    }

    /// Give the interleaved file that was moved aside its name back.
    pub fn restore(self, path: &Path) -> Result<()> {
        for (aside, file) in self.files {
            drop(file);
            self.outputs.rename(&aside, path)?;
        }
        Ok(())
    }

    /// Delete the files that were moved aside.
    pub fn remove(self) -> Result<()> {
        for (path, file) in self.files {
            drop(file);
            self.outputs.remove(&path)?;
        }
        Ok(())
    }
}

/// `<stem><suffix>.<extension>` next to `path`: the name of a file of a
/// stream's later segment.
pub(super) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(suffix);
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

/// Convert a decoder's float sample back to the 24-bit integer it came from,
/// rounding as the bridge does (the same function). Used by the DTS, E-AC-3
/// and IAMF handlers; the TrueHD path stays integer end-to-end.
pub use decode_session::pcm::float_to_i24;

/// Convert contiguous blocks before scattering to the writer's slots.
/// A short input leaves the remaining slots untouched.
pub(super) fn write_plane<'a>(mut out: impl Iterator<Item = &'a mut i32>, samples: &[f32]) {
    const BLOCK: usize = 64;
    let mut converted = [0; BLOCK];
    let mut blocks = samples.chunks_exact(BLOCK);
    for block in &mut blocks {
        for (dst, &src) in converted.iter_mut().zip(block) {
            *dst = float_to_i24(src);
        }
        for (&value, slot) in converted.iter().zip(&mut out) {
            *slot = value;
        }
    }
    for (slot, &sample) in out.zip(blocks.remainder()) {
        *slot = float_to_i24(sample);
    }
}

pub fn create_caf_writer_from_existing_file(file: File) -> Result<CAFWriter<BufWriter<File>>> {
    let mut temp_file = file.try_clone()?;
    let file_info = damf::caf::parse_caf_file(&mut temp_file)?;
    temp_file.seek(std::io::SeekFrom::End(0))?;
    Ok(CAFWriter::from_parsed_info(
        BufWriter::new(file),
        file_info,
    )?)
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::output_files::OutputFiles;
    use super::{MonoWavSet, mono_path};
    use std::path::Path;

    /// A CAF layout tag of its own: the channels are described one by one.
    pub(in crate::cli::decode) const DESCRIBED: u32 = 0;

    /// The channel layout a CAF file states, if it states one: its tag, and the
    /// CoreAudio label of each channel it describes.
    pub(in crate::cli::decode) fn caf_layout(path: &Path) -> Option<(u32, Vec<u32>)> {
        let bytes = std::fs::read(path).unwrap();
        let u32_at = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        let mut chunk = 8;
        loop {
            match &bytes[chunk..chunk + 4] {
                b"chan" => break,
                b"data" => return None,
                _ => chunk += 12 + u32_at(chunk + 8) as usize,
            }
        }
        let layout = chunk + 12;
        assert_eq!(u32_at(layout + 4), 0, "no bitmap");
        let count = u32_at(layout + 8) as usize;
        assert_eq!(u32_at(chunk + 8) as usize, 12 + 20 * count);
        let labels = (0..count).map(|i| u32_at(layout + 12 + 20 * i)).collect();
        Some((u32_at(layout), labels))
    }

    #[test]
    fn mono_set_writes_one_riff_wav_per_channel_in_lockstep() {
        let dir = std::env::temp_dir().join(format!("harletty-mono-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let prefix = dir.join("ch");
        let mut set = MonoWavSet::create(&OutputFiles::default(), &prefix, 48_000, 3).unwrap();
        // Two frames of three channels, then one more frame.
        set.write_interleaved(&[1, 2, 3, 4, 5, 6], 3).unwrap();
        set.write_interleaved(&[-1, -2, -3], 3).unwrap();
        assert!(
            set.write_interleaved(&[0, 0], 2).is_err(),
            "channel count is fixed"
        );
        set.finish().unwrap();
        drop(set);

        for (n, expected) in [(0usize, [1i32, 4, -1]), (1, [2, 5, -2]), (2, [3, 6, -3])] {
            let bytes = std::fs::read(mono_path(&prefix, n)).unwrap();
            assert_eq!(
                bytes.len(),
                44 + 9,
                "channel {n}: header + 3 samples of 3 bytes"
            );
            assert_eq!(&bytes[..4], b"RIFF");
            assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 36 + 9);
            assert_eq!(&bytes[8..16], b"WAVEfmt ");
            assert_eq!(
                u16::from_le_bytes(bytes[22..24].try_into().unwrap()),
                1,
                "mono"
            );
            assert_eq!(
                u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
                48_000
            );
            assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 24);
            assert_eq!(&bytes[36..40], b"data");
            assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 9);
            let samples: Vec<i32> = bytes[44..]
                .chunks(3)
                .map(|c| (i32::from_le_bytes([c[0], c[1], c[2], 0]) << 8) >> 8)
                .collect();
            assert_eq!(samples, expected, "channel {n}");
        }
        assert_eq!(
            mono_path(std::path::Path::new("/tmp/out/vo"), 12),
            std::path::PathBuf::from("/tmp/out/vo_12.wav")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
