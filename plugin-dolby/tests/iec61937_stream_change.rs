//! A burst of an IEC 61937 type the bridge does not decode is another stream
//! on the link. Whatever the Dolby family held across bursts is settled
//! there: a whole frame held back (an E-AC-3 core waiting for its dependent)
//! goes out, the bytes of a frame cut across bursts are dropped, so the
//! first bursts after it start afresh. Pause and NULL data bursts sit inside
//! a stream, and change nothing.
//!
//! These bursts reach the plugin when it is the host's only bridge: Omniphony's
//! `BridgeSet::push_packet` (`omniphony-renderer/orender_engine/src/bridge_set.rs`)
//! hands every packet of a lone bridge straight to it. A set of several
//! bridges drops a burst type no bridge claims (`BridgeSet::push_iec61937`),
//! and moves a stream between bridges itself (see the last case).
//!
//! Each case compares what comes out with what the same whole bursts give a
//! fresh bridge, or a bridge that also saw what came before when decoder
//! state is meant to be kept (the plugin-alone case).

use abi_stable::std_types::RSlice;
use bridge_api::{FormatBridgeBox, RInputTransport, RPushResult};

/// A real independent E-AC-3 access unit, 2/0, carrying no JOC.
const EAC3: &[u8] = include_bytes!("../../eac3/tests/data/aht_independent_stereo.bin");

const NULL_TYPE: u8 = 0x00;
const PAUSE_TYPE: u8 = 0x03;
/// MPEG-2 AAC: a stream no family here decodes.
const AAC_TYPE: u8 = 0x07;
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

