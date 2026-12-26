//! The Dolby plugin decodes a stream of its family exactly as the combined
//! bridge (`bridge/`, the router over every family) did: the same frames,
//! field for field, and the same stream description after every push. Raw
//! and IEC 61937, from the fixtures in the repository.
//!
//! The combined bridge is gone from this comparison: what it gave is frozen
//! below, computed by running it (`harletty_bridge::new_bridge(false)`, the
//! default `dolby` + `dts` build, bit-identical to origin/main) over the same
//! packets before its removal. With the combined bridge gone they cannot be
//! computed again: after a deliberate change to what the decoder hands out,
//! take the new values from this plugin and say why in the commit.
//!
//! E-AC-3 PCM is a property of the target, not only of the source: the QMF
//! has its own NEON path on aarch64, which decodes this fixture to other,
//! equally correct bytes (`harletty/tests/golden.rs`). Its digests were taken
//! on x86_64 and are asserted there; elsewhere the frame counts are. TrueHD
//! (an integer decoder) is asserted everywhere.

use abi_stable::std_types::RSlice;
use bridge_api::{FormatBridge, RDecodedFrame, RInputTransport};

const EAC3: &[u8] = include_bytes!("../../harletty/tests/fixtures/joc_atmos_1s.eac3");

/// FNV-1a over everything a host reads.
#[derive(Default)]
struct Digest(u64);

