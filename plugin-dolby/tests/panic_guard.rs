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

/// Push `stream` raw in packets and count the frames it decodes.
#[allow(dead_code)]
fn decoded_frames(bridge: &mut Bridge, stream: &[u8]) -> usize {
    stream
        .chunks(4096)
        .map(|packet| {
            let result = push(bridge, packet, RInputTransport::Raw, 0);
            assert!(result.error_message.is_empty(), "{}", result.error_message);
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
    assert!(decoded_frames(&mut bridge, EAC3) > 0);
}

/// Over IEC 61937 too: the guard is around the whole of `push_packet`.
#[test]
fn a_panic_in_the_iec61937_eac3_path_is_a_reset() {
    let mut bridge = Bridge::new(false);
    let size = ((usize::from(EAC3[2] & 0x07) << 8) | usize::from(EAC3[3])) * 2 + 2;
    let mut burst = ((size * 8) as u16).to_le_bytes().to_vec();
    burst.extend_from_slice(&EAC3[..size]);
    assert_panic_is_caught(
        &mut bridge,
        "E-AC-3 IEC 61937",
        &burst,
        RInputTransport::Iec61937,
        0x15,
    );
}

/// TrueHD has no small fixture here: the panic is caught, and the bridge
/// takes the next packet without one.
#[test]
fn a_panic_in_the_truehd_path_is_a_reset() {
    let mut bridge = Bridge::new(false);
    assert!(bridge.configure("input_codec".into(), "truehd".into()));
    let packet = [0x00, 0x00, 0x00, 0x00, 0xF8, 0x72, 0x6F, 0xBA, 0, 0, 0, 0];
    assert_panic_is_caught(&mut bridge, "TrueHD", &packet, RInputTransport::Raw, 0);
    let after = push(&mut bridge, &packet, RInputTransport::Raw, 0);
    assert!(
        !after.error_message.contains("panic"),
        "{}",
        after.error_message
    );
}
