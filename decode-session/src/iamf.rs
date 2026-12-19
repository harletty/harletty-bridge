// SPDX-License-Identifier: GPL-3.0-or-later
//! IAMF (AOMedia Immersive Audio Model and Formats) stream framing and
//! naming: what the bridge's IAMF family and the CLI's IAMF reader both do
//! before and around the decoder, without the decoder.

use std::fmt;

/// Bytes the framer may hold without completing an OBU. An OBU's size is a
/// leb128 the stream states up front, so a value past this is garbage, not
/// a large OBU still arriving.
const MAX_OBU_BYTES: usize = 4 << 20;

/// Descriptor bytes collected before the first temporal unit. Real sequences
/// carry a few hundred bytes of descriptors; this only bounds a stream that
/// never gets to its audio.
pub const MAX_DESCRIPTOR_BYTES: usize = 1 << 20;

/// OBU type numbers (IAMF §3.2).
const OBU_CODEC_CONFIG: u8 = 0;
const OBU_MIX_PRESENTATION: u8 = 2;
const OBU_RESERVED_FIRST: u8 = 25;
const OBU_RESERVED_LAST: u8 = 30;
const OBU_SEQUENCE_HEADER: u8 = 31;

/// What a reader does with an OBU, by type.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ObuKind {
    /// Opens an IA sequence.
    SequenceHeader,
    /// Codec config, audio element or mix presentation.
    Descriptor,
    /// Reserved: skipped, as the spec asks (§3.2).
    Reserved,
    /// Everything that belongs to a temporal unit.
    Data,
}

/// What the OBU type `obu_type` (the header byte's top five bits) is to a
/// reader.
pub fn obu_kind(obu_type: u8) -> ObuKind {
    match obu_type {
        OBU_SEQUENCE_HEADER => ObuKind::SequenceHeader,
        OBU_CODEC_CONFIG..=OBU_MIX_PRESENTATION => ObuKind::Descriptor,
        OBU_RESERVED_FIRST..=OBU_RESERVED_LAST => ObuKind::Reserved,
        _ => ObuKind::Data,
    }
}

/// A complete OBU at the start of a buffer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ObuFrame {
    pub obu_type: u8,
    /// `obu_redundant_copy`: a repeat of a descriptor already sent.
    pub redundant: bool,
    /// Header, size field and payload.
    pub len: usize,
}

/// Why an OBU cannot be framed: the stream is not IAMF, or is corrupt.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ObuError {
    /// `obu_size` runs past the 8 bytes a leb128 may take (§2.4).
    SizeFieldTooLong,
    /// `obu_size` states more than the framer holds (4 MiB).
    PastFramingBound(u64),
}

impl fmt::Display for ObuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SizeFieldTooLong => f.write_str("iamf: obu_size leb128 longer than 8 bytes"),
            Self::PastFramingBound(size) => {
                write!(f, "iamf: obu_size {size} past the framing bound")
            }
        }
    }
}

impl std::error::Error for ObuError {}

/// Frame the OBU at the start of `data`: `Ok(None)` while it is incomplete.
pub fn frame_obu(data: &[u8]) -> Result<Option<ObuFrame>, ObuError> {
    let Some(&header) = data.first() else {
        return Ok(None);
    };
    // obu_size is a leb128 of at most 8 bytes (§2.4).
    let mut size = 0u64;
    let mut size_len = 0;
    loop {
        let Some(&byte) = data.get(1 + size_len) else {
            return Ok(None);
        };
        size |= u64::from(byte & 0x7F) << (7 * size_len);
        size_len += 1;
        if byte & 0x80 == 0 {
            break;
        }
        if size_len == 8 {
            return Err(ObuError::SizeFieldTooLong);
        }
    }
    // Compared as u64, so the bound holds where usize is narrower; past it,
    // the size fits any usize.
    if size > MAX_OBU_BYTES as u64 {
        return Err(ObuError::PastFramingBound(size));
    }
    let len = 1 + size_len + size as usize;
    if data.len() < len {
        return Ok(None);
    }
    Ok(Some(ObuFrame {
        obu_type: header >> 3,
        redundant: header & 0x04 != 0,
        len,
    }))
}

/// IAMF `loudspeaker_layout` (§3.6.2), and `expanded_loudspeaker_layout`
/// when it is 15.
pub fn layer_name(layout: u8, expanded: Option<u8>) -> &'static str {
    match layout {
        15 => match expanded {
            Some(0) => "LFE",
            Some(1) => "stereo-S",
            Some(2) => "stereo-SS",
            Some(3) => "stereo-RS",
            Some(4) => "stereo-TF",
            Some(5) => "stereo-TB",
            Some(6) => "top 4ch",
            Some(7) => "3.0",
            Some(8) => "9.1.6",
            Some(9) => "stereo-F",
            Some(10) => "stereo-Si",
            Some(11) => "stereo-TpSi",
            Some(12) => "top 6ch",
            Some(13) => "10.2.9.3",
            Some(14) => "LFE pair",
            Some(15) => "bottom 3ch",
            Some(16) => "7.1.5.4",
            Some(17) => "bottom 4ch",
            Some(18) => "top 1ch",
            Some(19) => "top 5ch",
            _ => "expanded layout",
        },
        0 => "mono",
        1 => "stereo",
        2 => "5.1",
        3 => "5.1.2",
        4 => "5.1.4",
        5 => "7.1",
        6 => "7.1.2",
        7 => "7.1.4",
        8 => "3.1.2",
        9 => "binaural",
        _ => "expanded layout",
    }
}

