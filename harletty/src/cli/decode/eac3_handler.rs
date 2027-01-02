// SPDX-License-Identifier: Apache-2.0
use super::atmos::create_damf_header_file;
use super::master_set::{AudioSpec, AudioTarget, BedFile, EventDiff, MasterSetWriter};
use super::output::write_plane;
use super::payloads::{OBJECT_METADATA_ID, PayloadExport};
use crate::cli::command::{AudioFormat, WarpMode};
use damf::{Configuration, SourceCodec};
use crate::eac3_to_oamd::{convert_oamd, isf_objects, unsupported_payload};
use crate::speaker::channel_label;
use anyhow::Result;
use eac3::{
    AccessUnitInfo, BedChannel, CorePcmFrame, JOC_LATENCY_SAMPLES, OAMD_LATENCY_SAMPLES,
    ObjectPcmFrame, ObjectPcmPushResult, ParsedEmdfPayloadData, PcmPushResult,
};
use std::path::PathBuf;
use truehd::structs::channel::ChannelLabel;

/// Sample frames interleaved at a time: one channel after another is written
/// into them, and 256 frames of 16 channels are 16 KB.
const INTERLEAVE_BLOCK: usize = 256;

pub enum Eac3FrameMessage {
    Object(ObjectPcmPushResult),
    Core(PcmPushResult),
    Silence {
        sample_count: usize,
        sample_rate: u32,
        channel_count: usize,
    },
}

pub struct Eac3DecodeHandler {
    pub files: MasterSetWriter,
    pub has_atmos: bool,
    pub decoded_frames: u64,
    pub decoded_samples: u64,
    pub final_sample_rate: u32,
    /// Channels of the audio file: those of its layout, not of whichever
    /// frame came last.
    pub final_channel_count: usize,
    pub warp_mode: Option<WarpMode>,
    /// Write one mono WAV per channel, `<prefix>_<n>.wav`, instead of the
    /// interleaved audio file.
    pub mono_prefix: Option<PathBuf>,
    /// Where the object-metadata payloads are exported to, when they are.
    pub payload_export: Option<PayloadExport>,
    /// And the gains of the dynamic range control.
    pub export_gains: bool,
    pub warned_experimental: bool,
    /// What the audio file holds, once a decoded frame has said so.
    layout: Option<FileLayout>,
    /// Silence substituted before any frame decoded, not yet written.
    leading_silence: Option<LeadingSilence>,
    warned_bed_only_frame: bool,
    warned_dropped_channels: bool,
    /// Samples of the access units written without objects to an object file.
    samples_without_objects: u64,
}

/// The channels of the audio file, in file order: fixed by the frame the file
/// is opened for, and what every later frame is written in.
///
/// An audio file has one sample frame size and a stream does not. An object
/// stream delivers a plain core frame wherever an access unit has no usable
/// JOC payload and substituted silence wherever one fails to decode; a 7.1
/// pair falls back to its 5.1 core when the merge is declined. Written with
/// its own channel count, such a frame is not a whole number of the file's
/// sample frames - 1536 x 6 x 3 bytes against the 48 of a 16-channel file -
/// and every channel after it is rotated for the rest of the file.
///
/// An object file holds the elements the metadata describes and nothing else:
/// the core's LFE and what JOC decodes. The core's full-band channels are the
/// downmix JOC makes them from. They are no element of the programme, and
/// played beside the objects they would double it.
#[derive(Debug, Clone, PartialEq)]
struct FileLayout {
    /// Full-band bed channels, in the decoder's order. None in an object file.
    fullband: Vec<BedChannel>,
    /// Whether the LFE follows them.
    lfe: bool,
    /// Channels for what JOC decodes: every element of the metadata but the
    /// LFE.
    object_count: usize,
    /// How many of those come before the LFE: the members of the bed that the
    /// metadata lists ahead of it.
    before_lfe: usize,
    /// An object (Atmos) file: `.atmos.audio`, CAF whatever format was asked
    /// for.
    atmos: bool,
    /// The speakers of the channels, in file order: in an object file those
    /// of the bed the metadata describes, the other elements being objects.
    /// `None` where it is known of none: dual mono, whose two channels are two
    /// programmes.
    labels: Option<Vec<ChannelLabel>>,
}

/// The labels of bed channels the decoder names.
fn labels_of(channels: impl IntoIterator<Item = BedChannel>) -> Vec<ChannelLabel> {
    let speakers = channels
        .into_iter()
        .map(|channel| decode_session::eac3_bed_speaker!(channel));
    speakers.filter_map(channel_label).collect()
}

impl FileLayout {
    /// The layout of a plain bed file opened for this frame.
    fn bed(core: &CorePcmFrame) -> Self {
        let fullband = core.fullband_channel_order.clone();
        let lfe = core.lfe_channel.is_some();
        let dual_mono = fullband[..] == [BedChannel::Center; 2];
        let channels = fullband
            .iter()
            .copied()
            .chain(lfe.then_some(BedChannel::LowFrequencyEffects));
        Self {
            // With an LFE after the two programmes, one of the speakers is known,
            // and it is not what the guess for three channels has there.
            labels: (!dual_mono || lfe).then(|| labels_of(channels)),
            fullband,
            lfe,
            object_count: 0,
            before_lfe: 0,
            atmos: false,
        }
    }

    /// The layout of an object file opened for this frame: the elements of its
    /// metadata, in their order. Without metadata, the LFE of the core, if it
    /// has one, then the objects.
    ///
    /// The metadata gives the number of channels too, and not what JOC decoded:
    /// the header is written from this same payload, and one damaged object
    /// count in the frame the file is opened for would otherwise set the file
    /// at odds with it to the end. What JOC lacks is silent, what it has over
    /// is dropped.
    fn object(pcm: &ObjectPcmFrame) -> Self {
        let decoded = pcm.object_channels.len();
        let (lfe, object_count) = match pcm.oamd_payloads.first() {
            Some((oamd, _)) => {
                let lfe = oamd
                    .bed_assignment
                    .iter()
                    .flatten()
                    .position(|channel| *channel == BedChannel::LowFrequencyEffects);
                // A payload that counts fewer objects than its bed has members
                // still has the whole bed in the header.
                let elements = oamd.object_count.max(oamd.bed_or_isf_objects);
                (lfe, elements.saturating_sub(usize::from(lfe.is_some())))
            }
            None => (pcm.core.lfe_channel.is_some().then_some(0), decoded),
        };
        if object_count != decoded {
            log::warn!(
                "E-AC-3 object metadata describes {object_count} elements apart from any LFE and the stream decodes to {decoded}: the audio file has the former, silent where nothing was decoded"
            );
        }
        let bed = pcm.oamd_payloads.first().map(|(oamd, _)| &oamd.bed_assignment);
        Self {
            labels: Some(labels_of(bed.into_iter().flatten().flatten().copied())),
            fullband: Vec::new(),
            lfe: lfe.is_some(),
            object_count,
            before_lfe: lfe.unwrap_or(0).min(object_count),
            atmos: true,
        }
    }

