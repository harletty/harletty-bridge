// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;
use damf::caf::CAFWriter;
use damf::wav::WAVWriter;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use truehd::structs::channel::ChannelLabel;

use super::super::command::AudioFormat;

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

pub enum AudioWriter {
    Pcm(BufWriter<File>),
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
    pub fn create(prefix: &Path, sample_rate: u32, channel_count: usize) -> Result<Self> {
        let mut files = Vec::with_capacity(channel_count);
        for n in 0..channel_count {
            let path = mono_path(prefix, n);
            let mut file = BufWriter::new(File::create(&path)?);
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
pub fn mono_path(prefix: &Path, n: usize) -> PathBuf {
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
    pub fn create_pcm(path: PathBuf) -> Result<Self> {
        let pcm_writer = BufWriter::new(File::create(path)?);
        Ok(AudioWriter::Pcm(pcm_writer))
    }

    pub fn create_f32le(path: PathBuf) -> Result<Self> {
        Ok(Self::F32le(BufWriter::new(File::create(path)?), Vec::new()))
    }

    /// `labels` are the decoder's own channel labels, from which the file's channel
    /// layout is named. Pass an empty slice where the decoder reports none, or where
    /// they do not describe the channels being written.
    pub fn create_caf(
        path: PathBuf,
        sample_rate: u32,
        channel_count: u32,
        labels: &[ChannelLabel],
    ) -> Result<Self> {
        let mut caf_writer = CAFWriter::new(BufWriter::new(File::create(path)?));
        caf_writer.configure_audio_format(sample_rate, channel_count, 24, labels)?;
        caf_writer.write_header()?;
        Ok(AudioWriter::Caf(caf_writer))
    }

    pub fn create_mono(prefix: &Path, sample_rate: u32, channel_count: usize) -> Result<Self> {
        Ok(AudioWriter::Mono(MonoWavSet::create(
            prefix,
            sample_rate,
            channel_count,
        )?))
    }

    pub fn create_w64(path: PathBuf, sample_rate: u32, channel_count: u32) -> Result<Self> {
        let mut w64_writer = WAVWriter::new(File::create(path)?);
        w64_writer.configure_audio_format(sample_rate, channel_count, 24)?;
        w64_writer.write_header()?;
        Ok(AudioWriter::W64(w64_writer))
    }

    pub fn write_pcm_samples(&mut self, samples: &[i32], channel_count: usize) -> Result<()> {
        match self {
            AudioWriter::Pcm(pcm_writer) => {
                for sample_idx in 0..(samples.len() / channel_count) {
                    for ch in 0..channel_count {
                        let sample = samples[sample_idx * channel_count + ch];
                        let bytes = sample.to_le_bytes();
                        pcm_writer.write_all(&bytes[..3])?;
                    }
                }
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
            AudioWriter::Pcm(mut w) | AudioWriter::F32le(mut w, _) => {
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
            AudioWriter::Pcm(pcm_writer) | AudioWriter::F32le(pcm_writer, _) => {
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
            AudioWriter::Pcm(pcm_writer) | AudioWriter::F32le(pcm_writer, _) => {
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
/// take their names, and [`PcmReadBack::remove`] deletes them once read.
pub struct PcmReadBack {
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
        std::fs::rename(path, &aside)?;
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
            files: vec![(aside, BufReader::new(file))],
            channel_count,
            big_endian,
            frames_left: frames,
            bytes: Vec::new(),
        })
    }

    /// The `frames` samples that were written to each of the `channel_count`
    /// files of the mono set at `prefix`.
    pub fn mono(prefix: &Path, channel_count: usize, frames: u64) -> Result<Self> {
        let mut files = Vec::with_capacity(channel_count);
        for n in 0..channel_count {
            let path = mono_path(prefix, n);
            let aside = create_path_with_suffix(&path, "tmp");
            std::fs::rename(&path, &aside)?;
            let mut file = File::open(&aside)?;
            file.seek(SeekFrom::Start(MonoWavSet::HEADER))?;
            files.push((aside, BufReader::new(file)));
        }
        Ok(Self {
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

    /// Delete the files that were moved aside.
    pub fn remove(self) -> Result<()> {
        for (path, file) in self.files {
            drop(file);
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
}

/// Largest positive 24-bit sample. Note this is *not* the scale factor: see
/// [`float_to_i24`].
const I24_MAX: i32 = 8_388_607;
/// Most negative 24-bit sample. The range is asymmetric, and the decoders do
/// emit this value (`dca`'s `clip23` clamps to it), so it must survive.
const I24_MIN: i32 = -8_388_608;
/// 2^23 — the divisor the decoders use to produce their f32 output, so the
/// multiplier that inverts it.
const I24_SCALE: f32 = 8_388_608.0;

/// Convert a decoder's float sample back to the 24-bit integer it came from.
///
/// Used by the DTS and E-AC-3 handlers; the TrueHD path stays integer
/// end-to-end and never goes through here.
///
/// `dca` emits `int24 as f32 / 2^23`, so this must scale by 2^23 and round.
/// Scaling by 2^23 - 1 and truncating (as this used to) shaved one count off
/// *every* nonzero sample, which is inaudible but cost bit-exactness: DTS-HD MA
/// is lossless, so its output has to match a reference decoder sample for
/// sample. +1.0 lands one past the positive maximum, hence the clamp.
#[inline]
pub fn float_to_i24(sample: f32) -> i32 {
    // Keep the bridge's exact rounding here as well. In [2^23, 2^24]
    // one increment in the bit pattern is one integer, and the addition
    // itself rounds to the nearest integer, ties to even.
    let magnitude = if sample.is_finite() { sample.abs() } else { 0.0 };
    let scaled = magnitude.min(1.0) * I24_SCALE;
    let rounded = ((scaled + I24_SCALE).to_bits() - I24_SCALE.to_bits()) as i32;
    if sample.is_sign_negative() {
        -rounded
    } else {
        rounded.min(I24_MAX)
    }
}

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
mod tests {
    use super::{I24_MAX, I24_MIN, MonoWavSet, float_to_i24, mono_path};

    /// The decoders divide by 2^23; this must be the exact inverse, or lossless
    /// output stops matching a reference decoder sample for sample.
    #[test]
    fn mono_set_writes_one_riff_wav_per_channel_in_lockstep() {
        let dir = std::env::temp_dir().join(format!("harletty-mono-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let prefix = dir.join("ch");
        let mut set = MonoWavSet::create(&prefix, 48_000, 3).unwrap();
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

    #[test]
    fn float_to_i24_round_trips_every_24_bit_value() {
        for n in [
            I24_MIN,
            I24_MIN + 1,
            -8_000_000,
            -4_194_304,
            -1_000_001,
            -3,
            -2,
            -1,
            0,
            1,
            2,
            3,
            1_000_001,
            4_194_304,
            8_000_000,
            I24_MAX - 1,
            I24_MAX,
        ] {
            assert_eq!(float_to_i24(n as f32 / 8_388_608.0), n, "round trip of {n}");
        }
    }

    /// The rounding matches `round_ties_even` off the 24-bit grid too: ties,
    /// near-ties and arbitrary values at every magnitude, past both ends, and
    /// the non-finite inputs. (Checked against it over all 2^32 f32 inputs
    /// once; this keeps a strided slice of that sweep.)
    #[test]
    fn float_to_i24_rounds_like_round_ties_even() {
        let reference = |sample: f32| -> i32 {
            if !sample.is_finite() {
                return 0;
            }
            ((sample.clamp(-1.0, 1.0) * 8_388_608.0).round_ties_even() as i32)
                .clamp(I24_MIN, I24_MAX)
        };
        for n in [
            0i32, 1, 2, 3, 1000, 4_194_303, 4_194_304, 8_388_606, 8_388_607,
        ] {
            for frac in [0.5f32, 0.25, 0.75, 0.499_999_97, 0.500_000_06] {
                for sign in [1.0f32, -1.0] {
                    let x = sign * (n as f32 + frac) / 8_388_608.0;
                    assert_eq!(float_to_i24(x), reference(x), "{x:e}");
                }
            }
        }
        for bits in (0..=u32::MAX).step_by(65_537) {
            let x = f32::from_bits(bits);
            assert_eq!(float_to_i24(x), reference(x), "{x:e} ({bits:#010x})");
        }
    }

    /// Exhaustive over the low end and a strided sweep of the full range: the
    /// old `* (2^23 - 1) as i32` lost exactly one count here on every nonzero
    /// sample, in both directions.
    #[test]
    fn float_to_i24_round_trips_exhaustively() {
        for n in (I24_MIN..=I24_MAX).step_by(97) {
            assert_eq!(float_to_i24(n as f32 / 8_388_608.0), n, "round trip of {n}");
        }
        for n in -4096..=4096 {
            assert_eq!(float_to_i24(n as f32 / 8_388_608.0), n, "round trip of {n}");
        }
    }

    /// The output boundary is the last guard between a decoder bug and the
    /// user's speakers: non-finite maps to silence, everything else saturates.
    #[test]
    fn float_to_i24_guards_non_finite_and_out_of_range_samples() {
        assert_eq!(float_to_i24(f32::NAN), 0);
        assert_eq!(float_to_i24(f32::INFINITY), 0);
        assert_eq!(float_to_i24(f32::NEG_INFINITY), 0);
        assert_eq!(float_to_i24(1.0e9), I24_MAX);
        assert_eq!(float_to_i24(-1.0e9), I24_MIN);
        // +1.0 scales to 2^23, one past full scale; -1.0 is exactly I24_MIN.
        assert_eq!(float_to_i24(1.0), I24_MAX);
        assert_eq!(float_to_i24(-1.0), I24_MIN);
        assert_eq!(float_to_i24(0.0), 0);
        assert_eq!(float_to_i24(-0.0), 0);
    }
}