impl Digest {
    fn write(&mut self, bytes: &[u8]) {
        if self.0 == 0 {
            self.0 = 0xcbf2_9ce4_8422_2325;
        }
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn frame(&mut self, frame: &RDecodedFrame) {
        self.write(&frame.sampling_frequency.to_le_bytes());
        self.write(&frame.sample_count.to_le_bytes());
        self.write(&frame.channel_count.to_le_bytes());
        for sample in frame.pcm.iter() {
            self.write(&sample.to_le_bytes());
        }
        for label in frame.channel_labels.iter() {
            self.write(&[*label as u8]);
        }
        self.write(&frame.drc_gain.to_le_bytes());
        self.write(&frame.drc_ramp_duration.to_le_bytes());
        self.write(&[
            u8::from(frame.is_new_segment),
            frame.dialogue_level.into_option().map_or(0x80, |l| l as u8),
        ]);
        for metadata in frame.metadata.iter() {
            self.write(&metadata.sample_pos.to_le_bytes());
            self.write(&metadata.ramp_duration.to_le_bytes());
            for event in metadata.events.iter() {
                self.write(&event.id.to_le_bytes());
                self.write(&event.sample_pos.to_le_bytes());
                self.write(&[u8::from(event.has_pos), event.gain_db as u8]);
                for axis in event.pos.iter().chain(event.size.iter()) {
                    self.write(&axis.to_le_bytes());
                }
            }
            for declared in metadata.object_channels.iter() {
                self.write(&declared.id.to_le_bytes());
                self.write(&declared.channel.to_le_bytes());
            }
            for gain in metadata.channel_gains.iter() {
                self.write(&gain.channel.to_le_bytes());
                self.write(&[gain.gain_db as u8]);
            }
            for update in metadata.name_updates.iter() {
                self.write(&update.id.to_le_bytes());
                self.write(update.name.as_bytes());
            }
        }
    }

    fn description(&mut self, bridge: &impl FormatBridge) {
        self.write(&[u8::from(bridge.is_ready()), u8::from(bridge.has_objects())]);
        self.write(bridge.source_family().as_bytes());
        self.write(&[0]);
        self.write(bridge.source_label().as_bytes());
        self.write(&[0]);
        for pose in bridge.fixed_channel_poses().iter() {
            self.write(&[pose.label as u8]);
            self.write(&pose.azimuth_deg.to_le_bytes());
            self.write(&pose.elevation_deg.to_le_bytes());
        }
        for tag in bridge.channel_tags().iter() {
            self.write(tag.kind.as_bytes());
            for channel in tag.channels.iter() {
                self.write(&channel.to_le_bytes());
            }
        }
    }
}

/// What one bridge made of a stream: a digest of every push's frames,
/// errors and resets and of the description after it, and the frame count.
fn run(bridge: &mut impl FormatBridge, packets: &[(&[u8], RInputTransport, u8)]) -> (u64, usize) {
    let mut digest = Digest::default();
    let mut frames = 0;
    for &(data, transport, data_type) in packets {
        let result = bridge.push_packet(RSlice::from_slice(data), transport, data_type);
        frames += result.frames.len();
        for frame in result.frames.iter() {
            digest.frame(frame);
        }
        digest.write(&[u8::from(result.did_reset)]);
        digest.write(result.error_message.as_bytes());
        digest.description(&*bridge);
    }
    (digest.0, frames)
}

fn raw(stream: &[u8], chunk: usize) -> Vec<(&[u8], RInputTransport, u8)> {
    stream
        .chunks(chunk)
        .map(|c| (c, RInputTransport::Raw, 0))
        .collect()
}

/// IEC 61937 bursts as the live input hands them over: one frame each, with
/// its burst type. Built from the raw stream's own frames.
fn bursts(frames: &[&'static [u8]], data_type: u8) -> Vec<(&'static [u8], RInputTransport, u8)> {
    frames
        .iter()
        .map(|&frame| (frame, RInputTransport::Iec61937, data_type))
        .collect()
}

/// The plugin's bridge, as a host gets one, against what the combined bridge
/// gave the same packets: `(digest, frames)`.
fn assert_same(name: &str, packets: &[(&[u8], RInputTransport, u8)], expected: (u64, usize)) {
    let mut plugin = harletty_dolby_bridge::new_bridge(false);
    assert!(expected.1 > 0, "{name}: nothing decoded");
    assert_eq!(
        run(&mut plugin, packets),
        expected,
        "{name}: the plugin differs from the combined bridge"
    );
}

/// [`assert_same`] for E-AC-3, whose PCM differs on aarch64: the whole digest
/// on x86_64, where it was taken; the frame count elsewhere.
fn assert_same_eac3(name: &str, packets: &[(&[u8], RInputTransport, u8)], expected: (u64, usize)) {
    if cfg!(target_arch = "x86_64") {
        assert_same(name, packets, expected);
    } else {
        let mut plugin = harletty_dolby_bridge::new_bridge(false);
        assert_eq!(run(&mut plugin, packets).1, expected.1, "{name}: frames");
    }
}

/// The E-AC-3 syncframes of a raw stream (whose frame size the header
/// states), for the IEC 61937 runs.
fn eac3_frames(stream: &'static [u8]) -> Vec<&'static [u8]> {
    let mut frames = Vec::new();
    let mut at = 0;
    while at + 4 < stream.len() {
        let size =
            ((usize::from(stream[at + 2] & 0x07) << 8) | usize::from(stream[at + 3])) * 2 + 2;
        frames.push(&stream[at..(at + size).min(stream.len())]);
        at += size;
    }
    frames
}

/// What the combined bridge gave each run, frozen from it before its removal
/// (on x86_64; see the top of the file for E-AC-3 elsewhere).
///
/// The E-AC-3 ones were taken again from this plugin when the reconstruction
/// started holding the downmix back by ten QMF slots: the audio and the dates
/// of the metadata move 640 samples later together, and what else moves in the
/// audio of this fixture is in `harletty/tests/golden.rs`.
const COMBINED_EAC3_RAW: [(usize, (u64, usize)); 3] = [
    (64 * 1024, (0x84eb_d328_0fbf_ddaa, 47)),
    (4096, (0x10ed_e42d_1e6a_607f, 47)),
    (997, (0x21cd_4846_abd3_52fb, 47)),
];
const COMBINED_TRUEHD_RAW_7: (u64, usize) = (0xa5e1_a36b_5c0f_4cbd, 2);
const COMBINED_EAC3_IEC61937: (u64, usize) = (0x29e5_d469_9175_ee66, 47);

#[test]
fn the_dolby_family_alone_decodes_as_the_combined_bridge() {
    // Not smaller: the combined bridge sniffed the first packet alone, and
    // took a packet too short to hold a sync word for TrueHD.
    for (chunk, expected) in COMBINED_EAC3_RAW {
        assert_same_eac3("E-AC-3 raw", &raw(EAC3, chunk), expected);
    }
    assert_same(
        "TrueHD raw",
        &raw(truehd::process::EXAMPLE_DATA, 7),
        COMBINED_TRUEHD_RAW_7,
    );
    assert_same_eac3(
        "E-AC-3 IEC 61937",
        &bursts(&eac3_frames(EAC3), 0x15),
        COMBINED_EAC3_IEC61937,
    );
}
