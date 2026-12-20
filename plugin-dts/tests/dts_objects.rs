//! DTS streams that carry objects, from the local corpus when its variables
//! point at it: what the plugin presents for them, and that their positions
//! follow the stream.
//!
//! Moved from the combined bridge's `dts_object_only_tests` and
//! `dts_object_motion_tests` (`bridge/src/bridge.rs`). These tests skip
//! themselves when their variable is unset, so a green run proves nothing by
//! itself: run them with the corpus present (docs/dtsx-review-and-process.md,
//! "Corpus tests").

use abi_stable::std_types::RSlice;
use bridge_api::{FormatBridgeBox, RInputTransport};

fn new_bridge() -> FormatBridgeBox {
    harletty_dts_bridge::new_bridge(false)
}

/// The object-only variant on a 5.1 bed presents six labeled bed channels
/// plus one object channel, with a position on the object.
#[test]
fn object_only_stream_presents_5_1_plus_one_object() {
    let Some(path) = std::env::var("HARLETTY_ALT_51_CORPUS")
        .ok()
        .filter(|p| std::path::Path::new(p).is_file())
    else {
        eprintln!("skipping: HARLETTY_ALT_51_CORPUS is not set to a readable file");
        return;
    };
    let bytes = std::fs::read(&path).expect("read corpus");
    let bytes = &bytes[..bytes.len().min(4_000_000)];
    let mut bridge = new_bridge();
    assert!(bridge.configure("input_codec".into(), "dts".into()));
    let result = bridge.push_packet(RSlice::from_slice(bytes), RInputTransport::Raw, 0);
    assert!(result.error_message.is_empty(), "{}", result.error_message);
    assert!(
        bridge.has_objects(),
        "the object-only variant declares its object"
    );
    use bridge_api::RChannelLabel::*;
    let frame = result
        .frames
        .iter()
        .find(|frame| frame.metadata.iter().any(|m| m.name_updates.len() == 1))
        .expect("no object declaration");
    assert_eq!(frame.channel_count, 7);
    assert_eq!(
        frame.channel_labels.as_slice(),
        &[C, L, R, Ls, Rs, LFE, Object]
    );
    let metadata = frame
        .metadata
        .iter()
        .find(|m| m.name_updates.len() == 1)
        .unwrap();
    assert_eq!(metadata.events.len(), 1);
    assert!(metadata.events[0].has_pos && metadata.events[0].pos[2] > 0.0);
    assert!(result.frames.len() > 100, "corpus was not exercised");
}

/// A D3 stream with moving objects must produce position events whose
/// coordinates change over time: the bridge follows the per-frame
/// metadata rather than freezing the first position.
#[test]
fn d3_object_positions_follow_the_stream() {
    let Some(path) = std::env::var("HARLETTY_D3_MOTION_CORPUS")
        .ok()
        .filter(|p| std::path::Path::new(p).is_file())
    else {
        eprintln!("skipping: HARLETTY_D3_MOTION_CORPUS is not set to a readable file");
        return;
    };
    let bytes = std::fs::read(&path).expect("read corpus");
    let bytes = &bytes[..bytes.len().min(8_000_000)];
    let mut bridge = new_bridge();
    assert!(bridge.configure("input_codec".into(), "dts".into()));
    let mut positions: std::collections::BTreeMap<u32, Vec<[i64; 3]>> = Default::default();
    let mut frames = 0usize;
    // At most 31 pushes of 256 KiB; each push's frames are what it returns.
    for chunk in bytes.chunks(256 * 1024) {
        let result = bridge.push_packet(RSlice::from_slice(chunk), RInputTransport::Raw, 0);
        assert!(result.error_message.is_empty(), "{}", result.error_message);
        for frame in result.frames.iter() {
            frames += 1;
            for metadata in frame.metadata.iter() {
                for event in metadata.events.iter() {
                    let quantised =
                        [event.pos[0], event.pos[1], event.pos[2]].map(|v| (v * 1000.0) as i64);
                    let list = positions.entry(event.id).or_default();
                    if list.last() != Some(&quantised) {
                        list.push(quantised);
                    }
                }
            }
        }
    }
    assert!(frames > 100, "corpus was not exercised ({frames} frames)");
    assert!(bridge.has_objects());
    let moving = positions.values().filter(|list| list.len() > 3).count();
    eprintln!(
        "frames={frames} objects={} distinct positions per object={:?}",
        positions.len(),
        positions.values().map(Vec::len).collect::<Vec<_>>()
    );
    assert!(
        moving >= 2,
        "at least two objects must change position: {positions:?}"
    );
}
