//! The DTS plugin over the raw transport: the sync words it locks a stream
//! on, and, from the local corpus when its variables point at it, what each
//! kind of DTS stream comes out as.
//!
//! Moved from the combined bridge's `raw_transport_tests`
//! (`bridge/src/bridge.rs`). The corpus-gated tests skip themselves when their
//! variable is unset, so a green run proves nothing by itself: run them with
//! the corpus present (docs/dtsx-review-and-process.md, "Corpus tests").

use std::io::Read;

use abi_stable::std_types::RSlice;
use bridge_api::{FormatBridge, FormatBridgeBox, RChannelLabel, RInputTransport, RPushResult};
use bridge_common::family::{FamilyPipeline, PluginBridge};
use bridge_common::plugin::Plugin;
use bridge_family_dts::{DtsCodec, DtsPipeline};

fn read_prefix(path: &str, bytes: u64) -> Option<Vec<u8>> {
    let mut input = std::fs::File::open(path).ok()?;
    let mut prefix = Vec::with_capacity(bytes as usize);
    input.by_ref().take(bytes).read_to_end(&mut prefix).ok()?;
    Some(prefix)
}

fn corpus_path(variable: &str) -> Option<String> {
    let path = std::env::var(variable).ok()?;
    std::path::Path::new(&path).is_file().then_some(path)
}

fn new_bridge() -> FormatBridgeBox {
    harletty_dts_bridge::new_bridge(false)
}

fn push_raw(bridge: &mut FormatBridgeBox, data: &[u8]) -> RPushResult {
    bridge.push_packet(RSlice::from_slice(data), RInputTransport::Raw, 0)
}

/// The sync words a raw packet locks the stream on. The combined bridge
/// sniffed them across every family (`sniff_raw_codec`); the plugin's own
/// sniff is the family's.
#[test]
fn sniff_detects_dts_syncwords() {
    // Core syncword 0x7FFE8001.
    assert_eq!(
        DtsPipeline::sniff(&[0x7F, 0xFE, 0x80, 0x01]),
        Some(DtsCodec::Dts)
    );
    // Extension substream syncword 0x64582025.
    assert_eq!(
        DtsPipeline::sniff(&[0x64, 0x58, 0x20, 0x25]),
        Some(DtsCodec::Dts)
    );
}

// End-to-end: feed a raw DTS-HD MA stream carrying Auro-3D through the
// bridge and check it comes out unfolded into the Auro layout. Skips when
// the (uncommitted) corpus is absent.
//
// The one test here on `PluginBridge` rather than the plugin's boxed
// bridge: it reads how many samples went in (`shared().total_samples`),
// which the host interface does not expose. It is the bridge the plugin's
// `new_bridge` boxes (`bridge_common::plugin::create_bridge`).
#[test]
fn dts_hd_auro_carrier_unfolds_into_its_layout() {
    let Some(dts) = corpus_path("HARLETTY_AURO_DTS_CORPUS") else {
        eprintln!("skipping: HARLETTY_AURO_DTS_CORPUS is not set to a readable file");
        return;
    };
    let bytes = std::fs::read(dts).unwrap();
    let mut bridge = PluginBridge::<<harletty_dts_bridge::Dts as Plugin>::Family>::new(false);
    let mut frames = Vec::new();
    for chunk in bytes.chunks(16 * 1024) {
        let result = bridge.push_packet(RSlice::from_slice(chunk), RInputTransport::Raw, 0);
        assert!(result.error_message.is_empty(), "{}", result.error_message);
        frames.extend(result.frames.into_iter());
    }
    assert_eq!(
        bridge.source_family().as_str(),
        "auro",
        "the carrier was not confirmed"
    );
    assert!(!bridge.has_objects(), "Auro is fixed channels, not objects");
    assert_eq!(bridge.source_family().as_str(), "auro");
    assert!(
        bridge
            .source_label()
            .as_str()
            .starts_with("DTS-HD MA + Auro-3D"),
        "label {}",
        bridge.source_label()
    );
    // Every frame that came out is the unfolded layout: the carrier was
    // held back until the verdict, never emitted as 7.1.
    let channels = frames[0].channel_count;
    assert!(
        channels > 8,
        "expected more than the carrier's channels, got {channels}"
    );
    assert!(frames.iter().all(|f| f.channel_count == channels));
    let labels = &frames[0].channel_labels;
    assert!(
        labels.contains(&RChannelLabel::Lh) && labels.contains(&RChannelLabel::Rhs),
        "the height layer is the height tier, not the top one: {labels:?}"
    );
    // The bridge declares where Auro puts every one of them.
    let poses = bridge.fixed_channel_poses();
    let lhs = poses
        .iter()
        .find(|p| p.label == RChannelLabel::Lhs)
        .expect("Lhs is declared");
    assert_eq!((lhs.azimuth_deg, lhs.elevation_deg), (-110.0, 30.0));
    assert!(
        poses.iter().all(|p| labels.contains(&p.label)),
        "declared poses name only channels of the frame"
    );
    // Output is one block behind input, and no more.
    let emitted: u64 = frames.iter().map(|f| u64::from(f.sample_count)).sum();
    assert!(
        bridge.shared().total_samples - emitted <= 4096,
        "{} held back",
        bridge.shared().total_samples - emitted
    );
    eprintln!(
        "{} frames, {} channels, {emitted}/{} samples out",
        frames.len(),
        channels,
        bridge.shared().total_samples
    );
}

