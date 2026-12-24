// SPDX-License-Identifier: GPL-3.0-or-later
//! IAMF (AOMedia Immersive Audio Model and Formats) stream framing and
//! naming: what the bridge's IAMF family and the CLI's IAMF reader both do
//! before and around the decoder, without the decoder.

use crate::speaker::Speaker;
use std::fmt;

/// The speakers of BS.2051 System J, the 7.1.4 bed, in the
/// decoder's IAMF channel order: L, R, C, LFE, Lss, Rss, Lrs, Rrs, Ltf,
/// Rtf, Ltb, Rtb. The upper layer, at ±45° and ±135°, is the front and back
/// pairs of the top tier.
pub const SYSTEM_J: [Speaker; 12] = [
    Speaker::L,
    Speaker::R,
    Speaker::C,
    Speaker::LFE,
    Speaker::Ls,
    Speaker::Rs,
    Speaker::Lb,
    Speaker::Rb,
    Speaker::Tfl,
    Speaker::Tfr,
    Speaker::Tbl,
    Speaker::Tbr,
];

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

/// An object position as an IAMF stream codes it (the decoder's
/// `ObjectPosition`, field for field), so that the mapping to ADM below needs
/// no decoder.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum CodedPosition {
    /// Degrees and a normalized distance: azimuth -180..=180, 0 straight
    /// ahead, positive to the left; elevation -90..=90, positive up;
    /// distance 0..=1, 1 on the unit sphere.
    Polar {
        azimuth: f32,
        elevation: f32,
        distance: f32,
    },
    /// Normalized cube coordinates, -1..=1: x right, y front, z up.
    Cartesian { x: f32, y: f32, z: f32 },
}

/// How [`adm_position`] rounds the coordinates it returns. The bridge and
/// the CLI have always differed here, and which one is right is still an
/// open question: each states its own choice.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PositionRounding {
    /// The double the mapping computes, unrounded (the bridge's).
    Exact,
    /// Rounded to this many steps per unit, a rounded -0 written 0 (the
    /// CLI's, so a master set does not spell out the decoder's float noise).
    /// The scale is finite and positive: 0 or NaN makes every coordinate
    /// NaN.
    Steps(f64),
}

/// An IAMF object position in ADM cartesian coordinates: x right, y front,
/// z up, each -1..=1. IAMF's cartesian positions already are; its polar
/// azimuth counts positive to the left, ADM's x to the right.
pub fn adm_position(position: CodedPosition, rounding: PositionRounding) -> [f64; 3] {
    let raw = match position {
        CodedPosition::Cartesian { x, y, z } => [f64::from(x), f64::from(y), f64::from(z)],
        CodedPosition::Polar {
            azimuth,
            elevation,
            distance,
        } => {
            let azimuth = f64::from(azimuth).to_radians();
            let elevation = f64::from(elevation).to_radians();
            let distance = f64::from(distance);
            let horizontal = distance * elevation.cos();
            [
                horizontal * (-azimuth).sin(),
                horizontal * azimuth.cos(),
                distance * elevation.sin(),
            ]
        }
    };
    match rounding {
        PositionRounding::Exact => raw,
        // Divided back rather than multiplied, so the value is the double
        // nearest the decimal and prints as it; `+ 0.0` turns a rounded -0
        // into 0, which is how it is written.
        PositionRounding::Steps(scale) => raw.map(|v| (v * scale).round() / scale + 0.0),
    }
}

