// SPDX-License-Identifier: Apache-2.0
//! `info --json` and `taxonomy` through the built binary: the committed
//! E-AC-3 fixture always, DTS and TrueHD corpus files when the variables
//! name them (each such test self-skips, loudly, otherwise).

use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn harletty(args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_harletty"))
        .args(["--loglevel", "off"])
        .args(args)
        .output()
        .expect("run harletty");
    assert!(
        output.status.success(),
        "harletty {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert_eq!(stdout.lines().count(), 1, "one line on stdout: {stdout:?}");
    serde_json::from_str(&stdout).expect("one JSON object on stdout")
}

fn corpus(variable: &str) -> Option<String> {
    let path = std::env::var(variable).ok()?;
    if !std::path::Path::new(&path).is_file() {
        eprintln!("skipping: {variable}={path} is not a file");
        return None;
    }
    Some(path)
}

#[test]
fn taxonomy_reports_its_versions() {
    let versions = harletty(&["taxonomy"]);
    assert_eq!(versions["schema"], 1);
    assert_eq!(versions["taxonomy"], 4);
    assert_eq!(versions["harletty"], env!("CARGO_PKG_VERSION"));
    // The build line leads with the crate version, as `--version` does.
    let build = versions["build"].as_str().expect("a build line");
    assert!(
        build.starts_with(&format!("{} (", env!("CARGO_PKG_VERSION"))),
        "{build}"
    );
}

#[test]
fn the_joc_fixture_reports_its_presentation_and_stops_at_the_bound() {
    let path = fixture("joc_atmos_1s.eac3");
    let report = harletty(&["info", "--json", path.to_str().unwrap()]);
    assert_eq!(report["schema"], 1);
    assert_eq!(report["taxonomy"], 4);
    assert_eq!(report["codec"], "EAC3");
    assert_eq!(report["channels"], 6);
    assert_eq!(report["sample_rate"], 48_000);
    assert_eq!(report["spatial"]["label"], "EAC3-JOC");
    assert_eq!(report["spatial"]["kind"], "joc");
    assert_eq!(report["spatial"]["experimental"], false);
    assert_eq!(report["eac3"]["joc"], true);
    assert_eq!(report["eac3"]["oamd"], true);
    assert_eq!(report["eac3"]["spx"], false);
    assert!(report.get("error").is_none());
    let seconds = report["seconds_seen"].as_f64().unwrap();
    assert_eq!(report["frames_seen"], 47);
    assert!(
        (1.4..=1.6).contains(&seconds),
        "47 frames of 1536 samples: {seconds}"
    );

    let bounded = harletty(&[
        "info",
        "--json",
        "--max-seconds",
        "0.25",
        path.to_str().unwrap(),
    ]);
    let seconds = bounded["seconds_seen"].as_f64().unwrap();
    assert!(
        (0.25..0.5).contains(&seconds),
        "stops at the bound: {seconds}"
    );
    assert!(bounded["frames_seen"].as_u64().unwrap() < report["frames_seen"].as_u64().unwrap());
    assert_eq!(bounded["spatial"]["label"], "EAC3-JOC");
}

#[test]
fn the_text_report_is_unchanged_by_the_bound() {
    let path = fixture("joc_atmos_1s.eac3");
    let output = Command::new(env!("CARGO_BIN_EXE_harletty"))
        .args(["--loglevel", "off", "info", "--max-seconds", "0.25"])
        .arg(&path)
        .output()
        .expect("run harletty");
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("JOC          : yes"), "{text}");
    assert!(!text.trim_start().starts_with('{'));
}

