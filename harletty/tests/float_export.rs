// SPDX-License-Identifier: Apache-2.0
use std::process::Command;

#[test]
fn float_export_rejects_incompatible_targets_before_writing() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("float-cli");
    std::fs::create_dir_all(&dir).unwrap();
    for (codec, presentation, extra, message) in [
        ("truehd", "3", &[][..], "requires TrueHD"),
        ("eac3", "1", &[], "requires TrueHD"),
        ("truehd", "1", &["--mono-prefix", "mono"], "--mono-prefix"),
        ("truehd", "1", &["--no-audio"], "--no-audio"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_harletty"))
            .current_dir(&dir)
            .args([
                "--codec",
                codec,
                "decode",
                "-",
                "--presentation",
                presentation,
            ])
            .args(["--format", "f32le", "--output-path", "out"])
            .args(extra)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains(message),
            "{stderr}"
        );
        assert_eq!(dir.read_dir().unwrap().count(), 0);
    }
    std::fs::remove_dir(dir).unwrap();
}
