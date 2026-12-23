// SPDX-License-Identifier: GPL-3.0-or-later
//! Where a Dolby stream starts:
//!
//! - **TrueHD / MLP**: an access unit whose major sync (FBA or FBB, four
//!   bytes in) has a valid `major_sync_info` checksum, the one the decoder's
//!   own extractor checks. For FBA the checksum follows the optional
//!   `extra_channel_meaning` extension (2 × (n + 1) bytes, n on 4 bits), so
//!   a start is decided within [`TRUEHD_MAX_PROBE`] bytes.
//! - **E-AC-3 / AC-3**: the sync word, a header the decoder's framing takes
//!   (bit stream id, frame size and sample rate codes), and the frame CRC
//!   over the whole frame: within one frame, [`EAC3_MAX_PROBE`] bytes at
//!   most.
//!
//! The byte-swapped E-AC-3 sync word is not claimed: the raw framing does
//! not read that order.
//!
//! The caller passes what only the decoders know: the major sync checksum
//! (`major_sync_crc`, over the `major_sync_info` bytes before it) and the
//! frame size the E-AC-3 / AC-3 framing reads from a header
//! (`eac3_frame_size`, `None` for a header it does not take).

use super::{Start, sync_prefix};

/// The most bytes a TrueHD start needs: the access-unit header, the major
/// sync info with the longest `extra_channel_meaning` extension, its CRC.
pub const TRUEHD_MAX_PROBE: usize = 4 + 28 + 30 + 2;
/// The most bytes an E-AC-3 start needs: its largest frame (2048 words).
pub const EAC3_MAX_PROBE: usize = 4096;

/// The access-unit header in front of a major sync.
const AU_HEADER: usize = 4;
/// The major sync word but its last byte, which says FBA (TrueHD) or FBB
/// (MLP).
const MAJOR_SYNC_PREFIX: [u8; 3] = [0xF8, 0x72, 0x6F];
const FORMAT_FBA: u8 = 0xBA;
const FORMAT_FBB: u8 = 0xBB;
/// The E-AC-3 / AC-3 sync word.
const EAC3_SYNC: [u8; 2] = [0x0B, 0x77];
/// The fewest header bytes the E-AC-3 framing reads: what `eac3_frame_size`
/// is shown at least.
pub const EAC3_HEADER: usize = 7;

/// A Dolby stream start at the first byte of `s`: TrueHD's or E-AC-3's.
#[inline]
pub fn start(
    s: &[u8],
    major_sync_crc: impl Fn(&[u8]) -> u16,
    eac3_frame_size: impl Fn(&[u8]) -> Option<usize>,
) -> Start {
    match (
        truehd_start(s, major_sync_crc),
        eac3_start(s, eac3_frame_size),
    ) {
        (Start::Claim, _) | (_, Start::Claim) => Start::Claim,
        (Start::Need(a), Start::Need(b)) => Start::Need(a.min(b)),
        (Start::Need(n), Start::Reject) | (Start::Reject, Start::Need(n)) => Start::Need(n),
        (Start::Reject, Start::Reject) => Start::Reject,
    }
}

