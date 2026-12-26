//! IAMF (AOMedia Immersive Audio Model and Formats) input: a standalone OBU
//! stream — an IA sequence header, its descriptors, then temporal units — read
//! in arbitrary chunks and decoded through iamf-rs.
//!
//! The sibling of `bridge-family-iamf`, which does the same job for the
//! realtime path, and the reference for what is done here: the same framing
//! (`decode_session::iamf`, shared by both), the same decoder settings
//! (objects handed out rather than rendered, every other element rendered to
//! BS.2051 System J), the same coordinate conventions.
//!
//! Temporal delimiters are optional in IAMF and nothing here relies on them:
//! a stream read back from Matroska carries none, and the decoder finds the
//! unit boundaries from the audio frames themselves.

use anyhow::{Result, anyhow, bail};
use decode_session::iamf::{
    CodedPosition, MAX_DESCRIPTOR_BYTES, ObuKind, PositionRounding, ambisonics_name, frame_obu,
    layer_name, obu_kind,
};
use iamf_codecs::DefaultFactory;
use iamf_dec::MatrixLayout;
use iamf_dec::layout::{SoundSystem, expanded_info, loudspeaker_info};
use iamf_dec::position::ObjectPosition;
use iamf_dec::presentation::Descriptors;
use iamf_dec::reconstruct::Reconstructed;
use iamf_dec::stream::{DecodedObject, OutputSampleType, StreamDecoder, StreamSettings};
use iamf_dec::{CodecFactory, DecodeError, DecodedFrame, SubstreamDecoder};
use iamf_obu::descriptors::{AudioElementConfig, CodecConfig, CodecId};
use std::cell::Cell;
use std::panic::{self, AssertUnwindSafe, catch_unwind};
use std::sync::Once;

use crate::codec_probe::iamf_profile_name as profile_name;

/// The codecs, a decoder that panics on a damaged packet refusing it instead:
/// the FLAC one does on a frame longer, or of more channels, than announced.
pub struct Codecs;

impl CodecFactory for Codecs {
    fn supports(&self, config: &CodecConfig) -> bool {
        DefaultFactory.supports(config)
    }

    fn create(
        &self,
        config: &CodecConfig,
        channels: u8,
    ) -> Result<Box<dyn SubstreamDecoder>, DecodeError> {
        Ok(Box::new(Guarded {
            decoder: DefaultFactory.create(config, channels)?,
            config: config.clone(),
            channels,
        }))
    }
}

struct Guarded {
    decoder: Box<dyn SubstreamDecoder>,
    config: CodecConfig,
    channels: u8,
}

impl SubstreamDecoder for Guarded {
    fn decode(&mut self, packet: &[u8], out: &mut DecodedFrame) -> Result<(), DecodeError> {
        catch_quietly(|| self.decoder.decode(packet, out)).unwrap_or_else(|_| {
            // Neither is to be trusted any more.
            *out = DecodedFrame::default();
            self.decoder = DefaultFactory.create(&self.config, self.channels)?;
            let refused = "the decoder panicked on it".to_owned();
            Err(DecodeError::CorruptPacket(refused))
        })
    }

    fn reset(&mut self) {
        self.decoder.reset();
    }
}

thread_local! {
    /// A panic of this thread is caught and told as a damaged packet.
    static HUSHED: Cell<bool> = const { Cell::new(false) };
}

/// [`catch_unwind`] without the panic report on stderr, which would read as a
/// crash of a decode that goes on. Every other panic is reported as before.
fn catch_quietly<T>(f: impl FnOnce() -> T) -> std::thread::Result<T> {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let report = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if !HUSHED.get() {
                report(info);
            }
        }));
    });
    let before = HUSHED.replace(true);
    let result = catch_unwind(AssertUnwindSafe(f));
    HUSHED.set(before);
    result
}

/// The layout every non-object element is rendered to.
const OUTPUT_LAYOUT: SoundSystem = SoundSystem::J;

