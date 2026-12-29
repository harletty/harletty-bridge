// SPDX-License-Identifier: GPL-3.0-or-later
//! Where an IAMF stream starts: an IA sequence header OBU (IAMF 1.1 §3.2,
//! §3.4).
//!
//! The OBU header byte says type 31 with no trimming fields; `obu_size` is a
//! well-formed LEB128 at least as large as the syntax it covers; when
//! `obu_extension_flag` is set, the extension's LEB128 size and that many
//! bytes come before the payload; the payload opens with the `iamf` code and
//! two profile bytes, of which the primary is one the decoder knows. The
//! additional profile is not judged: it names a second profile the sequence
//! also complies with, possibly one reserved for the future (6–255), and the
//! sequence still decodes under its primary profile — libiamf's vectors
//! test_000710 and test_000711 declare 255 there and expect their
//! Base-Enhanced mix decoded. A primary profile the decoder does not know is
//! a sequence it discards (§3.4), so it is not claimed. Nothing after these
//! fields is required: `obu_size` may extend past them, and reserved OBUs may
//! follow before the codec config. So a start is decided within 15 bytes
//! without an extension, and within 23 bytes plus the declared extension
//! with one.
//!
//! IAMF has no CRC and need not repeat its sequence header: the OBU type, a
//! 32-bit code and a constrained profile byte at fixed places make a chance
//! match negligible.
//!
//! One ambiguity is the syntax's own: the header byte of a sequence header
//! (0xF8–0xFF) reads as a LEB128 continuation byte, so a byte of 0xF8, 0xF9,
//! 0xFC or 0xFD just in front of one reads as a sequence header too, whose
//! `obu_size` runs over the real header byte to the same `iamf` code. Of
//! starts that read the same code, the latest one is the stream's: an
//! earlier one's `obu_size` would be at least 888, where a sequence header
//! carries 6 bytes plus its extension.

use super::Start;
use crate::iamf::{
    Leb128Error, MAX_LEB128_BYTES, OBU_EXTENSION_FLAG, OBU_SEQUENCE_HEADER,
    OBU_TRIMMING_STATUS_FLAG, leb128,
};

/// The most bytes a start without an extension needs: the header byte, an
/// 8-byte `obu_size`, the code and the two profiles.
pub const MAX_PROBE_WITHOUT_EXTENSION: usize = 1 + MAX_LEB128_BYTES + IA_CODE.len() + 2;

const IA_CODE: [u8; 4] = *b"iamf";
/// The highest primary profile number the decoder knows (simple, base,
/// base-enhanced, base-advanced, advanced-1, advanced-2).
pub const MAX_PROFILE: u8 = 5;

/// The profiles an IA sequence header declares (§3.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profiles {
    pub primary: u8,
    pub additional: u8,
}

/// An IA sequence header OBU at `s`.
pub fn sequence_header(s: &[u8]) -> Start {
    let payload = match fields(s) {
        Ok(fields) => fields.payload,
        Err(start) => return start,
    };
    // Starts that read the same code: the latest one is the stream's (see
    // the module doc), so this one is not when another begins inside its
    // size fields. Such a start is decided already: its fields all lie
    // before that payload, and the payload and profiles are shown. One still
    // undecided would read a payload further on (an extension's bytes may
    // hold anything), so it is no rival and waiting on it would hold back a
    // valid header.
    for next in 1..payload.min(1 + 2 * MAX_LEB128_BYTES) {
        // No `let` chain: the crate builds on Rust 1.87.
        if fields(&s[next..]).is_ok_and(|other| next + other.payload == payload) {
            return Start::Reject;
        }
    }
    Start::Claim
}

/// The profiles of the sequence header at `s`, for a start
/// [`sequence_header`] claims: whether a later start is the stream's is not
/// judged again here.
pub fn profiles(s: &[u8]) -> Option<Profiles> {
    fields(s).ok().map(|fields| fields.profiles)
}

/// The fields of a sequence header.
struct Fields {
    /// Where its payload starts.
    payload: usize,
    profiles: Profiles,
}

