//! An IEC 61937 E-AC-3 burst may carry several syncframes: FFmpeg's
//! `spdifenc` packs frames until it holds 1536 samples (six 1-block frames,
//! three 2-block, two 3-block), and an independent frame with its dependent
//! substreams travels in one burst. The host strips the preamble, so the
//! payload is the frames back to back; a sender may also put a length code
//! in front of them. Every frame of such a burst must reach the decoder, as
//! when each comes in a burst of its own.
#![cfg(feature = "dolby")]

use abi_stable::std_types::RSlice;
use bridge_api::RInputTransport;

const EAC3: &[u8] = include_bytes!("../../harletty/tests/fixtures/joc_atmos_1s.eac3");
const EAC3_DATA_TYPE: u8 = 0x15;

/// The syncframes of the raw fixture, cut at the size their header states.
fn eac3_frames() -> Vec<&'static [u8]> {
    let mut frames = Vec::new();
    let mut at = 0;
    while at + 4 < EAC3.len() {
        let size = ((usize::from(EAC3[at + 2] & 0x07) << 8) | usize::from(EAC3[at + 3])) * 2 + 2;
        frames.push(&EAC3[at..(at + size).min(EAC3.len())]);
        at += size;
    }
    frames
}

/// Samples decoded from `bursts`, in order, and whether any push reset.
fn decode(bursts: &[Vec<u8>]) -> (Vec<i32>, bool) {
    let mut bridge = harletty_bridge::new_bridge(false);
    let mut pcm = Vec::new();
    let mut reset = false;
    for burst in bursts {
        let result = bridge.push_packet(
            RSlice::from_slice(burst),
            RInputTransport::Iec61937,
            EAC3_DATA_TYPE,
        );
        reset |= result.did_reset;
        for frame in result.frames.iter() {
            pcm.extend(frame.pcm.iter().copied());
        }
    }
    (pcm, reset)
}

fn swapped(bytes: &[u8]) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    for word in bytes.chunks_exact_mut(2) {
        word.swap(0, 1);
    }
    bytes
}

#[test]
fn every_frame_of_a_multi_frame_burst_is_decoded() {
    let frames = eac3_frames();
    let one_per_burst: Vec<Vec<u8>> = frames.iter().map(|frame| frame.to_vec()).collect();
    let (expected, reset) = decode(&one_per_burst);
    assert!(!expected.is_empty() && !reset);

    for swap in [false, true] {
        let order = |bytes: &[u8]| if swap { swapped(bytes) } else { bytes.to_vec() };
        let pairs: Vec<Vec<u8>> = frames.chunks(2).map(|pair| order(&pair.concat())).collect();
        let prefixed = |length: fn(usize) -> usize| -> Vec<Vec<u8>> {
            pairs
                .iter()
                .map(|burst| {
                    let mut out = (length(burst.len()) as u16).to_le_bytes().to_vec();
                    out.extend_from_slice(burst);
                    out
                })
                .collect()
        };
        for (form, bursts) in [
            ("frames back to back", pairs.clone()),
            ("length in bytes in front", prefixed(|bytes| bytes)),
            ("length in bits in front", prefixed(|bytes| bytes * 8)),
        ] {
            let (pcm, reset) = decode(&bursts);
            assert!(!reset, "swap {swap}, {form}: reset");
            assert_eq!(
                pcm.len(),
                expected.len(),
                "swap {swap}, {form}: {} of {} samples",
                pcm.len(),
                expected.len()
            );
            assert!(pcm == expected, "swap {swap}, {form}: samples differ");
        }
    }
}
