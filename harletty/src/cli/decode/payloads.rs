// SPDX-License-Identifier: Apache-2.0
//! The object-metadata payloads of a stream, exported as they were sent.
//!
//! `.atmos.metadata` is a projection: it states what changed, so a payload
//! that repeats the one before it leaves no trace, and what the text has no
//! field for is lost. `--metadata-payloads` writes the payloads themselves
//! (Evolution payload id 11, `emdf_payload_id` 11 in E-AC-3), each with its
//! place on the timeline of the decoded audio. The file format is described
//! in docs/harletty-cli.md, "Metadata payloads".

use super::output_files::{OutputFiles, Role};
use crate::codec_probe::Codec;
use anyhow::Result;
use damf::UnsupportedPayload;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use truehd::process::decode::DecodedAccessUnit;
use truehd::structs::access_unit::AccessUnit;

/// The payload id of object audio metadata, in an Evolution frame and in the
/// EMDF container of E-AC-3 alike.
pub const OBJECT_METADATA_ID: u8 = 11;

const FORMAT_NAME: &str = "harletty-object-metadata-payloads";
const FORMAT_VERSION: u32 = 1;

/// One object-metadata payload as the stream carries it, whether or not the
/// parser reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawPayload {
    /// Samples from the start of its access unit to where the payload's own
    /// sample offset counts from.
    pub sample_offset: u64,
    pub bytes: Vec<u8>,
}

/// A decoded TrueHD access unit on its way to the writer, and the payloads it
/// carried: none unless they are exported.
#[derive(Default)]
pub struct CarriedUnit {
    pub decoded: Box<DecodedAccessUnit>,
    pub payloads: Vec<RawPayload>,
    /// With a major sync, if the payloads are exported: the dialogue level it
    /// states for the objects, or `None` inside if it states none.
    pub dialogue_level: Option<Option<i8>>,
    /// Silence standing in for an access unit that did not decode.
    pub gap: bool,
}

impl CarriedUnit {
    pub fn silence(decoded: DecodedAccessUnit) -> Self {
        Self {
            decoded: Box::new(decoded),
            payloads: Vec::new(),
            dialogue_level: None,
            gap: true,
        }
    }
}

/// The object-metadata payloads of a parsed access unit, in stream order.
pub fn payloads_of(access_unit: &AccessUnit) -> Vec<RawPayload> {
    access_unit
        .extra_data
        .iter()
        .filter_map(|extra_data| extra_data.evo_frame.as_ref())
        .flat_map(|evo_frame| &evo_frame.evo_payloads)
        .filter(|payload| payload.evo_payload_id == u32::from(OBJECT_METADATA_ID))
        .map(|payload| RawPayload {
            sample_offset: payload
                .evo_payload_config
                .smploffst
                .unwrap_or_default()
                .into(),
            bytes: payload.evo_payload_byte.clone(),
        })
        .collect()
}

/// The dialogue level, in dB, that the major sync of a parsed access unit states
/// for the presentation with the objects: theirs, or that of the 8-channel one.
/// 0 is not a level: the stream then states none from there on. An access unit
/// without a major sync changes nothing.
pub fn dialogue_level_of(access_unit: &AccessUnit) -> Option<Option<i8>> {
    let meaning = &access_unit.major_sync_info.as_ref()?.channel_meaning;
    let level = match meaning.extra_channel_meaning() {
        Some(extra) => extra.sixteench_dialogue_norm,
        None => meaning.fba().map_or(0, |fba| fba.eightch_dialogue_norm),
    };
    Some((level != 0).then_some(-(level as i8)))
}

/// The name the export gives a codec, that of `info --json`; an error for a
/// codec that has no such payload.
pub fn exported_codec(codec: Codec) -> Result<&'static str> {
    let carried = match codec {
        // `Auto` is decoded as TrueHD.
        Codec::Truehd | Codec::Auto => return Ok("TrueHD"),
        Codec::Eac3 => return Ok("EAC3"),
        Codec::Dts => "a DTS stream",
        Codec::Iamf => "an IAMF stream",
        Codec::Wav => "a PCM input",
    };
    anyhow::bail!(
        "--metadata-payloads requires TrueHD or E-AC-3: {carried} carries no \
         object-metadata payload of that kind"
    )
}