/// Mark the output channels a `channels`-channel layout renders into, one
/// input channel at a time so that no two gains can cancel. `render` is the
/// decoder's rendering of that layout: it takes one plane per input
/// channel, one sample each, and returns one plane per output channel,
/// zipped with `reached`. `false`, with `reached` part marked, when it
/// fails: the caller decides what an unrenderable layout reaches.
pub fn mark_rendered<E>(
    channels: usize,
    reached: &mut [bool],
    mut render: impl FnMut(Vec<Vec<f32>>) -> Result<Vec<Vec<f32>>, E>,
) -> bool {
    for input in 0..channels {
        let planar = (0..channels)
            .map(|i| vec![if i == input { 1.0 } else { 0.0 }])
            .collect();
        let Ok(rendered) = render(planar) else {
            return false;
        };
        for (slot, plane) in reached.iter_mut().zip(&rendered) {
            *slot |= plane.iter().any(|&s| s != 0.0);
        }
    }
    true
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

    fn polar(azimuth: f32, elevation: f32, distance: f32) -> CodedPosition {
        CodedPosition::Polar {
            azimuth,
            elevation,
            distance,
        }
    }

    fn close(a: [f64; 3], b: [f64; 3]) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-12)
    }

    /// IAMF's azimuth counts to the left, ADM's x to the right; elevation
    /// is z, and a cartesian position is taken as it is.
    #[test]
    fn positions_map_to_adm_axes() {
        let exact = PositionRounding::Exact;
        assert!(close(
            adm_position(polar(90.0, 0.0, 1.0), exact),
            [-1.0, 0.0, 0.0]
        ));
        assert!(close(
            adm_position(polar(-90.0, 0.0, 1.0), exact),
            [1.0, 0.0, 0.0]
        ));
        assert!(close(
            adm_position(polar(0.0, 0.0, 0.5), exact),
            [0.0, 0.5, 0.0]
        ));
        assert!(close(
            adm_position(polar(0.0, 90.0, 1.0), exact),
            [0.0, 0.0, 1.0]
        ));
        let cartesian = CodedPosition::Cartesian {
            x: 0.25,
            y: -0.5,
            z: 0.75,
        };
        assert_eq!(adm_position(cartesian, exact), [0.25, -0.5, 0.75]);
    }

    /// `Exact` hands the mapping's double back as it is, float noise and a
    /// negative zero included; `Steps` rounds it and writes -0 as 0.
    #[test]
    fn rounding_is_the_callers_choice() {
        let left = polar(90.0, 0.0, 1.0);
        let exact = adm_position(left, PositionRounding::Exact);
        assert_ne!(exact[1], 0.0, "cos(90°) is not exactly 0 in floating point");
        let ahead = adm_position(polar(0.0, 0.0, 1.0), PositionRounding::Exact);
        assert_eq!(ahead[0].to_bits(), (-0.0_f64).to_bits(), "-sin(0) is -0");
        let rounded = adm_position(left, PositionRounding::Steps(1e7));
        assert_eq!(
            rounded.map(f64::to_bits),
            [-1.0_f64, 0.0, 0.0].map(f64::to_bits)
        );
        let tiny = CodedPosition::Cartesian {
            x: -1e-9,
            y: 0.123_456_78,
            z: 0.0,
        };
        let exact = adm_position(tiny, PositionRounding::Exact);
        assert_eq!(exact[0], f64::from(-1e-9_f32));
        let rounded = adm_position(tiny, PositionRounding::Steps(1e7));
        assert_eq!(rounded[0].to_bits(), 0.0_f64.to_bits(), "a rounded -0 is 0");
        assert_eq!(rounded[1], 0.123_456_8);
    }

    /// A downmix that sums its two inputs with opposite gains into its first
    /// output: rendered together they would cancel there.
    fn opposed(planar: Vec<Vec<f32>>) -> Result<Vec<Vec<f32>>, ()> {
        let (a, b) = (planar[0][0], planar[1][0]);
        Ok(vec![vec![a - b], vec![0.0], vec![b]])
    }

    #[test]
    fn channels_are_marked_one_input_at_a_time() {
        let mut reached = [false; 3];
        assert!(mark_rendered(2, &mut reached, opposed));
        assert_eq!(reached, [true, false, true]);
    }

    #[test]
    fn marks_are_added_to_what_is_already_reached() {
        let mut reached = [false, true, false];
        assert!(mark_rendered(2, &mut reached, opposed));
        assert_eq!(reached, [true, true, true]);
    }

    /// A layout the decoder cannot render stops the marking at once and is
    /// reported; what it reaches is the caller's call.
    #[test]
    fn a_render_failure_is_reported() {
        let mut calls = 0;
        let mut reached = [false; 3];
        let rendered = mark_rendered(3, &mut reached, |planar| {
            calls += 1;
            if calls == 1 { opposed(planar) } else { Err(()) }
        });
        assert!(!rendered);
        assert_eq!(calls, 2, "no input is rendered after the failure");
        assert_eq!(reached, [true, false, false]);
    }
}