#[test]
fn dts_raw_transport_emits_bed_frames() {
    let Some(dts) = corpus_path("HARLETTY_DTS_CORE_CORPUS") else {
        eprintln!("skipping: HARLETTY_DTS_CORE_CORPUS is not set to a readable file");
        return;
    };
    let bytes = std::fs::read(dts).unwrap();
    let mut bridge = new_bridge();
    let result = push_raw(&mut bridge, &bytes);
    assert!(result.error_message.is_empty(), "{}", result.error_message);
    assert!(!result.frames.is_empty(), "no frames decoded");
    // DTS core is plain channel-based audio, not objects: it reports
    // non-spatial and lets the host's channel-render mode place/virtualise
    // the bed (same as AC-3).
    assert!(!bridge.has_objects());
    assert!(bridge.is_ready());

    let f = &result.frames[0];
    assert_eq!(f.channel_count, 6, "expected 5.1 bed");
    assert_eq!(f.sampling_frequency, 48_000);
    // DCA primary order for 3F2R is C,L,R,Ls,Rs then LFE.
    use RChannelLabel::*;
    let labels: Vec<_> = f.channel_labels.iter().copied().collect();
    assert_eq!(labels, vec![C, L, R, Ls, Rs, LFE]);
}

// End-to-end lossy carrier (DTS-HD HRA + DTS:X): the core + XXCH bed and
// the height quartet come out as the same fixed 7.1.4 shape as a
// lossless carrier's, named for what it is.
#[test]
fn lossy_carrier_raw_transport_emits_labeled_7_1_4_channels() {
    let Some(dump) = corpus_path("HARLETTY_LOSSY_X_CORPUS") else {
        eprintln!("skipping: HARLETTY_LOSSY_X_CORPUS is not set to a readable file");
        return;
    };
    let bytes = std::fs::read(dump).unwrap();
    let chunk = &bytes[..bytes.len().min(2_000_000)];
    let mut bridge = new_bridge();
    bridge.configure("input_codec".into(), "dts".into());
    let result = push_raw(&mut bridge, chunk);
    assert!(result.error_message.is_empty(), "{}", result.error_message);
    assert!(!result.frames.is_empty(), "no HD frames decoded");
    assert!(!bridge.has_objects());
    assert_eq!(bridge.source_family().as_str(), "dts");
    assert_eq!(bridge.source_label().as_str(), "DTS-HD HRA + DTS:X 7.1.4");
    let f = result
        .frames
        .iter()
        .find(|f| f.channel_count == 12)
        .expect("expected a 12-channel 7.1.4 frame");
    assert_eq!(f.sampling_frequency, 48_000);
    use RChannelLabel::*;
    let labels: Vec<_> = f.channel_labels.iter().copied().collect();
    assert_eq!(
        labels,
        vec![C, L, R, Ls, Rs, LFE, Lb, Rb, Tfl, Tfr, Tbl, Tbr]
    );
    // Every frame after the lock has the full shape: the extension
    // decodes on every frame, no dropout.
    let first = result
        .frames
        .iter()
        .position(|f| f.channel_count == 12)
        .unwrap();
    assert!(result.frames[first..].iter().all(|f| f.channel_count == 12));
}

