//! Another stream on the IEC 61937 link, as the DTS plugin sees it.
//!
//! Moved from `bridge/tests/iec61937_stream_change.rs`, where one combined
//! bridge decoded every family and settled a switch between two of them
//! itself. A family switch is now the host's: Omniphony's `BridgeSet`
//! (`omniphony-renderer/orender_engine/src/bridge_set.rs`) routes each burst
//! type to the bridge that claims it. What reaches the DTS plugin depends on
//! how many bridges the host loaded:
//! - **the DTS plugin alone** (`BridgeSet::push_packet`, a set of one): every
//!   burst goes straight to it, whatever its type. A burst of a type it does
//!   not decode is another stream: a whole frame it held back goes out, the
//!   bytes of one cut across bursts are dropped (`FamilyPipeline::leave_stream`);
//! - **several bridges** (`BridgeSet::push_iec61937`): another family's
//!   bursts go to that family's bridge only, and the bridge the stream left
//!   is `reset`. A burst type no bridge claims goes nowhere. Raw packets are
//!   routed apart from the bursts (`BridgeSet::push_raw`), and leave the
//!   bridge of the bursts as it was.
//!
//! Each case compares what comes out with what the same whole bursts give a
//! fresh bridge.

use abi_stable::std_types::RSlice;
use bridge_api::{FormatBridgeBox, RInputTransport, RPushResult};

/// A real independent E-AC-3 access unit, 2/0, carrying no JOC.
const EAC3: &[u8] = include_bytes!("../../eac3/tests/data/aht_independent_stereo.bin");
/// Ten DTS core frames of 428 bytes.
const DTS: &[u8] = include_bytes!("../../harletty/tests/fixtures/dts_core_tone_10f.dts");
const DTS_FRAME: usize = 428;
/// TrueHD in MAT: two real access units, the first a major sync.
const TRUEHD: &[u8] = include_bytes!("../../harletty/tests/fixtures/wide_residual.thd");

/// MPEG-2 AAC: a stream no family here decodes.
const AAC_TYPE: u8 = 0x07;
const DTS_TYPE: u8 = 0x0B;
const EAC3_TYPE: u8 = 0x15;
const MAT_TYPE: u8 = 0x16;
const IAMF_TYPE: u8 = 0x1D;
const MAT_START_CODE: [u8; 20] = [
    0x9E, 0x07, 0x03, 0x00, 0x01, 0x84, 0x01, 0x01, 0x00, 0x80, 0xA5, 0x56, 0xF4, 0x3B, 0x83, 0x81,
    0x80, 0x49, 0xE0, 0x77,
];

/// An E-AC-3 burst payload: the length code in bits, then the frame.
fn eac3_burst(frame: &[u8]) -> Vec<u8> {
    let mut payload = ((frame.len() * 8) as u16).to_le_bytes().to_vec();
    payload.extend_from_slice(frame);
    payload
}

/// A MAT burst payload: the start code, then the TrueHD bytes in 16-bit
/// little-endian words.
fn mat_burst(truehd: &[u8]) -> Vec<u8> {
    let mut payload = MAT_START_CODE.to_vec();
    for word in truehd.chunks(2) {
        payload.extend(word.iter().rev());
    }
    payload
}

fn new_bridge() -> FormatBridgeBox {
    harletty_dts_bridge::new_bridge(false)
}

fn push(bridge: &mut FormatBridgeBox, payload: &[u8], data_type: u8) -> RPushResult {
    let result = bridge.push_packet(
        RSlice::from_slice(payload),
        RInputTransport::Iec61937,
        data_type,
    );
    assert!(
        !result.did_reset,
        "0x{data_type:02X}: {}",
        result.error_message
    );
    result
}

/// The PCM of every frame the bursts give, in order.
fn pcm_of(bridge: &mut FormatBridgeBox, bursts: &[(&[u8], u8)]) -> Vec<Vec<i32>> {
    let mut pcm = Vec::new();
    for &(payload, data_type) in bursts {
        let result = push(bridge, payload, data_type);
        pcm.extend(result.frames.iter().map(|frame| frame.pcm.to_vec()));
    }
    pcm
}

