// SPDX-License-Identifier: GPL-3.0-or-later

#![allow(clippy::excessive_precision, clippy::items_after_test_module)]

use std::sync::{Arc, OnceLock};

use rustfft::{Fft, FftPlanner, num_complex::Complex32};

use super::carried::StateHasher;

#[cfg(target_arch = "aarch64")]
use std::arch::aarch64::{vfmaq_f32, vld1q_f32, vmulq_f32, vst1q_f32};

pub(crate) const QMF_SUBBANDS: usize = 64;
const QMF_DOUBLE_LENGTH: usize = QMF_SUBBANDS * 2;
const QMF_COEFFS_LEN: usize = 640;

/// How far behind its input this bank puts its output, in samples.
///
/// Measured, not derived: an impulse handed to [`QuadratureMirrorFilterBank::process_forward`]
/// and passed straight on to [`QuadratureMirrorFilterBank::process_inverse`] comes back out
/// exactly this many samples later, and `reconstruction_delay_matches_the_impulse_round_trip`
/// pins it there. The 640-tap prototype advancing `QMF_SUBBANDS` samples a slot accounts for 576
/// of it; the last sample belongs to this bank's own indexing convention, which is why the number
/// is nailed down by a round trip rather than written out as a formula and trusted.
///
/// Anything mixed with QMF-reconstructed audio has to be held back by this much to stay on the
/// same clock, plus whatever is held between the two banks. See `JOC_LATENCY_SAMPLES`.
pub(crate) const QMF_RECONSTRUCTION_DELAY: usize = QMF_COEFFS_LEN - QMF_SUBBANDS + 1;
const QMF_FORWARD_RING_LEN: usize = QMF_COEFFS_LEN;
const QMF_FORWARD_STORAGE_LEN: usize = QMF_FORWARD_RING_LEN * 2;
const QMF_INVERSE_RING_LEN: usize = QMF_COEFFS_LEN * 2;
const QMF_INVERSE_STORAGE_LEN: usize = QMF_INVERSE_RING_LEN * 2;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QmfSubbands {
    pub real: [f32; QMF_SUBBANDS],
    pub imaginary: [f32; QMF_SUBBANDS],
}