    /// Put `channels`, the bed's then the objects', in file order.
    fn order<T>(&self, channels: &mut [T]) {
        if self.atmos && self.lfe {
            channels[..=self.before_lfe].rotate_left(1);
        }
    }

    fn bed_count(&self) -> usize {
        self.fullband.len() + usize::from(self.lfe)
    }

    fn channel_count(&self) -> usize {
        self.bed_count() + self.object_count
    }

    /// Whether `core` carries exactly this bed, in this order: every frame of
    /// an undamaged stream.
    fn bed_is(&self, core: &CorePcmFrame) -> bool {
        self.fullband == core.fullband_channel_order
            && self.fullband.len() == core.fullband_channels.len()
            && self.lfe == core.lfe_channel.is_some()
    }

    /// For each bed channel of the file, the index in another bed - a
    /// frame's, or the file's own before a rewrite - of the channel that goes
    /// there, matched by the position it is named for; `None` where the other
    /// bed has no such channel. Indices count the full-band channels, then
    /// the LFE.
    fn place_bed(&self, fullband: &[BedChannel], lfe: bool) -> Vec<Option<usize>> {
        // Dual mono names both its channels alike: each is placed once.
        let mut placed = vec![false; fullband.len()];
        let mut sources: Vec<Option<usize>> = self
            .fullband
            .iter()
            .map(|slot| {
                let index = (0..fullband.len()).find(|&i| fullband[i] == *slot && !placed[i])?;
                placed[index] = true;
                Some(index)
            })
            .collect();
        if self.lfe {
            sources.push(lfe.then_some(fullband.len()));
        }
        sources
    }
}

/// Silence that stood in for the access units at the head of a stream,
/// before one decoded.
///
/// It is held back because silence has no layout of its own: the channel
/// count of the frame header it comes with is the 5.1 core's even where the
/// stream is 7.1 or carries objects, and a file opened on it would be the
/// wrong one for everything that follows.
struct LeadingSilence {
    samples: u64,
    sample_rate: u32,
    /// From the frame header: what is written if nothing ever decodes.
    channel_count: usize,
}

impl Default for Eac3DecodeHandler {
    fn default() -> Self {
        Self {
            files: MasterSetWriter::default(),
            has_atmos: false,
            decoded_frames: 0,
            decoded_samples: 0,
            final_sample_rate: 48000,
            final_channel_count: 0,
            warp_mode: None,
            mono_prefix: None,
            payload_export: None,
            export_gains: false,
            warned_experimental: false,
            layout: None,
            leading_silence: None,
            warned_bed_only_frame: false,
            warned_dropped_channels: false,
            samples_without_objects: 0,
        }
    }
}

impl Eac3DecodeHandler {
    pub fn handle_message(
        &mut self,
        msg: Eac3FrameMessage,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        no_audio: bool,
    ) -> Result<()> {
        match msg {
            Eac3FrameMessage::Object(result) => {
                self.handle_object_frame(&result, base_path, no_audio)?;
            }
            Eac3FrameMessage::Core(result) => {
                self.handle_core_frame(&result, base_path, format, no_audio)?;
            }
            Eac3FrameMessage::Silence {
                sample_count,
                sample_rate,
                channel_count,
            } => {
                self.handle_silence(sample_count, sample_rate, channel_count)?;
            }
        }
        Ok(())
    }

    fn handle_object_frame(
        &mut self,
        result: &ObjectPcmPushResult,
        base_path: &Option<PathBuf>,
        no_audio: bool,
    ) -> Result<()> {
        if !self.warned_experimental {
            log::warn!(
                "EAC3/JOC decoding is experimental — see harletty-bridge docs/eac3-patch-notes.md for known limitations"
            );
            self.warned_experimental = true;
        }

        let pcm = &result.pcm;
        let sample_rate = pcm.core.sample_rate;
        let sample_count = pcm.samples_per_channel();

        let was_atmos = self.has_atmos;
        self.has_atmos = true;
        self.final_sample_rate = sample_rate;

        self.export_levels(&result.info, sample_rate)?;
        // The payloads as sent, those the parser cannot read included, on the
        // clock `oamd_payloads` puts the parsed ones on.
        let mut refusal = None;
        if let Some(export) = &mut self.payload_export {
            for payload in result.info.payloads() {
                if payload.info.payload_id == OBJECT_METADATA_ID {
                    let sample = self.decoded_samples
                        + u64::from(payload.info.sample_offset.unwrap_or_default())
                        + OAMD_LATENCY_SAMPLES as u64;
                    refusal =
                        export.write(sample, &payload.bytes, sample_rate, || {
                            match &payload.parsed {
                                ParsedEmdfPayloadData::Oamd(oamd) => unsupported_payload(oamd),
                                _ => None,
                            }
                        })?;
                    if refusal.is_some() {
                        break;
                    }
                }
            }
        }

        // First Atmos frame: write .atmos header from converted OAMD (if any).
        // Not from one with ISF objects, which it cannot name: the payload is
        // refused below.
        if !was_atmos {
            if let Some(base_path) = base_path {
                if let Some((eac3_oamd, sample_offset)) = pcm.oamd_payloads.first()
                    && isf_objects(eac3_oamd).is_none()
                {
                    let converted = convert_oamd(eac3_oamd, *sample_offset);
                    create_damf_header_file(
                        self.files.outputs(),
                        base_path,
                        &converted,
                        self.warp_mode,
                        SourceCodec::Eac3Joc,
                    )?;
                }
            }
        }

        // Append metadata events.
        if let Some(base_path) = base_path {
            for (eac3_oamd, sample_offset) in &pcm.oamd_payloads {
                // The conversion keeps the first update block and no ISF
                // object, so what it drops has to be looked for before it.
                // Without an export the text is written from what is left of
                // the updates, but ISF objects are always refused: left out,
                // they shift the elements after them.
                let export = self.payload_export.as_mut();
                let refusal = match &export {
                    Some(export) if export.text_stopped() => break,
                    Some(_) => unsupported_payload(eac3_oamd),
                    None => isf_objects(eac3_oamd),
                };
                if let Some(refusal) = refusal {
                    PayloadExport::after_refusal(export, refusal, true)?;
                    break;
                }
                let converted = convert_oamd(eac3_oamd, *sample_offset);
                self.write_metadata_event(&converted, sample_rate, base_path)?;
            }
        }
        // Without text, nothing above has ended the strict decode.
        if let Some(refusal) = refusal {
            return Err(refusal.into());
        }

        self.write_frame(&pcm.core, Some(pcm), base_path, AudioFormat::Caf, no_audio)?;

        self.decoded_samples += sample_count as u64;
        self.decoded_frames += 1;
        Ok(())
    }

