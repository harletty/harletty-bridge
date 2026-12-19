//! The IAMF plugin decodes the libiamf conformance vectors exactly as the
//! combined bridge (`bridge/`, the router over every family) did: the same
//! frames, field for field, and the same stream description after every
//! push, the vectors pushed raw in 997-byte pieces.
//!
//! The combined bridge is gone from this comparison: what it gave each
//! vector it took as IAMF is frozen below, computed by running it
//! (`harletty_bridge::new_bridge(false)` with `iamf`) before its removal.
//! With the combined bridge gone they cannot be computed again: after a
//! deliberate change to what the decoder hands out, take the new values
//! from this plugin and say why in the commit.
//!
//! The vectors are public but not committed: point `HARLETTY_IAMF_VECTORS`
//! at the libiamf test vectors (AOMediaCodec/libiamf, `tests/`); without it
//! the test skips. Their digests were taken on x86_64, with the libopus this
//! workspace links: the whole digest is asserted there, except for Opus
//! vectors, whose PCM is libopus's own (a static build or another version
//! may round otherwise) and of which only the frame count is; elsewhere
//! every vector's frame count is.

use abi_stable::std_types::RSlice;
use bridge_api::{FormatBridge, RDecodedFrame, RInputTransport};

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

/// An Opus vector: its codec configuration names `Opus`.
fn is_opus(stream: &[u8]) -> bool {
    stream.windows(4).any(|w| w == b"Opus")
}

#[test]
fn the_iamf_plugin_decodes_the_conformance_vectors_as_the_combined_bridge() {
    let Some(dir) = std::env::var_os("HARLETTY_IAMF_VECTORS") else {
        eprintln!("skipping: HARLETTY_IAMF_VECTORS is not set");
        return;
    };
    let dir = std::path::Path::new(&dir);
    let (mut whole, mut counted) = (0, 0);
    for &(name, digest, frames) in COMBINED_IAMF_VECTORS {
        let path = dir.join(name);
        let stream = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("{}: {e} (another libiamf release?)", path.display()));
        let mut plugin = harletty_iamf_bridge::new_bridge(false);
        let got = run(&mut plugin, &raw(&stream, 997));
        if cfg!(target_arch = "x86_64") && !is_opus(&stream) {
            assert_eq!(
                got,
                (digest, frames),
                "{name}: the plugin differs from the combined bridge"
            );
            whole += 1;
        } else {
            assert_eq!(got.1, frames, "{name}: frames");
            counted += 1;
        }
    }
    eprintln!("{whole} IAMF vector(s) compared whole, {counted} by frame count");
}

