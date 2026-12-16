//! A burst of an IEC 61937 type the bridge does not decode, or of another
//! family's, is another stream on the link. Whatever a family held across
//! bursts is settled there: a whole frame held back (an E-AC-3 core waiting
//! for its dependent, a DTS frame waiting to see what follows it) goes out,
//! the bytes of a frame cut across bursts are dropped, so the first bursts
//! after it start afresh. Pause and NULL data bursts sit inside a stream, and
//! change nothing.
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

/// A core held for its dependent is a whole frame: it goes out on its own
/// with the burst of the other stream, as a fresh bridge decodes it. The
/// dependent that follows the change has nothing of its own stream to join,
/// and is dropped; the independent after it is held in turn.
#[test]
fn an_unsupported_burst_type_emits_a_held_eac3_core() {
    let mut bridge = harletty_bridge::new_bridge(false);
    assert!(pcm_of(&mut bridge, &[(&eac3_burst(EAC3), EAC3_TYPE)]).is_empty());
    let at_change = pcm_of(&mut bridge, &[(&[0; 64], AAC_TYPE)]);
    assert_eq!(at_change, three_clean_eac3_frames()[..1]);
    let after = pcm_of(
        &mut bridge,
        &[
            (&eac3_burst(&dependent(EAC3)), EAC3_TYPE),
            (&eac3_burst(EAC3), EAC3_TYPE),
        ],
    );
    assert!(
        after.is_empty(),
        "the old core came out with a new dependent"
    );
}

/// The combined bridge and the DTS plugin, fresh, each through `bursts`.
fn dts_bridges() -> [fn() -> Box<dyn FnMut(&[(&[u8], u8)]) -> Vec<Vec<i32>>>; 2] {
    [
        || {
            let mut bridge = harletty_bridge::new_bridge(false);
            Box::new(move |bursts| pcm_of(&mut bridge, bursts))
        },
        || {
            let mut bridge = PluginBridge::<DtsPipeline>::new(false);
            Box::new(move |bursts| pcm_of(&mut bridge, bursts))
        },
    ]
}

/// DTS decodes a whole frame only once the next four bytes say whether an
/// extension substream follows it. The last frame before the change is
/// whole: it goes out with the burst of the other stream, and once only.
#[test]
fn an_unsupported_burst_type_emits_a_held_dts_frame() {
    let frames: Vec<(&[u8], u8)> = DTS.chunks(DTS_FRAME).map(|f| (f, DTS_TYPE)).collect();
    for (index, new_bridge) in dts_bridges().into_iter().enumerate() {
        let expected = new_bridge()(&frames[..4]);
        assert_eq!(expected.len(), 3);
        let mut pcm = new_bridge();
        assert_eq!(pcm(&frames[..3]), expected[..2], "bridge {index}");
        assert_eq!(
            pcm(&[(&[0; 64], AAC_TYPE)]),
            expected[2..],
            "bridge {index}"
        );
        assert!(pcm(&[(&[0; 64], AAC_TYPE)]).is_empty(), "bridge {index}");
    }
}

/// DTS holds the bytes of a frame not yet whole across bursts, in the
/// combined bridge and in the DTS plugin alike: they go too.
#[test]
fn an_unsupported_burst_type_drops_a_dts_frame_cut_before_it() {
    let frames: Vec<&[u8]> = DTS.chunks(DTS_FRAME).collect();
    let whole: Vec<(&[u8], u8)> = frames[1..].iter().map(|f| (*f, DTS_TYPE)).collect();
    for (index, new_bridge) in dts_bridges().into_iter().enumerate() {
        let expected = new_bridge()(&whole);
        assert!(!expected.is_empty());
        let mut pcm = new_bridge();
        assert!(pcm(&[(&frames[0][..DTS_FRAME / 2], DTS_TYPE)]).is_empty());
        pcm(&[(&[0; 64], AAC_TYPE)]);
        assert_eq!(pcm(&whole), expected, "bridge {index}");
    }
}

// ── A switch between two families the combined bridge decodes ─────────────
//
// Every family the stream leaves puts out the whole frame it holds and drops
// the bytes of one cut, and the stream description follows the family now
// playing. Each pair, both ways:
// - Dolby → DTS, Dolby → IAMF: Dolby already left (`dolby.leave()`), but
//   dropped a held core rather than put it out.
// - IAMF → anything: IAMF holds nothing across bursts, and every IEC 61937
//   burst clears `iamf_active` until it proves to be IAMF's.
// - DTS → Dolby, DTS → IAMF: DTS was never told, and kept its description
//   (Dolby only) and the bytes of a frame not yet whole (both).

