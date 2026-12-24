//! What the families' IEC 61937 paths share about the payload itself.

/// Swap the two bytes of every 16-bit word of `data`, in place: a burst
/// payload is made of words, and one captured in the other byte order becomes
/// the bitstream (or the reverse). An odd last byte is half a word, and stays
/// as it is.
pub fn swap_words(data: &mut [u8]) {
    for word in data.as_chunks_mut::<2>().0 {
        word.swap(0, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_whole_words_and_leaves_an_odd_last_byte() {
        for (data, swapped) in [
            (&[][..], &[][..]),
            (&[1], &[1]),
            (&[1, 2], &[2, 1]),
            (&[1, 2, 3], &[2, 1, 3]),
            (&[1, 2, 3, 4], &[2, 1, 4, 3]),
        ] {
            let mut out = data.to_vec();
            swap_words(&mut out);
            assert_eq!(out, swapped);
            swap_words(&mut out);
            assert_eq!(out, data, "twice is the payload again");
        }
    }
}
