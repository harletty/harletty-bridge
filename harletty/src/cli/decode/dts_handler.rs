// SPDX-License-Identifier: Apache-2.0
//! Turn decoded DTS frames into a DAMF master set (or plain audio).
//!
//! Modelled on the E-AC-3 handler: one message per decoded frame, PCM written
//! interleaved as bed channels then objects, metadata events appended as they
//! arrive. What differs is where the spatial description comes from — `dca`
//! reports a presentation per frame and `dts_to_oamd` projects it.
//!
//! The layout is a frame's; the audio file has one, that of the frame it was
//! opened for ([`FileLayout`]), and every frame is written in it.

use super::atmos::create_damf_header_file;
use super::dts_thread::SpareFrames;
use super::master_set::{AudioSpec, BedFile, EventDiff, MasterSetWriter};
use super::output::write_plane;
use crate::cli::command::{AudioFormat, WarpMode};
use crate::dts_to_oamd::{BedSource, DtsLayout, convert_dts};
use crate::speaker::bed_channel_label;
use anyhow::Result;
use damf::wav::channel_mask_bit;
use damf::{Configuration, SourceCodec};
use dca::{
    CorePcmFrame, FoldEstimator, FoldPlan, FoldRenderer, HdFrame, PcmPushResult, XMetadata,
    XPresentation,
};
use std::iter::StepBy;
use std::path::PathBuf;
use std::slice::IterMut;
use std::sync::Arc;
use truehd::structs::channel::ChannelLabel;
use truehd::structs::oamd::SpeakerLabels;

/// The channels of the audio file, in file order: fixed by the frame the file
/// is opened for, and what every later frame is written in.
///
/// An audio file has one sample frame size and a stream does not. A DTS-HD
/// stream delivers a plain core frame wherever its extension substream is
/// missing or fails to decode, a frame's spatial extension may not be
/// recognised, and streams joined end to end agree on nothing. Written with
/// its own channel count, such a frame is not a whole number of the file's
/// sample frames - 512 x 6 x 3 bytes against the 51 of a 17-channel file -
/// and every channel after it is rotated for the rest of the file.
#[derive(Debug, Clone, PartialEq)]
struct FileLayout {
    /// The bed speakers in DAMF order, the objects by rank, then the rear
    /// centre; in a Wave64 file with a rear centre, the order of the mask.
    channels: Vec<FileChannel>,
    /// The audio of a master set: `.atmos.audio`, CAF whatever format was
    /// asked for.
    spatial: bool,
}

/// One channel of the audio file.
#[derive(Debug, Clone, Copy, PartialEq)]
enum FileChannel {
    Bed(SpeakerLabels),
    /// In a master set, the object after those that have a rank.
    RearCentre,
    /// An object, by its rank.
    Object(usize),
}

impl FileChannel {
    /// The speaker a plain file names the channel for, if it has one.
    fn label(self) -> Option<ChannelLabel> {
        Some(match self {
            Self::RearCentre => ChannelLabel::Cb,
            Self::Object(_) => return None,
            Self::Bed(speaker) => bed_channel_label(speaker),
        })
    }
}

/// One channel of a decoded frame, as its [`DtsLayout`] lists it.
#[derive(Clone, Copy)]
enum FrameChannel {
    /// A bed channel.
    Bed(BedSource),
    /// An object, by its entry in `object_sources`.
    Object(usize),
}

impl FileLayout {
    /// The layout of a file opened for a frame of `layout`. `masked`: a
    /// Wave64 file, whose channel mask gives the channels their order.
    ///
    /// Only a Wave64 file with a rear centre has a mask: every other one is
    /// written as it always was.
    fn of(layout: &DtsLayout, spatial: bool, masked: bool) -> Self {
        let bed = layout.bed.iter().map(|&speaker| FileChannel::Bed(speaker));
        let objects = (0..layout.objects.len()).map(FileChannel::Object);
        let rear_centre = layout.rear_centre.map(|_| FileChannel::RearCentre);
        let mut channels: Vec<_> = bed.chain(objects).chain(rear_centre).collect();
        if masked && !spatial && rear_centre.is_some() {
            channels.sort_by_key(|channel| {
                channel
                    .label()
                    .and_then(channel_mask_bit)
                    .unwrap_or(u32::MAX)
            });
        }
        Self { channels, spatial }
    }

    fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// How many channels are objects known by their rank.
    fn object_count(&self) -> usize {
        self.channels
            .iter()
            .filter(|channel| matches!(channel, FileChannel::Object(_)))
            .count()
    }

    fn has_rear_centre(&self) -> bool {
        self.channels.contains(&FileChannel::RearCentre)
    }

    /// The speakers of the channels, in file order: in a master set those of
    /// the bed alone, the rest being objects, the rear centre included.
    fn labels(&self) -> Vec<ChannelLabel> {
        self.channels
            .iter()
            .filter(|channel| !self.spatial || matches!(channel, FileChannel::Bed(_)))
            .filter_map(|channel| channel.label())
            .collect()
    }

    /// Whether a Wave64 file of this layout has a channel mask.
    fn masked(&self) -> bool {
        !self.spatial && self.has_rear_centre()
    }

    /// Whether a frame of `layout` has exactly the channels of the file:
    /// every frame of an undamaged stream.
    fn holds(&self, layout: &DtsLayout) -> bool {
        self.channel_count() == layout.channel_count() && self.unplaced(layout) == 0
    }

    /// How a log names a layout with these channels: its bed and its objects.
    /// The rear centre is one or the other, after what the file is.
    fn describe(&self, bed: usize, objects: usize, rear_centre: bool) -> String {
        let rear_centre = usize::from(rear_centre);
        let (bed, objects) = if self.spatial {
            (bed, objects + rear_centre)
        } else {
            (bed + rear_centre, objects)
        };
        format!("{bed} bed / {objects} objects")
    }

    /// For each channel of the file, the channel of a frame of `layout` that
    /// goes there: a bed channel by the speaker it is named for (a layout
    /// names each speaker once), an object by its rank; `None` where the
    /// frame has no such channel. The rear centre goes by its name in a master
    /// set too, where it is an object: by rank it would take the place of an
    /// object the frame lacks.
    fn place<'a>(
        &'a self,
        layout: &'a DtsLayout,
    ) -> impl Iterator<Item = Option<FrameChannel>> + 'a {
        self.channels.iter().map(|channel| match channel {
            FileChannel::Bed(speaker) => {
                let index = layout.bed.iter().position(|other| other == speaker)?;
                layout
                    .bed_sources
                    .get(index)
                    .copied()
                    .map(FrameChannel::Bed)
            }
            FileChannel::RearCentre => layout
                .rear_centre
                .map(|index| FrameChannel::Bed(BedSource::Speaker(index))),
            FileChannel::Object(rank) => layout
                .object_sources
                .get(*rank)
                .copied()
                .map(FrameChannel::Object),
        })
    }

    /// How many channels of a frame of `layout` the file has no place for.
    fn unplaced(&self, layout: &DtsLayout) -> usize {
        let bed = layout
            .bed
            .iter()
            .filter(|&&speaker| !self.channels.contains(&FileChannel::Bed(speaker)));
        let rear_centre = layout.rear_centre.is_some() && !self.has_rear_centre();
        bed.count()
            + layout.objects.len().saturating_sub(self.object_count())
            + usize::from(rear_centre)
    }
}

