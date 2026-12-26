// SPDX-License-Identifier: Apache-2.0
//! E-AC-3 decoded on several threads: the files and the decoder's log are
//! those of one thread, whatever the runs' length and warm-up, and whatever
//! the stream turns into on the way.

use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

/// Decodes `input` with runs of `frames` frames after `warmup` ones: what is
/// written, and what the decoder logs.
fn decode(
    input: &Path,
    dir: &Path,
    threads: usize,
    (frames, warmup): (usize, usize),
) -> (Vec<(PathBuf, Vec<u8>)>, Vec<String>) {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_harletty"))
        .env_remove("RUST_LOG")
        .env("HARLETTY_EAC3_RUN_FRAMES", frames.to_string())
        .env("HARLETTY_EAC3_WARMUP_FRAMES", warmup.to_string())
        .args(["--loglevel", "debug", "decode"])
        .arg(input)
        .args(["--threads", &threads.to_string()])
        .arg("--output-path")
        .arg(dir.join("out"))
        .arg("--metadata-payloads")
        .arg(dir.join("payloads"))
        .output()
        .expect("failed to run the harletty binary");
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    files.sort();
    // The writer logs from a thread of its own, at its own pace. A line is
    // `[time level target] text`.
    let decoder = ["cli::decode::eac3_thread]", "starmine_ad::"];
    let lines = log
        .lines()
        .filter(|line| decoder.iter().any(|target| line.contains(target)))
        .map(|line| line.split_once(' ').unwrap().1.to_owned())
        .collect();
    (files, lines)
}

#[test]
fn threads_change_neither_files_nor_log() {
    let objects = fixture("joc_atmos_1s.eac3");
    let mut damaged = objects.clone();
    for at in (5_000..damaged.len()).step_by(1_511) {
        damaged[at] ^= 0x5a;
    }
    // A header no decoder reads: that of a revision to come.
    let unread = [0x0b, 0x77, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    // Ends on an AC-3 frame, which is held back until the input is over.
    let tone = fixture("ac3_tone_11f.ac3");
    let stream = [&objects[..], &unread, &damaged, &unread, &tone, &unread].concat();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("eac3_threads");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("in.eac3");
    std::fs::write(&input, stream).unwrap();

    let (files, log) = decode(&input, &dir.join("out"), 1, (64, 6));
    assert_eq!(files.len(), 4, "audio, header, metadata, payloads");
    for text in [
        "decode error",
        "decode complete",
        "oamd version",
        "skipping",
    ] {
        assert!(log.iter().any(|line| line.contains(text)), "no {text}");
    }
    for (threads, runs) in [(2, (64, 6)), (4, (5, 2)), (3, (4, 0)), (4, (1, 1))] {
        let (got, lines) = decode(&input, &dir.join("out"), threads, runs);
        assert!(got == files, "files, {threads} threads, runs of {runs:?}");
        assert!(lines == log, "log, {threads} threads, runs of {runs:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
