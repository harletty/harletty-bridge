// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Regression: a lossless 6.1 stream whose core codes its rear centre as an
// XCH channel, and whose lossless channel set codes that channel as a
// residual over it. Every frame must decode losslessly, bit-exact against an
// ffmpeg s32le reference, past the few leading frames ffmpeg decodes from the
// lossy core while it recovers the lossless decode at a cut that is not a
// lossless sync point ("Forcing XLL recovery mode"). The corpus lives outside the repo (it is derived
// from copyrighted content), so the test SKIPS when the files are absent.
// Regenerate locally with:
//
//   SRC=<input with a 6.1 lossless DTS-HD track whose core header names an
//        XCH extension (ext_audio_type 0)>
//   ffmpeg -v error -y -ss 600 -i "$SRC" -map 0:a:<n> -t 20 -c copy -f dts \
//       dumps/xch61.dts
//   ffmpeg -v error -y -i dumps/xch61.dts -c:a pcm_s32le -f s32le \
//       dumps/xch61_ref.s32
//   export HARLETTY_DTS_XCH_CORPUS="$PWD/dumps/xch61.dts"
//   export HARLETTY_DTS_XCH_REFERENCE="$PWD/dumps/xch61_ref.s32"
//
// The synthetic XCH parse is covered without a corpus by the unit tests in
// `dca/src/dcadec/core.rs`.

/// ffmpeg's channel order for a 6.1 layout (FL FR FC LFE BC SL SR), as DCA
/// speaker indices.
const FFMPEG_6_1: [usize; 7] = [1, 2, 0, 5, 6, 3, 4];
/// The rear centre (`DCA_SPEAKER_Cs`).
const SPEAKER_CS: usize = 6;
/// Leading frames ffmpeg may decode from the core alone while it recovers.
const MAX_RECOVERY_FRAMES: usize = 16;

#[test]
fn xch_rear_centre_residual_decodes_bit_exact() {
    let (Ok(stream), Ok(reference)) = (
        std::env::var("HARLETTY_DTS_XCH_CORPUS"),
        std::env::var("HARLETTY_DTS_XCH_REFERENCE"),
    ) else {
        eprintln!("skipping: HARLETTY_DTS_XCH_CORPUS / HARLETTY_DTS_XCH_REFERENCE not set");
        return;
    };
    let data = std::fs::read(&stream).unwrap_or_else(|e| panic!("{stream}: {e}"));
    let reference = std::fs::read(&reference).unwrap_or_else(|e| panic!("{reference}: {e}"));
    assert_eq!(
        reference.len() % 4,
        0,
        "the reference is not whole s32le samples"
    );
    let reference: Vec<i32> = reference
        .chunks_exact(4)
        .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let channels = FFMPEG_6_1.len();

    const CORE_SYNC: [u8; 4] = 0x7FFE_8001u32.to_be_bytes();
    const EXSS_SYNC: [u8; 4] = 0x6458_2025u32.to_be_bytes();
    let mut decoder = dca::HdDecoder::new();
    let mut frame = dca::HdFrame::default();
    let (mut frames, mut lossless, mut errors) = (0usize, 0usize, Vec::new());
    // Frames before the first that matches the reference: ffmpeg's recovery.
    let (mut recovery, mut compared) = (0usize, 0usize);
    // Sample offset of the current frame in the reference.
    let mut at = 0usize;
    // The stream is read as back-to-back `[core][exss]` access units to its
    // last byte: a truncated or unparsable unit fails the test instead of
    // ending it early on the frames before it.
    let mut pos = 0usize;
    while pos < data.len() {
        let rest = &data[pos..];
        assert!(
            rest.starts_with(&CORE_SYNC),
            "byte {pos}: no core sync after frame {frames}"
        );
        let info = dca::parse_header(rest)
            .unwrap_or_else(|e| panic!("byte {pos}: core header of frame {}: {e}", frames + 1));
        let core_size = info.frame_size;
        assert!(
            rest.len() >= core_size + EXSS_SYNC.len() && rest[core_size..][..4] == EXSS_SYNC,
            "byte {pos}: frame {} truncated or without a DTS-HD substream",
            frames + 1
        );
        let exss_size = dca::exss_substream_size(&rest[core_size..])
            .unwrap_or_else(|| panic!("byte {pos}: substream header of frame {}", frames + 1));
        assert!(
            rest.len() >= core_size + exss_size,
            "byte {pos}: frame {} truncated",
            frames + 1
        );
        frames += 1;
        let nsamples = info.samples_per_channel();
        assert!(
            (at + nsamples) * channels <= reference.len(),
            "frame {frames}: reference shorter than the stream"
        );
        match decoder.decode_into(
            &rest[..core_size],
            &rest[core_size..core_size + exss_size],
            &mut frame,
        ) {
            Ok(()) if frame.lossless => {
                lossless += 1;
                assert_ne!(
                    frame.output_mask & (1 << SPEAKER_CS),
                    0,
                    "frame {frames}: no rear centre in the output"
                );
                let mut seen = 0;
                let mut mismatch = None;
                for (speaker, samples) in decoder.lossless_samples() {
                    let column = FFMPEG_6_1
                        .iter()
                        .position(|&s| s == speaker)
                        .unwrap_or_else(|| panic!("frame {frames}: speaker {speaker} not in 6.1"));
                    assert_eq!(samples.len(), nsamples, "frame {frames}: sample count");
                    // 24-bit container against ffmpeg's 32-bit one.
                    let expected = |n: usize| reference[(at + n) * channels + column];
                    if let Some(n) = (0..nsamples).find(|&n| samples[n] << 8 != expected(n)) {
                        mismatch.get_or_insert((speaker, n, samples[n] << 8, expected(n)));
                    }
                    seen += 1;
                }
                assert_eq!(seen, channels, "frame {frames}: channel count");
                match mismatch {
                    Some(_) if compared == 0 && recovery < MAX_RECOVERY_FRAMES => recovery += 1,
                    Some((speaker, n, got, expected)) => {
                        panic!("frame {frames}, speaker {speaker}, sample {n}: {got} != {expected}")
                    }
                    None => compared += 1,
                }
            }
            Ok(()) => errors.push(format!("frame {frames}: lossy")),
            Err(e) => errors.push(format!("frame {frames}: {e:?}")),
        }
        at += nsamples;
        pos += core_size + exss_size;
    }
    assert!(frames > 0, "{stream}: no DTS-HD frame found");
    assert!(
        errors.is_empty(),
        "{} of {frames} frames not lossless, first: {}",
        errors.len(),
        errors[0]
    );
    assert_eq!(lossless, frames);
    assert_eq!(compared + recovery, frames);
    eprintln!("{frames} frames lossless, {compared} bit-exact after {recovery} recovery frame(s)");
    // The recovery allowance must not absorb the whole stream: past it,
    // frames have to match.
    assert!(compared > 0, "no frame matches the reference");
    assert_eq!(
        at * channels,
        reference.len(),
        "the stream's samples must cover the reference exactly"
    );
}
