//! A burst of an IEC 61937 type the bridge does not decode is another stream
//! on the link: whatever a family held across bursts (a frame cut across
//! them, an E-AC-3 core waiting for its dependent) is dropped, so the first
//! bursts after it start afresh. Pause and NULL data bursts sit inside a
//! stream, and change nothing.
//!
//! Each case compares what comes out with what the same whole bursts give a
//! fresh bridge.
#![cfg(all(feature = "dolby", feature = "dts"))]

use abi_stable::std_types::RSlice;
use bridge_api::{FormatBridge, FormatBridgeBox, RInputTransport, RPushResult};
use bridge_common::family::PluginBridge;
use bridge_family_dts::DtsPipeline;

/// A real independent E-AC-3 access unit, 2/0, carrying no JOC.
const EAC3: &[u8] = include_bytes!("../../eac3/tests/data/aht_independent_stereo.bin");
/// Ten DTS core frames of 428 bytes.
const DTS: &[u8] = include_bytes!("../../harletty/tests/fixtures/dts_core_tone_10f.dts");
const DTS_FRAME: usize = 428;

const NULL_TYPE: u8 = 0x00;
const PAUSE_TYPE: u8 = 0x03;
/// MPEG-2 AAC: a stream no family here decodes.
const AAC_TYPE: u8 = 0x07;
const DTS_TYPE: u8 = 0x0B;
const EAC3_TYPE: u8 = 0x15;

/// An E-AC-3 burst payload: the length code in bits, then the frame.
fn eac3_burst(frame: &[u8]) -> Vec<u8> {
    let mut payload = ((frame.len() * 8) as u16).to_le_bytes().to_vec();
    payload.extend_from_slice(frame);
    payload
}

/// The same access unit with `strmtyp` set to dependent.
fn dependent(frame: &[u8]) -> Vec<u8> {
    let mut frame = frame.to_vec();
    frame[2] = (frame[2] & 0x3F) | 0x40;
    frame
}

/// A pause burst's payload: the length of the gap, in frames.
const PAUSE: &[u8] = &[0x00, 0x20];

/// The combined bridge as a host loads it, or one family's plugin.
trait Bridge {
    fn push_burst(&mut self, payload: &[u8], data_type: u8) -> RPushResult;
}

impl Bridge for FormatBridgeBox {
    fn push_burst(&mut self, payload: &[u8], data_type: u8) -> RPushResult {
        self.push_packet(
            RSlice::from_slice(payload),
            RInputTransport::Iec61937,
            data_type,
        )
    }
}

impl Bridge for PluginBridge<DtsPipeline> {
    fn push_burst(&mut self, payload: &[u8], data_type: u8) -> RPushResult {
        self.push_packet(
            RSlice::from_slice(payload),
            RInputTransport::Iec61937,
            data_type,
        )
    }
}

fn push(bridge: &mut impl Bridge, payload: &[u8], data_type: u8) -> RPushResult {
    let result = bridge.push_burst(payload, data_type);
    assert!(
        !result.did_reset,
        "0x{data_type:02X}: {}",
        result.error_message
    );
    result
}

/// The PCM of every frame the bursts give, in order.
fn pcm_of(bridge: &mut impl Bridge, bursts: &[(&[u8], u8)]) -> Vec<Vec<i32>> {
    let mut pcm = Vec::new();
    for &(payload, data_type) in bursts {
        let result = push(bridge, payload, data_type);
        pcm.extend(result.frames.iter().map(|frame| frame.pcm.to_vec()));
    }
    pcm
}

/// Three whole E-AC-3 bursts from a fresh bridge: two frames out, the third
/// held for a dependent.
fn three_clean_eac3_frames() -> Vec<Vec<i32>> {
    let burst = eac3_burst(EAC3);
    let pcm = pcm_of(
        &mut harletty_bridge::new_bridge(false),
        &[(burst.as_slice(), EAC3_TYPE); 3],
    );
    assert_eq!(pcm.len(), 2);
    pcm
}