/// The fixture's frames, as type I bursts.
fn dts(range: std::ops::Range<usize>) -> Vec<(&'static [u8], u8)> {
    DTS.chunks(DTS_FRAME).collect::<Vec<_>>()[range]
        .iter()
        .map(|f| (*f, DTS_TYPE))
        .collect()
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

// ── A burst type the plugin does not decode, the plugin alone loaded ──────

/// DTS decodes a whole frame only once the next four bytes say whether an
/// extension substream follows it. The last frame before the change is
/// whole: it goes out with the burst of the other stream, and once only.
#[test]
fn an_unsupported_burst_type_emits_a_held_dts_frame() {
    let expected = pcm_of(&mut new_bridge(), &dts(0..4));
    assert_eq!(expected.len(), 3);
    let mut bridge = new_bridge();
    assert_eq!(pcm_of(&mut bridge, &dts(0..3)), expected[..2]);
    assert_eq!(pcm_of(&mut bridge, &[(&[0; 64], AAC_TYPE)]), expected[2..]);
    assert!(pcm_of(&mut bridge, &[(&[0; 64], AAC_TYPE)]).is_empty());
}

/// DTS holds the bytes of a frame not yet whole across bursts: they go too.
#[test]
fn an_unsupported_burst_type_drops_a_dts_frame_cut_before_it() {
    let whole = dts(1..10);
    let expected = pcm_of(&mut new_bridge(), &whole);
    assert!(!expected.is_empty());
    let mut bridge = new_bridge();
    let first = dts(0..1)[0].0;
    assert!(pcm_of(&mut bridge, &[(&first[..DTS_FRAME / 2], DTS_TYPE)]).is_empty());
    pcm_of(&mut bridge, &[(&[0; 64], AAC_TYPE)]);
    assert_eq!(pcm_of(&mut bridge, &whole), expected);
}

// ── DTS, then another family, then DTS ─────────────────────────────────────

/// The cuts of DTS frame 2 tried: half of it, whose first four bytes let
/// frame 1 decode before the change; and two bytes, which leave frame 1
/// held until the change.
const DTS_CUTS: [usize; 2] = [DTS_FRAME / 2, 2];

/// Another family's bursts, each as the combined bridge's tests sent them:
/// three E-AC-3 bursts, a MAT burst, and an IAMF burst that is not whole
/// OBUs.
fn other_families() -> Vec<(&'static str, Vec<(Vec<u8>, u8)>)> {
    vec![
        ("E-AC-3", vec![(eac3_burst(EAC3), EAC3_TYPE); 3]),
        ("TrueHD", vec![(mat_burst(TRUEHD), MAT_TYPE)]),
        ("IAMF", vec![(vec![0xFF; 64], IAMF_TYPE)]),
    ]
}

/// The DTS plugin alone loaded (`BridgeSet::push_packet`, a set of one): the
/// other family's bursts reach it as bursts of a type it does not decode.
/// Up to the end of the other section, every whole DTS frame of the first
/// section comes out, in order: frame 1, held until the bytes after it say
/// no extension substream follows, goes out by the change at the latest.
/// The cut of frame 2 is dropped, so DTS, when it comes back, gives what the
/// same bursts without the cut one give, and describes itself as a bridge
/// that only ever saw them would.
///
/// The combined bridge decoded the other section and described it; the DTS
/// plugin decodes nothing of it, which the test asserts instead.
#[test]
fn dts_then_another_family_then_dts_with_the_dts_plugin_alone() {
    let first_pcm = pcm_of(&mut new_bridge(), &dts(0..3));
    assert_eq!(first_pcm.len(), 2);
    for (family, other) in other_families() {
        let other: Vec<(&[u8], u8)> = other.iter().map(|(b, t)| (b.as_slice(), *t)).collect();
        for cut in DTS_CUTS {
            let frame_2 = dts(2..3)[0].0;
            let mut bridge = new_bridge();
            let mut reference = new_bridge();
            let mut pcm = pcm_of(&mut bridge, &dts(0..2));
            pcm_of(&mut reference, &dts(0..2));
            pcm.extend(pcm_of(&mut bridge, &[(&frame_2[..cut], DTS_TYPE)]));
            pcm.extend(pcm_of(&mut bridge, &other));
            pcm_of(&mut reference, &other);
            assert!(
                pcm == first_pcm,
                "{family}, cut {cut}: the first section's whole frames, and nothing of the other"
            );

            let again = pcm_of(&mut bridge, &dts(3..10));
            assert!(!again.is_empty());
            assert_eq!(
                again,
                pcm_of(&mut reference, &dts(3..10)),
                "{family}, cut {cut}: the section after that"
            );
            let mut alone = new_bridge();
            pcm_of(&mut alone, &dts(3..10));
            assert_eq!(
                description(&bridge, true),
                description(&alone, true),
                "{family}, cut {cut}: the description, back"
            );
        }
    }
}

/// Several bridges loaded (`BridgeSet::push_iec61937`): the other family's
/// bursts (E-AC-3, MAT or IAMF alike) go to its own bridge, and the DTS
/// bridge the stream left is reset. Coming back, the host resets the other
/// bridge and reports `did_reset` itself; the DTS bridge, reset when it was
/// left, gets the DTS bursts as they come.
///
/// So the DTS side of the switch is: the first section, the host's `reset`,
/// then DTS again. Before the switch, the frames out are the first section's
/// whole frames decoded by then: frame 0, and frame 1 when the cut carries
/// the four bytes after it. With a two-byte cut, frame 1 is still held at the
/// reset, and the reset drops it: the combined bridge put it out at the
/// change (the plugin-alone case above does too); the host does not ask for
/// it. After the switch, nothing of the stream before comes out, neither the
/// cut of frame 2 nor a held frame: DTS gives what a fresh bridge gives the
/// same bursts, and describes itself as that bridge does.
#[test]
fn dts_then_another_family_then_dts_with_several_bridges() {
    let first_pcm = pcm_of(&mut new_bridge(), &dts(0..3));
    assert_eq!(first_pcm.len(), 2);
    let frame_2 = dts(2..3)[0].0;
    for (cut, whole_before_the_switch) in [(DTS_FRAME / 2, 2), (2, 1)] {
        let mut bridge = new_bridge();
        let mut pcm = pcm_of(&mut bridge, &dts(0..2));
        pcm.extend(pcm_of(&mut bridge, &[(&frame_2[..cut], DTS_TYPE)]));
        // Another family's first burst: `BridgeSet::push_iec61937` resets
        // the bridge it leaves.
        bridge.reset();
        assert!(
            pcm == first_pcm[..whole_before_the_switch],
            "cut {cut}: the first section's frames decoded before the switch"
        );

        let again = pcm_of(&mut bridge, &dts(3..10));
        let mut alone = new_bridge();
        assert!(!again.is_empty());
        assert_eq!(
            again,
            pcm_of(&mut alone, &dts(3..10)),
            "cut {cut}: the section after the switch"
        );
        assert_eq!(
            description(&bridge, true),
            description(&alone, true),
            "cut {cut}: the description, back"
        );
    }
}
