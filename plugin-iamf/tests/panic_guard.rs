//! A decoder panic in the IAMF family is caught by the plugin's bridge: the
//! pipeline is reset, the host plays on (a strict host gets the panic as an
//! error too), and the stream decodes after it. The panic comes from
//! `bridge_testkit::panicking`, the family itself panicking once its decode
//! has run, as a panic inside a decoder would leave it. Moved from the
//! combined bridge's `panic_guard_tests`, which injected it in the router.

use abi_stable::std_types::RSlice;
use bridge_api::{FormatBridge, RInputTransport, RPushResult};
use bridge_common::family::PluginBridge;
use bridge_testkit::panicking::{self, Panicking};

type Bridge = PluginBridge<Panicking<bridge_family_iamf::IamfPipeline>>;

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

/// Push `stream` raw in packets and count the frames it decodes.
#[allow(dead_code)]
fn decoded_frames(bridge: &mut Bridge, stream: &[u8]) -> usize {
    stream
        .chunks(4096)
        .map(|packet| {
            let result = push(bridge, packet, RInputTransport::Raw, 0);
            assert_recovered("a push after the panic", &result);
            result.frames.len()
        })
        .sum()
}

/// No IAMF stream is checked in: a sequence header is enough to reach the
/// family. The panic is caught, and the bridge takes the next packet
/// without one.
#[test]
fn a_panic_in_the_iamf_path_is_a_reset() {
    let mut bridge = Bridge::new(false);
    assert!(bridge.configure("input_codec".into(), "iamf".into()));
    let header = [0xF8, 0x06, b'i', b'a', b'm', b'f', 0x00, 0x00];
    assert_panic_is_caught(&mut bridge, "IAMF", &header, RInputTransport::Raw, 0);
    let after = push(&mut bridge, &header, RInputTransport::Raw, 0);
    assert_recovered("IAMF", &after);
}