/// The fields of a sequence header at `s`, checked.
fn fields(s: &[u8]) -> Result<Fields, Start> {
    let Some(&header) = s.first() else {
        return Err(Start::Need(1));
    };
    if header >> 3 != OBU_SEQUENCE_HEADER || header & OBU_TRIMMING_STATUS_FLAG != 0 {
        return Err(Start::Reject);
    }
    // The LEB128 at `at` and the offset just past it. `at` is never past the
    // bytes shown: only complete fields come before it.
    let field = |at: usize| match leb128(&s[at..]) {
        Ok((value, len)) => Ok((value, at + len)),
        Err(Leb128Error::Truncated) => Err(Start::Need(s.len() + 1)),
        Err(Leb128Error::TooLong) => Err(Start::Reject),
    };
    let (obu_size, sized_from) = field(1)?;
    // Where the payload starts, past the extension when there is one.
    let mut payload = sized_from;
    if header & OBU_EXTENSION_FLAG != 0 {
        let (extension, start) = field(payload)?;
        payload = start.saturating_add(usize::try_from(extension).unwrap_or(usize::MAX));
    }
    let end = payload.saturating_add(IA_CODE.len() + 2);
    if obu_size < (end - sized_from) as u64 {
        return Err(Start::Reject);
    }
    if s.len() < end {
        return Err(Start::Need(end));
    }
    let profiles = Profiles {
        primary: s[end - 2],
        additional: s[end - 1],
    };
    if s[payload..end - 2] != IA_CODE || profiles.primary > MAX_PROFILE {
        return Err(Start::Reject);
    }
    Ok(Fields { payload, profiles })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sequence header with a one-byte `obu_size` of 6 and `profile`.
    fn header(profile: u8) -> Vec<u8> {
        let mut s = vec![31 << 3, 6];
        s.extend_from_slice(b"iamf");
        s.extend_from_slice(&[profile, 0]);
        s
    }

    #[test]
    fn a_sequence_header_is_claimed_on_its_fields() {
        assert_eq!(sequence_header(&header(1)), Start::Claim);
        assert_eq!(
            profiles(&header(1)),
            Some(Profiles {
                primary: 1,
                additional: 0
            })
        );
        assert_eq!(sequence_header(&header(1)[..7]), Start::Need(8));
        assert_eq!(sequence_header(&header(1)[..1]), Start::Need(2));
        assert_eq!(sequence_header(&[]), Start::Need(1));
        // A primary profile the decoder does not know.
        assert_eq!(sequence_header(&header(MAX_PROFILE + 1)), Start::Reject);
        // Trimmed, another OBU type, another code.
        let mut trimmed = header(1);
        trimmed[0] |= OBU_TRIMMING_STATUS_FLAG;
        assert_eq!(sequence_header(&trimmed), Start::Reject);
        assert_eq!(
            sequence_header(&[30 << 3, 6, b'i', b'a', b'm', b'f', 1, 0]),
            Start::Reject
        );
        let mut code = header(1);
        code[5] = b'g';
        assert_eq!(sequence_header(&code), Start::Reject);
        // An obu_size too small for the code and the profiles.
        let mut small = header(1);
        small[1] = 5;
        assert_eq!(sequence_header(&small), Start::Reject);
    }

    #[test]
    fn an_extension_comes_before_the_code() {
        let mut s = vec![(31 << 3) | OBU_EXTENSION_FLAG, 10, 3, 0xAA, 0xBB, 0xCC];
        s.extend_from_slice(b"iamf");
        s.extend_from_slice(&[0, 0]);
        assert_eq!(sequence_header(&s), Start::Claim);
        assert_eq!(sequence_header(&s[..11]), Start::Need(12));
    }

    /// A header byte in front of a sequence header reads as one too, over
    /// the same code: the latest start is the stream's.
    #[test]
    fn of_two_starts_on_one_payload_the_latest_is_the_stream() {
        let mut s = vec![0xF8];
        s.extend_from_slice(&header(1));
        assert_eq!(sequence_header(&s), Start::Reject);
        assert_eq!(sequence_header(&s[1..]), Start::Claim);
    }

    /// An extension may hold bytes that read as another header's start,
    /// still undecided where the shown header's payload ends: that one would
    /// read a payload further on, so the header is claimed on what is shown.
    #[test]
    fn an_undecided_start_inside_an_extension_holds_nothing_back() {
        let s = [
            0xF9, 0x0E, 0x07, 0xF9, 0xFF, 0xFF, 0x7F, 0xFF, 0xFF, 0x03, b'i', b'a', b'm', b'f', 1,
            1,
        ];
        assert!(matches!(fields(&s[3..]), Err(Start::Need(_))));
        assert_eq!(sequence_header(&s), Start::Claim);
    }

    #[test]
    fn a_leb128_past_eight_bytes_is_refused() {
        let mut s = vec![31 << 3];
        s.extend_from_slice(&[0x80; 8]);
        assert_eq!(sequence_header(&s), Start::Reject);
    }
}