    fn handle_core_frame(
        &mut self,
        result: &PcmPushResult,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        no_audio: bool,
    ) -> Result<()> {
        let core = &result.pcm;
        let sample_rate = core.sample_rate;
        let sample_count = core.samples_per_channel();

        self.final_sample_rate = sample_rate;
        self.export_levels(&result.info, sample_rate)?;
        self.write_frame(core, None, base_path, format, no_audio)?;

        self.decoded_samples += sample_count as u64;
        self.decoded_frames += 1;
        Ok(())
    }

    /// Exports the dialogue level of a frame and, if asked, its gains. The audio of
    /// an object frame is late, and so are they from the first one on: their dates
    /// only increase.
    fn export_levels(&mut self, info: &AccessUnitInfo, sample_rate: u32) -> Result<()> {
        let Some(export) = &mut self.payload_export else {
            return Ok(());
        };
        export.set_dialogue_level(Some(info.dialogue_normalization[0]));
        if !self.export_gains {
            return Ok(());
        }
        let mut sample = self.decoded_samples;
        if self.has_atmos {
            sample += JOC_LATENCY_SAMPLES as u64;
        }
        export.write_block_gains(sample, info, sample_rate)
    }

    /// Stand silence in for an access unit that did not decode.
    ///
    /// `channel_count` is the frame header's, and only decides anything for a
    /// stream in which nothing decodes at all (see [`LeadingSilence`]): once
    /// the file has a layout, the silence is that of every channel in it.
    ///
    /// The samples count towards `decoded_samples` whether or not audio is
    /// written, as every other frame's do: the metadata events are placed by
    /// it, and must not move when the same stream is decoded without audio.
    fn handle_silence(
        &mut self,
        sample_count: usize,
        sample_rate: u32,
        channel_count: usize,
    ) -> Result<()> {
        if channel_count == 0 || sample_count == 0 {
            return Ok(());
        }
        self.final_sample_rate = sample_rate;
        match &self.layout {
            Some(_) => self.files.write_silence(sample_count as u64)?,
            None => {
                self.leading_silence
                    .get_or_insert(LeadingSilence {
                        samples: 0,
                        sample_rate,
                        channel_count,
                    })
                    .samples += sample_count as u64;
            }
        }
        self.decoded_samples += sample_count as u64;
        Ok(())
    }

    /// Write one decoded frame to the audio file, in the file's layout.
    ///
    /// `objects` is `Some` for an object frame. The first frame opens the
    /// file and its layout stands from then on: each bed channel is written
    /// to the place of the position it is named for and each object to its
    /// own, a channel of the file this frame does not carry is silent - the
    /// objects of a plain core frame in an object file - and one the file has
    /// no place for is dropped - the full-band channels of that core frame.
    /// The one frame that changes the file is the first object frame of a
    /// stream that began as a plain bed: see
    /// [`Self::promote_to_object_file`].
    fn write_frame(
        &mut self,
        core: &CorePcmFrame,
        objects: Option<&ObjectPcmFrame>,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        no_audio: bool,
    ) -> Result<()> {
        match (&self.layout, objects) {
            (None, _) => {
                let layout = objects.map_or_else(|| FileLayout::bed(core), FileLayout::object);
                self.open_audio(layout, base_path, format, core.sample_rate, no_audio)?;
            }
            (Some(open), Some(objects)) if !open.atmos => {
                let layout = FileLayout::object(objects);
                self.promote_to_object_file(layout, base_path, core.sample_rate)?;
            }
            _ => {}
        }
        let (Some(layout), true) = (&self.layout, self.files.has_audio()) else {
            return Ok(());
        };
        let objects = objects.map_or(&[][..], |pcm| &pcm.object_channels[..]);

        // What this frame has for each channel of the file: an empty slice
        // where it has nothing, which reads as silence below.
        let channel_count = layout.channel_count();
        let mut sources: Vec<&[f32]> = Vec::with_capacity(channel_count);
        let placed_bed = if layout.bed_is(core) {
            sources.extend(core.fullband_channels.iter().map(|channel| &channel[..]));
            sources.extend(core.lfe_channel.as_deref());
            sources.len()
        } else {
            let fullband_count = core.fullband_channel_order.len();
            let lfe = core.lfe_channel.as_deref();
            let placement = layout.place_bed(&core.fullband_channel_order, lfe.is_some());
            sources.extend(placement.iter().map(|index| match *index {
                Some(index) if index < fullband_count => {
                    core.fullband_channels.get(index).map_or(&[][..], |c| &c[..])
                }
                Some(_) => lfe.unwrap_or_default(),
                None => &[],
            }));
            placement.iter().flatten().count()
        };
        sources.extend(
            (0..layout.object_count).map(|index| objects.get(index).map_or(&[][..], |o| &o[..])),
        );
        layout.order(&mut sources);

        if layout.atmos && objects.is_empty() {
            if !self.warned_bed_only_frame {
                log::warn!(
                    "E-AC-3 access unit without objects in an object stream: the audio file has no place for its full-band channels, only its LFE is kept if both have one"
                );
                self.warned_bed_only_frame = true;
            }
            self.samples_without_objects += core.samples_per_channel() as u64;
        }
        // The full-band core of an object file is left out on purpose.
        let bed_channels = if layout.atmos {
            usize::from(core.lfe_channel.is_some())
        } else {
            core.total_channels()
        };
        let dropped =
            (bed_channels - placed_bed) + objects.len().saturating_sub(layout.object_count);
        if dropped > 0 && !self.warned_dropped_channels {
            log::warn!(
                "E-AC-3 frame carries {dropped} channel(s) the audio file has no place for: dropped (the file's {channel_count} channels were fixed by the frame it was opened for)"
            );
            self.warned_dropped_channels = true;
        }

        let sample_count = core.samples_per_channel();
        self.files.write_frames(sample_count, |interleaved| {
            // One channel at a time into its stride of the frame, a block of
            // sample frames at a time so that the passes stay in the cache. A
            // channel the frame does not carry, or the end of a short one, is
            // left as the silence the buffer is cleared to; when every channel
            // is whole, every sample is overwritten and nothing needs clearing.
            let whole = sources.iter().all(|channel| channel.len() >= sample_count);
            if !whole || interleaved.len() != sample_count * channel_count {
                interleaved.clear();
                interleaved.resize(sample_count * channel_count, 0);
            }
            let blocks = interleaved.chunks_mut(INTERLEAVE_BLOCK * channel_count);
            for (block_index, block) in blocks.enumerate() {
                let first = block_index * INTERLEAVE_BLOCK;
                for (index, channel) in sources.iter().enumerate() {
                    let samples = channel.get(first..).unwrap_or_default();
                    let slots = block[index..].iter_mut().step_by(channel_count);
                    write_plane(slots, &samples[..samples.len().min(INTERLEAVE_BLOCK)]);
                }
            }
        })
    }