/// System J's channels in the decoder's IAMF order: L, R, C, LFE, Lss, Rss,
/// Lrs, Rrs, Ltf, Rtf, Ltb, Rtb.
pub const BED_CHANNELS: usize = 12;

/// Index of the LFE among [`BED_CHANNELS`].
const BED_LFE: usize = 3;

/// Samples between two object positions: the decoder evaluates each object's
/// animated position this often (5.3 ms at 48 kHz).
pub const POSITION_INTERVAL: u32 = 256;

/// One IA sequence as the decoder will hand it out.
#[derive(Clone, Debug, PartialEq)]
pub struct Sequence {
    /// `primary_profile` and `additional_profile` of the sequence header.
    pub primary_profile: u8,
    pub additional_profile: u8,
    /// The codec of the first codec config: `FLAC`, `Opus`, `AAC`, `PCM`.
    pub codec: &'static str,
    /// The mix presentation decoded.
    pub mix_id: u32,
    /// Audio elements of that mix.
    pub elements: usize,
    /// Objects it hands out per temporal unit (IAMF v2.0), in mix order.
    pub objects: usize,
    /// Indices in [`BED_CHANNELS`] of the System J channels the mix's other
    /// elements render into, ascending: what the master set's bed holds.
    /// Empty when the mix has nothing but objects.
    pub bed: Vec<usize>,
    /// From the codec config; 0 when it only shows once a frame decodes
    /// (AAC).
    pub sample_rate: u32,
    /// `IAMF (FLAC) LFE + 11 objects`, for the log.
    pub description: String,
}

/// One decoded temporal unit, as the decoder left it.
pub struct Unit<'a> {
    /// The rendered bed, interleaved in System J's [`BED_CHANNELS`]; `None`
    /// when the mix has nothing but objects.
    pub bed: Option<&'a [f32]>,
    /// The objects, in mix order: mono samples, positions at sample offsets
    /// into them every [`POSITION_INTERVAL`], and the position subblocks
    /// that start in the unit.
    pub objects: &'a [DecodedObject],
    /// Samples per channel.
    pub samples: usize,
    pub sample_rate: u32,
}

/// What a decode tells its consumer of the stream.
pub trait Listener {
    /// A sequence opens: before its first unit.
    fn sequence(&mut self, sequence: &Sequence) -> Result<()>;
    /// The decoder dropped buffered units after a decode error and resumes
    /// at the next temporal unit.
    fn discontinuity(&mut self) {}
    /// Something to tell the user. The consumer's to write, so that a decode
    /// on several threads logs in the order of the stream.
    fn log(&mut self, level: log::Level, message: String) {
        log::log!(level, "{message}");
    }
}

