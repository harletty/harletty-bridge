// SPDX-License-Identifier: Apache-2.0
use super::atmos::{create_damf_header_file, rewrite_damf_header_for_bed_conform};
use super::output::{AudioWriter, create_output_paths};
// wrap_pcm_file_with_caf_header no longer needed since presentation 3 forces CAF
use crate::cli::command::AudioFormat;
use damf::{BedInstance, Configuration, Event, SourceCodec};
use crate::timestamp::time_str;
use anyhow::{Result, anyhow};
use indicatif::ProgressBar;
use log::Level;
use std::fs::File;
use std::io::{BufWriter, Seek, Write};
use std::path::{Path, PathBuf};
use truehd::structs::channel::ChannelLabel;

/// The most samples an access unit holds, at 192 kHz.
const MAX_ACCESS_UNIT_SAMPLES: usize = 160;

/// Log a failure, or return it where the caller asked for that severity to be fatal.
///
/// This was `truehd::log_or_err!` until that macro became parser-internal in all but
/// name: it now expands to `DiagnosticSink` calls and needs a `&mut` to the sink, which
/// is machinery a file writer has no business carrying. The behaviour below is the one
/// the writer has always relied on.
macro_rules! log_or_err {
    ($state:expr, $level:expr, $err:expr $(,)?) => {{
        if $level <= $state.fail_level {
            return Err($err);
        }

        match $level {
            Level::Error => log::error!("{}", $err),
            Level::Warn => log::warn!("{}", $err),
            Level::Info => log::info!("{}", $err),
            Level::Debug => log::debug!("{}", $err),
            Level::Trace => log::trace!("{}", $err),
        }
    }};
}

struct AudioFormatHandler;

struct BedConformConversionParams<'a> {
    writer: AudioWriter,
    current_path: &'a Path,
    new_path: &'a Path,
    channel_count: u32,
    conformed_channel_count: usize,
    sample_rate: f64,
    state: &'a WriterState,
}

impl AudioFormatHandler {
    /// Handle CAF format rename for Atmos (presentation 3 always uses CAF)
    fn handle_format_specific_rename(
        writer: AudioWriter,
        current_path: &Path,
        new_path: &Path,
        _sample_rate: u32,
        _channel_count: u32,
        state: &WriterState,
    ) -> Result<AudioWriter> {
        // Since presentation 3 forces CAF format, we only expect CAF writers here
        match writer {
            AudioWriter::Caf(mut caf_writer) => {
                caf_writer.finish()?;
                drop(caf_writer);
                Self::rename_and_recreate_caf_writer(current_path, new_path, state)
            }
            _ => anyhow::bail!("Atmos audio requires a CAF writer"),
        }
    }

    fn rename_and_recreate_caf_writer(
        current_path: &Path,
        new_path: &Path,
        state: &WriterState,
    ) -> Result<AudioWriter> {
        if let Err(e) = std::fs::rename(current_path, new_path) {
            log_or_err!(
                state,
                Level::Error,
                anyhow!("Failed to rename audio file: {e}")
            );
        }

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(new_path)?;

        let caf_writer = {
            let mut temp_file = file.try_clone()?;
            let file_info = damf::caf::parse_caf_file(&mut temp_file)?;
            temp_file.seek(std::io::SeekFrom::End(0))?;
            damf::caf::CAFWriter::from_parsed_info(BufWriter::new(file), file_info)?
        };
        Ok(AudioWriter::Caf(caf_writer))
    }

    fn handle_bed_conform_conversion(
        params: BedConformConversionParams,
        convert_file_fn: impl Fn(&Path, &Path, usize, usize, f64, &WriterState) -> Result<()>,
    ) -> Result<AudioWriter> {
        // Close current CAF writer (only CAF expected for presentation 3)
        match params.writer {
            AudioWriter::Caf(mut w) => {
                w.finish()?;
                drop(w);
            }
            _ => anyhow::bail!("bed conformance requires a CAF writer"),
        }

        // Create temporary file for conversion
        let temp_path = {
            let mut temp = params.current_path.to_path_buf();
            temp.set_extension("tmp");
            temp
        };

        // Rename current to temp
        if let Err(e) = std::fs::rename(params.current_path, &temp_path) {
            return Err(anyhow::anyhow!("Failed to rename to temp file: {e}"));
        }

        // Convert the audio data with bed conformance
        convert_file_fn(
            &temp_path,
            params.new_path,
            params.channel_count as usize,
            params.conformed_channel_count,
            params.sample_rate,
            params.state,
        )?;

        // Clean up temp file
        if let Err(e) = std::fs::remove_file(&temp_path) {
            log::warn!("Failed to remove temp file: {e}");
        }

        // Create new CAF writer
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(params.new_path)?;

        let caf_writer = {
            let mut temp_file = file.try_clone()?;
            let file_info = damf::caf::parse_caf_file(&mut temp_file)?;
            temp_file.seek(std::io::SeekFrom::End(0))?;
            damf::caf::CAFWriter::from_parsed_info(BufWriter::new(file), file_info)?
        };
        Ok(AudioWriter::Caf(caf_writer))
    }
}

struct AudioDataConverter;

impl AudioDataConverter {
    fn convert_caf_bytes_to_samples(buffer: &[u8], endianness: damf::caf::Endianness) -> Vec<i32> {
        const BYTES_PER_SAMPLE: usize = 3;
        let total_samples = buffer.len() / BYTES_PER_SAMPLE;
        let mut samples = Vec::with_capacity(total_samples);

        for chunk in buffer.chunks_exact(BYTES_PER_SAMPLE) {
            let sample = match endianness {
                damf::caf::Endianness::BigEndian => {
                    i32::from_be_bytes([0, chunk[0], chunk[1], chunk[2]]) >> 8
                }
                damf::caf::Endianness::LittleEndian => {
                    i32::from_le_bytes([chunk[0], chunk[1], chunk[2], 0]) >> 8
                }
            };
            samples.push(sample);
        }
        samples
    }
}

struct BedChannelMapper;

struct ChannelCountCalculator;

impl ChannelCountCalculator {
    const TARGET_BED_CHANNELS: usize = 10; // 7.1.2 layout

