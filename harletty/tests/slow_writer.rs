// SPDX-License-Identifier: Apache-2.0
//! Regression: `decode` waits for a writer slower than its decoder.
//!
//! The decoder thread used to hand its frames to the writer through a channel
//! without a bound, so on a busy disk the rest of the stream piled up in
//! memory as decoded audio: gigabytes for a film.
//!
//! The output here is a named pipe nobody reads, a disk that has stopped, and
//! the input a pipe that counts what is read of it: the decoder must leave most
//! of the stream unread. From there the output either resumes, and must be
//! the one a file gets, or fails, which must end the process: neither
//! thread may be left waiting for the other.
//!
//! The AC-3 fixture is 11 frames (stereo, 48 kHz, 384 bytes each) of a
//! synthetic 440 Hz tone, made with libavcodec's encoder:
//!
//!   ffmpeg -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=0.32" \
//!       -ac 2 -c:a ac3 -b:a 96k -bitexact -f ac3 ac3_tone_11f.ac3

// Linux opens a named pipe for reading and writing without waiting for its
// other end; elsewhere that is not defined.
#![cfg(target_os = "linux")]

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Several times what the queue to the writer, the decoder's own buffers and
/// the pipes hold together, for every codec here.
const STREAM_BYTES: usize = 3 << 19;
/// How long the input must stay unread to count as left there.
const QUIET: Duration = Duration::from_secs(1);
/// Far beyond what any step takes; only a hang reaches it.
const LIMIT: Duration = Duration::from_secs(120);

/// `frames` repeated to at least [`STREAM_BYTES`].
fn stream(frames: &[u8]) -> Vec<u8> {
    frames.repeat(STREAM_BYTES.div_ceil(frames.len()))
}

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

fn decode_command(codec: &str, threads: usize, output: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_harletty"));
    command
        .args(["--loglevel", "error", "--codec", codec, "decode", "-"])
        .args(["--presentation", "0", "--format", "pcm"])
        .args(["--threads", &threads.to_string()])
        .arg("--output-path")
        .arg(output)
        .stdin(Stdio::piped())
        // A file: a pipe left unread until the end could stop the decode too.
        .stderr(File::create(errors_path(output)).unwrap());
    command
}

fn errors_path(output: &Path) -> PathBuf {
    output.with_extension("errors")
}

/// A decode whose output has stopped.
struct Stalled {
    child: Child,
    feeder: JoinHandle<()>,
    /// Both ends of the output: while it is open the decoder's writes wait.
    output: File,
    path: PathBuf,
}

/// Decodes `stream` into a pipe nobody reads, and returns once the decoder
/// has stopped reading it, short of its end.
fn stall(name: &str, codec: &str, threads: usize, stream: &[u8]) -> Stalled {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("slow_writer");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}-{threads}.pcm"));
    let _ = std::fs::remove_file(&path);
    let made = Command::new("mkfifo").arg(&path).status().unwrap();
    assert!(made.success(), "mkfifo failed: {made}");
    let output = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();

    let mut child = decode_command(codec, threads, &path).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let fed = Arc::new(AtomicUsize::new(0));
    let feeder = thread::spawn({
        let (fed, stream) = (fed.clone(), stream.to_vec());
        move || {
            for piece in stream.chunks(4096) {
                // The decoder is gone: what the failing output is for.
                if stdin.write_all(piece).is_err() {
                    return;
                }
                fed.fetch_add(piece.len(), Ordering::Relaxed);
            }
        }
    });

    let start = Instant::now();
    let (mut last, mut since) = (0, Instant::now());
    while last == 0 || since.elapsed() < QUIET {
        thread::sleep(Duration::from_millis(20));
        let now = fed.load(Ordering::Relaxed);
        if now != last {
            (last, since) = (now, Instant::now());
        }
        if last == stream.len() || start.elapsed() > LIMIT {
            let _ = child.kill();
            panic!(
                "{name}, {threads} threads: {last} of {} bytes read with the output stopped",
                stream.len()
            );
        }
    }
    assert!(
        child.try_wait().unwrap().is_none(),
        "{name}: the decode ended"
    );
    Stalled {
        child,
        feeder,
        output,
        path,
    }
}

/// The exit status and error output of `child`, which decodes to `output` and
/// must end on its own.
fn finish(name: &str, mut child: Child, output: &Path) -> (ExitStatus, String) {
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > LIMIT {
            let _ = child.kill();
            panic!("{name}: the decode hangs");
        }
        thread::sleep(Duration::from_millis(20));
    };
    let path = errors_path(output);
    let errors = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    (status, errors)
}