    /// Fix the layout of the audio file on the first decoded frame and create
    /// it, then write the silence that was waiting for a layout.
    fn open_audio(
        &mut self,
        layout: FileLayout,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        sample_rate: u32,
        no_audio: bool,
    ) -> Result<()> {
        let channel_count = layout.channel_count();
        self.final_channel_count = channel_count;
        if let (Some(base_path), false) = (base_path, no_audio) {
            self.files.open_audio(&AudioSpec {
                base_path,
                mono_prefix: self.mono_prefix.as_deref(),
                format,
                sample_rate,
                channel_count,
                spatial: layout.atmos,
                labels: layout.labels.as_deref(),
                masked: false,
            })?;
        }
        self.layout = Some(layout);
        if let Some(silence) = self.leading_silence.take() {
            self.files.write_silence(silence.samples)?;
        }
        Ok(())
    }

    /// Rewrite the open bed file as an object file, on the first object frame
    /// of a stream that began without objects.
    ///
    /// The frames before it were written as a plain bed, in the format that
    /// was asked for. The master set this frame starts names an
    /// `.atmos.audio` beside its `.atmos`, and its events count their samples
    /// from the start of the stream. So the object file covers those frames
    /// too, silent but for the LFE: it has no place for the full-band channels
    /// of a bed. They are not lost, the bed file stays beside the master set -
    /// except as mono files, whose names the object file takes. Going on with
    /// the bed file instead would drop every object of the programme, the
    /// price of one access unit without JOC at the head of an Atmos stream.
    fn promote_to_object_file(
        &mut self,
        layout: FileLayout,
        base_path: &Option<PathBuf>,
        sample_rate: u32,
    ) -> Result<()> {
        let channel_count = layout.channel_count();
        self.final_channel_count = channel_count;
        let Some(bed_layout) = self.layout.replace(layout.clone()) else {
            return Ok(());
        };
        let (Some(bed), Some(base_path)) = (self.files.take_audio(), base_path) else {
            return Ok(());
        };
        let bed_file = match bed.target() {
            AudioTarget::File { path, .. } => format!("{} keeps the bed", path.display()),
            AudioTarget::Mono { .. } => "the full-band channels of the bed are dropped".into(),
        };
        log::warn!(
            "E-AC-3 objects begin {} samples into a stream that started as a plain bed: up to there the object file has only the LFE, if both have one, {bed_file}",
            bed.frames()
        );
        let rewrite = bed.rewrite_to(&AudioSpec {
            base_path,
            mono_prefix: self.mono_prefix.as_deref(),
            format: AudioFormat::Caf,
            sample_rate,
            channel_count,
            spatial: true,
            labels: layout.labels.as_deref(),
            masked: false,
        })?;

        // What the bed file has for each channel of the object file: nothing
        // for the objects, nor for an LFE the stream did not carry until now.
        let mut sources = layout.place_bed(&bed_layout.fullband, bed_layout.lfe);
        sources.resize(channel_count, None);
        layout.order(&mut sources);
        self.files
            .complete_rewrite(rewrite, &sources, BedFile::Keep)
    }

    fn write_metadata_event(
        &mut self,
        oamd: &truehd::structs::oamd::ObjectAudioMetadataPayload,
        sample_rate: u32,
        base_path: &PathBuf,
    ) -> Result<()> {
        let events =
            match Configuration::with_oamd_payload(oamd, sample_rate, self.decoded_samples) {
                Ok(events) => events,
                Err(refusal) => {
                    return PayloadExport::after_refusal(
                        self.payload_export.as_mut(),
                        refusal,
                        true,
                    );
                }
            };
        self.files
            .write_payload(events, base_path, EventDiff::Payload)
    }