/// The file `--metadata-payloads` writes.
pub struct PayloadExport {
    files: OutputFiles,
    path: PathBuf,
    codec: &'static str,
    strict: bool,
    file: BufWriter<File>,
    header_written: bool,
    /// The one in force in the stream, if any, for the next header.
    dialogue_level: Option<i8>,
    line: String,
    /// The first payload the text writer refused, where text was asked for.
    text_refused: Option<UnsupportedPayload>,
    text_stopped: bool,
}

impl PayloadExport {
    /// Creates the file, so that a path that cannot be written fails before
    /// anything is decoded.
    pub fn create(
        files: OutputFiles,
        path: &Path,
        codec: &'static str,
        strict: bool,
    ) -> Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            codec,
            strict,
            file: open(&files, path)?,
            files,
            header_written: false,
            dialogue_level: None,
            line: String::new(),
            text_refused: None,
            text_stopped: false,
        })
    }

    /// Takes the dialogue level in force from here on, `None` if the stream
    /// states none. The header has the one in force when it is written, with the
    /// first payload of its file.
    pub fn set_dialogue_level(&mut self, level: Option<i8>) {
        self.dialogue_level = level;
    }

    /// Goes on in the file of a new segment, `<stem><suffix>.<extension>`.
    pub fn start_segment(&mut self, suffix: &str, sample_rate: u32) -> Result<()> {
        self.finish(sample_rate)?;
        self.file = open(&self.files, &super::output::with_suffix(&self.path, suffix))?;
        self.header_written = false;
        Ok(())
    }

    /// Writes one payload whose sample offset counts from `sample`.
    ///
    /// With `--strict` the decode ends at the first payload the text writer
    /// refuses, text or not: `refusal` then says whether this is one, and what
    /// it says is returned. No payload is to be written after it.
    pub fn write(
        &mut self,
        sample: u64,
        bytes: &[u8],
        sample_rate: u32,
        refusal: impl FnOnce() -> Option<UnsupportedPayload>,
    ) -> Result<Option<UnsupportedPayload>> {
        self.write_header(sample_rate)?;
        self.line.clear();
        write!(self.line, "{{\"sample\":{sample},\"payload\":\"")?;
        for byte in bytes {
            write!(self.line, "{byte:02x}")?;
        }
        self.line.push_str("\"}\n");
        self.file.write_all(self.line.as_bytes())?;
        Ok(if self.strict { refusal() } else { None })
    }

    /// What to do about a payload the text writer cannot project: without an
    /// export, or with `--strict`, the decode ends there. An export goes on
    /// to the end of the stream, the text staying what it was at the refusal,
    /// and [`Self::text_result`] reports it when text was asked for.
    pub fn after_refusal(
        export: Option<&mut Self>,
        refusal: UnsupportedPayload,
        text_wanted: bool,
    ) -> Result<()> {
        let Some(export) = export.filter(|export| !export.strict) else {
            return Err(refusal.into());
        };
        log::warn!("No metadata text from here on, only the payloads: {refusal}");
        export.text_stopped = true;
        export.text_refused = text_wanted.then_some(refusal);
        Ok(())
    }

    /// Whether the text ended at a payload its writer refused.
    pub fn text_stopped(&self) -> bool {
        self.text_stopped
    }

    /// An error when the text asked for is incomplete. To be asked once the
    /// stream has decoded to its end, which is what makes the payloads
    /// complete.
    pub fn text_result(export: Option<&mut Self>) -> Result<()> {
        match export.and_then(|export| export.text_refused.take()) {
            Some(refusal) => Err(anyhow::Error::new(refusal).context(
                "the metadata payloads are complete, but the metadata text stops at the \
                 first payload it cannot express",
            )),
            None => Ok(()),
        }
    }

    /// Completes the file.
    pub fn finish(&mut self, sample_rate: u32) -> Result<()> {
        self.write_header(sample_rate)?;
        self.file.flush()?;
        Ok(())
    }

    fn write_header(&mut self, sample_rate: u32) -> Result<()> {
        if !self.header_written {
            write!(
                self.file,
                "{{\"format\":\"{FORMAT_NAME}\",\"version\":{FORMAT_VERSION},\
                 \"codec\":\"{}\",\"sample_rate\":{sample_rate}",
                self.codec
            )?;
            if let Some(level) = self.dialogue_level {
                write!(self.file, ",\"dialogue_level\":{level}")?;
            }
            self.file.write_all(b"}\n")?;
            self.header_written = true;
        }
        Ok(())
    }
}

