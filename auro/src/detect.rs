// SPDX-License-Identifier: GPL-3.0-or-later
//
// Streaming detection over the lossless channels of a decoder.
//
// Each carrier channel gets a fixed ring of recent samples and a small
// candidate list. A run of sixteen sync ones proposes a block; when the
// block's last sample arrives it is copied out contiguously and validated.
// Storage is allocated once, at construction, and nothing is allocated per
// sample: this runs inside the realtime decode path.

use crate::block::{
    BlockError, BlockInfo, MAX_BLOCK, SYNC_SAMPLES, SyncHeader, parse_block, parse_sync,
};
use crate::decode::StreamId;
use crate::layout::{ChannelConfig, Layout};

/// Ring capacity per channel. A power of two so indexing is a mask; larger
/// than [`MAX_BLOCK`] plus the longest run a candidate can be proposed at.
const RING: usize = 8192;
const RING_MASK: u64 = (RING - 1) as u64;
/// Sync candidates kept per channel. A block can hold a few accidental runs
/// of sixteen ones in its audio bits; each is checked and dropped.
const MAX_PENDING: usize = 4;
/// Validated blocks that must agree before a configuration is announced.
const CONFIRMATIONS: u8 = 3;

/// A latched Auro-Codec carrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detection {
    pub config: ChannelConfig,
    /// What a full decode would restore.
    pub original: Layout,
    /// What the PCM plays as without a decoder.
    pub carrier: Layout,
    /// Block length in samples.
    pub block_size: u16,
}