/// Where one output channel of an HD frame takes its samples from.
#[derive(Clone, Copy)]
enum Column<'a> {
    /// Nothing (a missing channel, or a feed with no stated fold): silence.
    Silent,
    /// Written as decoded.
    Plain(&'a [f32]),
    /// A bed channel of this DCA speaker, with the folded feeds removed.
    Bed(usize, &'a [f32]),
}

pub enum DtsFrameMessage {
    /// A lossless DTS-HD frame, with whatever spatial presentation it carries.
    Hd {
        frame: Box<HdFrame>,
        presentation: Option<XPresentation>,
        /// The frame's private metadata (object positions and bed folds),
        /// or `None` when it did not parse.
        metadata: Option<XMetadata>,
    },
    /// A plain DTS core frame (5.1 lossy bed, no extension).
    Core(Box<PcmPushResult>),
    /// The lossless PCM turned out to be an Auro-Codec carrier. Sent once,
    /// when the side channel's configuration is confirmed.
    Auro(auro::Detection),
    /// Unfolded Auro-3D audio: the streams of the original layout,
    /// interleaved. Replaces the `Hd` frames from the moment the carrier
    /// is confirmed.
    AuroFrame(Box<AuroFrame>),
}

pub struct AuroFrame {
    pub sample_rate: u32,
    /// The streams, in interleaving order.
    pub streams: Vec<auro::StreamId>,
    /// `frames * streams.len()` samples, 24-bit in `i32`.
    pub samples: Vec<i32>,
}

pub struct DtsDecodeHandler {
    /// The way back to the decoder for the frames written.
    pub spare: Arc<SpareFrames>,
    pub files: MasterSetWriter,
    /// True once a frame carried a DTS:X spatial presentation, i.e. the output
    /// is a DAMF master set rather than a plain multichannel file. Set for any
    /// presentation, not just the object-bearing one: a fixed 7.1.4 DTS:X bed
    /// still needs a `.atmos` for Atmos Ranker to scan and rank the track.
    pub has_spatial: bool,
    pub decoded_frames: u64,
    pub decoded_samples: u64,
    pub final_sample_rate: u32,
    /// Channels of the audio file: those of its layout, not of whichever
    /// frame came last.
    pub final_channel_count: usize,
    pub warp_mode: Option<WarpMode>,
    /// Set of presentations already warned about, so an experimental profile is
    /// reported once rather than per frame.
    warned_presentations: Vec<XPresentation>,
    /// What the audio file holds, once a frame has said so.
    layout: Option<FileLayout>,
    /// Whether the previous frame had another layout than the file, so that
    /// a run of such frames is reported once.
    off_layout: bool,
    /// The most channels of a frame the file had no place for, as far as the
    /// warnings have said.
    warned_unplaced_channels: usize,
    /// The most channels a frame has lost for want of a speaker, as far as
    /// the warnings have said.
    warned_dropped_channels: usize,
    /// Whether the unreadable-metadata warning has already been emitted.
    warned_unreadable_metadata: bool,
    /// Recompute the fold of an object the stream says the encoder rendered
    /// into the bed from its position, and subtract it.
    pub render_folds: bool,
    /// Estimate the fold of a waveform the stream states none for, from the
    /// bed's audio, rather than keeping it in the bed muted.
    pub estimate_folds: bool,
    /// Keep the bed to what an Atmos bed can hold (7.1.2 at most): a DTS:X
    /// or Auro-3D layout's corner heights and wides become static objects.
    pub bed_conform: bool,
    /// Write one mono WAV per channel, `<prefix>_<n>.wav`, instead of the
    /// interleaved audio file.
    pub mono_prefix: Option<PathBuf>,
    renderer: FoldRenderer,
    estimator: FoldEstimator,
    /// Whether the estimation has been announced.
    noted_estimation: bool,
    /// Label for the master set, chosen from the presentation of the first
    /// spatial frame.
    source_codec: SourceCodec,
    /// The Auro-Codec carrier the lossless PCM was found to be, if any.
    pub auro: Option<auro::Detection>,
}

/// Which DAMF codec label an unfolded Auro-3D layout is stored under: its
/// channel count when it is one of the common ones.
fn auro_source_codec(original: auro::Layout) -> SourceCodec {
    match original.source_codec_label() {
        "Auro-3D-9.1" => SourceCodec::Auro3d91,
        "Auro-3D-10.1" => SourceCodec::Auro3d101,
        "Auro-3D-11.1" => SourceCodec::Auro3d111,
        "Auro-3D-13.1" => SourceCodec::Auro3d131,
        _ => SourceCodec::Auro3d,
    }
}

/// The DAMF codec label of a spatial presentation, as the header writes it
/// and as `info --json` reports it.
pub(crate) fn presentation_label(presentation: XPresentation) -> &'static str {
    source_codec_for(presentation).label()
}

/// Which DAMF codec label a spatial presentation is stored under.
///
/// The taxonomy is Atmos Ranker's, derived independently at scan time from the
/// alternate-profile syncwords; both sides must agree or the Rank codec filter
/// splits. [`SourceCodec`] says what that agreement rests on.
fn source_codec_for(presentation: XPresentation) -> SourceCodec {
    match presentation {
        XPresentation::Height => SourceCodec::DtsX714,
        XPresentation::ObjectD0 => SourceCodec::DtsX714Plus1,
        XPresentation::ObjectsD1 => SourceCodec::DtsX714Plus2,
        XPresentation::ObjectsD3 => SourceCodec::DtsX714Plus4,
        XPresentation::ObjectsD4 => SourceCodec::DtsX714Plus5,
        XPresentation::ObjectsD0 => SourceCodec::DtsX714Plus3,
        XPresentation::ObjectOnly => SourceCodec::DtsX51Plus1,
    }
}

impl Default for DtsDecodeHandler {
    fn default() -> Self {
        Self {
            spare: Arc::default(),
            files: MasterSetWriter::default(),
            has_spatial: false,
            decoded_frames: 0,
            decoded_samples: 0,
            final_sample_rate: 48000,
            final_channel_count: 0,
            warp_mode: None,
            warned_presentations: Vec::new(),
            layout: None,
            off_layout: false,
            warned_unplaced_channels: 0,
            warned_dropped_channels: 0,
            warned_unreadable_metadata: false,
            render_folds: true,
            estimate_folds: true,
            bed_conform: false,
            mono_prefix: None,
            renderer: FoldRenderer::new(),
            estimator: FoldEstimator::new(),
            noted_estimation: false,
            source_codec: SourceCodec::DtsX714,
            auro: None,
        }
    }
}

impl DtsDecodeHandler {
    pub fn handle_message(
        &mut self,
        msg: DtsFrameMessage,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        no_audio: bool,
    ) -> Result<()> {
        match msg {
            DtsFrameMessage::Hd {
                frame,
                presentation,
                metadata,
            } => {
                self.handle_hd_frame(&frame, presentation, metadata, base_path, format, no_audio)?;
                self.spare.recycle(frame);
                Ok(())
            }
            DtsFrameMessage::Core(push) => {
                self.handle_core_frame(&push.pcm, base_path, format, no_audio)
            }
            DtsFrameMessage::Auro(detection) => {
                self.note_auro(detection);
                Ok(())
            }
            DtsFrameMessage::AuroFrame(frame) => {
                self.handle_auro_frame(&frame, base_path, no_audio)
            }
        }
    }

    /// Write one unfolded Auro-3D frame. The output is always a master
    /// set: the bed the layout resolved plus the centre height, the top and
    /// the rear centre as static objects.
    fn handle_auro_frame(
        &mut self,
        frame: &AuroFrame,
        base_path: &Option<PathBuf>,
        no_audio: bool,
    ) -> Result<()> {
        let ns = frame.streams.len();
        if ns == 0 || frame.samples.len() < ns {
            return Ok(());
        }
        let sample_count = frame.samples.len() / ns;
        let layout = DtsLayout::from_auro(&frame.streams, self.bed_conform);
        self.warn_dropped_channels(layout.dropped);
        if !self.has_spatial {
            self.source_codec = self
                .auro
                .map(|d| auro_source_codec(d.original))
                .unwrap_or(SourceCodec::Auro3d);
        }
        self.note_frame(frame.sample_rate, &layout, true, base_path)?;
        self.settle_audio(
            &layout,
            frame.sample_rate,
            base_path,
            AudioFormat::Caf,
            no_audio,
        )?;
        self.write_frame_metadata(&layout, frame.sample_rate, base_path)?;
        // An unfolded stream is a bed channel or an object alike: one column
        // of the interleaved rows.
        self.write_channels(&layout, sample_count, |channel, out| {
            let (FrameChannel::Bed(BedSource::Speaker(index)) | FrameChannel::Object(index)) =
                channel
            else {
                return; // an unfolded frame has no extension feeds
            };
            for (out, &sample) in out.zip(frame.samples[index..].iter().step_by(ns)) {
                *out = sample;
            }
        })?;
        self.decoded_samples += sample_count as u64;
        self.decoded_frames += 1;
        Ok(())
    }

    /// Say what the carrier holds and what the output will be.
    fn note_auro(&mut self, detection: auro::Detection) {
        let name = |layout: auro::Layout| layout.name().unwrap_or("unknown layout");
        log::info!(
            "Auro-3D carrier: {} folded into {} ({}-sample blocks, channel configuration {}); \
             unfolding to a {} master set",
            name(detection.original),
            name(detection.carrier),
            detection.block_size,
            detection.config.0,
            name(detection.original),
        );
        self.auro = Some(detection);
    }