/// TrueHD in MAT: two real access units, the first a major sync.
const TRUEHD: &[u8] = include_bytes!("../../harletty/tests/fixtures/wide_residual.thd");
const MAT_TYPE: u8 = 0x16;
#[cfg(feature = "iamf")]
const IAMF_TYPE: u8 = 0x1D;
const MAT_START_CODE: [u8; 20] = [
    0x9E, 0x07, 0x03, 0x00, 0x01, 0x84, 0x01, 0x01, 0x00, 0x80, 0xA5, 0x56, 0xF4, 0x3B, 0x83, 0x81,
    0x80, 0x49, 0xE0, 0x77,
];

/// A MAT burst payload: the start code, then the TrueHD bytes in 16-bit
/// little-endian words.
fn mat_burst(truehd: &[u8]) -> Vec<u8> {
    let mut payload = MAT_START_CODE.to_vec();
    for word in truehd.chunks(2) {
        payload.extend(word.iter().rev());
    }
    payload
}

/// What a host reads of the stream after a push: the family, whether it
/// carries objects, the channel poses, and, with `label`, the label (a bridge
/// that has decoded anything is ready, and labels a section a fresh one does
/// not yet).
fn description(bridge: &FormatBridgeBox, label: bool) -> String {
    let poses: Vec<(u8, f32, f32)> = bridge
        .fixed_channel_poses()
        .iter()
        .map(|pose| (pose.label as u8, pose.azimuth_deg, pose.elevation_deg))
        .collect();
    format!(
        "{} / {} / objects {} / {poses:?}",
        bridge.source_family(),
        if label {
            bridge.source_label()
        } else {
            "-".into()
        },
        bridge.has_objects()
    )
}

/// One family's section, cut in the middle of a frame, then another
/// family's, then the first again.
/// - Up to the end of the other section, what comes out is every whole frame
///   of the first section (`first_pcm`, which a fresh bridge gives them), in
///   order, then what a fresh bridge gives the other section: a frame held
///   whole goes out at the change, and the cut one is dropped.
/// - While the other plays, the description is that of the other alone.
/// - The first, when it comes back, gives what the reference gives: no frame
///   finished with bytes from before the other section. Decoder state is
///   kept across, as it is across a gap, so the reference is the same bursts
///   without the cut one.
fn around(
    first: &[(&[u8], u8)],
    first_pcm: &[Vec<i32>],
    cut: (&[u8], u8),
    other: &[(&[u8], u8)],
    other_labelled: bool,
    again: &[(&[u8], u8)],
) {
    let mut bridge = harletty_bridge::new_bridge(false);
    let mut reference = harletty_bridge::new_bridge(false);
    let mut pcm = pcm_of(&mut bridge, first);
    pcm_of(&mut reference, first);
    pcm.extend(pcm_of(&mut bridge, &[cut]));

    let mut fresh = harletty_bridge::new_bridge(false);
    let mut expected = first_pcm.to_vec();
    expected.extend(pcm_of(&mut fresh, other));
    pcm.extend(pcm_of(&mut bridge, other));
    pcm_of(&mut reference, other);
    assert!(
        pcm == expected,
        "the first section's whole frames, then the other's"
    );
    assert_eq!(
        description(&bridge, other_labelled),
        description(&fresh, other_labelled),
        "the section after the cut"
    );

    assert_eq!(
        pcm_of(&mut bridge, again),
        pcm_of(&mut reference, again),
        "the section after that"
    );
    let mut alone = harletty_bridge::new_bridge(false);
    pcm_of(&mut alone, again);
    assert_eq!(
        description(&bridge, true),
        description(&alone, true),
        "the first family's description, back"
    );
}

/// The cuts of DTS frame 2 tried: half of it, whose first four bytes let
/// frame 1 decode before the change; and two bytes, which leave frame 1
/// held until the change puts it out.
const DTS_CUTS: [usize; 2] = [DTS_FRAME / 2, 2];

