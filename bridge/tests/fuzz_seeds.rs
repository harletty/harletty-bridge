//! Every checked-in seed of the `push_packet` fuzz target, replayed the way
//! the target drives the bridge, under an ordinary `cargo test`: a crash the
//! weekly fuzz run found and that was kept as a seed then fails the test
//! suite of every change, not only the next fuzz run.
//!
//! `push_packet` catches a panic and resets the pipeline, so the bridge
//! itself would hide one here; a panic hook counts them instead, as the
//! fuzzer's abort-on-panic hook does.
//!
//! The input layout is the one `fuzz/fuzz_targets/push_packet.rs` documents;
//! keep `CODECS`, `DATA_TYPES` and the decoding below in step with it.

use std::path::Path;
use std::sync::Mutex;

use abi_stable::std_types::{RSlice, RStr};
use bridge_api::{RInputTransport, RLogLevel};

const CODECS: [&str; 8] = [
    "auto", "eac3", "truehd", "dts", "iamf", "ac3", "mlp", "dtshd",
];

const DATA_TYPES: [u8; 9] = [0x01, 0x15, 0x16, 0x0B, 0x0C, 0x0D, 0x11, 0x07, 0x1D];

extern "C" fn discard_log(_level: RLogLevel, _target: RStr<'_>, _message: RStr<'_>) {}

/// The `push_packet` fuzz target's body, without libfuzzer.
fn replay(data: &[u8]) {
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

    let mut bridge = harletty_bridge::new_bridge(false);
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

/// Puts the hook that was installed before back, however the test ends.
struct RestoreHook(Option<Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync>>);

impl Drop for RestoreHook {
    fn drop(&mut self) {
        if let Some(previous) = self.0.take() {
            std::panic::set_hook(previous);
        }
    }
}

#[test]
fn every_push_packet_seed_replays_without_a_panic() {
    static PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    harletty_bridge::set_log_sink(discard_log);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/push_packet");
    let mut seeds: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    seeds.sort();
    assert!(!seeds.is_empty(), "no seeds in {}", dir.display());
    let inputs: Vec<_> = seeds
        .iter()
        .map(|seed| std::fs::read(seed).unwrap())
        .collect();

    // The only test in this binary, so the process-wide hook sees no other
    // test's panics. It records, and the bridge's guard or the
    // `catch_unwind` below does the rest; a panic past both (an accessor
    // the bridge does not guard) is caught here and named after its seed.
    let previous = RestoreHook(Some(std::panic::take_hook()));
    std::panic::set_hook(Box::new(|info| {
        PANICS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(info.to_string());
    }));

    let mut failures = Vec::new();
    for (seed, input) in seeds.iter().zip(&inputs) {
        let unwound = std::panic::catch_unwind(|| replay(input)).is_err();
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