/// An E-AC-3 stream with a pause or NULL data burst between every two
/// bursts, and one in the middle of a frame cut across two bursts, decodes
/// exactly as it does without them.
fn a_burst_inside_the_stream_changes_nothing(filler: &[u8], filler_type: u8) {
    let burst = eac3_burst(EAC3);
    let cut = burst.len() / 2;
    let mut bridge = harletty_bridge::new_bridge(false);
    let pcm = pcm_of(
        &mut bridge,
        &[
            (filler, filler_type),
            (&burst[..cut], EAC3_TYPE),
            (filler, filler_type),
            (&burst[cut..], EAC3_TYPE),
            (filler, filler_type),
            (&burst, EAC3_TYPE),
            (filler, filler_type),
            (&burst, EAC3_TYPE),
            (filler, filler_type),
        ],
    );
    assert_eq!(pcm, three_clean_eac3_frames());
}

#[test]
fn pause_bursts_inside_an_eac3_stream_change_nothing() {
    a_burst_inside_the_stream_changes_nothing(PAUSE, PAUSE_TYPE);
}

#[test]
fn null_bursts_inside_an_eac3_stream_change_nothing() {
    a_burst_inside_the_stream_changes_nothing(&[], NULL_TYPE);
}

/// E-AC-3, then a stream the bridge does not decode, then E-AC-3 again: the
/// frame cut before the change is not finished by the bursts after it.
#[test]
fn an_unsupported_burst_type_drops_an_eac3_frame_cut_before_it() {
    let burst = eac3_burst(EAC3);
    let mut bridge = harletty_bridge::new_bridge(false);
    assert!(pcm_of(&mut bridge, &[(&burst[..burst.len() / 2], EAC3_TYPE)]).is_empty());
    push(&mut bridge, &[0; 64], AAC_TYPE);
    assert_eq!(
        pcm_of(&mut bridge, &[(burst.as_slice(), EAC3_TYPE); 3]),
        three_clean_eac3_frames()
    );
}

/// The same for a core held for its dependent: the dependent that follows
/// the change has nothing of its own stream to join, and is dropped. The
/// independent after it is held in turn, so nothing comes out.
#[test]
fn an_unsupported_burst_type_drops_a_held_eac3_core() {
    let mut bridge = harletty_bridge::new_bridge(false);
    let pcm = pcm_of(
        &mut bridge,
        &[
            (&eac3_burst(EAC3), EAC3_TYPE),
            (&[0; 64], AAC_TYPE),
            (&eac3_burst(&dependent(EAC3)), EAC3_TYPE),
            (&eac3_burst(EAC3), EAC3_TYPE),
        ],
    );
    assert!(pcm.is_empty(), "the old core came out with a new dependent");
}

/// DTS holds the bytes of a frame not yet whole across bursts, in the
/// combined bridge and in the DTS plugin alike: they go too.
#[test]
fn an_unsupported_burst_type_drops_a_dts_frame_cut_before_it() {
    let frames: Vec<&[u8]> = DTS.chunks(DTS_FRAME).collect();
    let whole: Vec<(&[u8], u8)> = frames[1..].iter().map(|f| (*f, DTS_TYPE)).collect();
    let bridges: [fn() -> Box<dyn FnMut(&[(&[u8], u8)]) -> Vec<Vec<i32>>>; 2] = [
        || {
            let mut bridge = harletty_bridge::new_bridge(false);
            Box::new(move |bursts| pcm_of(&mut bridge, bursts))
        },
        || {
            let mut bridge = PluginBridge::<DtsPipeline>::new(false);
            Box::new(move |bursts| pcm_of(&mut bridge, bursts))
        },
    ];
    for (index, new_bridge) in bridges.into_iter().enumerate() {
        let expected = new_bridge()(&whole);
        assert!(!expected.is_empty());
        let mut pcm = new_bridge();
        assert!(pcm(&[(&frames[0][..DTS_FRAME / 2], DTS_TYPE)]).is_empty());
        pcm(&[(&[0; 64], AAC_TYPE)]);
        assert_eq!(pcm(&whole), expected, "bridge {index}");
    }
}