    /// Calculate the effective channel count for bed conformance
    /// Returns (num_bed_channels, num_object_channels, conformed_channel_count)
    fn calculate_bed_conform_counts(
        original_channel_count: usize,
        bed_indices: &[usize],
    ) -> (usize, usize, usize) {
        let num_bed_channels = bed_indices.len();
        let num_object_channels = original_channel_count.saturating_sub(num_bed_channels);
        let conformed_channel_count = Self::TARGET_BED_CHANNELS + num_object_channels;
        (
            num_bed_channels,
            num_object_channels,
            conformed_channel_count,
        )
    }

    /// Calculate conformed channel count only (shorthand for common case)
    fn calculate_conformed_channel_count(
        original_channel_count: usize,
        bed_indices: &[usize],
    ) -> usize {
        let (_, _, conformed_count) =
            Self::calculate_bed_conform_counts(original_channel_count, bed_indices);
        conformed_count
    }
}

impl BedChannelMapper {
    fn apply_bed_conformance(
        original_samples: Vec<i32>,
        original_channel_count: usize,
        bed_indices: &[usize],
    ) -> Vec<i32> {
        let (num_bed_channels, num_object_channels, conformed_channel_count) =
            ChannelCountCalculator::calculate_bed_conform_counts(
                original_channel_count,
                bed_indices,
            );
        let samples_per_frame = original_samples.len() / original_channel_count;

        let mut conformed_samples = Vec::with_capacity(samples_per_frame * conformed_channel_count);

        for sample_idx in 0..samples_per_frame {
            // Handle bed channels (0-9)
            for target_bed_ch in 0..ChannelCountCalculator::TARGET_BED_CHANNELS {
                if let Some(source_ch_pos) =
                    bed_indices.iter().position(|&idx| idx == target_bed_ch)
                {
                    let sample =
                        original_samples[sample_idx * original_channel_count + source_ch_pos];
                    conformed_samples.push(sample);
                } else {
                    conformed_samples.push(0i32);
                }
            }

            // Handle object channels
            for obj_ch in 0..num_object_channels {
                let source_ch = num_bed_channels + obj_ch;
                let sample = original_samples[sample_idx * original_channel_count + source_ch];
                conformed_samples.push(sample);
            }
        }

        conformed_samples
    }

    fn apply_bed_conformance_to_frame(
        decoded: &truehd::process::decode::DecodedAccessUnit,
        channel_count: usize,
        bed_indices: &[usize],
    ) -> Vec<i32> {
        let (num_bed_channels, num_object_channels, conformed_channel_count) =
            ChannelCountCalculator::calculate_bed_conform_counts(channel_count, bed_indices);

        let mut samples = Vec::with_capacity(decoded.sample_length * conformed_channel_count);

        for sample_idx in 0..decoded.sample_length {
            // Handle bed channels (0-9)
            for target_bed_ch in 0..ChannelCountCalculator::TARGET_BED_CHANNELS {
                if let Some(source_ch_pos) =
                    bed_indices.iter().position(|&idx| idx == target_bed_ch)
                {
                    let sample = decoded.pcm_data[sample_idx][source_ch_pos];
                    samples.push(sample);
                } else {
                    samples.push(0i32);
                }
            }

            // Handle object channels
            for obj_ch in 0..num_object_channels {
                let source_ch = num_bed_channels + obj_ch;
                let sample = decoded.pcm_data[sample_idx][source_ch];
                samples.push(sample);
            }
        }

        samples
    }
}

pub struct WriterState {
    pub fail_level: Level,
}

pub struct DecodeHandler {
    pub audio_writer: Option<AudioWriter>,
    interleaved: Vec<i32>,
    pub current_audio_path: Option<PathBuf>,
    pub current_segment_base_path: Option<PathBuf>,
    pub damf_metadata_file_writer: Option<BufWriter<File>>,
    pub has_atmos: bool,
    pub prev_events: Vec<Event>,
    pub decoded_frames: u64,
    pub decoded_samples: u64,
    /// Samples the last access unit written added to `decoded_samples`: where an
    /// access unit that restates its output time starts.
    pub last_sample_length: u64,
    /// The samples last written, to fill a gap and smooth the join after an
    /// overlap from. Not kept without audio output.
    pub concealer: conceal::Concealer,
    pub final_sample_rate: u32,
    pub bed_indices: Option<Vec<usize>>,
    pub au_index: u64,
    pub segment_index: u32,
    pub is_segmented: bool,         // Track if we're in segmented mode
    pub segment_start_samples: u64, // Sample position when current segment started
    pub source_codec: SourceCodec,
    /// Write one mono WAV per channel, `<prefix>_<n>.wav`, instead of the
    /// interleaved audio file. The files are named by channel index, so the
    /// Atmos rename of the interleaved file has nothing to rename; a new
    /// segment gets its own set, `<prefix>_<au>_<n>.wav`.
    pub mono_prefix: Option<PathBuf>,
}

impl Default for DecodeHandler {
    fn default() -> Self {
        Self {
            audio_writer: None,
            interleaved: Vec::new(),
            current_audio_path: None,
            current_segment_base_path: None,
            damf_metadata_file_writer: None,
            has_atmos: false,
            prev_events: Vec::new(),
            decoded_frames: 0,
            decoded_samples: 0,
            last_sample_length: 0,
            concealer: conceal::Concealer::default(),
            final_sample_rate: 48000,
            bed_indices: None,
            au_index: 0,
            segment_index: 0,
            is_segmented: false,
            mono_prefix: None,
            segment_start_samples: 0,
            source_codec: SourceCodec::TrueHD,
        }
    }
}

pub struct FrameHandlerContext<'a> {
    pub base_path: &'a Option<PathBuf>,
    pub format: AudioFormat,
    pub no_audio: bool,
    pub pb: &'a Option<ProgressBar>,
    pub state: &'a WriterState,
    pub start_time: std::time::Instant,
    pub bed_conform: bool,
    pub warp_mode: Option<crate::cli::command::WarpMode>,
}

