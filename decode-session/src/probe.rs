// SPDX-License-Identifier: GPL-3.0-or-later
//! Where a stream of each codec starts in raw bytes: one validated checker
//! per codec, the same for the realtime plugins' probes (Omniphony's
//! `BridgeLib::probe`) and the CLI's codec detection.
//!
//! A checker judges a candidate start at the first byte it is shown and
//! answers [`Start`]. It is stateless and bounded: a candidate costs at most
//! the codec's longest header (its `Need` says how much). Nothing here
//! allocates. What needs a decoder's own parsing (a header's frame size, a
//! checksum the decoder defines) is passed in by the caller, which holds the
//! decoder crate: this crate has no dependency.

pub mod dolby;
pub mod dts;
pub mod iamf;

/// What a checker makes of a candidate stream start at the first byte of
/// the bytes it is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// A validated start.
    Claim,
    /// Possibly a start, undecidable before this many bytes from it are
    /// shown: always more than were shown.
    Need(usize),
    /// Not a start of this codec.
    Reject,
}

/// `Need` the sync word `sync` when `data` is a prefix of it, `Reject` when
/// it is not; `None` once the whole sync word is there.
#[inline]
pub fn sync_prefix(data: &[u8], sync: &[u8]) -> Option<Start> {
    let shown = data.len().min(sync.len());
    if data[..shown] != sync[..shown] {
        Some(Start::Reject)
    } else if shown < sync.len() {
        Some(Start::Need(sync.len()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sync_word_is_needed_whole() {
        let sync = [0xAB, 0xCD, 0xEF];
        assert_eq!(sync_prefix(&[], &sync), Some(Start::Need(3)));
        assert_eq!(sync_prefix(&[0xAB], &sync), Some(Start::Need(3)));
        assert_eq!(sync_prefix(&[0xAB, 0xCD], &sync), Some(Start::Need(3)));
        assert_eq!(sync_prefix(&[0xAB, 0xCD, 0xEF], &sync), None);
        assert_eq!(sync_prefix(&[0xAB, 0xCD, 0xEF, 0x00], &sync), None);
        assert_eq!(sync_prefix(&[0xAB, 0xCE], &sync), Some(Start::Reject));
        assert_eq!(sync_prefix(&[0x00], &sync), Some(Start::Reject));
    }
}
