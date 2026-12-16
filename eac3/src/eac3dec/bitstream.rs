// SPDX-License-Identifier: GPL-3.0-or-later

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

    /// Move to `bit_pos`, for a caller that read [`Self::data`] itself and
    /// has checked where it stopped against [`Self::limit_bits`].
    pub(crate) fn set_position(&mut self, bit_pos: usize) {
        self.bit_pos = bit_pos.min(self.bit_size);
    }

    pub(crate) fn limit_bits(&self) -> usize {
        self.bit_size
    }

    pub(crate) fn data(&self) -> &'a [u8] {
        self.data
    }

    /// The bits of `data` from `bit_pos` on at the top of a word, 57 of them
    /// at least, zeros past the end: for a loop that keeps the position
    /// itself, reads fields of known width with a shift, and checks where it
    /// stopped against [`Self::limit_bits`] once it is done.
    #[inline(always)]
    pub(crate) fn word_at(data: &[u8], bit_pos: usize) -> u64 {
        let byte_pos = bit_pos >> 3;
        let word = match data.get(byte_pos..byte_pos + 8) {
            Some(word) => u64::from_be_bytes(word.try_into().unwrap()),
            None => Self::last_word(data, byte_pos),
        };
        word << (bit_pos & 7)
    }

    /// The bytes of `data` from `byte_pos` on, fewer than eight, as a word
    /// with zeros after them.
    #[cold]
    fn last_word(data: &[u8], byte_pos: usize) -> u64 {
        let mut word = [0u8; 8];
        let tail = &data[byte_pos.min(data.len())..];
        let kept = tail.len().min(8);
        word[..kept].copy_from_slice(&tail[..kept]);
        u64::from_be_bytes(word)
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
    pub(crate) fn read_bits(&mut self, bits: usize) -> Option<u32> {
        if !self.bits_left(bits) {
            return None;
        }
        if bits == 0 {
            return Some(0);
        }
        if bits > 32 {
            // Only the low 32 bits fit the result; the rest are skipped, as
            // shifting them through a `u32` one at a time always did.
            self.bit_pos += bits - 32;
            return self.read_bits(32);
        }
        let value = (self.load_be64() << (self.bit_pos & 7)) >> (64 - bits);
        self.bit_pos += bits;
        Some(value as u32)
    }

    /// The eight bytes from the current byte on, big-endian, zero past the
    /// end of the data. `bits_left` has already checked the bits read from it.
    #[inline]
    fn load_be64(&self) -> u64 {
        let byte_pos = self.bit_pos >> 3;
        match self.data.get(byte_pos..byte_pos + 8) {
            Some(word) => u64::from_be_bytes(word.try_into().unwrap()),
            None => {
                let mut word = [0u8; 8];
                let tail = &self.data[byte_pos.min(self.data.len())..];
                word[..tail.len()].copy_from_slice(tail);
                u64::from_be_bytes(word)
            }
        }
    }

    pub(crate) fn show_bits(&self, bits: usize) -> Option<u32> {
        let mut copy = *self;
        copy.read_bits(bits)
    }

    #[inline]
    pub(crate) fn read_bit(&mut self) -> Option<bool> {
        self.read_bits(1).map(|bit| bit != 0)
    }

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

    pub(crate) fn read_bytes(&mut self, count: usize) -> Option<Vec<u8>> {
        let mut bytes = Vec::with_capacity(count);
        for _ in 0..count {
            bytes.push(self.read_bits(8)? as u8);
        }
        Some(bytes)
    }

    /// `variable_bits(width)`: groups of `width` bits, each followed by a
    /// "read more" flag; every further group adds one to the value so far
    /// and shifts it up by `width`.
    ///
    /// `None` past the data, and `None` when the value does not fit a `u32`:
    /// a stream can chain any number of groups, and the value is never
    /// wrapped nor stripped of the high bits a shift would drop. The checks
    /// run once per group, not per bit.
    pub(crate) fn read_variable_bits(&mut self, width: usize) -> Option<u32> {
        let mut total = 0u32;
        loop {
            let value = self.read_bits(width)?;
            let read_more = self.read_bit()?;
            total = total.checked_add(value)?;
            if !read_more {
                return Some(total);
            }
            let next = total.checked_add(1)?;
            // The shift keeps every bit only if `width` of them are free at
            // the top. `next` is never zero, so a `width` of 32 or more ends
            // here too, before a shift that large could panic.
            if (next.leading_zeros() as usize) < width {
                return None;
            }
            total = next << width;
        }
    }

    /// Reads past a `variable_bits(width)` field; `None` where
    /// [`Self::read_variable_bits`] would be.
    pub(crate) fn skip_variable_bits(&mut self, width: usize) -> Option<()> {
        self.read_variable_bits(width).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::BitReader;

    /// The bit-at-a-time reader the word reader replaced, kept as its yardstick.
    fn read_bits_one_by_one(data: &[u8], bit_pos: usize, bits: usize) -> u32 {
        let mut value = 0u32;
        for pos in bit_pos..bit_pos + bits {
            value = (value << 1) | ((data[pos >> 3] >> (7 - (pos & 7))) & 1) as u32;
        }
        value
    }

    #[test]
    fn word_reads_match_bit_reads_at_every_width_and_offset() {
        let data: Vec<u8> = (0..23u32)
            .map(|i| (i.wrapping_mul(0x9e37_79b9) >> 13) as u8)
            .collect();
        let total = data.len() * 8;
        for bits in 0..=40 {
            for bit_pos in 0..=total {
                let mut reader = BitReader::with_offset(&data, bit_pos);
                let read = reader.read_bits(bits);
                if bit_pos + bits > total {
                    assert_eq!(read, None, "bits={bits} pos={bit_pos}");
                    assert_eq!(reader.position(), bit_pos);
                    continue;
                }
                // Past 32 bits only the low 32 survive.
                let skipped = bits.saturating_sub(32);
                let expected = read_bits_one_by_one(&data, bit_pos + skipped, bits - skipped);
                assert_eq!(read, Some(expected), "bits={bits} pos={bit_pos}");
                assert_eq!(reader.position(), bit_pos + bits);
            }
        }
    }

    /// `groups` of `width` bits, each followed by its "read more" flag,
    /// packed MSB first; the last group's flag is clear.
    fn variable_bits(groups: &[u32], width: usize) -> Vec<u8> {
        let mut bits = Vec::new();
        for (index, &group) in groups.iter().enumerate() {
            bits.extend((0..width).rev().map(|bit| (group >> bit) & 1 != 0));
            bits.push(index + 1 < groups.len());
        }
        let mut bytes = vec![0u8; bits.len().div_ceil(8)];
        for (index, bit) in bits.into_iter().enumerate() {
            bytes[index >> 3] |= u8::from(bit) << (7 - (index & 7));
        }
        bytes
    }

    /// The value `groups` encode, worked out wide: `None` past `u32`. A
    /// value only grows from group to group, so once past it stays past.
    fn variable_bits_value(groups: &[u32], width: usize) -> Option<u32> {
        let mut total = 0u128;
        for (index, &group) in groups.iter().enumerate() {
            if index > 0 {
                total = (total + 1) << width;
            }
            total += u128::from(group);
            if total > u128::from(u32::MAX) {
                return None;
            }
        }
        Some(total as u32)
    }

    fn read_variable(groups: &[u32], width: usize) -> Option<u32> {
        BitReader::new(&variable_bits(groups, width)).read_variable_bits(width)
    }

    #[test]
    fn variable_bits_decode_as_the_syntax_defines_them() {
        assert_eq!(read_variable(&[2], 2), Some(2));
        // (1 + 1) << 2 + 2
        assert_eq!(read_variable(&[1, 2], 2), Some(10));
        // ((0 + 1) << 8 + 0 + 1) << 8 + 5
        assert_eq!(read_variable(&[0, 0, 5], 8), Some(0x10105));
    }

    #[test]
    fn variable_bits_reach_u32_max() {
        // Each group after the first adds one before it shifts, so u32::MAX
        // in bytes is 0xfe, 0xfe, 0xfe, 0xff.
        assert_eq!(read_variable(&[0xfe, 0xfe, 0xfe, 0xff], 8), Some(u32::MAX));
        assert_eq!(
            read_variable(&[0xfe, 0xfe, 0xfe, 0xfe], 8),
            Some(u32::MAX - 1)
        );
    }

    #[test]
    fn an_add_past_u32_max_is_refused() {
        // u32::MAX, then "read more": the `+ 1` before the next shift
        // overflows. This is the add the fuzz crash panicked on; a release
        // build wrapped it to zero and carried on.
        let groups = [0xfe, 0xfe, 0xfe, 0xff, 0x00];
        assert_eq!(variable_bits_value(&groups, 8), None);
        assert_eq!(read_variable(&groups, 8), None);
    }

    #[test]
    fn a_shift_that_drops_bits_is_refused() {
        // 0xff_ffff + 1 = 0x100_0000: shifting it by 8 pushes its top bit
        // out of a `u32`. The old reader kept going with zero, in debug
        // builds too (a shift never panics on lost bits).
        let groups = [0xfe, 0xfe, 0xff, 0x00];
        assert_eq!(variable_bits_value(&groups, 8), None);
        assert_eq!(read_variable(&groups, 8), None);
        // One less still fits: 0xffff_ff00.
        assert_eq!(
            read_variable(&[0xfe, 0xfe, 0xfe, 0x00], 8),
            Some(0xffff_ff00)
        );
    }

    #[test]
    fn the_fuzz_crash_chain_is_refused() {
        // Width 2, every group 3 with "read more" set, as in the weekly fuzz
        // crash: n groups make (4^(n+1) - 7) / 3, so fifteen still fit and
        // the sixteenth does not. The old release build dropped high bits
        // nine times there, wrapped `+ 1` to zero and went on reading.
        assert_eq!(
            read_variable(&[3; 15], 2),
            Some(((1u64 << 32) - 7) as u32 / 3)
        );
        for count in [15usize, 16, 17, 40] {
            let groups = vec![3u32; count];
            assert_eq!(read_variable(&groups, 2), variable_bits_value(&groups, 2));
        }
        assert_eq!(read_variable(&[3; 16], 2), None);
    }

    #[test]
    fn variable_bits_match_a_wide_reference_or_are_refused() {
        // Every chain of up to `max_groups` groups drawn from a few values
        // per width, including each width's all-ones group.
        for width in [1usize, 2, 3, 5, 8, 11, 16, 31] {
            let top = (1u64 << width) as u32 - 1;
            let picks = [0, 1, top / 2, top];
            let max_groups = 40 / width + 3;
            let mut groups = Vec::new();
            let mut state = 0x9e37_79b9u32;
            for _ in 0..4000 {
                groups.clear();
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let count = 1 + (state >> 8) as usize % max_groups;
                for _ in 0..count {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    groups.push(picks[(state >> 28) as usize % picks.len()]);
                }
                let data = variable_bits(&groups, width);
                let mut reader = BitReader::new(&data);
                let read = reader.read_variable_bits(width);
                assert_eq!(
                    read,
                    variable_bits_value(&groups, width),
                    "width={width} {groups:?}"
                );
                if read.is_some() {
                    assert_eq!(reader.position(), groups.len() * (width + 1));
                }
            }
        }
    }

    #[test]
    fn widths_of_32_and_more_never_panic() {
        let data = [0xffu8; 32];
        for width in [32usize, 33, 64] {
            assert_eq!(BitReader::new(&data).read_variable_bits(width), None);
            let mut one_group = vec![0u8; 16];
            one_group[0] = 0x80;
            // A first group of zero with "read more" set: `next` is 1, and
            // only the shift check stands between it and `1 << width`.
            let mut zero_then_more = vec![0u8; 16];
            zero_then_more[width / 8] = 0x80 >> (width % 8);
            assert_eq!(
                BitReader::new(&zero_then_more).read_variable_bits(width),
                None,
                "width {width}"
            );
            // A single group, "read more" clear: its low 32 bits.
            assert!(
                BitReader::new(&one_group)
                    .read_variable_bits(width)
                    .is_some()
            );
        }
    }

    #[test]
    fn a_limit_stops_reads_inside_the_data() {
        let data = [0xffu8; 16];
        let mut reader = BitReader::new(&data);
        reader.set_limit_bits(20);
        assert_eq!(reader.read_bits(16), Some(0xffff));
        assert_eq!(reader.read_bits(5), None);
        assert_eq!(reader.read_bits(4), Some(0xf));
        assert_eq!(reader.read_bits(1), None);
    }
}