impl QmfSubbands {
    pub fn zero() -> Self {
        Self {
            real: [0.0; QMF_SUBBANDS],
            imaginary: [0.0; QMF_SUBBANDS],
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct QuadratureMirrorFilterBank {
    // Mirror the ring buffer so each active window is always contiguous.
    input_stream_forward: [f32; QMF_FORWARD_STORAGE_LEN],
    input_stream_forward_head: usize,
    input_stream_inverse: [f32; QMF_INVERSE_STORAGE_LEN],
    input_stream_inverse_head: usize,
    fft_buffer: [Complex32; QMF_SUBBANDS],
    fft_scratch: Vec<Complex32>,
    zero_slots: usize,
    zero_output: [f32; QMF_SUBBANDS],
}

impl QuadratureMirrorFilterBank {
    pub fn new() -> Self {
        Self {
            input_stream_forward: [0.0; QMF_FORWARD_STORAGE_LEN],
            input_stream_forward_head: 0,
            input_stream_inverse: [0.0; QMF_INVERSE_STORAGE_LEN],
            input_stream_inverse_head: 0,
            fft_buffer: [Complex32::new(0.0, 0.0); QMF_SUBBANDS],
            zero_slots: 0,
            zero_output: [0.0; QMF_SUBBANDS],
            fft_scratch: vec![Complex32::new(0.0, 0.0); qmf_transforms().scratch_len],
        }
    }

    /// Feed `state` what `process_forward` carries to the next slot: the
    /// slots of its ring, newest first wherever the ring stands, but for the
    /// oldest, which the next slot takes the place of.
    pub(crate) fn hash_forward(&self, state: &mut StateHasher) {
        let head = self.input_stream_forward_head;
        let kept = QMF_FORWARD_RING_LEN - QMF_SUBBANDS;
        state.samples(&self.input_stream_forward[head..head + kept]);
    }

    /// The same of `process_inverse`. `zero_slots` and `zero_output` are left
    /// out: they only spare working the same output out again once every slot
    /// is that of a zero input, and turning such a ring changes nothing.
    pub(crate) fn hash_inverse(&self, state: &mut StateHasher) {
        let head = self.input_stream_inverse_head;
        let kept = QMF_INVERSE_RING_LEN - QMF_DOUBLE_LENGTH;
        state.samples(&self.input_stream_inverse[head..head + kept]);
    }

    #[inline(always)]
    pub fn process_forward(&mut self, input: &[f32]) -> QmfSubbands {
        debug_assert_eq!(input.len(), QMF_SUBBANDS);

        self.input_stream_forward_head = wrap_ring_head(
            self.input_stream_forward_head,
            QMF_SUBBANDS,
            QMF_FORWARD_RING_LEN,
        );
        for (offset, sample) in input.iter().rev().enumerate() {
            let slot = self.input_stream_forward_head + offset;
            self.input_stream_forward[slot] = *sample;
            self.input_stream_forward[slot + QMF_FORWARD_RING_LEN] = *sample;
        }

        let window = &self.input_stream_forward
            [self.input_stream_forward_head..self.input_stream_forward_head + QMF_FORWARD_RING_LEN];
        let mut grouping = [0.0f32; QMF_DOUBLE_LENGTH];
        compute_forward_grouping(window, &mut grouping);

        // X[k] = sum_n g[n] e^{i pi (k + 1/2)(n - 1/2) / 64}. Splitting n into
        // even and odd, X[k] = conj(psi_k) A[k] + psi_k B[k] with
        // psi_k = e^{i pi (2k + 1) / 256}, where A and B are 64-point DFTs of
        // g[2m] e^{i pi m / 64} and g[2m+1] e^{i pi m / 64}. Both are taken at
        // once as the DFT Z of (g[2m] + i g[2m+1]) e^{i pi m / 64}; because
        // A[63 - k] = conj(A[k]) (and the same for B), Z[k] and
        // conj(Z[63 - k]) separate them again: X[k] = alpha_k Z[k]
        // + beta_k conj(Z[63 - k]).
        let transforms = qmf_transforms();
        for (m, (slot, twiddle)) in self.fft_buffer.iter_mut().zip(&transforms.pack).enumerate() {
            *slot = *twiddle * Complex32::new(grouping[2 * m], grouping[2 * m + 1]);
        }
        transforms
            .fft
            .process_with_scratch(&mut self.fft_buffer, &mut self.fft_scratch);
        let mut result = QmfSubbands::zero();
        for subband in 0..QMF_SUBBANDS {
            let value = transforms.forward_a[subband] * self.fft_buffer[subband]
                + transforms.forward_b[subband]
                    * self.fft_buffer[QMF_SUBBANDS - 1 - subband].conj();
            result.real[subband] = value.re;
            result.imaginary[subband] = value.im;
        }
        result
    }

    #[inline(always)]
    pub fn process_inverse(&mut self, input: &QmfSubbands, output: &mut [f32]) {
        debug_assert_eq!(output.len(), QMF_SUBBANDS);

        // A full ring of identical FFT results is invariant under rotation.
        // Match positive zero bitwise and cache the actual unscaled output,
        // including signed zeros. Always run the entire filter tail first.
        const HISTORY: usize = QMF_INVERSE_RING_LEN / QMF_DOUBLE_LENGTH;
        let mut bits = 0u32;
        for i in 0..QMF_SUBBANDS {
            bits |= input.real[i].to_bits() | input.imaginary[i].to_bits();
        }
        if bits == 0 {
            if self.zero_slots == HISTORY {
                output.copy_from_slice(&self.zero_output);
                return;
            }
            self.zero_slots += 1;
        } else {
            self.zero_slots = 0;
        }
        self.input_stream_inverse_head = wrap_ring_head(
            self.input_stream_inverse_head,
            QMF_DOUBLE_LENGTH,
            QMF_INVERSE_RING_LEN,
        );

        // v[s] = (1/64) sum_k re[k] cos(phi) - im[k] sin(phi), with
        // phi = pi (k + 1/2)(s - 127.5) / 64, is the real-linear transpose of
        // the analysis above (shifted by one sample and conjugated), so it
        // runs the same steps backwards: the separation's transpose, the same
        // 64-point DFT, and the packing's transpose, which hands back the
        // even and odd samples as the real and imaginary parts.
        let transforms = qmf_transforms();
        for subband in 0..QMF_SUBBANDS {
            let mirror = QMF_SUBBANDS - 1 - subband;
            let value = Complex32::new(input.real[subband], input.imaginary[subband]);
            let mirrored = Complex32::new(input.real[mirror], input.imaginary[mirror]);
            self.fft_buffer[subband] = transforms.inverse_a[subband] * value
                + (transforms.inverse_b[mirror] * mirrored).conj();
        }
        transforms
            .fft
            .process_with_scratch(&mut self.fft_buffer, &mut self.fft_scratch);
        let mut values = [0.0f32; QMF_DOUBLE_LENGTH];
        for ((pair, value), twiddle) in values
            .chunks_exact_mut(2)
            .zip(&self.fft_buffer)
            .zip(&transforms.unpack)
        {
            let value = *value * *twiddle;
            pair[0] = value.re;
            pair[1] = -value.im;
        }
        let head = self.input_stream_inverse_head;
        self.input_stream_inverse[head..head + QMF_DOUBLE_LENGTH].copy_from_slice(&values);
        self.input_stream_inverse
            [head + QMF_INVERSE_RING_LEN..head + QMF_INVERSE_RING_LEN + QMF_DOUBLE_LENGTH]
            .copy_from_slice(&values);

        let window = &self.input_stream_inverse
            [self.input_stream_inverse_head..self.input_stream_inverse_head + QMF_INVERSE_RING_LEN];
        compute_inverse_output(window, output);
        if self.zero_slots == HISTORY {
            self.zero_output.copy_from_slice(output);
        }
    }
}

impl Default for QuadratureMirrorFilterBank {
    fn default() -> Self {
        Self::new()
    }
}

/// The NEON paths below are gated on `target_arch`, not `target_feature`: only
/// aarch64 takes them. Every other target — x86_64 included, not just 32-bit ARM
/// — runs the scalar fallbacks. `-C target-feature=+neon` does not reach this
/// gate and will not switch a 32-bit ARM build onto the intrinsics; ARMv7
/// Advanced SIMD is not IEEE-754 conformant for `f32`, so the autovectoriser
/// declines there as well and the fallbacks are all that runs.
#[inline(always)]
fn compute_forward_grouping(window: &[f32], grouping: &mut [f32; QMF_DOUBLE_LENGTH]) {
    debug_assert_eq!(window.len(), QMF_FORWARD_RING_LEN);
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { compute_forward_grouping_neon(window.as_ptr(), grouping.as_mut_ptr()) };
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        compute_forward_grouping_scalar(window, grouping);
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn compute_forward_grouping_scalar(window: &[f32], grouping: &mut [f32; QMF_DOUBLE_LENGTH]) {
    for sample in 0..QMF_DOUBLE_LENGTH {
        grouping[sample] = window[sample] * QMF_COEFFS[sample]
            + window[QMF_DOUBLE_LENGTH + sample] * QMF_COEFFS[QMF_DOUBLE_LENGTH + sample]
            + window[QMF_DOUBLE_LENGTH * 2 + sample] * QMF_COEFFS[QMF_DOUBLE_LENGTH * 2 + sample]
            + window[QMF_DOUBLE_LENGTH * 3 + sample] * QMF_COEFFS[QMF_DOUBLE_LENGTH * 3 + sample]
            + window[QMF_DOUBLE_LENGTH * 4 + sample] * QMF_COEFFS[QMF_DOUBLE_LENGTH * 4 + sample];
    }
}

#[inline(always)]
fn compute_inverse_output(window: &[f32], output: &mut [f32]) {
    debug_assert_eq!(window.len(), QMF_INVERSE_RING_LEN);
    debug_assert_eq!(output.len(), QMF_SUBBANDS);
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { compute_inverse_output_neon(window.as_ptr(), output.as_mut_ptr()) };
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        compute_inverse_output_scalar(window, output);
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn compute_inverse_output_scalar(window: &[f32], output: &mut [f32]) {
    for sample in 0..QMF_SUBBANDS {
        let mut value = window[sample] * QMF_COEFFS[sample]
            + window[QMF_SUBBANDS * 3 + sample] * QMF_COEFFS[QMF_SUBBANDS + sample];
        for group in 1..(QMF_COEFFS_LEN / QMF_DOUBLE_LENGTH) {
            let time_slot = QMF_SUBBANDS * 4 * group;
            let coeff_slot = QMF_DOUBLE_LENGTH * group;
            let time_pair = time_slot + QMF_SUBBANDS * 3;
            let coeff_pair = coeff_slot + QMF_SUBBANDS;
            value += window[time_slot + sample] * QMF_COEFFS[coeff_slot + sample]
                + window[time_pair + sample] * QMF_COEFFS[coeff_pair + sample];
        }
        output[sample] = value;
    }
}

#[inline(always)]
fn wrap_ring_head(head: usize, step: usize, len: usize) -> usize {
    if head >= step {
        head - step
    } else {
        len + head - step
    }
}

/// The 64-point DFT both directions are computed with, and the twiddles that
/// turn it into the bank's complex modulation (see `process_forward` and
/// `process_inverse`). Twiddles are evaluated in `f64` so the phases lose
/// nothing to `f32`.
struct QmfTransforms {
    fft: Arc<dyn Fft<f32>>,
    scratch_len: usize,
    /// `e^{i pi m / 64}`, applied to the even/odd sample pairs.
    pack: [Complex32; QMF_SUBBANDS],
    /// `alpha_k = (conj(psi_k) - i psi_k) / 2`, `psi_k = e^{i pi (2k + 1) / 256}`
    forward_a: [Complex32; QMF_SUBBANDS],
    /// `beta_k = (conj(psi_k) + i psi_k) / 2`
    forward_b: [Complex32; QMF_SUBBANDS],
    /// `psi_k^2 alpha_k`
    inverse_a: [Complex32; QMF_SUBBANDS],
    /// `psi_k^2 beta_k`
    inverse_b: [Complex32; QMF_SUBBANDS],
    /// `-e^{i pi m / 64} / 64`
    unpack: [Complex32; QMF_SUBBANDS],
}

fn qmf_transforms() -> &'static QmfTransforms {
    static TRANSFORMS: OnceLock<QmfTransforms> = OnceLock::new();
    TRANSFORMS.get_or_init(|| {
        let fft = FftPlanner::<f32>::new().plan_fft_inverse(QMF_SUBBANDS);
        let scratch_len = fft.get_inplace_scratch_len();
        let pi = std::f64::consts::PI;
        let c = |re: f64, im: f64| Complex32::new(re as f32, im as f32);
        // psi_k, then alpha_k / beta_k, as (re, im) in f64.
        let psi = |k: usize| {
            let phase = pi * (2 * k + 1) as f64 / 256.0;
            (phase.cos(), phase.sin())
        };
        let alpha = |k: usize| {
            let (re, im) = psi(k);
            // conj(psi) - i psi = (re - i im) - i (re + i im) = (re + im) - i (im + re)
            ((re + im) / 2.0, -(re + im) / 2.0)
        };
        let beta = |k: usize| {
            let (re, im) = psi(k);
            // conj(psi) + i psi = (re - i im) + i (re + i im) = (re - im) + i (re - im)
            ((re - im) / 2.0, (re - im) / 2.0)
        };
        let times_psi_squared = |k: usize, (re, im): (f64, f64)| {
            let phase = pi * (2 * k + 1) as f64 / 128.0;
            let (pr, pi_) = (phase.cos(), phase.sin());
            (re * pr - im * pi_, re * pi_ + im * pr)
        };
        let step = pi / QMF_SUBBANDS as f64;
        QmfTransforms {
            fft,
            scratch_len,
            pack: std::array::from_fn(|m| {
                let phase = step * m as f64;
                c(phase.cos(), phase.sin())
            }),
            forward_a: std::array::from_fn(|k| {
                let (re, im) = alpha(k);
                c(re, im)
            }),
            forward_b: std::array::from_fn(|k| {
                let (re, im) = beta(k);
                c(re, im)
            }),
            inverse_a: std::array::from_fn(|k| {
                let (re, im) = times_psi_squared(k, alpha(k));
                c(re, im)
            }),
            inverse_b: std::array::from_fn(|k| {
                let (re, im) = times_psi_squared(k, beta(k));
                c(re, im)
            }),
            unpack: std::array::from_fn(|m| {
                let phase = step * m as f64;
                let scale = -1.0 / QMF_SUBBANDS as f64;
                c(phase.cos() * scale, phase.sin() * scale)
            }),
        }
    })
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_op_in_unsafe_fn)]
#[inline(always)]
unsafe fn compute_forward_grouping_neon(window: *const f32, grouping: *mut f32) {
    let mut sample = 0usize;
    while sample < QMF_DOUBLE_LENGTH {
        let mut acc = vmulq_f32(
            vld1q_f32(window.add(sample)),
            vld1q_f32(QMF_COEFFS.as_ptr().add(sample)),
        );
        acc = vfmaq_f32(
            acc,
            vld1q_f32(window.add(QMF_DOUBLE_LENGTH + sample)),
            vld1q_f32(QMF_COEFFS.as_ptr().add(QMF_DOUBLE_LENGTH + sample)),
        );
        acc = vfmaq_f32(
            acc,
            vld1q_f32(window.add(QMF_DOUBLE_LENGTH * 2 + sample)),
            vld1q_f32(QMF_COEFFS.as_ptr().add(QMF_DOUBLE_LENGTH * 2 + sample)),
        );
        acc = vfmaq_f32(
            acc,
            vld1q_f32(window.add(QMF_DOUBLE_LENGTH * 3 + sample)),
            vld1q_f32(QMF_COEFFS.as_ptr().add(QMF_DOUBLE_LENGTH * 3 + sample)),
        );
        acc = vfmaq_f32(
            acc,
            vld1q_f32(window.add(QMF_DOUBLE_LENGTH * 4 + sample)),
            vld1q_f32(QMF_COEFFS.as_ptr().add(QMF_DOUBLE_LENGTH * 4 + sample)),
        );
        vst1q_f32(grouping.add(sample), acc);
        sample += 4;
    }
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_op_in_unsafe_fn)]
#[inline(always)]
unsafe fn compute_inverse_output_neon(window: *const f32, output: *mut f32) {
    let mut sample = 0usize;
    while sample < QMF_SUBBANDS {
        let mut acc = vmulq_f32(
            vld1q_f32(window.add(sample)),
            vld1q_f32(QMF_COEFFS.as_ptr().add(sample)),
        );
        acc = vfmaq_f32(
            acc,
            vld1q_f32(window.add(QMF_SUBBANDS * 3 + sample)),
            vld1q_f32(QMF_COEFFS.as_ptr().add(QMF_SUBBANDS + sample)),
        );
        for group in 1..(QMF_COEFFS_LEN / QMF_DOUBLE_LENGTH) {
            let time_slot = QMF_SUBBANDS * 4 * group;
            let coeff_slot = QMF_DOUBLE_LENGTH * group;
            let time_pair = time_slot + QMF_SUBBANDS * 3;
            let coeff_pair = coeff_slot + QMF_SUBBANDS;
            acc = vfmaq_f32(
                acc,
                vld1q_f32(window.add(time_slot + sample)),
                vld1q_f32(QMF_COEFFS.as_ptr().add(coeff_slot + sample)),
            );
            acc = vfmaq_f32(
                acc,
                vld1q_f32(window.add(time_pair + sample)),
                vld1q_f32(QMF_COEFFS.as_ptr().add(coeff_pair + sample)),
            );
        }
        vst1q_f32(output.add(sample), acc);
        sample += 4;
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::PI;
    use std::hash::Hasher;

    use super::*;

    /// Two banks with a different past have the same fingerprint after the 9
    /// slots the next one reads with it, and not after 8, wherever their rings
    /// stand; and with the same one they go on alike.
    #[test]
    fn the_fingerprint_is_what_the_next_slot_reads() {
        fn step(bank: &mut QuadratureMirrorFilterBank, forward: bool, seed: usize) -> Vec<f32> {
            let slot = |seed: usize| std::array::from_fn(|i| ((seed * 97 + i * 31) % 61) as f32);
            if forward {
                let bands = bank.process_forward(&slot(seed));
                return [bands.real, bands.imaginary].concat();
            }
            let (real, imaginary) = (slot(seed), slot(seed + 50));
            let mut output = vec![0.0; QMF_SUBBANDS];
            bank.process_inverse(&QmfSubbands { real, imaginary }, &mut output);
            output
        }
        for forward in [true, false] {
            for common in [8, 9] {
                let run = |past: &[usize]| {
                    let mut bank = QuadratureMirrorFilterBank::new();
                    for seed in past.iter().copied().chain(20..20 + common) {
                        step(&mut bank, forward, seed);
                    }
                    let mut state = StateHasher::default();
                    if forward {
                        bank.hash_forward(&mut state);
                    } else {
                        bank.hash_inverse(&mut state);
                    }
                    (state.finish(), step(&mut bank, forward, 9))
                };
                let (a, b) = (run(&[1, 2, 3, 4, 5]), run(&[6]));
                assert_eq!(a == b, common == 9, "forward: {forward}, {common} slots");
            }
        }
    }

    struct ReferenceQmfBank {
        input_stream_forward: [f32; QMF_COEFFS_LEN],
        input_stream_inverse: [f32; QMF_COEFFS_LEN * 2],
    }

    impl ReferenceQmfBank {
        fn new() -> Self {
            Self {
                input_stream_forward: [0.0; QMF_COEFFS_LEN],
                input_stream_inverse: [0.0; QMF_COEFFS_LEN * 2],
            }
        }

        fn process_forward(&mut self, input: &[f32]) -> QmfSubbands {
            self.input_stream_forward
                .copy_within(0..QMF_COEFFS_LEN - QMF_SUBBANDS, QMF_SUBBANDS);
            for (slot, sample) in self
                .input_stream_forward
                .iter_mut()
                .take(QMF_SUBBANDS)
                .zip(input.iter().rev())
            {
                *slot = *sample;
            }

            let mut grouping = [0.0f32; QMF_DOUBLE_LENGTH];
            for (sample, slot) in grouping.iter_mut().enumerate() {
                let mut sum = 0.0f32;
                let mut source = sample;
                while source < QMF_COEFFS_LEN {
                    sum += self.input_stream_forward[source] * QMF_COEFFS[source];
                    source += QMF_DOUBLE_LENGTH;
                }
                *slot = sum;
            }

            // The modulation summed directly, in `f64`.
            let mut result = QmfSubbands::zero();
            for subband in 0..QMF_SUBBANDS {
                let (mut real, mut imaginary) = (0.0f64, 0.0f64);
                for (sample, value) in grouping.iter().enumerate() {
                    let phase =
                        PI * (subband as f64 + 0.5) * (sample as f64 - 0.5) / QMF_SUBBANDS as f64;
                    real += *value as f64 * phase.cos();
                    imaginary += *value as f64 * phase.sin();
                }
                result.real[subband] = real as f32;
                result.imaginary[subband] = imaginary as f32;
            }
            result
        }

        fn process_inverse(&mut self, input: &QmfSubbands, output: &mut [f32]) {
            let inverse_len = self.input_stream_inverse.len();
            self.input_stream_inverse
                .copy_within(0..inverse_len - QMF_DOUBLE_LENGTH, QMF_DOUBLE_LENGTH);

            for sample in 0..QMF_DOUBLE_LENGTH {
                let mut value = 0.0f64;
                for subband in 0..QMF_SUBBANDS {
                    let phase = PI
                        * (subband as f64 + 0.5)
                        * (sample as f64 - QMF_DOUBLE_LENGTH as f64 + 0.5)
                        / QMF_SUBBANDS as f64;
                    value += input.real[subband] as f64 * phase.cos()
                        - input.imaginary[subband] as f64 * phase.sin();
                }
                self.input_stream_inverse[sample] = (value / QMF_SUBBANDS as f64) as f32;
            }

            output.fill(0.0);
            for sample in 0..QMF_SUBBANDS {
                output[sample] = self.input_stream_inverse[sample] * QMF_COEFFS[sample]
                    + self.input_stream_inverse[QMF_SUBBANDS * 3 + sample]
                        * QMF_COEFFS[QMF_SUBBANDS + sample];
            }
            for group in 1..(QMF_COEFFS_LEN / QMF_DOUBLE_LENGTH) {
                let time_slot = QMF_SUBBANDS * 4 * group;
                let coeff_slot = QMF_DOUBLE_LENGTH * group;
                let time_pair = time_slot + QMF_SUBBANDS * 3;
                let coeff_pair = coeff_slot + QMF_SUBBANDS;
                for sample in 0..QMF_SUBBANDS {
                    output[sample] += self.input_stream_inverse[time_slot + sample]
                        * QMF_COEFFS[coeff_slot + sample]
                        + self.input_stream_inverse[time_pair + sample]
                            * QMF_COEFFS[coeff_pair + sample];
                }
            }
        }
    }

    #[test]
    fn forward_ring_buffer_matches_copy_within_reference() {
        let mut actual = QuadratureMirrorFilterBank::new();
        let mut reference = ReferenceQmfBank::new();
        let mut seed = 0x1234_5678;

        for _ in 0..64 {
            let input = next_block(&mut seed);
            let actual_subbands = actual.process_forward(&input);
            let reference_subbands = reference.process_forward(&input);
            assert_subbands_close(&actual_subbands, &reference_subbands);
        }
    }

    #[test]
    fn skipping_silent_slots_preserves_tail_and_restart_bits() {
        let mut fast = QuadratureMirrorFilterBank::new();
        let mut full = QuadratureMirrorFilterBank::new();
        let mut seed = 12345;
        for slot in 0..96 {
            let input = match slot {
                0..=3 | 38..=42 | 90.. => next_subbands(&mut seed),
                27 | 70 => {
                    let mut tiny = QmfSubbands::zero();
                    tiny.real[3] = -0.0;
                    tiny.imaginary[7] = f32::from_bits(1);
                    tiny
                }
                _ => QmfSubbands::zero(),
            };
            let mut a = [0.0; QMF_SUBBANDS];
            let mut b = [0.0; QMF_SUBBANDS];
            full.zero_slots = 0;
            full.process_inverse(&input, &mut a);
            fast.process_inverse(&input, &mut b);
            assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits), "slot {slot}");
        }
    }

    #[test]
    fn inverse_ring_buffer_matches_copy_within_reference() {
        let mut actual = QuadratureMirrorFilterBank::new();
        let mut reference = ReferenceQmfBank::new();
        let mut seed = 0x8765_4321;

        for _ in 0..64 {
            let input = next_subbands(&mut seed);
            let mut actual_output = [0.0f32; QMF_SUBBANDS];
            let mut reference_output = [0.0f32; QMF_SUBBANDS];
            actual.process_inverse(&input, &mut actual_output);
            reference.process_inverse(&input, &mut reference_output);
            assert_output_close(&actual_output, &reference_output);
        }
    }

    /// [`QMF_RECONSTRUCTION_DELAY`] is what the rest of the decoder aligns
    /// against, so it is checked against the bank itself rather than against a
    /// second copy of the same arithmetic: feed one impulse in and find where it
    /// comes out.
    #[test]
    fn reconstruction_delay_matches_the_impulse_round_trip() {
        const TOLERANCE: f32 = 1e-4;
        let mut forward = QuadratureMirrorFilterBank::new();
        let mut inverse = QuadratureMirrorFilterBank::new();
        let timeslots = (QMF_RECONSTRUCTION_DELAY * 2).div_ceil(QMF_SUBBANDS);
        let mut reconstructed = vec![0.0f32; timeslots * QMF_SUBBANDS];

        for timeslot in 0..timeslots {
            let mut block = [0.0f32; QMF_SUBBANDS];
            if timeslot == 0 {
                block[0] = 1.0;
            }
            let subbands = forward.process_forward(&block);
            let offset = timeslot * QMF_SUBBANDS;
            inverse.process_inverse(&subbands, &mut reconstructed[offset..offset + QMF_SUBBANDS]);
        }

        let peak = reconstructed
            .iter()
            .enumerate()
            .max_by(|(_, left), (_, right)| left.abs().total_cmp(&right.abs()))
            .map(|(index, _)| index)
            .expect("a reconstructed impulse");
        assert_eq!(
            peak, QMF_RECONSTRUCTION_DELAY,
            "the cascade delays by {peak} samples, not {QMF_RECONSTRUCTION_DELAY}",
        );
        // Unity gain, and the neighbouring samples nowhere near it - otherwise
        // the peak index would be an accident of which side of a smeared
        // response happened to be larger.
        assert!(
            (reconstructed[peak] - 1.0).abs() <= TOLERANCE,
            "impulse came back at {} rather than unity",
            reconstructed[peak],
        );
        assert!(reconstructed[peak - 1].abs() <= TOLERANCE);
        assert!(reconstructed[peak + 1].abs() <= TOLERANCE);
    }

    fn next_block(seed: &mut u32) -> [f32; QMF_SUBBANDS] {
        let mut output = [0.0f32; QMF_SUBBANDS];
        for sample in &mut output {
            *sample = next_sample(seed);
        }
        output
    }

    fn next_subbands(seed: &mut u32) -> QmfSubbands {
        let mut output = QmfSubbands::zero();
        for sample in &mut output.real {
            *sample = next_sample(seed);
        }
        for sample in &mut output.imaginary {
            *sample = next_sample(seed);
        }
        output
    }

    fn next_sample(seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let normalized = (*seed >> 8) as f32 / ((1u32 << 24) as f32);
        normalized * 2.0 - 1.0
    }

    fn assert_subbands_close(actual: &QmfSubbands, expected: &QmfSubbands) {
        const TOLERANCE: f32 = 1e-5;
        for index in 0..QMF_SUBBANDS {
            assert!(
                (actual.real[index] - expected.real[index]).abs() <= TOLERANCE,
                "real[{index}] mismatch: {} vs {}",
                actual.real[index],
                expected.real[index],
            );
            assert!(
                (actual.imaginary[index] - expected.imaginary[index]).abs() <= TOLERANCE,
                "imaginary[{index}] mismatch: {} vs {}",
                actual.imaginary[index],
                expected.imaginary[index],
            );
        }
    }

    fn assert_output_close(actual: &[f32; QMF_SUBBANDS], expected: &[f32; QMF_SUBBANDS]) {
        const TOLERANCE: f32 = 1e-5;
        for index in 0..QMF_SUBBANDS {
            assert!(
                (actual[index] - expected[index]).abs() <= TOLERANCE,
                "output[{index}] mismatch: {} vs {}",
                actual[index],
                expected[index],
            );
        }
    }
}

const QMF_COEFFS: [f32; QMF_COEFFS_LEN] = [
    0.000000000000000e+000f32,
    1.990318758627504e-004f32,
    2.494762615491542e-004f32,
    3.021769445225078e-004f32,
    3.548460080857985e-004f32,
    4.058915811480806e-004f32,
    4.546408052001889e-004f32,
    5.012680176678405e-004f32,
    5.464958142195282e-004f32,
    5.912073950641334e-004f32,
    6.361178026937039e-004f32,
    6.816060488244358e-004f32,
    7.277257095064290e-004f32,
    7.743418255606097e-004f32,
    8.212990636826637e-004f32,
    8.685363488152327e-004f32,
    9.161071539925993e-004f32,
    9.641168291303352e-004f32,
    1.012630507392736e-003f32,
    1.061605258108620e-003f32,
    1.110882587090581e-003f32,
    1.160236901298543e-003f32,
    1.209448942573337e-003f32,
    1.258362795150757e-003f32,
    1.306902381715039e-003f32,
    1.355046337751365e-003f32,
    1.402784629568410e-003f32,
    1.450086694843816e-003f32,
    1.496898951224534e-003f32,
    1.543170821958483e-003f32,
    1.588889089195869e-003f32,
    1.634098242730728e-003f32,
    1.678892372493930e-003f32,
    1.723381173920660e-003f32,
    1.767651163797991e-003f32,
    1.811741998614740e-003f32,
    1.855650606587200e-003f32,
    1.899360915083620e-003f32,
    1.942876625831283e-003f32,
    1.986241654706626e-003f32,
    2.029534125962055e-003f32,
    2.072840712410525e-003f32,
    2.116229103721749e-003f32,
    2.159738034390673e-003f32,
    2.203392976200947e-003f32,
    2.247239773881968e-003f32,
    2.291373966775394e-003f32,
    2.335946110021889e-003f32,
    2.381132815654862e-003f32,
    2.427086732976290e-003f32,
    2.473891839822582e-003f32,
    2.521550367974952e-003f32,
    2.570013995199655e-003f32,
    2.619244058999978e-003f32,
    2.669265893796866e-003f32,
    2.720177146231281e-003f32,
    2.772088849679780e-003f32,
    2.825009494162980e-003f32,
    2.878716544061140e-003f32,
    2.932677076291194e-003f32,
    2.986067366389476e-003f32,
    3.037905983043366e-003f32,
    3.087269477594307e-003f32,
    3.133519274378684e-003f32,
    3.176460810085721e-003f32,
    3.216374095471449e-003f32,
    3.253902493849856e-003f32,
    3.289837867273167e-003f32,
    3.324873276103132e-003f32,
    3.359407689115599e-003f32,
    3.393454084675361e-003f32,
    3.426668323773391e-003f32,
    3.458465815999750e-003f32,
    3.488171121469781e-003f32,
    3.515141351338780e-003f32,
    3.538827383683883e-003f32,
    3.558767785536742e-003f32,
    3.574539247363964e-003f32,
    3.585697968628984e-003f32,
    3.591743339500398e-003f32,
    3.592116764752254e-003f32,
    3.586228204993297e-003f32,
    3.573492966885132e-003f32,
    3.553356715665694e-003f32,
    3.525300399274114e-003f32,
    3.488824092931520e-003f32,
    3.443423145747434e-003f32,
    3.388568319085867e-003f32,
    3.323699442173841e-003f32,
    3.248231770523395e-003f32,
    3.161568930730635e-003f32,
    3.063113666967670e-003f32,
    2.952270973359112e-003f32,
    2.828441943181057e-003f32,
    2.691016173288500e-003f32,
    2.539366102140493e-003f32,
    2.372848583221744e-003f32,
    2.190814088754598e-003f32,
    1.992618085548526e-003f32,
    1.777631090142623e-003f32,
    1.545242163079598e-003f32,
    1.294855985911958e-003f32,
    1.025885587325796e-003f32,
    7.377456851538827e-004f32,
    4.298496740962311e-004f32,
    1.016113723823784e-004f32,
    -2.475493814535340e-004f32,
    -6.181972580227641e-004f32,
    -1.010876063031582e-003f32,
    -1.426108207321696e-003f32,
    -1.864392667409557e-003f32,
    -2.326207721179968e-003f32,
    -2.812013688448634e-003f32,
    -3.322252633537029e-003f32,
    -3.857344314546718e-003f32,
    -4.417678415707104e-003f32,
    -5.003604409245843e-003f32,
    -5.615422427540850e-003f32,
    -6.253382198869787e-003f32,
    -6.917691380307223e-003f32,
    -7.608536937561301e-003f32,
    -8.326113472848559e-003f32,
    -9.070651572928327e-003f32,
    -9.842433610911637e-003f32,
    -1.064178450184536e-002f32,
    -1.146903570409307e-002f32,
    -1.232446526717138e-002f32,
    -1.320822893615923e-002f32,
    1.412030102138547e-002f32,
    1.506045143737221e-002f32,
    1.602824700934038e-002f32,
    1.702310507234504e-002f32,
    1.804435938034114e-002f32,
    1.909132707403387e-002f32,
    2.016335321815832e-002f32,
    2.125982139139435e-002f32,
    2.238013015948307e-002f32,
    2.352365148441367e-002f32,
    2.468968228813486e-002f32,
    2.587741357605385e-002f32,
    2.708591966384863e-002f32,
    2.831416731612567e-002f32,
    2.956103453432552e-002f32,
    3.082532788511644e-002f32,
    3.210578787607558e-002f32,
    3.340108247607704e-002f32,
    3.470979250147262e-002f32,
    3.603039785904666e-002f32,
    3.736126987823528e-002f32,
    3.870067428980750e-002f32,
    4.004677994303860e-002f32,
    4.139766786359423e-002f32,
    4.275134353925827e-002f32,
    4.410572893128047e-002f32,
    4.545866171224587e-002f32,
    4.680788921400311e-002f32,
    4.815106534667384e-002f32,
    4.948575188369231e-002f32,
    5.080942296260306e-002f32,
    5.211947012173918e-002f32,
    5.341320372603929e-002f32,
    5.468785186395163e-002f32,
    5.594055607104873e-002f32,
    5.716836923188953e-002f32,
    5.836825629443718e-002f32,
    5.953709945765930e-002f32,
    6.067170625396996e-002f32,
    6.176881705202805e-002f32,
    6.282510999827461e-002f32,
    6.383720245755561e-002f32,
    6.480165083585107e-002f32,
    6.571495100350305e-002f32,
    6.657354346196487e-002f32,
    6.737381445564891e-002f32,
    6.811211000439976e-002f32,
    6.878473991370719e-002f32,
    6.938797895654626e-002f32,
    6.991806618580000e-002f32,
    7.037120381110623e-002f32,
    7.074355866301176e-002f32,
    7.103126866531538e-002f32,
    7.123045563399449e-002f32,
    7.133723888151840e-002f32,
    7.134774334517399e-002f32,
    7.125810128129656e-002f32,
    7.106444395777428e-002f32,
    7.076288963679085e-002f32,
    7.034953453342756e-002f32,
    6.982045490146145e-002f32,
    6.917172452383333e-002f32,
    6.839944399575645e-002f32,
    6.749977716975542e-002f32,
    6.646898181809889e-002f32,
    6.530342654389224e-002f32,
    6.399958984339946e-002f32,
    6.255404354954748e-002f32,
    6.096342863203985e-002f32,
    5.922443337469448e-002f32,
    5.733378365410422e-002f32,
    5.528824660015738e-002f32,
    5.308464739461209e-002f32,
    5.071989148277166e-002f32,
    4.819098634672628e-002f32,
    4.549505579582869e-002f32,
    4.262934676625042e-002f32,
    3.959122947020497e-002f32,
    3.637819581239452e-002f32,
    3.298786054608736e-002f32,
    2.941796954479800e-002f32,
    2.566640058060906e-002f32,
    2.173117939155709e-002f32,
    1.761048656968719e-002f32,
    1.330266415707108e-002f32,
    8.806217289921706e-003f32,
    4.119815918461287e-003f32,
    -7.577038291607129e-004f32,
    -5.827337082489678e-003f32,
    -1.108990619665782e-002f32,
    -1.654605559674886e-002f32,
    -2.219624707735291e-002f32,
    -2.804075556277473e-002f32,
    -3.407966641908426e-002f32,
    -4.031287253355741e-002f32,
    -4.674007190475649e-002f32,
    -5.336076390182971e-002f32,
    -6.017424526940620e-002f32,
    -6.717960594283154e-002f32,
    -7.437572538762392e-002f32,
    -8.176127022450692e-002f32,
    -8.933469320120192e-002f32,
    -9.709423309043450e-002f32,
    -1.050379143754414e-001f32,
    -1.131635475471188e-001f32,
    -1.214687284677367e-001f32,
    -1.299508386078101e-001f32,
    -1.386070430802319e-001f32,
    -1.474342913196958e-001f32,
    -1.564293167898782e-001f32,
    -1.655886374953163e-001f32,
    -1.749085568711785e-001f32,
    -1.843851642116290e-001f32,
    -1.940143360850268e-001f32,
    -2.037917371113644e-001f32,
    -2.137128217101543e-001f32,
    -2.237728356363325e-001f32,
    -2.339668182208061e-001f32,
    -2.442896055908444e-001f32,
    -2.547358344658102e-001f32,
    -2.652999476893712e-001f32,
    -2.759762003673840e-001f32,
    -2.867586659726799e-001f32,
    -2.976412485679301e-001f32,
    -3.086176827721830e-001f32,
    -3.196815399704708e-001f32,
    -3.308262316588501e-001f32,
    -3.420450091826495e-001f32,
    3.533309414505971e-001f32,
    3.646770149404552e-001f32,
    3.760759747758828e-001f32,
    3.875204555118187e-001f32,
    3.990029533969267e-001f32,
    4.105158411581483e-001f32,
    4.220513789540003e-001f32,
    4.336017251305980e-001f32,
    4.451589452332786e-001f32,
    4.567150149423557e-001f32,
    4.682618290579831e-001f32,
    4.797912086537587e-001f32,
    4.912949058677955e-001f32,
    5.027646134968753e-001f32,
    5.141919746376279e-001f32,
    5.255685924518015e-001f32,
    5.368860394090674e-001f32,
    5.481358656081351e-001f32,
    5.593096071830315e-001f32,
    5.703987947306394e-001f32,
    5.813949615434598e-001f32,
    5.922896536434017e-001f32,
    6.030744392774144e-001f32,
    6.137409201916185e-001f32,
    6.242807411441345e-001f32,
    6.346855991963545e-001f32,
    6.449472531836600e-001f32,
    6.550575323798634e-001f32,
    6.650083455855346e-001f32,
    6.747916901830467e-001f32,
    6.843996616799759e-001f32,
    6.938244627003839e-001f32,
    7.030584122393319e-001f32,
    7.120939537241190e-001f32,
    7.209236637533725e-001f32,
    7.295402599029810e-001f32,
    7.379366091028713e-001f32,
    7.461057359576386e-001f32,
    7.540408314942230e-001f32,
    7.617352611504460e-001f32,
    7.691825714586890e-001f32,
    7.763765020733762e-001f32,
    7.833109874824341e-001f32,
    7.899801646390305e-001f32,
    7.963783815797485e-001f32,
    8.025002033685581e-001f32,
    8.083404191294724e-001f32,
    8.138940486031526e-001f32,
    8.191563476989879e-001f32,
    8.241228138607196e-001f32,
    8.287891904413357e-001f32,
    8.331514714928793e-001f32,
    8.372059062705359e-001f32,
    8.409490040631689e-001f32,
    8.443775395556067e-001f32,
    8.474885573145614e-001f32,
    8.502793750759253e-001f32,
    8.527475863595390e-001f32,
    8.548910606594570e-001f32,
    8.567079441260879e-001f32,
    8.581966597760032e-001f32,
    8.593559096378087e-001f32,
    8.601846769933608e-001f32,
    8.606822313166693e-001f32,
    8.608481078185764e-001f32,
    8.606822313166693e-001f32,
    8.601846769933608e-001f32,
    8.593559096378087e-001f32,
    8.581966597760032e-001f32,
    8.567079441260879e-001f32,
    8.548910606594570e-001f32,
    8.527475863595390e-001f32,
    8.502793750759253e-001f32,
    8.474885573145614e-001f32,
    8.443775395556067e-001f32,
    8.409490040631689e-001f32,
    8.372059062705359e-001f32,
    8.331514714928793e-001f32,
    8.287891904413357e-001f32,
    8.241228138607196e-001f32,
    8.191563476989879e-001f32,
    8.138940486031526e-001f32,
    8.083404191294724e-001f32,
    8.025002033685581e-001f32,
    7.963783815797485e-001f32,
    7.899801646390305e-001f32,
    7.833109874824341e-001f32,
    7.763765020733762e-001f32,
    7.691825714586890e-001f32,
    7.617352611504460e-001f32,
    7.540408314942230e-001f32,
    7.461057359576386e-001f32,
    7.379366091028713e-001f32,
    7.295402599029810e-001f32,
    7.209236637533725e-001f32,
    7.120939537241190e-001f32,
    7.030584122393319e-001f32,
    6.938244627003839e-001f32,
    6.843996616799759e-001f32,
    6.747916901830467e-001f32,
    6.650083455855346e-001f32,
    6.550575323798634e-001f32,
    6.449472531836600e-001f32,
    6.346855991963545e-001f32,
    6.242807411441345e-001f32,
    6.137409201916185e-001f32,
    6.030744392774144e-001f32,
    5.922896536434017e-001f32,
    5.813949615434598e-001f32,
    5.703987947306394e-001f32,
    5.593096071830315e-001f32,
    5.481358656081351e-001f32,
    5.368860394090674e-001f32,
    5.255685924518015e-001f32,
    5.141919746376279e-001f32,
    5.027646134968753e-001f32,
    4.912949058677955e-001f32,
    4.797912086537587e-001f32,
    4.682618290579831e-001f32,
    4.567150149423557e-001f32,
    4.451589452332786e-001f32,
    4.336017251305980e-001f32,
    4.220513789540003e-001f32,
    4.105158411581483e-001f32,
    3.990029533969267e-001f32,
    3.875204555118187e-001f32,
    3.760759747758828e-001f32,
    3.646770149404552e-001f32,
    -3.533309414505971e-001f32,
    -3.420450091826495e-001f32,
    -3.308262316588501e-001f32,
    -3.196815399704708e-001f32,
    -3.086176827721830e-001f32,
    -2.976412485679301e-001f32,
    -2.867586659726799e-001f32,
    -2.759762003673840e-001f32,
    -2.652999476893712e-001f32,
    -2.547358344658102e-001f32,
    -2.442896055908444e-001f32,
    -2.339668182208061e-001f32,
    -2.237728356363325e-001f32,
    -2.137128217101543e-001f32,
    -2.037917371113644e-001f32,
    -1.940143360850268e-001f32,
    -1.843851642116290e-001f32,
    -1.749085568711785e-001f32,
    -1.655886374953163e-001f32,
    -1.564293167898782e-001f32,
    -1.474342913196958e-001f32,
    -1.386070430802319e-001f32,
    -1.299508386078101e-001f32,
    -1.214687284677367e-001f32,
    -1.131635475471188e-001f32,
    -1.050379143754414e-001f32,
    -9.709423309043450e-002f32,
    -8.933469320120192e-002f32,
    -8.176127022450692e-002f32,
    -7.437572538762392e-002f32,
    -6.717960594283154e-002f32,
    -6.017424526940620e-002f32,
    -5.336076390182971e-002f32,
    -4.674007190475649e-002f32,
    -4.031287253355741e-002f32,
    -3.407966641908426e-002f32,
    -2.804075556277473e-002f32,
    -2.219624707735291e-002f32,
    -1.654605559674886e-002f32,
    -1.108990619665782e-002f32,
    -5.827337082489678e-003f32,
    -7.577038291607129e-004f32,
    4.119815918461287e-003f32,
    8.806217289921706e-003f32,
    1.330266415707108e-002f32,
    1.761048656968719e-002f32,
    2.173117939155709e-002f32,
    2.566640058060906e-002f32,
    2.941796954479800e-002f32,
    3.298786054608736e-002f32,
    3.637819581239452e-002f32,
    3.959122947020497e-002f32,
    4.262934676625042e-002f32,
    4.549505579582869e-002f32,
    4.819098634672628e-002f32,
    5.071989148277166e-002f32,
    5.308464739461209e-002f32,
    5.528824660015738e-002f32,
    5.733378365410422e-002f32,
    5.922443337469448e-002f32,
    6.096342863203985e-002f32,
    6.255404354954748e-002f32,
    6.399958984339946e-002f32,
    6.530342654389224e-002f32,
    6.646898181809889e-002f32,
    6.749977716975542e-002f32,
    6.839944399575645e-002f32,
    6.917172452383333e-002f32,
    6.982045490146145e-002f32,
    7.034953453342756e-002f32,
    7.076288963679085e-002f32,
    7.106444395777428e-002f32,
    7.125810128129656e-002f32,
    7.134774334517399e-002f32,
    7.133723888151840e-002f32,
    7.123045563399449e-002f32,
    7.103126866531538e-002f32,
    7.074355866301176e-002f32,
    7.037120381110623e-002f32,
    6.991806618580000e-002f32,
    6.938797895654626e-002f32,
    6.878473991370719e-002f32,
    6.811211000439976e-002f32,
    6.737381445564891e-002f32,
    6.657354346196487e-002f32,
    6.571495100350305e-002f32,
    6.480165083585107e-002f32,
    6.383720245755561e-002f32,
    6.282510999827461e-002f32,
    6.176881705202805e-002f32,
    6.067170625396996e-002f32,
    5.953709945765930e-002f32,
    5.836825629443718e-002f32,
    5.716836923188953e-002f32,
    5.594055607104873e-002f32,
    5.468785186395163e-002f32,
    5.341320372603929e-002f32,
    5.211947012173918e-002f32,
    5.080942296260306e-002f32,
    4.948575188369231e-002f32,
    4.815106534667384e-002f32,
    4.680788921400311e-002f32,
    4.545866171224587e-002f32,
    4.410572893128047e-002f32,
    4.275134353925827e-002f32,
    4.139766786359423e-002f32,
    4.004677994303860e-002f32,
    3.870067428980750e-002f32,
    3.736126987823528e-002f32,
    3.603039785904666e-002f32,
    3.470979250147262e-002f32,
    3.340108247607704e-002f32,
    3.210578787607558e-002f32,
    3.082532788511644e-002f32,
    2.956103453432552e-002f32,
    2.831416731612567e-002f32,
    2.708591966384863e-002f32,
    2.587741357605385e-002f32,
    2.468968228813486e-002f32,
    2.352365148441367e-002f32,
    2.238013015948307e-002f32,
    2.125982139139435e-002f32,
    2.016335321815832e-002f32,
    1.909132707403387e-002f32,
    1.804435938034114e-002f32,
    1.702310507234504e-002f32,
    1.602824700934038e-002f32,
    1.506045143737221e-002f32,
    -1.412030102138547e-002f32,
    -1.320822893615923e-002f32,
    -1.232446526717138e-002f32,
    -1.146903570409307e-002f32,
    -1.064178450184536e-002f32,
    -9.842433610911637e-003f32,
    -9.070651572928327e-003f32,
    -8.326113472848559e-003f32,
    -7.608536937561301e-003f32,
    -6.917691380307223e-003f32,
    -6.253382198869787e-003f32,
    -5.615422427540850e-003f32,
    -5.003604409245843e-003f32,
    -4.417678415707104e-003f32,
    -3.857344314546718e-003f32,
    -3.322252633537029e-003f32,
    -2.812013688448634e-003f32,
    -2.326207721179968e-003f32,
    -1.864392667409557e-003f32,
    -1.426108207321696e-003f32,
    -1.010876063031582e-003f32,
    -6.181972580227641e-004f32,
    -2.475493814535340e-004f32,
    1.016113723823784e-004f32,
    4.298496740962311e-004f32,
    7.377456851538827e-004f32,
    1.025885587325796e-003f32,
    1.294855985911958e-003f32,
    1.545242163079598e-003f32,
    1.777631090142623e-003f32,
    1.992618085548526e-003f32,
    2.190814088754598e-003f32,
    2.372848583221744e-003f32,
    2.539366102140493e-003f32,
    2.691016173288500e-003f32,
    2.828441943181057e-003f32,
    2.952270973359112e-003f32,
    3.063113666967670e-003f32,
    3.161568930730635e-003f32,
    3.248231770523395e-003f32,
    3.323699442173841e-003f32,
    3.388568319085867e-003f32,
    3.443423145747434e-003f32,
    3.488824092931520e-003f32,
    3.525300399274114e-003f32,
    3.553356715665694e-003f32,
    3.573492966885132e-003f32,
    3.586228204993297e-003f32,
    3.592116764752254e-003f32,
    3.591743339500398e-003f32,
    3.585697968628984e-003f32,
    3.574539247363964e-003f32,
    3.558767785536742e-003f32,
    3.538827383683883e-003f32,
    3.515141351338780e-003f32,
    3.488171121469781e-003f32,
    3.458465815999750e-003f32,
    3.426668323773391e-003f32,
    3.393454084675361e-003f32,
    3.359407689115599e-003f32,
    3.324873276103132e-003f32,
    3.289837867273167e-003f32,
    3.253902493849856e-003f32,
    3.216374095471449e-003f32,
    3.176460810085721e-003f32,
    3.133519274378684e-003f32,
    3.087269477594307e-003f32,
    3.037905983043366e-003f32,
    2.986067366389476e-003f32,
    2.932677076291194e-003f32,
    2.878716544061140e-003f32,
    2.825009494162980e-003f32,
    2.772088849679780e-003f32,
    2.720177146231281e-003f32,
    2.669265893796866e-003f32,
    2.619244058999978e-003f32,
    2.570013995199655e-003f32,
    2.521550367974952e-003f32,
    2.473891839822582e-003f32,
    2.427086732976290e-003f32,
    2.381132815654862e-003f32,
    2.335946110021889e-003f32,
    2.291373966775394e-003f32,
    2.247239773881968e-003f32,
    2.203392976200947e-003f32,
    2.159738034390673e-003f32,
    2.116229103721749e-003f32,
    2.072840712410525e-003f32,
    2.029534125962055e-003f32,
    1.986241654706626e-003f32,
    1.942876625831283e-003f32,
    1.899360915083620e-003f32,
    1.855650606587200e-003f32,
    1.811741998614740e-003f32,
    1.767651163797991e-003f32,
    1.723381173920660e-003f32,
    1.678892372493930e-003f32,
    1.634098242730728e-003f32,
    1.588889089195869e-003f32,
    1.543170821958483e-003f32,
    1.496898951224534e-003f32,
    1.450086694843816e-003f32,
    1.402784629568410e-003f32,
    1.355046337751365e-003f32,
    1.306902381715039e-003f32,
    1.258362795150757e-003f32,
    1.209448942573337e-003f32,
    1.160236901298543e-003f32,
    1.110882587090581e-003f32,
    1.061605258108620e-003f32,
    1.012630507392736e-003f32,
    9.641168291303352e-004f32,
    9.161071539925993e-004f32,
    8.685363488152327e-004f32,
    8.212990636826637e-004f32,
    7.743418255606097e-004f32,
    7.277257095064290e-004f32,
    6.816060488244358e-004f32,
    6.361178026937039e-004f32,
    5.912073950641334e-004f32,
    5.464958142195282e-004f32,
    5.012680176678405e-004f32,
    4.546408052001889e-004f32,
    4.058915811480806e-004f32,
    3.548460080857985e-004f32,
    3.021769445225078e-004f32,
    2.494762615491542e-004f32,
    1.990318758627504e-004f32,
];