/// What the combined bridge gave each vector it took as IAMF (a sequence
/// header at its first byte), frozen from it before its removal:
/// `(file, digest, frames)`.
const COMBINED_IAMF_VECTORS: &[(&str, u64, usize)] = &[
    ("test_000000_3.iamf", 0x47ea704c2df841b8, 63),
    ("test_000002.iamf", 0x848d22e238b6174d, 63),
    ("test_000003.iamf", 0x47ea704c2df841b8, 63),
    ("test_000005.iamf", 0x287da60c7571f6d5, 125),
    ("test_000006.iamf", 0xa26eb9915c152a1d, 125),
    ("test_000012.iamf", 0xee104cdc940a3075, 125),
    ("test_000013.iamf", 0xa6466fcf7fd854bc, 125),
    ("test_000014.iamf", 0x36208024eefa975f, 800),
    ("test_000015.iamf", 0x287da60c7571f6d5, 125),
    ("test_000016.iamf", 0x287da60c7571f6d5, 125),
    ("test_000017.iamf", 0x5a4ebd3c13e20155, 125),
    ("test_000018.iamf", 0xfa91f364c9c6e671, 125),
    ("test_000019.iamf", 0x287da60c7571f6d5, 125),
    ("test_000020.iamf", 0x373a15b404d46679, 26),
    ("test_000021.iamf", 0x5acbbcd4f26a1c49, 13),
    ("test_000022.iamf", 0xf9b8d7b11c2624cc, 26),
    ("test_000023.iamf", 0x59f367ba75b91239, 102),
    ("test_000024.iamf", 0xa40e24d2647f4d31, 9),
    ("test_000026.iamf", 0xf9b8d7b11c2624cc, 26),
    ("test_000027.iamf", 0xf9b8d7b11c2624cc, 26),
    ("test_000028.iamf", 0xf9b8d7b11c2624cc, 26),
    ("test_000029.iamf", 0x36a1d2e2bbdef741, 375),
    ("test_000030.iamf", 0x99dbec3bcb5569b0, 345),
    ("test_000031.iamf", 0x8d67113ba2535d4f, 375),
    ("test_000032.iamf", 0x320fb89e225d4ebe, 26),
    ("test_000033.iamf", 0xe8823c5b21a3a728, 26),
    ("test_000034.iamf", 0x1712074a0be7229a, 26),
    ("test_000035.iamf", 0xf4362c4c8778c3b4, 26),
    ("test_000036.iamf", 0x9c26daf1a8f01614, 469),
    ("test_000037.iamf", 0x1c8c2d659992d786, 1139),
    ("test_000038.iamf", 0xdbc9f4a5a544038c, 375),
    ("test_000039.iamf", 0x3891467ad919c963, 375),
    ("test_000042.iamf", 0xad37ea704ae53850, 375),
    ("test_000043.iamf", 0xc0110a80cbd13c57, 375),
    ("test_000044.iamf", 0x211f353f017949e9, 375),
    ("test_000045.iamf", 0x52095a7675fc737e, 26),
    ("test_000046.iamf", 0x3399357755c96ae1, 26),
    ("test_000048.iamf", 0xa067291bac387d5e, 26),
    ("test_000049.iamf", 0xacb6ff724953c4ad, 84),
    ("test_000052.iamf", 0x8531a9662ef3fa2f, 251),
    ("test_000054.iamf", 0xd3182d016a2886ba, 251),
    ("test_000055.iamf", 0x23aba3ce17fbb6bb, 251),
    ("test_000056.iamf", 0x3effd139f0e5747a, 251),
    ("test_000058.iamf", 0x08d792dc3acb8305, 125),
    ("test_000059.iamf", 0xeaa6220953eb5055, 26),
    ("test_000060.iamf", 0x2436809edf45e8d9, 125),
    ("test_000061.iamf", 0xbcbb1dd2af998303, 26),
    ("test_000062.iamf", 0xcd8c4b2953ad8f55, 125),
    ("test_000063.iamf", 0xcd8c4b2953ad8f55, 125),
    ("test_000064.iamf", 0x12e625043a1d7631, 188),
    ("test_000065.iamf", 0xf4cdd0dca6bbcbb2, 375),
    ("test_000066.iamf", 0x6c9d4e178e3935c1, 375),
    ("test_000067.iamf", 0x287da60c7571f6d5, 125),
    ("test_000068.iamf", 0xa08fb60d4f7ec252, 375),
    ("test_000069.iamf", 0x71c7c21f1c6dc946, 235),
    ("test_000070.iamf", 0x99ff35c276557528, 235),
    ("test_000071.iamf", 0x1b6c14aa4f1dcfdf, 8),
    ("test_000072.iamf", 0xceffa2c32a570c28, 375),
    ("test_000073.iamf", 0xb6a7f9f78c782283, 469),
    ("test_000074.iamf", 0xa848068648d227c5, 375),
    ("test_000075.iamf", 0x6240eb4a9bfc25a3, 375),
    ("test_000076.iamf", 0xd52d6250626a0b45, 26),
    ("test_000077.iamf", 0xa8143e34c65de769, 125),
    ("test_000079.iamf", 0x47ea704c2df841b8, 63),
    ("test_000080.iamf", 0xd3182d016a2886ba, 251),
    ("test_000081.iamf", 0xd3182d016a2886ba, 251),
    ("test_000082.iamf", 0x9ef0744aa3cc0fe3, 235),
    ("test_000083.iamf", 0xdbc9f4a5a544038c, 375),
    ("test_000084.iamf", 0xceffa2c32a570c28, 375),
    ("test_000085.iamf", 0x287da60c7571f6d5, 125),
    ("test_000086.iamf", 0x396c92deecbe90f0, 3750),
    ("test_000087.iamf", 0xf6a550289ca845d7, 251),
    ("test_000088.iamf", 0x2e27c5d798b8efb7, 8),
    ("test_000090.iamf", 0x1b3d606699d85a6c, 26),
    ("test_000091.iamf", 0x495bde46d2abebaf, 26),
    ("test_000092.iamf", 0x414c2f1ba76b2e81, 237),
    ("test_000093.iamf", 0x7d4bb8a7227dca48, 26),
    ("test_000094.iamf", 0x9f38530568fe05eb, 26),
    ("test_000096.iamf", 0x0c8e48423b08286c, 235),
    ("test_000097.iamf", 0x8a898fb41ef82a75, 128),
    ("test_000098.iamf", 0xac5d9135cea4fc0a, 84),
    ("test_000100.iamf", 0xf28205fa3070660e, 235),
    ("test_000101.iamf", 0xc100864139f9a654, 235),
    ("test_000102.iamf", 0xdbe7f568bc84588e, 235),
    ("test_000103.iamf", 0x540a1cdd4120d6ec, 235),
    ("test_000104.iamf", 0x396644562b2e68dd, 235),
    ("test_000105.iamf", 0xaa65d0e914114630, 235),
    ("test_000106.iamf", 0xb5262cba8ffa79a8, 235),
    ("test_000107.iamf", 0x02640010b8f40986, 235),
    ("test_000108.iamf", 0x403528ad7b0ed373, 251),
    ("test_000109.iamf", 0x27f9e1a0f33f563b, 251),
    ("test_000110.iamf", 0x0a4a4f8b63452c78, 251),
    ("test_000111.iamf", 0x0fdd43824bc64be7, 251),
    ("test_000112.iamf", 0x21880700dcd94fa1, 251),
    ("test_000113.iamf", 0xa83b2405ba6d755f, 251),
    ("test_000114.iamf", 0x4aa35db7547fba6a, 251),
    ("test_000115.iamf", 0xdda2751d8b06b47e, 251),
    ("test_000117.iamf", 0x373a15b404d46679, 26),
    ("test_000118.iamf", 0x88d09b80b7d8d7ea, 251),
    ("test_000119.iamf", 0x381f08f9c6a84666, 1),
    ("test_000121.iamf", 0x225470d70866e958, 125),
    ("test_000122.iamf", 0x90fcbe842411b3fd, 1),
    ("test_000123.iamf", 0xb03ce8999f12796b, 251),
    ("test_000125.iamf", 0x758377902840030c, 26),
    ("test_000126.iamf", 0x373a15b404d46679, 26),
    ("test_000127.iamf", 0xa2a1449d784a7d30, 251),
    ("test_000128.iamf", 0x91a9f96353c70c55, 251),
    ("test_000131.iamf", 0xa067291bac387d5e, 26),
    ("test_000132.iamf", 0xa62acabda9a31c4a, 251),
    ("test_000200.iamf", 0x55d6819ed9ede397, 235),
    ("test_000201.iamf", 0xdd7bcce16948bfda, 235),
    ("test_000202.iamf", 0xdc4fe4984e1c084d, 235),
    ("test_000203.iamf", 0xd19140c30f1146db, 235),
    ("test_000204.iamf", 0xb9c10c99a279f5ae, 235),
    ("test_000205.iamf", 0xfc276e1ffec50ae0, 235),
    ("test_000206.iamf", 0x4940d3de251cf3bb, 235),
    ("test_000207.iamf", 0x555348b03d1d41e6, 235),
    ("test_000208.iamf", 0xe3e7f81920be6d50, 235),
    ("test_000209.iamf", 0x860c4fa7ca423a98, 235),
    ("test_000210.iamf", 0x4f4e5db5ae295f6f, 235),
    ("test_000211.iamf", 0xf445a660de965c5c, 235),
    ("test_000212.iamf", 0xd66e4a22b648698f, 251),
    ("test_000213.iamf", 0x3fced8fa91d08d2e, 251),
    ("test_000214.iamf", 0xb64835f80695ef39, 251),
    ("test_000215.iamf", 0x1be40dae4863ba93, 251),
    ("test_000216.iamf", 0x2e918e7c179c311d, 251),
    ("test_000217.iamf", 0x8af52439c52d1721, 251),
    ("test_000218.iamf", 0x929e403598930806, 251),
    ("test_000219.iamf", 0xa9331000a814b2b8, 251),
    ("test_000220.iamf", 0xc046b7073f49c5a2, 251),
    ("test_000221.iamf", 0x0c86f06ce6f7203c, 251),
    ("test_000222.iamf", 0x4a6640cf76c29e2c, 251),
    ("test_000223.iamf", 0x547c47841166c31c, 251),
    ("test_000224.iamf", 0x53c116026ed28c69, 235),
    ("test_000227.iamf", 0x629fb8c4b26bbefc, 251),
    ("test_000230.iamf", 0xf5d71c00ef9ccaa1, 251),
    ("test_000231.iamf", 0xbc25dc4e85cf906b, 235),
    ("test_000300.iamf", 0x66aab173596256bf, 3750),
    ("test_000301.iamf", 0xa6ba0c69938a37ad, 3750),
    ("test_000302.iamf", 0x3b515dd44e0393d9, 3750),
    ("test_000303.iamf", 0x90ff970c6a97225d, 251),
    ("test_000304.iamf", 0xad7fb4351d1f9f36, 251),
    ("test_000305.iamf", 0x53355fc8925ef74d, 251),
    ("test_000400.iamf", 0xc7e23e6748701931, 235),
    ("test_000401.iamf", 0xa3412e7dc9cb9405, 235),
    ("test_000402.iamf", 0x5b907e86f1ed3bb1, 235),
    ("test_000403.iamf", 0xbf77572ed278dd37, 251),
    ("test_000404.iamf", 0x1e4295a2f716c2e6, 251),
    ("test_000405.iamf", 0xcee0f53e0c37ded9, 251),
    ("test_000406.iamf", 0x81e4859978b7411f, 235),
    ("test_000407.iamf", 0x1bd03c7c5a90add2, 235),
    ("test_000408.iamf", 0x71b8aee5cfe22b18, 235),
    ("test_000409.iamf", 0x05f8629573cb1f45, 235),
    ("test_000500.iamf", 0xf2eb6326a5c55880, 375),
    ("test_000502.iamf", 0x16f6e6426043a4cd, 235),
    ("test_000503.iamf", 0x287da60c7571f6d5, 125),
    ("test_000600.iamf", 0x0bef1dccd2df34c9, 235),
    ("test_000601.iamf", 0xd2b9208c1103199f, 235),
    ("test_000602.iamf", 0x63ac0c3cd94254ff, 235),
    ("test_000603.iamf", 0xe286a24540e75229, 235),
    ("test_000604.iamf", 0x30362815a794cca9, 235),
    ("test_000605.iamf", 0x94a0fad45b08bfa5, 235),
    ("test_000606.iamf", 0x32c8ab233a6260c0, 235),
    ("test_000607.iamf", 0xd87cacf7d43db440, 235),
    ("test_000608.iamf", 0x0633184926bf86a0, 235),
    ("test_000609.iamf", 0x99a7309fc21d3289, 235),
    ("test_000610.iamf", 0xd8935a32d24245b0, 235),
    ("test_000611.iamf", 0xc48e28ac8c47db0d, 235),
    ("test_000612.iamf", 0xfb679e0cd15524da, 235),
    ("test_000613.iamf", 0x5f1e5bad2cdc8ed7, 235),
    ("test_000614.iamf", 0xde19e4c39344c507, 235),
    ("test_000615.iamf", 0xbc506ac66b0abb6b, 235),
    ("test_000616.iamf", 0x70634256d39e2666, 235),
    ("test_000617.iamf", 0xc9fef2e4b29db1d8, 235),
    ("test_000618.iamf", 0x7f7e368f40e064ce, 235),
    ("test_000619.iamf", 0x6abb442fa3ac3b28, 235),
    ("test_000620.iamf", 0x966fa7e1bb2213f3, 235),
    ("test_000621.iamf", 0x69a0020170e47fd8, 235),
    ("test_000622.iamf", 0x0e556cb74654f625, 235),
    ("test_000623.iamf", 0x96ffbf82bbf1cab0, 235),
    ("test_000624.iamf", 0x06a19263ce53a937, 235),
    ("test_000625.iamf", 0xe43fbb0ef8fa8a7e, 235),
    ("test_000626.iamf", 0x2392c3862030b957, 235),
    ("test_000627.iamf", 0xf8dee4235b9b87ab, 235),
    ("test_000628.iamf", 0xbec2bab5c6791e7c, 235),
    ("test_000629.iamf", 0xc63883b5567e645c, 235),
    ("test_000630.iamf", 0x0816026c27304f11, 235),
    ("test_000631.iamf", 0x2b6d06d45c2a289e, 235),
    ("test_000632.iamf", 0xf5cf4ea8af8e101d, 235),
    ("test_000633.iamf", 0x70634256d39e2666, 235),
    ("test_000700.iamf", 0x94ce9c79589709a4, 235),
    ("test_000701.iamf", 0xaca33a2633dd9a33, 235),
    ("test_000702.iamf", 0xb68b3c56d78a1104, 235),
    ("test_000703.iamf", 0x9a896adcf38defa6, 235),
    ("test_000704.iamf", 0x881103da52835576, 235),
    ("test_000705.iamf", 0xb409b7560f182ab6, 235),
    ("test_000706.iamf", 0xfb864aa5a2cefe02, 235),
    ("test_000707.iamf", 0x8e37122c16ff39ef, 235),
    ("test_000708.iamf", 0xe0d9a77db287e1e2, 235),
    ("test_000710.iamf", 0xf88df292141171a5, 235),
    ("test_000711.iamf", 0xea4eac84e875e32a, 235),
    ("test_000800.iamf", 0x72eb99000f9234f4, 235),
    ("test_000801.iamf", 0xf25b6ee376fd5153, 235),
    ("test_000802.iamf", 0xb2e1cb4a6b6526ff, 235),
    ("test_000803.iamf", 0x8240f7114ceba257, 235),
    ("test_000804.iamf", 0xbdf5bd74570a34cf, 235),
    ("test_000805.iamf", 0x254c3811e92a69d1, 235),
    ("test_000806.iamf", 0xf11915265f002953, 235),
    ("test_000807.iamf", 0xf0141eafdfabf323, 235),
    ("test_000808.iamf", 0x96ab9f74419c3673, 235),
    ("test_000809.iamf", 0xdc198554db831f5e, 235),
    ("test_000810.iamf", 0x220f97b1d0fc6966, 235),
    ("test_000811.iamf", 0x506a8ad54326effe, 235),
    ("test_000812.iamf", 0xf9ef582792c15e93, 235),
    ("test_000813.iamf", 0x71a5d9db753f77ba, 235),
    ("test_000814.iamf", 0x57a77d7ca50a8592, 235),
    ("test_000815.iamf", 0x3a90ca5a4580e252, 235),
    ("test_000816.iamf", 0x5abb4cf346a70c3a, 235),
    ("test_000817.iamf", 0x84bc89b1e946600a, 235),
    ("test_000818.iamf", 0x7635e48d8c9eff78, 235),
    ("test_000819.iamf", 0x318b1cac8c010098, 235),
    ("test_000820.iamf", 0xbb493ad6c97b2110, 235),
    ("test_000821.iamf", 0x3a92502b1c29bcbe, 235),
    ("test_000822.iamf", 0x44439dc76bcf4186, 235),
    ("test_000823.iamf", 0x794a85d735b34856, 235),
    ("test_000824.iamf", 0x261d9ee98ee1f504, 235),
    ("test_000825.iamf", 0x17cad279dcdf5c14, 235),
    ("test_000826.iamf", 0xf68f68a82f4584de, 235),
    ("test_000827.iamf", 0x27802b969f809828, 235),
    ("test_000828.iamf", 0x4eba0f018d9e8424, 235),
    ("test_000829.iamf", 0x59c4bfa7b0b9e42e, 235),
    ("test_000830.iamf", 0xa3c1871d7bfacf5b, 235),
    ("test_000831.iamf", 0xc1a7387adfba3b06, 235),
    ("test_000832.iamf", 0x7a2582ea59817b86, 235),
    ("test_000833.iamf", 0x616a9ddbc0ec5869, 235),
    ("test_000834.iamf", 0x583041d6a44d8138, 235),
    ("test_000835.iamf", 0x79195cec97b86144, 235),
    ("test_000836.iamf", 0x2115c6862397a29c, 235),
    ("test_000837.iamf", 0x52b4adaf0913bed7, 235),
    ("test_000838.iamf", 0x2abb37c43b7565b3, 235),
    ("test_000839.iamf", 0x2de9ba19a17b2d68, 235),
    ("test_000840.iamf", 0xaf0f922e30a3dc37, 235),
    ("test_000841.iamf", 0xb2e37af3c23834ba, 235),
    ("test_000842.iamf", 0x13224f8954fd6616, 235),
    ("test_000843.iamf", 0xd167c4bb7851b43f, 235),
    ("test_000844.iamf", 0xdc33baec556c5393, 235),
    ("test_000850.iamf", 0x89bf161d7aa57bd5, 24),
    ("test_000851.iamf", 0x6f42f0fe77dbff9b, 235),
    ("test_000852.iamf", 0x6f42f0fe77dbff9b, 235),
    ("test_000853.iamf", 0x4f56057d51528a06, 235),
    ("test_000854.iamf", 0x3ffd28d83de353f9, 235),
    ("test_000855.iamf", 0x7ce8315e37ae1a51, 24),
    ("test_000900.iamf", 0x0af0f46cd0f43db3, 235),
    ("test_000901.iamf", 0x1531d2383a3b1b77, 235),
    ("test_000902.iamf", 0x514dc916cc8f2842, 235),
    ("test_000903.iamf", 0x0e82392005ec89c4, 235),
    ("test_000904.iamf", 0xc76bcbeceb8ec8d3, 235),
    ("test_000905.iamf", 0x79e7d07604d29b0a, 235),
    ("test_000906.iamf", 0x4f22d611ea94273f, 235),
    ("test_000907.iamf", 0xf507391cae15174e, 235),
    ("test_000908.iamf", 0xb0ce800ff374153f, 235),
    ("test_000909.iamf", 0xfe4a0f58ee80305a, 235),
    ("test_000910.iamf", 0xfca2780948682e92, 235),
    ("test_000911.iamf", 0xf63da8b2600b0913, 235),
    ("test_000912.iamf", 0x92c2cf285ab1f7a1, 235),
    ("test_000913.iamf", 0x24a2a70dfe835fab, 235),
    ("test_000914.iamf", 0x4f94184ac38b5771, 235),
    ("test_000915.iamf", 0xdabce27b8c10aed8, 235),
    ("test_000916.iamf", 0x7ef9ead2d3bc4551, 235),
    ("test_000917.iamf", 0x2434084026bbf925, 235),
    ("test_000918.iamf", 0xf9f06d30360e41b1, 235),
    ("test_000919.iamf", 0x7c2b8d64b032e26b, 235),
    ("test_000920.iamf", 0x8e4dbd8a2f9c4592, 235),
    ("test_000921.iamf", 0xfc484dc520e6eeea, 235),
    ("test_000922.iamf", 0x383f55d0b7ccdfcd, 235),
    ("test_000923.iamf", 0x06ef934a2124d3d8, 235),
    ("test_000924.iamf", 0x6fa7e1c21527fcb6, 235),
    ("test_000925.iamf", 0x8ce1baba35b30992, 235),
    ("test_000926.iamf", 0x7c85cbd02784d151, 235),
    ("test_000927.iamf", 0xcfbd6a7efbdd48db, 235),
    ("test_000928.iamf", 0x1dd6621602e2527f, 235),
    ("test_000929.iamf", 0x8410e9d5a91ce301, 235),
    ("test_000930.iamf", 0x05340334c655b307, 235),
    ("test_000931.iamf", 0x05340334c655b307, 235),
    ("test_001000.iamf", 0x9df80bc174ea4c83, 235),
    ("test_001001.iamf", 0x2edc09ed33f7ec13, 235),
    ("test_001002.iamf", 0x95a9c5e41e372107, 235),
    ("test_001003.iamf", 0x21209e5c650d8f93, 235),
    ("test_001004.iamf", 0xef36d5acbc7fc9e4, 235),
    ("test_001005.iamf", 0x09c09c3f420556b0, 235),
    ("test_001006.iamf", 0x45c243f9342145a8, 235),
    ("test_001007.iamf", 0x9a119427d1288911, 235),
    ("test_001008.iamf", 0x652e699f045ab087, 235),
    ("test_001009.iamf", 0xbe8ca1d124a2598a, 235),
    ("test_001010.iamf", 0x76455b711250136c, 235),
    ("test_001011.iamf", 0x76455b711250136c, 235),
    ("test_001012.iamf", 0x649a41c893c70eb2, 235),
    ("test_001013.iamf", 0x052fe9fe8ab09ecd, 235),
    ("test_001014.iamf", 0xd474e46beb8f176d, 235),
    ("test_001015.iamf", 0x47fc5e9e92c2b259, 235),
    ("test_001016.iamf", 0xfe8c09117f98e721, 235),
    ("test_001017.iamf", 0x6a6fcc47a49c9d8d, 235),
    ("test_001018.iamf", 0xd3cb10428a1b03ab, 235),
    ("test_001019.iamf", 0x1f3d345df41c6350, 235),
    ("test_001100.iamf", 0x3cc11846ce2495f2, 235),
    ("test_001101.iamf", 0x3cc11846ce2495f2, 235),
    ("test_001102.iamf", 0x3cc11846ce2495f2, 235),
    ("test_001103.iamf", 0x3cc11846ce2495f2, 235),
];
