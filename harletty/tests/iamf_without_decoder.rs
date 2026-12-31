// SPDX-License-Identifier: Apache-2.0
//! `info` on an IAMF stream in a build without the decoder: it reports the
//! sequence header the probe identified the stream by, wherever in the
//! probe's window that header is decided, and not a header the probe passed
//! over; and it reads no further than deciding that header takes.
#![cfg(not(feature = "iamf"))]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// An IA sequence header OBU with `extension` bytes of extension (zeros),
/// then the `iamf` code and the two profiles. Its `obu_size` is the length
/// of what follows it, extension fields included when there are any.
fn sequence_header(extension: usize, primary: u8, additional: u8) -> Vec<u8> {
    let mut body = Vec::new();
    if extension > 0 {
        body.extend(leb128(extension));
        body.resize(body.len() + extension, 0);
    }
    body.extend_from_slice(b"iamf");
    body.extend_from_slice(&[primary, additional]);
    let mut obu = vec![0xF8 | u8::from(extension > 0)];
    obu.extend(leb128(body.len()));
    obu.append(&mut body);
    obu
}

/// The helper writes what it declares: `obu_size` covers exactly the bytes
/// after it, with and without an extension.
#[test]
fn the_test_headers_are_well_formed() {
    assert_eq!(
        sequence_header(0, 1, 0),
        [0xF8, 6, b'i', b'a', b'm', b'f', 1, 0]
    );
    let long = sequence_header(8192, 2, 1);
    assert_eq!(long[..5], [0xF9, 0x88, 0x40, 0x80, 0x40]);
    assert_eq!(long.len(), 3 + 8200);
}

fn leb128(mut value: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            bytes.push(byte);
            return bytes;
        }
        bytes.push(byte | 0x80);
    }
}

fn scratch(name: &str, bytes: &[u8]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("iamf_without_decoder");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// `info` with `args` on `stream`, from a file and from a pipe: each
/// output, which must be the same both ways.
fn info(name: &str, stream: &[u8], args: &[&str]) -> Output {
    let path = scratch(name, stream);
    let from_file = Command::new(env!("CARGO_BIN_EXE_harletty"))
        .args(["--loglevel", "off", "info"])
        .args(args)
        .arg(&path)
        .output()
        .expect("run harletty");
    let mut child = Command::new(env!("CARGO_BIN_EXE_harletty"))
        .args(["--loglevel", "off", "info"])
        .args(args)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run harletty");
    let mut stdin = child.stdin.take().unwrap();
    let bytes = stream.to_vec();
    let feeder = std::thread::spawn(move || {
        // The report may stop reading before the end: a closed pipe is fine.
        let _ = stdin.write_all(&bytes);
    });
    let piped = child.wait_with_output().expect("wait for harletty");
    feeder.join().unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        from_file.stdout, piped.stdout,
        "{name} {args:?}: file vs pipe"
    );
    assert_eq!(
        from_file.status.code(),
        piped.status.code(),
        "{name} {args:?}"
    );
    from_file
}

/// The profiles `info --json` and the text report give for `stream`.
fn profiles(name: &str, stream: &[u8]) -> (String, String) {
    let json = info(name, stream, &["--json"]);
    assert!(json.status.success(), "{name}: {json:?}");
    let report: Value = serde_json::from_slice(&json.stdout).expect("one JSON object");
    assert_eq!(report["codec"], "IAMF", "{name}: {report}");
    let iamf = &report["iamf"];
    let from_json = (
        iamf["profile"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: no profile in {report}")),
        iamf["additional_profile"].as_str().unwrap(),
    );

    // The text report names the build's limit, and the same profiles.
    let text = info(name, stream, &[]);
    assert!(
        !text.status.success(),
        "{name}: the text report fails without a decoder"
    );
    let text = String::from_utf8(text.stdout).unwrap();
    let line = format!(
        "Profile      : {} (additional: {})",
        from_json.0, from_json.1
    );
    assert!(text.contains(&line), "{name}: {text:?} lacks {line:?}");
    (from_json.0.to_owned(), from_json.1.to_owned())
}

/// A header the probe decides only past its first 8 KiB, at the input's
/// first byte: its extension fills those 8 KiB.
#[test]
fn a_header_decided_past_the_first_read_is_reported() {
    let stream = sequence_header(8192, 2, 1);
    assert!(stream.len() > 8192);
    assert_eq!(
        profiles("long_extension.iamf", &stream),
        ("base-enhanced".to_owned(), "base".to_owned())
    );
}

/// The probe reads on past a first read with no start in it: a header that
/// starts past those 8 KiB is the stream's, and the one reported.
#[test]
fn a_header_past_the_first_read_is_reported() {
    let mut stream = vec![0; 9000];
    stream.extend(sequence_header(0, 3, 2));
    assert_eq!(
        profiles("late_header.iamf", &stream),
        ("base-advanced".to_owned(), "base-enhanced".to_owned())
    );
}

/// A sequence header whose primary profile the decoder does not know is a
/// sequence it discards: the probe passes over it, to the next one, and so
/// does the report.
#[test]
fn a_header_the_probe_passed_over_is_not_reported() {
    let mut stream = sequence_header(0, 6, 6);
    stream.extend(sequence_header(0, 1, 0));
    assert_eq!(
        profiles("unknown_then_base.iamf", &stream),
        ("base".to_owned(), "simple".to_owned())
    );
}

/// The JSON report on `stream`, from a writer that sends it and then keeps the
/// pipe open (a live capture, a stalled transfer): it must come all the same.
fn info_of_an_open_pipe(stream: &[u8], codec: &str) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_harletty"))
        .args(["--loglevel", "off", "--codec", codec])
        .args(["info", "--json", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("run harletty");
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(stream).unwrap();
    stdin.flush().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).unwrap();
        out
    });
    // The pipe stays open until the report is in, or the deadline passes.
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("info --codec {codec} still reading a pipe whose header it was sent");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(stdin);
    assert!(status.success(), "{status:?}");
    serde_json::from_slice(&reader.join().unwrap()).expect("one JSON object")
}

/// The header at the first byte is decided in the probe's first read, so the
/// report waits for no more, as the probe waited for no more.
#[test]
fn a_pipe_kept_open_is_answered_once_the_header_is_decided() {
    let mut stream = sequence_header(0, 1, 0);
    stream.resize(8192, 0);
    let report = info_of_an_open_pipe(&stream, "auto");
    assert_eq!(report["iamf"]["profile"], "base", "{report}");
}

/// Another codec's candidate ahead of the header sets how far the probe reads:
/// here to the end of what the writer sent, where the DTS frame has no sync
/// word after it. The report reads no further either.
#[test]
fn a_candidate_ahead_of_the_header_does_not_make_the_report_read_on() {
    let mut core = *include_bytes!("fixtures/dts_core_tone_10f.dts")
        .first_chunk::<16>()
        .unwrap();
    // The frame size, 14 bits less one, made 8192.
    let mut fields = u32::from_be_bytes(core[4..8].try_into().unwrap());
    fields = fields & !(0x3FFF << 4) | 8191 << 4;
    core[4..8].copy_from_slice(&fields.to_be_bytes());
    let header = sequence_header(0, 1, 0);
    let mut stream = vec![0; 5000 + 8192 + 4];
    stream[5000..][..core.len()].copy_from_slice(&core);
    stream[12_500..][..header.len()].copy_from_slice(&header);
    for codec in ["auto", "iamf"] {
        let report = info_of_an_open_pipe(&stream, codec);
        assert_eq!(report["iamf"]["profile"], "base", "{codec}: {report}");
    }
}