/// What a decode hands its units to.
pub trait Sink: Listener {
    /// A temporal unit decoded.
    fn unit(&mut self, unit: Unit<'_>) -> Result<()>;
}

/// What the framing hands on, in stream order.
pub enum Step<'a> {
    /// The descriptors of a sequence, whole: it opens.
    Open(&'a [u8]),
    /// Data OBUs of the open sequence, whole and contiguous. The decoder gets
    /// them in one call: an error in one costs every unit of the call.
    Data(&'a [u8]),
    /// The open sequence is over.
    End,
    /// The input ended on this many bytes that make no whole OBU.
    Cut(usize),
}

/// Takes each [`Step`] as the framing comes to it.
type Steps<'a> = &'a mut dyn FnMut(Step<'_>) -> Result<()>;

/// Frames an IAMF OBU stream pushed in arbitrary chunks and decodes it.
pub struct IamfReader {
    framer: Framer,
    decoder: SequenceDecoder,
}

impl IamfReader {
    pub fn new(strict: bool) -> Self {
        Self {
            framer: Framer::new(strict),
            decoder: SequenceDecoder::new(strict),
        }
    }

    /// Frame `data` with whatever was buffered before it, and decode every
    /// temporal unit that completes.
    pub fn push(&mut self, data: &[u8], sink: &mut dyn Sink) -> Result<()> {
        let decoder = &mut self.decoder;
        self.framer.push(data, &mut |step| decoder.step(step, sink))
    }

    /// The input has ended: flush what the decoder still holds.
    pub fn finish(&mut self, sink: &mut dyn Sink) -> Result<()> {
        let decoder = &mut self.decoder;
        self.framer.finish(&mut |step| decoder.step(step, sink))
    }

    /// Sequences opened so far.
    pub fn sequences(&self) -> u64 {
        self.decoder.sequences
    }

    /// Temporal units decoded so far.
    pub fn units(&self) -> u64 {
        self.decoder.units
    }

    /// Bytes skipped before the first sequence header.
    pub fn skipped(&self) -> u64 {
        self.framer.skipped
    }
}

/// Cuts a stream pushed in arbitrary chunks into [`Step`]s.
pub struct Framer {
    /// Bytes not yet framed into complete OBUs.
    buf: Vec<u8>,
    /// Descriptor OBUs of the IA sequence being opened, from its sequence
    /// header up to its first temporal unit.
    descriptors: Vec<u8>,
    /// A sequence is open: [`Step::Open`] went out, [`Step::End`] did not.
    open: bool,
    /// A cut stream is an error.
    strict: bool,
    /// Bytes skipped before the first sequence header.
    pub skipped: u64,
}

impl Framer {
    pub fn new(strict: bool) -> Self {
        Self {
            buf: Vec::new(),
            descriptors: Vec::new(),
            open: false,
            strict,
            skipped: 0,
        }
    }

    pub fn push(&mut self, data: &[u8], steps: Steps) -> Result<()> {
        self.buf.extend_from_slice(data);
        let buf = std::mem::take(&mut self.buf);
        let mut pos = 0;
        let result = self.drain(&buf, &mut pos, steps);
        self.buf = buf;
        self.buf.drain(..pos);
        result
    }

    /// The input has ended. Bytes that never made a whole OBU are a cut
    /// stream, reported and dropped.
    pub fn finish(&mut self, steps: Steps) -> Result<()> {
        if !self.buf.is_empty() {
            if self.strict {
                bail!(cut_stream(self.buf.len()));
            }
            steps(Step::Cut(self.buf.len()))?;
            self.buf.clear();
        }
        // A sequence that never reached its audio still has to be opened for
        // its consumer to know what it was.
        if !self.open && !self.descriptors.is_empty() {
            self.open_sequence(steps)?;
        }
        self.end_sequence(steps)
    }

    /// Frame and handle every complete OBU of `buf` from `pos`, leaving
    /// `pos` at the first byte not consumed.
    fn drain(&mut self, buf: &[u8], pos: &mut usize, steps: Steps) -> Result<()> {
        // Start of the contiguous data OBUs not yet handed to the decoder:
        // forwarded in one call rather than one per OBU.
        let mut run: Option<usize> = None;
        while let Some(frame) = frame_obu(&buf[*pos..])? {
            let obu = &buf[*pos..*pos + frame.len];
            let kind = obu_kind(frame.obu_type);
            let forwards = kind == ObuKind::Data && self.open;
            if !forwards {
                if let Some(start) = run.take() {
                    steps(Step::Data(&buf[start..*pos]))?;
                }
            }
            match kind {
                ObuKind::SequenceHeader if frame.redundant && self.open => {}
                ObuKind::SequenceHeader => {
                    self.end_sequence(steps)?;
                    self.descriptors.clear();
                    self.descriptors.extend_from_slice(obu);
                }
                // Mid-sequence descriptors are redundant copies; before the
                // first sequence header there is no sequence to add them to.
                ObuKind::Descriptor if !self.open && !self.descriptors.is_empty() => {
                    if self.descriptors.len() + obu.len() > MAX_DESCRIPTOR_BYTES {
                        bail!("iamf: descriptors past their bound");
                    }
                    self.descriptors.extend_from_slice(obu);
                }
                ObuKind::Descriptor | ObuKind::Reserved => {}
                ObuKind::Data if forwards => {
                    run.get_or_insert(*pos);
                }
                ObuKind::Data if self.descriptors.is_empty() => {
                    // Before any sequence header: nothing to decode it with.
                    self.skipped += frame.len as u64;
                }
                ObuKind::Data => {
                    // The first temporal unit closes the descriptors.
                    self.open_sequence(steps)?;
                    run = Some(*pos);
                }
            }
            *pos += frame.len;
        }
        match run {
            Some(start) => steps(Step::Data(&buf[start..*pos])),
            None => Ok(()),
        }
    }

    fn open_sequence(&mut self, steps: Steps) -> Result<()> {
        steps(Step::Open(&self.descriptors))?;
        self.open = true;
        Ok(())
    }

    fn end_sequence(&mut self, steps: Steps) -> Result<()> {
        if std::mem::take(&mut self.open) {
            steps(Step::End)?;
        }
        Ok(())
    }
}

pub fn cut_stream(bytes: usize) -> String {
    format!("iamf: {bytes} trailing bytes do not make a whole OBU")
}

/// Decodes the sequences of a stream, one after the other.
pub struct SequenceDecoder {
    pub decoder: Option<StreamDecoder>,
    /// A decode error ends the decode instead of dropping the unit.
    strict: bool,
    /// The temporal unit being pulled, interleaved: kept from one unit to
    /// the next so the decoder renders into the same buffer.
    pub unit: Vec<f32>,
    /// Sequences opened so far.
    sequences: u64,
    /// Temporal units decoded so far.
    pub units: u64,
}

/// What [`SequenceDecoder::next_unit`] found.
pub enum Pulled {
    /// A unit of this many samples, its bed in [`SequenceDecoder::unit`] when
    /// `bed`, its objects in the decoder.
    Unit { samples: usize, bed: bool },
    /// No whole unit is left.
    Nothing,
    /// It did not render: the decoder dropped what it held.
    Dropped,
}

impl SequenceDecoder {
    pub fn new(strict: bool) -> Self {
        Self {
            decoder: None,
            strict,
            unit: Vec::new(),
            sequences: 0,
            units: 0,
        }
    }

    fn step(&mut self, step: Step, sink: &mut dyn Sink) -> Result<()> {
        match step {
            Step::Open(descriptors) => self.open(descriptors, &Codecs, sink),
            Step::Data(obus) => {
                if self.decode(obus, sink)? {
                    self.pull(sink)?;
                }
                Ok(())
            }
            Step::End => {
                self.signal_end();
                self.pull(sink)?;
                self.decoder = None;
                Ok(())
            }
            Step::Cut(bytes) => {
                sink.log(log::Level::Warn, cut_stream(bytes));
                Ok(())
            }
        }
    }

    /// Build the decoder of a sequence from its descriptors.
    pub fn open(
        &mut self,
        descriptors: &[u8],
        factory: &dyn CodecFactory,
        sink: &mut dyn Listener,
    ) -> Result<()> {
        let mut settings = StreamSettings::default();
        settings.layout = OUTPUT_LAYOUT;
        settings.sample_type = Some(OutputSampleType::Int32LittleEndian);
        // Objects go to the master set as objects, not rendered.
        settings.object_passthrough = true;
        settings.object_position_interval = POSITION_INTERVAL;
        let decoder = StreamDecoder::new_from_descriptors(descriptors, settings, factory)
            .map_err(|err| anyhow!("iamf: cannot decode this sequence: {err}"))?;
        let sequence = describe(descriptors, &decoder)?;
        let opened = format!(
            "IAMF sequence: {}, mix {}, profile {}/{}, {} Hz",
            sequence.description,
            sequence.mix_id,
            profile_name(sequence.primary_profile),
            profile_name(sequence.additional_profile),
            sequence.sample_rate
        );
        sink.log(log::Level::Info, opened);
        self.sequences += 1;
        self.decoder = Some(decoder);
        sink.sequence(&sequence)
    }

    /// No more data for the open sequence: the units still in the decoder are
    /// left to pull.
    pub fn signal_end(&mut self) {
        if let Some(decoder) = &mut self.decoder {
            decoder.signal_end_of_decoding();
        }
    }

    /// Hand data OBUs to the decoder, whose complete units are then to be
    /// pulled. A corrupt packet is only fatal in strict mode; otherwise the
    /// decoder drops its buffered units (`false`) and picks up at the next
    /// temporal unit.
    pub fn decode(&mut self, obus: &[u8], sink: &mut dyn Listener) -> Result<bool> {
        let Some(decoder) = self.decoder.as_mut() else {
            return Ok(false);
        };
        if let Err(err) = decoder.decode(obus) {
            if self.strict {
                bail!("iamf: decode error: {err}");
            }
            let dropped = format!("iamf: decode error, the units it held are dropped: {err}");
            sink.log(log::Level::Warn, dropped);
            decoder.reset();
            sink.discontinuity();
            return Ok(false);
        }
        Ok(true)
    }

    /// Render the next whole unit the decoder holds.
    pub fn next_unit(&mut self, sink: &mut dyn Listener) -> Result<Pulled> {
        let Some(decoder) = self.decoder.as_mut() else {
            return Ok(Pulled::Nothing);
        };
        let channels = decoder.num_output_channels();
        if channels != BED_CHANNELS {
            bail!("iamf: decoder renders {channels} channels, the bed has {BED_CHANNELS}");
        }
        match decoder.get_output_temporal_unit_f32(&mut self.unit) {
            Ok(true) => {}
            Ok(false) => return Ok(Pulled::Nothing),
            Err(err) if self.strict => bail!("iamf: render error: {err}"),
            Err(err) => {
                let dropped =
                    format!("iamf: render error, the units the decoder held are dropped: {err}");
                sink.log(log::Level::Warn, dropped);
                decoder.reset();
                sink.discontinuity();
                return Ok(Pulled::Dropped);
            }
        }
        let bed = decoder.has_rendered_elements();
        let samples = if bed {
            self.unit.len() / channels
        } else {
            decoder.objects().first().map_or(0, |o| o.samples.len())
        };
        self.units += 1;
        Ok(Pulled::Unit { samples, bed })
    }

    fn pull(&mut self, sink: &mut dyn Sink) -> Result<()> {
        while let Pulled::Unit { samples, bed } = self.next_unit(sink)? {
            let Some(decoder) = &self.decoder else { break };
            sink.unit(Unit {
                bed: bed.then_some(&self.unit[..samples * BED_CHANNELS]),
                // Left in the decoder, which reuses their buffers.
                objects: decoder.objects(),
                samples,
                sample_rate: decoder.sample_rate(),
            })?;
        }
        Ok(())
    }
}

/// What a sequence's selected mix holds.
fn describe(descriptors: &[u8], decoder: &StreamDecoder) -> Result<Sequence> {
    let parsed = Descriptors::collect(descriptors)
        .map_err(|err| anyhow!("iamf: unreadable descriptors: {err}"))?;
    let (mix_id, _) = decoder.selected_mix();
    let elements = parsed
        .mix_presentations
        .iter()
        .find(|mix| mix.mix_presentation_id == mix_id)
        .and_then(|mix| mix.sub_mixes.first())
        .map(|sub_mix| {
            sub_mix
                .elements
                .iter()
                .filter_map(|sub| {
                    parsed
                        .audio_elements
                        .iter()
                        .find(|e| e.audio_element_id == sub.audio_element_id)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let mut reached = [false; BED_CHANNELS];
    let mut names: Vec<String> = Vec::new();
    for element in &elements {
        match &element.config {
            AudioElementConfig::ChannelBased { layers } => {
                let Some(top) = layers.last() else { continue };
                names.push(
                    layer_name(top.loudspeaker_layout, top.expanded_loudspeaker_layout).to_owned(),
                );
                // The decoder renders the highest layer to System J (7.1.4
                // matches no lower one); the channels it reaches are those
                // its rendering matrix has a gain for. An expanded layout is
                // the only layer, rendered whole or, as a subset, through
                // the rows of its reference layout's matrix.
                let layout = if top.loudspeaker_layout == 15 {
                    top.expanded_loudspeaker_layout
                        .and_then(expanded_info)
                        .map(|info| (info.matrix, info.rows, info.channels))
                } else {
                    loudspeaker_info(top.loudspeaker_layout)
                        .map(|info| (info.matrix, None, info.channels))
                };
                match layout {
                    Some((matrix, rows, channels)) => {
                        mark_rendered(matrix, rows, channels, &mut reached);
                    }
                    None => reached = [true; BED_CHANNELS],
                }
            }
            AudioElementConfig::AmbisonicsMono {
                output_channel_count,
                ..
            }
            | AudioElementConfig::AmbisonicsProjection {
                output_channel_count,
                ..
            } => {
                names.push(ambisonics_name(*output_channel_count));
                // Rendered to every speaker; the LFE stays silent.
                for (index, slot) in reached.iter_mut().enumerate() {
                    *slot |= index != BED_LFE;
                }
            }
            AudioElementConfig::ObjectBased { .. } => {}
        }
    }
    let objects = decoder.num_objects();
    match objects {
        0 => {}
        1 => names.push("1 object".to_owned()),
        n => names.push(format!("{n} objects")),
    }
    let codec = match parsed.codec_configs.first().map(|c| c.codec_id) {
        Some(CodecId::Opus) => "Opus",
        Some(CodecId::AacLc) => "AAC",
        Some(CodecId::Flac) => "FLAC",
        Some(CodecId::Lpcm) => "PCM",
        Some(CodecId::Unknown(_)) | None => "unknown",
    };
    let header = parsed.sequence_header.as_ref();
    let mut description = format!("IAMF ({codec})");
    if !names.is_empty() {
        description.push(' ');
        description.push_str(&names.join(" + "));
    }
    Ok(Sequence {
        primary_profile: header.map_or(0, |h| h.primary_profile),
        additional_profile: header.map_or(0, |h| h.additional_profile),
        codec,
        mix_id,
        elements: elements.len(),
        objects,
        // Whether the decoder renders anything at all is its call; what it
        // reaches is read off the elements.
        bed: if decoder.has_rendered_elements() {
            (0..BED_CHANNELS).filter(|&i| reached[i]).collect()
        } else {
            Vec::new()
        },
        sample_rate: decoder.sample_rate(),
        description,
    })
}

/// Mark the System J channels a `channels`-channel layout of `matrix`
/// renders into (`decode_session::iamf::mark_rendered`, shared with the
/// bridge). `rows` are the matrix rows of a subset layout's channels.
fn mark_rendered(
    matrix: MatrixLayout,
    rows: Option<&'static [usize]>,
    channels: usize,
    reached: &mut [bool; BED_CHANNELS],
) {
    let rendered = decode_session::iamf::mark_rendered(channels, reached, |planar| {
        let probe = Reconstructed::Channels {
            matrix,
            rows,
            planar,
        };
        iamf_dec::render::render(&probe, OUTPUT_LAYOUT.matrix_layout())
    });
    // No matrix to System J: the decoder will refuse the element anyway, so
    // this only keeps the bed whole until it does.
    if !rendered {
        *reached = [true; BED_CHANNELS];
    }
}

/// Steps per unit that position coordinates are rounded to: a fraction of a
/// step of the finest coding IAMF has (16-bit cartesian, 1/32767), and short
/// enough that a master set does not spell out the float noise of the
/// decoder's single-precision positions.
const POSITION_SCALE: f64 = 1e7;

/// An IAMF object position in DAMF (ADM) cartesian coordinates: x right,
/// y front, z up, each -1..=1, rounded to [`POSITION_SCALE`] steps. The
/// mapping is `decode_session::iamf::adm_position`, shared with the bridge,
/// which does not round.
pub fn adm_position(position: ObjectPosition) -> [f64; 3] {
    let coded = match position {
        ObjectPosition::Polar {
            azimuth,
            elevation,
            distance,
        } => CodedPosition::Polar {
            azimuth,
            elevation,
            distance,
        },
        ObjectPosition::Cartesian { x, y, z } => CodedPosition::Cartesian { x, y, z },
    };
    decode_session::iamf::adm_position(coded, PositionRounding::Steps(POSITION_SCALE))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run again in a process of its own, to read what it says on stderr.
    #[test]
    fn a_guarded_panic_is_not_reported() {
        const CHILD: &str = "HARLETTY_TEST_HUSHED_PANIC";
        if std::env::var_os(CHILD).is_some() {
            assert!(catch_quietly(|| panic!("hushed one")).is_err());
            assert!(catch_unwind(|| panic!("voiced one")).is_err());
            return;
        }
        let name = "iamf::tests::a_guarded_panic_is_not_reported";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{said}");
        assert!(said.contains("voiced one"), "{said}");
        assert!(!said.contains("hushed one"), "{said}");
    }

    struct Discard;

    impl Listener for Discard {
        fn sequence(&mut self, _: &Sequence) -> Result<()> {
            Ok(())
        }
    }

    impl Sink for Discard {
        fn unit(&mut self, _: Unit<'_>) -> Result<()> {
            Ok(())
        }
    }

    /// The framer's errors end the read in the words they always had: what
    /// `info` reports and matches on (`iamf:`).
    #[test]
    fn a_framing_error_reads_as_before() {
        let error = IamfReader::new(false)
            .push(&[5 << 3, 0x80, 0x80, 0x80, 0x10], &mut Discard)
            .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "iamf: obu_size 33554432 past the framing bound"
        );
        let error = IamfReader::new(false)
            .push(
                &[5 << 3, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
                &mut Discard,
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "iamf: obu_size leb128 longer than 8 bytes"
        );
    }

    #[test]
    fn polar_azimuth_is_positive_to_the_left() {
        let left = adm_position(ObjectPosition::Polar {
            azimuth: 90.0,
            elevation: 0.0,
            distance: 1.0,
        });
        assert_eq!(left, [-1.0, 0.0, 0.0]);
        let up = adm_position(ObjectPosition::Polar {
            azimuth: 0.0,
            elevation: 90.0,
            distance: 1.0,
        });
        assert_eq!(up, [0.0, 0.0, 1.0]);
        let cart = adm_position(ObjectPosition::Cartesian {
            x: 0.25,
            y: -0.5,
            z: 1.0,
        });
        assert_eq!(cart, [0.25, -0.5, 1.0]);
    }

    /// The bed holds the System J channels an element reaches, read off its
    /// rendering matrix: all of them for 7.1.4; for 5.1, whose surrounds sit
    /// at ±110°, the rear surrounds and no side or height.
    #[test]
    fn a_layout_reaches_the_channels_its_matrix_renders_into() {
        let mut reached = [false; BED_CHANNELS];
        let info = loudspeaker_info(7).unwrap();
        mark_rendered(info.matrix, None, info.channels, &mut reached);
        assert_eq!(reached, [true; BED_CHANNELS]);

        let mut reached = [false; BED_CHANNELS];
        let info = loudspeaker_info(2).unwrap();
        mark_rendered(info.matrix, None, info.channels, &mut reached);
        // L, R, C, LFE, Lss, Rss, Lrs, Rrs, then the four heights.
        assert_eq!(
            reached,
            [
                true, true, true, true, false, false, true, true, false, false, false, false
            ]
        );

        // An expanded subset reaches what its reference layout's rows do:
        // the LFE of 7.1.4 alone; the top front pair of 7.1.4.
        let mut reached = [false; BED_CHANNELS];
        let info = expanded_info(0).unwrap();
        mark_rendered(info.matrix, info.rows, info.channels, &mut reached);
        let mut lfe = [false; BED_CHANNELS];
        lfe[BED_LFE] = true;
        assert_eq!(reached, lfe);

        let mut reached = [false; BED_CHANNELS];
        let info = expanded_info(4).unwrap();
        mark_rendered(info.matrix, info.rows, info.channels, &mut reached);
        assert_eq!(
            reached,
            [
                false, false, false, false, false, false, false, false, true, true, false, false
            ]
        );
    }
}