#[test]
fn a_three_component_dtsx_corpus_reports_three_objects() {
    let Some(path) = corpus("HARLETTY_ALT_LCR_CORPUS") else {
        eprintln!("skipping: HARLETTY_ALT_LCR_CORPUS is not set");
        return;
    };
    let report = harletty(&["info", "--json", "--max-seconds", "4", &path]);
    assert_eq!(report["codec"], "DTS-HD MA");
    assert_eq!(report["channels"], 8);
    assert_eq!(report["sample_rate"], 48_000);
    assert_eq!(report["spatial"]["label"], "DTS:X-7.1.4+3");
    assert_eq!(report["spatial"]["kind"], "dtsx");
    assert_eq!(report["spatial"]["objects"], 3);
    assert_eq!(report["spatial"]["fixed"], 4);
    assert_eq!(report["spatial"]["experimental"], true);
    assert_eq!(report["spatial"]["presentation"], "ObjectsD0");
    assert!(report.get("auro").is_none());
}

#[test]
fn a_standard_dtsx_corpus_reports_the_height_quartet() {
    let Some(path) = corpus("HARLETTY_DTSX_STANDARD_CORPUS") else {
        eprintln!("skipping: HARLETTY_DTSX_STANDARD_CORPUS is not set");
        return;
    };
    let report = harletty(&["info", "--json", "--max-seconds", "4", &path]);
    assert_eq!(report["codec"], "DTS-HD MA");
    assert_eq!(report["spatial"]["label"], "DTS:X-7.1.4");
    assert_eq!(report["spatial"]["objects"], 0);
    assert_eq!(report["spatial"]["fixed"], 4);
    assert_eq!(report["spatial"]["experimental"], false);
}

#[test]
fn a_truehd_corpus_reports_its_presentations_within_the_bound() {
    let Some(path) = corpus("HARLETTY_TRUEHD_CORPUS") else {
        eprintln!("skipping: HARLETTY_TRUEHD_CORPUS is not set");
        return;
    };
    let report = harletty(&["info", "--json", "--max-seconds", "2", &path]);
    assert_eq!(report["codec"], "TrueHD");
    assert_eq!(report["sample_rate"], 48_000);
    assert!(report["channels"].as_u64().is_some_and(|c| c >= 2));
    assert!(report["truehd"]["max_presentation"].as_u64().is_some());
    assert!(
        report["truehd"]["substreams"]
            .as_u64()
            .is_some_and(|s| s >= 1)
    );
    let atmos = report["truehd"]["atmos"].as_bool().unwrap();
    assert_eq!(report["spatial"].is_null(), !atmos);
    if atmos {
        assert_eq!(report["spatial"]["label"], "TrueHD");
        assert_eq!(report["spatial"]["kind"], "atmos");
    }
    let seconds = report["seconds_seen"].as_f64().unwrap();
    assert!(
        (2.0..2.1).contains(&seconds),
        "stops at the bound: {seconds}"
    );
}

/// A settings file in the test's own temporary directory, so the machine's
/// own configuration — which may hold a real key — plays no part.
fn config(name: &str, body: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&path, body).expect("write the settings file");
    path
}

#[test]
fn a_stream_read_without_a_key_reports_an_unchecked_signature() {
    let Some(path) = corpus("HARLETTY_TRUEHD_CORPUS") else {
        eprintln!("skipping: HARLETTY_TRUEHD_CORPUS is not set");
        return;
    };
    let empty = config("no-key.yaml", "# no key here\n");
    let report = harletty(&[
        "--config",
        empty.to_str().unwrap(),
        "info",
        "--json",
        "--max-seconds",
        "2",
        &path,
    ]);
    assert_eq!(report["signature"]["state"], "unchecked");
    assert_eq!(report["signature"]["units"], 0);
    assert_eq!(report["signature"]["checked"], 0);

    // And the same with a key configured but the check turned off.
    let keyed = config(
        "dummy-key.yaml",
        &format!("evolution_key: \"{}\"\n", "00".repeat(32)),
    );
    let skipped = harletty(&[
        "--config",
        keyed.to_str().unwrap(),
        "info",
        "--json",
        "--max-seconds",
        "2",
        "--no-signature",
        &path,
    ]);
    assert_eq!(skipped["signature"]["state"], "unchecked");
}

