// SPDX-License-Identifier: Apache-2.0
//! What the codec probe read is read again by every consumer, however much
//! of the input that was.
//!
//! The probe reads 8 KiB, then reads on, up to 24 KiB, while nothing in
//! what it holds has validated. A stream whose first start
//! straddles the first read can therefore be read whole by the probe. Each
//! consumer must still see the input from its first byte, through its normal
//! path: a file is opened again, a pipe gets the probe's bytes replayed
//! ahead of the rest. Here each codec's stream sits behind zero bytes that
//! put its first start across the first read, and every `decode` and `info`
//! path, from a file and from a pipe, must give what the stream alone gives.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
    Pipe,
}

/// Run harletty on `input` with `args` (the input goes last): its stdout.
fn run(dir: &Path, args: &[&str], input: &[u8], via: Via) -> Vec<u8> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_harletty"));
    command.args(["--loglevel", "off"]).args(args);
    let output = match via {
        Via::File => {
            let path = dir.join("input.bin");
            std::fs::write(&path, input).unwrap();
            command.arg(&path).output().expect("run harletty")
        }
        Via::Pipe => {
            let mut child = command
                .arg("-")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("run harletty");
            let mut stdin = child.stdin.take().expect("stdin");
            let bytes = input.to_vec();
            // The binary may stop reading before the input ends; the write
            // then fails harmlessly.
            let feeder = std::thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            });
            let output = child.wait_with_output().expect("wait for harletty");
            let _ = feeder.join();
            output
        }
    };
    assert!(
        output.status.success(),
        "harletty {args:?} ({via:?}) failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// Every file `decode` writes for `input`, on `threads` threads, by name.
fn decoded(name: &str, input: &[u8], via: Via, threads: &str) -> BTreeMap<String, Vec<u8>> {
    let dir = scratch(name);
    let out = dir.join("out");
    std::fs::remove_dir_all(&out).ok();
    std::fs::create_dir_all(&out).unwrap();
    let base = out.join("audio").to_str().unwrap().to_owned();
    run(
        &dir,
        &[
            "decode",
            "--format",
            "pcm",
            "--threads",
            threads,
            "--output-path",
            &base,
        ],
        input,
        via,
    );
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
/// bytes, from a file and from a pipe, what it gives for `stream` alone.
fn reads_like_the_stream_alone(codec: &str, stream: &[u8], pad: usize, info_args: &[&[&str]]) {
    let padded = behind(pad, stream);
    for threads in ["1", "2"] {
        let alone = decoded(
            &format!("{codec}-alone-{threads}"),
            stream,
            Via::File,
            threads,
        );
        assert!(
            alone.values().any(|bytes| !bytes.is_empty()),
            "{codec}: the stream alone decodes to nothing"
        );
        for via in [Via::File, Via::Pipe] {
            let name = format!("{codec}-padded-{threads}-{via:?}");
            assert!(
                decoded(&name, &padded, via, threads) == alone,
                "{codec}: decode on {threads} thread(s) from a {via:?} differs from the stream alone"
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
        for via in [Via::File, Via::Pipe] {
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
