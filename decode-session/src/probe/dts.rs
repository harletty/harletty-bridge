// SPDX-License-Identifier: GPL-3.0-or-later
//! Where a DTS stream starts:
//!
//! - **Core frame**: the sync word, a header the decoder's own parser takes,
//!   and the next frame's sync word (a core, or the extension substream of a
//!   DTS-HD frame) at the declared frame size: within one frame and four
//!   bytes, [`CORE_MAX_PROBE`] at most. The header CRC is optional in the
//!   format and not relied on.
//! - **Extension substream with no core before it** (a stream read from its
//!   substream, or one that has no core): the substream sync word, the header
//!   size and frame size fields, and the header CRC: within the header,
//!   [`SUBSTREAM_MAX_PROBE`] at most. The frame itself may be longer than
//!   anything a host buffers.
//!
//! Like the decoder, it reads the 16-bit big-endian form only.
//!
//! The caller passes what only the decoder knows: how many bytes its core
//! header parser reads (`core_header_len`), and the frame size it reads from
//! them (`core_frame_size`, `None` for a header it does not take).

use super::{Start, sync_prefix};

/// The most bytes a core start needs: the largest frame (14-bit size) and
/// the next frame's sync word.
pub const CORE_MAX_PROBE: usize = (1 << 14) + 4;
/// The most bytes a substream start needs: its largest header (12-bit size).
pub const SUBSTREAM_MAX_PROBE: usize = 1 << 12;

/// The core frame sync word.
pub const CORE_SYNC: [u8; 4] = 0x7FFE_8001u32.to_be_bytes();
/// The extension substream sync word.
pub const SUBSTREAM_SYNC: [u8; 4] = 0x6458_2025u32.to_be_bytes();
/// The substream header bytes that hold its size fields: 75 bits at most.
const SUBSTREAM_FIELDS: usize = 10;

/// A DTS stream start at the first byte of `s`: a core frame's or a
/// coreless extension substream's.
#[inline]
pub fn start(
    s: &[u8],
    core_header_len: usize,
    core_frame_size: impl Fn(&[u8]) -> Option<usize>,
) -> Start {
    match s.first() {
        Some(&byte) if byte == CORE_SYNC[0] => core_start(s, core_header_len, core_frame_size),
        Some(&byte) if byte == SUBSTREAM_SYNC[0] => substream_start(s),
        _ => Start::Reject,
    }
}

/// A core frame at `s`, followed by the next frame's sync word.
pub fn core_start(
    s: &[u8],
    core_header_len: usize,
    core_frame_size: impl Fn(&[u8]) -> Option<usize>,
) -> Start {
    if let Some(start) = sync_prefix(s, &CORE_SYNC) {
        return start;
    }
    if s.len() < core_header_len {
        return Start::Need(core_header_len);
    }
    // Every field the parser reads fits in the header's minimum size. A frame
    // cannot be shorter than its own header (the decoder's parser never says
    // so; the check keeps the next sync word past this one whatever it says).
    let Some(frame_size) = core_frame_size(s).filter(|&size| size >= core_header_len) else {
        return Start::Reject;
    };
    let Some(end) = frame_size.checked_add(CORE_SYNC.len()) else {
        return Start::Reject;
    };
    if s.len() < end {
        return Start::Need(end);
    }
    let next = &s[frame_size..end];
    if next == CORE_SYNC || next == SUBSTREAM_SYNC {
        Start::Claim
    } else {
        Start::Reject
    }
}

/// An extension substream header at `s` whose CRC checks.
pub fn substream_start(s: &[u8]) -> Start {
    if let Some(start) = sync_prefix(s, &SUBSTREAM_SYNC) {
        return start;
    }
    if s.len() < SUBSTREAM_FIELDS {
        return Start::Need(SUBSTREAM_FIELDS);
    }
    // After the sync word: 8 user-defined bits, the 2-bit substream index,
    // then whether the size fields are the wide ones.
    let bits = u64::from_be_bytes([s[4], s[5], s[6], s[7], s[8], s[9], 0, 0]);
    let field = |at: u32, width: u32| ((bits >> (64 - at - width)) & ((1 << width) - 1)) as usize;
    let wide = field(10, 1) == 1;
    let (header_bits, size_bits) = if wide { (12, 20) } else { (8, 16) };
    let header_size = field(11, header_bits) + 1;
    let frame_size = field(11 + header_bits, size_bits) + 1;
    // The CRC covers the header after the user-defined bits, and is its
    // last two bytes: the header holds at least the fields read above and
    // the CRC.
    if header_size < SUBSTREAM_FIELDS + 2 || frame_size < header_size {
        return Start::Reject;
    }
    if s.len() < header_size {
        return Start::Need(header_size);
    }
    if crc16_ccitt(&s[5..header_size]) == 0 {
        Start::Claim
    } else {
        Start::Reject
    }
}