/// A key that did not sign the stream must not verify it: whatever the
/// corpus carries, every protection word in it is refused. A corpus that
/// carries none says so instead, which is the other half of the contract.
#[test]
fn a_key_that_signed_nothing_verifies_nothing() {
    let Some(path) = corpus("HARLETTY_TRUEHD_CORPUS") else {
        eprintln!("skipping: HARLETTY_TRUEHD_CORPUS is not set");
        return;
    };
    let wrong = config(
        "wrong-key.yaml",
        &format!("evolution_key: \"{}\"\n", "5a".repeat(32)),
    );
    let report = harletty(&[
        "--config",
        wrong.to_str().unwrap(),
        "info",
        "--json",
        "--max-seconds",
        "2",
        &path,
    ]);
    let signature = &report["signature"];
    assert!(signature["units"].as_u64().unwrap() > 0, "{signature}");
    assert_eq!(signature["verified"], 0, "{signature}");
    if signature["checked"].as_u64().unwrap() > 0 {
        assert_eq!(signature["state"], "mismatch", "{signature}");
        assert_eq!(signature["mismatched"], signature["checked"], "{signature}");
    } else if signature["frames"].as_u64().unwrap() > 0 {
        assert_eq!(signature["state"], "unsigned", "{signature}");
    } else {
        assert_eq!(signature["state"], "absent", "{signature}");
    }
}

