// SPDX-License-Identifier: Apache-2.0
use crate::input::InputReader;
use anyhow::{Result, anyhow};
use dca::parser::CORE_FRAME_HEADER_SIZE;
use decode_session::probe::{Start, dolby, dts, iamf};
use truehd::utils::crc::{CRC_MAJOR_SYNC_INFO_ALG, Crc16};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Codec {
    Auto,
    Truehd,
    Eac3,
    Dts,
    /// A standalone IAMF OBU stream (an IA sequence: its header, the
    /// descriptors, then temporal units). Decoded only by a build with the
    /// `iamf` feature.
    Iamf,
    /// Integer PCM in a WAV container (RIFF/WAVE, RF64, BW64 or Wave64):
    /// what a front end pipes in from a lossless track it decoded
    /// bit-exactly. Decoded only when it carries Auro-3D.
    Wav,
}

/// What `decode` and `info` say when asked for IAMF by a build without it.
pub const NO_IAMF: &str = "this build has no IAMF decoder; build with --features iamf";

/// What the probe reads first. A candidate start still undecided at its end
/// gets the bytes it asks for, up to [`PROBE_LIMIT`].
const PROBE_BUFFER_SIZE: usize = 8 * 1024;
/// The most the probe reads: the first read and the largest start any codec
/// needs (a DTS core frame and the sync word after it). Past the first read,
/// a start anywhere in this window is found too.
const PROBE_LIMIT: usize = PROBE_BUFFER_SIZE + dts::CORE_MAX_PROBE;
/// The least the probe reads on by, once it reads on.
const PROBE_STEP: usize = 4096;

static MAJOR_SYNC_CRC: Crc16 = Crc16::new(&CRC_MAJOR_SYNC_INFO_ALG);

/// An IA sequence header OBU (IAMF §3.5): OBU type 31 in the top five bits
/// of the header byte, a leb128 size (and an extension, when the header says
/// so), then the `iamf` code, the primary and the additional profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IamfSequenceHeader {
    /// Where the OBU starts.
    pub offset: usize,
    pub primary_profile: u8,
    pub additional_profile: u8,
}

/// The name of an IAMF profile number (§3.5), as Atmos Ranker shows it
/// after `IAMF `.
pub fn iamf_profile_name(profile: u8) -> &'static str {
    match profile {
        0 => "simple",
        1 => "base",
        2 => "base-enhanced",
        3 => "base-advanced",
        4 => "advanced-1",
        5 => "advanced-2",
        _ => "unknown",
    }
}

/// The IA sequence header the probe takes in `reader`'s input. With the
/// stream identified as IAMF, it is the header the probe identified it by,
/// read as the probe read it: the same scan, so no byte past the ones the
/// probe read. Otherwise (`--codec iamf` over a stream the probe would not
/// call IAMF), the first one the shared check claims in the probe's window,
/// read on the same way.
pub fn read_iamf_sequence_header(reader: &mut InputReader) -> Result<Option<IamfSequenceHeader>> {
    let Probed {
        mut buffer,
        mut ended,
        start,
    } = probe(reader)?;
    if let Some((Codec::Iamf, at)) = start {
        return Ok(iamf_sequence_header_at(&buffer, at));
    }
    let mut from = 0;
    loop {
        let complete = ended || buffer.len() >= PROBE_LIMIT;
        // With no IAMF candidate undecided, read on from the end, as the
        // probe does past a buffer with no start.
        let mut resume = buffer.len();
        let mut target = buffer.len().saturating_add(PROBE_STEP);
        for at in from..buffer.len() {
            match iamf::sequence_header(&buffer[at..]) {
                Start::Claim => {
                    if let Some(header) = iamf_sequence_header_at(&buffer, at) {
                        return Ok(Some(header));
                    }
                }
                // An earlier header may still be the stream's: decide it
                // first.
                Start::Need(n) if !complete => {
                    resume = at;
                    target = target.max(at.saturating_add(n));
                    break;
                }
                Start::Need(_) | Start::Reject => {}
            }
        }
        if complete {
            return Ok(None);
        }
        from = resume;
        ended = fill(reader, &mut buffer, target.min(PROBE_LIMIT))?;
    }
}

