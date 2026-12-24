// SPDX-License-Identifier: Apache-2.0
//! What every decode does around its codec: the progress bar, the messages
//! of the decoder thread, its end, and the figures of a decode that worked.
//!
//! A decode with a decoder thread is [`DecodeRun::receive`], the handler's
//! own finalize, then [`DecodeRun::join`]; one without is
//! [`DecodeRun::inline`]. They mark the bar differently when the *handler*
//! fails, to write its output say: `inline` ends it with "decode failed",
//! as for any error, and the threaded decode leaves it as it is, only the
//! decoder's errors being marked.

use super::progress::create_progress_bar;
use anyhow::Result;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::Instant;

/// The progress of one decode, from before its decoder is set up.
pub struct DecodeRun {
    pb: Option<ProgressBar>,
    /// The frames of the stream, when they were counted ahead.
    total_frames: Option<u64>,
    /// What the speed is measured from.
    start_time: Instant,
}

impl DecodeRun {
    /// A run with a progress bar in `multi`, or none.
    pub fn new(multi: Option<&MultiProgress>, total_frames: Option<u64>) -> Result<Self> {
        Ok(Self {
            pb: multi
                .map(|multi| create_progress_bar(multi, total_frames))
                .transpose()?,
            total_frames,
            start_time: Instant::now(),
        })
    }

    /// Measure the speed from now on, not from when the bar was created.
    pub fn start(self) -> Self {
        Self {
            start_time: Instant::now(),
            ..self
        }
    }

    pub fn start_time(&self) -> Instant {
        self.start_time
    }

    pub fn bar(&self) -> &Option<ProgressBar> {
        &self.pb
    }

    /// The bar for another thread to advance.
    pub fn progress(&self) -> Option<ProgressBar> {
        self.pb.clone()
    }

    fn end_bar(&self, message: &'static str) {
        if let Some(pb) = &self.pb {
            pb.finish_with_message(message);
        }
    }

    /// Hand what the decoder thread sends to `handle` until it is done, or
    /// until one of them fails. After an error do not join the thread: once
    /// the caller drops the channel, not every decoder stops before the end
    /// of its input.
    pub fn receive<M>(
        &self,
        rx: &Receiver<Result<M>>,
        mut handle: impl FnMut(M) -> Result<()>,
    ) -> Result<()> {
        while let Ok(message) = rx.recv() {
            handle(message.inspect_err(|_| self.end_bar("decode failed"))?)?;
        }
        Ok(())
    }

    /// Wait for the decoder thread, once its channel is closed: it may have
    /// failed without a message. `panicked` is the error if it panicked.
    pub fn join(&self, thread: JoinHandle<Result<()>>, panicked: &'static str) -> Result<()> {
        match thread.join() {
            Ok(result) => result.inspect_err(|_| self.end_bar("decode failed")),
            Err(_) => {
                self.end_bar("decode thread panicked");
                Err(anyhow::anyhow!(panicked))
            }
        }
    }

    /// Decode on this thread, output included.
    pub fn inline(&self, decode: impl FnOnce() -> Result<()>) -> Result<()> {
        decode().inspect_err(|_| self.end_bar("decode failed"))
    }

    /// End the bar of a decode that worked with its speed and duration.
    pub fn finish(&self, decoded_samples: u64, final_sample_rate: u32) {
        let Some(pb) = &self.pb else {
            return;
        };
        let elapsed = self.start_time.elapsed();
        let audio_duration_secs = decoded_samples as f64 / final_sample_rate as f64;
        let realtime_multiplier = audio_duration_secs / elapsed.as_secs_f64();
        let final_time_str = crate::timestamp::time_str(audio_duration_secs);

        if self.total_frames.is_some() {
            pb.set_style(
                ProgressStyle::with_template(
                    "{bar:40.cyan/blue} {pos}/{len} frames ({percent}%)\n{msg} | elapsed: {elapsed_precise}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar()),
            );
        } else {
            pb.set_style(
                ProgressStyle::with_template(
                    "{spinner:.green} {pos} frames\n{msg} | elapsed: {elapsed_precise}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
            );
        }

        pb.finish_with_message(format!(
            "speed: {realtime_multiplier:.1}x | timestamp: {final_time_str}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::sync::mpsc::sync_channel;

    /// The result of a run, and whether and how its bar ended.
    fn outcome(run: DecodeRun, result: Result<()>) -> (String, Option<String>) {
        let bar = run.progress().unwrap();
        (
            result.map_or_else(|e| e.to_string(), |()| "ok".into()),
            bar.is_finished().then(|| bar.message()),
        )
    }

    fn run() -> DecodeRun {
        DecodeRun::new(Some(&MultiProgress::new()), None).unwrap()
    }

    fn ended(error: &str, bar: &str) -> (String, Option<String>) {
        (error.into(), Some(bar.into()))
    }

    fn receive(message: Result<u32>, handled: Result<()>) -> (String, Option<String>) {
        let (tx, rx) = sync_channel(2);
        tx.send(Ok(0)).unwrap();
        tx.send(message).unwrap();
        drop(tx);
        let mut handled = [Ok(()), handled].into_iter();
        let run = run();
        let result = run.receive(&rx, |_| handled.next().unwrap());
        assert!(result.is_err() || handled.next().is_none(), "both handled");
        outcome(run, result)
    }

    /// The bar says that the decoder failed; an output that could not be
    /// written is only reported by the error.
    #[test]
    fn a_decoder_error_ends_the_bar_and_a_handler_error_does_not() {
        assert_eq!(receive(Ok(1), Ok(())), ("ok".into(), None));
        assert_eq!(
            receive(Err(anyhow!("bad stream")), Ok(())),
            ended("bad stream", "decode failed")
        );
        assert_eq!(
            receive(Ok(1), Err(anyhow!("disk full"))),
            ("disk full".into(), None)
        );
    }

    #[test]
    fn the_end_of_the_decoder_thread_is_reported() {
        let join = |body: fn() -> Result<()>| {
            let run = run();
            let result = run.join(std::thread::spawn(body), "the thread panicked");
            outcome(run, result)
        };
        assert_eq!(join(|| Ok(())), ("ok".into(), None));
        assert_eq!(
            join(|| Err(anyhow!("read error"))),
            ended("read error", "decode failed")
        );
        assert_eq!(
            join(|| panic!("expected by the test")),
            ended("the thread panicked", "decode thread panicked")
        );
    }

    #[test]
    fn any_error_ends_the_bar_of_an_inline_decode() {
        let inline = |result| {
            let run = run();
            let result = run.inline(|| result);
            outcome(run, result)
        };
        assert_eq!(inline(Ok(())), ("ok".into(), None));
        assert_eq!(
            inline(Err(anyhow!("disk full"))),
            ended("disk full", "decode failed")
        );
    }

    #[test]
    fn a_decode_that_worked_ends_the_bar_with_its_figures() {
        let run = run().start();
        run.finish(96_000, 48_000);
        let (_, bar) = outcome(run, Ok(()));
        let bar = bar.expect("the bar ended");
        assert!(bar.starts_with("speed: "), "{bar}");
        assert!(bar.ends_with(&crate::timestamp::time_str(2.0)), "{bar}");
    }
}