impl FrameHandlerContext<'_> {
    fn sample_range(&self) -> conceal::SampleRange {
        if self.format == AudioFormat::F32le {
            conceal::SampleRange::Float32
        } else {
            conceal::SampleRange::Pcm24
        }
    }
}

impl DecodeHandler {
    pub fn handle_decoded_frame(
        &mut self,
        decoded: &truehd::process::decode::DecodedAccessUnit,
        ctx: &FrameHandlerContext,
    ) -> Result<()> {
        let sample_rate = decoded.sampling_frequency;
        let channel_count = decoded.channel_count;

        // At a seamless branch whose outgoing stream runs one access unit past the
        // splice, the next stream's first access unit restates the output time of
        // the one just written: its samples are a second rendering of that time.
        // Blu-ray titles that branch between clips do this at many splices, and
        // the separate encodes rarely match bit for bit. Writing them would play
        // the time twice and put everything after it one access unit late against
        // the stream's own timeline, at every such splice. The samples are
        // dropped; the metadata, the new stream restating its objects, belongs to
        // that time and is dated where the previous access unit starts.
        if decoded.is_duplicate {
            if !ctx.no_audio {
                let rows = &decoded.pcm_data[..decoded.sample_length.min(decoded.pcm_data.len())];
                self.concealer.note_overlap(rows, decoded.channel_count);
            }
            let after = self.decoded_samples;
            self.decoded_samples = after.saturating_sub(self.last_sample_length);
            let metadata = self.handle_atmos_metadata(
                decoded,
                ctx.base_path,
                ctx.format,
                ctx.state,
                ctx.bed_conform,
                ctx.warp_mode,
            );
            self.decoded_samples = after;
            return metadata;
        }

        // A remux that dropped an access unit where nothing overlapped leaves the
        // next one dated past the end of the last one written. That time is
        // written, interpolated from both sides, in this access unit's layout,
        // so that what follows, samples and metadata, stays on the stream's
        // timeline.
        if decoded.gap_before > 0 {
            self.write_gap(decoded, ctx)?;
        }

        // After an overlap this access unit follows on from the rendering that
        // was dropped: its start is evened out to where the kept one ended.
        let smoothed;
        let decoded = if self.concealer.has_overlap() && !ctx.no_audio {
            let mut copy = decoded.clone();
            let length = copy.sample_length.min(copy.pcm_data.len());
            self.concealer.smooth_in_range(
                &mut copy.pcm_data[..length],
                copy.channel_count,
                ctx.sample_range(),
            );
            smoothed = copy;
            &smoothed
        } else {
            decoded
        };

        self.decoded_frames += 1u64;
        self.final_sample_rate = sample_rate;
        self.au_index += 1;

        self.handle_atmos_metadata(
            decoded,
            ctx.base_path,
            ctx.format,
            ctx.state,
            ctx.bed_conform,
            ctx.warp_mode,
        )?;

        self.decoded_samples += decoded.sample_length as u64;
        self.last_sample_length = decoded.sample_length as u64;

        let effective_channel_count = if ctx.bed_conform && self.has_atmos {
            let empty_vec = Vec::new();
            let bed_indices = self.bed_indices.as_ref().unwrap_or(&empty_vec);
            ChannelCountCalculator::calculate_conformed_channel_count(channel_count, bed_indices)
        } else {
            channel_count
        };

        // Bed conformance rewrites the channels into a layout of its own, so the
        // decoder's labels no longer describe the file being written.
        let channel_labels: &[ChannelLabel] = if effective_channel_count == channel_count {
            &decoded.channel_labels
        } else {
            &[]
        };

        self.create_audio_writer_if_needed(
            ctx.base_path,
            ctx.format,
            ctx.no_audio,
            sample_rate,
            effective_channel_count,
            channel_labels,
        )?;

        if !ctx.no_audio {
            if ctx.bed_conform && self.has_atmos {
                self.write_audio_samples_bed_conform(decoded, channel_count)?;
            } else {
                self.write_audio_samples(decoded, channel_count)?;
            }
            let length = decoded.sample_length.min(decoded.pcm_data.len());
            self.concealer
                .push(&decoded.pcm_data[..length], channel_count);
        }

        self.update_progress_display(sample_rate, ctx.start_time, ctx.pb)?;

        Ok(())
    }

    /// `decoded.gap_before` samples in the layout of `decoded`, interpolated
    /// between the samples last written and those of `decoded` (silence without
    /// audio output, where only the time counts), as access units of at most as
    /// many samples as one can hold.
    fn write_gap(
        &mut self,
        decoded: &truehd::process::decode::DecodedAccessUnit,
        ctx: &FrameHandlerContext,
    ) -> Result<()> {
        let mut rows = vec![[0; 16]; decoded.gap_before];
        if !ctx.no_audio {
            let next = &decoded.pcm_data[..decoded.sample_length.min(decoded.pcm_data.len())];
            self.concealer
                .fill_in_range(&mut rows, next, decoded.channel_count, ctx.sample_range());
        }
        let mut filler = truehd::process::decode::DecodedAccessUnit {
            sampling_frequency: decoded.sampling_frequency,
            channel_count: decoded.channel_count,
            channel_labels: decoded.channel_labels.clone(),
            ..Default::default()
        };
        for chunk in rows.chunks(MAX_ACCESS_UNIT_SAMPLES) {
            filler.sample_length = chunk.len();
            filler.pcm_data.clear();
            filler.pcm_data.extend_from_slice(chunk);
            self.handle_decoded_frame(&filler, ctx)?;
        }
        Ok(())
    }

