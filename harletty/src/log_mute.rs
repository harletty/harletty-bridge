//! A logger that one thread can silence, or hold back, for a while.
//!
//! The parallel decoders have a worker decode the stretch of stream before
//! each run of frames it is handed, so that it reaches the run in the state a
//! decoder that never stopped would be in. What that logs was already logged
//! by the worker that decoded the stretch for real, so the thread mutes
//! itself for its duration.
//!
//! What an E-AC-3 worker logs over its run is the stream's to log, but in
//! stream order, and only if the run turns out to be good: the thread
//! captures it, for whoever puts the runs back in order to replay.

use std::cell::{Cell, RefCell};

thread_local! {
    static MUTED: Cell<bool> = const { Cell::new(false) };
    static CAPTURED: RefCell<Option<Vec<Line>>> = const { RefCell::new(None) };
}

fn muted() -> bool {
    MUTED.with(Cell::get)
}

/// A log record held back.
pub struct Line {
    level: log::Level,
    target: String,
    module: Option<&'static str>,
    file: Option<&'static str>,
    line: Option<u32>,
    text: String,
}

impl Line {
    pub fn replay(&self) {
        log::logger().log(
            &log::Record::builder()
                .level(self.level)
                .target(&self.target)
                .module_path_static(self.module)
                .file_static(self.file)
                .line(self.line)
                .args(format_args!("{}", self.text))
                .build(),
        );
    }
}

/// Runs `f`, holding back what this thread logs meanwhile.
pub fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<Line>) {
    CAPTURED.set(Some(Vec::new()));
    let result = f();
    (result, CAPTURED.take().unwrap_or_default())
}

/// Wraps the logger the CLI installs; records from a muted thread go nowhere.
pub struct Mutable<L>(pub L);

impl<L: log::Log> log::Log for Mutable<L> {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        !muted() && self.0.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        if muted() {
            return;
        }
        let held = CAPTURED.with_borrow_mut(|captured| {
            let Some(lines) = captured else {
                return false;
            };
            lines.push(Line {
                level: record.level(),
                target: record.target().to_owned(),
                module: record.module_path_static(),
                file: record.file_static(),
                line: record.line(),
                text: record.args().to_string(),
            });
            true
        });
        if !held {
            self.0.log(record);
        }
    }

    fn flush(&self) {
        self.0.flush();
    }
}

/// Silences the current thread's log records until it is dropped.
pub struct Mute(());

impl Mute {
    pub fn new() -> Self {
        MUTED.with(|m| m.set(true));
        Mute(())
    }
}

impl Drop for Mute {
    fn drop(&mut self) {
        MUTED.with(|m| m.set(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Log;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Kept(Mutex<Vec<String>>);

    impl Log for Kept {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            self.0.lock().unwrap().push(record.args().to_string());
        }

        fn flush(&self) {}
    }

    #[test]
    fn a_thread_silences_or_holds_back_its_own_lines() {
        let logger = Mutable(Kept::default());
        let log = |text: &str| {
            let mut record = log::Record::builder();
            logger.log(&record.args(format_args!("{text}")).build());
        };
        log("before");
        let ((), held) = capture(|| {
            log("held");
            std::thread::scope(|scope| scope.spawn(|| log("elsewhere")).join().unwrap());
            let _mute = Mute::new();
            log("muted");
        });
        log("after");
        let held: Vec<_> = held.into_iter().map(|line| line.text).collect();
        assert_eq!(held, ["held"]);
        assert_eq!(
            *logger.0.0.lock().unwrap(),
            ["before", "elsewhere", "after"]
        );
    }
}
