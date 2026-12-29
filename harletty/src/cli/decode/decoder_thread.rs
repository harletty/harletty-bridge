// SPDX-License-Identifier: Apache-2.0
use super::payloads::CarriedUnit;
use super::processor::{FrameReader, SerialDecoder, Timeline, TruehdSetup};
use crate::input::InputReader;
use anyhow::Result;
use indicatif::ProgressBar;
use std::sync::mpsc;
use std::thread;
use truehd::process::decode::DecodedAccessUnit;

pub struct DecoderThreadConfig {
    pub setup: TruehdSetup,
    /// Bounded, so that decoding waits for a writer slower than it instead of
    /// piling the decoded audio up in memory.
    pub tx: mpsc::SyncSender<Result<CarriedUnit>>,
    /// Access units the writer has finished with, to decode the next ones into.
    pub spare: mpsc::Receiver<Box<DecodedAccessUnit>>,
    pub pb_clone: Option<ProgressBar>,
    /// The input from its first byte (what the probe read comes again).
    pub input: InputReader,
}

pub fn spawn_decoder_thread(config: DecoderThreadConfig) -> thread::JoinHandle<Result<()>> {
    thread::spawn(move || -> Result<()> {
        let DecoderThreadConfig {
            setup,
            tx,
            spare,
            pb_clone,
            mut input,
        } = config;

        let mut reader = FrameReader::new(pb_clone);
        let mut decoder = SerialDecoder::new(setup, tx, spare);
        input.process_chunks(64 * 1024, |chunk| {
            Ok(reader.push(chunk, |number, frame| decoder.frame(number, frame)))
        })?;
        log_totals(reader.count, &decoder.timeline);
        Ok(())
    })
}

/// Sums a decode up, on however many threads it ran.
pub(super) fn log_totals(frame_count: u64, timeline: &Timeline) {
    let Timeline {
        total_samples,
        gap_access_units,
        gap_samples,
        ..
    } = timeline;
    log::info!("Processing complete: {frame_count} frames, {total_samples} samples");

    if *gap_access_units > 0 {
        // Worth stating plainly: the output is not lossless any more, but
        // it is still in sync, which is the trade the alternative gets
        // wrong in the other direction.
        let sample_rate = timeline.sample_rate().unwrap_or(48000).max(1) as f64;
        log::warn!(
            "{gap_access_units} access units could not be decoded and were replaced with \
             silence ({gap_samples} samples, {:.0} ms). Output length is preserved; \
             audio stays aligned with the source timeline.",
            *gap_samples as f64 / sample_rate * 1000.0
        );
    }
}
