//! A decoder panic in the DTS family is caught by the plugin's bridge: the
//! pipeline is reset, the host plays on (a strict host gets the panic as an
//! error too), and the stream decodes after it. The panic comes from
//! `bridge_testkit::panicking`, the family itself panicking once its decode
//! has run, as a panic inside a decoder would leave it. Moved from the
//! combined bridge's `panic_guard_tests`, which injected it in the router.

use abi_stable::std_types::RSlice;
use bridge_api::{FormatBridge, RInputTransport, RPushResult};
use bridge_common::family::PluginBridge;
use bridge_testkit::panicking::{self, Panicking};

type Bridge = PluginBridge<Panicking<bridge_family_dts::DtsPipeline>>;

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

const DTS: &[u8] = include_bytes!("../../harletty/tests/fixtures/dts_core_tone_10f.dts");

#[test]
fn a_panic_in_the_dts_path_is_a_reset_and_the_stream_decodes_after_it() {
    let mut bridge = Bridge::new(false);
    assert_panic_is_caught(&mut bridge, "DTS", DTS, RInputTransport::Raw, 0);
    assert!(decoded_frames(&mut bridge, DTS) > 0);
}

/// The fixture's core frames: 10 of the same size.
const DTS_FRAME: usize = DTS.len() / 10;

/// Over IEC 61937 too: the guard is around the whole of `push_packet`, and
/// the bursts after the panic decode without another reset.
#[test]
fn a_panic_in_the_iec61937_dts_path_is_a_reset_and_the_stream_decodes_after_it() {
    let mut bridge = Bridge::new(false);
    // DTS type I: the frame goes in as it is.
    let mut bursts = DTS.chunks_exact(DTS_FRAME);
    assert_panic_is_caught(
        &mut bridge,
        "DTS IEC 61937",
        bursts.next().unwrap(),
        RInputTransport::Iec61937,
        0x0B,
    );
    let frames: usize = bursts
        .map(|burst| {
            let result = push(&mut bridge, burst, RInputTransport::Iec61937, 0x0B);
            assert_recovered("a DTS burst after the panic", &result);
            result.frames.len()
        })
        .sum();
    assert!(frames > 0);
}

/// Strict mode gets the panic as an error as well, as it does every other
/// decode failure.
#[test]
fn a_strict_bridge_reports_the_panic_as_an_error() {
    let mut bridge = Bridge::new(true);
    panicking::arm();
    let result = push(&mut bridge, DTS, RInputTransport::Raw, 0);
    assert!(result.did_reset);
    assert!(
        result.error_message.contains("injected panic"),
        "{:?}",
        result.error_message
    );
}
