// SPDX-License-Identifier: GPL-3.0-or-later
//! The decoders' float output back to the 24-bit integers it came from.

/// Largest positive 24-bit sample. It is not the scale factor: see
/// [`float_to_i24`].
pub const I24_MAX: i32 = 8_388_607;
/// Most negative 24-bit sample. The range is asymmetric, and the decoders do
/// emit this value (`dca`'s `clip23` clamps to it), so it must survive.
pub const I24_MIN: i32 = -8_388_608;
/// 2^23: the divisor the decoders produce their float output with, so the
/// multiplier that inverts it.
const I24_SCALE: f32 = 8_388_608.0;

/// Convert a decoder's float sample to 24-bit signed PCM in an `i32`, the
/// range of the lossless decoders' integer output.
///
/// The decoders emit `int24 as f32 / 2^23`, so this scales by 2^23 and
/// rounds to nearest, ties to even: scaling by 2^23 - 1 and truncating (as
/// both copies of this once did) shaves one count off every nonzero sample
/// and breaks bit-exactness for lossless sources. +1.0 lands one past the
/// positive maximum, hence the clamp; -1.0 is exactly [`I24_MIN`]. A
/// non-finite sample is silence: this is the last guard between a decoder
/// bug and the speakers.
#[inline]
pub fn float_to_i24(sample: f32) -> i32 {
    let magnitude = if sample.is_finite() {
        sample.abs()
    } else {
        0.0
    };
    let scaled = magnitude.min(1.0) * I24_SCALE;
    // In [2^23, 2^24] adjacent floats are one unit apart, so the addition
    // rounds to nearest, ties to even. The distance in bit patterns from
    // 2^23 is exactly the rounded magnitude, including the endpoint 2^24.
    // This avoids a saturating float-to-int cast in vectorised loops.
    let rounded = ((scaled + I24_SCALE).to_bits() - I24_SCALE.to_bits()) as i32;
    if sample.is_sign_negative() {
        -rounded
    } else {
        rounded.min(I24_MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::{I24_MAX, I24_MIN, float_to_i24};

    #[test]
    fn guards_non_finite_and_out_of_range_samples() {
        assert_eq!(float_to_i24(f32::NAN), 0);
        assert_eq!(float_to_i24(f32::INFINITY), 0);
        assert_eq!(float_to_i24(f32::NEG_INFINITY), 0);
        assert_eq!(float_to_i24(1.0e9), I24_MAX);
        assert_eq!(float_to_i24(-1.0e9), I24_MIN);
        // +1.0 scales to 2^23, one past full scale; -1.0 is exactly I24_MIN.
        assert_eq!(float_to_i24(1.0), I24_MAX);
        assert_eq!(float_to_i24(-1.0), I24_MIN);
        assert_eq!(float_to_i24(0.0), 0);
        assert_eq!(float_to_i24(-0.0), 0);
        assert_eq!(float_to_i24(0.5), 4_194_304);
    }

    /// The rounding matches `round_ties_even` off the 24-bit grid too: ties,
    /// near-ties and arbitrary values at every magnitude, past both ends, and
    /// the non-finite inputs. (Checked against it over all 2^32 f32 inputs
    /// once; this keeps a strided slice of that sweep.)
    #[test]
    fn rounds_like_round_ties_even() {
        let reference = |sample: f32| -> i32 {
            if !sample.is_finite() {
                return 0;
            }
            ((sample.clamp(-1.0, 1.0) * 8_388_608.0).round_ties_even() as i32)
                .clamp(I24_MIN, I24_MAX)
        };
        for n in [
            0i32, 1, 2, 3, 1000, 4_194_303, 4_194_304, 8_388_606, 8_388_607,
        ] {
            for frac in [0.5f32, 0.25, 0.75, 0.499_999_97, 0.500_000_06] {
                for sign in [1.0f32, -1.0] {
                    let x = sign * (n as f32 + frac) / 8_388_608.0;
                    assert_eq!(float_to_i24(x), reference(x), "{x:e}");
                }
            }
        }
        for bits in (0..=u32::MAX).step_by(65_537) {
            let x = f32::from_bits(bits);
            assert_eq!(float_to_i24(x), reference(x), "{x:e} ({bits:#010x})");
        }
    }

    /// Both ends of the asymmetric range and values around each power of two
    /// the conversion's bit trick passes through.
    #[test]
    fn round_trips_chosen_24_bit_values() {
        for n in [
            I24_MIN,
            I24_MIN + 1,
            -8_000_000,
            -4_194_304,
            -1_000_001,
            -3,
            -2,
            -1,
            0,
            1,
            2,
            3,
            1_000_001,
            4_194_304,
            8_000_000,
            I24_MAX - 1,
            I24_MAX,
        ] {
            assert_eq!(float_to_i24(n as f32 / 8_388_608.0), n, "round trip of {n}");
        }
    }

    /// The decoders divide by 2^23; this must be the exact inverse, or the
    /// output stops being bit-exact on lossless sources.
    #[test]
    fn round_trips_24_bit_values() {
        for n in (I24_MIN..=I24_MAX).step_by(97) {
            assert_eq!(float_to_i24(n as f32 / 8_388_608.0), n, "round trip of {n}");
        }
        for n in -4096..=4096 {
            assert_eq!(float_to_i24(n as f32 / 8_388_608.0), n, "round trip of {n}");
        }
    }
}