fn check(name: &str, codec: &str, threads: usize, frames: &[u8]) {
    let stream = stream(frames);

    // The output resumes.
    let stalled = stall(name, codec, threads, &stream);
    let mut resumed = File::open(&stalled.path).unwrap();
    // The decoder's is now the only writing end, so its exit ends the read.
    drop(stalled.output);
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        resumed.read_to_end(&mut bytes).map(|_| bytes)
    });
    let (status, errors) = finish(name, stalled.child, &stalled.path);
    assert!(status.success(), "{name}: {status}: {errors}");
    stalled.feeder.join().unwrap();
    let through_pipe = reader.join().unwrap().unwrap();

    let file = stalled.path.with_extension("file.pcm");
    let mut child = decode_command(codec, threads, &file).spawn().unwrap();
    child.stdin.take().unwrap().write_all(&stream).unwrap();
    let (status, errors) = finish(name, child, &file);
    assert!(status.success(), "{name}: {status}: {errors}");
    let expected = std::fs::read(&file).unwrap();
    assert!(!expected.is_empty(), "{name}: nothing decoded");
    assert!(
        through_pipe == expected,
        "{name}, {threads} threads: the output differs after a stop"
    );
    std::fs::remove_file(&file).unwrap();

    // The output fails, with the queue full and the decoder waiting on it.
    let stalled = stall(name, codec, threads, &stream);
    drop(stalled.output);
    let (status, errors) = finish(name, stalled.child, &stalled.path);
    assert!(
        !status.success() && errors.contains("Broken pipe"),
        "{name}, {threads} threads: {status}: {errors}"
    );
    stalled.feeder.join().unwrap();
    std::fs::remove_file(&stalled.path).unwrap();
}

#[test]
fn truehd_waits_for_the_writer() {
    for threads in [1, 2] {
        // Two access units; the decoder reports each seam between copies.
        check("truehd", "truehd", threads, truehd::process::EXAMPLE_DATA);
    }
}

/// The memory `decode` holds once it has written `copies` of a damaged pair of
/// access units, in KiB: read with its input still open, so it is still there.
fn resident_after(copies: usize, threads: usize) -> u64 {
    let clean = truehd::process::EXAMPLE_DATA;
    let mut damaged = clean.to_vec();
    // The continuation access unit, past its length field.
    for byte in &mut damaged[clean.len() / 2 + 12..][..16] {
        *byte ^= 0xFF;
    }
    let mut stream = clean.to_vec();
    stream.extend(damaged.repeat(copies));

    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("slow_writer");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("damaged-{copies}-{threads}.pcm"));
    let _ = std::fs::remove_file(&path);
    let mut command = decode_command("truehd", threads, &path);
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // On a thread of its own: a decoder that stops reading must run into the
    // limit below, not hold this one in a write. It hands the pipe back open.
    let feeder = thread::spawn(move || {
        stdin.write_all(&stream).unwrap();
        stdin
    });

    let start = Instant::now();
    let (mut last, mut since) = (0, Instant::now());
    while !feeder.is_finished() || last == 0 || since.elapsed() < QUIET {
        thread::sleep(Duration::from_millis(20));
        let now = std::fs::metadata(&path).map_or(0, |m| m.len());
        if now != last {
            (last, since) = (now, Instant::now());
        }
        if start.elapsed() > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("damaged, {threads} threads: the decode hangs");
        }
    }
    let stdin = feeder.join().unwrap();
    let status = std::fs::read_to_string(format!("/proc/{}/status", child.id())).unwrap();
    let resident = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.trim().strip_suffix(" kB"))
        .and_then(|value| value.parse().ok())
        .expect("VmRSS in the process status");

    drop(stdin);
    let (status, _) = finish("damaged", child, &path);
    assert!(status.success(), "damaged, {threads} threads: {status}");
    std::fs::remove_file(&path).unwrap();
    resident
}

/// Silence takes no access unit the writer handed back, so a damaged stream
/// returns more of them than the decoder takes: the rest must not be kept.
#[test]
fn truehd_recovery_keeps_no_more_spares_than_the_queue() {
    for threads in [1, 2] {
        let short = resident_after(3_000, threads);
        let long = resident_after(24_000, threads);
        // Kept, the 21 000 access units in between would be over 200 MiB.
        assert!(
            long < short + 64 * 1024,
            "{threads} threads: {short} kB, then {long} kB"
        );
    }
}

#[test]
fn eac3_waits_for_the_writer() {
    for threads in [1, 2] {
        check("eac3", "eac3", threads, &fixture("ac3_tone_11f.ac3"));
    }
}

#[test]
fn dts_waits_for_the_writer() {
    for threads in [1, 2] {
        check("dts", "dts", threads, &fixture("dts_core_tone_10f.dts"));
    }
}