/// A TrueHD (or MLP) access unit with a valid major sync at `s`.
pub fn truehd_start(s: &[u8], major_sync_crc: impl Fn(&[u8]) -> u16) -> Start {
    let sync = s.get(AU_HEADER..).unwrap_or_default();
    let shown = sync.len().min(MAJOR_SYNC_PREFIX.len());
    if sync[..shown] != MAJOR_SYNC_PREFIX[..shown] {
        return Start::Reject;
    }
    let Some(&format) = s.get(AU_HEADER + 3) else {
        return Start::Need(AU_HEADER + 4);
    };
    // The major sync info's length before its CRC, as the decoder's
    // extractor reads it: FBB has no extension.
    let info_len = match format {
        FORMAT_FBB => 26,
        FORMAT_FBA => {
            let (Some(&flags), Some(&extension)) = (s.get(29), s.get(30)) else {
                return Start::Need(31);
            };
            if flags & 0x01 == 0 {
                26
            } else {
                28 + usize::from((extension >> 3) & 0x1E)
            }
        }
        _ => return Start::Reject,
    };
    let end = AU_HEADER + info_len + 2;
    if s.len() < end {
        return Start::Need(end);
    }
    // An access unit that cannot hold its header, major sync, CRC and one
    // substream directory entry is not one.
    let access_unit_len = usize::from(u16::from_be_bytes([s[0], s[1]]) & 0x0FFF) << 1;
    if access_unit_len < info_len + 8 {
        return Start::Reject;
    }
    let info = &s[AU_HEADER..AU_HEADER + info_len];
    let crc = u16::from_be_bytes([s[AU_HEADER + info_len], s[AU_HEADER + info_len + 1]]);
    if major_sync_crc(info) == crc {
        Start::Claim
    } else {
        Start::Reject
    }
}

/// An E-AC-3 or AC-3 syncframe at `s` whose CRC checks.
pub fn eac3_start(s: &[u8], eac3_frame_size: impl Fn(&[u8]) -> Option<usize>) -> Start {
    if let Some(start) = sync_prefix(s, &EAC3_SYNC) {
        return start;
    }
    if s.len() < EAC3_HEADER {
        return Start::Need(EAC3_HEADER);
    }
    // The raw framing's own header rules, from the caller.
    let Some(frame_size) = eac3_frame_size(s) else {
        return Start::Reject;
    };
    if frame_size < EAC3_HEADER + 2 {
        return Start::Reject;
    }
    if s.len() < frame_size {
        return Start::Need(frame_size);
    }
    // crc1 (AC-3) and crc2 leave the CRC of everything after the sync word
    // at zero.
    if crc16_ansi(&s[2..frame_size]) == 0 {
        Start::Claim
    } else {
        Start::Reject
    }
}