// End-to-end DTS-HD MA: feed the raw 7.1 dump and check it emits 8-channel
// lossless bed frames. Skips when the (uncommitted) dump is absent.
#[test]
fn dtshd_raw_transport_emits_labeled_7_1_4_channels() {
    let Some(dump) = corpus_path("HARLETTY_DTSX_STANDARD_CORPUS") else {
        eprintln!("skipping: HARLETTY_DTSX_STANDARD_CORPUS is not set to a readable file");
        return;
    };
    // Feed ~2 MB — enough for many frames past the silent intro.
    let bytes = std::fs::read(dump).unwrap();
    let chunk = &bytes[..bytes.len().min(2_000_000)];
    let mut bridge = new_bridge();
    bridge.configure("input_codec".into(), "dts".into());
    let result = push_raw(&mut bridge, chunk);
    assert!(result.error_message.is_empty(), "{}", result.error_message);
    assert!(!result.frames.is_empty(), "no HD frames decoded");
    // A DTS:X fixed 7.1.4 presentation is twelve labeled fixed channels —
    // no dynamic objects, no fabricated metadata: the renderer decides
    // placement (docs/channel-object-contract.md).
    assert!(!bridge.has_objects());

    // Once the XLL-X quartet locks, frames carry the fixed 7.1.4 shape.
    let f = result
        .frames
        .iter()
        .find(|f| f.channel_count == 12)
        .expect("expected a 12-channel 7.1.4 frame");
    assert_eq!(f.sampling_frequency, 48_000);
    assert!(
        f.metadata.is_empty(),
        "fixed presentation must carry no metadata"
    );
    use RChannelLabel::*;
    let labels: Vec<_> = f.channel_labels.iter().copied().collect();
    // Active speakers ascending (C,L,R,Ls,Rs,LFE,Lsr,Rsr) + the height quartet.
    assert_eq!(
        labels,
        vec![C, L, R, Ls, Rs, LFE, Lb, Rb, Tfl, Tfr, Tbl, Tbr]
    );
}

/// `HARLETTY_D0_CORPUS` is a five-feed D0 stream over a 7.1 bed; the
/// object-only form on a 5.1 bed is `dts_objects.rs`'s.
#[test]
fn alternate_profiles_emit_automatic_presentations() {
    let Some(d0_path) = corpus_path("HARLETTY_D0_CORPUS") else {
        eprintln!("skipping: HARLETTY_D0_CORPUS is not set to a readable file");
        return;
    };
    let Some(bytes) = read_prefix(&d0_path, 2_000_000) else {
        eprintln!("skipping: D0 corpus could not be read");
        return;
    };
    let mut bridge = new_bridge();
    assert!(bridge.configure("input_codec".into(), "dts".into()));
    let result = push_raw(&mut bridge, &bytes);
    assert!(result.error_message.is_empty(), "{}", result.error_message);
    assert!(bridge.has_objects(), "D0 declares its single object");
    use RChannelLabel::*;
    let frame = result
        .frames
        .iter()
        .find(|frame| frame.metadata.iter().any(|m| m.name_updates.len() == 1))
        .expect("no D0 object declaration");
    assert_eq!(frame.channel_count, 8 + 5);
    assert_eq!(
        &frame.channel_labels.as_slice()[8..],
        &[Tfl, Tfr, Tbl, Tbr, Object],
        "D0 carries the four fixed heights, then its object: no fixed centre height"
    );
    let metadata = frame
        .metadata
        .iter()
        .find(|m| m.name_updates.len() == 1)
        .expect("no D0 name declaration");
    assert_eq!(metadata.object_channels.len(), 1);
    assert_eq!(metadata.object_channels[0].channel, 12);
    assert_eq!(metadata.events.len(), 1);
    assert!(
        metadata.events[0].has_pos,
        "the object announces a position"
    );

    let Some(d1_path) = corpus_path("HARLETTY_D1_CORPUS") else {
        eprintln!("skipping: HARLETTY_D1_CORPUS is not set to a readable file");
        return;
    };
    let Some(bytes) = read_prefix(&d1_path, 2_000_000) else {
        eprintln!("skipping: D1 corpus could not be read");
        return;
    };
    let mut bridge = new_bridge();
    assert!(bridge.configure("input_codec".into(), "dts".into()));
    let result = push_raw(&mut bridge, &bytes);
    assert!(result.error_message.is_empty(), "{}", result.error_message);
    assert!(bridge.has_objects(), "D1 declares its two objects");

    let frame = result
        .frames
        .iter()
        .find(|frame| {
            [Tfl, Tfr, Tbl, Tbr]
                .iter()
                .all(|label| frame.channel_labels.contains(label))
                && frame
                    .channel_labels
                    .iter()
                    .filter(|&&label| label == Object)
                    .count()
                    == 2
        })
        .expect("no D1 presentation with four heights and two objects");
    assert_eq!(frame.channel_count, 8 + 6);
    assert!(
        !frame.channel_labels.contains(&Lw),
        "D1 carries no wide channels; its first two feeds are objects"
    );

    let Some(d3_path) = corpus_path("HARLETTY_D3_CORPUS") else {
        eprintln!("skipping: HARLETTY_D3_CORPUS is not set to a readable file");
        return;
    };
    let Some(bytes) = read_prefix(&d3_path, 2_000_000) else {
        eprintln!("skipping D3: alternate-extension corpus not present: {d3_path}");
        return;
    };
    let mut bridge = new_bridge();
    assert!(bridge.configure("input_codec".into(), "dts".into()));
    let result = push_raw(&mut bridge, &bytes);
    assert!(result.error_message.is_empty(), "{}", result.error_message);
    assert!(bridge.has_objects(), "D3 must expose object channels");

    let frame = result
        .frames
        .iter()
        .find(|frame| {
            frame
                .channel_labels
                .iter()
                .filter(|&&label| label == Object)
                .count()
                == 4
                && frame
                    .metadata
                    .iter()
                    .any(|metadata| metadata.name_updates.len() == 4)
        })
        .expect("no D3 object declaration");
    assert_eq!(frame.channel_count, 16);
    assert!(
        [Tfl, Tfr, Tbl, Tbr]
            .iter()
            .all(|label| frame.channel_labels.contains(label)),
        "the last four D3 feeds are the fixed heights"
    );
    let metadata = frame
        .metadata
        .iter()
        .find(|metadata| metadata.name_updates.len() == 4)
        .expect("no D3 name declaration");
    for source in 0..4 {
        assert_eq!(
            metadata.name_updates[source].name.as_str(),
            format!("X{source}")
        );
    }
    assert_eq!(
        metadata.events.len(),
        4,
        "every object announces a position"
    );
    assert!(metadata.events.iter().all(|event| event.has_pos));
}