    fn handle_atmos_metadata(
        &mut self,
        decoded: &truehd::process::decode::DecodedAccessUnit,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        state: &WriterState,
        bed_conform: bool,
        warp_mode: Option<crate::cli::command::WarpMode>,
    ) -> Result<()> {
        anyhow::ensure!(
            format != AudioFormat::F32le || decoded.oamd.is_empty(),
            "cannot write object audio as f32le"
        );
        for oamd in &decoded.oamd {
            let was_atmos = self.has_atmos;
            self.has_atmos = true;

            // Create DAMF header file when we first detect Atmos
            if !was_atmos {
                if let Some(base_path) = base_path {
                    // Use segmented base path if we're in segmented mode
                    let effective_base_path = if self.is_segmented {
                        if let Some(ref segmented_base_path) = self.current_segment_base_path {
                            segmented_base_path.clone()
                        } else if let Some(ref current_path) = self.current_audio_path {
                            // Derive base path from current audio path by removing the audio extension
                            let mut segmented_base = current_path.clone();
                            // Remove .atmos.audio or other extensions to get base path
                            if current_path.extension() == Some(std::ffi::OsStr::new("audio")) {
                                segmented_base.set_extension(""); // Remove .audio
                                if segmented_base.extension() == Some(std::ffi::OsStr::new("atmos"))
                                {
                                    segmented_base.set_extension(""); // Remove .atmos
                                }
                            } else {
                                segmented_base.set_extension(""); // Remove whatever extension
                            }
                            segmented_base
                        } else {
                            base_path.to_path_buf()
                        }
                    } else {
                        base_path.to_path_buf()
                    };

                    if bed_conform {
                        // Store bed indices first for conformance
                        self.bed_indices = BedInstance::with_oamd_payload(oamd)
                            .first()
                            .map(|bed| bed.to_index_vec());

                        // Create bed-conformed DAMF header
                        if self.bed_indices.is_some() {
                            if let Err(e) = rewrite_damf_header_for_bed_conform(
                                &effective_base_path,
                                oamd,
                                warp_mode,
                                self.source_codec,
                            ) {
                                log_or_err!(state, Level::Error, e);
                            }
                        } else {
                            // Fallback to regular header if no bed indices
                            if let Err(e) = create_damf_header_file(
                                &effective_base_path,
                                oamd,
                                warp_mode,
                                self.source_codec,
                            ) {
                                log_or_err!(state, Level::Error, e);
                            }
                        }
                    } else {
                        // Create regular DAMF header
                        if let Err(e) = create_damf_header_file(
                            &effective_base_path,
                            oamd,
                            warp_mode,
                            self.source_codec,
                        ) {
                            log_or_err!(state, Level::Error, e);
                        }
                    }
                }
            }

            // Handle file renaming for first Atmos detection (but not if we're in segmented mode).
            // Mono files are named by channel index, whatever the content: nothing to rename.
            if !was_atmos && self.audio_writer.is_some() && !self.is_segmented && self.mono_prefix.is_none() {
                if bed_conform {
                    self.handle_atmos_file_rename_with_bed_conform(
                        base_path,
                        format,
                        decoded.sampling_frequency,
                        decoded.channel_count as u32,
                        state,
                    )?;
                } else {
                    self.handle_atmos_file_rename(
                        base_path,
                        format,
                        decoded.sampling_frequency,
                        decoded.channel_count as u32,
                        state,
                    )?;
                }
            }

            self.handle_metadata_writing(
                oamd,
                decoded.sampling_frequency,
                self.decoded_samples,
                base_path,
                format,
            )?;
        }
        Ok(())
    }

    fn handle_atmos_file_rename(
        &mut self,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        sample_rate: u32,
        channel_count: u32,
        state: &WriterState,
    ) -> Result<()> {
        if let (Some(base_path), Some(current_path)) = (base_path, &self.current_audio_path) {
            let (new_audio_path, _) = create_output_paths(base_path, format, true);
            if current_path != &new_audio_path {
                log::info!(
                    "Atmos detected - renaming audio file to: {}",
                    new_audio_path.display()
                );

                if let Some(writer) = self.audio_writer.take() {
                    let new_writer = AudioFormatHandler::handle_format_specific_rename(
                        writer,
                        current_path,
                        &new_audio_path,
                        sample_rate,
                        channel_count,
                        state,
                    )?;
                    self.audio_writer = Some(new_writer);
                    self.current_audio_path = Some(new_audio_path);
                }
            }
        }
        Ok(())
    }

    fn handle_atmos_file_rename_with_bed_conform(
        &mut self,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        sample_rate: u32,
        channel_count: u32,
        state: &WriterState,
    ) -> Result<()> {
        if let (Some(base_path), Some(current_path)) = (base_path, &self.current_audio_path) {
            let (new_audio_path, _) = create_output_paths(base_path, format, true);
            if current_path != &new_audio_path {
                log::info!(
                    "Atmos detected with bed conformance - converting audio file to: {}",
                    new_audio_path.display()
                );

                let empty_vec = Vec::new();
                let bed_indices = self.bed_indices.as_ref().unwrap_or(&empty_vec);
                let conformed_channel_count =
                    ChannelCountCalculator::calculate_conformed_channel_count(
                        channel_count as usize,
                        bed_indices,
                    );

                if let Some(writer) = self.audio_writer.take() {
                    let params = BedConformConversionParams {
                        writer,
                        current_path,
                        new_path: &new_audio_path,
                        channel_count,
                        conformed_channel_count,
                        sample_rate: sample_rate as f64,
                        state,
                    };
                    let new_writer = AudioFormatHandler::handle_bed_conform_conversion(
                        params,
                        |temp_path, new_path, orig_ch, conf_ch, sr, st| {
                            self.convert_audio_file_to_bed_conform(
                                temp_path, new_path, orig_ch, conf_ch, sr, st,
                            )
                        },
                    )?;
                    self.audio_writer = Some(new_writer);
                    self.current_audio_path = Some(new_audio_path);
                }
            }
        }
        Ok(())
    }

    fn convert_audio_file_to_bed_conform(
        &self,
        temp_path: &Path,
        new_path: &Path,
        original_channel_count: usize,
        conformed_channel_count: usize,
        sample_rate: f64,
        _state: &WriterState,
    ) -> Result<()> {
        log::info!(
            "Converting audio from {original_channel_count} to {conformed_channel_count} channels"
        );

        // For presentation 3, files are always CAF since format is forced by effective_format
        self.convert_caf_file_to_bed_conform(
            temp_path,
            new_path,
            original_channel_count,
            conformed_channel_count,
            sample_rate,
        )
    }