    fn handle_hd_frame(
        &mut self,
        frame: &HdFrame,
        presentation: Option<XPresentation>,
        metadata: Option<XMetadata>,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        no_audio: bool,
    ) -> Result<()> {
        self.warn_once(presentation);

        let sample_count = frame.bed_sample_count();
        if sample_count == 0 {
            return Ok(());
        }
        let active: Vec<usize> = (0..frame.samples.len())
            .filter(|&s| frame.samples[s].is_some())
            .collect();

        let layout = DtsLayout::from_hd(&active, presentation, metadata.as_ref(), self.bed_conform);
        let mut plan = self.fold_plan(presentation, metadata.as_ref());
        if let (Some(_), Some(metadata), true) =
            (presentation, metadata.as_ref(), self.render_folds)
        {
            self.renderer.apply(&mut plan, metadata, sample_count);
        }
        if presentation.is_some() && self.estimate_folds && plan.has_unknown() {
            if !self.noted_estimation {
                self.noted_estimation = true;
                log::info!(
                    "DTS:X {:?} carries waveform(s) without a stated bed fold; estimating their fold from the bed",
                    presentation.expect("checked")
                );
            }
            self.estimator
                .refine(&mut plan, &frame.samples, &frame.x_samples);
        }
        self.warn_dropped_channels(layout.dropped);

        if let Some(presentation) = presentation {
            if !self.has_spatial {
                self.source_codec = source_codec_for(presentation);
            }
        }
        self.note_frame(
            frame.sample_rate,
            &layout,
            presentation.is_some(),
            base_path,
        )?;
        self.settle_audio(&layout, frame.sample_rate, base_path, format, no_audio)?;

        // A master set needs its metadata file even when the presentation is a
        // fixed bed with no objects: the events carry the bed's sample
        // positions and Atmos Ranker expects the pair.
        if self.has_spatial {
            self.write_frame_metadata(&layout, frame.sample_rate, base_path)?;
        }

        self.write_hd_pcm(frame, &active, &layout, &plan, sample_count)?;

        self.decoded_samples += sample_count as u64;
        self.decoded_frames += 1;
        Ok(())
    }

    fn handle_core_frame(
        &mut self,
        core: &CorePcmFrame,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        no_audio: bool,
    ) -> Result<()> {
        let sample_count = core
            .fullband_channels
            .first()
            .map(Vec::len)
            .or_else(|| core.lfe_channel.as_ref().map(Vec::len))
            .unwrap_or(0);
        if sample_count == 0 {
            return Ok(());
        }
        let layout = DtsLayout::from_core(&core.fullband_channel_order, core.lfe_channel.is_some());
        self.warn_dropped_channels(layout.dropped);

        // A plain core frame carries no spatial extension, so it never turns
        // the output into a master set.
        self.note_frame(core.sample_rate, &layout, false, base_path)?;
        self.settle_audio(&layout, core.sample_rate, base_path, format, no_audio)?;
        self.write_core_pcm(core, &layout, sample_count)?;

        self.decoded_samples += sample_count as u64;
        self.decoded_frames += 1;
        Ok(())
    }

    /// Record this frame's shape, writing the `.atmos` header on the first
    /// spatial frame.
    fn note_frame(
        &mut self,
        sample_rate: u32,
        layout: &DtsLayout,
        is_spatial: bool,
        base_path: &Option<PathBuf>,
    ) -> Result<()> {
        self.final_sample_rate = sample_rate;

        if is_spatial && !self.has_spatial {
            self.has_spatial = true;
            if let Some(base_path) = base_path {
                let oamd = convert_dts(layout);
                create_damf_header_file(
                    self.files.outputs(),
                    base_path,
                    &oamd,
                    self.warp_mode,
                    self.source_codec,
                )?;
            }
        }
        Ok(())
    }

    /// Settle what the audio file holds before a frame of `layout` is
    /// written to it.
    ///
    /// The first frame opens the file, and its layout stands from then on:
    /// a later frame with another one is written in the file's (see
    /// [`Self::write_channels`]) and reported here. The one frame that
    /// changes the file is the first spatial frame of a stream that began as
    /// a plain bed: see [`Self::promote_to_master_set`].
    fn settle_audio(
        &mut self,
        layout: &DtsLayout,
        sample_rate: u32,
        base_path: &Option<PathBuf>,
        format: AudioFormat,
        no_audio: bool,
    ) -> Result<()> {
        match &self.layout {
            None => {
                let masked = format == AudioFormat::W64 && self.mono_prefix.is_none();
                let file = FileLayout::of(layout, self.has_spatial, masked);
                let channel_count = file.channel_count();
                self.final_channel_count = channel_count;
                if let (Some(base_path), false) = (base_path, no_audio) {
                    self.files.open_audio(&AudioSpec {
                        base_path,
                        mono_prefix: self.mono_prefix.as_deref(),
                        format,
                        sample_rate,
                        channel_count,
                        spatial: file.spatial,
                        labels: Some(&file.labels()),
                        masked: file.masked(),
                    })?;
                }
                self.layout = Some(file);
            }
            // `has_spatial` was set by this very frame: the file was opened
            // before any spatial frame came.
            Some(open) if self.has_spatial && !open.spatial => {
                let file = FileLayout::of(layout, true, false);
                self.promote_to_master_set(file, base_path, sample_rate)?;
            }
            Some(_) => {}
        }
        let Some(file) = &self.layout else {
            return Ok(());
        };

        let off_layout = !file.holds(layout);
        if off_layout && !self.off_layout {
            log::warn!(
                "DTS layout changed mid-stream ({} in a file of {}): \
                 such frames are written in the layout of the file, each channel where its name puts it \
                 and the channels they lack silent",
                file.describe(
                    layout.bed.len(),
                    layout.objects.len(),
                    layout.rear_centre.is_some()
                ),
                file.describe(
                    file.channel_count()
                        - file.object_count()
                        - usize::from(file.has_rear_centre()),
                    file.object_count(),
                    file.has_rear_centre()
                ),
            );
        }
        self.off_layout = off_layout;
        let unplaced = file.unplaced(layout);
        if unplaced > self.warned_unplaced_channels {
            self.warned_unplaced_channels = unplaced;
            log::warn!(
                "DTS frame carries {unplaced} channel(s) the audio file has no place for: dropped \
                 (the file's {} channels were fixed by the frame it was opened for)",
                file.channel_count()
            );
        }
        Ok(())
    }

    /// Rewrite the open bed file as the audio of a master set, on the first
    /// spatial frame of a stream that began without one.
    ///
    /// The frames before it were written as a plain bed, in the format that
    /// was asked for. The master set this frame starts names an
    /// `.atmos.audio` beside its `.atmos`, and its events count their samples
    /// from the start of the stream. So what is on disk is carried over,
    /// rather than left behind or continued: each bed channel goes to the
    /// place of its speaker in the new file, and the channels the bed did not
    /// have - heights, objects - are silent up to here. Keeping the bed file
    /// instead would drop every height and object of the programme, the price
    /// of one core frame at the head of a DTS:X stream; and going on writing
    /// to it is what this used to do, 17-channel frames into a 6-channel
    /// file, beside a master set with no audio.
    fn promote_to_master_set(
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
        log::warn!(
            "DTS spatial frames begin {} samples into a stream that started as a plain bed: \
             rewriting the audio written so far as the head of the master set",
            bed.frames()
        );
        let rewrite = bed.rewrite_to(&AudioSpec {
            base_path,
            mono_prefix: self.mono_prefix.as_deref(),
            format: AudioFormat::Caf,
            sample_rate,
            channel_count,
            spatial: true,
            labels: Some(&layout.labels()),
            masked: false,
        })?;

        // What the bed file has for each channel of the new one: nothing for
        // the objects, nor for a speaker the stream did not carry until now.
        let sources: Vec<Option<usize>> = layout
            .channels
            .iter()
            .map(|channel| match channel {
                FileChannel::Object(_) => None,
                _ => bed_layout.channels.iter().position(|c| c == channel),
            })
            .collect();
        let dropped = bed_layout.channel_count() - sources.iter().flatten().count();
        if dropped > 0 {
            log::warn!(
                "{dropped} channel(s) of the plain bed have no place in the master set: dropped"
            );
        }
        self.files
            .complete_rewrite(rewrite, &sources, BedFile::Remove)
    }