/// CRC-16, polynomial 0x8005, MSB first, initial value 0: the E-AC-3 / AC-3
/// frame CRC.
fn crc16_ansi(data: &[u8]) -> u16 {
    static TABLE: [u16; 256] = {
        let mut table = [0u16; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = (i as u16) << 8;
            let mut bit = 0;
            while bit < 8 {
                crc = if crc & 0x8000 != 0 {
                    (crc << 1) ^ 0x8005
                } else {
                    crc << 1
                };
                bit += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };
    data.iter().fold(0u16, |crc, &byte| {
        (crc << 8) ^ TABLE[usize::from((crc >> 8) as u8 ^ byte)]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in checksum: the checker must compare the CRC the stream
    /// carries with what the caller computes over the major sync info.
    fn xor_crc(info: &[u8]) -> u16 {
        info.iter()
            .fold(0u16, |crc, &b| crc.rotate_left(3) ^ u16::from(b))
    }

    fn truehd_au(extension: Option<u8>) -> Vec<u8> {
        let mut au = vec![0u8; 256];
        au[1] = 0x80; // access_unit_length 128 words
        au[4..8].copy_from_slice(&[0xF8, 0x72, 0x6F, 0xBA]);
        let info_len = match extension {
            Some(n) => {
                au[29] = 0x01;
                au[30] = n << 4;
                28 + 2 * usize::from(n)
            }
            None => 26,
        };
        let crc = xor_crc(&au[4..4 + info_len]);
        au[4 + info_len..6 + info_len].copy_from_slice(&crc.to_be_bytes());
        au
    }

    #[test]
    fn a_truehd_start_is_decided_on_the_callers_checksum() {
        let au = truehd_au(None);
        assert_eq!(truehd_start(&au, xor_crc), Start::Claim);
        assert_eq!(truehd_start(&au, |_| 0x1234), Start::Reject);
        // Undecided until the checksum is there: 4 + 26 + 2 bytes.
        assert_eq!(truehd_start(&au[..31], xor_crc), Start::Need(32));
        assert_eq!(truehd_start(&au[..7], xor_crc), Start::Need(8));
        // The extension flag is read before the length is known.
        assert_eq!(truehd_start(&au[..29], xor_crc), Start::Need(31));
        let long = truehd_au(Some(15));
        assert_eq!(truehd_start(&long, xor_crc), Start::Claim);
        assert_eq!(truehd_start(&long[..63], xor_crc), Start::Need(64));
        assert_eq!(TRUEHD_MAX_PROBE, 64);
    }

    #[test]
    fn a_truehd_start_needs_an_access_unit_that_holds_it() {
        let mut au = truehd_au(None);
        au[1] = 16; // 32 bytes: no room for one substream entry after the sync
        assert_eq!(truehd_start(&au, xor_crc), Start::Reject);
        let mut au = truehd_au(None);
        au[7] = 0xBC; // neither FBA nor FBB
        assert_eq!(truehd_start(&au, xor_crc), Start::Reject);
    }

    /// An AC-3 style frame whose CRC over everything after the sync word is
    /// zero: a two-byte trailer chosen to cancel the rest.
    fn eac3_frame(size: usize) -> Vec<u8> {
        let mut frame = vec![0u8; size];
        frame[0..2].copy_from_slice(&[0x0B, 0x77]);
        for (i, b) in frame[2..size - 2].iter_mut().enumerate() {
            *b = (i * 7 + 3) as u8;
        }
        // Find the trailer that zeroes the CRC.
        for trailer in 0..=u16::MAX {
            frame[size - 2..].copy_from_slice(&trailer.to_be_bytes());
            if crc16_ansi(&frame[2..]) == 0 {
                return frame;
            }
        }
        unreachable!("a CRC-16 trailer always exists")
    }

    #[test]
    fn an_eac3_start_is_decided_on_the_frame_crc() {
        let frame = eac3_frame(64);
        assert_eq!(eac3_start(&frame, |_| Some(64)), Start::Claim);
        assert_eq!(eac3_start(&frame[..63], |_| Some(64)), Start::Need(64));
        assert_eq!(eac3_start(&frame[..6], |_| Some(64)), Start::Need(7));
        assert_eq!(eac3_start(&frame[..1], |_| Some(64)), Start::Need(2));
        // A header the framing does not take, or too small to be a frame.
        assert_eq!(eac3_start(&frame, |_| None), Start::Reject);
        assert_eq!(eac3_start(&frame, |_| Some(8)), Start::Reject);
        // Even when the CRC over a frame that small holds.
        let tiny = eac3_frame(EAC3_HEADER + 1);
        assert_eq!(crc16_ansi(&tiny[2..]), 0);
        assert_eq!(eac3_start(&tiny, |_| Some(tiny.len())), Start::Reject);
        let smallest = eac3_frame(EAC3_HEADER + 2);
        assert_eq!(
            eac3_start(&smallest, |_| Some(smallest.len())),
            Start::Claim
        );
        let mut bad = frame.clone();
        bad[20] ^= 1;
        assert_eq!(eac3_start(&bad, |_| Some(64)), Start::Reject);
        assert_eq!(eac3_start(&[0x77, 0x0B], |_| Some(64)), Start::Reject);
    }

    #[test]
    fn a_dolby_start_is_either_codecs() {
        let au = truehd_au(None);
        let frame = eac3_frame(64);
        assert_eq!(start(&au, xor_crc, |_| Some(64)), Start::Claim);
        assert_eq!(start(&frame, xor_crc, |_| Some(64)), Start::Claim);
        assert_eq!(start(&[0x00; 8], xor_crc, |_| Some(64)), Start::Reject);
        // Undecided for one, rejected by the other: undecided.
        assert_eq!(start(&frame[..10], xor_crc, |_| Some(64)), Start::Need(64));
    }
}
