// SPDX-License-Identifier: Apache-2.0
//! The object-metadata payloads of a stream, exported as they were sent.
//!
//! `.atmos.metadata` is a projection: it states what changed, so a payload
//! that repeats the one before it leaves no trace, and what the text has no
//! field for is lost. `--metadata-payloads` writes the payloads themselves
//! (Evolution payload id 11, `emdf_payload_id` 11 in E-AC-3), each with its
//! place on the timeline of the decoded audio. The file format is described
//! in docs/harletty-cli.md, "Metadata payloads".

use crate::codec_probe::Codec;
use anyhow::{Context, Result};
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
}

impl From<Box<DecodedAccessUnit>> for CarriedUnit {
    fn from(decoded: Box<DecodedAccessUnit>) -> Self {
        Self {
            decoded,
            payloads: Vec::new(),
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
    path: PathBuf,
    codec: &'static str,
    strict: bool,
    file: BufWriter<File>,
    header_written: bool,
    line: String,
    /// The first payload the text writer refused, where text was asked for.
    text_refused: Option<UnsupportedPayload>,
    text_stopped: bool,
}

impl PayloadExport {
    /// Creates the file, so that a path that cannot be written fails before
    /// anything is decoded.
    pub fn create(path: &Path, codec: &'static str, strict: bool) -> Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            codec,
            strict,
            file: open(path)?,
            header_written: false,
            line: String::new(),
            text_refused: None,
            text_stopped: false,
        })
    }

    /// Goes on in the file of a new segment, `<stem><suffix>.<extension>`.
    pub fn start_segment(&mut self, suffix: &str, sample_rate: u32) -> Result<()> {
        self.finish_file(sample_rate)?;
        self.file = open(&super::output::with_suffix(&self.path, suffix))?;
        self.header_written = false;
        Ok(())
    }

    /// Writes one payload whose sample offset counts from `sample`.
    pub fn write(&mut self, sample: u64, bytes: &[u8], sample_rate: u32) -> Result<()> {
        self.write_header(sample_rate)?;
        self.line.clear();
        write!(self.line, "{{\"sample\":{sample},\"payload\":\"")?;
        for byte in bytes {
            write!(self.line, "{byte:02x}")?;
        }
        self.line.push_str("\"}\n");
        self.file.write_all(self.line.as_bytes())?;
        Ok(())
    }

    /// What to do about a payload the text writer cannot project: without an
    /// export, or with `--strict`, the decode ends there. An export goes on
    /// to the end of the stream, the text staying what it was at the refusal,
    /// and [`Self::finish`] reports it when text was asked for.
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

    /// Completes the file; an error when the text asked for is incomplete.
    pub fn finish(&mut self, sample_rate: u32) -> Result<()> {
        self.finish_file(sample_rate)?;
        match self.text_refused.take() {
            Some(refusal) => Err(anyhow::Error::new(refusal).context(
                "the metadata payloads are complete, but the metadata text stops at the \
                 first payload it cannot express",
            )),
            None => Ok(()),
        }
    }

    fn finish_file(&mut self, sample_rate: u32) -> Result<()> {
        self.write_header(sample_rate)?;
        self.file.flush()?;
        Ok(())
    }

    fn write_header(&mut self, sample_rate: u32) -> Result<()> {
        if !self.header_written {
            writeln!(
                self.file,
                "{{\"format\":\"{FORMAT_NAME}\",\"version\":{FORMAT_VERSION},\
                 \"codec\":\"{}\",\"sample_rate\":{sample_rate}}}",
                self.codec
            )?;
            self.header_written = true;
        }
        Ok(())
    }
}

fn open(path: &Path) -> Result<BufWriter<File>> {
    log::info!("Creating metadata payload file: {}", path.display());
    let file = File::create(path)
        .with_context(|| format!("cannot create the metadata payload file {}", path.display()))?;
    Ok(BufWriter::new(file))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::cli::command::{Cli, Commands};
    use crate::cli::decode::cmd_decode;
    use clap::Parser as _;
    use truehd::process::EXAMPLE_DATA;
    use truehd::structs::evolution::{EvoFrame, EvoPayload};
    use truehd::structs::extra_data::ExtraData;
    use truehd::structs::oamd;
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
        const SYNC: usize = 20;
        const CONTINUATION: usize = 100;
        const EVOLUTION_FLAG: u8 = 0x10;
        let mut bytes = EXAMPLE_DATA.to_vec();
        bytes[SYNC + 10] |= EVOLUTION_FLAG;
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

    fn out_dir(test: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("harletty-payloads-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn decode(options: &[&str], input: &Path, export: &Path) -> Result<()> {
        let cli = Cli::try_parse_from(
            ["harletty", "decode"]
                .into_iter()
                .chain(options.iter().copied())
                .chain(["--metadata-payloads", export.to_str().unwrap()])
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
