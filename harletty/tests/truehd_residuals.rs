// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::process::Command;

#[test]
fn wide_residual_warns_once_even_if_the_crc_then_fails() {
    // Two access units of synthetic 44.1 kHz mono noise. Only the second
    // needs a wide residual. The original signed 24-bit values occupy i32s.
    let mut input = *include_bytes!("fixtures/wide_residual.thd");
    let original = include_bytes!("fixtures/wide_residual.s32le");
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("residuals-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    for damaged in [false, true] {
        if damaged {
            *input.last_mut().unwrap() ^= 1;
        }
        fs::write(dir.join("input.thd"), input).unwrap();
        for threads in ["1", "4"] {
            let output = Command::new(env!("CARGO_BIN_EXE_harletty"))
                .current_dir(&dir)
                .env_remove("RUST_LOG")
                .args([
                    "--codec",
                    "truehd",
                    "decode",
                    "input.thd",
                    "--presentation",
                    "0",
                ])
                .args([
                    "--threads",
                    threads,
                    "--format",
                    "f32le",
                    "--output-path",
                    "out",
                ])
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{log}");
            assert_eq!(log.contains("CRC failed"), damaged, "{log}");
            assert_eq!(
                log.matches("Accepting nonstandard TrueHD").count(),
                1,
                "{log}"
            );
            let path = dir.join("out.f32le");
            let pcm = fs::read(&path).unwrap();
            fs::remove_file(path).unwrap();
            assert_eq!(pcm.len(), original.len());
            for (i, (out, src)) in pcm
                .chunks_exact(4)
                .zip(original.chunks_exact(4))
                .enumerate()
            {
                let value = f32::from_le_bytes(out.try_into().unwrap()) * 8388608.0;
                let expected = if damaged && i >= 40 {
                    0
                } else {
                    i32::from_le_bytes(src.try_into().unwrap())
                };
                assert_eq!(value, expected as f32, "sample {i}, {threads} threads");
            }
        }
    }
    fs::remove_file(dir.join("input.thd")).unwrap();
    fs::remove_dir(dir).unwrap();
}