    /// Write one decoded frame to the audio file, in the file's layout.
    ///
    /// Each bed channel is written to the place of the speaker it is named
    /// for and each object to its own; a channel of the file the frame does
    /// not carry is silent - the heights and objects of a plain core frame
    /// in a master set - and one the file has no place for is dropped.
    /// `fill` writes one channel of the frame into its stride of the
    /// interleaved samples, or leaves it silent.
    fn write_channels(
        &mut self,
        layout: &DtsLayout,
        sample_count: usize,
        mut fill: impl FnMut(FrameChannel, StepBy<IterMut<'_, i32>>),
    ) -> Result<()> {
        let Some(file) = &self.layout else {
            return Ok(());
        };
        let channel_count = file.channel_count();
        self.files.write_frames(sample_count, |interleaved| {
            interleaved.clear();
            interleaved.resize(sample_count * channel_count, 0);
            for (index, channel) in file.place(layout).enumerate() {
                let Some(channel) = channel else { continue };
                fill(
                    channel,
                    interleaved[index..].iter_mut().step_by(channel_count),
                );
            }
        })
    }

    fn warn_once(&mut self, presentation: Option<XPresentation>) {
        let Some(presentation) = presentation else {
            return;
        };
        if self.warned_presentations.contains(&presentation) {
            return;
        }
        self.warned_presentations.push(presentation);
        log::info!(
            "DTS:X spatial presentation: {presentation:?} ({} extension feeds, {})",
            presentation.feed_count(),
            match presentation.object_feeds().len() {
                0 => "fixed channels".to_string(),
                objects => format!("{objects} objects"),
            }
        );
        if presentation.is_experimental() {
            log::warn!(
                "DTS:X {presentation:?} is an experimental presentation: its feed identities rest \
                 on corpus evidence; positions and bed folds come from the stream's metadata"
            );
        }
    }

    /// The bed-fold plan for this frame, mirroring the realtime bridge: the
    /// frame's metadata when readable, the standard -3 dB height fold when a
    /// standard frame's matrix is unreadable, otherwise nothing is removed
    /// and every extension feed is muted so nothing plays twice.
    fn fold_plan(
        &mut self,
        presentation: Option<XPresentation>,
        metadata: Option<&XMetadata>,
    ) -> FoldPlan {
        const STANDARD_HEIGHT_GAIN: f32 = 23_170.0 / 32_768.0;
        match (presentation, metadata) {
            (Some(_), Some(metadata)) => FoldPlan::from_metadata(metadata),
            (Some(presentation), None) => {
                if !self.warned_unreadable_metadata {
                    self.warned_unreadable_metadata = true;
                    log::warn!(
                        "DTS:X {presentation:?} metadata unreadable: {}",
                        if presentation == XPresentation::Height {
                            "assuming the standard -3 dB height fold"
                        } else if self.estimate_folds {
                            "estimating the extension feeds' fold from the bed"
                        } else {
                            "keeping the bed as authored and muting the extension feeds"
                        }
                    );
                }
                if presentation == XPresentation::Height {
                    FoldPlan::standard_heights(STANDARD_HEIGHT_GAIN)
                } else {
                    FoldPlan::all_unknown(presentation.feed_count())
                }
            }
            (None, _) => FoldPlan::all_unknown(0),
        }
    }

    /// Interleave in the order the audio file declares: the bed in DAMF
    /// speaker order, then the objects. `layout.bed_sources` is what maps each
    /// declared position back to the decoded channel that carries it.
    fn write_hd_pcm(
        &mut self,
        frame: &HdFrame,
        active: &[usize],
        layout: &DtsLayout,
        plan: &FoldPlan,
        sample_count: usize,
    ) -> Result<()> {
        // A feed whose bed fold is not stated stays in the bed and is muted
        // on its own channel, exactly as the realtime bridge does.
        let feed = |feed: usize| -> Column<'_> {
            match frame.x_samples.get(feed) {
                Some(samples) if plan.source_is_known(feed) => Column::Plain(samples),
                _ => Column::Silent,
            }
        };
        // Channel by channel rather than sample by sample: each column's
        // source is resolved once, and the bed fold is removed over the
        // whole channel with the same per-sample arithmetic.
        let mut cleaned = Vec::new();
        self.write_channels(layout, sample_count, |channel, out| {
            let column = match channel {
                FrameChannel::Bed(BedSource::Speaker(position)) => active
                    .get(position)
                    .and_then(|&speaker| {
                        frame.samples[speaker]
                            .as_deref()
                            .map(|samples| Column::Bed(speaker, samples))
                    })
                    .unwrap_or(Column::Silent),
                FrameChannel::Bed(BedSource::Feed(index)) | FrameChannel::Object(index) => {
                    feed(index)
                }
            };
            let samples = match column {
                Column::Silent => return,
                Column::Plain(samples) => samples,
                Column::Bed(speaker, bed) => {
                    cleaned.resize(bed.len(), 0.0);
                    plan.clean_channel(speaker, bed, &frame.x_samples, &mut cleaned);
                    &cleaned[..]
                }
            };
            write_plane(out, samples);
        })
    }

    /// Report the channels of a frame no output has a name for: once, and
    /// again for a frame that loses more.
    fn warn_dropped_channels(&mut self, dropped: usize) {
        if dropped <= self.warned_dropped_channels {
            return;
        }
        self.warned_dropped_channels = dropped;
        log::warn!(
            "{dropped} decoded channel(s) are for a speaker the output has no name for: dropped"
        );
    }

    /// Same contract as `write_hd_pcm`: declared order, not decoder order. The
    /// core decoder hands back fullband channels then LFE, so LFE's source
    /// index is one past the last fullband channel.
    fn write_core_pcm(
        &mut self,
        core: &CorePcmFrame,
        layout: &DtsLayout,
        sample_count: usize,
    ) -> Result<()> {
        self.write_channels(layout, sample_count, |channel, out| {
            let FrameChannel::Bed(BedSource::Speaker(position)) = channel else {
                return; // a core frame has no extension feeds and no objects
            };
            let samples = core
                .fullband_channels
                .get(position)
                .or(core.lfe_channel.as_ref());
            if let Some(samples) = samples {
                write_plane(out, samples);
            }
        })
    }

    /// Append the object positions of a frame of `layout` to the metadata
    /// file, as far as the objects of the master set go: an object the audio
    /// file has no channel for gets no event either.
    ///
    /// The rear centre is the object after them, so it is only stated by a
    /// frame that states them all: any other would give its position to the
    /// first one it lacks. It never moves, and the frame the master set was
    /// opened for has stated it.
    fn write_frame_metadata(
        &mut self,
        layout: &DtsLayout,
        sample_rate: u32,
        base_path: &Option<PathBuf>,
    ) -> Result<()> {
        let Some(base_path) = base_path else {
            return Ok(());
        };
        let (object_count, has_rear_centre) = self.layout.as_ref().map_or((0, false), |file| {
            (file.object_count(), file.has_rear_centre())
        });
        let mut placed = layout.clone();
        placed.objects.truncate(object_count);
        placed.object_sources.truncate(object_count);
        if !has_rear_centre || placed.objects.len() < object_count {
            placed.rear_centre = None;
        }
        let oamd = convert_dts(&placed);
        let events = Configuration::with_oamd_payload(&oamd, sample_rate, self.decoded_samples)?;
        self.files
            .write_payload(events, base_path, EventDiff::Frame)
    }

    pub fn finalize(&mut self) -> Result<()> {
        self.files.finish()
    }
}

#[cfg(test)]
mod presentation_label_tests {
    use super::presentation_label;
    use dca::XPresentation;