impl Detection {
    /// The streams of [`Self::original`], in its channel order: what the
    /// carrier unfolds to. `None` for a layout without a known stream list.
    pub fn outputs(&self) -> Option<Vec<StreamId>> {
        let streams = self.original.streams()?;
        Some(streams.as_slice().iter().map(|&id| StreamId(id)).collect())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelStats {
    /// Blocks that passed the reserved-bit and CRC checks.
    pub valid_blocks: u64,
    /// Sync runs that did not turn into a valid block.
    pub rejected: u64,
    /// Smallest and largest LSB width seen on valid blocks (0 when none).
    pub min_lsb_bits: u8,
    pub max_lsb_bits: u8,
}

struct Candidate {
    start: u64,
    block_size: u16,
}

pub(crate) struct ChannelDetector {
    ring: Box<[i32]>,
    /// Samples pushed so far; the next sample lands at `count & RING_MASK`.
    count: u64,
    /// Bit 0 of the last sixteen samples, the latest in the top bit.
    last_ones: u16,
    pending: [Candidate; MAX_PENDING],
    pending_len: usize,
    /// Whether a candidate found the list full.
    dropped: bool,
    stats: ChannelStats,
}

impl ChannelDetector {
    pub(crate) fn new() -> Self {
        Self {
            ring: vec![0; RING].into_boxed_slice(),
            count: 0,
            last_ones: 0,
            pending: std::array::from_fn(|_| Candidate {
                start: 0,
                block_size: 0,
            }),
            pending_len: 0,
            dropped: false,
            stats: ChannelStats::default(),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.count = 0;
        self.last_ones = 0;
        self.pending_len = 0;
        self.dropped = false;
        self.stats = ChannelStats::default();
    }

    pub(crate) fn stats(&self) -> ChannelStats {
        self.stats
    }

    /// Samples pushed so far.
    pub(crate) fn count(&self) -> u64 {
        self.count
    }

    /// Whether a sync run was passed over for want of room among the
    /// candidates: which one is depends on those before it.
    pub(crate) fn dropped(&self) -> bool {
        self.dropped
    }

    fn copy_out(&self, start: u64, len: usize, into: &mut [i32]) {
        let at = (start & RING_MASK) as usize;
        let head = len.min(RING - at);
        into[..head].copy_from_slice(&self.ring[at..at + head]);
        into[head..len].copy_from_slice(&self.ring[..len - head]);
    }

    /// Push samples; every validated block is handed to `on_block` with its
    /// samples, its header and what its ADOL layer said. `start` is the
    /// absolute index of the block's first sample in this channel's stream.
    pub(crate) fn push(
        &mut self,
        samples: &[i32],
        scratch: &mut [i32],
        mut on_block: impl FnMut(u64, &[i32], SyncHeader, BlockInfo),
    ) {
        // The sync runs are looked for 64 samples at a time. The ring then
        // holds up to 64 samples past `count`, over ones long out of reach:
        // a candidate's are among the last `MAX_BLOCK`, half the ring.
        for group in samples.chunks(64) {
            let base = self.count;
            let at = (base & RING_MASK) as usize;
            let (head, tail) = group.split_at(group.len().min(RING - at));
            self.ring[at..at + head.len()].copy_from_slice(head);
            self.ring[..tail.len()].copy_from_slice(tail);

            let ones = group
                .iter()
                .enumerate()
                .fold(0u64, |ones, (i, &s)| ones | u64::from(s as u32 & 1) << i);
            // Bit 16 + i is sample i of the group; below are the sixteen
            // samples before it.
            let seen = u128::from(ones) << 16 | u128::from(self.last_ones);
            self.last_ones = (seen >> group.len()) as u16;
            // A header is sixteen ones followed by the block's first
            // reserved bit, which is always clear. So a candidate is
            // proposed by the zero that ends a run, for the sixteen
            // samples before that zero: a stray one ahead of a header
            // (the previous block's last payload bit) lengthens the run
            // without moving the header.
            let mut runs = seen & seen >> 1;
            runs &= runs >> 2;
            runs &= runs >> 4;
            runs &= runs >> 8;
            let mut ends = (runs & !(seen >> 16)) as u64 & (u64::MAX >> (64 - group.len()));
            while ends != 0 {
                let zero = base + u64::from(ends.trailing_zeros());
                ends &= ends - 1;
                self.settle_until(zero, scratch, &mut on_block);
                self.count = zero + 1;
                self.propose(zero - SYNC_SAMPLES as u64, scratch);
                self.settle(scratch, &mut on_block);
            }
            self.settle_until(base + group.len() as u64, scratch, &mut on_block);
        }
    }

    /// Keep the sixteen samples from `start` as a candidate, if they are a
    /// header.
    fn propose(&mut self, start: u64, scratch: &mut [i32]) {
        self.copy_out(start, SYNC_SAMPLES, scratch);
        let Some(header) = parse_sync(&scratch[..SYNC_SAMPLES]) else {
            return;
        };
        if self.pending_len == MAX_PENDING {
            self.dropped = true;
            return;
        }
        self.pending[self.pending_len] = Candidate {
            start,
            block_size: header.block_size,
        };
        self.pending_len += 1;
    }

    /// Move `count` on to `limit`, validating the candidates whose blocks
    /// end on the way, each at its last sample.
    fn settle_until(
        &mut self,
        limit: u64,
        scratch: &mut [i32],
        on_block: &mut impl FnMut(u64, &[i32], SyncHeader, BlockInfo),
    ) {
        while let Some(end) = self.pending[..self.pending_len]
            .iter()
            .map(|c| c.start + u64::from(c.block_size))
            .min()
            .filter(|&end| end <= limit)
        {
            self.count = end;
            self.settle(scratch, on_block);
        }
        self.count = limit;
    }

    /// Validate every candidate whose block is now complete.
    fn settle(
        &mut self,
        scratch: &mut [i32],
        on_block: &mut impl FnMut(u64, &[i32], SyncHeader, BlockInfo),
    ) {
        let mut i = 0;
        while i < self.pending_len {
            let Candidate { start, block_size } = self.pending[i];
            let len = usize::from(block_size);
            if start + len as u64 > self.count {
                i += 1;
                continue;
            }
            // Remove by swapping the last candidate in; order is irrelevant.
            self.pending_len -= 1;
            self.pending.swap(i, self.pending_len);

            self.copy_out(start, len, scratch);
            let block = &scratch[..len];
            let Some(header) = parse_sync(block) else {
                self.stats.rejected += 1;
                continue;
            };
            match parse_block(block, header) {
                Ok(info) => {
                    self.stats.valid_blocks += 1;
                    let m = header.lsb_bits;
                    if self.stats.min_lsb_bits == 0 || m < self.stats.min_lsb_bits {
                        self.stats.min_lsb_bits = m;
                    }
                    if m > self.stats.max_lsb_bits {
                        self.stats.max_lsb_bits = m;
                    }
                    on_block(start, block, header, info);
                }
                Err(BlockError::Truncated) => unreachable!("block copied whole"),
                Err(_) => self.stats.rejected += 1,
            }
        }
    }
}

/// Detector over the lossless channels of one stream.
pub struct Detector {
    channels: Vec<ChannelDetector>,
    scratch: Box<[i32]>,
    latched: Option<Detection>,
    /// The configuration seen on the last valid block, and how many blocks in
    /// a row agreed with it.
    candidate: Option<(ChannelConfig, u16, u8)>,
}

impl Detector {
    /// A detector for `channels` carrier channels. All storage is allocated
    /// here.
    pub fn new(channels: usize) -> Self {
        Self {
            channels: (0..channels).map(|_| ChannelDetector::new()).collect(),
            scratch: vec![0; MAX_BLOCK].into_boxed_slice(),
            latched: None,
            candidate: None,
        }
    }

    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// Feed the next samples of one channel. Returns the detection the first
    /// time it latches, `None` on every other call.
    pub fn push(&mut self, channel: usize, samples: &[i32]) -> Option<Detection> {
        let already = self.latched.is_some();
        let Some(det) = self.channels.get_mut(channel) else {
            return None;
        };
        let scratch = &mut self.scratch;
        let latched = &mut self.latched;
        let candidate = &mut self.candidate;
        det.push(samples, scratch, |_, _, _, info| {
            if latched.is_some() {
                return;
            }
            let Some(config) = info.config else {
                return;
            };
            let (Some(original), Some(carrier)) = (config.original(), config.carrier()) else {
                return;
            };
            let block_size = info.header.block_size;
            let agreed = match *candidate {
                Some((c, b, n)) if c == config && b == block_size => n + 1,
                _ => 1,
            };
            *candidate = Some((config, block_size, agreed));
            if agreed >= CONFIRMATIONS {
                *latched = Some(Detection {
                    config,
                    original,
                    carrier,
                    block_size,
                });
            }
        });
        if already { None } else { self.latched }
    }

    pub fn detection(&self) -> Option<Detection> {
        self.latched
    }

    pub fn stats(&self, channel: usize) -> ChannelStats {
        self.channels
            .get(channel)
            .map(|c| c.stats)
            .unwrap_or_default()
    }

    /// Forget everything; storage is kept.
    pub fn reset(&mut self) {
        for c in &mut self.channels {
            c.reset();
        }
        self.latched = None;
        self.candidate = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_blocks::{Lcg, rough_carrier};

    /// The search one sample at a time, which the one by 64 has to match.
    fn push_by_sample(
        det: &mut ChannelDetector,
        run_ones: &mut u32,
        samples: &[i32],
        scratch: &mut [i32],
        mut on_block: impl FnMut(u64, &[i32], SyncHeader, BlockInfo),
    ) {
        for &s in samples {
            det.ring[(det.count & RING_MASK) as usize] = s;
            det.count += 1;
            if s & 1 != 0 {
                *run_ones += 1;
            } else {
                if *run_ones >= SYNC_SAMPLES as u32 {
                    det.propose(det.count - 1 - SYNC_SAMPLES as u64, scratch);
                }
                *run_ones = 0;
            }
            det.settle(scratch, &mut on_block);
        }
    }

    fn agree(stream: &[i32], chunks: &mut Lcg) -> (ChannelStats, bool) {
        let (mut a, mut b) = (ChannelDetector::new(), ChannelDetector::new());
        let (mut from_a, mut from_b) = (Vec::new(), Vec::new());
        let mut run_ones = 0;
        let mut scratch = vec![0; MAX_BLOCK];
        let mut rest = stream;
        while !rest.is_empty() {
            let n = 1 + (chunks.next() >> 6) as usize % 700;
            let (chunk, after) = rest.split_at(n.min(rest.len()));
            rest = after;
            a.push(chunk, &mut scratch, |start, s, header, info| {
                from_a.push((start, s.to_vec(), header, info));
            });
            push_by_sample(
                &mut b,
                &mut run_ones,
                chunk,
                &mut scratch,
                |start, s, h, i| {
                    from_b.push((start, s.to_vec(), h, i));
                },
            );
            assert!(from_a == from_b, "blocks before sample {}", b.count);
            assert_eq!((a.count, a.stats, a.dropped), (b.count, b.stats, b.dropped));
            let pending = |d: &ChannelDetector| -> Vec<(u64, u16)> {
                let pending = &d.pending[..d.pending_len];
                pending.iter().map(|c| (c.start, c.block_size)).collect()
            };
            assert_eq!(pending(&a), pending(&b), "at sample {}", b.count);
        }
        (a.stats, a.dropped)
    }

    #[test]
    fn the_search_by_64_finds_what_the_search_by_sample_does() {
        let mut chunks = Lcg(5);
        for seed in 0..12 {
            let wild = seed % 2 == 0;
            let (stats, dropped) = agree(&rough_carrier(seed, 200_000, wild), &mut chunks);
            assert!(stats.valid_blocks > 100 && stats.rejected > 5);
            assert_eq!(dropped, wild);
        }
        // Mostly ones: a run ends every few dozen samples.
        for seed in 0..4 {
            let mut lcg = Lcg(seed);
            let ones: Vec<i32> = (0..100_000)
                .map(|_| lcg.next())
                .map(|v| v | i32::from(v >> 8 & 31 != 0))
                .collect();
            let (stats, dropped) = agree(&ones, &mut chunks);
            assert!(stats.rejected > 100 && dropped);
        }
    }
}
