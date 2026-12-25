// SPDX-License-Identifier: Apache-2.0
//! The word length a lossless track really uses, measured on its samples.
//!
//! A TrueHD stream does not state it. Its major sync has no such field, and
//! the quantiser steps its blocks declare only bound it from above: a silent
//! channel declares none, and reads as 24 bits. What the samples hold in their
//! low bits is the answer, so it takes a decode.

use std::collections::BTreeMap;

use serde::Serialize;
use truehd::process::decode::DecodedAccessUnit;

/// The width samples are decoded in.
const WIDTH: u32 = 24;
const CHANNELS: usize = 16;
/// Fewer non-zero samples than this in a window say nothing: the low bits of a
/// handful of samples, the last ones of a fade say, can all be zero by chance.
const MIN_SAMPLES: u32 = 64;

/// Measures the word length second by second.
#[derive(Default)]
pub struct Meter {
    /// Samples of the current window, its bits together, and how many samples
    /// were not zero.
    length: u32,
    bits: i32,
    sounding: u32,
    windows: BTreeMap<u32, u64>,
    silent: u64,
}

/// What a [`Meter`] found, as `--bit-depth` prints it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BitDepth {
    /// The shortest and longest word length of a window, and the most common
    /// one (the longer of two equally common); `null` when all was silent, or
    /// nothing was decoded (`silent` is 0 then).
    pub min: Option<u32>,
    pub max: Option<u32>,
    pub main: Option<u32>,
    /// How many one-second windows had each word length.
    pub windows: BTreeMap<u32, u64>,
    /// Windows that were silent, or as good as.
    pub silent: u64,
}

impl Meter {
    pub fn unit(&mut self, unit: &DecodedAccessUnit) {
        // A second rendering of time already measured.
        if unit.is_duplicate {
            return;
        }
        let rows = &unit.pcm_data[..unit.sample_length.min(unit.pcm_data.len())];
        self.rows(rows, unit.channel_count, unit.sampling_frequency);
    }

    fn rows(&mut self, rows: &[[i32; CHANNELS]], channels: usize, rate: u32) {
        // Whole rows, then the channels in use: the loop has a fixed width.
        let mut bits = [0i32; CHANNELS];
        let mut sounding = [0u32; CHANNELS];
        for row in rows {
            for channel in 0..CHANNELS {
                bits[channel] |= row[channel];
                sounding[channel] += u32::from(row[channel] != 0);
            }
        }
        let channels = channels.min(CHANNELS);
        self.bits |= bits[..channels].iter().fold(0, |all, bits| all | bits);
        self.sounding += sounding[..channels].iter().sum::<u32>();
        self.length += rows.len() as u32;
        if self.length >= rate.max(1) {
            self.close();
        }
    }

    fn close(&mut self) {
        if self.sounding < MIN_SAMPLES {
            self.silent += 1;
        } else {
            let depth = WIDTH.saturating_sub(self.bits.trailing_zeros());
            *self.windows.entry(depth).or_default() += 1;
        }
        self.length = 0;
        self.bits = 0;
        self.sounding = 0;
    }

    pub fn finish(mut self) -> BitDepth {
        // The end of a stream falls within a window, too short to be one. It
        // only counts when nothing but silence came before it.
        if self.length > 0 && self.windows.is_empty() {
            self.close();
        }
        BitDepth {
            min: self.windows.keys().next().copied(),
            max: self.windows.keys().next_back().copied(),
            main: self
                .windows
                .iter()
                .max_by_key(|&(_, count)| count)
                .map(|(&depth, _)| depth),
            windows: self.windows,
            silent: self.silent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// `count` rows whose first channel uses `depth` bits and whose channel 9,
    /// past the ones in use, uses all 24.
    fn rows(depth: u32, count: usize) -> Vec<[i32; CHANNELS]> {
        (0..count as i32)
            .map(|n| {
                let mut row = [0; CHANNELS];
                row[0] = (-1 - n) << (WIDTH - depth);
                row[9] = 1;
                row
            })
            .collect()
    }

    fn measure(parts: &[(u32, usize)]) -> BitDepth {
        let mut meter = Meter::default();
        for &(depth, count) in parts {
            for unit in rows(depth, count).chunks(40) {
                meter.rows(unit, 8, RATE);
            }
        }
        meter.finish()
    }

    #[test]
    fn each_second_has_its_word_length() {
        let second = RATE as usize;
        let depth = measure(&[(20, 2 * second), (16, second), (18, second)]);
        assert_eq!(depth.windows, [(16, 1), (18, 1), (20, 2)].into());
        assert_eq!(
            (depth.min, depth.main, depth.max),
            (Some(16), Some(20), Some(20))
        );
    }

    #[test]
    fn the_longer_of_two_equally_common_lengths_is_the_main_one() {
        let second = RATE as usize;
        assert_eq!(measure(&[(20, second), (16, second)]).main, Some(20));
    }

    #[test]
    fn silence_has_no_word_length() {
        let mut meter = Meter::default();
        let silence = vec![[0; CHANNELS]; RATE as usize];
        meter.rows(&silence, 8, RATE);
        // The last few samples of a fade are as good as silence.
        meter.rows(&silence[..silence.len() - 40], 8, RATE);
        meter.rows(&rows(12, 40), 8, RATE);
        let depth = meter.finish();
        assert_eq!((depth.min, depth.max, depth.main), (None, None, None));
        assert_eq!(depth.silent, 2);
    }

    #[test]
    fn the_unfinished_last_window_counts_only_when_it_is_alone() {
        let second = RATE as usize;
        assert_eq!(measure(&[(20, second), (12, 400)]).min, Some(20));
        assert_eq!(measure(&[(12, 400)]).min, Some(12));

        let mut meter = Meter::default();
        meter.rows(&vec![[0; CHANNELS]; second], 8, RATE);
        meter.rows(&rows(20, 400), 8, RATE);
        let depth = meter.finish();
        assert_eq!((depth.min, depth.silent), (Some(20), 1));
    }

    #[test]
    fn a_second_rendering_of_the_same_time_is_left_out() {
        let unit = |depth: u32, is_duplicate: bool| DecodedAccessUnit {
            sampling_frequency: RATE,
            sample_length: 400,
            channel_count: 8,
            pcm_data: rows(depth, 400),
            is_duplicate,
            ..DecodedAccessUnit::default()
        };
        let mut meter = Meter::default();
        meter.unit(&unit(16, false));
        meter.unit(&unit(24, true));
        assert_eq!(meter.finish().windows, [(16, 1)].into());
    }
}
