//! The `push_packet` fuzz input, decoded once for the fuzz target
//! (`bridge-testkit/fuzz`) and for the tests that replay its checked-in seeds
//! in every plugin crate (`plugin-*/tests/fuzz_seeds.rs`), so the two cannot
//! drift apart.
//!
//! Input layout:
//!
//! ```text
//! byte 0      bit 0     transport: 0 raw, 1 IEC 61937
//!             bits 1-3  raw: the declared codec (`input_codec`), auto first;
//!                       IEC 61937: the burst data type, from DATA_TYPES
//!                       (with bit 7, which reaches past its first eight)
//!             bits 4-5  the DRC mode, from the bridge's own list
//!             bit 6     a host reset (a seek) halfway through the packets
//!             bit 7     IEC 61937: the high bit of the data type's index
//! bytes 1-2   packet size, little-endian; 0 hands the rest over as one
//! rest        the stream, cut into packets of that size
//! ```

use std::path::Path;
use std::sync::Mutex;

use abi_stable::std_types::{RSlice, RStr};
use bridge_api::{BridgeHostLogSink, RInputTransport, RLogLevel};

pub use crate::NewBridge;

const CODECS: [&str; 8] = [
    "auto", "eac3", "truehd", "dts", "iamf", "ac3", "mlp", "dtshd",
];

/// AC-3, E-AC-3, TrueHD in MAT, DTS types I/II/III and DTS-HD, one data type
/// no family takes (0x07), and IAMF's private one.
const DATA_TYPES: [u8; 9] = [0x01, 0x15, 0x16, 0x0B, 0x0C, 0x0D, 0x11, 0x07, 0x1D];

/// A log sink that drops everything: formatted as a host would get it, then
/// dropped, since stderr would slow the fuzzer down to nothing.
pub extern "C" fn discard_log(_level: RLogLevel, _target: RStr<'_>, _message: RStr<'_>) {}

/// Drive a fresh non-strict bridge from `new_bridge` as a host does, with
/// the input laid out as the module doc says: packets handed to
/// `push_packet`, and the stream description read back after each one.
pub fn drive(new_bridge: NewBridge, data: &[u8]) {
    let [mode, size_lo, size_hi, stream @ ..] = data else {
        return;
    };
    let selector = usize::from((mode >> 1) & 0x7);
    let (transport, data_type) = if mode & 1 == 0 {
        (RInputTransport::Raw, 0)
    } else {
        let index = selector | usize::from(mode >> 7) << 3;
        (
            RInputTransport::Iec61937,
            DATA_TYPES[index % DATA_TYPES.len()],
        )
    };
    let packet_size = match usize::from(u16::from_le_bytes([*size_lo, *size_hi])) {
        0 => stream.len().max(1),
        n => n,
    };

    let mut bridge = new_bridge(false);
    if transport == RInputTransport::Raw {
        bridge.configure(RStr::from("input_codec"), RStr::from(CODECS[selector]));
    }
    let drc_modes = bridge.supported_drc_modes();
    if !drc_modes.is_empty() {
        let drc = &drc_modes[usize::from((mode >> 4) & 0x3) % drc_modes.len()];
        bridge.set_drc_mode(drc.as_rstr());
    }

    let packets = stream.chunks(packet_size);
    let reset_at = if mode & 0x40 != 0 {
        packets.len() / 2
    } else {
        usize::MAX
    };
    for (index, packet) in packets.enumerate() {
        if index == reset_at {
            bridge.reset();
        }
        let result = bridge.push_packet(RSlice::from_slice(packet), transport, data_type);
        std::hint::black_box(&result);
        // What a host reads back after a packet: none of these is guarded.
        std::hint::black_box((
            bridge.is_ready(),
            bridge.has_objects(),
            bridge.source_family(),
            bridge.source_label(),
            bridge.fixed_channel_poses(),
            bridge.channel_tags(),
        ));
    }
}

/// The checked-in seeds of the `push_packet` target, from a plugin crate's
/// manifest directory.
pub fn seeds_dir(manifest_dir: &str) -> std::path::PathBuf {
    Path::new(manifest_dir).join("../bridge-testkit/fuzz/seeds/push_packet")
}

/// Puts the hook that was installed before back, however the replay ends.
struct RestoreHook(Option<Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync>>);

impl Drop for RestoreHook {
    fn drop(&mut self) {
        if let Some(previous) = self.0.take() {
            std::panic::set_hook(previous);
        }
    }
}

/// Replay every seed in `dir` through [`drive`] and panic, naming each seed
/// that panicked, if any did.
///
/// `push_packet` catches a panic and resets the pipeline, so the bridge
/// itself would hide one; a panic hook counts them instead, as the fuzzer's
/// abort-on-panic hook does. The hook is process-wide: call this from a test
/// binary holding no other test, so it sees no other test's panics.
pub fn replay_seeds(dir: &Path, new_bridge: NewBridge, set_log_sink: fn(BridgeHostLogSink)) {
    static PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    set_log_sink(discard_log);
    let mut seeds: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    seeds.sort();
    assert!(!seeds.is_empty(), "no seeds in {}", dir.display());
    let inputs: Vec<_> = seeds
        .iter()
        .map(|seed| std::fs::read(seed).unwrap())
        .collect();

    // The hook records, and the bridge's guard or the `catch_unwind` below
    // does the rest; a panic past both (an accessor the bridge does not
    // guard) is caught here and named after its seed.
    let previous = RestoreHook(Some(std::panic::take_hook()));
    std::panic::set_hook(Box::new(|info| {
        PANICS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(info.to_string());
    }));

    let mut failures = Vec::new();
    for (seed, input) in seeds.iter().zip(&inputs) {
        let unwound = std::panic::catch_unwind(|| drive(new_bridge, input)).is_err();
        let panics = std::mem::take(
            &mut *PANICS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        if unwound || !panics.is_empty() {
            failures.push(format!("{}: {}", seed.display(), panics.join("; ")));
        }
    }
    drop(previous);
    assert!(
        failures.is_empty(),
        "seeds that panicked:\n{}",
        failures.join("\n")
    );
}