fn new_bridge() -> FormatBridgeBox {
    harletty_dolby_bridge::new_bridge(false)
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

/// Three whole E-AC-3 bursts from a fresh bridge: two frames out, the third
/// held for a dependent.
fn three_clean_eac3_frames() -> Vec<Vec<i32>> {
    let burst = eac3_burst(EAC3);
    let pcm = pcm_of(&mut new_bridge(), &[(burst.as_slice(), EAC3_TYPE); 3]);
    assert_eq!(pcm.len(), 2);
    pcm
}

/// An E-AC-3 stream with a pause or NULL data burst between every two
/// bursts, and one in the middle of a frame cut across two bursts, decodes
/// exactly as it does without them.
fn a_burst_inside_the_stream_changes_nothing(filler: &[u8], filler_type: u8) {
    let burst = eac3_burst(EAC3);
    let cut = burst.len() / 2;
    let mut bridge = new_bridge();
    let bursts: &[(&[u8], u8)] = &[
        (filler, filler_type),
        (&burst[..cut], EAC3_TYPE),
        (filler, filler_type),
        (&burst[cut..], EAC3_TYPE),
        (filler, filler_type),
        (&burst, EAC3_TYPE),
        (filler, filler_type),
        (&burst, EAC3_TYPE),
        (filler, filler_type),
    ];
    let mut pcm = Vec::new();
    for &(payload, data_type) in bursts {
        let frames = pcm_of(&mut bridge, &[(payload, data_type)]);
        // Not in the combined bridge's test: the fixture repeats one access
        // unit, so a filler taken for another stream (the held core put out
        // at it, the cut frame dropped) gave the same PCM, only earlier.
        assert!(
            data_type != filler_type || frames.is_empty(),
            "a frame came out at a 0x{filler_type:02X} burst"
        );
        pcm.extend(frames);
    }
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
    let mut bridge = new_bridge();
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
    let mut bridge = new_bridge();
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

/// Ten DTS core frames of 428 bytes: another family's bursts.
const DTS: &[u8] = include_bytes!("../../harletty/tests/fixtures/dts_core_tone_10f.dts");
const DTS_FRAME: usize = 428;
const DTS_TYPE: u8 = 0x0B;
/// IAMF: its burst type, the payload irrelevant to a bridge that does not
/// decode it.
const IAMF_TYPE: u8 = 0x1D;

/// E-AC-3, then another family's real bursts, then E-AC-3, with the Dolby
/// plugin as the host's only bridge (`BridgeSet::push_packet`): every burst
/// reaches it. At the first burst of the other family, the core held for a
/// dependent goes out and the frame cut across bursts is dropped; the
/// section after that decodes as it does for a bridge given the same whole
/// bursts.
#[test]
fn eac3_then_another_family_then_eac3_with_the_dolby_plugin_alone() {
    let burst = eac3_burst(EAC3);
    let dts: Vec<(&[u8], u8)> = DTS
        .chunks(DTS_FRAME)
        .take(3)
        .map(|f| (f, DTS_TYPE))
        .collect();
    let iamf: Vec<(&[u8], u8)> = vec![(&[0; 64], IAMF_TYPE); 3];
    let first = [(burst.as_slice(), EAC3_TYPE); 2];
    let again = [(burst.as_slice(), EAC3_TYPE); 3];
    for (family, other) in [("DTS", dts), ("IAMF", iamf)] {
        let mut bridge = new_bridge();
        let mut reference = new_bridge();
        let mut pcm = pcm_of(&mut bridge, &first);
        pcm_of(&mut reference, &first);
        pcm.extend(pcm_of(
            &mut bridge,
            &[(&burst[..burst.len() / 2], EAC3_TYPE)],
        ));
        pcm.extend(pcm_of(&mut bridge, &other));
        pcm_of(&mut reference, &other);
        assert!(
            pcm == three_clean_eac3_frames(),
            "{family}: the first section's two frames, and nothing of the other"
        );

        let back = pcm_of(&mut bridge, &again);
        assert_eq!(back.len(), 2, "{family}: the section after decodes");
        assert_eq!(
            back,
            pcm_of(&mut reference, &again),
            "{family}: the section after"
        );
        // The reference saw the first section too, not a fresh bridge: with
        // no host reset, decoder state (the last block's overlap) is meant
        // to be kept across the other section, as it is across a gap. The
        // host's reset clears it: see the test below.
        let mut alone = new_bridge();
        pcm_of(&mut alone, &again);
        assert_eq!(
            description(&bridge),
            description(&alone),
            "{family}: the description, back"
        );
    }
}

/// What a host reads of the stream after a push: the family, the label,
/// whether it carries objects, the channel poses.
fn description(bridge: &FormatBridgeBox) -> String {
    let poses: Vec<(u8, f32, f32)> = bridge
        .fixed_channel_poses()
        .iter()
        .map(|pose| (pose.label as u8, pose.azimuth_deg, pose.elevation_deg))
        .collect();
    format!(
        "{} / {} / objects {} / {poses:?}",
        bridge.source_family(),
        bridge.source_label(),
        bridge.has_objects()
    )
}

/// E-AC-3, then another family's bursts (DTS, IAMF, any other bridge's), then
/// E-AC-3 again: the E-AC-3 side of a switch between families.
///
/// The switch is the host's. Omniphony's `BridgeSet::push_iec61937`
/// (`omniphony-renderer/orender_engine/src/bridge_set.rs`) routes each burst
/// type to the bridge whose probe claims it; when the type moves to another
/// bridge, it calls `reset` on the bridge the stream leaves (not
/// `leave_stream`: nothing that bridge held comes out) and sets `did_reset`
/// on the new bridge's result. This bridge never sees the other family's
/// bursts. So it gets its section, cut in the middle of a frame, a reset,
/// and its section again; the other bridge is reset in turn when the stream
/// comes back, which this one does not see either.
///
/// - Up to the switch, what comes out is the whole frames this bridge puts
///   out by itself: the first. The second, a core held for a dependent, is
///   dropped by the reset.
/// - When the stream comes back, it gives what a fresh bridge given that
///   section gives: no frame finished with bytes from before the switch, and
///   no decoder history (the last block's overlap) left from before it.
/// - Its description then is that of a fresh bridge given that section.
#[test]
fn eac3_then_another_familys_bursts_then_eac3() {
    let burst = eac3_burst(EAC3);
    let first = [(burst.as_slice(), EAC3_TYPE); 2];
    let again = [(burst.as_slice(), EAC3_TYPE); 3];
    let mut bridge = new_bridge();

    let mut pcm = pcm_of(&mut bridge, &first);
    pcm.extend(pcm_of(
        &mut bridge,
        &[(&burst[..burst.len() / 2], EAC3_TYPE)],
    ));
    assert!(
        pcm == three_clean_eac3_frames()[..1],
        "the first section's frames up to the switch"
    );

    // The host switches to the other family's bridge.
    bridge.reset();

    // Against a fresh bridge, not one that decoded the first section too and
    // got the same reset: a decoder history the reset failed to clear (the
    // overlap of the last block) would be in both.
    let back = pcm_of(&mut bridge, &again);
    let mut alone = new_bridge();
    assert_eq!(back.len(), 2, "the section after the switch decodes");
    assert_eq!(back, pcm_of(&mut alone, &again), "the section after");
    assert_eq!(
        description(&bridge),
        description(&alone),
        "the family's description, back"
    );
}