fn iamf_sequence_header_at(buffer: &[u8], offset: usize) -> Option<IamfSequenceHeader> {
    let header = *buffer.get(offset)?;
    // Type 31; a sequence header is never trimmed.
    if header >> 3 != 31 || header & 0x02 != 0 {
        return None;
    }
    let mut at = offset + 1;
    let size = read_leb128(buffer, &mut at)?;
    if header & 0x01 != 0 {
        let extension = read_leb128(buffer, &mut at)?;
        at = at.checked_add(usize::try_from(extension).ok()?)?;
    }
    if size < 6 || buffer.get(at..at + 4)? != b"iamf" {
        return None;
    }
    Some(IamfSequenceHeader {
        offset,
        primary_profile: *buffer.get(at + 4)?,
        additional_profile: *buffer.get(at + 5)?,
    })
}

/// A leb128 of at most eight bytes (IAMF §2.4) at `*at`, advancing past it.
fn read_leb128(buffer: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for i in 0..8 {
        let byte = *buffer.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// The codec of `reader`'s stream, and `reader` from its first byte again:
/// a file rewound, or what the probe read off anything else replayed
/// before the rest, so every consumer takes the whole input through its own
/// path, on the handle the probe opened.
pub fn probe_codec(mut reader: InputReader, hint: Codec) -> Result<(Codec, InputReader)> {
    if hint != Codec::Auto {
        return Ok((hint, reader));
    }

    let Probed { buffer, start, .. } = probe(&mut reader)?;
    let Some((codec, _)) = start else {
        anyhow::bail!(
            "no TrueHD, EAC3, DTS or IAMF stream start that validates (a frame or header \
             the decoder takes) nor WAV header found in first {} bytes; pass --codec explicitly",
            buffer.len()
        );
    };

    Ok((codec, reader.at_first_byte(buffer)?))
}

/// What the probe read and found.
struct Probed {
    /// The bytes read, from the input's first byte.
    buffer: Vec<u8>,
    /// Whether the input ended within them.
    ended: bool,
    /// The earliest validated start: its codec and offset.
    start: Option<(Codec, usize)>,
}

/// Read `reader`'s input until its earliest stream start is decided: 8 KiB,
/// then on, at least [`PROBE_STEP`] at a time and up to [`PROBE_LIMIT`],
/// while nothing in what it holds has validated.
fn probe(reader: &mut InputReader) -> Result<Probed> {
    let mut buffer = Vec::with_capacity(PROBE_BUFFER_SIZE);
    let mut ended = fill(reader, &mut buffer, PROBE_BUFFER_SIZE)?;
    // Where the scan resumes: every offset before it was ruled out, and a
    // rejected start stays rejected however many bytes follow it.
    let mut from = 0;
    let start = loop {
        let complete = ended || buffer.len() >= PROBE_LIMIT;
        let target = match detect_codec(&buffer, from, complete) {
            Scan::Found(codec, at) => break Some((codec, at)),
            Scan::None if complete => break None,
            Scan::None => {
                from = buffer.len();
                0
            }
            Scan::Need { at, total } => {
                from = at;
                total
            }
        };
        // At least a step more, whatever was asked: the end of the buffer
        // always asks for a few bytes (a TrueHD candidate is undecided before
        // its sync word), and reading those a few at a time would take
        // thousands of reads to reach the limit.
        let target = target.max(buffer.len().saturating_add(PROBE_STEP));
        ended = fill(reader, &mut buffer, target.min(PROBE_LIMIT))?;
    };
    Ok(Probed {
        buffer,
        ended,
        start,
    })
}

/// Read into `buffer` until it holds `target` bytes or the input ends:
/// whether it ended.
fn fill(reader: &mut InputReader, buffer: &mut Vec<u8>, target: usize) -> Result<bool> {
    while buffer.len() < target {
        let filled = buffer.len();
        buffer.resize(target, 0);
        let n = reader.read_chunk(&mut buffer[filled..])?;
        buffer.truncate(filled + n);
        if n == 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a scan of the probe buffer found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scan {
    /// The earliest validated start: this codec's, at this offset.
    Found(Codec, usize),
    /// The earliest candidate, at `at`, is undecided before the buffer holds
    /// `total` bytes.
    Need { at: usize, total: usize },
    /// No start.
    None,
}

/// The codec of the earliest validated stream start in `buffer`, scanning
/// from `from`: the same checks the realtime plugins' probes make
/// (`decode_session::probe`), so a sync word alone, which any payload may
/// hold, identifies nothing.
///
/// A candidate the bytes shown cannot decide stops the scan, as it stops a
/// host's router, and asks for more. When the input is `complete`, such a
/// candidate is no start, and the scan goes on.
///
/// A WAV header is the one thing a stream can only open with, and the audio
/// after it is PCM that may hold any byte pattern: it decides at once.
fn detect_codec(buffer: &[u8], from: usize, complete: bool) -> Scan {
    if crate::pcm::is_wav(buffer) {
        return Scan::Found(Codec::Wav, 0);
    }
    for at in from..buffer.len() {
        let s = &buffer[at..];
        // Two codecs could both claim one offset only in contrived bytes (a
        // TrueHD access unit is located 4 bytes before its sync word, an IAMF
        // extension may hold anything). Then the order is the one a tie took
        // before validation: the longest signature first, IAMF's (the header,
        // `iamf` and the profiles), then TrueHD's and DTS's, then E-AC-3's.
        // Among the checks that have decided, that is: a claim is not held
        // back by an earlier check still undecided at the same offset.
        let starts = [
            (Codec::Iamf, iamf::sequence_header(s)),
            (Codec::Truehd, dolby::truehd_start(s, major_sync_crc)),
            (
                Codec::Dts,
                dts::start(s, CORE_FRAME_HEADER_SIZE, dts_frame_size),
            ),
            (Codec::Eac3, dolby::eac3_start(s, eac3::raw_frame_size)),
        ];
        if let Some(&(codec, _)) = starts.iter().find(|(_, start)| *start == Start::Claim) {
            return Scan::Found(codec, at);
        }
        if !complete {
            let total = starts
                .iter()
                .filter_map(|(_, start)| match start {
                    Start::Need(n) => Some(at.saturating_add(*n)),
                    _ => None,
                })
                .min();
            if let Some(total) = total {
                return Scan::Need { at, total };
            }
        }
    }
    Scan::None
}

/// The TrueHD major sync checksum the decoder's extractor checks.
fn major_sync_crc(info: &[u8]) -> u16 {
    MAJOR_SYNC_CRC.update(MAJOR_SYNC_CRC.init, info)
}

/// The frame size the DTS core parser reads from a header.
fn dts_frame_size(header: &[u8]) -> Option<usize> {
    dca::parse_header(header).ok().map(|info| info.frame_size)
}

pub fn describe_codec(codec: Codec) -> &'static str {
    match codec {
        Codec::Auto => "auto",
        Codec::Truehd => "TrueHD",
        Codec::Eac3 => "EAC3",
        Codec::Dts => "DTS",
        Codec::Iamf => "IAMF",
        Codec::Wav => "PCM",
    }
}

#[allow(dead_code)]
pub(crate) fn ensure_resolved(codec: Codec) -> Result<Codec> {
    if codec == Codec::Auto {
        Err(anyhow!("codec auto-detection did not resolve to a concrete codec"))
    } else {
        Ok(codec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use truehd::process::{EXAMPLE_DATA, EXAMPLE_DATA_FBB};

    const EAC3: &[u8] = include_bytes!("../tests/fixtures/joc_atmos_1s.eac3");
    const DTS: &[u8] = include_bytes!("../tests/fixtures/dts_core_tone_10f.dts");

    /// The head of a standalone IAMF stream as harlettizer writes it: the
    /// sequence header (`iamf`, advanced-2 twice), then a codec config.
    const IAMF_HEAD: [u8; 12] = [0xF8, 0x06, b'i', b'a', b'm', b'f', 5, 5, 0x00, 0x02, 0, 0];

    fn detect(buffer: &[u8]) -> Option<Codec> {
        match detect_codec(buffer, 0, true) {
            Scan::Found(codec, _) => Some(codec),
            _ => None,
        }
    }

    /// A reader that hands out `chunk` bytes at most per read, as a pipe may.
    fn trickle(bytes: Vec<u8>, chunk: usize) -> InputReader {
        struct Trickle(std::io::Cursor<Vec<u8>>, usize);
        impl std::io::Read for Trickle {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = buf.len().min(self.1);
                self.0.read(&mut buf[..n])
            }
        }
        InputReader::from_reader(Box::new(Trickle(std::io::Cursor::new(bytes), chunk)), true)
    }

    #[test]
    fn detects_each_codec_from_its_stream() {
        assert_eq!(detect(EXAMPLE_DATA), Some(Codec::Truehd));
        assert_eq!(detect(EXAMPLE_DATA_FBB), Some(Codec::Truehd));
        assert_eq!(detect(EAC3), Some(Codec::Eac3));
        assert_eq!(detect(DTS), Some(Codec::Dts));
        assert_eq!(detect(&IAMF_HEAD), Some(Codec::Iamf));
    }

    /// A sync word alone, which any payload may hold, identifies nothing:
    /// the frame or header behind it must be one the decoder takes.
    #[test]
    fn a_bare_sync_word_is_not_a_stream() {
        for pattern in [
            &[0xF8, 0x72, 0x6F, 0xBA][..],
            &[0xF8, 0x72, 0x6F, 0xBB][..],
            &[0x7F, 0xFE, 0x80, 0x01][..],
            &[0x64, 0x58, 0x20, 0x25][..],
            &[0x0B, 0x77][..],
        ] {
            let mut buf = vec![0u8; 64];
            buf[8..8 + pattern.len()].copy_from_slice(pattern);
            assert_eq!(detect(&buf), None, "pattern {pattern:02X?}");
        }
    }

    /// The earliest validated start wins, whatever sync words come before
    /// it in bytes that do not validate.
    #[test]
    fn the_earliest_validated_start_wins() {
        let mut buf = vec![0x0B, 0x77, 0x00, 0x00, 0x7F, 0xFE, 0x80, 0x01];
        buf.extend_from_slice(EAC3);
        assert_eq!(detect(&buf), Some(Codec::Eac3));
        let mut buf = DTS[..4096].to_vec();
        buf.extend_from_slice(EAC3);
        assert_eq!(detect(&buf), Some(Codec::Dts));
        let mut buf = vec![0x5A; 1001];
        buf.extend_from_slice(EAC3);
        assert_eq!(detect(&buf), Some(Codec::Eac3));
    }

    /// A start the bytes shown cannot decide asks for more, as a host's
    /// router waits; at the end of the input it is no start.
    #[test]
    fn an_undecided_start_asks_for_more() {
        let frame = 428;
        assert_eq!(
            detect_codec(&DTS[..frame], 0, false),
            Scan::Need {
                at: 0,
                total: frame + 4
            },
            "a core frame waits for the sync word after it"
        );
        assert_eq!(
            detect_codec(&DTS[..frame + 4], 0, false),
            Scan::Found(Codec::Dts, 0)
        );
        assert_eq!(detect_codec(&DTS[..frame], 0, true), Scan::None);
        assert_eq!(
            detect_codec(&[0x0B], 0, false),
            Scan::Need { at: 0, total: 2 }
        );
        // Counted from the start of the buffer, not of the candidate.
        let mut late = vec![0x5A; 5];
        late.extend_from_slice(&DTS[..frame]);
        assert_eq!(
            detect_codec(&late, 0, false),
            Scan::Need {
                at: 5,
                total: 5 + frame + 4
            }
        );
        // A scan resumes where it is told: what came before was ruled out.
        assert_eq!(detect_codec(&late, 6, true), Scan::None);
    }

    /// A start the first read leaves undecided is read on, and an input
    /// that cannot be rewound comes back whole from its first byte, the
    /// probe's bytes replayed (`from_bytes` never rewinds; a rewound file is
    /// `a_probed_file_reads_as_one_just_opened`).
    #[test]
    fn the_probe_reads_on_for_an_undecided_start() {
        let mut stream = vec![0u8; PROBE_BUFFER_SIZE - 2];
        stream.extend_from_slice(DTS);
        for pipe in [true, false] {
            let (codec, mut input) =
                probe_codec(InputReader::from_bytes(stream.clone(), pipe), Codec::Auto)
                    .expect("a DTS stream after the first read");
            assert_eq!(codec, Codec::Dts);
            assert!(input.read_all().unwrap() == stream, "pipe: {pipe}");
        }
        // The undecided start is the only one: one core frame and the next
        // frame's sync word, cut there.
        let mut only = vec![0u8; PROBE_BUFFER_SIZE - 2];
        only.extend_from_slice(&DTS[..428 + 4]);
        let (codec, _) = probe_codec(InputReader::from_bytes(only, true), Codec::Auto)
            .expect("the start the first read left undecided");
        assert_eq!(codec, Codec::Dts);
    }

    /// A probed file reads as one just opened, chunk for chunk: a report
    /// that counts by chunk (IAMF `info`, TrueHD's data rate) gives what it
    /// gave before the probe read anything.
    #[test]
    fn a_probed_file_reads_as_one_just_opened() {
        fn chunks(mut input: InputReader) -> Vec<Vec<u8>> {
            let mut buffer = vec![0u8; 64 * 1024];
            let mut chunks = Vec::new();
            loop {
                let n = input.read_chunk(&mut buffer).unwrap();
                if n == 0 {
                    return chunks;
                }
                chunks.push(buffer[..n].to_vec());
            }
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/joc_atmos_1s.eac3");
        let opened = InputReader::new(&path).unwrap();
        assert!(opened.can_rewind());
        let (codec, probed) = probe_codec(opened, Codec::Auto).unwrap();
        assert_eq!(codec, Codec::Eac3);
        let fresh = chunks(InputReader::new(&path).unwrap());
        assert!(fresh.len() > 1, "the fixture spans several chunks");
        assert!(chunks(probed) == fresh);
    }

    /// Bytes where no start validates are read up to the limit, no further.
    #[test]
    fn the_probe_stops_at_its_limit() {
        let mut stream = vec![0u8; PROBE_LIMIT + 4096];
        // A core sync word at the end of the first read, never validating:
        // the probe reads on for it, then for what follows, to its limit.
        stream[PROBE_BUFFER_SIZE - 4..PROBE_BUFFER_SIZE].copy_from_slice(&[0x7F, 0xFE, 0x80, 0x01]);
        let error = probe_codec(InputReader::from_bytes(stream, true), Codec::Auto)
            .unwrap_err()
            .to_string();
        assert!(error.contains("pass --codec explicitly"), "{error}");
        let read: usize = error
            .split("first ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|n| n.parse().ok())
            .expect("the error says how much was read");
        // The sync word at the end of the first read was read on, and
        // nothing past the limit.
        assert!(read > PROBE_BUFFER_SIZE && read <= PROBE_LIMIT, "{error}");
        let (codec, mut input) =
            probe_codec(InputReader::from_bytes(vec![1; 16], true), Codec::Dts).unwrap();
        assert_eq!(codec, Codec::Dts, "an explicit codec is not probed");
        assert_eq!(input.read_all().unwrap(), vec![1; 16]);
    }

    /// The IA sequence header [`read_iamf_sequence_header`] takes in
    /// `bytes`, read as a pipe.
    fn iamf_header(bytes: &[u8]) -> Option<IamfSequenceHeader> {
        read_iamf_sequence_header(&mut InputReader::from_bytes(bytes.to_vec(), true)).unwrap()
    }

    #[test]
    fn detects_an_iamf_sequence_header() {
        assert_eq!(
            iamf_header(&IAMF_HEAD),
            Some(IamfSequenceHeader {
                offset: 0,
                primary_profile: 5,
                additional_profile: 5
            })
        );
        // Redundant copy flag, two-byte size: still one.
        let mut redundant = vec![0xFC, 0x86, 0x00];
        redundant.extend_from_slice(b"iamf\x00\x01");
        assert_eq!(
            iamf_header(&redundant).map(|h| (h.primary_profile, h.additional_profile)),
            Some((0, 1))
        );
        assert_eq!(detect(&redundant), Some(Codec::Iamf));
        // TrueHD's sync shares only its first byte: not a header.
        assert_eq!(iamf_header(&[0xF8, 0x72, 0x6F, 0xBA]), None);
    }

    /// The probe reads on past a first read with no start in it: a header
    /// that starts past it is the stream's, and the one reported.
    #[test]
    fn an_iamf_header_past_the_first_read_is_the_one_taken() {
        let mut stream = vec![0; PROBE_BUFFER_SIZE + 808];
        stream.extend_from_slice(&IAMF_HEAD);
        assert_eq!(detect(&stream), Some(Codec::Iamf));
        assert_eq!(
            iamf_header(&stream).map(|h| h.offset),
            Some(PROBE_BUFFER_SIZE + 808)
        );
    }

    /// `--codec iamf` over a stream whose earliest start is another codec's:
    /// the first IA sequence header after it is reported, the bytes past the
    /// probe's first read included.
    #[test]
    fn an_explicit_iamf_reads_past_another_codecs_start() {
        // Within the first read: after a DTS stream.
        let stream = [DTS, &IAMF_HEAD[..]].concat();
        assert_eq!(detect(&stream), Some(Codec::Dts));
        assert_eq!(iamf_header(&stream).map(|h| h.offset), Some(DTS.len()));
        // Past it, with no candidate in it to read on for: after a WAV
        // header, which decides at once, and zeros.
        let mut stream = b"RIFF\0\0\0\0WAVE".to_vec();
        stream.resize(PROBE_BUFFER_SIZE + 808, 0);
        stream.extend_from_slice(&IAMF_HEAD);
        assert_eq!(detect(&stream), Some(Codec::Wav));
        assert_eq!(
            iamf_header(&stream).map(|h| h.offset),
            Some(PROBE_BUFFER_SIZE + 808)
        );
    }

    /// An extension may hold bytes that read as the start of another
    /// header, undecided where this one's payload ends: the header is still
    /// found, not held back to the end of the probe's window.
    #[test]
    fn an_iamf_header_whose_extension_reads_as_another_start_is_found() {
        let mut stream = vec![
            0xF9, 0x0E, 0x07, 0xF9, 0xFF, 0xFF, 0x7F, 0xFF, 0xFF, 0x03, b'i', b'a', b'm', b'f', 1,
            1,
        ];
        stream.resize(25_000, 0);
        for pipe in [false, true] {
            let (codec, _) =
                probe_codec(InputReader::from_bytes(stream.clone(), pipe), Codec::Auto).unwrap();
            assert_eq!(codec, Codec::Iamf);
        }
    }

    /// FLAC or PCM payloads may hold any byte pattern: the stream's own
    /// header, at its first byte, is the earliest.
    #[test]
    fn an_iamf_stream_wins_over_a_stream_in_its_payload() {
        let mut buf = IAMF_HEAD.to_vec();
        buf.extend_from_slice(DTS);
        assert_eq!(detect(&buf), Some(Codec::Iamf));
    }

    /// PCM may hold any byte pattern, a whole stream included: the header,
    /// at the first byte, decides.
    #[test]
    fn a_wav_header_wins_over_a_stream_in_its_payload() {
        for head in [
            &b"RIFF\0\0\0\0WAVE"[..],
            &b"RF64\xFF\xFF\xFF\xFFWAVE"[..],
            &b"BW64\xFF\xFF\xFF\xFFWAVE"[..],
        ] {
            let mut buf = head.to_vec();
            buf.extend_from_slice(DTS);
            assert_eq!(detect(&buf), Some(Codec::Wav));
        }
    }

    #[test]
    fn empty_buffer_detects_nothing() {
        assert_eq!(detect_codec(&[], 0, false), Scan::None);
        assert_eq!(detect_codec(&[], 0, true), Scan::None);
    }

    /// The scan resumes where it stopped: each offset is judged about once,
    /// so bytes built to keep every check busy cannot stall the probe. This
    /// input (E-AC-3 headers of 4096-byte frames every 7 bytes, CRCs that
    /// never hold) took about 30 s in a release build when each read rescanned
    /// from the start; it takes milliseconds.
    #[test]
    fn the_probe_judges_each_offset_once() {
        let unit = [0x0B, 0x77, 0x07, 0xFF, 0x30, 0x80, 0x11];
        let stream: Vec<u8> = unit.iter().copied().cycle().take(PROBE_LIMIT + 7).collect();
        let started = std::time::Instant::now();
        assert!(probe_codec(trickle(stream, 4096), Codec::Auto).is_err());
        let took = started.elapsed();
        // A wide margin over the milliseconds a debug build takes.
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
    }

    /// Past the first read the probe reads on in steps, not by the few
    /// bytes the end of its buffer asks for.
    #[test]
    fn the_probe_reads_on_in_steps() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Counted(std::io::Cursor<Vec<u8>>, Arc<AtomicUsize>);
        impl std::io::Read for Counted {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.1.fetch_add(1, Ordering::Relaxed);
                self.0.read(buf)
            }
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let reader = Counted(
            std::io::Cursor::new(vec![0; PROBE_LIMIT * 2]),
            reads.clone(),
        );
        assert!(
            probe_codec(
                InputReader::from_reader(Box::new(reader), true),
                Codec::Auto
            )
            .is_err()
        );
        // The first read, then a step at a time to the limit.
        let most = 1 + (PROBE_LIMIT - PROBE_BUFFER_SIZE).div_ceil(PROBE_STEP);
        let reads = reads.load(Ordering::Relaxed);
        assert!(reads <= most, "{reads} reads");
    }

    /// Every codec through the whole probe, from a pipe that hands out a
    /// few bytes per read: detected, and the input comes back whole from its
    /// first byte.
    #[test]
    fn every_codec_is_probed_through_short_reads() {
        let mut coreless = vec![0x64, 0x58, 0x20, 0x25];
        // A DTS extension substream header (narrow fields, 16 bytes, frame
        // 2000) with its CRC, then padding to the frame size.
        let bits: u64 = (15u64 << (64 - 11 - 8)) | (1999u64 << (64 - 19 - 16));
        coreless.extend_from_slice(&bits.to_be_bytes()[..6]);
        coreless.resize(14, 0);
        let crc = decode_session::probe::dts::crc16_ccitt(&coreless[5..14]);
        coreless.extend_from_slice(&crc.to_be_bytes());
        coreless.resize(2000, 0);
        let mut iamf = IAMF_HEAD.to_vec();
        iamf.resize(64, 0);
        for (name, stream, codec) in [
            ("truehd", EXAMPLE_DATA.to_vec(), Codec::Truehd),
            ("mlp", EXAMPLE_DATA_FBB.to_vec(), Codec::Truehd),
            ("eac3", EAC3.to_vec(), Codec::Eac3),
            ("dts core", DTS.to_vec(), Codec::Dts),
            ("dts substream", coreless, Codec::Dts),
            ("iamf", iamf, Codec::Iamf),
        ] {
            for chunk in [1, 3, 4096] {
                let (found, mut input) = probe_codec(trickle(stream.clone(), chunk), Codec::Auto)
                    .unwrap_or_else(|e| panic!("{name}, reads of {chunk}: {e}"));
                assert_eq!(found, codec, "{name}, reads of {chunk}");
                assert!(
                    input.read_all().unwrap() == stream,
                    "{name}, reads of {chunk}"
                );
            }
        }
    }
}
