// SPDX-License-Identifier: GPL-3.0-or-later
//
// The parser and the detector on built blocks, without any real carrier.

use auro::{BlockError, ChannelConfig, Detector, Layout, parse_block, parse_sync};
use blocks::{Lcg, build_block};

mod blocks;

#[test]
fn a_synthetic_block_parses_back() {
    let block = build_block(7, 1000, 3, 62, 0, &[(0x64, 0x010203, 0), (0x40, 2, 200)]);
    let header = parse_sync(&block).expect("sync");
    assert_eq!(header.block_size, 1000);
    assert_eq!(header.lsb_bits, 3);
    let info = parse_block(&block, header).expect("block");
    assert_eq!(info.config, Some(ChannelConfig(62)));
    assert_eq!(info.stream_ids, [0, 0xFF, 0xFF, 0xFF]);
    assert_eq!(info.adol_instructions, 4);
}

#[test]
fn wider_borrow_and_a_power_of_two_block() {
    for m in [4usize, 5, 8, 10] {
        let block = build_block(11 + m as u32, 1024, m, 50, 4, &[]);
        let header = parse_sync(&block).expect("sync");
        assert_eq!((header.block_size, header.lsb_bits), (1024, m as u8));
        let info = parse_block(&block, header).expect("block");
        assert_eq!(info.config, Some(ChannelConfig(50)));
    }
}

#[test]
fn one_flipped_audio_bit_fails_the_crc() {
    let mut block = build_block(3, 1000, 3, 62, 0, &[]);
    let header = parse_sync(&block).unwrap();
    block[500] ^= 1 << 12;
    assert_eq!(parse_block(&block, header), Err(BlockError::Crc));
}

#[test]
fn a_set_reserved_bit_is_rejected_before_the_crc() {
    let mut block = build_block(3, 1000, 3, 62, 0, &[]);
    let header = parse_sync(&block).unwrap();
    // m = 3: bit 0 of sample 16 is the first reserved bit.
    block[16] |= 1;
    assert_eq!(parse_block(&block, header), Err(BlockError::ReservedBit));
}

#[test]
fn the_detector_latches_after_three_agreeing_blocks() {
    let mut stream = Vec::new();
    for seed in 0..4u32 {
        stream.extend(build_block(100 + seed, 1000, 3, 62, 0, &[]));
    }
    let mut det = Detector::new(2);
    let mut latched = None;
    let mut announcements = 0;
    // Odd chunking, and a second channel that carries nothing.
    for (i, chunk) in stream.chunks(333).enumerate() {
        if let Some(d) = det.push(0, chunk) {
            announcements += 1;
            latched = Some((d, i));
        }
        det.push(1, &vec![0x1234 << 3; chunk.len()]);
    }
    let (d, when) = latched.expect("latched");
    assert_eq!(announcements, 1);
    assert_eq!(d.config, ChannelConfig(62));
    assert_eq!(d.original, Layout(32703));
    assert_eq!(d.carrier, Layout(447));
    assert_eq!(d.block_size, 1000);
    // Three blocks are 3000 samples: latched on the chunk that completes them.
    assert_eq!(when, 3000 / 333);
    assert_eq!(det.stats(0).valid_blocks, 4);
    assert_eq!(det.stats(1).valid_blocks, 0);
}

#[test]
fn noise_never_latches() {
    let mut lcg = Lcg(99);
    let noise: Vec<i32> = (0..200_000).map(|_| lcg.next()).collect();
    let mut det = Detector::new(1);
    assert!(det.push(0, &noise).is_none());
    assert!(det.detection().is_none());
    assert_eq!(det.stats(0).valid_blocks, 0);
}

#[test]
fn a_disagreeing_block_restarts_the_count() {
    let mut stream = Vec::new();
    stream.extend(build_block(1, 1000, 3, 62, 0, &[]));
    stream.extend(build_block(2, 1000, 3, 62, 0, &[]));
    stream.extend(build_block(3, 1000, 3, 50, 0, &[]));
    stream.extend(build_block(4, 1000, 3, 62, 0, &[]));
    stream.extend(build_block(5, 1000, 3, 62, 0, &[]));
    let mut det = Detector::new(1);
    assert!(det.push(0, &stream).is_none());
    stream.clear();
    stream.extend(build_block(6, 1000, 3, 62, 0, &[]));
    assert_eq!(
        det.push(0, &stream).map(|d| d.config),
        Some(ChannelConfig(62))
    );
}
