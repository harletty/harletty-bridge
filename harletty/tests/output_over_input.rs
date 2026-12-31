// SPDX-License-Identifier: Apache-2.0
//! No output of a decode is written over the file it reads.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const EAC3: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/joc_atmos_1s.eac3"
);

fn out_dir(test: &str) -> PathBuf {
    let name = format!("harletty-over-input-{test}-{}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn decode(dir: &Path, input: &str, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_harletty"))
        .current_dir(dir)
        .arg("decode")
        .args(options)
        .arg(input)
        .output()
        .unwrap()
}

/// Each option names a file the decode writes, and the input has that name.
#[test]
fn an_output_named_as_the_input_is_refused() {
    let truehd = truehd::process::EXAMPLE_DATA.repeat(8);
    let eac3 = std::fs::read(EAC3).unwrap();
    let downmix = &["--presentation", "0", "--output-path", "film", "--format"][..];
    let w64 = &[downmix, &["w64"]].concat()[..];
    let pcm = &[downmix, &["pcm"]].concat()[..];
    let master = &["--output-path", "film"][..];
    let mono = &["--output-path", "film", "--mono-prefix", "ch"][..];

    let dir = out_dir("names");
    for (input, stream, options) in [
        ("film.wav", &truehd, w64),
        ("film.pcm", &truehd, pcm),
        ("film.caf", &truehd, master),
        ("film.atmos", &eac3, master),
        ("film.atmos.audio", &eac3, master),
        ("film.atmos.metadata", &eac3, master),
        ("ch_3.wav", &eac3, mono),
    ] {
        std::fs::write(dir.join(input), stream).unwrap();
        for threads in ["1", "3"] {
            let run = decode(&dir, input, &[options, &["--threads", threads]].concat());
            let message = String::from_utf8_lossy(&run.stderr).into_owned();
            assert!(!run.status.success(), "{input}: {message}");
            assert!(
                message.contains("would overwrite the input"),
                "{input}: {message}"
            );
            assert!(
                std::fs::read(dir.join(input)).unwrap() == *stream,
                "{input} was changed"
            );
        }
        std::fs::remove_file(dir.join(input)).unwrap();
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