/// DTS, then another family, then DTS. Frames 0 and 1 are whole: frame 1,
/// held until the bytes after it say no extension substream follows, goes
/// out by the change at the latest. The cut of frame 2 is dropped.
fn dts_around(other: &[(&[u8], u8)], other_labelled: bool) {
    let frames: Vec<&[u8]> = DTS.chunks(DTS_FRAME).collect();
    let dts = |range: std::ops::Range<usize>| -> Vec<(&[u8], u8)> {
        frames[range].iter().map(|f| (*f, DTS_TYPE)).collect()
    };
    let first_pcm = pcm_of(&mut harletty_bridge::new_bridge(false), &dts(0..3));
    assert_eq!(first_pcm.len(), 2);
    for cut in DTS_CUTS {
        around(
            &dts(0..2),
            &first_pcm,
            (&frames[2][..cut], DTS_TYPE),
            other,
            other_labelled,
            &dts(3..10),
        );
    }
}

#[test]
fn dts_then_eac3_then_dts() {
    let burst = eac3_burst(EAC3);
    dts_around(&[(burst.as_slice(), EAC3_TYPE); 3], true);
}

#[test]
fn dts_then_truehd_then_dts() {
    dts_around(&[(&mat_burst(TRUEHD), MAT_TYPE)], true);
}

/// An IAMF burst that is not whole OBUs: IAMF drops it, but it is IAMF's
/// type, so the stream is IAMF's. Nothing decodes, so a fresh bridge is not
/// ready to label it.
#[cfg(feature = "iamf")]
#[test]
fn dts_then_iamf_then_dts() {
    dts_around(&[(&[0xFF; 64], IAMF_TYPE)], false);
}

/// The reverse: E-AC-3, then another family, then E-AC-3. Dolby left on
/// every other family's burst before, but dropped the core of the second
/// burst, held for a dependent; it goes out now.
fn eac3_around(other: &[(&[u8], u8)], other_labelled: bool) {
    let burst = eac3_burst(EAC3);
    around(
        &[(burst.as_slice(), EAC3_TYPE); 2],
        &three_clean_eac3_frames(),
        (&burst[..burst.len() / 2], EAC3_TYPE),
        other,
        other_labelled,
        &[(burst.as_slice(), EAC3_TYPE); 3],
    );
}

#[test]
fn eac3_then_dts_then_eac3() {
    let frames: Vec<&[u8]> = DTS.chunks(DTS_FRAME).collect();
    eac3_around(
        &frames.iter().map(|f| (*f, DTS_TYPE)).collect::<Vec<_>>(),
        true,
    );
}

#[cfg(feature = "iamf")]
#[test]
fn eac3_then_iamf_then_eac3() {
    eac3_around(&[(&[0xFF; 64], IAMF_TYPE)], false);
}

/// DTS over IEC 61937, then raw E-AC-3 packets, then DTS bursts again: the
/// raw path leaves DTS as the burst path does, the held frame out first.
#[test]
fn dts_then_raw_eac3_then_dts() {
    let frames: Vec<&[u8]> = DTS.chunks(DTS_FRAME).collect();
    let dts = |range: std::ops::Range<usize>| -> Vec<(&[u8], u8)> {
        frames[range].iter().map(|f| (*f, DTS_TYPE)).collect()
    };
    let raw = |bridge: &mut FormatBridgeBox| -> Vec<Vec<i32>> {
        let mut pcm = Vec::new();
        for _ in 0..3 {
            let result = bridge.push_packet(RSlice::from_slice(EAC3), RInputTransport::Raw, 0);
            assert!(!result.did_reset, "{}", result.error_message);
            pcm.extend(result.frames.iter().map(|frame| frame.pcm.to_vec()));
        }
        pcm
    };
    for cut in DTS_CUTS {
        let mut bridge = harletty_bridge::new_bridge(false);
        let mut pcm = pcm_of(&mut bridge, &dts(0..2));
        pcm.extend(pcm_of(&mut bridge, &[(&frames[2][..cut], DTS_TYPE)]));
        pcm.extend(raw(&mut bridge));
        let mut fresh = harletty_bridge::new_bridge(false);
        let mut expected = pcm_of(&mut harletty_bridge::new_bridge(false), &dts(0..3));
        expected.extend(raw(&mut fresh));
        assert!(
            pcm == expected,
            "cut {cut}: DTS frames 0 and 1, then the raw E-AC-3"
        );
        assert_eq!(description(&bridge, true), description(&fresh, true));

        let mut reference = harletty_bridge::new_bridge(false);
        pcm_of(&mut reference, &dts(0..2));
        raw(&mut reference);
        assert_eq!(
            pcm_of(&mut bridge, &dts(3..10)),
            pcm_of(&mut reference, &dts(3..10)),
            "cut {cut}"
        );
    }
}
