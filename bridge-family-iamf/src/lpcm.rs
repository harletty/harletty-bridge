//! Select the word width and byte order once per IAMF LPCM substream.
//! The default factory still handles every compressed codec.

use iamf_codecs::DefaultFactory;
use iamf_dec::{CodecFactory, DecodeError, DecodedFrame, SubstreamDecoder};
use iamf_obu::descriptors::{CodecConfig, CodecId, DecoderConfig};

pub(super) struct Factory;

impl CodecFactory for Factory {
    fn supports(&self, config: &CodecConfig) -> bool {
        DefaultFactory.supports(config)
    }

    fn create(
        &self,
        config: &CodecConfig,
        channels: u8,
    ) -> Result<Box<dyn SubstreamDecoder>, DecodeError> {
        if config.codec_id == CodecId::Lpcm
            && let DecoderConfig::Lpcm {
                little_endian,
                sample_size,
                sample_rate,
            } = config.decoder_config
        {
            let unpack = match (sample_size, little_endian) {
                (16, true) => unpack::<2, true>,
                (16, false) => unpack::<2, false>,
                (24, true) => unpack::<3, true>,
                (24, false) => unpack::<3, false>,
                (32, true) => unpack::<4, true>,
                (32, false) => unpack::<4, false>,
                _ => return Err(DecodeError::UnsupportedCodec),
            };
            return Ok(Box::new(LinearPcm {
                channels,
                sample_rate,
                unpack,
                frame_bytes: usize::from(channels) * usize::from(sample_size / 8),
            }));
        }
        DefaultFactory.create(config, channels)
    }
}

struct LinearPcm {
    channels: u8,
    sample_rate: u32,
    frame_bytes: usize,
    unpack: fn(&[u8], &mut Vec<f32>),
}

fn unpack<const N: usize, const LE: bool>(packet: &[u8], dst: &mut Vec<f32>) {
    // Left-align in i32 before converting to f32, including for 32-bit
    // input where the conversion itself rounds.
    dst.extend(packet.chunks_exact(N).map(|src| {
        let mut bytes = [0; 4];
        let value = if LE {
            bytes[4 - N..].copy_from_slice(src);
            i32::from_le_bytes(bytes)
        } else {
            bytes[..N].copy_from_slice(src);
            i32::from_be_bytes(bytes)
        };
        value as f32 * (1.0 / 2_147_483_648.0)
    }));
}

impl SubstreamDecoder for LinearPcm {
    fn decode(&mut self, packet: &[u8], out: &mut DecodedFrame) -> Result<(), DecodeError> {
        let frame_bytes = self.frame_bytes;
        if frame_bytes == 0 || packet.len() % frame_bytes != 0 {
            return Err(DecodeError::CorruptPacket(format!(
                "packet length {} not a multiple of frame size {frame_bytes}",
                packet.len()
            )));
        }
        out.samples.clear();
        (self.unpack)(packet, &mut out.samples);
        out.channels = self.channels;
        out.sample_rate = self.sample_rate;
        Ok(())
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_pcm_formats_match_the_default_decoder() {
        let data: Vec<_> = (0..4096u32)
            .flat_map(|i| i.wrapping_mul(2654435761).to_le_bytes())
            .collect();
        for sample_size in [16, 24, 32] {
            for little_endian in [true, false] {
                let config = CodecConfig {
                    codec_config_id: 0,
                    codec_id: CodecId::Lpcm,
                    num_samples_per_frame: 1024,
                    audio_roll_distance: 0,
                    decoder_config: DecoderConfig::Lpcm {
                        little_endian,
                        sample_size,
                        sample_rate: 48000,
                    },
                };
                for channels in [1, 2] {
                    let mut fast = Factory.create(&config, channels).unwrap();
                    let mut original = DefaultFactory.create(&config, channels).unwrap();
                    let mut a = DecodedFrame::default();
                    let mut b = DecodedFrame::default();
                    for len in [0, 1, 12288, 24, 25, 0] {
                        let packet = &data[..len];
                        let result = fast.decode(packet, &mut a);
                        let reference = original.decode(packet, &mut b);
                        assert_eq!(format!("{result:?}"), format!("{reference:?}"));
                        assert_eq!(a.channels, b.channels);
                        assert_eq!(a.sample_rate, b.sample_rate);
                        assert!(
                            a.samples
                                .iter()
                                .map(|x| x.to_bits())
                                .eq(b.samples.iter().map(|x| x.to_bits()))
                        );
                    }
                }
            }
        }
    }
}