    /// Close the outputs. Takes what a frame handler takes, because a stream
    /// in which nothing decoded has no file yet: the silence that stood in
    /// for it is all there is to write, with the channel count its frame
    /// headers gave.
    pub fn finalize(
        &mut self,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        no_audio: bool,
    ) -> Result<()> {
        if self.samples_without_objects > 0 {
            log::warn!(
                "{} samples of the object stream came without objects: they are silent in the audio file but for the LFE, where there is one",
                self.samples_without_objects
            );
        }
        if let Some(silence) = self.leading_silence.take() {
            self.final_channel_count = silence.channel_count;
            if let (Some(base_path), false) = (base_path, no_audio) {
                self.files.open_audio(&AudioSpec {
                    base_path,
                    mono_prefix: self.mono_prefix.as_deref(),
                    format,
                    sample_rate: silence.sample_rate,
                    channel_count: silence.channel_count,
                    spatial: false,
                    // Nothing decoded: only the count is known.
                    labels: None,
                    masked: false,
                })?;
            }
            self.files.write_silence(silence.samples)?;
        }
        self.files.finish()?;
        if let Some(export) = &mut self.payload_export {
            export.finish(self.final_sample_rate)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::output::mono_path;
    use super::super::output::tests::{DESCRIBED, caf_layout};
    use super::super::output_files::OutputFiles;
    use super::super::payloads::tests::read_export;
    use super::*;
    use eac3::{Extractor, ObjectPcmDecoder, PcmDecoder};
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};
    use std::path::Path;

    /// One sample of a marked channel: channel `value` reads back as `value`.
    const MARK: i32 = 32_768;

    /// The first access unit of the golden JOC stream, decoded as the object
    /// frame it is and as the plain core frame a unit without a usable JOC
    /// payload comes out as - with every channel then set to a constant that
    /// names it, so that a sample that lands in another channel's place shows.
    /// Bed channel `n` (from 1) holds `n` in the object frame and `-n` in the
    /// core frame; object `k` (from 1) holds `100 + k`.
    fn frames() -> (ObjectPcmPushResult, PcmPushResult) {
        let stream = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/joc_atmos_1s.eac3"
        ))
        .unwrap();
        let mut extractor = Extractor::default();
        extractor.push_bytes(&stream);
        let unit = extractor.next_frame().unwrap().unwrap();
        let mut object = ObjectPcmDecoder::default()
            .push_access_unit(unit.as_bytes())
            .unwrap()
            .expect("the fixture carries JOC");
        let mut core = PcmDecoder::default()
            .push_access_unit(unit.as_bytes())
            .unwrap();
        mark_bed(&mut object.pcm.core, 1);
        for (k, channel) in object.pcm.object_channels.iter_mut().enumerate() {
            channel.fill((101 + k as i32) as f32 / 256.0);
        }
        mark_bed(&mut core.pcm, -1);
        assert_eq!(core.pcm.total_channels(), 6, "a 5.1 core");
        assert_eq!(object.pcm.object_count(), 15);
        assert_eq!(core.pcm.samples_per_channel(), UNIT);
        (object, core)
    }

    /// Sample frames in one access unit of the fixture.
    const UNIT: usize = 1536;

    fn mark_bed(core: &mut CorePcmFrame, sign: i32) {
        let channels = core.fullband_channels.iter_mut().chain(&mut core.lfe_channel);
        for (n, channel) in channels.enumerate() {
            channel.fill((sign * (n as i32 + 1)) as f32 / 256.0);
        }
    }

    /// The LFE, sixth channel of the core, then the objects.
    const OBJECT_UNIT: [i32; 16] = [
        6, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115,
    ];
    const CORE_UNIT: [i32; 16] = [-6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    const SILENT_UNIT: [i32; 16] = [0; 16];

    fn silence() -> Eac3FrameMessage {
        // What the decoder thread sends: the channel count of the frame
        // header, which is the 5.1 core's.
        Eac3FrameMessage::Silence {
            sample_count: UNIT,
            sample_rate: 48_000,
            channel_count: 6,
        }
    }

    /// An empty directory of this test's own, and the output base path in it.
    fn out_dir(test: &str) -> (PathBuf, Option<PathBuf>) {
        let dir = std::env::temp_dir().join(format!("harletty-eac3-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Some(dir.join("out"));
        (dir, base)
    }

    fn run(
        handler: &mut Eac3DecodeHandler,
        base: &Option<PathBuf>,
        format: AudioFormat,
        messages: Vec<Eac3FrameMessage>,
    ) {
        for message in messages {
            handler.handle_message(message, base, format, false).unwrap();
        }
        handler.finalize(base, format, false).unwrap();
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn sample(bytes: &[u8], big_endian: bool) -> i32 {
        let value = if big_endian {
            i32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])
        } else {
            i32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0])
        };
        (value << 8) >> 8
    }

    /// The channel count a CAF file declares and its samples.
    fn read_caf(path: &Path) -> (usize, Vec<i32>) {
        let mut file = File::open(path).unwrap();
        let info = damf::caf::parse_caf_file(&mut file).unwrap();
        let channels = info.audio_format.unwrap().channels_per_frame as usize;
        let big_endian = matches!(info.endianness, damf::caf::Endianness::BigEndian);
        file.seek(SeekFrom::Start(info.data_chunk_start)).unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len() % 3, 0);
        let samples = bytes.chunks_exact(3).map(|b| sample(b, big_endian)).collect();
        (channels, samples)
    }

    fn read_raw(path: &Path, skip: usize) -> Vec<i32> {
        let bytes = std::fs::read(path).unwrap();
        assert_eq!((bytes.len() - skip) % 3, 0);
        bytes[skip..].chunks_exact(3).map(|b| sample(b, false)).collect()
    }

    /// Every sample frame of the file, checked against the access unit it
    /// belongs to: `units[u]` is what each channel holds throughout unit `u`.
    /// One sample frame written with another channel count would shift every
    /// one after it.
    #[track_caller]
    fn assert_units(samples: &[i32], channels: usize, units: &[&[i32]]) {
        assert_eq!(
            samples.len(),
            units.len() * UNIT * channels,
            "{} access units of {channels} channels",
            units.len()
        );
        for (index, frame) in samples.chunks_exact(channels).enumerate() {
            let expected: Vec<i32> = units[index / UNIT].iter().map(|v| v * MARK).collect();
            assert_eq!(frame, expected, "sample frame {index}");
        }
    }

    /// The bug this guards: a core frame and a silence frame written into an
    /// object file with their own 6 channels, after which nothing in the
    /// object file is where it belongs.
    #[test]
    fn core_and_silence_frames_are_written_in_the_object_files_layout() {
        let (object, core) = frames();
        let (dir, base) = out_dir("object-file");
        let mut handler = Eac3DecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![
                Eac3FrameMessage::Object(object.clone()),
                Eac3FrameMessage::Core(core),
                silence(),
                Eac3FrameMessage::Object(object),
            ],
        );

        let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
        assert_eq!(channels, 16);
        assert_units(
            &samples,
            16,
            &[&OBJECT_UNIT, &CORE_UNIT, &SILENT_UNIT, &OBJECT_UNIT],
        );
        assert_eq!(handler.final_channel_count, 16, "the file's, not the last frame's");
        assert_eq!(handler.decoded_samples, 4 * UNIT as u64);
        assert_eq!(
            file_names(&dir),
            ["out.atmos", "out.atmos.audio", "out.atmos.metadata"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An object frame is held to the file's layout as well: objects it lacks
    /// are silent, and one more than the file has is dropped.
    #[test]
    fn an_object_frame_with_another_object_count_keeps_the_files_layout() {
        let (object, _) = frames();
        let mut fewer = object.clone();
        fewer.pcm.object_channels.truncate(11);
        let mut more = object.clone();
        more.pcm.object_channels.push(vec![0.5; UNIT]);

        let (dir, base) = out_dir("object-count");
        let mut handler = Eac3DecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![
                Eac3FrameMessage::Object(object.clone()),
                Eac3FrameMessage::Object(fewer),
                Eac3FrameMessage::Object(more),
                Eac3FrameMessage::Object(object),
            ],
        );
        let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
        assert_eq!(channels, 16);
        let mut fewer_unit = OBJECT_UNIT;
        fewer_unit[12..].fill(0);
        assert_units(
            &samples,
            16,
            &[&OBJECT_UNIT, &fewer_unit, &OBJECT_UNIT, &OBJECT_UNIT],
        );
        assert_eq!(handler.final_channel_count, 16);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The file has the channels its header names even when the frame it is
    /// opened for, or promoted for, decodes to another number of objects: the
    /// intact frames after it lose nothing.
    #[test]
    fn a_damaged_object_count_in_the_first_frame_does_not_set_the_layout() {
        let (object, core) = frames();
        for (decoded, promoted, mono) in [
            (7, false, false),
            (16, false, false),
            (7, true, false),
            (16, true, false),
            (7, false, true),
            (16, true, true),
        ] {
            let mut damaged = object.clone();
            damaged.pcm.object_channels.resize(decoded, vec![0.5; UNIT]);
            let mut damaged_unit = OBJECT_UNIT;
            damaged_unit[(1 + decoded).min(16)..].fill(0);

            let (dir, base) = out_dir(&format!("damaged-{decoded}-{promoted}-{mono}"));
            let prefix = dir.join("ch");
            let mut handler = Eac3DecodeHandler {
                mono_prefix: mono.then(|| prefix.clone()),
                ..Eac3DecodeHandler::default()
            };
            let mut messages = vec![
                Eac3FrameMessage::Object(damaged),
                Eac3FrameMessage::Object(object.clone()),
            ];
            let mut units: Vec<&[i32]> = vec![&damaged_unit, &OBJECT_UNIT];
            if promoted {
                messages.insert(0, Eac3FrameMessage::Core(core.clone()));
                units.insert(0, &CORE_UNIT);
            }
            run(&mut handler, &base, AudioFormat::Caf, messages);

            assert_eq!(handler.final_channel_count, 16);
            if mono {
                for channel in 0..16 {
                    let samples = read_raw(&mono_path(&prefix, channel), 44);
                    let expected: Vec<&[i32]> =
                        units.iter().map(|unit| &unit[channel..=channel]).collect();
                    assert_units(&samples, 1, &expected);
                }
                assert!(!mono_path(&prefix, 16).exists());
            } else {
                let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
                assert_eq!(channels, 16);
                assert_units(&samples, 16, &units);
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A core frame of these channels, marked 1, 2, ... in the decoder's order.
    fn core_of(fullband: &[BedChannel], lfe: bool) -> Eac3FrameMessage {
        let (_, mut core) = frames();
        let lfe = lfe.then(|| core.pcm.lfe_channel.take().unwrap());
        core.pcm.fullband_channel_order = fullband.to_vec();
        core.pcm.fullband_channels = vec![vec![0.0; UNIT]; fullband.len()];
        core.pcm.lfe_channel = lfe;
        mark_bed(&mut core.pcm, 1);
        Eac3FrameMessage::Core(core)
    }

    /// A plain file has the decoder's order, L C R and the LFE last, and the
    /// CAF names it: its channel count alone says L R C and the LFE fourth.
    /// Only the name changed, not the order, nor the plain Wave64 header.
    #[test]
    fn a_plain_file_is_named_from_its_speakers() {
        use BedChannel::*;
        const MPEG_3_0_A: u32 = (113 << 16) | 3;
        const MPEG_5_0_C: u32 = (119 << 16) | 5;
        const MPEG_5_1_C: u32 = (123 << 16) | 6;
        let lcr = [FrontLeft, Center, FrontRight];
        let five = [FrontLeft, Center, FrontRight, SurroundLeft, SurroundRight];
        let seven = [&five[..], &[RearLeft, RearRight]].concat();
        for (order, lfe, tag, labels) in [
            (&[Center][..], false, (100 << 16) | 1, vec![]),
            (&[Center], true, DESCRIBED, vec![3, 4]),
            (&[FrontLeft, FrontRight], false, (101 << 16) | 2, vec![]),
            (&[FrontLeft, FrontRight], true, DESCRIBED, vec![1, 2, 4]),
            (&lcr, false, DESCRIBED, vec![1, 3, 2]),
            (&[FrontLeft, FrontRight, Center], false, MPEG_3_0_A, vec![]),
            (&[FrontLeft, FrontRight, RearCenter], false, DESCRIBED, vec![1, 2, 9]),
            (&five, false, MPEG_5_0_C, vec![]),
            (&five, true, MPEG_5_1_C, vec![]),
            (&seven, false, DESCRIBED, vec![1, 3, 2, 10, 11, 5, 6]),
            (&seven, true, DESCRIBED, vec![1, 3, 2, 10, 11, 5, 6, 4]),
        ] {
            let name = format!("{order:?}, LFE {lfe}");
            let count = order.len() + usize::from(lfe);
            let unit: Vec<i32> = (1..=count as i32).collect();

            let (dir, base) = out_dir("named");
            let mut handler = Eac3DecodeHandler::default();
            run(&mut handler, &base, AudioFormat::Caf, vec![core_of(order, lfe)]);
            let path = dir.join("out.caf");
            assert_eq!(caf_layout(&path), Some((tag, labels)), "{name}");
            let (channels, samples) = read_caf(&path);
            assert_eq!(channels, count, "{name}");
            assert_units(&samples, count, &[&unit]);
            std::fs::remove_dir_all(&dir).unwrap();

            let (dir, base) = out_dir("named-w64");
            let mut handler = Eac3DecodeHandler::default();
            run(&mut handler, &base, AudioFormat::W64, vec![core_of(order, lfe)]);
            let path = dir.join("out.wav");
            assert_eq!(std::fs::read(&path).unwrap()[64..66], [1, 0], "{name}: no mask");
            assert_units(&read_raw(&path, 104), count, &[&unit]);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// What no speaker is known for keeps the layout of its channel count: the
    /// two programmes of a dual mono, and a stream nothing decoded of.
    #[test]
    fn a_plain_file_of_unknown_speakers_is_named_from_its_channel_count() {
        let dual_mono = [BedChannel::Center; 2];
        for (name, message, tag) in [
            ("dual-mono", core_of(&dual_mono, false), Some((101 << 16) | 2)),
            // The LFE is known, and is no centre.
            ("dual-mono-lfe", core_of(&dual_mono, true), None),
            ("silence", silence(), Some((121 << 16) | 6)),
        ] {
            let (dir, base) = out_dir(name);
            run(&mut Eac3DecodeHandler::default(), &base, AudioFormat::Caf, vec![message]);
            let layout = caf_layout(&dir.join("out.caf"));
            assert_eq!(layout, tag.map(|tag| (tag, vec![])), "{name}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// The object frame with metadata of `count` elements, the first of them
    /// this bed.
    fn object_of(bed: &[BedChannel], count: usize) -> ObjectPcmPushResult {
        let (mut object, _) = frames();
        let oamd = &mut object.pcm.oamd_payloads[0].0;
        oamd.bed_assignment = vec![bed.to_vec()];
        oamd.object_count = count;
        oamd.beds = bed.len();
        oamd.bed_or_isf_objects = bed.len();
        oamd.dynamic_objects = count - bed.len();
        for element in &mut oamd.elements {
            if let eac3::OamdElementKind::Object(element) = &mut element.kind {
                element.object_blocks.truncate(count);
            }
        }
        object
    }

    /// An object file whose channels are not all speakers states no layout,
    /// however usual their number: an LFE and seven objects are not a 7.1. One
    /// that is a bed alone does.
    #[test]
    fn an_object_file_is_named_from_its_bed() {
        use BedChannel::*;
        let six = [
            FrontLeft,
            FrontRight,
            Center,
            LowFrequencyEffects,
            SurroundLeft,
            SurroundRight,
        ];
        for (name, bed, count, layout) in [
            ("lfe-7", &[LowFrequencyEffects][..], 8, None),
            ("51-2", &six, 8, None),
            ("51", &six, 6, Some(((121 << 16) | 6, vec![]))),
        ] {
            for promoted in [false, true] {
                let mut messages = vec![Eac3FrameMessage::Object(object_of(bed, count))];
                if promoted {
                    messages.insert(0, Eac3FrameMessage::Core(frames().1));
                }
                let (dir, base) = out_dir(&format!("object-layout-{name}-{promoted}"));
                let mut handler = Eac3DecodeHandler::default();
                run(&mut handler, &base, AudioFormat::Caf, messages);
                let path = dir.join("out.atmos.audio");
                assert_eq!(read_caf(&path).0, count, "{name}");
                assert_eq!(caf_layout(&path), layout, "{name}, promoted: {promoted}");
                std::fs::remove_dir_all(&dir).unwrap();
            }
        }
    }

    /// The LFE is written where the metadata lists it, after the members of
    /// the bed that JOC decodes, and not at all if the metadata has none.
    #[test]
    fn the_lfe_goes_where_the_metadata_lists_it() {
        use BedChannel::{Center, FrontLeft, FrontRight, LowFrequencyEffects, SurroundLeft};
        let mut third = OBJECT_UNIT;
        third[..4].rotate_left(1);
        assert_eq!(third[..5], [101, 102, 103, 6, 104]);
        for (bed, expected) in [
            (vec![LowFrequencyEffects], &OBJECT_UNIT[..]),
            (
                vec![FrontLeft, FrontRight, Center, LowFrequencyEffects, SurroundLeft],
                &third,
            ),
            (vec![FrontLeft, FrontRight], &OBJECT_UNIT[1..]),
        ] {
            let object = object_of(&bed, expected.len());
            let (dir, base) = out_dir(&format!("lfe-{}", bed.len()));
            let mut handler = Eac3DecodeHandler::default();
            let messages = vec![Eac3FrameMessage::Object(object)];
            run(&mut handler, &base, AudioFormat::Caf, messages);
            let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
            assert_eq!(channels, expected.len(), "{bed:?}");
            assert_units(&samples, channels, &[expected]);

            // The header names the same elements: the bed, then the objects.
            let header = std::fs::read_to_string(dir.join("out.atmos")).unwrap();
            let ids: Vec<usize> = header
                .lines()
                .filter_map(|line| line.trim_start_matches([' ', '-']).strip_prefix("ID: "))
                .map(|id| id.parse().unwrap())
                .collect();
            let bed_ids = bed.iter().map(|channel| match channel {
                FrontLeft => 0,
                FrontRight => 1,
                Center => 2,
                LowFrequencyEffects => 3,
                SurroundLeft => 4,
                other => unreachable!("{other:?}"),
            });
            let expected_ids: Vec<usize> =
                bed_ids.chain(10..10 + channels - bed.len()).collect();
            assert_eq!(ids, expected_ids, "{header}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// The mirror case: the stream starts without objects, the audio file is
    /// opened as the plain bed that was asked for, and then an object frame
    /// arrives. The object file starts with the LFE of that bed, and the bed
    /// file stays for the rest.
    #[test]
    fn a_bed_file_is_rewritten_as_an_object_file_on_the_first_object_frame() {
        for (format, bed_file) in [
            (AudioFormat::Pcm, "out.pcm"),
            (AudioFormat::Caf, "out.caf"),
            (AudioFormat::W64, "out.wav"),
        ] {
            let (object, core) = frames();
            let (dir, base) = out_dir(&format!("promoted-{bed_file}"));
            let mut handler = Eac3DecodeHandler::default();
            for message in [Eac3FrameMessage::Core(core), silence()] {
                handler.handle_message(message, &base, format, false).unwrap();
            }
            assert_eq!(file_names(&dir), [bed_file], "{format:?}: a plain bed so far");
            assert_eq!(handler.final_channel_count, 6);

            // Closed as a decode that ends here would close it.
            let (alone, alone_base) = out_dir(&format!("bed-alone-{bed_file}"));
            let messages = vec![Eac3FrameMessage::Core(frames().1), silence()];
            run(&mut Eac3DecodeHandler::default(), &alone_base, format, messages);
            let bed = std::fs::read(alone.join(bed_file)).unwrap();
            std::fs::remove_dir_all(&alone).unwrap();

            run(
                &mut handler,
                &base,
                format,
                vec![Eac3FrameMessage::Object(object)],
            );
            let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
            assert_eq!(channels, 16, "{format:?}");
            assert_units(&samples, 16, &[&CORE_UNIT, &SILENT_UNIT, &OBJECT_UNIT]);
            assert_eq!(handler.final_channel_count, 16);
            let mut expected = ["out.atmos", "out.atmos.audio", "out.atmos.metadata", bed_file];
            expected.sort();
            assert_eq!(file_names(&dir), expected, "{format:?}: no temporary is left");
            assert_eq!(std::fs::read(dir.join(bed_file)).unwrap(), bed, "{format:?}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Silence before anything decoded waits for the first decoded frame to
    /// say what the file holds, instead of opening a 5.1 file on the count in
    /// a frame header.
    #[test]
    fn leading_silence_is_written_in_the_layout_of_the_first_decoded_frame() {
        let (object, _) = frames();
        let (dir, base) = out_dir("leading-silence");
        let mut handler = Eac3DecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![silence(), silence(), Eac3FrameMessage::Object(object)],
        );
        let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
        assert_eq!(channels, 16);
        assert_units(&samples, 16, &[&SILENT_UNIT, &SILENT_UNIT, &OBJECT_UNIT]);
        assert_eq!(handler.decoded_samples, 3 * UNIT as u64);
        assert_eq!(
            file_names(&dir),
            ["out.atmos", "out.atmos.audio", "out.atmos.metadata"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A stream in which nothing decodes still gets its silence, with the
    /// channel count of its frame headers - and the same sample count
    /// whether or not audio is written.
    #[test]
    fn a_stream_of_silence_alone_is_written_on_finalize() {
        let (dir, base) = out_dir("silence-only");
        let mut handler = Eac3DecodeHandler::default();
        run(&mut handler, &base, AudioFormat::Pcm, vec![silence(), silence()]);
        let samples = read_raw(&dir.join("out.pcm"), 0);
        assert_eq!(samples, vec![0; 2 * UNIT * 6]);
        assert_eq!(handler.final_channel_count, 6);
        assert_eq!(handler.decoded_samples, 2 * UNIT as u64);
        assert_eq!(file_names(&dir), ["out.pcm"]);

        let mut no_audio = Eac3DecodeHandler::default();
        for message in [silence(), silence()] {
            no_audio
                .handle_message(message, &base, AudioFormat::Pcm, true)
                .unwrap();
        }
        no_audio.finalize(&base, AudioFormat::Pcm, true).unwrap();
        assert_eq!(no_audio.decoded_samples, handler.decoded_samples);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A plain bed file keeps its layout too. A 7.1 file that meets the 5.1
    /// core a declined merge falls back to has that core's channels where
    /// their names put them - the LFE last, not sixth - and the back pair
    /// silent; and substituted silence spans all eight channels.
    #[test]
    fn a_narrower_bed_frame_is_placed_by_channel_name() {
        let (_, core) = frames();
        let mut wide = core.clone();
        for back in [BedChannel::RearLeft, BedChannel::RearRight] {
            wide.pcm.fullband_channel_order.push(back);
            wide.pcm.fullband_channels.push(vec![0.0; UNIT]);
        }
        // Full-band channels 1 to 7, then the LFE as 8.
        mark_bed(&mut wide.pcm, 1);

        let (dir, base) = out_dir("bed-by-name");
        let mut handler = Eac3DecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![
                Eac3FrameMessage::Core(wide.clone()),
                Eac3FrameMessage::Core(core.clone()),
                silence(),
                Eac3FrameMessage::Core(wide.clone()),
            ],
        );
        let samples = read_raw(&dir.join("out.pcm"), 0);
        let wide_unit = [1, 2, 3, 4, 5, 6, 7, 8];
        assert_units(
            &samples,
            8,
            &[&wide_unit, &[-1, -2, -3, -4, -5, 0, 0, -6], &[0; 8], &wide_unit],
        );
        assert_eq!(handler.final_channel_count, 8);
        std::fs::remove_dir_all(&dir).unwrap();

        // The other way round the file is 5.1 and stays 5.1: the back pair of
        // a later 7.1 frame has no place in it.
        let (dir, base) = out_dir("bed-by-name-narrow");
        let mut handler = Eac3DecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![Eac3FrameMessage::Core(core), Eac3FrameMessage::Core(wide)],
        );
        let samples = read_raw(&dir.join("out.pcm"), 0);
        assert_units(
            &samples,
            6,
            &[&[-1, -2, -3, -4, -5, -6], &[1, 2, 3, 4, 5, 8]],
        );
        assert_eq!(handler.final_channel_count, 6);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The mono set refuses a write of another channel count outright, so a
    /// core or silence frame in an object stream used to end the decode.
    /// Here the files stay in lockstep, through the rewrite as well.
    #[test]
    fn mono_files_keep_one_layout() {
        let (object, core) = frames();
        let (dir, base) = out_dir("mono");
        let prefix = dir.join("ch");
        let mut handler = Eac3DecodeHandler::default();
        handler.mono_prefix = Some(prefix.clone());
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![
                Eac3FrameMessage::Core(core.clone()),
                Eac3FrameMessage::Object(object.clone()),
                Eac3FrameMessage::Core(core),
                silence(),
                Eac3FrameMessage::Object(object),
            ],
        );
        let units = [&CORE_UNIT, &OBJECT_UNIT, &CORE_UNIT, &SILENT_UNIT, &OBJECT_UNIT];
        for channel in 0..16 {
            let samples = read_raw(&mono_path(&prefix, channel), 44);
            let expected: Vec<&[i32]> = units.iter().map(|unit| &unit[channel..=channel]).collect();
            assert_units(&samples, 1, &expected);
        }
        let mut expected_files: Vec<String> = (0..16).map(|n| format!("ch_{n}.wav")).collect();
        expected_files.extend(["out.atmos".into(), "out.atmos.metadata".into()]);
        expected_files.sort();
        assert_eq!(file_names(&dir), expected_files);
        assert_eq!(handler.final_channel_count, 16);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    /// Every payload of an object frame is exported verbatim at the position
    /// the text dates it from, one the text repeats nothing for and one the
    /// parser could not read included.
    #[test]
    fn every_payload_of_an_object_frame_is_exported() {
        let (dir, base) = out_dir("payloads");
        let (object, _) = frames();
        let sent: Vec<_> = object
            .info
            .payloads()
            .filter(|payload| payload.info.payload_id == OBJECT_METADATA_ID)
            .map(|payload| (payload.info.sample_offset, payload.bytes.clone()))
            .collect();
        assert_eq!(sent.len(), 1);
        let (offset, bytes) = &sent[0];
        let mut unreadable = object.clone();
        for payload in unreadable
            .info
            .emdf_blocks
            .iter_mut()
            .flat_map(|block| &mut block.payloads)
            .filter(|payload| payload.info.payload_id == OBJECT_METADATA_ID)
        {
            payload.parsed = eac3::ParsedEmdfPayloadData::Unknown;
            payload.bytes = vec![0xff, 0x00];
        }
        unreadable.pcm.oamd_payloads.clear();

        let path = dir.join("payloads.jsonl");
        let mut handler = Eac3DecodeHandler {
            payload_export: Some(
                PayloadExport::create(OutputFiles::default(), &path, "EAC3", false).unwrap(),
            ),
            ..Eac3DecodeHandler::default()
        };
        run(
            &mut handler,
            &base,
            AudioFormat::Caf,
            vec![
                silence(),
                Eac3FrameMessage::Object(object.clone()),
                Eac3FrameMessage::Object(object.clone()),
                Eac3FrameMessage::Object(unreadable),
            ],
        );

        let (header, lines) = read_export(&path);
        assert_eq!(header["codec"], "EAC3");
        assert_eq!(header["sample_rate"], 48_000);
        assert_eq!(
            header["dialogue_level"],
            object.info.dialogue_normalization[0]
        );
        let dated = |unit: usize| (unit * UNIT) as u64 + u64::from(offset.unwrap_or(0)) + 1473;
        assert_eq!(
            lines,
            [
                (dated(1), bytes.clone()),
                (dated(2), bytes.clone()),
                (dated(3), vec![0xff, 0x00]),
            ]
        );
        // The date the text counts the payload's own offset from.
        assert_eq!(u64::from(object.pcm.oamd_payloads[0].1), dated(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The access unit of a refused payload is not written past it, with text
    /// or without.
    #[test]
    fn a_strict_export_stops_at_the_refused_payload_of_an_access_unit() {
        let (dir, base) = out_dir("strict-order");
        let (mut object, _) = frames();
        let block = object
            .info
            .emdf_blocks
            .iter_mut()
            .find(|block| {
                let mut payloads = block.payloads.iter();
                payloads.any(|payload| payload.info.payload_id == OBJECT_METADATA_ID)
            })
            .unwrap();
        let mut accepted = block
            .payloads
            .iter()
            .find(|payload| payload.info.payload_id == OBJECT_METADATA_ID)
            .unwrap()
            .clone();
        accepted.bytes = vec![1];
        let mut refused = accepted.clone();
        refused.bytes = vec![2];
        let ParsedEmdfPayloadData::Oamd(oamd) = &mut refused.parsed else {
            unreachable!()
        };
        oamd.bed_assignment.push(vec![BedChannel::LowFrequencyEffects]);
        let (parsed, date) = object.pcm.oamd_payloads[0].clone();
        object.pcm.oamd_payloads =
            vec![(parsed.clone(), date), (oamd.clone(), date), (parsed, date)];
        let mut last = accepted.clone();
        last.bytes = vec![3];
        block.payloads = vec![accepted, refused, last];

        let path = dir.join("payloads.jsonl");
        for (base, strict, expected) in [
            (&base, true, &[1, 2][..]),
            (&None, true, &[1, 2]),
            (&None, false, &[1, 2, 3]),
        ] {
            let mut handler = Eac3DecodeHandler {
                payload_export: Some(
                    PayloadExport::create(OutputFiles::default(), &path, "EAC3", strict).unwrap(),
                ),
                ..Eac3DecodeHandler::default()
            };
            let message = Eac3FrameMessage::Object(object.clone());
            let result = handler.handle_message(message, base, AudioFormat::Caf, true);
            assert_eq!(result.is_err(), strict);
            handler.finalize(base, AudioFormat::Caf, true).unwrap();
            let exported: Vec<u8> = read_export(&path).1.into_iter().flat_map(|l| l.1).collect();
            assert_eq!(exported, expected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