/// Local-only end-to-end check: decode a real DTS (DTS-HD MA / DTS:X) stream
/// through the bridge's raw path and confirm it emits a non-silent
/// multichannel bed. Skips when the corpus is absent.
///
/// The combined bridge's version read a fixed path under `/tmp`, which was
/// never set up and so never ran, and dumped its PCM there for a manual
/// comparison with ffmpeg. Here the stream is the DTS:X corpus stream the
/// other tests read, through its variable; the dump is gone, and the peak is
/// taken as the frames come instead of over a buffer of the whole stream.
#[test]
fn dts_decodes_nonsilent_bed() {
    let Some(path) = corpus_path("HARLETTY_DTSX_STANDARD_CORPUS") else {
        eprintln!("skipping: HARLETTY_DTSX_STANDARD_CORPUS is not set to a readable file");
        return;
    };
    // The opening of the stream, as its siblings take: a full-length stream
    // would make this test minutes long.
    let bytes = read_prefix(&path, 2_000_000).unwrap();

    let mut bridge = new_bridge();
    let mut peak = 0.0f32;
    let mut channels = 0u32;
    let mut frames = 0u64;
    let mut labels = String::new();
    for chunk in bytes.chunks(4096) {
        let r = push_raw(&mut bridge, chunk);
        for f in r.frames.iter() {
            frames += 1;
            channels = f.channel_count;
            if labels.is_empty() {
                labels = format!("{:?}", f.channel_labels);
            }
            for &s in f.pcm.iter() {
                peak = peak.max((s as f32 / 8_388_608.0).abs());
            }
        }
    }
    eprintln!("dts labels: {labels}");

    assert!(frames > 0, "no frames decoded from the DTS stream");
    assert!(channels >= 6, "expected >= 5.1, got {channels} channels");
    assert!(peak > 1e-4, "decoded DTS bed is silent (peak={peak})");
    eprintln!("dts decoded {frames} frames, {channels} ch, peak={peak:.4}");
}