    fn convert_caf_file_to_bed_conform(
        &self,
        temp_path: &Path,
        new_path: &Path,
        original_channel_count: usize,
        conformed_channel_count: usize,
        sample_rate: f64,
    ) -> Result<()> {
        use std::io::{Read, Seek, SeekFrom};

        let mut temp_file = File::open(temp_path)?;
        let file_info = damf::caf::parse_caf_file(&mut temp_file)?;

        temp_file.seek(SeekFrom::Start(file_info.data_chunk_start))?;
        let mut audio_data = Vec::new();
        temp_file.read_to_end(&mut audio_data)?;

        let original_samples =
            AudioDataConverter::convert_caf_bytes_to_samples(&audio_data, file_info.endianness);

        let conformed_samples = self.convert_samples_to_bed_conform(
            original_samples,
            original_channel_count,
            conformed_channel_count,
        );

        // The samples have just been re-laid-out into the conformed bed, so the
        // decoder's labels describe an order this file is no longer in.
        let mut caf_writer = AudioWriter::create_caf(
            new_path.to_path_buf(),
            sample_rate as u32,
            conformed_channel_count as u32,
            &[],
        )?;
        caf_writer.write_pcm_samples(&conformed_samples, conformed_channel_count)?;
        caf_writer.finish()?;

        Ok(())
    }

    fn convert_samples_to_bed_conform(
        &self,
        original_samples: Vec<i32>,
        original_channel_count: usize,
        _conformed_channel_count: usize,
    ) -> Vec<i32> {
        let empty_vec = Vec::new();
        let bed_indices = self.bed_indices.as_ref().unwrap_or(&empty_vec);
        BedChannelMapper::apply_bed_conformance(
            original_samples,
            original_channel_count,
            bed_indices,
        )
    }

    fn handle_metadata_writing(
        &mut self,
        oamd: &truehd::structs::oamd::ObjectAudioMetadataPayload,
        sample_rate: u32,
        sample_pos: u64,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
    ) -> Result<()> {
        // Calculate the relative sample position within the current segment
        let segment_relative_sample_pos = if self.is_segmented {
            let relative_pos = sample_pos.saturating_sub(self.segment_start_samples);
            log::trace!(
                "Adjusting OAMD sample position: absolute={}, segment_start={}, relative={}",
                sample_pos,
                self.segment_start_samples,
                relative_pos
            );
            relative_pos
        } else {
            sample_pos
        };

        let mut conf =
            Configuration::with_oamd_payload(oamd, sample_rate, segment_relative_sample_pos)?;

        let (mut events_diff, remove_header) = if !self.prev_events.is_empty() {
            (
                Event::compare_event_vectors(&self.prev_events, &conf.events),
                true,
            )
        } else {
            (conf.events.clone(), false)
        };

        // The next payload is diffed against what was written. An object whose
        // restatement was dropped keeps its last written state: the restatement
        // zeroed its ramp without the file saying so, and a zero-ramp move
        // diffed against it would come out without a ramp.
        self.prev_events = if conf.restates_current_state && remove_header {
            Event::drop_re_asserted_ramps(&mut events_diff);
            Event::baseline_after(&self.prev_events, &conf.events, &events_diff)
        } else {
            conf.events.clone()
        };
        conf.events = events_diff;
        let oamd_str = conf.serialize_events(remove_header);

        if let Some(base_path) = base_path {
            if self.damf_metadata_file_writer.is_none() {
                let (_, metadata_path) = create_output_paths(base_path, format, self.has_atmos);
                if !metadata_path.as_os_str().is_empty() {
                    log::info!("Creating metadata file: {}", metadata_path.display());
                    self.damf_metadata_file_writer =
                        Some(BufWriter::new(File::create(metadata_path)?));
                }
            }
            if let Some(ref mut writer) = self.damf_metadata_file_writer {
                write!(writer, "{oamd_str}")?;
                writer.flush()?;
            }
        }
        Ok(())
    }

    fn create_audio_writer_if_needed(
        &mut self,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        no_audio: bool,
        sample_rate: u32,
        channel_count: usize,
        channel_labels: &[ChannelLabel],
    ) -> Result<()> {
        if no_audio {
            return Ok(());
        }
        if let Some(base_path) = base_path {
            if self.audio_writer.is_none() {
                // For Atmos content, always use CAF format
                let effective_format = if self.has_atmos {
                    if format != AudioFormat::Caf {
                        log::info!(
                            "Atmos audio detected - forcing CAF format instead of {format:?}"
                        );
                    }
                    AudioFormat::Caf
                } else {
                    format
                };

                let (audio_path, _) =
                    create_output_paths(base_path, effective_format, self.has_atmos);
                self.current_audio_path = Some(audio_path.clone());

                if let Some(prefix) = &self.mono_prefix {
                    log::info!(
                        "Creating {channel_count} mono audio files: {}",
                        super::output::mono_path(prefix, 0).display()
                    );
                    self.audio_writer =
                        Some(AudioWriter::create_mono(prefix, sample_rate, channel_count)?);
                    return Ok(());
                }
                log::info!("Creating audio file: {}", audio_path.display());

                match effective_format {
                    AudioFormat::Caf => {
                        self.audio_writer = Some(AudioWriter::create_caf(
                            audio_path,
                            sample_rate,
                            channel_count as u32,
                            channel_labels,
                        )?);
                    }
                    AudioFormat::F32le => {
                        self.audio_writer = Some(AudioWriter::create_f32le(audio_path)?);
                    }
                    AudioFormat::Pcm => {
                        self.audio_writer = Some(AudioWriter::create_pcm(audio_path)?);
                    }
                    AudioFormat::W64 => {
                        self.audio_writer = Some(AudioWriter::create_w64(
                            audio_path,
                            sample_rate,
                            channel_count as u32,
                        )?);
                    }
                }
            }
        }
        Ok(())
    }

    fn write_audio_samples(
        &mut self,
        decoded: &truehd::process::decode::DecodedAccessUnit,
        channel_count: usize,
    ) -> Result<()> {
        if let Some(ref mut writer) = self.audio_writer {
            self.interleaved.clear();
            let rows = decoded
                .pcm_data
                .get(..decoded.sample_length)
                .ok_or_else(|| anyhow!("invalid PCM length"))?;
            for row in rows {
                self.interleaved.extend_from_slice(
                    row.get(..channel_count)
                        .ok_or_else(|| anyhow!("invalid PCM channel count"))?,
                );
            }
            writer.write_pcm_samples(&self.interleaved, channel_count)?;
        }
        Ok(())
    }

