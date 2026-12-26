// SPDX-License-Identifier: GPL-3.0-or-later
//
// Blocks built by a writer that mirrors the reader's bit map, for the tests
// of this crate and of the CLI.
#![allow(dead_code)]

use auro::block::{MAX_BLOCK, SYNC_SAMPLES, bit_location, block_crc};

/// Deterministic 24-bit "audio": a linear congruential generator, so the
/// low bits are as random as a real mix's before the encoder borrows them.
pub struct Lcg(pub u32);

impl Lcg {
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> i32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((self.0 >> 8) as i32) << 8 >> 8
    }
}

fn set_bit(samples: &mut [i32], idx: usize, bit: u32, value: u32) {
    let mask = 1i32 << bit;
    if value & 1 != 0 {
        samples[idx] |= mask;
    } else {
        samples[idx] &= !mask;
    }
}

struct Writer<'a> {
    samples: &'a mut [i32],
    m: usize,
    pos: usize,
}

impl Writer<'_> {
    fn put(&mut self, bits: u32, value: u32) {
        for i in (0..bits).rev() {
            let (idx, b) = bit_location(self.pos, self.m, true);
            set_bit(self.samples, idx, b, (value >> i) & 1);
            self.pos += 1;
        }
    }
}

/// Build one block: `block_size` samples borrowing `m` bits, announcing
/// `config` on stream slot `slot`. `adol` is appended after the `0x1E`
/// announcement, before the terminator.
pub fn build_block(
    seed: u32,
    block_size: usize,
    m: usize,
    config: u8,
    slot: u8,
    adol: &[(u8, u32, u32)],
) -> Vec<i32> {
    let mut lcg = Lcg(seed);
    let mut s: Vec<i32> = (0..block_size).map(|_| lcg.next()).collect();
    write_block(&mut s, m, config, slot, adol, CODEBOOK);
    s
}

/// The sync header of a block of `block_size` samples borrowing `m` bits,
/// over the first sixteen of `s`.
pub fn write_header(s: &mut [i32], block_size: usize, m: usize) {
    for v in s.iter_mut().take(SYNC_SAMPLES) {
        *v &= !0b111;
        *v |= 1;
    }
    let size_code = if block_size == 1000 {
        0x3Du32
    } else {
        ((block_size - SYNC_SAMPLES) >> 4) as u32
    };
    for i in 0..8 {
        set_bit(s, i, 2, (size_code >> (7 - i)) & 1);
    }
    for i in 8..12 {
        set_bit(s, i, 2, 0);
    }
    let width_code = 14 - m as u32;
    for i in 12..16 {
        set_bit(s, i, 2, (width_code >> (15 - i)) & 1);
    }
}

/// The codebook size code of [`build_block`].
const CODEBOOK: u8 = 3;

/// Make a block of the audio in `s`, all of it, as [`build_block`] does.
/// A `codebook` size code past 0x53 stands for no size: such a block passes
/// its checks and does not decode.
pub fn write_block(
    s: &mut [i32],
    m: usize,
    config: u8,
    slot: u8,
    adol: &[(u8, u32, u32)],
    codebook: u8,
) {
    let block_size = s.len();
    assert!(block_size <= MAX_BLOCK);
    write_header(s, block_size, m);
    // Payload.
    let mut w = Writer {
        samples: &mut *s,
        m,
        pos: 48,
    };
    w.put(8, 1);
    w.put(8, 10);
    w.put(1, 0);
    w.put(1, 0);
    w.put(2, 0);
    w.put(4, 0);
    w.put(8, u32::from(codebook));
    w.put(8, 1); // one ADOL block
    w.put(8, 5);
    w.put(8, u32::from(slot));
    w.put(8, 0xFF);
    w.put(8, 0xFF);
    w.put(8, 0xFF);
    for _ in 0..4 {
        w.put(8, 0);
    }
    w.put(8, 1); // tag
    w.put(8, 0x1E);
    w.put(8, u32::from(config));
    for &(op, a, b) in adol {
        w.put(8, u32::from(op));
        match op {
            0x40 => {
                w.put(8, a);
                w.put(8, b);
            }
            0x01 | 0x03 | 0x5A..=0x62 => w.put(16, a),
            0x64..=0x6C => w.put(24, a),
            0x0E | 0x46 | 0x6E..=0x76 | 0x80..=0x85 | 0x8C..=0x90 => w.put(32, a),
            _ => w.put(8, a),
        }
    }
    w.put(8, 0);
    // Reserved bits.
    let mut pos = 17 * m - 1;
    while pos < m * block_size {
        let (idx, b) = bit_location(pos, m, false);
        set_bit(s, idx, b, 0);
        pos += SYNC_SAMPLES * m;
    }
    // CRC last: it covers everything else.
    let crc = block_crc(s);
    for i in 0..16 {
        set_bit(s, i, 1, u32::from((crc >> (15 - i)) & 1));
    }
}

/// `len` samples or a little more of a carrier channel of 1000-sample blocks
/// where much goes wrong: blocks damaged, undecodable or running into the next
/// one, gaps, runs of ones. When `wild`, so does what an unfolder does not
/// forget at once: blocks longer than the others, and more sync runs at once
/// than a detector follows.
pub fn rough_carrier(seed: u32, len: usize, wild: bool) -> Vec<i32> {
    let mut lcg = Lcg(seed);
    let mut s: Vec<i32> = Vec::new();
    while s.len() < len {
        let mut pick = |n: usize| (lcg.next() >> 6) as usize % n;
        // An output of the test's own carriers, or none of them.
        let slot = [0, 1, 9, 5][pick(4)];
        let at = s.len();
        let (kind, extra) = (pick(24), pick(200));
        let blocks = [2048, 4096, 1008][pick(3)];
        let mut grow = |s: &mut Vec<i32>, n: usize| s.extend((0..n).map(|_| lcg.next()));
        let write = |s: &mut [i32], codebook| write_block(s, 3, 62, slot, &[], codebook);
        match kind {
            0 => grow(&mut s, extra),
            1 => {
                grow(&mut s, 1000);
                write(&mut s[at..], 0xFF);
            }
            2 => {
                grow(&mut s, 1000);
                write(&mut s[at..], CODEBOOK);
                s[at + 5 * extra] ^= 8;
            }
            3 if wild => {
                grow(&mut s, blocks);
                write(&mut s[at..], CODEBOOK);
            }
            4 => {
                // The next header starts past the last reserved bit, which
                // would break its run of ones.
                let next = at + 993 + extra % 7;
                grow(&mut s, next + 1000 - at);
                write(&mut s[next..], CODEBOOK);
                write(&mut s[at..at + 1000], CODEBOOK);
            }
            5 if wild => {
                grow(&mut s, 500);
                for header in 0..2 + extra % 8 {
                    write_header(&mut s[at + 50 * header..], [4096, 1000, 16][header % 3], 3);
                    s[at + 50 * header + 16] &= !1;
                }
            }
            6 => {
                grow(&mut s, extra);
                s[at..].iter_mut().for_each(|v| *v |= 1);
            }
            _ => {
                grow(&mut s, 1000);
                write(&mut s[at..], CODEBOOK);
            }
        }
    }
    s
}
