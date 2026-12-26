// SPDX-License-Identifier: GPL-3.0-or-later

//! The fingerprint of what a decoder carries from one frame into the next.
//!
//! A decoder started part-way through a stream is in step with one that ran
//! from the start when both would decode every possible next frame alike. So
//! each state hashes what some frame, a damaged one included, can read before
//! writing it. What no frame can is left out, with the reason: left in, a
//! value from long ago would tell the two apart for ever.

use std::fmt;
use std::hash::Hasher;

/// One multiply and one xorshift per word, both bijections, so two states
/// that differ in a single word never collide, and states that differ in
/// several do with odds of about 2^-64. The standard hash takes several times
/// longer over the hundred kilobytes of an object decoder's filter banks.
#[derive(Default)]
pub(crate) struct StateHasher(u64);

impl StateHasher {
    #[inline]
    fn word(&mut self, word: u64) {
        let h = (self.0 ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ (h >> 29);
    }

    /// Samples and gains. A zero counts the same whatever its sign: it can
    /// only change the sign of another zero, and the filter banks leave
    /// zeros of either sign behind silence.
    pub(crate) fn samples(&mut self, samples: &[f32]) {
        let bits = |x: f32| u64::from((x + 0.0).to_bits());
        let mut pairs = samples.chunks_exact(2);
        for pair in &mut pairs {
            self.word(bits(pair[0]) << 32 | bits(pair[1]));
        }
        for &x in pairs.remainder() {
            self.word(bits(x));
        }
    }

    /// Values that are handed out as they are, to the bit.
    pub(crate) fn exact(&mut self, values: &[Option<f32>]) {
        for value in values {
            self.word(value.map_or(u64::MAX, |x| u64::from(x.to_bits())));
        }
    }
}

impl Hasher for StateHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.word(u64::from_le_bytes(word));
        }
    }

    fn write_usize(&mut self, x: usize) {
        self.word(x as u64);
    }
}

/// For a description too deep to name field by field: `{:?}` shows all of it.
impl fmt::Write for StateHasher {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write(s.as_bytes());
        Ok(())
    }
}