/// `harletty info --json -` with `input` on stdin, the way a catalogue sends
/// the head of a stream it copied out of a container.
fn harletty_piped(args: &[&str], input: &[u8]) -> Value {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new(env!("CARGO_BIN_EXE_harletty"))
        .args(["--loglevel", "off"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run harletty");
    let mut stdin = child.stdin.take().expect("stdin");
    let bytes = input.to_vec();
    // The decoder may stop reading before the input ends; the write then
    // fails harmlessly.
    let feeder = std::thread::spawn(move || {
        let _ = stdin.write_all(&bytes);
    });
    let output = child.wait_with_output().expect("wait for harletty");
    let _ = feeder.join();
    assert!(
        output.status.success(),
        "harletty {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("one JSON object on stdout")
}

/// A pipe cannot be rewound to its first byte the way a file is, so the
/// bytes the codec probe read have to be read again: the same stream piped in
/// reports what it reports from a file, first frames included.
#[test]
fn a_piped_stream_reads_like_the_same_file() {
    let path = fixture("joc_atmos_1s.eac3");
    let from_file = harletty(&["info", "--json", path.to_str().unwrap()]);
    let piped = harletty_piped(&["info", "--json", "-"], &std::fs::read(&path).unwrap());
    assert_eq!(piped["codec"], "EAC3");
    assert_eq!(piped["frames_seen"], from_file["frames_seen"]);
    assert_eq!(piped["spatial"], from_file["spatial"]);
}

/// A TrueHD head shorter than the codec probe's own read — a catalogue
/// sends a few hundred bytes — is the whole of what arrives, and still has
/// to be read as TrueHD.
#[test]
fn a_short_truehd_head_piped_in_is_still_truehd() {
    let Some(path) = corpus("HARLETTY_TRUEHD_CORPUS") else {
        eprintln!("skipping: HARLETTY_TRUEHD_CORPUS is not set");
        return;
    };
    let bytes = std::fs::read(&path).unwrap();
    let head = &bytes[..bytes.len().min(4096)];
    let report = harletty_piped(&["info", "--json", "--max-seconds", "4", "-"], head);
    assert_eq!(report["codec"], "TrueHD", "{report}");
    assert!(report["frames_seen"].as_u64().unwrap() > 0, "{report}");
}

/// `--bit-depth` reads the word length off the decoded samples, and `decode`
/// prints the object `info` holds. The fixture's 80 samples, all of one
/// unfinished window, use every one of the 24 bits.
#[test]
fn the_bit_depth_is_the_same_from_info_and_from_decode() {
    let path = fixture("wide_residual.thd");
    let path = path.to_str().unwrap();
    let plain = harletty(&["info", "--json", path]);
    assert!(plain["truehd"].get("bit_depth").is_none(), "{plain}");

    let info = harletty(&["info", "--json", "--bit-depth", path]);
    let depth = &info["truehd"]["bit_depth"];
    assert_eq!(
        *depth,
        serde_json::json!({
            "min": 24, "max": 24, "main": 24, "windows": {"24": 1}, "silent": 0
        })
    );
    for threads in ["1", "4"] {
        let decode = harletty(&["decode", "--bit-depth", "--threads", threads, path]);
        assert_eq!(decode, *depth, "{threads} thread(s)");
    }
}

/// Two seconds and more of the fixture, whole and with half of it damaged:
/// `info` and `decode` lose the same units, and the silence `decode` writes in
/// their place is not taken for the track's.
#[test]
fn damaged_audio_is_left_out_of_the_bit_depth() {
    let one = std::fs::read(fixture("wide_residual.thd")).unwrap();
    // 80 samples each, at 44.1 kHz.
    let whole = one.repeat(4 * 552);
    let mut damaged = whole.clone();
    for byte in damaged[one.len() * 552..one.len() * 3 * 552]
        .chunks_mut(one.len())
        .flat_map(|unit| &mut unit[40..60])
    {
        *byte ^= 0x5a;
    }
    let dir = std::env::temp_dir().join(format!("harletty-depth-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes, seconds) in [("whole", whole, 4), ("damaged", damaged, 2)] {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        let path = path.to_str().unwrap();
        let info = harletty(&["info", "--json", "--bit-depth", path]);
        let depth = &info["truehd"]["bit_depth"];
        assert_eq!(depth["windows"]["24"], seconds, "{name}: {depth}");
        assert_eq!(depth["silent"], 0, "{name}: {depth}");
        for threads in ["1", "4"] {
            let args = [
                "decode",
                "--no-audio",
                "--bit-depth",
                "--threads",
                threads,
                path,
            ];
            assert_eq!(harletty(&args), *depth, "{name}, {threads} thread(s)");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The word length is read from TrueHD alone: any other codec is refused
/// rather than decoded without an answer.
#[test]
fn the_bit_depth_of_another_codec_is_refused() {
    let output = Command::new(env!("CARGO_BIN_EXE_harletty"))
        .args(["--loglevel", "off", "decode", "--bit-depth"])
        .arg(fixture("joc_atmos_1s.eac3"))
        .output()
        .expect("run harletty");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("requires a TrueHD stream"), "{stderr}");
}

/// A stream that declares two substreams and a single presentation: the
/// second substream is not read, and neither report trips over it.
#[test]
fn a_substream_no_presentation_takes_does_not_stop_info() {
    let mut unit = truehd::process::EXAMPLE_DATA_FBB.to_vec();
    // `substream_info` is the byte before the channel meaning; its bit 3
    // announces the second presentation. The CRC of the major sync follows.
    assert_eq!(unit[0x15], 0x0D);
    unit[0x15] = 0x05;
    let crc = unit[4..0x1E].iter().fold(0u16, |crc, &byte| {
        let top = (0..8).fold(crc & 0xFF00, |crc, _| {
            (crc << 1) ^ if crc & 0x8000 != 0 { 0x2D } else { 0 }
        });
        top ^ (crc << 8) ^ u16::from(byte)
    });
    unit[0x1E..0x20].copy_from_slice(&crc.to_be_bytes());

    let stream = unit.repeat(3);
    let report = harletty_piped(&["info", "--json", "-"], &stream);
    assert_eq!(report["codec"], "TrueHD", "{report}");
    assert_eq!(report["truehd"]["substreams"], 2, "{report}");
    assert_eq!(report["truehd"]["max_presentation"], 0, "{report}");

    let path = std::env::temp_dir().join(format!("harletty-info-{}.mlp", std::process::id()));
    std::fs::write(&path, stream).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_harletty"))
        .args(["--loglevel", "off", "info"])
        .arg(&path)
        .output()
        .expect("run harletty");
    let _ = std::fs::remove_file(&path);
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("Number of substreams      2"), "{said}");
}