/// An ambisonics element's name from its channel count, (order + 1)².
/// Allocates: for descriptions, not for the audio path.
pub fn ambisonics_name(channels: u8) -> String {
    // (order + 1)² channels.
    let order = (f32::from(channels).sqrt() as u8).saturating_sub(1);
    let suffix = match order {
        1 => "st",
        2 => "nd",
        3 => "rd",
        _ => "th",
    };
    format!("ambisonics {order}{suffix} order")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_a_complete_obu() {
        // Temporal delimiter (type 4), empty payload.
        assert_eq!(
            frame_obu(&[4 << 3, 0x00, 0xAA]),
            Ok(Some(ObuFrame {
                obu_type: 4,
                redundant: false,
                len: 2
            }))
        );
        // Redundant mix presentation, 130-byte payload (two-byte leb128).
        let mut obu = vec![(2 << 3) | 0x04, 0x82, 0x01];
        obu.resize(3 + 130, 0);
        assert_eq!(
            frame_obu(&obu),
            Ok(Some(ObuFrame {
                obu_type: 2,
                redundant: true,
                len: 133
            }))
        );
    }

    #[test]
    fn waits_for_an_incomplete_obu() {
        assert_eq!(frame_obu(&[]), Ok(None));
        // Size field cut in the middle of its leb128.
        assert_eq!(frame_obu(&[5 << 3, 0x82]), Ok(None));
        // Payload one byte short.
        assert_eq!(frame_obu(&[5 << 3, 0x03, 1, 2]), Ok(None));
    }

    #[test]
    fn refuses_a_size_past_the_bound() {
        assert_eq!(
            frame_obu(&[5 << 3, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
            Err(ObuError::SizeFieldTooLong)
        );
        assert_eq!(
            frame_obu(&[5 << 3, 0x80, 0x80, 0x80, 0x10]),
            Err(ObuError::PastFramingBound(0x10 << 21))
        );
    }

    /// The bound itself is a size, not garbage: an OBU of exactly
    /// [`MAX_OBU_BYTES`] still frames (it waits for its payload).
    #[test]
    fn takes_a_size_at_the_bound() {
        // 4 << 20 = 0x40_0000 as leb128: 0x80 0x80 0x80 0x02.
        assert_eq!(frame_obu(&[5 << 3, 0x80, 0x80, 0x80, 0x02]), Ok(None));
        assert_eq!(
            frame_obu(&[5 << 3, 0x81, 0x80, 0x80, 0x02]),
            Err(ObuError::PastFramingBound((4 << 20) + 1))
        );
    }

    /// Both sides report these words: the bridge as its push error, the CLI
    /// as its decode error.
    #[test]
    fn errors_read_as_before() {
        assert_eq!(
            ObuError::SizeFieldTooLong.to_string(),
            "iamf: obu_size leb128 longer than 8 bytes"
        );
        assert_eq!(
            ObuError::PastFramingBound(1 << 24).to_string(),
            "iamf: obu_size 16777216 past the framing bound"
        );
    }

    #[test]
    fn classifies_obu_types() {
        assert_eq!(obu_kind(31), ObuKind::SequenceHeader);
        assert_eq!(obu_kind(0), ObuKind::Descriptor);
        assert_eq!(obu_kind(2), ObuKind::Descriptor);
        assert_eq!(obu_kind(3), ObuKind::Data);
        assert_eq!(obu_kind(4), ObuKind::Data);
        assert_eq!(obu_kind(23), ObuKind::Data);
        assert_eq!(obu_kind(24), ObuKind::Data);
        assert_eq!(obu_kind(25), ObuKind::Reserved);
        assert_eq!(obu_kind(30), ObuKind::Reserved);
    }

    #[test]
    fn names_loudspeaker_layouts() {
        assert_eq!(layer_name(0, None), "mono");
        assert_eq!(layer_name(7, None), "7.1.4");
        assert_eq!(layer_name(9, None), "binaural");
        assert_eq!(layer_name(10, None), "expanded layout");
        assert_eq!(layer_name(15, Some(8)), "9.1.6");
        assert_eq!(layer_name(15, Some(19)), "top 5ch");
        assert_eq!(layer_name(15, Some(20)), "expanded layout");
        assert_eq!(layer_name(15, None), "expanded layout");
    }

    #[test]
    fn names_ambisonics_orders() {
        assert_eq!(ambisonics_name(1), "ambisonics 0th order");
        assert_eq!(ambisonics_name(4), "ambisonics 1st order");
        assert_eq!(ambisonics_name(9), "ambisonics 2nd order");
        assert_eq!(ambisonics_name(16), "ambisonics 3rd order");
        assert_eq!(ambisonics_name(25), "ambisonics 4th order");
    }
}
