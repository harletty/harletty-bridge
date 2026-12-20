// SPDX-License-Identifier: Apache-2.0
//! What the codec probe read is read again by every consumer, however much
//! of the input that was.
//!
//! The probe reads 8 KiB, then reads on, up to 24,580 bytes, while nothing
//! in what it holds has validated. A stream whose first start
//! straddles the first read can therefore be read whole by the probe. Each
//! consumer must still see the input from its first byte, on the handle the
//! probe read: a file is rewound, a pipe gets the probe's bytes replayed
//! ahead of the rest. Here each codec's stream sits behind zero bytes that
//! put its first start across the first read, and every `decode` and `info`
//! path, from a file, a pipe and a named pipe, must give what the stream
//! alone gives. A named pipe with one writer can be opened only once: a
//! consumer that opens the input again waits for a writer that is gone, so
//! every run has a deadline.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The probe's first read (`codec_probe::PROBE_BUFFER_SIZE`).
const FIRST_READ: usize = 8 * 1024;

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("probe_window")
        .join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `pad` zero bytes, then `stream`.
fn behind(pad: usize, stream: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; pad];
    bytes.extend_from_slice(stream);
    bytes
}

/// How an input reaches the binary.
#[derive(Clone, Copy, Debug)]
enum Via {
    File,
    /// Standard input.
    Pipe,
    /// A path to a FIFO, written once by one writer.
    #[cfg(unix)]
    NamedPipe,
}

/// Every way an input reaches the binary here.
fn vias() -> Vec<Via> {
    vec![
        Via::File,
        Via::Pipe,
        #[cfg(unix)]
        Via::NamedPipe,
    ]
}

/// Far beyond what these short inputs take, even in a debug build.
const DEADLINE: Duration = Duration::from_secs(60);

/// Run harletty on `input` with `args` (the input goes last): its stdout.
fn run(dir: &Path, args: &[&str], input: &[u8], via: Via) -> Vec<u8> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_harletty"));
    command
        .args(["--loglevel", "off"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The binary may stop reading before the input ends: a feeder's write
    // then fails harmlessly. Feeders are not joined: one that waits on a
    // binary that never opens the input must not hang the test.
    match via {
        Via::File => {
            let path = dir.join("input.bin");
            std::fs::write(&path, input).unwrap();
            command.arg(&path);
        }
        Via::Pipe => {
            command.arg("-").stdin(Stdio::piped());
        }
        #[cfg(unix)]
        Via::NamedPipe => {
            let path = dir.join("input.fifo");
            std::fs::remove_file(&path).ok();
            let made = Command::new("mkfifo").arg(&path).status().expect("mkfifo");
            assert!(made.success(), "mkfifo {}", path.display());
            command.arg(&path);
            let bytes = input.to_vec();
            // Opening the FIFO to write waits for the binary to open it to
            // read; closing it after the input is the end of the input.
            std::thread::spawn(move || {
                if let Ok(mut fifo) = std::fs::OpenOptions::new().write(true).open(&path) {
                    let _ = fifo.write_all(&bytes);
                }
            });
        }
    }
    let mut child = command.spawn().expect("run harletty");
    if let Some(mut stdin) = child.stdin.take() {
        let bytes = input.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let mut stdout = child.stdout.take().expect("stdout");
    let stdout = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let mut stderr = child.stderr.take().expect("stderr");
    let stderr = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for harletty") {
            break status;
        }
        if started.elapsed() > DEADLINE {
            child.kill().ok();
            child.wait().ok();
            panic!(
                "harletty {args:?} ({via:?}) still running after {DEADLINE:?}: waiting on input"
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    #[cfg(unix)]
    if let Via::NamedPipe = via {
        std::fs::remove_file(dir.join("input.fifo")).ok();
    }
    let stdout = stdout.join().unwrap().expect("harletty's stdout");
    let stderr = stderr.join().unwrap();
    assert!(
        status.success(),
        "harletty {args:?} ({via:?}) failed: {stderr}"
    );
    stdout
}

/// Every file `decode` writes for `input`, on `threads` threads, by name.
/// With `progress`, a TrueHD file decode counts the frames first, a second
/// pass over the input that only a regular file can take.
fn decoded(
    name: &str,
    input: &[u8],
    via: Via,
    threads: &str,
    progress: bool,
) -> BTreeMap<String, Vec<u8>> {
    let dir = scratch(name);
    let out = dir.join("out");
    std::fs::remove_dir_all(&out).ok();
    std::fs::create_dir_all(&out).unwrap();
    let base = out.join("audio").to_str().unwrap().to_owned();
    let mut args = Vec::new();
    if progress {
        args.push("--progress");
    }
    args.extend_from_slice(&[
        "decode",
        "--format",
        "pcm",
        "--threads",
        threads,
        "--output-path",
        &base,
    ]);
    run(&dir, &args, input, via);
    std::fs::read_dir(&out)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(&path).unwrap())
        })
        .collect()
}