    fn write_audio_samples_bed_conform(
        &mut self,
        decoded: &truehd::process::decode::DecodedAccessUnit,
        channel_count: usize,
    ) -> Result<()> {
        if let Some(ref mut writer) = self.audio_writer {
            let empty_vec = Vec::new();
            let bed_indices = self.bed_indices.as_ref().unwrap_or(&empty_vec);
            let conformed_channel_count = ChannelCountCalculator::calculate_conformed_channel_count(
                channel_count,
                bed_indices,
            );

            let samples = BedChannelMapper::apply_bed_conformance_to_frame(
                decoded,
                channel_count,
                bed_indices,
            );

            writer.write_pcm_samples(&samples, conformed_channel_count)?;
        }
        Ok(())
    }

    fn update_progress_display(
        &self,
        sample_rate: u32,
        start_time: std::time::Instant,
        pb: &Option<ProgressBar>,
    ) -> Result<()> {
        if self.decoded_frames.is_multiple_of(30) {
            let elapsed = start_time.elapsed();
            let audio_duration_secs = self.decoded_samples as f64 / sample_rate as f64;
            let realtime_multiplier = audio_duration_secs / elapsed.as_secs_f64();
            let time_str = time_str(audio_duration_secs);

            if let Some(pb) = pb {
                pb.set_message(format!(
                    "speed: {realtime_multiplier:.1}x | timestamp: {time_str}"
                ));
            }
        }
        Ok(())
    }

    pub fn finalize(&mut self) -> Result<()> {
        if let Some(ref mut writer) = self.audio_writer {
            writer.finish()?;
        }

        if let Some(ref mut writer) = self.damf_metadata_file_writer {
            writer.flush()?;
        }

        Ok(())
    }

    pub fn handle_stream_restart(
        &mut self,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        no_audio: bool,
        sample_rate: u32,
        channel_count: usize,
        bed_conform: bool,
        channel_labels: &[ChannelLabel],
    ) -> Result<()> {
        if let Some(base_path) = base_path {
            log::info!(
                "Stream restart detected at AU {}, creating new segment {}",
                self.au_index,
                self.segment_index + 1
            );

            // Close current audio writer
            if let Some(writer) = self.audio_writer.take() {
                writer.close_and_drop()?;
            }

            // Close metadata writer if exists
            if let Some(mut writer) = self.damf_metadata_file_writer.take() {
                writer.flush()?;
            }

            // Create new file paths with segment index
            self.segment_index += 1;
            let segment_suffix = format!("_{}", self.au_index);
            let segmented_base_path = self.add_segment_suffix(base_path, &segment_suffix);
            self.current_segment_base_path = Some(segmented_base_path.clone());
            let (new_audio_path, new_metadata_path) =
                create_output_paths(&segmented_base_path, format, self.has_atmos);

            if !no_audio {
                log::info!("Creating output file: {}", new_audio_path.display());
            }

            // Calculate effective channel count for bed conformance
            let effective_channel_count = if bed_conform && self.has_atmos {
                let empty_vec = Vec::new();
                let bed_indices = self.bed_indices.as_ref().unwrap_or(&empty_vec);
                ChannelCountCalculator::calculate_conformed_channel_count(
                    channel_count,
                    bed_indices,
                )
            } else {
                channel_count
            };

            // Bed conformance rewrites the channels into a layout of its own, so the
            // decoder's labels no longer describe the file being written.
            let channel_labels: &[ChannelLabel] = if effective_channel_count == channel_count {
                channel_labels
            } else {
                &[]
            };

            if !no_audio {
                // Create new audio writer based on format
                let audio_writer = match (&self.mono_prefix, format) {
                    (Some(prefix), _) => AudioWriter::create_mono(
                        &self.add_segment_suffix(prefix, &segment_suffix),
                        sample_rate,
                        effective_channel_count,
                    )?,
                    (None, format) => match format {
                    AudioFormat::F32le => AudioWriter::create_f32le(new_audio_path.clone())?,
                    AudioFormat::Pcm => AudioWriter::create_pcm(new_audio_path.clone())?,
                    AudioFormat::Caf => AudioWriter::create_caf(
                        new_audio_path.clone(),
                        sample_rate,
                        effective_channel_count as u32,
                        channel_labels,
                    )?,
                    AudioFormat::W64 => AudioWriter::create_w64(
                        new_audio_path.clone(),
                        sample_rate,
                        effective_channel_count as u32,
                    )?,
                    },
                };
                self.audio_writer = Some(audio_writer);
                self.current_audio_path = Some(new_audio_path);
            } else {
                self.audio_writer = None;
                self.current_audio_path = None;
            }

            // Create new metadata writer if needed - DAMF header will be written when next OAMD arrives
            if self.has_atmos && !new_metadata_path.as_os_str().is_empty() {
                // Create the .atmos.metadata file for future OAMD data
                let metadata_file = File::create(&new_metadata_path)?;
                self.damf_metadata_file_writer = Some(BufWriter::new(metadata_file));

                log::info!("Creating metadata file: {}", new_metadata_path.display());
            }

            self.prev_events = Vec::new(); // Clear previous events for new segment

            // Reset Atmos detection state - treat this segment like a fresh decode start
            // The next OAMD data will trigger DAMF header creation for the new segment
            self.reset_atmos_state_for_segment();
        }
        Ok(())
    }

    fn add_segment_suffix(&self, base_path: &Path, suffix: &str) -> PathBuf {
        let stem = base_path.file_stem().unwrap().to_str().unwrap();
        let extension = base_path
            .extension()
            .map(|e| e.to_str().unwrap())
            .unwrap_or("");

        let new_name = if extension.is_empty() {
            format!("{stem}{suffix}")
        } else {
            format!("{stem}{suffix}.{extension}")
        };

        base_path.with_file_name(new_name)
    }