/// CRC-16-CCITT, polynomial 0x1021, MSB first, initial value 0xFFFF: the
/// substream header CRC, zero over a header that carries a valid one.
pub fn crc16_ccitt(data: &[u8]) -> u16 {
    static TABLE: [u16; 256] = {
        let mut table = [0u16; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = (i as u16) << 8;
            let mut bit = 0;
            while bit < 8 {
                crc = if crc & 0x8000 != 0 {
                    (crc << 1) ^ 0x1021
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
    data.iter().fold(0xFFFFu16, |crc, &byte| {
        (crc << 8) ^ TABLE[usize::from((crc >> 8) as u8 ^ byte)]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A core frame of `size` bytes, as far as these checks read one: the
    /// stand-in parser below takes any header and reads its size from
    /// bytes 4–5.
    fn core(size: usize) -> Vec<u8> {
        let mut frame = vec![0u8; size];
        frame[..4].copy_from_slice(&CORE_SYNC);
        frame[4..6].copy_from_slice(&(size as u16).to_be_bytes());
        frame
    }

    fn size_of(header: &[u8]) -> Option<usize> {
        Some(usize::from(u16::from_be_bytes([header[4], header[5]])))
    }

    #[test]
    fn a_core_start_needs_the_next_sync_word() {
        let mut stream = core(100);
        stream.extend_from_slice(&CORE_SYNC);
        assert_eq!(start(&stream, 18, size_of), Start::Claim);
        assert_eq!(start(&stream[..103], 18, size_of), Start::Need(104));
        assert_eq!(start(&stream[..17], 18, size_of), Start::Need(18));
        assert_eq!(start(&stream[..3], 18, size_of), Start::Need(4));
        // Followed by an extension substream: a DTS-HD frame.
        let mut hd = core(100);
        hd.extend_from_slice(&SUBSTREAM_SYNC);
        assert_eq!(start(&hd, 18, size_of), Start::Claim);
        // Followed by anything else, or a header the parser refuses.
        let mut lone = core(100);
        lone.extend_from_slice(&[0; 4]);
        assert_eq!(start(&lone, 18, size_of), Start::Reject);
        assert_eq!(start(&stream, 18, |_| None), Start::Reject);
        // A frame size inside the header itself is no frame.
        assert_eq!(start(&stream, 18, |_| Some(0)), Start::Reject);
        assert_eq!(start(&stream, 18, |_| Some(17)), Start::Reject);
        assert_eq!(start(&stream, 18, |_| Some(usize::MAX)), Start::Reject);
    }

    /// A coreless substream header of `header_size` bytes, narrow fields,
    /// with its CRC.
    fn substream(header_size: usize, frame_size: usize) -> Vec<u8> {
        let mut s = vec![0u8; header_size];
        s[..4].copy_from_slice(&SUBSTREAM_SYNC);
        // user bits 8, index 2, wide 0, header size - 1 (8), frame size - 1 (16).
        let bits: u64 = (((header_size - 1) as u64) << (64 - 11 - 8))
            | (((frame_size - 1) as u64) << (64 - 19 - 16));
        s[4..10].copy_from_slice(&bits.to_be_bytes()[..6]);
        let crc = crc16_ccitt(&s[5..header_size - 2]);
        s[header_size - 2..].copy_from_slice(&crc.to_be_bytes());
        s
    }

    #[test]
    fn a_substream_start_is_decided_on_its_header_crc() {
        let s = substream(16, 2000);
        assert_eq!(start(&s, 18, size_of), Start::Claim);
        assert_eq!(start(&s[..15], 18, size_of), Start::Need(16));
        assert_eq!(start(&s[..9], 18, size_of), Start::Need(10));
        let mut bad = s.clone();
        bad[12] ^= 1;
        assert_eq!(start(&bad, 18, size_of), Start::Reject);
        // A header too small for its own fields, or larger than its frame.
        assert_eq!(start(&substream(11, 2000), 18, size_of), Start::Reject);
        assert_eq!(start(&substream(16, 15), 18, size_of), Start::Reject);
    }

    #[test]
    fn other_bytes_are_not_a_start() {
        assert_eq!(start(&[], 18, size_of), Start::Reject);
        assert_eq!(start(&[0x0B, 0x77, 0, 0], 18, size_of), Start::Reject);
        assert_eq!(start(&[0x7F, 0xFE, 0x80, 0x02], 18, size_of), Start::Reject);
    }
}
