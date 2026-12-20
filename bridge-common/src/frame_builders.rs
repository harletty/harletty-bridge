use bridge_api::RDecodedFrame;

/// Check that a decoded frame is shaped the way the host reads it: a sample
/// rate, samples and channels, and exactly `sample_count * channel_count`
/// interleaved samples.
///
/// It used to scan every sample as well, rejecting a frame with more than one
/// in sixteen within 0.1 % of `i32::MAX`. Bridge PCM is 24-bit in an `i32`
/// (`float_to_pcm_i32` clamps to +/-2^23), so no sample comes within a factor
/// of 256 of that threshold: the scan could never reject anything, and it cost
/// a tenth of the realtime E-AC-3 path.
pub fn validate_frame_shape(frame: &RDecodedFrame) -> Result<(), String> {
    if frame.sample_count == 0 {
        return Err("sample_count_zero".to_string());
    }
    if frame.sampling_frequency == 0 {
        return Err("sample_rate_zero".to_string());
    }
    if frame.channel_count == 0 {
        return Err("channel_count_zero".to_string());
    }

    let expected = frame.sample_count as usize * frame.channel_count as usize;
    if frame.pcm.len() != expected {
        return Err(format!(
            "pcm_len_mismatch expected={} actual={}",
            expected,
            frame.pcm.len()
        ));
    }
    Ok(())
}

/// Convert a floating-point PCM sample to the bridge's i32 PCM convention
/// (24-bit signed, stored in i32, matching the TrueHD decoder's range). The
/// CLI writes its 24-bit output with the same function.
pub use decode_session::pcm::float_to_i24 as float_to_pcm_i32;

/// Write one plane into an interleaved buffer. Convert contiguous groups
/// first so LLVM can vectorize the rounding even with a runtime stride.
/// A short plane or output ends the copy, leaving any other slots alone.
pub fn write_pcm_column(pcm: &mut [i32], column: usize, width: usize, samples: &[f32]) {
    const BLOCK: usize = 64;
    if column >= width {
        return;
    }
    let mut slots = pcm.iter_mut().skip(column).step_by(width);
    let mut converted = [0; BLOCK];
    let (blocks, tail) = samples.as_chunks::<BLOCK>();
    for block in blocks {
        for (dst, &src) in converted.iter_mut().zip(block) {
            *dst = float_to_pcm_i32(src);
        }
        for (&value, slot) in converted.iter().zip(&mut slots) {
            *slot = value;
        }
    }
    for (slot, &sample) in slots.zip(tail) {
        *slot = float_to_pcm_i32(sample);
    }
}

#[cfg(test)]
mod tests {
    use super::{float_to_pcm_i32, validate_frame_shape};
    use abi_stable::std_types::RVec;
    use bridge_api::{RChannelLabel, RDecodedFrame};

    #[test]
    fn columns_match_scalar_conversion_across_block_boundaries() {
        for width in [1, 2, 6, 8, 12, 16, 17] {
            for len in [0, 1, 63, 64, 65, 127, 128, 1536] {
                let mut actual = vec![42; width * len];
                let mut expected = actual.clone();
                for col in 0..width {
                    let samples: Vec<_> = (0..len)
                        .map(|i| f32::from_bits(((i * width + col) as u32).wrapping_mul(2654435761)))
                        .collect();
                    super::write_pcm_column(&mut actual, col, width, &samples);
                    for (i, &v) in samples.iter().enumerate() {
                        expected[i * width + col] = float_to_pcm_i32(v);
                    }
                    assert_eq!(actual, expected);
                }
            }
        }
    }

    fn decoded_frame(sample_count: u32, channel_count: u32, pcm: Vec<i32>) -> RDecodedFrame {
        RDecodedFrame {
            sampling_frequency: 48_000,
            sample_count,
            channel_count,
            pcm: pcm.into(),
            channel_labels: (0..channel_count)
                .map(|_| RChannelLabel::Unknown)
                .collect::<Vec<_>>()
                .into(),
            metadata: RVec::new(),
            drc_gain: 1.0,
            drc_ramp_duration: 0,
            dialogue_level: None.into(),
            is_new_segment: false,
        }
    }

    #[test]
    fn frame_shape_accepts_matching_frame() {
        let frame = decoded_frame(2, 2, vec![0, 10, -20, 30]);
        validate_frame_shape(&frame).expect("frame should be valid");
    }

    #[test]
    fn frame_shape_rejects_length_mismatch() {
        let frame = decoded_frame(2, 2, vec![0, 10, -20]);
        let err = validate_frame_shape(&frame).expect_err("frame should be rejected");
        assert!(err.starts_with("pcm_len_mismatch"));
    }

    /// Full scale is accepted, both ends of it: nothing about a loud frame is
    /// malformed.
    #[test]
    fn frame_shape_accepts_full_scale_samples() {
        let frame = decoded_frame(16, 2, vec![8_388_607; 32]);
        validate_frame_shape(&frame).expect("frame should be valid");
        let frame = decoded_frame(16, 2, vec![-8_388_608; 32]);
        validate_frame_shape(&frame).expect("frame should be valid");
    }
}