    fn reset_atmos_state_for_segment(&mut self) {
        // Reset state so the next OAMD data is treated as "first-time Atmos detection"
        // This ensures DAMF header gets created for the new segment when OAMD arrives

        if self.has_atmos {
            // Temporarily reset has_atmos so next OAMD triggers DAMF header creation
            self.has_atmos = false;
            self.bed_indices = None; // Will be recalculated from new OAMD

            log::debug!(
                "Reset Atmos detection state for new segment - next OAMD will trigger DAMF header creation"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use truehd::process::decode::DecodedAccessUnit;
    use truehd::structs::oamd::ObjectAudioMetadataPayload;

    const CHANNELS: usize = 2;

    /// An access unit of 40 samples, every one of them `value` on both channels.
    fn unit(value: i32) -> DecodedAccessUnit {
        let mut row = [0; 16];
        row[..CHANNELS].fill(value);
        DecodedAccessUnit {
            sampling_frequency: 48000,
            sample_length: 40,
            channel_count: CHANNELS,
            pcm_data: vec![row; 40],
            ..DecodedAccessUnit::default()
        }
    }

    /// The access unit of a new stream that restates the output time of the
    /// one before it, with samples of its own: two encodes of the same time.
    fn overlap(value: i32) -> DecodedAccessUnit {
        DecodedAccessUnit {
            is_duplicate: true,
            ..unit(value)
        }
    }

    /// `overlap(value)` whose last sample is `last`: where it ends against the
    /// access unit it overlaps decides the join after it.
    fn overlap_ending_at(value: i32, last: i32) -> DecodedAccessUnit {
        let mut unit = overlap(value);
        unit.pcm_data[39][..CHANNELS].fill(last);
        unit
    }

    fn rows(unit: &DecodedAccessUnit) -> Vec<conceal::Row> {
        unit.pcm_data[..unit.sample_length].to_vec()
    }

    fn samples_of(rows: &[conceal::Row]) -> Vec<i32> {
        rows.iter().flat_map(|r| r[..CHANNELS].to_vec()).collect()
    }

    fn written(dir: &Path) -> Vec<i32> {
        std::fs::read(dir.join("out.pcm"))
            .unwrap()
            .chunks_exact(3)
            .map(|b| (i32::from_le_bytes([b[0], b[1], b[2], 0]) << 8) >> 8)
            .collect()
    }

    /// An access unit dated past the end of the one before it: a remux dropped
    /// `gap` samples ahead of it.
    fn after_gap(value: i32, gap: usize) -> DecodedAccessUnit {
        DecodedAccessUnit {
            gap_before: gap,
            ..unit(value)
        }
    }

    fn with_metadata(mut unit: DecodedAccessUnit) -> DecodedAccessUnit {
        unit.oamd = vec![
            ObjectAudioMetadataPayload::read(truehd::structs::oamd::EXAMPLE_DATA)
                .expect("the example payload reads"),
        ];
        unit
    }

    /// An empty directory of this test's own, and the output base path in it.
    fn out_dir(test: &str) -> (PathBuf, Option<PathBuf>) {
        let dir = std::env::temp_dir().join(format!("harletty-thd-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Some(dir.join("out"));
        (dir, base)
    }

    fn decode(
        base: &Option<PathBuf>,
        no_audio: bool,
        units: &[DecodedAccessUnit],
    ) -> DecodeHandler {
        decode_format(base, no_audio, units, AudioFormat::Pcm)
    }

    fn decode_format(
        base: &Option<PathBuf>,
        no_audio: bool,
        units: &[DecodedAccessUnit],
        format: AudioFormat,
    ) -> DecodeHandler {
        let state = WriterState {
            fail_level: Level::Error,
        };
        let ctx = FrameHandlerContext {
            base_path: base,
            format,
            no_audio,
            pb: &None,
            state: &state,
            start_time: std::time::Instant::now(),
            bed_conform: false,
            warp_mode: None,
        };
        let mut handler = DecodeHandler::default();
        for unit in units {
            handler.handle_decoded_frame(unit, &ctx).unwrap();
        }
        handler.finalize().unwrap();
        handler
    }

    fn read_float(dir: &Path) -> Vec<i32> {
        std::fs::read(dir.join("out.f32le"))
            .unwrap()
            .chunks_exact(4)
            .map(|b| (f32::from_le_bytes(b.try_into().unwrap()) * 8_388_608.0) as i32)
            .collect()
    }

    #[test]
    fn float_export_preserves_peaks_after_an_overlap() {
        let (dir, base) = out_dir("float-overlap");
        let mut next = unit(100);
        next.pcm_data[20][..2].copy_from_slice(&[8_713_984, -9_743_328]);
        let units = [unit(100), overlap_ending_at(100, 90), next];
        decode_format(&base, false, &units, AudioFormat::F32le);
        let samples = read_float(&dir);
        assert_eq!(samples[40 * CHANNELS], 110, "the join is still smoothed");
        // At row 20 the ten-unit step contributes five after rounding.
        let peak = 60 * CHANNELS;
        assert_eq!(&samples[peak..peak + 2], &[8_713_989, -9_743_323]);
        decode(&base, false, &units);
        assert_eq!(&written(&dir)[peak..peak + 2], &[8_388_607, -8_388_608]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn float_export_preserves_peaks_in_an_interpolated_gap() {
        let (dir, base) = out_dir("float-gap");
        let mut left = unit(0);
        let mut right = after_gap(0, 1);
        left.pcm_data[39][..2].copy_from_slice(&[8_713_984, -9_743_328]);
        right.pcm_data[0][..2].copy_from_slice(&[8_713_986, -9_743_330]);
        let units = [left, right];
        decode_format(&base, false, &units, AudioFormat::F32le);
        let gap = 40 * CHANNELS;
        assert_eq!(&read_float(&dir)[gap..gap + 2], &[8_713_985, -9_743_329]);
        decode(&base, false, &units);
        assert_eq!(&written(&dir)[gap..gap + 2], &[8_388_607, -8_388_608]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn float_export_preserves_interleaved_peaks_across_restarts() {
        let (dir, base) = out_dir("float");
        let ctx = FrameHandlerContext {
            base_path: &base,
            format: AudioFormat::F32le,
            no_audio: false,
            pb: &None,
            state: &WriterState { fail_level: Level::Error },
            start_time: std::time::Instant::now(),
            bed_conform: false,
            warp_mode: None,
        };
        let mut handler = DecodeHandler::default();
        let mut frame = unit(0);
        frame.sample_length = 2;
        frame.channel_count = 6;
        let values = [
            -16_777_216, -8_388_609, -8_388_608, -1, 0, 1,
            8_388_607, 8_388_608, 8_713_984, 10_139_904, 16_777_215, -9_743_328,
        ];
        for (row, samples) in frame.pcm_data.iter_mut().zip(values.chunks_exact(6)) {
            row[..6].copy_from_slice(samples);
        }
        handler.handle_decoded_frame(&frame, &ctx).unwrap();
        handler
            .handle_stream_restart(&base, ctx.format, false, 48000, 6, false, &[])
            .unwrap();
        handler.handle_decoded_frame(&frame, &ctx).unwrap();
        frame.pcm_data[0][0] = 16_777_217;
        assert!(handler.handle_decoded_frame(&frame, &ctx).is_err());
        handler.finalize().unwrap();

        for name in ["out.f32le", "out_1.f32le"] {
            let bytes = std::fs::read(dir.join(name)).unwrap();
            assert_eq!(bytes.len(), values.len() * 4);
            for (chunk, expected) in bytes.chunks_exact(4).zip(values) {
                let x = f32::from_le_bytes(chunk.try_into().unwrap());
                assert_eq!(f64::from(x) * 8_388_608.0, f64::from(expected));
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The overlap ends where the access unit it overlaps ends, so the join
    /// after it has nothing to even out: only the dropping shows.
    #[test]
    fn an_access_unit_that_restates_the_previous_output_time_is_not_written() {
        let (dir, base) = out_dir("overlap-audio");
        let handler = decode(&base, false, &[unit(1), overlap_ending_at(2, 1), unit(3)]);

        assert_eq!(handler.decoded_samples, 80, "the overlap adds no time");
        assert_eq!(handler.decoded_frames, 2);
        let mut expected = vec![1; 40 * CHANNELS];
        expected.extend(vec![3; 40 * CHANNELS]);
        assert_eq!(
            written(&dir),
            expected,
            "the overlap's own samples are dropped"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The access unit after an overlap follows on from the rendering that was
    /// dropped: it starts where the kept one ended and eases into its own.
    #[test]
    fn the_join_after_an_overlap_is_evened_out() {
        let (dir, base) = out_dir("overlap-join");
        let dropped = overlap(2);
        decode(&base, false, &[unit(1), dropped.clone(), unit(3)]);

        let mut reference = conceal::Concealer::default();
        reference.push(&rows(&unit(1)), CHANNELS);
        reference.note_overlap(&rows(&dropped), CHANNELS);
        let mut after = rows(&unit(3));
        reference.smooth(&mut after, CHANNELS);

        let mut expected = vec![1; 40 * CHANNELS];
        expected.extend(samples_of(&after));
        let samples = written(&dir);
        assert_eq!(samples, expected);
        assert_eq!(
            samples[40 * CHANNELS],
            2,
            "next to the kept 1, as the dropped 2 was"
        );
        assert_eq!(samples[80 * CHANNELS - 1], 3, "and into its own 3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The time a remux dropped is written as the concealer fills it from both
    /// sides, not as silence.
    #[test]
    fn the_time_a_remux_dropped_is_written_interpolated() {
        let (dir, base) = out_dir("gap-audio");
        let gapped = after_gap(3, 40);
        let handler = decode(&base, false, &[unit(1), gapped.clone(), unit(4)]);

        assert_eq!(handler.decoded_samples, 160, "the gap is time");
        let mut reference = conceal::Concealer::default();
        reference.push(&rows(&unit(1)), CHANNELS);
        let mut fill = vec![[0; conceal::MAX_CHANNELS]; 40];
        reference.fill(&mut fill, &rows(&gapped), CHANNELS);

        let mut expected = vec![1; 40 * CHANNELS];
        expected.extend(samples_of(&fill));
        expected.extend(vec![3; 40 * CHANNELS]);
        expected.extend(vec![4; 40 * CHANNELS]);
        assert_eq!(written(&dir), expected);
        assert!(
            fill.iter().all(|r| (1..=3).contains(&r[0])),
            "between both sides"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The access unit after a gap, and its metadata, come where the stream
    /// dates them: as if the dropped access unit had been there.
    #[test]
    fn metadata_after_a_gap_is_dated_where_the_stream_puts_it() {
        let (dir, base) = out_dir("gap-metadata");
        decode(&base, true, &[unit(1), with_metadata(after_gap(3, 40))]);
        let gapped = std::fs::read_to_string(dir.join("out.atmos.metadata")).unwrap();

        let (reference_dir, reference_base) = out_dir("gap-metadata-reference");
        decode(
            &reference_base,
            true,
            &[unit(1), unit(2), with_metadata(unit(3))],
        );
        let reference = std::fs::read_to_string(reference_dir.join("out.atmos.metadata")).unwrap();

        assert!(gapped.contains("samplePos"), "{gapped}");
        assert_eq!(gapped, reference);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&reference_dir);
    }

    /// The metadata of the overlapping access unit is the new stream restating
    /// its objects at the time it overlaps: it comes out as it would have, had
    /// it come with the access unit it overlaps, not one access unit later.
    #[test]
    fn an_overlap_keeps_its_metadata_at_the_time_it_restates() {
        let (dir, base) = out_dir("overlap-metadata");
        decode(&base, true, &[unit(1), with_metadata(overlap(2)), unit(3)]);
        let overlapped = std::fs::read_to_string(dir.join("out.atmos.metadata")).unwrap();

        let (reference_dir, reference_base) = out_dir("overlap-metadata-reference");
        decode(&reference_base, true, &[with_metadata(unit(1)), unit(3)]);
        let reference = std::fs::read_to_string(reference_dir.join("out.atmos.metadata")).unwrap();

        assert!(overlapped.contains("samplePos"), "{overlapped}");
        assert_eq!(overlapped, reference);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&reference_dir);
    }
}