/// What `info` prints for `input` with `args`.
fn info(name: &str, args: &[&str], input: &[u8], via: Via) -> String {
    let mut all = vec!["info"];
    all.extend_from_slice(args);
    String::from_utf8(run(&scratch(name), &all, input, via)).expect("utf-8 stdout")
}

/// Every `decode` and `info` path gives for `stream` behind `pad` zero
/// bytes, by every way in, what it gives for `stream` alone.
fn reads_like_the_stream_alone(codec: &str, stream: &[u8], pad: usize, info_args: &[&[&str]]) {
    let padded = behind(pad, stream);
    for (threads, progress) in [("1", false), ("2", false), ("1", true)] {
        let alone = decoded(
            &format!("{codec}-alone-{threads}-{progress}"),
            stream,
            Via::File,
            threads,
            progress,
        );
        assert!(
            alone.values().any(|bytes| !bytes.is_empty()),
            "{codec}: the stream alone decodes to nothing"
        );
        for via in vias() {
            let name = format!("{codec}-padded-{threads}-{progress}-{via:?}");
            assert!(
                decoded(&name, &padded, via, threads, progress) == alone,
                "{codec}: decode on {threads} thread(s) (progress: {progress}) from a {via:?} \
                 differs from the stream alone"
            );
        }
    }
    for args in info_args {
        let alone = info(&format!("{codec}-info-alone"), args, stream, Via::File);
        // The reference must have read the stream: a consumer that lost the
        // probe's bytes reports nothing for the stream alone too.
        if args.contains(&"--json") {
            let report: serde_json::Value = serde_json::from_str(&alone).expect("JSON report");
            assert!(
                report["frames_seen"]
                    .as_u64()
                    .is_some_and(|frames| frames > 0),
                "{codec}: the stream alone reports no frame: {alone}"
            );
        } else {
            assert!(
                !alone.trim().is_empty() && !alone.contains("No DTS frame found"),
                "{codec}: info {args:?} of the stream alone reports nothing: {alone}"
            );
        }
        for via in vias() {
            let name = format!("{codec}-info-padded-{via:?}");
            assert_eq!(
                info(&name, args, &padded, via),
                alone,
                "{codec}: info {args:?} from a {via:?}"
            );
        }
    }
}

/// A TrueHD access unit is located 4 bytes before its major sync, and is
/// decided only with its whole major sync info: one that starts just before
/// the first read ends makes the probe read on, here to the end of a short
/// stream.
#[test]
fn a_truehd_start_across_the_first_read() {
    let stream = fixture("wide_residual.thd");
    reads_like_the_stream_alone(
        "truehd",
        &stream,
        FIRST_READ - 22,
        &[
            &["--json"],
            &["--stats"],
            &["--params"],
            &["--matrices"],
            &["--filters"],
        ],
    );
}

/// A DTS core frame is decided with the next frame's sync word: one that
/// starts within a frame of the first read's end makes the probe read on.
#[test]
fn a_dts_start_across_the_first_read() {
    let stream = fixture("dts_core_tone_10f.dts");
    reads_like_the_stream_alone("dts", &stream, FIRST_READ - 192, &[&["--json"], &[]]);
}

/// An E-AC-3 frame is decided with its whole frame (its CRC): one that
/// starts within a frame of the first read's end makes the probe read on,
/// here to the end of the fixture's first two frames (3072 bytes each).
#[test]
fn an_eac3_start_across_the_first_read() {
    let stream = fixture("joc_atmos_1s.eac3");
    let head = &stream[..2 * 3072];
    assert_eq!(&head[3072..3074], &[0x0B, 0x77], "a frame starts at 3072");
    reads_like_the_stream_alone("eac3", head, FIRST_READ - 2192, &[&["--json"]]);
}
