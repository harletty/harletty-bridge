//! 24-bit samples as the audio files hold them.

use crate::caf::Endianness;

/// The buffer of an audio file being written. The default of 8 KiB is a dozen
/// system calls for a hundredth of a second of a wide presentation.
pub const FILE_BUFFER: usize = 256 * 1024;

/// Packs the low 24 bits of each of `samples` into `packed`, whatever it held.
///
/// Four samples at a time, as three words: written byte by byte, this was the
/// largest cost of the thread that writes a decode's files.
pub fn pack_24bit(samples: &[i32], endianness: Endianness, packed: &mut Vec<u8>) {
    match endianness {
        Endianness::LittleEndian => pack(samples, packed, |sample| sample as u32 & 0xFF_FFFF),
        // The first byte of the file is the lowest of the word.
        Endianness::BigEndian => pack(samples, packed, |sample| (sample as u32).swap_bytes() >> 8),
    }
}

#[inline(always)]
fn pack(samples: &[i32], packed: &mut Vec<u8>, word: impl Fn(i32) -> u32) {
    // Every byte is written below: what is there needs no clearing.
    packed.resize(samples.len() * 3, 0);
    let mut out = packed.chunks_exact_mut(12);
    let mut blocks = samples.chunks_exact(4);
    for (out, block) in out.by_ref().zip(blocks.by_ref()) {
        let [a, b, c, d] = [block[0], block[1], block[2], block[3]].map(&word);
        out[..4].copy_from_slice(&(a | b << 24).to_le_bytes());
        out[4..8].copy_from_slice(&(b >> 8 | c << 16).to_le_bytes());
        out[8..].copy_from_slice(&(c >> 16 | d << 8).to_le_bytes());
    }
    let tail = out.into_remainder().chunks_exact_mut(3);
    for (out, &sample) in tail.zip(blocks.remainder()) {
        out.copy_from_slice(&word(sample).to_le_bytes()[..3]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each sample's bytes, in either order, for every length of a tail and
    /// over what a longer or a shorter call left; bits above the 24 are
    /// dropped.
    #[test]
    fn samples_come_out_as_their_low_three_bytes() {
        let samples: Vec<i32> = (0..23i32)
            .map(|n| n.wrapping_mul(0x1357_9BDF) ^ (n << 23))
            .chain([-1, i32::MIN, i32::MAX, -(1 << 23), (1 << 23) - 1])
            .collect();
        let mut packed = vec![0xAA; 50];
        for length in (0..=samples.len()).chain([3, 17]) {
            let samples = &samples[..length];
            let le: Vec<u8> = samples
                .iter()
                .flat_map(|s| s.to_le_bytes()[..3].to_vec())
                .collect();
            pack_24bit(samples, Endianness::LittleEndian, &mut packed);
            assert_eq!(packed, le, "{length} samples, little-endian");
            let be: Vec<u8> = samples
                .iter()
                .flat_map(|s| s.to_be_bytes()[1..].to_vec())
                .collect();
            pack_24bit(samples, Endianness::BigEndian, &mut packed);
            assert_eq!(packed, be, "{length} samples, big-endian");
        }
    }
}
