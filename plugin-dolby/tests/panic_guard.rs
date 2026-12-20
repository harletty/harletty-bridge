//! A decoder panic in the Dolby family is caught by the plugin's bridge: the
//! pipeline is reset, the host plays on (a strict host gets the panic as an
//! error too), and the stream decodes after it. The panic comes from
//! `bridge_testkit::panicking`, the family itself panicking once its decode
//! has run, as a panic inside a decoder would leave it. Moved from the
//! combined bridge's `panic_guard_tests`, which injected it in the router.

use abi_stable::std_types::RSlice;
use bridge_api::{FormatBridge, RInputTransport, RPushResult};
use bridge_common::family::PluginBridge;
use bridge_testkit::panicking::{self, Panicking};

type Bridge = PluginBridge<Panicking<bridge_family_dolby::DolbyPipeline>>;

fn push(
    bridge: &mut Bridge,
    data: &[u8],
    transport: RInputTransport,
    data_type: u8,
) -> RPushResult {
    bridge.push_packet(RSlice::from_slice(data), transport, data_type)
}

/// What a caught panic comes back as from a non-strict bridge, the kind
/// every host creates: the pipeline reset, nothing handed out, no error. A
/// panic still armed would mean the push never reached the family.
fn assert_caught(what: &str, result: &RPushResult) {
    assert!(!panicking::is_armed(), "{what}: the family was not reached");
    assert!(result.did_reset, "{what}: the pipeline is reset");
    assert!(result.frames.is_empty(), "{what}: nothing handed out");
    assert!(
        result.error_message.is_empty(),
        "{what}: a reset rather than an error, got {:?}",
        result.error_message
    );
}

/// What a push after the caught panic must come back as: no second reset
/// (a decoder still panicking would reset the pipeline again, which a
/// non-strict bridge reports with an empty error), and no error.
fn assert_recovered(what: &str, result: &RPushResult) {
    assert!(!result.did_reset, "{what}: the pipeline was reset again");
    assert!(
        result.error_message.is_empty(),
        "{what}: {:?}",
        result.error_message
    );
}

/// Arm a panic, push `packet`: the panic comes back as a reset, not
/// through the FFI boundary.
fn assert_panic_is_caught(
    bridge: &mut Bridge,
    what: &str,
    packet: &[u8],
    transport: RInputTransport,
    data_type: u8,
) {
    panicking::arm();
    let result = push(bridge, packet, transport, data_type);
    assert_caught(what, &result);
}

/// Push `stream` raw in packets of `packet` bytes and count the frames it
/// decodes.
fn decoded_frames(bridge: &mut Bridge, stream: &[u8], packet: usize) -> usize {
    stream
        .chunks(packet)
        .map(|packet| {
            let result = push(bridge, packet, RInputTransport::Raw, 0);
            assert_recovered("a push after the panic", &result);
            result.frames.len()
        })
        .sum()
}

const EAC3: &[u8] = include_bytes!("../../harletty/tests/fixtures/joc_atmos_1s.eac3");

#[test]
fn a_panic_in_the_eac3_path_is_a_reset_and_the_stream_decodes_after_it() {
    let mut bridge = Bridge::new(false);
    assert_panic_is_caught(
        &mut bridge,
        "E-AC-3",
        &EAC3[..8192],
        RInputTransport::Raw,
        0,
    );
    assert!(decoded_frames(&mut bridge, EAC3, 4096) > 0);
}

/// The IEC 61937 payloads of `stream`, one E-AC-3 frame each: its 16-bit
/// length in bits, then the frame.
fn eac3_bursts(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut bursts = Vec::new();
    let mut at = 0;
    while at + 4 <= stream.len() {
        let size =
            ((usize::from(stream[at + 2] & 0x07) << 8) | usize::from(stream[at + 3])) * 2 + 2;
        let Some(frame) = stream.get(at..at + size) else {
            break;
        };
        let mut burst = ((size * 8) as u16).to_le_bytes().to_vec();
        burst.extend_from_slice(frame);
        bursts.push(burst);
        at += size;
    }
    bursts
}

/// Over IEC 61937 too: the guard is around the whole of `push_packet`, and
/// the bursts after the panic decode without another reset.
#[test]
fn a_panic_in_the_iec61937_eac3_path_is_a_reset_and_the_stream_decodes_after_it() {
    let mut bridge = Bridge::new(false);
    let bursts = eac3_bursts(EAC3);
    assert!(bursts.len() > 8, "{} bursts", bursts.len());
    assert_panic_is_caught(
        &mut bridge,
        "E-AC-3 IEC 61937",
        &bursts[0],
        RInputTransport::Iec61937,
        0x15,
    );
    let frames: usize = bursts[1..]
        .iter()
        .map(|burst| {
            let result = push(&mut bridge, burst, RInputTransport::Iec61937, 0x15);
            assert_recovered("an E-AC-3 burst after the panic", &result);
            result.frames.len()
        })
        .sum();
    assert!(frames > 0);
}

/// The `truehd` crate's example stream: a timestamp, an access unit with a
/// major sync and one after it. The panic is caught on it, and the same
/// stream pushed again from its start decodes both access units, without
/// another reset.
#[test]
fn a_panic_in_the_truehd_path_is_a_reset_and_the_stream_decodes_after_it() {
    let stream = truehd::process::EXAMPLE_DATA;
    let mut bridge = Bridge::new(false);
    assert!(bridge.configure("input_codec".into(), "truehd".into()));
    assert_panic_is_caught(&mut bridge, "TrueHD", stream, RInputTransport::Raw, 0);
    assert_eq!(decoded_frames(&mut bridge, stream, 16), 2);
}
