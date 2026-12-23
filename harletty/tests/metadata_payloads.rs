// SPDX-License-Identifier: Apache-2.0
//! `--metadata-payloads` leaves a file read through standard input alone, as
//! it does one named on the command line.

#![cfg(unix)]

use std::fs::File;
use std::process::Command;

#[test]
fn an_export_over_the_file_behind_stdin_is_refused() {
    let dir = std::env::temp_dir().join(format!("harletty-stdin-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("in.eac3");
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/joc_atmos_1s.eac3"
    );
    std::fs::copy(fixture, &input).unwrap();

    let decode = |export| {
        Command::new(env!("CARGO_BIN_EXE_harletty"))
            .args(["decode", "-", "--metadata-payloads"])
            .arg(dir.join(export))
            .stdin(File::open(&input).unwrap())
            .output()
            .unwrap()
    };
    let refused = decode("in.eac3");
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(message.contains("would overwrite the input"), "{message}");
    assert_eq!(
        std::fs::read(&input).unwrap(),
        std::fs::read(fixture).unwrap()
    );

    let accepted = decode("payloads.jsonl");
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