    /// The DAMF label is the taxonomy prefix over the presentation's own
    /// layout name, so the ranker's classification and a display label
    /// built from `layout_label` name the same thing.
    #[test]
    fn damf_label_is_the_layout_label_under_the_taxonomy_prefix() {
        use XPresentation::*;
        for p in [
            Height, ObjectD0, ObjectsD1, ObjectsD3, ObjectsD4, ObjectsD0, ObjectOnly,
        ] {
            assert_eq!(presentation_label(p), format!("DTS:X-{}", p.layout_label()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::output::mono_path;
    use super::super::output::tests::{DESCRIBED, caf_layout};
    use super::*;
    use dca::{
        BedChannel, BedFold, PcmDecoder, REFERENCE_CHANNELS, SourceMetadata, SourceRole,
        SpatialChannel, SphericalPosition,
    };
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};
    use std::path::Path;

    /// One sample of a marked channel: channel `value` reads back as `value`.
    const MARK: i32 = 32_768;
    /// Sample frames in one frame of the fixture, and in every frame here.
    const UNIT: usize = 512;

    fn mark(value: i32) -> Vec<f32> {
        vec![value as f32 / 256.0; UNIT]
    }

    /// The first frame of the stereo fixture, decoded, with L = -21 and
    /// R = -22. The one frame here that came through the decoder; its header
    /// is what the other core frames are patched onto.
    fn stereo() -> PcmPushResult {
        let stream = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/dts_core_tone_10f.dts"
        ))
        .unwrap();
        let mut push = PcmDecoder::new().push_access_unit(&stream[..428]).unwrap();
        assert_eq!(
            push.pcm.fullband_channel_order,
            [BedChannel::FrontLeft, BedChannel::FrontRight]
        );
        assert!(push.pcm.lfe_channel.is_none());
        assert_eq!(push.pcm.samples_per_channel(), UNIT);
        push.pcm.fullband_channels = vec![mark(-21), mark(-22)];
        push
    }

    /// A plain 5.1 core frame, in the decoder's order (C L R Ls Rs, LFE),
    /// each speaker marked with minus its place in a DAMF bed: L = -1,
    /// R = -2, C = -3, LFE = -4, Lss = -5, Rss = -6.
    fn core51() -> PcmPushResult {
        let mut push = stereo();
        use BedChannel::*;
        push.pcm.fullband_channel_order =
            vec![Center, FrontLeft, FrontRight, SurroundLeft, SurroundRight];
        push.pcm.fullband_channels = [-3, -1, -2, -5, -6].map(mark).to_vec();
        push.pcm.lfe_channel = Some(mark(-4));
        push
    }

    /// A DTS-HD frame with the bed speakers `C L R Lss Rss LFE [Lrs Rrs]`
    /// (DCA indices 0-5, 7, 8) marked with `base` plus their place in a DAMF
    /// bed (L first), and the extension feeds marked as given.
    fn hd(base: i32, with_backs: bool, feeds: &[i32]) -> Box<HdFrame> {
        let speaker = |place: i32| Some(mark(base + place));
        let mut samples = vec![
            speaker(3),
            speaker(1),
            speaker(2),
            speaker(5),
            speaker(6),
            speaker(4),
        ];
        if with_backs {
            samples.extend([None, speaker(7), speaker(8)]);
        }
        Box::new(HdFrame {
            sample_rate: 48_000,
            samples,
            x_samples: feeds.iter().map(|&value| mark(value)).collect(),
            ..HdFrame::default()
        })
    }

    /// Metadata for `count` feeds, the first `objects` of them objects at a
    /// position off the origin, none folded into the bed - so every feed is
    /// written as it is.
    fn metadata(count: usize, objects: usize) -> XMetadata {
        let sources: Vec<SourceMetadata> = (0..count)
            .map(|feed| SourceMetadata {
                role: if feed < objects {
                    SourceRole::Object {
                        position: SphericalPosition {
                            azimuth_half_degrees: 60,
                            elevation_half_degrees: 30,
                            distance_64ths: 64,
                        },
                        centre_height_alternative: false,
                    }
                } else {
                    SourceRole::Height(SpatialChannel::TopFrontLeft)
                },
                fold: BedFold::Known([0.0; REFERENCE_CHANNELS]),
            })
            .collect();
        XMetadata::from_sources(&sources).unwrap()
    }

    /// A DTS:X 7.1.4+5 frame: bed 1-8, objects 101-105, heights 9-12.
    fn x() -> DtsFrameMessage {
        DtsFrameMessage::Hd {
            frame: hd(0, true, &[101, 102, 103, 104, 105, 9, 10, 11, 12]),
            presentation: Some(XPresentation::ObjectsD4),
            metadata: Some(metadata(9, 5)),
        }
    }

    /// A lossless 7.1 frame without a spatial extension: bed 31-38.
    fn hd71() -> DtsFrameMessage {
        DtsFrameMessage::Hd {
            frame: hd(30, true, &[]),
            presentation: None,
            metadata: None,
        }
    }

    /// A DTS:X 5.1+1 frame: bed 51-56, one object 201.
    fn imax() -> DtsFrameMessage {
        DtsFrameMessage::Hd {
            frame: hd(50, false, &[201]),
            presentation: Some(XPresentation::ObjectOnly),
            metadata: Some(metadata(1, 1)),
        }
    }

    /// An unfolded Auro-3D frame: 5.1, the four corner heights (1-10 in
    /// DAMF bed order) and the top, which becomes the object 101.
    fn auro() -> DtsFrameMessage {
        let streams: Vec<auro::StreamId> = [0, 1, 2, 3, 4, 5, 9, 10, 13, 14, 12]
            .into_iter()
            .map(auro::StreamId)
            .collect();
        let row: Vec<i32> = AURO_UNIT.iter().map(|value| value * MARK).collect();
        DtsFrameMessage::AuroFrame(Box::new(AuroFrame {
            sample_rate: 48_000,
            streams,
            samples: row.repeat(UNIT),
        }))
    }

    fn core(push: PcmPushResult) -> DtsFrameMessage {
        DtsFrameMessage::Core(Box::new(push))
    }

    // What each frame holds in a 17-channel 7.1.4+5 file: the bed L R C LFE
    // Lss Rss Lrs Rrs Lfh Rfh Lrh Rrh, then the five objects.
    const X_UNIT: [i32; 17] = [
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 101, 102, 103, 104, 105,
    ];
    const CORE_IN_X: [i32; 17] = [-1, -2, -3, -4, -5, -6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    const HD71_IN_X: [i32; 17] = [31, 32, 33, 34, 35, 36, 37, 38, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    const IMAX_IN_X: [i32; 17] = [51, 52, 53, 54, 55, 56, 0, 0, 0, 0, 0, 0, 201, 0, 0, 0, 0];
    const CORE_UNIT: [i32; 6] = [-1, -2, -3, -4, -5, -6];
    const AURO_UNIT: [i32; 11] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 101];

    /// An empty directory of this test's own, and the output base path in it.
    fn out_dir(test: &str) -> (PathBuf, Option<PathBuf>) {
        let dir = std::env::temp_dir().join(format!("harletty-dts-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Some(dir.join("out"));
        (dir, base)
    }

    fn run(
        handler: &mut DtsDecodeHandler,
        base: &Option<PathBuf>,
        format: AudioFormat,
        messages: Vec<DtsFrameMessage>,
    ) {
        for message in messages {
            handler
                .handle_message(message, base, format, false)
                .unwrap();
        }
        handler.finalize().unwrap();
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
        let samples = bytes
            .chunks_exact(3)
            .map(|b| sample(b, big_endian))
            .collect();
        (channels, samples)
    }

    fn read_raw(path: &Path, skip: usize) -> Vec<i32> {
        let bytes = std::fs::read(path).unwrap();
        assert_eq!((bytes.len() - skip) % 3, 0);
        bytes[skip..]
            .chunks_exact(3)
            .map(|b| sample(b, false))
            .collect()
    }

    /// Every sample frame of the file, checked against the frame it belongs
    /// to: `units[u]` is what each channel holds throughout frame `u`. One
    /// sample frame written with another channel count would shift every
    /// one after it.
    #[track_caller]
    fn assert_units(samples: &[i32], channels: usize, units: &[&[i32]]) {
        assert_eq!(
            samples.len(),
            units.len() * UNIT * channels,
            "{} frames of {channels} channels",
            units.len()
        );
        for (index, frame) in samples.chunks_exact(channels).enumerate() {
            let expected: Vec<i32> = units[index / UNIT].iter().map(|v| v * MARK).collect();
            assert_eq!(frame, expected, "sample frame {index}");
        }
    }

    const MASTER_SET: [&str; 3] = ["out.atmos", "out.atmos.audio", "out.atmos.metadata"];

    /// The bug this guards: a core frame and a lossless frame without the
    /// extension, written into a 17-channel master set with their own 6 and 8
    /// channels, after which nothing in the file is where it belongs.
    #[test]
    fn frames_without_the_extension_are_written_in_the_master_sets_layout() {
        let (dir, base) = out_dir("master-set");
        let mut handler = DtsDecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![x(), core(core51()), hd71(), x()],
        );
        let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
        assert_eq!(channels, 17);
        assert_units(&samples, 17, &[&X_UNIT, &CORE_IN_X, &HD71_IN_X, &X_UNIT]);
        assert_eq!(
            handler.final_channel_count, 17,
            "the file's, not the last frame's"
        );
        assert_eq!(handler.decoded_samples, 4 * UNIT as u64);
        assert_eq!(file_names(&dir), MASTER_SET);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A plain bed file keeps its layout too: a frame's channels go where
    /// their speakers are, whatever order its decoder listed them in, the
    /// speakers it lacks are silent, and the ones the file has no place for
    /// are dropped.
    #[test]
    fn a_bed_file_keeps_the_layout_it_was_opened_with() {
        let (dir, base) = out_dir("bed-51");
        let mut handler = DtsDecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![core(core51()), core(stereo()), hd71(), core(core51())],
        );
        let samples = read_raw(&dir.join("out.pcm"), 0);
        assert_units(
            &samples,
            6,
            &[
                &CORE_UNIT,
                &[-21, -22, 0, 0, 0, 0],
                &[31, 32, 33, 34, 35, 36],
                &CORE_UNIT,
            ],
        );
        assert_eq!(handler.final_channel_count, 6);
        assert_eq!(file_names(&dir), ["out.pcm"]);
        std::fs::remove_dir_all(&dir).unwrap();

        // The other way round the file is stereo and stays stereo.
        let (dir, base) = out_dir("bed-stereo");
        let mut handler = DtsDecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![core(stereo()), core(core51()), hd71()],
        );
        let samples = read_raw(&dir.join("out.pcm"), 0);
        assert_units(&samples, 2, &[&[-21, -22], &[-1, -2], &[31, 32]]);
        assert_eq!(handler.final_channel_count, 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The mirror case: the stream starts without a spatial extension, the
    /// audio file is opened as the plain bed that was asked for, and then a
    /// DTS:X frame arrives. The bed already written moves into the master
    /// set, and the events start where the objects do.
    #[test]
    fn a_bed_file_is_rewritten_as_a_master_set_on_the_first_spatial_frame() {
        for (format, bed_file) in [
            (AudioFormat::Pcm, "out.pcm"),
            (AudioFormat::Caf, "out.caf"),
            (AudioFormat::W64, "out.wav"),
        ] {
            let (dir, base) = out_dir(&format!("promoted-{bed_file}"));
            let mut handler = DtsDecodeHandler::default();
            for message in [core(core51()), hd71()] {
                handler
                    .handle_message(message, &base, format, false)
                    .unwrap();
            }
            assert_eq!(
                file_names(&dir),
                [bed_file],
                "{format:?}: a plain bed so far"
            );
            assert_eq!(handler.final_channel_count, 6);

            run(&mut handler, &base, format, vec![x()]);
            let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
            assert_eq!(channels, 17, "{format:?}");
            let mut hd71_in_51 = [0; 17];
            hd71_in_51[..6].copy_from_slice(&HD71_IN_X[..6]);
            assert_units(&samples, 17, &[&CORE_IN_X, &hd71_in_51, &X_UNIT]);
            assert_eq!(handler.final_channel_count, 17);
            assert_eq!(
                file_names(&dir),
                MASTER_SET,
                "{format:?}: the bed file is gone, and no temporary is left"
            );
            let metadata = std::fs::read_to_string(dir.join("out.atmos.metadata")).unwrap();
            assert!(
                metadata.contains(&format!("samplePos: {}", 2 * UNIT)),
                "{format:?}: the objects begin after the bed frames:\n{metadata}"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Objects are placed by rank: a frame with fewer than the file has
    /// leaves the rest silent, one with more has the extra dropped - and
    /// gets no event for it, since the master set does not name it. The
    /// metadata is the same whether or not audio is written.
    #[test]
    fn objects_are_placed_by_rank_and_the_events_name_only_the_files() {
        let (dir, base) = out_dir("objects-fewer");
        let mut handler = DtsDecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![x(), imax(), x()],
        );
        let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
        assert_eq!(channels, 17);
        assert_units(&samples, 17, &[&X_UNIT, &IMAX_IN_X, &X_UNIT]);
        assert_eq!(file_names(&dir), MASTER_SET);
        std::fs::remove_dir_all(&dir).unwrap();

        let (dir, base) = out_dir("objects-more");
        let mut handler = DtsDecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![imax(), x(), imax()],
        );
        let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
        assert_eq!(channels, 7);
        let imax_unit = [51, 52, 53, 54, 55, 56, 201];
        assert_units(
            &samples,
            7,
            &[&imax_unit, &[1, 2, 3, 4, 5, 6, 101], &imax_unit],
        );
        assert_eq!(handler.final_channel_count, 7);
        let metadata = std::fs::read_to_string(dir.join("out.atmos.metadata")).unwrap();
        assert!(metadata.contains("ID: 10"), "{metadata}");
        assert!(!metadata.contains("ID: 11"), "{metadata}");

        let (silent_dir, silent_base) = out_dir("objects-more-no-audio");
        let mut no_audio = DtsDecodeHandler::default();
        for message in [imax(), x(), imax()] {
            no_audio
                .handle_message(message, &silent_base, AudioFormat::Pcm, true)
                .unwrap();
        }
        no_audio.finalize().unwrap();
        assert_eq!(file_names(&silent_dir), ["out.atmos", "out.atmos.metadata"]);
        assert_eq!(
            std::fs::read_to_string(silent_dir.join("out.atmos.metadata")).unwrap(),
            metadata
        );
        assert_eq!(no_audio.decoded_samples, handler.decoded_samples);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&silent_dir).unwrap();
    }

    /// An unfolded Auro-3D stream is a master set from its first frame; a
    /// core frame that falls back inside it is its bed, in place.
    #[test]
    fn a_core_frame_in_an_unfolded_auro_stream_is_written_in_its_layout() {
        let (dir, base) = out_dir("auro");
        let mut handler = DtsDecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![auro(), core(core51()), auro()],
        );
        let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
        assert_eq!(channels, 11);
        let core_in_auro = [-1, -2, -3, -4, -5, -6, 0, 0, 0, 0, 0];
        assert_units(&samples, 11, &[&AURO_UNIT, &core_in_auro, &AURO_UNIT]);
        assert_eq!(handler.final_channel_count, 11);
        assert_eq!(file_names(&dir), MASTER_SET);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The mono set refuses a write of another channel count outright, so a
    /// core frame in a DTS:X stream used to end the decode. Here the files
    /// stay in lockstep, through the rewrite as well.
    #[test]
    fn mono_files_keep_one_layout() {
        let (dir, base) = out_dir("mono");
        let prefix = dir.join("ch");
        let mut handler = DtsDecodeHandler::default();
        handler.mono_prefix = Some(prefix.clone());
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![core(core51()), x(), core(core51()), hd71(), x()],
        );
        let units = [&CORE_IN_X, &X_UNIT, &CORE_IN_X, &HD71_IN_X, &X_UNIT];
        for channel in 0..17 {
            let samples = read_raw(&mono_path(&prefix, channel), 44);
            let expected: Vec<&[i32]> = units.iter().map(|unit| &unit[channel..=channel]).collect();
            assert_units(&samples, 1, &expected);
        }
        let mut expected_files: Vec<String> = (0..17).map(|n| format!("ch_{n}.wav")).collect();
        expected_files.extend(["out.atmos".into(), "out.atmos.metadata".into()]);
        expected_files.sort();
        assert_eq!(file_names(&dir), expected_files);
        assert_eq!(handler.final_channel_count, 17);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The rear centre in the frames below, -99 in a core frame. The other
    /// channels are marked as everywhere here.
    const CB: i32 = 99;

    /// A 4.0 core frame (3/1): C L R, then the rear centre.
    fn core40() -> DtsFrameMessage {
        let mut push = stereo();
        use BedChannel::*;
        push.pcm.fullband_channel_order = vec![Center, FrontLeft, FrontRight, RearCenter];
        push.pcm.fullband_channels = [-3, -1, -2, -CB].map(mark).to_vec();
        core(push)
    }

    /// Give a DTS-HD frame a rear centre.
    fn with_rear_centre(mut frame: Box<HdFrame>) -> Box<HdFrame> {
        frame.samples.resize(frame.samples.len().max(7), None);
        frame.samples[6] = Some(mark(CB));
        frame
    }

    fn hd_plain(frame: Box<HdFrame>) -> DtsFrameMessage {
        DtsFrameMessage::Hd {
            frame,
            presentation: None,
            metadata: None,
        }
    }

    /// A lossless 6.1 frame without a spatial extension: 5.1 as 1-6.
    fn hd61() -> DtsFrameMessage {
        hd_plain(with_rear_centre(hd(0, false, &[])))
    }

    /// The 7.1.4+5 frame of [`x`] over a 6.1 bed.
    fn x61() -> DtsFrameMessage {
        DtsFrameMessage::Hd {
            frame: with_rear_centre(hd(0, false, &[101, 102, 103, 104, 105, 9, 10, 11, 12])),
            presentation: Some(XPresentation::ObjectsD4),
            metadata: Some(metadata(9, 5)),
        }
    }

    // What each frame holds in the file `x61` opens: 5.1 and the heights, the
    // five objects, then the rear centre as one more.
    const X61_UNIT: [i32; 16] = [1, 2, 3, 4, 5, 6, 9, 10, 11, 12, 101, 102, 103, 104, 105, CB];
    const HD61_IN_X61: [i32; 16] = [1, 2, 3, 4, 5, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, CB];
    const CORE_IN_X61: [i32; 16] = [-1, -2, -3, -4, -5, -6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    /// The channel count of a Wave64 file, its channel mask if it has one,
    /// and its samples.
    fn read_w64(path: &Path) -> (usize, Option<u32>, Vec<i32>) {
        let bytes = std::fs::read(path).unwrap();
        let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        let (mask, data) = match u16_at(64) {
            1 => (None, 104),
            0xFFFE => {
                let mask = u32::from_le_bytes(bytes[84..88].try_into().unwrap());
                (Some(mask), 128)
            }
            tag => panic!("format tag {tag:#x}"),
        };
        (u16_at(66).into(), mask, read_raw(path, data))
    }

    /// A stream of `frame`s, written as each kind of plain file: `unit` in
    /// file order for all but the Wave64 one, `wav_unit` in that. A CAF
    /// layout tag of 0 is one described channel by channel.
    #[track_caller]
    fn check_plain_files(
        name: &str,
        frame: fn() -> DtsFrameMessage,
        unit: &[i32],
        caf_tag: u32,
        wav_unit: &[i32],
        wav_mask: Option<u32>,
    ) {
        let decode = |format, mono: bool| {
            let (dir, base) = out_dir(&format!("plain-{name}"));
            let mut handler = DtsDecodeHandler::default();
            handler.mono_prefix = mono.then(|| dir.join("ch"));
            run(&mut handler, &base, format, vec![frame(), frame()]);
            assert_eq!(handler.final_channel_count, unit.len(), "{name}");
            assert!(!handler.has_spatial);
            dir
        };
        let count = unit.len();

        let dir = decode(AudioFormat::Caf, false);
        let (channels, samples) = read_caf(&dir.join("out.caf"));
        assert_eq!(channels, count, "{name}: CAF");
        assert_units(&samples, count, &[unit, unit]);
        let (tag, _) = caf_layout(&dir.join("out.caf")).unwrap();
        assert_eq!(tag, caf_tag, "{name}");
        assert_eq!(file_names(&dir), ["out.caf"]);
        std::fs::remove_dir_all(&dir).unwrap();

        let dir = decode(AudioFormat::Pcm, false);
        assert_units(&read_raw(&dir.join("out.pcm"), 0), count, &[unit, unit]);
        std::fs::remove_dir_all(&dir).unwrap();

        let dir = decode(AudioFormat::W64, false);
        let (channels, mask, samples) = read_w64(&dir.join("out.wav"));
        assert_eq!((channels, mask), (count, wav_mask), "{name}: Wave64");
        assert_units(&samples, count, &[wav_unit, wav_unit]);
        std::fs::remove_dir_all(&dir).unwrap();

        // Numbered alike whatever the format asked for: a mono file has no
        // mask to follow.
        for format in [AudioFormat::Caf, AudioFormat::W64] {
            let dir = decode(format, true);
            assert_eq!(file_names(&dir).len(), count, "{name}: mono");
            for (channel, value) in unit.iter().enumerate() {
                let samples = read_raw(&mono_path(&dir.join("ch"), channel), 44);
                assert_units(&samples, 1, &[&[*value], &[*value]]);
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Every decoded channel is in a plain file, the rear centre under its
    /// own name: it used to be left out of all of them.
    #[test]
    fn a_plain_file_has_the_rear_centre() {
        let unit = [-1, -2, -3, -CB];
        check_plain_files(
            "core-40",
            core40,
            &unit,
            (115 << 16) | 4,
            &unit,
            Some(0x107),
        );

        // MPEG 6.1 A has the rear centre last; the bit of a mask is before
        // those of the side pair.
        check_plain_files(
            "hd-61",
            hd61,
            &[1, 2, 3, 4, 5, 6, CB],
            (125 << 16) | 7,
            &[1, 2, 3, 4, CB, 5, 6],
            Some(0x70F),
        );

        // With a side and a back pair no tag names the layout.
        check_plain_files(
            "hd-81",
            || hd_plain(with_rear_centre(hd(0, true, &[]))),
            &[1, 2, 3, 4, 5, 6, 7, 8, CB],
            0,
            &[1, 2, 3, 4, 7, 8, CB, 5, 6],
            Some(0x73F),
        );

        // 2/1: three channels, which a count alone would name L R C.
        check_plain_files(
            "core-21",
            || {
                let mut push = stereo();
                push.pcm.fullband_channel_order.push(BedChannel::RearCenter);
                push.pcm.fullband_channels.push(mark(-CB));
                core(push)
            },
            &[-21, -22, -CB],
            0,
            &[-21, -22, -CB],
            Some(0x103),
        );
    }

    /// The other layouts are written as before: the same order everywhere,
    /// the plain PCM header in a Wave64 file, the CAF tag of their count.
    #[test]
    fn a_plain_file_without_a_rear_centre_is_unchanged() {
        check_plain_files(
            "stereo",
            || core(stereo()),
            &[-21, -22],
            (101 << 16) | 2,
            &[-21, -22],
            None,
        );
        check_plain_files(
            "core-51",
            || core(core51()),
            &CORE_UNIT,
            (121 << 16) | 6,
            &CORE_UNIT,
            None,
        );
        let hd71_unit = &HD71_IN_X[..8];
        check_plain_files("hd-71", hd71, hd71_unit, (128 << 16) | 8, hd71_unit, None);
    }

    /// A frame of the stereo core with another channel after its two.
    fn core_with(order: Option<BedChannel>, lfe: bool) -> DtsFrameMessage {
        let mut push = stereo();
        if let Some(channel) = order {
            push.pcm.fullband_channel_order.push(channel);
            push.pcm.fullband_channels.push(mark(-23));
        }
        push.pcm.lfe_channel = lfe.then(|| mark(-24));
        core(push)
    }

    /// The CAF file names the speakers its channels are, not the ones a file
    /// with that many usually has: a 2.1 is not L R C. The Wave64 header, which
    /// has no mask here, and the order everywhere are as they were.
    #[test]
    fn a_plain_file_is_named_from_its_speakers() {
        check_plain_files(
            "core-21",
            || core_with(None, true),
            &[-21, -22, -24],
            DESCRIBED,
            &[-21, -22, -24],
            None,
        );
        check_plain_files(
            "core-30",
            || core_with(Some(BedChannel::Center), false),
            &[-21, -22, -23],
            (113 << 16) | 3,
            &[-21, -22, -23],
            None,
        );
        check_plain_files(
            "core-31",
            || core_with(Some(BedChannel::Center), true),
            &[-21, -22, -23, -24],
            DESCRIBED,
            &[-21, -22, -23, -24],
            None,
        );

        for (frame, labels) in [
            (core_with(None, true), vec![1, 2, 4]),
            (core_with(Some(BedChannel::Center), true), vec![1, 2, 3, 4]),
        ] {
            let (dir, base) = out_dir("named");
            let mut handler = DtsDecodeHandler::default();
            run(&mut handler, &base, AudioFormat::Caf, vec![frame]);
            assert_eq!(caf_layout(&dir.join("out.caf")), Some((DESCRIBED, labels)));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A master set whose channels are not all speakers states no layout,
    /// however usual their number: a 5.1 bed, an object and a rear centre, which
    /// is one too, are not a 7.1.
    /// One that is a bed alone still does.
    #[test]
    fn a_master_set_with_objects_states_no_channel_layout() {
        let imax61 = || DtsFrameMessage::Hd {
            frame: with_rear_centre(hd(50, false, &[201])),
            presentation: Some(XPresentation::ObjectOnly),
            metadata: Some(metadata(1, 1)),
        };
        let auro = |streams: &[u8]| {
            DtsFrameMessage::AuroFrame(Box::new(AuroFrame {
                sample_rate: 48_000,
                streams: streams.iter().copied().map(auro::StreamId).collect(),
                samples: vec![MARK; streams.len() * UNIT],
            }))
        };
        for (name, frames, channels, layout) in [
            ("61-1", vec![imax61()], 8, None),
            // Rewritten from the plain file the stream starts as.
            ("rewritten", vec![core(core51()), imax61()], 8, None),
            ("51-1", vec![imax()], 7, None),
            ("auro-60", vec![auro(&[0, 1, 2, 4, 5, 6])], 6, None),
            (
                "auro-51",
                vec![auro(&[0, 1, 2, 3, 4, 5])],
                6,
                Some((121 << 16) | 6),
            ),
            // More channels than any usual layout: never stated.
            ("714", vec![x()], 17, None),
        ] {
            let (dir, base) = out_dir(&format!("master-layout-{name}"));
            let mut handler = DtsDecodeHandler::default();
            run(&mut handler, &base, AudioFormat::Caf, frames);
            let path = dir.join("out.atmos.audio");
            assert_eq!(read_caf(&path).0, channels, "{name}");
            assert_eq!(caf_layout(&path).map(|(tag, _)| tag), layout, "{name}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// The metadata a master set of these frames gets.
    fn metadata_of(test: &str, messages: Vec<DtsFrameMessage>) -> String {
        let (dir, base) = out_dir(test);
        let mut handler = DtsDecodeHandler::default();
        run(&mut handler, &base, AudioFormat::Caf, messages);
        let metadata = std::fs::read_to_string(dir.join("out.atmos.metadata")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        metadata
    }

    /// The object with this ID as the header declares it and as the events
    /// place it.
    fn object_position(dir: &Path, id: u32) -> Option<String> {
        let header = std::fs::read_to_string(dir.join("out.atmos")).unwrap();
        let line = format!("- ID: {id}");
        header.lines().find(|l| l.trim() == line)?;
        let events = std::fs::read_to_string(dir.join("out.atmos.metadata")).unwrap();
        let mut event = events.lines().skip_while(|l| l.trim() != line);
        event
            .find_map(|l| l.trim().strip_prefix("pos: "))
            .map(str::to_owned)
    }

    /// In a master set the rear centre is the object after the others, behind
    /// the listener. It has its place by name: a frame without the extension
    /// has a rear centre and no other object, and by rank would put it, sound
    /// and position, in the place of the first one.
    #[test]
    fn a_master_set_has_the_rear_centre_as_a_static_object() {
        let (dir, base) = out_dir("master-61");
        let mut handler = DtsDecodeHandler::default();
        let messages = || vec![x61(), hd61(), core(core51()), core40(), x61()];
        run(&mut handler, &base, AudioFormat::Caf, messages());
        let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
        assert_eq!(channels, 16);
        let mut core40_in_x61 = [0; 16];
        core40_in_x61[..3].copy_from_slice(&[-1, -2, -3]);
        core40_in_x61[15] = -CB;
        assert_units(
            &samples,
            16,
            &[
                &X61_UNIT,
                &HD61_IN_X61,
                &CORE_IN_X61,
                &core40_in_x61,
                &X61_UNIT,
            ],
        );
        assert_eq!(object_position(&dir, 15).as_deref(), Some("[0, -1, 0]"));
        assert_eq!(object_position(&dir, 16), None);
        assert_eq!(file_names(&dir), MASTER_SET);
        std::fs::remove_dir_all(&dir).unwrap();

        // Nothing moves, so the frames after the first state nothing.
        assert_eq!(
            metadata_of("master-61-all", messages()),
            metadata_of("master-61-first", vec![x61()])
        );
    }

    /// The same for an unfolded Auro-3D stream, here 6.1 with four heights
    /// and the top, and a plain 6.0, where it is the only object.
    #[test]
    fn an_unfolded_auro_stream_keeps_its_rear_centre() {
        let frame = |streams: &[u8], row: &[i32]| {
            let row: Vec<i32> = row.iter().map(|value| value * MARK).collect();
            DtsFrameMessage::AuroFrame(Box::new(AuroFrame {
                sample_rate: 48_000,
                streams: streams.iter().copied().map(auro::StreamId).collect(),
                samples: row.repeat(UNIT),
            }))
        };
        let full = (
            [0, 1, 2, 3, 4, 5, 6, 9, 10, 13, 14, 12].as_slice(),
            [1, 2, 3, 4, 5, 6, CB, 7, 8, 9, 10, 101].as_slice(),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 101, CB].as_slice(),
            11,
        );
        let six = (
            [0, 1, 2, 4, 5, 6].as_slice(),
            [1, 2, 3, 5, 6, CB].as_slice(),
            [1, 2, 3, 5, 6, CB].as_slice(),
            10,
        );
        for (streams, row, unit, id) in [full, six] {
            let (dir, base) = out_dir(&format!("auro-{id}"));
            let mut handler = DtsDecodeHandler::default();
            run(
                &mut handler,
                &base,
                AudioFormat::Caf,
                vec![frame(streams, row), frame(streams, row)],
            );
            let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
            assert_eq!(channels, unit.len());
            assert_units(&samples, unit.len(), &[unit, unit]);
            assert_eq!(object_position(&dir, id).as_deref(), Some("[0, -1, 0]"));
            assert_eq!(object_position(&dir, id + 1), None);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A plain file with a rear centre that becomes a master set hands it
    /// over with the rest, from wherever its own order had it.
    #[test]
    fn a_rewritten_bed_file_keeps_its_rear_centre() {
        for format in [AudioFormat::Pcm, AudioFormat::Caf, AudioFormat::W64] {
            let (dir, base) = out_dir("promoted-61");
            let mut handler = DtsDecodeHandler::default();
            run(&mut handler, &base, format, vec![hd61(), x61()]);
            let (channels, samples) = read_caf(&dir.join("out.atmos.audio"));
            assert_eq!(channels, 16, "{format:?}");
            assert_units(&samples, 16, &[&HD61_IN_X61, &X61_UNIT]);
            assert_eq!(file_names(&dir), MASTER_SET, "{format:?}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A file opened without a rear centre has no place for one, and says so,
    /// also when it is all that differs.
    #[test]
    fn a_rear_centre_the_file_has_no_place_for_is_reported() {
        let (dir, base) = out_dir("late-rear-centre");
        let mut handler = DtsDecodeHandler::default();
        run(
            &mut handler,
            &base,
            AudioFormat::Pcm,
            vec![core(core51()), core40()],
        );
        assert_eq!(handler.warned_unplaced_channels, 1);
        assert!(handler.off_layout);
        let samples = read_raw(&dir.join("out.pcm"), 0);
        assert_units(&samples, 6, &[&CORE_UNIT, &[-1, -2, -3, 0, 0, 0]]);
        std::fs::remove_dir_all(&dir).unwrap();

        // Again when a later frame loses more.
        let mut handler = DtsDecodeHandler::default();
        let messages = vec![core(stereo()), core40(), hd61()];
        run(&mut handler, &None, AudioFormat::Pcm, messages);
        assert_eq!(handler.warned_unplaced_channels, 5);

        // Nor has a master set, which gets no event for an object it does not
        // declare. One of a fixed bed declares none, and the first objects a
        // later frame states would all be written.
        let fixed = |frame| DtsFrameMessage::Hd {
            frame,
            presentation: Some(XPresentation::Height),
            metadata: Some(metadata(4, 0)),
        };
        let bed = || hd(0, false, &[9, 10, 11, 12]);
        let late = vec![fixed(bed()), fixed(with_rear_centre(bed()))];
        let events = metadata_of("late-rear-centre-object", late);
        assert!(!events.contains("ID:"), "{events}");
    }

    /// A channel past the 7.1 set is still lost, and always reported: also
    /// when the feeds of an extension bring the total back up. The rear
    /// centre is not one of them.
    #[test]
    fn a_dropped_channel_is_reported_whatever_the_totals() {
        let dropped = |messages: Vec<DtsFrameMessage>| {
            let mut handler = DtsDecodeHandler::default();
            run(&mut handler, &None, AudioFormat::Caf, messages);
            handler.warned_dropped_channels
        };
        assert_eq!(dropped(vec![hd61(), core40(), x61(), auro()]), 0);

        let past = |mut frame: Box<HdFrame>, count: usize| {
            frame.samples.resize(11, None);
            frame.samples.extend(vec![Some(mark(0)); count]);
            frame
        };
        let spatial = |count| DtsFrameMessage::Hd {
            frame: past(hd(0, true, &[9, 10, 11, 12]), count),
            presentation: Some(XPresentation::Height),
            metadata: Some(metadata(4, 0)),
        };
        assert_eq!(dropped(vec![spatial(1)]), 1);
        assert_eq!(dropped(vec![spatial(1), spatial(2), spatial(1)]), 2);
        assert_eq!(dropped(vec![hd_plain(past(hd(0, true, &[]), 1))]), 1);

        // Every channel a core frame names has a place, but only one of each.
        let mut push = stereo();
        push.pcm.fullband_channel_order = vec![BedChannel::RearCenter; 2];
        assert_eq!(dropped(vec![core(push)]), 1);
    }
}
