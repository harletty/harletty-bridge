// SPDX-License-Identifier: LGPL-2.1-or-later
//
// MSB-first bit reader, mirroring `eac3/src/eac3dec/bitstream.rs`. DCA is a
// big-endian bitstream (`get_bits` in ffmpeg's get_bits.h reads MSB-first), so
// the same reader semantics apply.
//
// Some helpers are only exercised by the subband DSP decode (ported
// incrementally); allow dead_code so the utility surface stays complete.
#![allow(dead_code)]

#[derive(Clone, Copy)]
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    bit_size: usize,
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            bit_size: data.len() * 8,
            bit_pos: 0,
        }
    }

    pub(crate) fn with_offset(data: &'a [u8], bit_pos: usize) -> Self {
        Self {
            data,
            bit_size: data.len() * 8,
            bit_pos,
        }
    }

    pub(crate) fn position(&self) -> usize {
        self.bit_pos
    }

    pub(crate) fn set_limit_bits(&mut self, bit_size: usize) {
        self.bit_size = bit_size.min(self.data.len() * 8);
        if self.bit_pos > self.bit_size {
            self.bit_pos = self.bit_size;
        }
    }

    #[inline]
    pub(crate) fn bits_left(&self, bits: usize) -> bool {
        self.bit_pos + bits <= self.bit_size
    }

    #[inline]
    pub(crate) fn remaining(&self) -> usize {
        self.bit_size.saturating_sub(self.bit_pos)
    }

    /// The next `bits` (1..=32) bits without consuming them, MSB-first. Bits
    /// past the end of `data` read as zero; callers check `bits_left` (or the
    /// decoded length) themselves.
    #[inline]
    fn peek_padded(&self, bits: usize) -> u32 {
        debug_assert!((1..=32).contains(&bits));
        let byte = self.bit_pos >> 3;
        let word = match self.data.get(byte..byte + 8) {
            Some(chunk) => u64::from_be_bytes(chunk.try_into().unwrap()),
            None => {
                let mut buf = [0u8; 8];
                let tail = self.data.get(byte..).unwrap_or(&[]);
                buf[..tail.len()].copy_from_slice(tail);
                u64::from_be_bytes(buf)
            }
        };
        // At most 7 + 32 bits are needed, so one 64-bit load always suffices.
        ((word << (self.bit_pos & 7)) >> (64 - bits)) as u32
    }

    #[inline]
    pub(crate) fn read_bits(&mut self, bits: usize) -> Option<u32> {
        if bits == 0 {
            return Some(0);
        }
        if bits > 32 || !self.bits_left(bits) {
            return None;
        }
        let value = self.peek_padded(bits);
        self.bit_pos += bits;
        Some(value)
    }

    /// Up to 32 bits for a table lookup, zero-padded past the end of the data.
    /// The caller consumes what it decoded with [`Self::consume`].
    #[inline]
    pub(crate) fn peek_lookahead(&self, bits: usize) -> u32 {
        self.peek_padded(bits)
    }

    /// Consume `bits` already examined with [`Self::peek_lookahead`]; fails,
    /// consuming nothing, if fewer remain.
    #[inline]
    pub(crate) fn consume(&mut self, bits: usize) -> Option<()> {
        self.skip_bits(bits)
    }

    pub(crate) fn show_bits(&self, bits: usize) -> Option<u32> {
        let mut copy = *self;
        copy.read_bits(bits)
    }

    #[inline]
    pub(crate) fn read_bit(&mut self) -> Option<bool> {
        self.read_bits(1).map(|bit| bit != 0)
    }

    #[inline]
    pub(crate) fn read_signed_bits(&mut self, bits: usize) -> Option<i32> {
        if bits == 0 || bits > 31 {
            return None;
        }
        let value = self.read_bits(bits)? as i32;
        let shift = 32 - bits;
        Some((value << shift) >> shift)
    }

    #[inline]
    pub(crate) fn skip_bits(&mut self, bits: usize) -> Option<()> {
        if self.bits_left(bits) {
            self.bit_pos += bits;
            Some(())
        } else {
            None
        }
    }

    /// Align the read cursor up to the next 32-bit boundary, matching ffmpeg's
    /// frame-level word alignment used between DCA substream blocks.
    pub(crate) fn align_bits(&mut self, n: usize) {
        let rem = self.bit_pos % n;
        if rem != 0 {
            self.bit_pos += n - rem;
        }
    }

    /// Seek to an absolute bit position (`ff_dca_seek_bits`). Returns false if
    /// the position is past the available data (caller treats as error).
    pub(crate) fn seek(&mut self, pos: usize) -> bool {
        if pos > self.bit_size {
            return false;
        }
        self.bit_pos = pos;
        true
    }

    /// Count leading 0 bits up to the first 1 (`get_unary(gb, 1, len)`), bounded
    /// by `len`. Consumes the terminating 1 bit (or stops at `len`).
    pub(crate) fn get_unary(&mut self, len: usize) -> usize {
        let mut count = 0usize;
        loop {
            let avail = (len - count).min(self.remaining());
            if avail == 0 {
                return count;
            }
            let chunk = avail.min(32);
            let zeros = (self.peek_padded(chunk) << (32 - chunk)).leading_zeros() as usize;
            if zeros < chunk {
                self.bit_pos += zeros + 1;
                return count + zeros;
            }
            self.bit_pos += chunk;
            count += chunk;
        }
    }

    /// A Rice code: a unary quotient (`get_unary(max_quotient)`) then `k`
    /// remainder bits (`read_bits(k)`), as `(quotient << k) | remainder`.
    /// `None` when the remainder fails to read (the quotient never fails).
    #[inline]
    pub(crate) fn read_rice(&mut self, k: usize, max_quotient: usize) -> Option<u32> {
        // Common case: quotient, stop bit and remainder all in the next 32
        // bits, read with one load.
        if k < 32 && self.remaining() >= 32 {
            let peek = self.peek_padded(32);
            let q = peek.leading_zeros() as usize;
            if q + 1 + k <= 32 && q < max_quotient {
                let low = if k == 0 {
                    0
                } else {
                    (peek << (q + 1)) >> (32 - k)
                };
                self.bit_pos += q + 1 + k;
                return Some(((q as u32) << k) | low);
            }
        }
        let q = self.get_unary(max_quotient) as u32;
        let low = if k > 0 { self.read_bits(k)? } else { 0 };
        Some(q.wrapping_shl(k as u32) | low)
    }

    /// `out.len()` Rice codes of parameter `k` in a row, each stored as the
    /// signed value its low bit folds (`(v >> 1) ^ -(v & 1)`): what
    /// [`Self::read_rice`] with an unbounded quotient reads one at a time,
    /// stopping at the first that fails.
    ///
    /// The position stays in a register across the run, and each code is
    /// read from the word loaded while the code before it was decoded, so
    /// the load is not part of what one code waits on from the last.
    pub(crate) fn read_rice_run(&mut self, k: usize, out: &mut [i32]) -> Option<()> {
        #[cfg(target_arch = "x86_64")]
        if crate::cpu::has_avx2() {
            // SAFETY: has_avx2 checks both LZCNT and BMI2.
            return unsafe { self.read_rice_run_bmi2(k, out) };
        }
        self.read_rice_run_inner(k, out)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "bmi2,lzcnt")]
    unsafe fn read_rice_run_bmi2(&mut self, k: usize, out: &mut [i32]) -> Option<()> {
        self.read_rice_run_inner(k, out)
    }

    #[inline(always)]
    fn read_rice_run_inner(&mut self, k: usize, out: &mut [i32]) -> Option<()> {
        #[inline(always)]
        fn fold(v: u32) -> i32 {
            ((v >> 1) ^ 0u32.wrapping_sub(v & 1)) as i32
        }
        let mut done = 0;
        if k < 32 && self.bit_size >= 64 && self.bit_pos <= self.bit_size - 64 {
            // A code starting at or before `last` has 64 bits of data after
            // its first: the word holding them can be loaded whole.
            let last = self.bit_size - 64;
            let data = self.data;
            let word_at =
                |byte: usize| u64::from_be_bytes(data[byte..byte + 8].try_into().unwrap());
            let mut pos = self.bit_pos;
            let mut base = pos >> 3;
            let mut word = word_at(base);
            while done < out.len() && pos <= last {
                let here = pos >> 3;
                let fresh = word_at(here);
                // `word` starts at the byte the previous code started in:
                // this code's bits follow the `used` first ones.
                let used = pos - 8 * base;
                let mut window = word << used;
                let mut valid = 64 - used;
                let mut quotient = window.leading_zeros() as usize;
                if quotient + 1 + k >= valid {
                    // It runs past that word: read it from its own.
                    window = fresh << (pos & 7);
                    valid = 64 - (pos & 7);
                    quotient = window.leading_zeros() as usize;
                    if quotient + 1 + k >= valid {
                        break;
                    }
                }
                let low = ((window << (quotient + 1)) >> 1 >> (63 - k)) as u32;
                out[done] = fold(((quotient as u32) << k) | low);
                done += 1;
                pos += quotient + 1 + k;
                word = fresh;
                base = here;
            }
            self.bit_pos = pos;
        }
        for slot in &mut out[done..] {
            *slot = fold(self.read_rice(k, 1 << 20)?);
        }
        Some(())
    }

    /// `out.len()` fields of `bits` bits (at most 32) in a row, as
    /// [`Self::read_bits`] reads them one at a time, stopping at the first
    /// that fails.
    pub(crate) fn read_bits_run(&mut self, bits: usize, out: &mut [u32]) -> Option<()> {
        if bits == 0 {
            out.fill(0);
            return Some(());
        }
        let mut done = 0;
        if bits <= 32 && self.bit_size >= 64 {
            // As in `read_rice_run`: fields whose word can be loaded whole.
            let last = self.bit_size - 64;
            let data = self.data;
            let first = self.bit_pos;
            let whole = if first <= last {
                ((last - first) / bits + 1).min(out.len())
            } else {
                0
            };
            for (i, slot) in out[..whole].iter_mut().enumerate() {
                let pos = first + i * bits;
                let byte = pos >> 3;
                let word = u64::from_be_bytes(data[byte..byte + 8].try_into().unwrap());
                *slot = ((word << (pos & 7)) >> (64 - bits)) as u32;
            }
            self.bit_pos = first + whole * bits;
            done = whole;
        }
        for slot in &mut out[done..] {
            *slot = self.read_bits(bits)?;
        }
        Some(())
    }

    /// Skip an arbitrary number of bits (may exceed 32; `skip_bits_long`).
    pub(crate) fn skip_bits_long(&mut self, bits: usize) -> Option<()> {
        if self.bits_left(bits) {
            self.bit_pos += bits;
            Some(())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BitReader;

    /// The bit-at-a-time reads the word loads replaced, kept as the reference.
    fn bit(data: &[u8], pos: usize) -> u32 {
        ((data[pos >> 3] >> (7 - (pos & 7))) & 1) as u32
    }

    fn read_reference(data: &[u8], limit: usize, pos: &mut usize, bits: usize) -> Option<u32> {
        if bits == 0 {
            return Some(0);
        }
        if bits > 32 || *pos + bits > limit {
            return None;
        }
        let mut value = 0u32;
        for _ in 0..bits {
            value = (value << 1) | bit(data, *pos);
            *pos += 1;
        }
        Some(value)
    }

    fn unary_reference(data: &[u8], limit: usize, pos: &mut usize, len: usize) -> usize {
        for i in 0..len {
            if *pos >= limit {
                return i;
            }
            let b = bit(data, *pos);
            *pos += 1;
            if b == 1 {
                return i;
            }
        }
        len
    }

    /// Reads of every width, unary runs and Rice codes at every offset, up to and past
    /// the end of the data and of a limit set below it.
    #[test]
    fn word_reads_match_bit_reads() {
        let mut state = 0x9e37_79b9u32;
        let mut next = || {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            state >> 8
        };
        for round in 0..400 {
            let len = (next() % 24) as usize;
            // Sparse ones so unary runs get long.
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    if round % 2 == 0 {
                        next() as u8
                    } else {
                        (next() as u8) & (next() as u8) & (next() as u8)
                    }
                })
                .collect();
            let limit = (data.len() * 8).saturating_sub((next() % 12) as usize);
            for start in 0..(data.len() * 8).min(40) {
                let mut fast = BitReader::with_offset(&data, start);
                fast.set_limit_bits(limit);
                let mut pos = start.min(limit);
                loop {
                    let op = next() % 4;
                    if op == 3 {
                        let k = (next() % 34) as usize;
                        let max_q = [3usize, 40, 1 << 20][(next() % 3) as usize];
                        let a = fast.read_rice(k, max_q);
                        let q = unary_reference(&data, limit, &mut pos, max_q) as u32;
                        let b = read_reference(&data, limit, &mut pos, k).map(|low| {
                            if k > 0 {
                                q.wrapping_shl(k as u32) | low
                            } else {
                                q
                            }
                        });
                        assert_eq!(a, b);
                        if a.is_none() {
                            // A failed remainder read leaves the quotient consumed.
                            assert_eq!(fast.position(), pos);
                            break;
                        }
                    } else if op == 2 {
                        let n = (next() % 70) as usize;
                        let a = fast.get_unary(n);
                        let b = unary_reference(&data, limit, &mut pos, n);
                        assert_eq!(a, b);
                    } else {
                        let n = (next() % 34) as usize;
                        let a = fast.read_bits(n);
                        let b = read_reference(&data, limit, &mut pos, n);
                        assert_eq!(a, b);
                        if a.is_none() && n <= 32 {
                            assert_eq!(fast.position(), pos);
                            break;
                        }
                    }
                    assert_eq!(fast.position(), pos);
                }
            }
        }
    }

    /// Runs of Rice codes and of fixed-width fields against the same reads
    /// made one at a time: same values, same failure, same position after,
    /// at every offset, across zero stretches (long quotients) and up to
    /// and past a limit set below the end of the data.
    #[test]
    fn runs_match_single_reads() {
        let mut state = 0x1234_5678u32;
        let mut next = || {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            state >> 8
        };
        for round in 0..3000 {
            let len = 1 + (next() % 96) as usize;
            let mut data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            // Zero stretches make quotients longer than a word.
            if round % 3 == 0 {
                let at = (next() as usize) % len;
                let n = (next() as usize % 12).min(len - at);
                data[at..at + n].fill(0);
            }
            let limit = if round % 4 == 0 {
                (next() as usize) % (len * 8 + 1)
            } else {
                len * 8
            };
            let start = (next() as usize) % (len * 8 + 1);
            let count = (next() % 48) as usize;
            let param = (next() % 35) as usize;

            let mut single = BitReader::with_offset(&data, start);
            single.set_limit_bits(limit);
            let mut run = single;

            let mut expected = vec![0i32; count];
            let mut read = 0;
            let mut complete = true;
            for slot in expected.iter_mut() {
                match single.read_rice(param, 1 << 20) {
                    Some(v) => *slot = ((v >> 1) ^ 0u32.wrapping_sub(v & 1)) as i32,
                    None => {
                        complete = false;
                        break;
                    }
                }
                read += 1;
            }
            let mut out = vec![0i32; count];
            assert_eq!(run.read_rice_run(param, &mut out).is_some(), complete);
            assert_eq!(out[..read], expected[..read], "rice k {param}");
            assert_eq!(run.position(), single.position(), "rice k {param}");

            let mut single = BitReader::with_offset(&data, start);
            single.set_limit_bits(limit);
            let mut run = single;
            let mut expected = vec![0u32; count];
            let mut read = 0;
            let mut complete = true;
            for slot in expected.iter_mut() {
                match single.read_bits(param) {
                    Some(v) => *slot = v,
                    None => {
                        complete = false;
                        break;
                    }
                }
                read += 1;
            }
            let mut out = vec![0u32; count];
            assert_eq!(run.read_bits_run(param, &mut out).is_some(), complete);
            assert_eq!(out[..read], expected[..read], "bits {param}");
            assert_eq!(run.position(), single.position(), "bits {param}");
        }
    }
}