fn open(files: &OutputFiles, path: &Path) -> Result<BufWriter<File>> {
    log::info!("Creating metadata payload file: {}", path.display());
    Ok(BufWriter::new(files.create(path, Role::Payloads)?))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::cli::command::{Cli, Commands};
    use crate::cli::decode::cmd_decode;
    use clap::Parser as _;
    use truehd::process::EXAMPLE_DATA;
    use truehd::structs::channel::{ChannelMeaning, ExtraChannelMeaning, FbaChannelMeaning};
    use truehd::structs::evolution::{EvoFrame, EvoPayload};
    use truehd::structs::extra_data::ExtraData;
    use truehd::structs::oamd;
    use truehd::structs::sync::MajorSyncInfo;
    use truehd::utils::crc::{CRC_MAJOR_SYNC_INFO_ALG, Crc16};

    /// The header of an export, and its payloads with their positions.
    pub(in crate::cli::decode) fn read_export(
        path: &Path,
    ) -> (serde_json::Value, Vec<(u64, Vec<u8>)>) {
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.ends_with('\n'));
        let mut lines = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap());
        let header = lines.next().unwrap();
        assert_eq!(header["format"], FORMAT_NAME);
        assert_eq!(header["version"], FORMAT_VERSION);
        let payloads = lines
            .map(|line| {
                let hex = line["payload"].as_str().unwrap();
                assert!(!hex.contains(|c: char| c.is_ascii_uppercase()));
                let bytes = (0..hex.len())
                    .step_by(2)
                    .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
                    .collect();
                (line["sample"].as_u64().unwrap(), bytes)
            })
            .collect();
        (header, payloads)
    }

    /// Shapes the metadata text refuses, all with an object element.
    #[derive(Clone, Copy, Debug)]
    pub(in crate::cli::decode) enum Refused {
        TwoBlocks,
        TwoElements,
        TwoBeds,
        Isf,
    }

    impl Refused {
        const ALL: [Self; 4] = [Self::TwoBlocks, Self::TwoElements, Self::TwoBeds, Self::Isf];

        /// A payload of 16 objects, every one of them inactive.
        pub(in crate::cli::decode) fn bytes(self) -> Vec<u8> {
            let mut bits = Bits::default();
            bits.put(0, 2); // version
            bits.put(16 - 1, 5); // objects
            match self {
                // Dynamic objects and an LFE.
                Self::TwoBlocks | Self::TwoElements => bits.put(0b11, 2),
                Self::TwoBeds => {
                    bits.put(0, 1);
                    bits.put(0b0001, 4); // beds
                    bits.put(0b01, 2); // not distributable, several
                    bits.put(0, 3); // two
                    bits.put(0b11, 2); // LFE only, both
                }
                Self::Isf => {
                    bits.put(0, 1);
                    bits.put(0b0011, 4); // a bed and ISF
                    bits.put(0b001, 3); // one bed, LFE only
                    bits.put(0, 3); // four ISF objects
                }
            }
            bits.put(0, 1); // no alternate data
            // The update blocks of each object element.
            let elements: &[u32] = match self {
                Self::TwoBlocks => &[2],
                Self::TwoElements => &[1, 2],
                Self::TwoBeds | Self::Isf => &[1],
            };
            bits.put(elements.len() as u32, 4);
            for &blocks in elements {
                let length = 1 + 2 + 3 + 8 * blocks + 1 + 16 * 2 * blocks;
                bits.put(1, 4); // an object element
                bits.put_variable(length.div_ceil(8) - 1, 4);
                bits.put(0, 1);
                bits.put(0, 2); // no sample offset
                bits.put(blocks - 1, 3);
                for _ in 0..blocks {
                    bits.put(0, 6 + 2); // offset, ramp
                }
                bits.put(1, 1); // no reserved data
                for _ in 0..16 * blocks {
                    bits.put(0b10, 2); // inactive, no additional data
                }
                bits.put(0, length.next_multiple_of(8) - length);
            }
            bits.into_bytes()
        }

        pub(in crate::cli::decode) fn message(self) -> &'static str {
            match self {
                Self::TwoBlocks => "2 object info blocks",
                Self::TwoElements => "2 object elements",
                Self::TwoBeds => "2 bed instances",
                Self::Isf => "4 ISF objects",
            }
        }
    }

    /// The first access units of the E-AC-3 fixture, one for each item, with
    /// these object-metadata payloads in place of their own; `None` keeps it.
    /// The payloads come back as sent.
    pub(in crate::cli::decode) fn eac3_stream(
        replacements: &[Option<Refused>],
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/joc_atmos_1s.eac3"
        ))
        .unwrap();
        let mut extractor = eac3::Extractor::default();
        extractor.push_bytes(&fixture);
        let bit = |bytes: &[u8], at: usize| bytes[at / 8] >> (7 - at % 8) & 1;
        let mut stream = Vec::new();
        let mut sent = Vec::new();
        for replacement in replacements {
            let mut unit = extractor.next_frame().unwrap().unwrap().as_bytes().to_vec();
            let own = eac3::inspect_access_unit(&unit)
                .unwrap()
                .payloads()
                .find(|payload| payload.info.payload_id == OBJECT_METADATA_ID)
                .unwrap()
                .bytes
                .clone();
            let bits = own.len() * 8;
            let start = (0..=unit.len() * 8 - bits)
                .find(|start| (0..bits).all(|at| bit(&unit, start + at) == bit(&own, at)))
                .unwrap();
            let mut payload = replacement.map_or(own.clone(), Refused::bytes);
            payload.resize(own.len(), 0);
            for at in 0..bits {
                let (byte, shift) = ((start + at) / 8, 7 - (start + at) % 8);
                unit[byte] = unit[byte] & !(1 << shift) | bit(&payload, at) << shift;
            }
            stream.extend(unit);
            sent.push(payload);
        }
        (stream, sent)
    }

    #[derive(Default)]
    struct Bits(Vec<bool>);

    impl Bits {
        fn put(&mut self, value: u32, bits: u32) {
            self.0
                .extend((0..bits).rev().map(|bit| value >> bit & 1 != 0));
        }

        /// One group or two of an Evolution variable-length value.
        fn put_variable(&mut self, value: u32, bits: u32) {
            if value >> bits != 0 {
                self.put((value >> bits) - 1, bits);
                self.put(1, 1);
            }
            self.put(value & ((1 << bits) - 1), bits);
            self.put(0, 1);
        }

        fn into_bytes(mut self) -> Vec<u8> {
            self.0.resize(self.0.len().next_multiple_of(8), false);
            self.0
                .chunks(8)
                .map(|byte| byte.iter().fold(0, |all, &bit| all << 1 | u8::from(bit)))
                .collect()
        }
    }

    fn nibble_parity(bytes: &[u8]) -> u8 {
        let parity = bytes.iter().fold(0, |all, byte| all ^ byte);
        (parity ^ parity >> 4) & 0xf
    }

    /// Extra data holding an unprotected Evolution frame of these payloads.
    fn extra_data(payloads: &[(u32, &[u8])]) -> Vec<u8> {
        let mut frame = Bits::default();
        frame.put(0, 2 + 3); // version, key
        for &(offset, payload) in payloads {
            frame.put(OBJECT_METADATA_ID.into(), 5);
            frame.put(1, 1);
            frame.put_variable(offset, 11);
            frame.put(0, 3); // no duration, group or codec data
            frame.put(1, 1); // discard when unknown
            frame.put_variable(payload.len() as u32, 8);
            for &byte in payload {
                frame.put(byte.into(), 8);
            }
        }
        frame.put(0, 5); // no further payload
        frame.put(0, 4); // no protection words
        let frame = frame.into_bytes();

        let mut body = (frame.len() as u16).to_be_bytes().to_vec();
        body.extend(&frame);
        if body.len() % 2 == 0 {
            body.push(0);
        }
        body.push(body.iter().fold(0xa9, |all, byte| all ^ byte));
        let mut header = ((body.len() / 2) as u16).to_be_bytes();
        header[0] |= (nibble_parity(&header) ^ 0xf) << 4;
        [&header[..], &body].concat()
    }

    /// `EXAMPLE_DATA`, a major sync and a continuation access unit of 40
    /// samples each, with these payloads in the second.
    fn interval(payloads: &[(u32, &[u8])]) -> Vec<u8> {
        interval_with(payloads, |_| ())
    }

    /// The same, its major sync changed.
    fn interval_with(payloads: &[(u32, &[u8])], change: impl Fn(&mut [u8])) -> Vec<u8> {
        const SYNC: usize = 20;
        const CONTINUATION: usize = 100;
        const EVOLUTION_FLAG: u8 = 0x10;
        let mut bytes = EXAMPLE_DATA.to_vec();
        bytes[SYNC + 10] |= EVOLUTION_FLAG;
        change(&mut bytes[SYNC..SYNC + 26]);
        let crc = Crc16::new(&CRC_MAJOR_SYNC_INFO_ALG);
        let checksum = |bytes: &[u8]| crc.update(crc.init, &bytes[SYNC..SYNC + 26]);
        assert_eq!(
            checksum(EXAMPLE_DATA).to_be_bytes(),
            EXAMPLE_DATA[SYNC + 26..SYNC + 28]
        );
        let checksum = checksum(&bytes).to_be_bytes();
        bytes[SYNC + 26..SYNC + 28].copy_from_slice(&checksum);

        let extra = extra_data(payloads);
        let length = [bytes[CONTINUATION] & 0xf, bytes[CONTINUATION + 1]];
        let longer = (u16::from_be_bytes(length) + (extra.len() / 2) as u16).to_be_bytes();
        // The check nibble keeps the parity of the header it is part of.
        let nibble = bytes[CONTINUATION] >> 4 ^ nibble_parity(&length) ^ nibble_parity(&longer);
        bytes[CONTINUATION] = nibble << 4 | longer[0];
        bytes[CONTINUATION + 1] = longer[1];
        bytes.extend(extra);
        bytes
    }

    pub(in crate::cli::decode) fn out_dir(test: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("harletty-payloads-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn decode(options: &[&str], input: &Path, export: &Path) -> Result<()> {
        let export = ["--metadata-payloads", export.to_str().unwrap()];
        decode_plain(&[options, &export].concat(), input)
    }

    fn decode_plain(options: &[&str], input: &Path) -> Result<()> {
        let cli = Cli::try_parse_from(
            ["harletty", "decode"]
                .into_iter()
                .chain(options.iter().copied())
                .chain([input.to_str().unwrap()]),
        )?;
        let Commands::Decode(args) = &cli.command else {
            unreachable!()
        };
        cmd_decode(args, &cli, None)
    }

    /// A whole stream, repeated payloads and one that does not parse in it:
    /// each is exported as sent, at its place, and the file is the same
    /// however many threads decode the stream.
    #[test]
    fn a_stream_exports_the_same_on_any_number_of_threads() {
        let unreadable: &[u8] = &[0xff; 3];
        assert!(oamd::ObjectAudioMetadataPayload::read(unreadable).is_err());
        let example = oamd::EXAMPLE_DATA;
        let mut stream = Vec::new();
        let mut expected = Vec::new();
        for n in 0..100u32 {
            let payloads: &[(u32, &[u8])] = match n % 4 {
                0 | 1 => &[(0, example)],
                2 => &[],
                _ => &[(5, unreadable), (3000, example)],
            };
            stream.extend(interval(payloads));
            expected.extend(
                payloads
                    .iter()
                    .map(|&(offset, bytes)| (u64::from(80 * n + 40 + offset), bytes.to_vec())),
            );
        }
        let dir = out_dir("threads");
        let input = dir.join("in.thd");
        std::fs::write(&input, stream).unwrap();

        let serial = dir.join("serial.jsonl");
        decode(&["--threads", "1"], &input, &serial).unwrap();
        let (header, payloads) = read_export(&serial);
        assert_eq!(header["codec"], "TrueHD");
        assert_eq!(header["sample_rate"], 48000);
        assert_eq!(header["dialogue_level"], -31);
        assert_eq!(payloads, expected);

        for threads in ["2", "4"] {
            let parallel = dir.join("parallel.jsonl");
            decode(&["--threads", threads], &input, &parallel).unwrap();
            assert_eq!(
                std::fs::read(&parallel).unwrap(),
                std::fs::read(&serial).unwrap(),
                "{threads} threads"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A major sync that states no level ends the one in force, also with a new
    /// segment.
    #[test]
    fn a_major_sync_without_a_dialogue_level_clears_it() {
        let example: &[(u32, &[u8])] = &[(0, oamd::EXAMPLE_DATA)];
        let dir = out_dir("no-level");
        let input = dir.join("in.thd");
        for new_layout in [false, true] {
            let without_level = |sync: &mut [u8]| {
                // The 5 bits of the 8-channel presentation.
                sync[23] &= !0b111;
                sync[24] &= !0b1100_0000;
                if new_layout {
                    sync[16] |= 1; // extended_substream_info
                }
            };
            let stating = interval(&[]).repeat(50);
            let silent = interval_with(example, without_level).repeat(50);
            std::fs::write(&input, [stating, silent].concat()).unwrap();
            for threads in ["1", "2"] {
                let case = format!("new layout: {new_layout}, {threads} threads");
                let path = dir.join(format!("{new_layout}-{threads}.jsonl"));
                decode(&["--threads", threads], &input, &path).unwrap();
                let last = if new_layout {
                    let (header, payloads) = read_export(&path);
                    assert_eq!(header["dialogue_level"], -31, "{case}");
                    assert!(payloads.is_empty(), "{case}");
                    dir.join(format!("{new_layout}-{threads}_100.jsonl"))
                } else {
                    path
                };
                let (header, payloads) = read_export(&last);
                assert!(header.get("dialogue_level").is_none(), "{case}");
                assert_eq!(payloads.len(), 50, "{case}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Of a major sync, the level of the presentation with the objects.
    #[test]
    fn the_dialogue_level_of_an_access_unit() {
        let stating = |extra_channel_meaning: Option<u8>| {
            let meaning = FbaChannelMeaning {
                sixch_dialogue_norm: 20,
                eightch_dialogue_norm: 24,
                extra_channel_meaning: extra_channel_meaning.map(|level| ExtraChannelMeaning {
                    sixteench_dialogue_norm: level,
                    ..ExtraChannelMeaning::default()
                }),
                ..FbaChannelMeaning::default()
            };
            dialogue_level_of(&AccessUnit {
                major_sync_info: Some(MajorSyncInfo {
                    channel_meaning: ChannelMeaning::Fba(meaning),
                    ..MajorSyncInfo::default()
                }),
                ..AccessUnit::default()
            })
        };
        assert_eq!(stating(Some(27)), Some(Some(-27)));
        assert_eq!(stating(None), Some(Some(-24)));
        assert_eq!(stating(Some(0)), Some(None));
        assert_eq!(dialogue_level_of(&AccessUnit::default()), None);
    }

    /// Each file has the level in force at its first payload, if there is one.
    #[test]
    fn the_header_has_the_level_in_force() {
        let dir = out_dir("level");
        let path = dir.join("payloads.jsonl");
        let mut export =
            PayloadExport::create(OutputFiles::default(), &path, "TrueHD", false).unwrap();
        let write = |export: &mut PayloadExport| {
            export.write(0, &[1], 48_000, || None).unwrap();
        };
        write(&mut export);
        export.set_dialogue_level(Some(-27));
        export.start_segment("_1", 48_000).unwrap();
        export.set_dialogue_level(Some(-24));
        write(&mut export);
        export.set_dialogue_level(Some(-20));
        write(&mut export);
        export.finish(48_000).unwrap();
        let (header, _) = read_export(&path);
        assert!(header.get("dialogue_level").is_none());
        let (header, payloads) = read_export(&dir.join("payloads_1.jsonl"));
        assert_eq!(header["dialogue_level"], -24);
        assert_eq!(payloads.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_object_metadata_payloads_are_taken_from_an_access_unit() {
        let payload = |id, offset, bytes: &[u8]| {
            let mut payload = EvoPayload {
                evo_payload_id: id,
                evo_payload_byte: bytes.to_vec(),
                ..EvoPayload::default()
            };
            payload.evo_payload_config.smploffst = offset;
            payload
        };
        let access_unit = AccessUnit {
            extra_data: Some(ExtraData {
                evo_frame: Some(EvoFrame {
                    evo_payloads: vec![
                        payload(11, None, &[1, 2]),
                        payload(14, Some(4), &[3]),
                        payload(11, Some(9), &[]),
                    ],
                    ..EvoFrame::default()
                }),
                ..ExtraData::default()
            }),
            ..AccessUnit::default()
        };
        let raw = |sample_offset, bytes: &[u8]| RawPayload {
            sample_offset,
            bytes: bytes.to_vec(),
        };
        assert_eq!(payloads_of(&access_unit), [raw(0, &[1, 2]), raw(9, &[])]);
        assert!(payloads_of(&AccessUnit::default()).is_empty());
    }

    /// The refused shapes are what both parsers read in them.
    #[test]
    fn refused_payloads_parse() {
        for shape in Refused::ALL {
            let payload = oamd::ObjectAudioMetadataPayload::read(&shape.bytes()).unwrap();
            let refusal = UnsupportedPayload::of_sent(&payload).expect("refused");
            assert!(refusal.to_string().contains(shape.message()), "{refusal}");
        }
    }

    /// What the conversion of an E-AC-3 payload leaves out ends the text with
    /// an export, and only with one.
    #[test]
    fn an_eac3_payload_the_text_cannot_express_is_not_lost_silently() {
        for shape in Refused::ALL {
            let dir = out_dir(&format!("eac3-{shape:?}"));
            let (first, _) = eac3_stream(&[None]);
            let (stream, sent) = eac3_stream(&[None, Some(shape), None]);
            let input = dir.join("in.eac3");
            let export = dir.join("payloads.jsonl");
            let base = dir.join("out");
            let text = || std::fs::read(dir.join("out.atmos.metadata")).unwrap();
            let bytes = |path: &Path| -> Vec<_> {
                read_export(path)
                    .1
                    .into_iter()
                    .map(|(_, bytes)| bytes)
                    .collect()
            };
            let output = ["--output-path", base.to_str().unwrap()];

            std::fs::write(&input, first).unwrap();
            decode_plain(&output, &input).unwrap();
            let before_refusal = text();

            std::fs::write(&input, stream).unwrap();
            let error = decode(&output, &input, &export).unwrap_err();
            assert!(format!("{error:#}").contains(shape.message()), "{error:#}");
            assert!(
                error.to_string().contains("payloads are complete"),
                "{error}"
            );
            assert_eq!(bytes(&export), sent, "{shape:?}");
            assert_eq!(text(), before_refusal, "{shape:?}");

            decode(&[], &input, &export).expect("no text was asked for");
            assert_eq!(bytes(&export), sent, "{shape:?}");

            for options in [&["--strict"][..], &["--strict", output[0], output[1]]] {
                let error = decode(options, &input, &export).unwrap_err();
                assert!(error.to_string().contains(shape.message()), "{error:#}");
                assert_eq!(bytes(&export), sent[..2], "{shape:?} {options:?}");
            }

            // As before the option existed: the converter's losses pass, but
            // for the objects whose absence shifts the others.
            let refused = matches!(shape, Refused::TwoBeds | Refused::Isf);
            for strict in [&[][..], &["--strict"]] {
                let options = [strict, &output].concat();
                assert_eq!(
                    decode_plain(&options, &input).is_err(),
                    refused,
                    "{shape:?}"
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// ISF objects in the first payload: no header is written that would name
    /// fewer elements than the audio has channels, and without an export
    /// no file at all.
    #[test]
    fn isf_objects_in_the_first_payload_give_no_master_set() {
        let dir = out_dir("eac3-isf-first");
        let (stream, sent) = eac3_stream(&[Some(Refused::Isf), None]);
        let input = dir.join("in.eac3");
        std::fs::write(&input, stream).unwrap();
        let base = dir.join("out");
        let prefix = dir.join("ch");
        let output = ["--output-path", base.to_str().unwrap()];
        let mono = [&output[..], &["--mono-prefix", prefix.to_str().unwrap()]].concat();
        let names = || {
            let mut names: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        for options in [&output[..], &mono] {
            let error = decode_plain(options, &input).unwrap_err();
            assert!(error.to_string().contains("4 ISF objects"), "{error:#}");
            assert_eq!(names(), ["in.eac3"], "{options:?}");
        }

        let export = dir.join("payloads.jsonl");
        let error = decode(&output, &input, &export).unwrap_err();
        assert!(
            error.to_string().contains("payloads are complete"),
            "{error}"
        );
        let exported: Vec<_> = read_export(&export).1.into_iter().map(|l| l.1).collect();
        assert_eq!(exported, sent);
        assert_eq!(names(), ["in.eac3", "out.atmos.audio", "payloads.jsonl"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The input stays as it is, and so does the export where the decode would
    /// write another output to it.
    #[test]
    fn an_export_over_another_file_of_the_decode_is_refused() {
        let dir = out_dir("collision");
        let base = dir.join("out");
        let options = ["--output-path", base.to_str().unwrap()];
        let master = &["out.atmos", "out.atmos.metadata", "out.atmos.audio"][..];
        for (name, stream, outputs) in [
            ("in.eac3", eac3_stream(&[None]).0, master),
            ("in.thd", interval(&[(0, oamd::EXAMPLE_DATA)]), &["out.caf"]),
        ] {
            let input = dir.join(name);
            std::fs::write(&input, &stream).unwrap();
            let error = decode(&options, &input, &input).unwrap_err();
            assert!(error.to_string().contains("overwrite the input"), "{error}");
            assert_eq!(std::fs::read(&input).unwrap(), stream);

            for output in outputs {
                let export = dir.join(output);
                std::fs::write(&export, "from an earlier decode").unwrap();
                let error = decode(&options, &input, &export).expect_err(output);
                assert!(
                    error.to_string().contains("overwrite another output"),
                    "{output}: {error}"
                );
                let text = std::fs::read_to_string(&export).unwrap();
                assert!(text.is_empty() || text.starts_with("{\"format\""), "{text}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Refused before anything is decoded or created.
    #[test]
    fn codecs_without_such_payloads_are_refused() {
        let dir = out_dir("refused");
        let input = dir.join("in");
        std::fs::write(&input, [0; 64]).unwrap();
        let export = dir.join("payloads.jsonl");
        for codec in ["dts", "iamf", "wav"] {
            let error = decode(&["--codec", codec], &input, &export).unwrap_err();
            assert!(
                error.to_string().contains("--metadata-payloads requires"),
                "{codec}: {error}"
            );
            assert!(!export.exists(), "{codec}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
