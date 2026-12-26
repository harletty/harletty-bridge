// SPDX-License-Identifier: Apache-2.0

#![allow(clippy::needless_range_loop)]

use std::hash::Hasher;
use std::sync::OnceLock;

use super::carried::StateHasher;
use super::metadata::{JocObject, JocObjectData, JocPayload};
use super::pcm::CorePcmFrame;
use super::qmf::{QMF_SUBBANDS, QmfSubbands, QuadratureMirrorFilterBank};
use super::syncframe::ParseError;
use crate::BedChannel;

/// The five downmix channels every JOC configuration starts with, in the order
/// clause 6.3.5.2 table 53 indexes them by `joc_channel_idx`. The LFE is
/// bypassed rather than processed - table 47's note says so - and takes no
/// slot.
const JOC_INPUT_BASE: [BedChannel; 5] = [
    BedChannel::FrontLeft,
    BedChannel::FrontRight,
    BedChannel::Center,
    BedChannel::SurroundLeft,
    BedChannel::SurroundRight,
];

/// The pair the 7.X downmix adds: `joc_dmx_config_idx` 1.
const JOC_INPUT_BACK_PAIR: [BedChannel; 2] = [BedChannel::RearLeft, BedChannel::RearRight];

/// The pair the two "5.X + 2" downmixes add: `joc_dmx_config_idx` 2 and 4.
const JOC_INPUT_TOP_FRONT_PAIR: [BedChannel; 2] =
    [BedChannel::TopFrontLeft, BedChannel::TopFrontRight];

const JOC_PARAMETER_BAND_BOUNDARIES: [&[u8]; 8] = [
    &[0],
    &[0, 3, 14],
    &[0, 1, 3, 9, 23],
    &[0, 1, 2, 4, 8, 14, 23],
    &[0, 1, 2, 3, 5, 7, 9, 14, 23],
    &[0, 1, 2, 3, 4, 6, 8, 11, 14, 18, 23, 35],
    &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 14, 18, 23, 35],
    &[
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14, 16, 18, 20, 23, 26, 30, 35, 41, 48,
    ],
];

pub type JocSubbandMatrix = Vec<[f32; 64]>;
pub type JocTimeslotMatrices = Vec<JocSubbandMatrix>;
pub type JocObjectMatrices = Vec<JocTimeslotMatrices>;

type SubbandMatrix = JocSubbandMatrix;
#[cfg(test)]
type TimeslotMatrices = JocTimeslotMatrices;

// Store only the interpolation endpoints. The diagnostic API expands them
// on demand, while the audio path consumes each gain where it is computed.
#[derive(Debug, Default)]
struct FrameMix {
    start: SubbandMatrix,
    timeslots: usize,
    points: usize,
    steep: bool,
    offsets: [u8; 2],
    silent: bool,
}

enum Gains<'a> {
    Zero,
    Step(&'a SubbandMatrix),
    Ramp(&'a SubbandMatrix, &'a SubbandMatrix, f32),
}

impl FrameMix {
    #[inline(always)]
    fn gains<'a>(&'a self, mix: &'a [SubbandMatrix; 2], t: usize) -> Gains<'a> {
        if self.points == 0 {
            return Gains::Zero;
        }
        if self.steep {
            return Gains::Step(if t < self.offsets[0] as usize {
                &self.start
            } else if self.points == 1 || t < self.offsets[1] as usize {
                &mix[0]
            } else {
                &mix[1]
            });
        }
        let split = if self.points == 1 {
            self.timeslots
        } else {
            (self.timeslots / 2).max(1)
        };
        if t < split {
            Gains::Ramp(&self.start, &mix[0], (t + 1) as f32 / split as f32)
        } else {
            Gains::Ramp(
                &mix[0],
                &mix[1],
                (t + 1 - split) as f32 / (self.timeslots - split) as f32,
            )
        }
    }
}

impl Gains<'_> {
    #[inline(always)]
    fn apply(&self, analysis: &[QmfSubbands]) -> QmfSubbands {
        let mut mixed = QmfSubbands::zero();
        match self {
            Self::Zero => {
                // Preserve NaNs produced by zero times a non-finite value.
                for input in analysis {
                    for k in 0..QMF_SUBBANDS {
                        mixed.real[k] += input.real[k] * 0.0;
                        mixed.imaginary[k] += input.imaginary[k] * 0.0;
                    }
                }
            }
            Self::Step(matrix) => {
                for (input, gains) in analysis.iter().zip(matrix.iter()) {
                    for k in 0..QMF_SUBBANDS {
                        mixed.real[k] += input.real[k] * gains[k];
                        mixed.imaginary[k] += input.imaginary[k] * gains[k];
                    }
                }
            }
            Self::Ramp(from, to, lerp) => {
                for ((input, a), b) in analysis.iter().zip(from.iter()).zip(to.iter()) {
                    for k in 0..QMF_SUBBANDS {
                        let gain = a[k] + (b[k] - a[k]) * lerp;
                        mixed.real[k] += input.real[k] * gain;
                        mixed.imaginary[k] += input.imaginary[k] * gain;
                    }
                }
            }
        }
        mixed
    }
}

/// How far every downmix channel is held back before the matrix of a slot is
/// applied to it, in QMF slots.
///
/// It is the reach of [`LOWEST_SUBBAND_TAPS`] either side of their middle. The
/// configurations without the phase shift are held back too, because the hold
/// brings the matrices closer to the audio they were made for. In configuration
/// 3 the channels that are not turned come closest to a hardware decoder's
/// output at ten slots. Against the lossless track of the same programme, ten
/// slots is the best hold for most channels of configuration 0, though not for
/// those that match closely without any, and configuration 1 depends on it
/// little. No stream of configuration 2 or 4 was at hand.
pub(crate) const DOWNMIX_HOLD_SLOTS: usize = 10;

/// The filter over slots that takes the encoder's 90 degree phase shift back
/// out of subband 0, from the middle tap outwards; it is symmetric.
///
/// Every other subband is multiplied by -j. This one straddles DC, so it holds
/// the negative frequencies of the bass as well as the positive ones, and one
/// factor would turn both the same way where a real signal needs opposite ones:
/// part of the bass would cancel. Subband 63 straddles the Nyquist frequency
/// likewise and is left at -j: it loses level above 23.8 kHz only, at 48 kHz.
/// The taps are a fit on this filter bank, by
/// Apertaa (harletty-bridge issue 210), to a flat level and to the phase
/// measured on a hardware decoder's output, -90 degrees from about 80 Hz up and
/// going to 0 at DC.
const LOWEST_SUBBAND_TAPS: [(f32, f32); DOWNMIX_HOLD_SLOTS + 1] = [
    (0.094_822, -1.211_449),
    (0.091_952, -0.199_856),
    (0.083_941, -0.166_757),
    (0.072_169, -0.126_196),
    (0.058_658, -0.088_653),
    (0.045_089, -0.059_708),
    (0.033_139, -0.039_041),
    (0.023_071, -0.024_876),
    (0.015_856, -0.015_274),
    (0.010_034, -0.008_540),
    (0.006_883, -0.004_538),
];

/// Whether the encoder turned this downmix channel by 90 degrees: Ls and Rs,
/// `joc_channel_idx` 3 and 4, in the two configurations of table 47 that say
/// so.
fn is_phase_shifted(downmix_config: u8, joc_channel: usize) -> bool {
    matches!(downmix_config, 3 | 4) && matches!(joc_channel, 3 | 4)
}

/// The slots of one downmix channel between its analysis and the matrix.
#[derive(Debug, Clone)]
struct DownmixHold {
    /// A ring, whose oldest slot is at `oldest`.
    slots: [QmfSubbands; DOWNMIX_HOLD_SLOTS],
    oldest: usize,
    /// Subband 0 of every slot [`LOWEST_SUBBAND_TAPS`] reach, oldest first.
    lowest: [(f32, f32); 2 * DOWNMIX_HOLD_SLOTS + 1],
}

impl DownmixHold {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| QmfSubbands::zero()),
            oldest: 0,
            lowest: [(0.0, 0.0); 2 * DOWNMIX_HOLD_SLOTS + 1],
        }
    }

    /// Put `slot` in and the one [`DOWNMIX_HOLD_SLOTS`] before it in its place,
    /// with the encoder's phase shift undone if the channel has one.
    #[inline(always)]
    fn step(&mut self, slot: &mut QmfSubbands, phase_shifted: bool) {
        self.lowest.rotate_left(1);
        self.lowest[2 * DOWNMIX_HOLD_SLOTS] = (slot.real[0], slot.imaginary[0]);
        std::mem::swap(slot, &mut self.slots[self.oldest]);
        self.oldest = (self.oldest + 1) % DOWNMIX_HOLD_SLOTS;
        if !phase_shifted {
            return;
        }
        for k in 1..QMF_SUBBANDS {
            (slot.real[k], slot.imaginary[k]) = (slot.imaginary[k], -slot.real[k]);
        }
        let (mut real, mut imaginary) = (0.0, 0.0);
        for (n, (re, im)) in self.lowest.iter().enumerate() {
            let (a, b) = LOWEST_SUBBAND_TAPS[n.abs_diff(DOWNMIX_HOLD_SLOTS)];
            real += a * re - b * im;
            imaginary += a * im + b * re;
        }
        (slot.real[0], slot.imaginary[0]) = (real, imaginary);
    }

    /// Feed `state` what the next slot can read, oldest first wherever the
    /// ring stands. The oldest of `lowest` is pushed out before it is read.
    fn hash_carried(&self, state: &mut StateHasher) {
        let (newest, oldest) = self.slots.split_at(self.oldest);
        for slot in oldest.iter().chain(newest) {
            state.samples(&slot.real);
            state.samples(&slot.imaginary);
        }
        for &(re, im) in &self.lowest[1..] {
            state.samples(&[re, im]);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct JocObjectDecoderState {
    prev_matrix: Vec<SubbandMatrix>,
    mix_matrix: Vec<[SubbandMatrix; 2]>,
    forward_qmf: Vec<QuadratureMirrorFilterBank>,
    downmix_hold: Vec<DownmixHold>,
    inverse_qmf: Vec<QuadratureMirrorFilterBank>,
    inverse_history: Vec<bool>,
    analysis: Vec<QmfSubbands>,
    plans: Vec<FrameMix>,
    last_frame_matrices: OnceLock<JocObjectMatrices>,
    /// Tests only: take a narrower build than the CPU allows, so every build
    /// is exercised on the same machine.
    #[cfg(all(test, target_arch = "x86_64"))]
    widest: Option<Isa>,
}

/// The instruction sets the time-slot loop is compiled for on x86-64, from
/// the build target's baseline up.
#[cfg(all(test, target_arch = "x86_64"))]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Isa {
    Baseline,
    Avx2,
    Avx512,
}

impl JocObjectDecoderState {
    /// Whether the reconstruction is holding no cross-frame history.
    ///
    /// The filter banks and the previous frame's matrices only mean anything
    /// while the core keeps the shape they were filled from. Nothing in the
    /// decode path asks - a reconfiguration resets unconditionally - so this
    /// exists for the tests that check the reset actually happened.
    #[cfg(test)]
    pub fn is_cold(&self) -> bool {
        self.prev_matrix.is_empty()
            && self.forward_qmf.is_empty()
            && self.downmix_hold.is_empty()
            && self.inverse_qmf.is_empty()
            && self.inverse_history.is_empty()
    }

    pub fn reset(&mut self) {
        self.prev_matrix.clear();
        self.mix_matrix.clear();
        self.forward_qmf.clear();
        self.downmix_hold.clear();
        self.inverse_qmf.clear();
        self.inverse_history.clear();
        self.analysis.clear();
        self.plans.clear();
        self.last_frame_matrices.take();
    }

    /// Feed `state` the filter banks' history, the slots held between them and
    /// each object's last matrix, which the next frame's ramp starts from; an
    /// object that is inactive keeps its matrix until it is active again.
    ///
    /// `inverse_history` is left out: it spares an object that has never been
    /// active the synthesis of its silence. The bank of one that was active
    /// long ago holds nothing but zeros, as that of one that never was, and
    /// gives the same silence. The rest is rewritten by every frame.
    pub(crate) fn hash_carried(&self, state: &mut StateHasher) {
        state.write_usize(self.prev_matrix.len());
        for matrix in &self.prev_matrix {
            state.write_usize(matrix.len());
            for gains in matrix {
                state.samples(gains);
            }
        }
        state.write_usize(self.forward_qmf.len());
        for bank in &self.forward_qmf {
            bank.hash_forward(state);
        }
        for hold in &self.downmix_hold {
            hold.hash_carried(state);
        }
        for bank in &self.inverse_qmf {
            bank.hash_inverse(state);
        }
    }

    pub fn decode_frame(
        &mut self,
        core: &CorePcmFrame,
        joc: &JocPayload,
    ) -> Result<Vec<Vec<f32>>, ParseError> {
        let mut objects = Vec::new();
        self.decode_frame_into(core, joc, &mut objects)?;
        Ok(objects)
    }

    pub fn decode_frame_into(
        &mut self,
        core: &CorePcmFrame,
        joc: &JocPayload,
        objects: &mut Vec<Vec<f32>>,
    ) -> Result<(), ParseError> {
        let samples = core.samples_per_channel();
        if samples == 0 || !samples.is_multiple_of(QMF_SUBBANDS) {
            return Err(ParseError::InvalidHeader("joc-frame-samples"));
        }

        let input_indices = map_input_channel_indices(core, joc.downmix_config, joc.channel_count)?;
        let timeslots = samples / QMF_SUBBANDS;
        self.reconfigure(joc.channel_count, joc.object_count);
        self.build_frame_matrices(joc, timeslots)?;
        prepare_object_output_buffers(objects, joc.object_count, samples);
        self.analysis.resize(joc.channel_count, QmfSubbands::zero());

        // The filter banks and the mixing are plain float loops; built for
        // AVX2 they run on 256-bit vectors, for AVX-512 on 512-bit ones. Same
        // operations in the same order per element - no FMA is enabled - so
        // the result is bit-identical either way; CPUs without AVX-512 take
        // the AVX2 build, those without AVX2 the baseline one.
        #[cfg(target_arch = "x86_64")]
        if self.use_avx512() {
            // SAFETY: `use_avx512` is only true on a CPU that supports the
            // AVX-512 features the function is compiled with.
            unsafe {
                self.reconstruct_timeslots_avx512(core, joc, &input_indices, timeslots, objects)
            };
            return Ok(());
        }
        #[cfg(target_arch = "x86_64")]
        if self.use_avx2() {
            // SAFETY: `use_avx2` is only true on a CPU that supports AVX2.
            unsafe {
                self.reconstruct_timeslots_avx2(core, joc, &input_indices, timeslots, objects)
            };
            return Ok(());
        }
        self.reconstruct_timeslots(core, joc, &input_indices, timeslots, objects);
        Ok(())
    }

    #[cfg(target_arch = "x86_64")]
    fn use_avx512(&self) -> bool {
        #[cfg(test)]
        if self.widest.is_some_and(|widest| widest < Isa::Avx512) {
            return false;
        }
        std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx512bw")
            && std::arch::is_x86_feature_detected!("avx512dq")
            && std::arch::is_x86_feature_detected!("avx512vl")
    }

    #[cfg(target_arch = "x86_64")]
    fn use_avx2(&self) -> bool {
        #[cfg(test)]
        if self.widest.is_some_and(|widest| widest < Isa::Avx2) {
            return false;
        }
        std::arch::is_x86_feature_detected!("avx2")
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,avx512f,avx512bw,avx512dq,avx512vl")]
    fn reconstruct_timeslots_avx512(
        &mut self,
        core: &CorePcmFrame,
        joc: &JocPayload,
        input_indices: &[usize],
        timeslots: usize,
        objects: &mut [Vec<f32>],
    ) {
        self.reconstruct_timeslots(core, joc, input_indices, timeslots, objects);
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn reconstruct_timeslots_avx2(
        &mut self,
        core: &CorePcmFrame,
        joc: &JocPayload,
        input_indices: &[usize],
        timeslots: usize,
        objects: &mut [Vec<f32>],
    ) {
        self.reconstruct_timeslots(core, joc, input_indices, timeslots, objects);
    }

    /// Analyse the core into subbands, hold them back and undo the encoder's
    /// phase shift, mix each object's subbands from them and synthesise the
    /// objects, one QMF slot at a time.
    #[inline(always)]
    fn reconstruct_timeslots(
        &mut self,
        core: &CorePcmFrame,
        joc: &JocPayload,
        input_indices: &[usize],
        timeslots: usize,
        objects: &mut [Vec<f32>],
    ) {
        let analysis = &mut self.analysis[..joc.channel_count];

        for timeslot in 0..timeslots {
            let sample_offset = timeslot * QMF_SUBBANDS;
            for (joc_channel, core_channel) in input_indices.iter().enumerate() {
                analysis[joc_channel] = self.forward_qmf[joc_channel].process_forward(
                    &core.fullband_channels[*core_channel]
                        [sample_offset..sample_offset + QMF_SUBBANDS],
                );
                self.downmix_hold[joc_channel].step(
                    &mut analysis[joc_channel],
                    is_phase_shifted(joc.downmix_config, joc_channel),
                );
            }

            // Zero gains can be skipped only for finite inputs.
            let mut max_bits = 0;
            for x in analysis.iter() {
                for i in 0..QMF_SUBBANDS {
                    max_bits = max_bits
                        .max(x.real[i].abs().to_bits())
                        .max(x.imaginary[i].abs().to_bits());
                }
            }
            let finite = max_bits < f32::INFINITY.to_bits();
            for object_index in 0..joc.object_count {
                let active = joc.objects[object_index].active;

                let output =
                    &mut objects[object_index][sample_offset..sample_offset + QMF_SUBBANDS];
                if !active && !self.inverse_history[object_index] {
                    output.fill(0.0);
                    continue;
                }

                let plan = &self.plans[object_index];
                let mixed = if plan.silent && finite {
                    QmfSubbands::zero()
                } else {
                    plan.gains(&self.mix_matrix[object_index], timeslot)
                        .apply(analysis)
                };

                self.inverse_qmf[object_index].process_inverse(&mixed, output);
                if joc.gain != 1.0 {
                    for sample in output.iter_mut() {
                        *sample *= joc.gain;
                    }
                }
                if active {
                    self.inverse_history[object_index] = true;
                }
            }
        }
    }

    pub fn last_frame_matrices(&self) -> &JocObjectMatrices {
        self.last_frame_matrices.get_or_init(|| {
            self.plans
                .iter()
                .zip(&self.mix_matrix)
                .map(|(plan, mix)| {
                    (0..plan.timeslots)
                        .map(|t| {
                            let mut matrix = vec![[0.0; QMF_SUBBANDS]; plan.start.len()];
                            match plan.gains(mix, t) {
                                Gains::Zero => {}
                                Gains::Step(source) => copy_matrix(&mut matrix, source),
                                Gains::Ramp(a, b, t) => lerp_matrix(&mut matrix, a, b, t),
                            }
                            matrix
                        })
                        .collect()
                })
                .collect()
        })
    }

    fn reconfigure(&mut self, channel_count: usize, object_count: usize) {
        self.forward_qmf
            .resize_with(channel_count, QuadratureMirrorFilterBank::new);
        if self.forward_qmf.len() > channel_count {
            self.forward_qmf.truncate(channel_count);
        }
        self.downmix_hold
            .resize_with(channel_count, DownmixHold::new);

        self.inverse_qmf
            .resize_with(object_count, QuadratureMirrorFilterBank::new);
        if self.inverse_qmf.len() > object_count {
            self.inverse_qmf.truncate(object_count);
        }

        self.inverse_history.resize(object_count, false);
        if self.inverse_history.len() > object_count {
            self.inverse_history.truncate(object_count);
        }
        self.analysis.resize(channel_count, QmfSubbands::zero());
        if self.analysis.len() > channel_count {
            self.analysis.truncate(channel_count);
        }

        self.prev_matrix
            .resize_with(object_count, || vec![[0.0; QMF_SUBBANDS]; channel_count]);
        if self.prev_matrix.len() > object_count {
            self.prev_matrix.truncate(object_count);
        }
        for object in &mut self.prev_matrix {
            object.resize(channel_count, [0.0; QMF_SUBBANDS]);
            if object.len() > channel_count {
                object.truncate(channel_count);
            }
        }

        self.mix_matrix.resize_with(object_count, || {
            [
                vec![[0.0; QMF_SUBBANDS]; channel_count],
                vec![[0.0; QMF_SUBBANDS]; channel_count],
            ]
        });
        if self.mix_matrix.len() > object_count {
            self.mix_matrix.truncate(object_count);
        }
        for object in &mut self.mix_matrix {
            for slot in object {
                slot.resize(channel_count, [0.0; QMF_SUBBANDS]);
                if slot.len() > channel_count {
                    slot.truncate(channel_count);
                }
            }
        }
    }

    fn build_frame_matrices(
        &mut self,
        joc: &JocPayload,
        timeslots: usize,
    ) -> Result<(), ParseError> {
        self.last_frame_matrices.take();
        self.plans.resize_with(joc.object_count, FrameMix::default);
        for plan in &mut self.plans {
            plan.timeslots = 0;
        }
        for object_index in 0..joc.object_count {
            let object = joc
                .objects
                .get(object_index)
                .ok_or(ParseError::InvalidHeader("joc-object"))?;
            let prev_matrix = &mut self.prev_matrix[object_index];
            let mix_matrix = &mut self.mix_matrix[object_index];
            let plan = &mut self.plans[object_index];
            decode_parameter_points(mix_matrix, &mut plan.offsets, object, joc.channel_count)?;
            plan.start.clone_from(prev_matrix);
            plan.timeslots = timeslots;
            plan.points = if object.active { object.data_points } else { 0 };
            plan.steep = object.steep_slope;
            plan.silent = plan.points == 0
                || plan
                    .start
                    .iter()
                    .chain(mix_matrix[..plan.points].iter().flatten())
                    .flatten()
                    .all(|v| *v == 0.0);
            if object.active {
                copy_matrix(prev_matrix, &mix_matrix[object.data_points - 1]);
            }
        }
        Ok(())
    }
}

fn prepare_object_output_buffers(output: &mut Vec<Vec<f32>>, object_count: usize, samples: usize) {
    output.resize_with(object_count, Vec::new);
    if output.len() > object_count {
        output.truncate(object_count);
    }
    for channel in output.iter_mut() {
        if channel.len() != samples {
            channel.resize(samples, 0.0);
        }
    }
}

#[cfg(test)]
fn build_object_timeslots(
    prev_matrix: &mut SubbandMatrix,
    mix_matrix: &[SubbandMatrix; 2],
    timeslot_offsets: [u8; 2],
    object: &JocObject,
    timeslots: usize,
    output: &mut TimeslotMatrices,
) -> Result<(), ParseError> {
    if !object.active {
        zero_timeslot_matrices(output);
        return Ok(());
    }

    if object.data_points == 1 {
        if object.steep_slope {
            // Two regions, and only two: the previous matrix up to the
            // transmitted timeslot offset, this frame's from there on. With a
            // single data point there is no second matrix to switch to.
            let split = (timeslot_offsets[0] as usize).min(timeslots);
            for (timeslot, matrix) in output.iter_mut().enumerate() {
                if timeslot < split {
                    copy_matrix(matrix, prev_matrix.as_slice());
                } else {
                    copy_matrix(matrix, mix_matrix[0].as_slice());
                }
            }
        } else {
            for (timeslot, matrix) in output.iter_mut().enumerate() {
                let lerp = (timeslot + 1) as f32 / timeslots as f32;
                lerp_matrix(matrix, prev_matrix, &mix_matrix[0], lerp);
            }
        }
    } else if object.steep_slope {
        // Three regions, one boundary per transmitted offset.
        for (timeslot, matrix) in output.iter_mut().enumerate() {
            if timeslot < timeslot_offsets[0] as usize {
                copy_matrix(matrix, prev_matrix.as_slice());
            } else if timeslot < timeslot_offsets[1] as usize {
                copy_matrix(matrix, mix_matrix[0].as_slice());
            } else {
                copy_matrix(matrix, mix_matrix[1].as_slice());
            }
        }
    } else {
        let first_half = (timeslots >> 1).max(1);
        for (timeslot, matrix) in output.iter_mut().enumerate() {
            if timeslot < first_half {
                let lerp = (timeslot + 1) as f32 / first_half as f32;
                lerp_matrix(matrix, prev_matrix, &mix_matrix[0], lerp);
            } else {
                let second_len = (timeslots - first_half).max(1);
                let lerp = (timeslot + 1 - first_half) as f32 / second_len as f32;
                lerp_matrix(matrix, &mix_matrix[0], &mix_matrix[1], lerp);
            }
        }
    }

    copy_matrix(prev_matrix, mix_matrix[object.data_points - 1].as_slice());
    Ok(())
}

#[cfg(test)]
fn zero_timeslot_matrices(output: &mut TimeslotMatrices) {
    for timeslot in output.iter_mut() {
        for channel in timeslot.iter_mut() {
            *channel = [0.0; QMF_SUBBANDS];
        }
    }
}

/// The bed channels the reconstruction reads, in `joc_channel_idx` order.
///
/// Clause 6.3.2.2 table 47 gives every `joc_dmx_config_idx` its own downmix.
/// L, R, C, Ls and Rs are the same in all of them; only the pair a
/// seven-channel downmix adds moves, and which pair that is the configuration
/// alone says - the back pair for 7.X, the top front pair for the two
/// "5.X + 2". So 3 reads the channels 0 does, and 4 those 2 does. The 90 degree
/// phase shift that sets them apart is not in the coefficients, which are real
/// gains, and TS 103 420 does not say what a decoder does about it:
/// [`DownmixHold`] undoes it once the channels are analysed.
///
/// A channel the configuration declares and the bed does not carry is an
/// error, not something to substitute for. The 5.1 downmix of a 7.1 bed has
/// Ls = Ls + Lb, so handing that one array to both the Ls and the Lb input is
/// not an approximation of the missing channel: it applies two coefficients
/// that meant different things to the same signal, and doubles what the
/// surrounds contribute to every object.
fn map_input_channel_indices(
    core: &CorePcmFrame,
    downmix_config: u8,
    channel_count: usize,
) -> Result<Vec<usize>, ParseError> {
    let extension: &[BedChannel] = match downmix_config {
        0 | 3 => &[],
        1 => &JOC_INPUT_BACK_PAIR,
        2 | 4 => &JOC_INPUT_TOP_FRONT_PAIR,
        _ => return Err(ParseError::UnsupportedFeature("joc_dmx_config_idx")),
    };
    if channel_count > JOC_INPUT_BASE.len() + extension.len() {
        return Err(ParseError::UnsupportedFeature("joc-channel-count"));
    }
    JOC_INPUT_BASE
        .iter()
        .chain(extension)
        .take(channel_count)
        .map(|channel| {
            core.fullband_channel_order
                .iter()
                .position(|candidate| candidate == channel)
                .ok_or(ParseError::UnsupportedFeature("joc-input-layout"))
        })
        .collect()
}

/// The dequantization step of clause 6.6.4 Pseudocode 5, which scales a
/// quantized coefficient by `820 / (4096 * (1 + joc_num_quant_idx))`.
///
/// That is 0,2001953125 on the coarse quantizer and 0,10009765625 on the fine
/// one - close enough to 0,2 and 0,1 to read like them, but 0,098 % short if
/// they are used instead, which leaves every non-zero coefficient in both the
/// dense and the sparse path slightly wrong. Both values are dyadic, so the
/// division is exact in binary floating point rather than merely close.
///
/// The successor codec keeps the same step: A-JOC's wet quantizer in ETSI
/// TS 103 190-2 tables 46 and 47 is 2,001953125/10 and 2,00195313/20, the same
/// two numbers.
fn dequantization_step(quantization_table: usize) -> f32 {
    820.0 / (4096.0 * (1 + quantization_table) as f32)
}

fn decode_parameter_points(
    mix_matrix: &mut [SubbandMatrix; 2],
    timeslot_offsets: &mut [u8; 2],
    object: &JocObject,
    channel_count: usize,
) -> Result<(), ParseError> {
    if !object.active {
        return Ok(());
    }

    let quantization_table = object
        .quantization_table
        .ok_or(ParseError::InvalidHeader("joc_num_quant_idx"))?
        as usize;
    let bands = object.bands;
    let data_points = object.data_points;
    if !(1..=2).contains(&data_points)
        || object.timeslot_offsets.len() > 2
        || bands > QMF_SUBBANDS
        || quantization_table > 1
    {
        return Err(ParseError::InvalidHeader("joc-object-parameters"));
    }
    let data = object
        .data
        .as_ref()
        .ok_or(ParseError::InvalidHeader("joc-object-data"))?;

    if object.steep_slope {
        for (slot, offset) in object.timeslot_offsets.iter().copied().enumerate() {
            timeslot_offsets[slot] = offset;
        }
    }

    match data {
        JocObjectData::Dense { matrices } => {
            if matrices.len() != data_points {
                return Err(ParseError::InvalidHeader("joc_dense_points"));
            }
            let gain_step = dequantization_step(quantization_table);
            // Both quantizers have binary-exact steps (205 / 1024 or
            // 205 / 2048). Even a u16 delta plus 191, times 205, fits
            // in 24 significant bits. Wrap in step units before scaling.
            let center = (quantization_table as i32 + 1) * 48;
            let steps = 2 * center;
            for (data_point, source) in matrices.iter().enumerate() {
                if source.len() != channel_count {
                    return Err(ParseError::InvalidHeader("joc_dense_channels"));
                }
                for (channel_index, source_channel) in source.iter().enumerate() {
                    if source_channel.len() != bands {
                        return Err(ParseError::InvalidHeader("joc_dense_bands"));
                    }
                    let channel = &mut mix_matrix[data_point][channel_index];
                    let mut current = center;
                    for (band_index, &value) in source_channel.iter().enumerate() {
                        current += i32::from(value);
                        current = if current < 2 * steps {
                            if current >= steps {
                                current - steps
                            } else {
                                current
                            }
                        } else {
                            current % steps
                        };
                        channel[band_index] = (current - center) as f32 * gain_step;
                    }
                }
            }
        }
        JocObjectData::Sparse {
            channel_indices,
            vectors,
        } => {
            if channel_indices.len() != data_points || vectors.len() != data_points {
                return Err(ParseError::InvalidHeader("joc_sparse_points"));
            }
            // Clause 6.6.2 Pseudocode 2. Sparse mode sources each parameter band
            // from exactly one input channel, so instead of a coefficient per
            // channel it transmits the channel to use and a single coefficient.
            // Both arrive differentially, as steps around the previous band.
            //
            // Three things about that pseudocode do not survive contact with
            // real streams, and between them they are why this path used to be
            // stubbed out. Each was settled on eleven E-AC-3 JOC streams
            // carrying 1 940 sparse frames between them - 29 100 sparse
            // objects, all on the coarse quantizer - by comparing every one
            // against the nearest dense frame on each side, which cannot have
            // moved much in 32 ms. The figures below are that correlation. For
            // scale, one dense frame predicts the next at 0,714 on the same
            // measure, so the 0,667 this code reaches is most of what the
            // measure allows, while Pseudocode 2 read exactly as printed
            // scores 0,047 - no agreement at all.
            //
            // Pseudocode 2 uses one `offset` - 50, or 100 for the fine
            // quantizer - for two different jobs, and only one of them is right.
            //
            // As the value the chain starts from it is correct as published.
            // Raising it improves agreement smoothly up to 0,667 at 50 and then
            // collapses to -0,312 at 51, because 50 is the largest start the
            // coded chains survive: the same 111 911 bands wrap past the top of
            // the quantizer at every start from 45 to 50, and 2 287 more do at
            // 51. Pseudocode 3 beside it seeds the dense chain from a different
            // constant - 48 or 96, the quantizer's zero - so the sparse 50 is a
            // deliberate coded offset and not a drafting slip.
            //
            // As the value every *other* channel takes it is wrong, because
            // clause 6.6.4 dequantizes about joc_num_quant/2 - 48 or 96 - so an
            // unnamed channel would come out at a gain of 0,4, at either
            // quantizer, rather than silent, which is the opposite of sparse.
            // Filling those channels with the quantizer's zero instead scores
            // 0,667 against 0,648. The successor tool agrees: A-JOC, in ETSI
            // TS 103 190-2, fills the channels its sparse mask does not select
            // with (nquant-1)/2, which its dequantization table maps to exactly
            // 0, and clause 6.3.6.2.6 says an untransmitted matrix element
            // "shall be set to a default value of 0,0" because that input "is
            // not mixed into the reconstruction". So the chain starts at 50/100
            // and unnamed channels take the quantizer's zero.
            //
            // Its channel step is written as the sum of two *transmitted*
            // indices, `joc_channel_idx[pb-1] + joc_channel_idx[pb]`. Read that
            // way an unbroken run of zeroes walks the object off its channel
            // after one band. Read as a running total - what the accumulator's
            // own name, joc_channel_idx_mod, points at, and what makes the 1-bit
            // Huffman codeword for a step of zero mean "same channel as the last
            // band" - agreement nearly triples (0,233 to 0,667). So the step
            // applies to the previous band's *resolved* channel.
            //
            // Its coefficient step is written as `joc_mix_mtx_q[ch][pb-1]` for
            // the named channel, which restarts the chain from whatever that
            // channel last held - the fill value - every time the object moves
            // to a different channel. The chain belongs to the object rather
            // than to the channel: carrying it across those moves agrees better
            // (0,667 against 0,557) and lands fewer bands on the quantizer's
            // rails.
            let gain_step = dequantization_step(quantization_table);
            // joc_num_quant, and the quantized value that clause 6.6.4
            // dequantizes to a gain of zero.
            let quantization_steps = (quantization_table as i32 + 1) * 96;
            let center = quantization_steps / 2;
            // The chain's own starting point, the `offset` Pseudocode 2
            // publishes: two coarse steps above that zero, four fine ones, and
            // a gain of 0,4 either way.
            let chain_offset = (quantization_table as i32 + 1) * 50;

            for data_point in 0..data_points {
                if channel_indices[data_point].len() != bands || vectors[data_point].len() != bands
                {
                    return Err(ParseError::InvalidHeader("joc_sparse_bands"));
                }
                let mut carried = chain_offset;
                let mut source_channel = 0usize;
                for band_index in 0..bands {
                    let step = channel_indices[data_point][band_index] as usize;
                    source_channel = if band_index == 0 {
                        step
                    } else {
                        (source_channel + step) % channel_count
                    };
                    if source_channel >= channel_count {
                        return Err(ParseError::InvalidHeader("joc_channel_idx"));
                    }

                    let step = vectors[data_point][band_index] as i32;
                    carried = (carried + step).rem_euclid(quantization_steps);
                    for (channel_index, channel) in mix_matrix[data_point][..channel_count]
                        .iter_mut()
                        .enumerate()
                    {
                        // Only the named channel carries the object; the rest of
                        // the column is silent, not offset.
                        let quantized = if channel_index == source_channel {
                            carried
                        } else {
                            center
                        };
                        channel[band_index] = (quantized - center) as f32 * gain_step;
                    }
                }
            }
        }
    }

    // The matrices above hold one value per parameter band; the reconstruction
    // needs one per QMF subband (ETSI TS 103 420 table 54). Expand them once
    // here, so the per-timeslot loops downstream stay straight copies and lerps
    // instead of re-gathering through the mapping on every slot. Walking the
    // subbands top-down makes the expansion safe in place: a band never starts
    // above its own index, so `mapping[subband] <= subband` and the source slot
    // is always still unexpanded when it is read.
    let bands_index = object
        .bands_index
        .ok_or(ParseError::InvalidHeader("joc_num_bands_idx"))? as usize;
    let mapping = expanded_parameter_band_mapping(bands_index)?;
    for matrix in mix_matrix.iter_mut().take(data_points) {
        for channel in matrix.iter_mut() {
            for subband in (0..QMF_SUBBANDS).rev() {
                channel[subband] = channel[mapping[subband] as usize];
            }
        }
    }
    Ok(())
}

fn expanded_parameter_band_mapping(
    bands_index: usize,
) -> Result<&'static [u8; QMF_SUBBANDS], ParseError> {
    static CACHE: OnceLock<[[u8; QMF_SUBBANDS]; 8]> = OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        let mut expanded = [[0u8; QMF_SUBBANDS]; 8];
        for (index, boundaries) in JOC_PARAMETER_BAND_BOUNDARIES.iter().enumerate() {
            for subband in 0..QMF_SUBBANDS {
                let parameter_band = match boundaries.binary_search(&(subband as u8)) {
                    Ok(found) => found,
                    Err(insert) => insert.saturating_sub(1),
                };
                expanded[index][subband] = parameter_band as u8;
            }
        }
        expanded
    });
    cache
        .get(bands_index)
        .ok_or(ParseError::InvalidHeader("joc_num_bands_idx"))
}

/// Both operands are indexed by subband: [`decode_parameter_points`] expands
/// every matrix it decodes before returning it, and `prev_matrix` only ever
/// holds copies of those.
fn copy_matrix(target: &mut SubbandMatrix, source: &[[f32; QMF_SUBBANDS]]) {
    for (dst, src) in target.iter_mut().zip(source.iter()) {
        *dst = *src;
    }
}

fn lerp_matrix(
    target: &mut SubbandMatrix,
    from: &[[f32; QMF_SUBBANDS]],
    to: &[[f32; QMF_SUBBANDS]],
    lerp: f32,
) {
    for ((dst, src_from), src_to) in target.iter_mut().zip(from.iter()).zip(to.iter()) {
        for subband in 0..QMF_SUBBANDS {
            dst[subband] = src_from[subband] + (src_to[subband] - src_from[subband]) * lerp;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_object_timeslots, decode_parameter_points, expanded_parameter_band_mapping,
        map_input_channel_indices,
    };

    /// The dequantization step of clause 6.6.4, 820 / (4096 * (1 + idx)) for
    /// joc_num_quant_idx = 0 and 1: one coarse step, and one fine step, half of
    /// it. The expected coefficients below are written as multiples of these
    /// rather than as the decimals they come to, so each can be checked by hand
    /// against the quantized values the test feeds in.
    const COARSE_STEP: f32 = 820.0 / 4096.0;
    const FINE_STEP: f32 = 820.0 / (4096.0 * 2.0);
    use crate::{BedChannel, CorePcmFrame, JOC_LATENCY_SAMPLES, JocObject, JocObjectData};

    /// A stream cannot show a part of the state missing from the fingerprint:
    /// a frame later the others are in step too.
    #[test]
    fn the_fingerprint_holds_both_filter_banks_the_hold_and_the_last_matrix() {
        use super::{JocObjectDecoderState, QMF_SUBBANDS, QmfSubbands, StateHasher};
        use std::hash::Hasher;
        type Change = fn(&mut JocObjectDecoderState);
        let print = |change: Change| {
            let mut state = JocObjectDecoderState::default();
            state.reconfigure(5, 2);
            change(&mut state);
            let mut hasher = StateHasher::default();
            state.hash_carried(&mut hasher);
            hasher.finish()
        };
        let changes: [Change; 6] = [
            |_| (),
            |state| state.prev_matrix[1][4][63] = 0.5,
            |state| {
                state.forward_qmf[4].process_forward(&[0.5; QMF_SUBBANDS]);
            },
            |state| state.downmix_hold[4].slots[9].imaginary[63] = 0.5,
            // The oldest value the next slot reads.
            |state| state.downmix_hold[4].lowest[1].1 = 0.5,
            |state| {
                let input = QmfSubbands {
                    real: [0.5; QMF_SUBBANDS],
                    imaginary: [0.0; QMF_SUBBANDS],
                };
                state.inverse_qmf[1].process_inverse(&input, &mut [0.0; QMF_SUBBANDS]);
            },
        ];
        let mut prints = changes.map(print).to_vec();
        prints.sort();
        prints.dedup();
        assert_eq!(prints.len(), changes.len());
        // The next slot pushes this one out before it reads any.
        assert_eq!(
            print(|state| state.downmix_hold[4].lowest[0].1 = 0.5),
            print(|_| ())
        );
    }

    /// A run started part-way through a stream fills the ring from another
    /// place than the decoder that ran from the start.
    #[test]
    fn the_fingerprint_does_not_depend_on_where_the_hold_stands() {
        use super::{DOWNMIX_HOLD_SLOTS, DownmixHold, QMF_SUBBANDS, QmfSubbands, StateHasher};
        use std::hash::Hasher;
        let print = |first: usize| {
            let mut hold = DownmixHold::new();
            for slot in first..100 {
                let mut slot = QmfSubbands {
                    real: [slot as f32; QMF_SUBBANDS],
                    imaginary: [-(slot as f32); QMF_SUBBANDS],
                };
                hold.step(&mut slot, true);
            }
            let mut hasher = StateHasher::default();
            hold.hash_carried(&mut hasher);
            hasher.finish()
        };
        let reach = 2 * DOWNMIX_HOLD_SLOTS;
        assert_eq!(print(0), print(100 - reach));
        assert_eq!(print(0), print(100 - reach - 3));
        assert_ne!(print(0), print(100 - reach + 1));
    }

    /// What a tone of `frequency` Hz in every downmix channel comes out as in
    /// objects made of one channel each: level, and phase in degrees once
    /// [`JOC_LATENCY_SAMPLES`] are taken off.
    fn tone_through_each_channel(downmix_config: u8, frequency: usize) -> Vec<(f64, f64)> {
        use super::{JocObjectDecoderState, JocPayload};
        const FRAME: usize = 1536;
        // One second at 48 kHz, whole periods of any whole frequency.
        const MEASURED: std::ops::Range<usize> = 4096..4096 + 48_000;
        let channels = if matches!(downmix_config, 0 | 3) {
            5
        } else {
            7
        };
        let joc = JocPayload {
            downmix_config,
            channel_count: channels,
            object_count: channels,
            gain: 1.0,
            sequence_counter: 1,
            objects: (0..channels)
                .map(|object| JocObject {
                    active: true,
                    bands_index: Some(0),
                    bands: 1,
                    sparse_coded: false,
                    quantization_table: Some(0),
                    steep_slope: false,
                    data_points: 1,
                    timeslot_offsets: Vec::new(),
                    data: Some(JocObjectData::Dense {
                        // Five coarse steps: a gain of 1.
                        matrices: vec![
                            (0..channels)
                                .map(|channel| vec![5 * u16::from(channel == object)])
                                .collect(),
                        ],
                    }),
                })
                .collect(),
        };
        let phase = |n: f64| std::f64::consts::TAU * frequency as f64 * n / 48_000.0;
        let mut state = JocObjectDecoderState::default();
        let mut sums = vec![(0.0, 0.0); channels];
        for start in (0..MEASURED.end).step_by(FRAME) {
            let tone: Vec<f32> = (start..start + FRAME)
                .map(|n| phase(n as f64).cos() as f32)
                .collect();
            let mut core = seven_channel_bed();
            core.fullband_channels.fill(tone);
            let objects = state.decode_frame(&core, &joc).expect("decode");
            for ((re, im), object) in sums.iter_mut().zip(&objects) {
                for (n, &y) in (start..).zip(object) {
                    if MEASURED.contains(&n) {
                        let at = phase(n as f64 - JOC_LATENCY_SAMPLES as f64);
                        *re += f64::from(y) * at.cos();
                        *im -= f64::from(y) * at.sin();
                    }
                }
            }
        }
        sums.iter()
            .map(|&(re, im)| (re.hypot(im) / 24_000.0, im.atan2(re).to_degrees()))
            .collect()
    }

    /// The operation of issue 210, after Apertaa's test there: Ls and Rs of
    /// configuration 3 come out turned back by 90 degrees at their own level,
    /// in step with the channels that are only held back. A plain -j in
    /// subband 0 would lose level in the bass. Below 60 Hz or so the encoder
    /// turns them by less, and only the level is checked.
    #[test]
    fn the_phase_shift_of_the_surrounds_is_undone_down_to_the_bass() {
        for frequency in [20, 45, 75, 120, 187, 375, 440, 1000, 9000] {
            for (channel, (level, phase)) in tone_through_each_channel(3, frequency)
                .into_iter()
                .enumerate()
            {
                let what = format!("{frequency} Hz, channel {channel}: {level} at {phase}");
                if matches!(channel, 3 | 4) {
                    assert!((level - 1.0).abs() < 0.06, "{what}");
                    assert!(frequency < 60 || (phase + 90.0).abs() < 3.0, "{what}");
                } else {
                    assert!((level - 1.0).abs() < 0.01, "{what}");
                    assert!(phase.abs() < 0.5, "{what}");
                }
            }
        }
    }

    /// Table 47 names the shift for configurations 3 and 4, and for the
    /// surrounds alone; every channel of every configuration is held back.
    #[test]
    fn only_the_surrounds_of_the_phase_shifted_configurations_are_turned() {
        for config in 0..5 {
            for (channel, (level, phase)) in tone_through_each_channel(config, 1000)
                .into_iter()
                .enumerate()
            {
                let turned = config >= 3 && matches!(channel, 3 | 4);
                let expected = if turned { -90.0 } else { 0.0 };
                assert!(
                    (level - 1.0).abs() < 0.01 && (phase - expected).abs() < 0.5,
                    "configuration {config}, channel {channel}: {level} at {phase}"
                );
            }
        }
    }

    #[test]
    fn fused_mix_and_diagnostics_match_the_expanded_matrices() {
        use super::{JocObjectDecoderState, JocPayload, QmfSubbands};
        let mut state = JocObjectDecoderState::default();
        state.reconfigure(5, 1);
        let mut previous = vec![[0.0; 64]; 5];
        let analysis: Vec<_> = (0..5)
            .map(|c| QmfSubbands {
                real: std::array::from_fn(|k| (k as f32 - 24.0) / (c + 3) as f32),
                imaginary: std::array::from_fn(|k| (k as f32 - 7.0) / (c + 7) as f32),
            })
            .collect();
        for (frame, (slots, points, steep, active)) in [
            (24, 1, false, true),
            (7, 2, false, true),
            (4, 1, true, false),
            (24, 2, true, true),
            (1, 2, false, true),
            (8, 1, true, true),
        ]
        .into_iter()
        .enumerate()
        {
            let object = JocObject {
                active,
                bands_index: Some(1),
                bands: 3,
                sparse_coded: false,
                quantization_table: Some((frame % 2) as u8),
                steep_slope: steep,
                data_points: points,
                timeslot_offsets: vec![2, 6][..points].to_vec(),
                data: Some(JocObjectData::Dense {
                    matrices: (0..points)
                        .map(|p| {
                            (0..5)
                                .map(|c| vec![((frame + p) * 5 + c) as u16, 91, 13])
                                .collect()
                        })
                        .collect(),
                }),
            };
            let payload = JocPayload {
                downmix_config: 0,
                channel_count: 5,
                object_count: 1,
                gain: 1.0,
                sequence_counter: 1,
                objects: vec![object],
            };
            state.build_frame_matrices(&payload, slots).unwrap();
            assert!(state.last_frame_matrices.get().is_none());
            let mut expanded = vec![vec![[0.0; 64]; 5]; slots];
            build_object_timeslots(
                &mut previous,
                &state.mix_matrix[0],
                [2, 6],
                &payload.objects[0],
                slots,
                &mut expanded,
            )
            .unwrap();
            assert_eq!(previous, state.prev_matrix[0]);
            assert_eq!(expanded, state.last_frame_matrices()[0]);
            for (slot, matrix) in expanded.iter().enumerate() {
                let mut expected = QmfSubbands::zero();
                for (x, g) in analysis.iter().zip(matrix) {
                    for k in 0..64 {
                        expected.real[k] += x.real[k] * g[k];
                        expected.imaginary[k] += x.imaginary[k] * g[k];
                    }
                }
                let actual = state.plans[0]
                    .gains(&state.mix_matrix[0], slot)
                    .apply(&analysis);
                assert_eq!(
                    expected.real.map(f32::to_bits),
                    actual.real.map(f32::to_bits)
                );
                assert_eq!(
                    expected.imaginary.map(f32::to_bits),
                    actual.imaginary.map(f32::to_bits)
                );
            }
        }
        state.reset();
        assert!(state.last_frame_matrices().is_empty());
    }

    #[test]
    fn parameter_band_mapping_expands_last_band() {
        let mapping = expanded_parameter_band_mapping(7).expect("mapping");
        assert_eq!(mapping[0], 0);
        assert_eq!(mapping[48], 22);
        assert_eq!(mapping[63], 22);
    }

    #[test]
    fn acmod7_core_layout_reorders_to_joc_input() {
        let frame = CorePcmFrame {
            sample_rate: 48_000,
            fullband_channel_order: vec![
                BedChannel::FrontLeft,
                BedChannel::Center,
                BedChannel::FrontRight,
                BedChannel::SurroundLeft,
                BedChannel::SurroundRight,
            ],
            fullband_channels: vec![vec![0.0; 64]; 5],
            lfe_channel: Some(vec![0.0; 64]),
        };

        let indices = map_input_channel_indices(&frame, 0, 5).expect("indices");
        assert_eq!(indices, vec![0, 2, 1, 3, 4]);
    }

    /// A bed carrying every position a seven-channel downmix can name, so the
    /// only thing that decides which two the reconstruction reads is the
    /// configuration.
    fn seven_channel_bed() -> CorePcmFrame {
        CorePcmFrame {
            sample_rate: 48_000,
            fullband_channel_order: vec![
                BedChannel::FrontLeft,
                BedChannel::Center,
                BedChannel::FrontRight,
                BedChannel::SurroundLeft,
                BedChannel::SurroundRight,
                BedChannel::RearLeft,
                BedChannel::RearRight,
                BedChannel::TopFrontLeft,
                BedChannel::TopFrontRight,
            ],
            fullband_channels: vec![vec![0.0; 64]; 9],
            lfe_channel: Some(vec![0.0; 64]),
        }
    }

    /// Table 47 gives configuration 1 the back pair as its sixth and seventh
    /// downmix channels, and configurations 2 and 4 the top front pair. The bed
    /// below carries both, so a mapper that reads the configuration lands on
    /// different channels for each and one that ignores it cannot.
    #[test]
    fn the_downmix_configuration_chooses_the_seventh_and_eighth_inputs() {
        let frame = seven_channel_bed();

        assert_eq!(
            map_input_channel_indices(&frame, 1, 7).expect("7.X maps"),
            vec![0, 2, 1, 3, 4, 5, 6],
            "configuration 1 is 7.X: its extension pair is Lb/Rb"
        );
        for config in [2, 4] {
            assert_eq!(
                map_input_channel_indices(&frame, config, 7).expect("5.X + 2 maps"),
                vec![0, 2, 1, 3, 4, 7, 8],
                "configuration {config} is 5.X + 2: its extension pair is Tfl/Tfr"
            );
        }
    }

    /// Configurations 3 and 4 differ from 0 and 2 by a 90 degree phase shift in
    /// the downmix the encoder made, not by the channels it is made of.
    #[test]
    fn the_phase_shifted_configurations_read_the_channels_they_mirror() {
        let frame = seven_channel_bed();
        assert_eq!(
            map_input_channel_indices(&frame, 3, 5).expect("mirrors 0"),
            map_input_channel_indices(&frame, 0, 5).expect("mirrors 0"),
        );
        assert_eq!(
            map_input_channel_indices(&frame, 4, 7).expect("mirrors 2"),
            map_input_channel_indices(&frame, 2, 7).expect("mirrors 2"),
        );
    }

    /// A bed that cannot supply a declared downmix channel is an error, not a
    /// reason to hand the reconstruction the nearest channel twice.
    #[test]
    fn a_bed_missing_a_declared_downmix_channel_is_rejected() {
        let five_one = CorePcmFrame {
            sample_rate: 48_000,
            fullband_channel_order: vec![
                BedChannel::FrontLeft,
                BedChannel::FrontRight,
                BedChannel::Center,
                BedChannel::SurroundLeft,
                BedChannel::SurroundRight,
            ],
            fullband_channels: vec![vec![0.0; 64]; 5],
            lfe_channel: Some(vec![0.0; 64]),
        };
        assert!(
            map_input_channel_indices(&five_one, 1, 7).is_err(),
            "5.1 cannot stand in for the back pair configuration 1 declares"
        );

        // And the reverse: a bed with the back pair but no height cannot serve
        // the configurations whose extension is Tfl/Tfr, which is exactly what
        // a mapper hard-wired to the back pair would let through.
        let seven_one = CorePcmFrame {
            fullband_channel_order: vec![
                BedChannel::FrontLeft,
                BedChannel::FrontRight,
                BedChannel::Center,
                BedChannel::SurroundLeft,
                BedChannel::SurroundRight,
                BedChannel::RearLeft,
                BedChannel::RearRight,
            ],
            fullband_channels: vec![vec![0.0; 64]; 7],
            ..five_one
        };
        for config in [2, 4] {
            assert!(
                map_input_channel_indices(&seven_one, config, 7).is_err(),
                "configuration {config} reads Tfl/Tfr, which this bed does not carry"
            );
        }
        assert!(
            map_input_channel_indices(&seven_one, 1, 7).is_ok(),
            "the same bed does satisfy configuration 1"
        );
    }

    /// Five-channel configurations have no extension pair to take a sixth and
    /// seventh input from, whatever the bed carries.
    #[test]
    fn a_five_channel_configuration_cannot_declare_seven_inputs() {
        let frame = seven_channel_bed();
        for config in [0, 3] {
            assert!(map_input_channel_indices(&frame, config, 7).is_err());
        }
    }

    /// Clause 6.6.2 Pseudocode 2 as this decoder reads it, worked through by
    /// hand.
    ///
    /// Point 0 names channel 0 and then steps by 1 and 0, so its bands land on
    /// channels 0, 1 and 1. The coefficient chain starts at the transmitted
    /// offset of 50 and never restarts: 50+4, then 54+5 even though that band
    /// moved to another channel, then 59+6, each dequantized about the
    /// quantizer's zero of 48. Band 1 is the load-bearing one - restarting the
    /// chain for the newly named channel would make it 1,4 instead of 2,2.
    /// Point 1 names channels 1, 1 and 2 and starts its own chain.
    #[test]
    fn sparse_joc_carries_its_chain_across_a_channel_change() {
        let object = JocObject {
            active: true,
            bands_index: Some(1),
            bands: 3,
            sparse_coded: true,
            quantization_table: Some(0),
            steep_slope: false,
            data_points: 2,
            timeslot_offsets: Vec::new(),
            data: Some(JocObjectData::Sparse {
                channel_indices: vec![vec![0, 1, 0], vec![1, 0, 1]],
                vectors: vec![vec![4, 5, 6], vec![7, 8, 9]],
            }),
        };

        let mut mix_matrix = [vec![[1.0; 64]; 5], vec![[2.0; 64]; 5]];
        let mut timeslot_offsets = [0; 2];
        decode_parameter_points(&mut mix_matrix, &mut timeslot_offsets, &object, 5)
            .expect("points");

        // Table 54, three-band column: subband 0 is band 0, subbands 3 to 13
        // are band 1, and everything from 14 up is band 2 - so each band's
        // value, once decoded, is expected across the whole row it covers, not
        // just at the raw parameter-band slot it was computed into.
        const BAND_1: usize = 3;
        const BAND_2: usize = 14;

        // Dequantized at clause 6.6.4's exact 820/4096 per step, so 6, 11 and
        // 17 steps above the quantizer's zero on point 0, and 9, 17 and 26 on
        // point 1.
        let expected_point_0 = [
            [6.0 * COARSE_STEP, 0.0, 0.0],
            [0.0, 11.0 * COARSE_STEP, 17.0 * COARSE_STEP],
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0],
        ];
        let expected_point_1 = [
            [0.0, 0.0, 0.0],
            [9.0 * COARSE_STEP, 17.0 * COARSE_STEP, 0.0],
            [0.0, 0.0, 26.0 * COARSE_STEP],
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0],
        ];
        for (channel, expected) in mix_matrix[0].iter().zip(expected_point_0) {
            assert!(
                (channel[0] - expected[0]).abs() < 1e-6,
                "{channel:?} {expected:?}"
            );
            for subband in [BAND_1, 13] {
                assert!(
                    (channel[subband] - expected[1]).abs() < 1e-6,
                    "{channel:?} {expected:?}"
                );
            }
            for subband in [BAND_2, 63] {
                assert!(
                    (channel[subband] - expected[2]).abs() < 1e-6,
                    "{channel:?} {expected:?}"
                );
            }
        }
        for (channel, expected) in mix_matrix[1].iter().zip(expected_point_1) {
            assert!(
                (channel[0] - expected[0]).abs() < 1e-6,
                "{channel:?} {expected:?}"
            );
            for subband in [BAND_1, 13] {
                assert!(
                    (channel[subband] - expected[1]).abs() < 1e-6,
                    "{channel:?} {expected:?}"
                );
            }
            for subband in [BAND_2, 63] {
                assert!(
                    (channel[subband] - expected[2]).abs() < 1e-6,
                    "{channel:?} {expected:?}"
                );
            }
        }
    }

    /// The dense chain wraps in floating point, against a `max` that is itself
    /// a multiple of the step, so the step has to be exact or the wrap lands on
    /// the wrong side.
    ///
    /// 820/4096 is 205/1024, a dyadic rational, so `48 * step` and every
    /// `value * step` are exact in f32 and the modulo agrees with the integer
    /// arithmetic clause 6.6.2 actually specifies. 0,2 is not representable in
    /// binary, and the accumulated rounding pushes chains across the boundary:
    /// a band that should sit near the top of the quantizer comes back near the
    /// bottom, a gain error of the whole 19,2 range rather than the 0,098 % the
    /// wrong constant suggests.
    ///
    /// This drives [`decode_parameter_points`] itself rather than repeating the
    /// arithmetic beside it, so it holds the decoder to the integer-space
    /// result and not merely to whatever expression the dense branch currently
    /// happens to contain. Every start value on both quantizers is swept, and
    /// the two deltas after it carry the chain past the top of the range, so
    /// the first band exercises the `offset + value` branch and the two after
    /// it the running one. The golden fixture decodes the fine quantizer's
    /// dense path too, but only this sweep pins its arithmetic band by band.
    #[test]
    fn dense_decode_wraps_exactly_like_the_integer_quantizer() {
        // Table 54's three-band column: band 0 covers subband 0, band 1 starts
        // at 3 and band 2 at 14, so each band's decoded value is read off the
        // subband its row begins at.
        const BAND_SUBBAND: [usize; 3] = [0, 3, 14];

        for quantization_table in 0..2u8 {
            let steps = (quantization_table as i32 + 1) * 96;
            let center = steps / 2;
            let step = super::dequantization_step(quantization_table as usize);

            for first in 0..steps {
                // Two deltas that walk the chain over the top of the quantizer
                // from wherever `first` left it.
                let deltas = [first as u16, (steps - 7) as u16, 11];
                let object = JocObject {
                    active: true,
                    bands_index: Some(1),
                    bands: 3,
                    sparse_coded: false,
                    quantization_table: Some(quantization_table),
                    steep_slope: false,
                    data_points: 1,
                    timeslot_offsets: Vec::new(),
                    data: Some(JocObjectData::Dense {
                        matrices: vec![vec![deltas.to_vec()]],
                    }),
                };

                let mut mix_matrix = [vec![[0.0; 64]; 1], vec![[0.0; 64]; 1]];
                let mut timeslot_offsets = [0; 2];
                decode_parameter_points(&mut mix_matrix, &mut timeslot_offsets, &object, 1)
                    .expect("points");

                let mut quantized = center;
                for (band, delta) in deltas.iter().enumerate() {
                    quantized = (quantized + *delta as i32) % steps;
                    let expected = (quantized - center) as f32 * step;
                    let decoded = mix_matrix[0][0][BAND_SUBBAND[band]];
                    assert_eq!(
                        decoded, expected,
                        "quant {quantization_table}, first {first}, band {band}: \
                         {decoded} != {expected}"
                    );
                }
            }
        }
    }

    /// A step that walks past the last channel wraps, and a coefficient step
    /// that walks past the quantizer's top wraps too - clause 6.6.2 takes both
    /// modulo, so a chain near the top of the range reappears at the bottom
    /// rather than saturating.
    #[test]
    fn sparse_joc_wraps_channel_and_coefficient_steps() {
        let object = JocObject {
            active: true,
            bands_index: Some(1),
            bands: 3,
            sparse_coded: true,
            quantization_table: Some(0),
            steep_slope: false,
            data_points: 1,
            timeslot_offsets: Vec::new(),
            // Channel 4 stepped by 3 wraps round to channel 2. The chain wraps
            // on every band too: 50+90 to 44, 44+90 to 38, 38+90 to 32.
            data: Some(JocObjectData::Sparse {
                channel_indices: vec![vec![4, 3, 0]],
                vectors: vec![vec![90, 90, 90]],
            }),
        };

        // Seeded with a value no band should leave behind, so "silent" below
        // means the decode wrote a zero rather than that nothing was written.
        let mut mix_matrix = [vec![[7.0; 64]; 5], vec![[7.0; 64]; 5]];
        let mut timeslot_offsets = [0; 2];
        decode_parameter_points(&mut mix_matrix, &mut timeslot_offsets, &object, 5)
            .expect("points");

        // Table 54, three-band column: subband 0 is band 0, subbands 3 to 13
        // are band 1, and everything from 14 up is band 2 - each band's value
        // is expected across the whole row it covers, not just the raw
        // parameter-band slot it was computed into.
        const BAND_1: usize = 3;
        const BAND_2: usize = 14;

        // Band 0 on channel 4: (50 + 90) % 96 = 44, so (44 - 48) * 820/4096.
        assert!((mix_matrix[0][4][0] + 4.0 * COARSE_STEP).abs() < 1e-6);
        assert!((mix_matrix[0][4][2] + 4.0 * COARSE_STEP).abs() < 1e-6);
        // Band 1 moves to channel 2 and the chain carries: (44 + 90) % 96 = 38.
        assert!((mix_matrix[0][2][BAND_1] + 10.0 * COARSE_STEP).abs() < 1e-6);
        assert!((mix_matrix[0][2][13] + 10.0 * COARSE_STEP).abs() < 1e-6);
        // Band 2 stays on channel 2: (38 + 90) % 96 = 32.
        assert!((mix_matrix[0][2][BAND_2] + 16.0 * COARSE_STEP).abs() < 1e-6);
        assert!((mix_matrix[0][2][63] + 16.0 * COARSE_STEP).abs() < 1e-6);
        // Everything the bands did not name is silent, not offset - channel 0
        // across the whole row, and channel 4 outside band 0's row.
        assert_eq!(mix_matrix[0][0][0], 0.0);
        assert_eq!(mix_matrix[0][0][63], 0.0);
        assert_eq!(mix_matrix[0][4][BAND_1], 0.0);
        assert_eq!(mix_matrix[0][4][BAND_2], 0.0);
    }

    /// The fine quantizer doubles every constant in the sparse path: 192 steps
    /// instead of 96, a zero at 96 instead of 48, a chain starting at 100
    /// instead of 50, and half the gain per step - 820/8192 rather than
    /// 820/4096. Only the coarse quantizer
    /// appears in the streams to hand, so this pins the scaling that the coarse
    /// tests cannot reach.
    #[test]
    fn fine_quantizer_scales_the_sparse_constants() {
        let object = JocObject {
            active: true,
            bands_index: Some(0),
            bands: 1,
            sparse_coded: true,
            quantization_table: Some(1),
            steep_slope: false,
            data_points: 1,
            timeslot_offsets: Vec::new(),
            data: Some(JocObjectData::Sparse {
                channel_indices: vec![vec![2]],
                vectors: vec![vec![5]],
            }),
        };

        let mut mix_matrix = [vec![[7.0; 64]; 5], vec![[7.0; 64]; 5]];
        let mut timeslot_offsets = [0; 2];
        decode_parameter_points(&mut mix_matrix, &mut timeslot_offsets, &object, 5)
            .expect("points");

        // (100 + 5) % 192 = 105, dequantized about 96 at 820/8192 per step.
        assert!((mix_matrix[0][2][0] - 9.0 * FINE_STEP).abs() < 1e-6);
        // And the channels band 0 did not name are silent here too.
        assert_eq!(mix_matrix[0][0][0], 0.0);
        assert_eq!(mix_matrix[0][4][0], 0.0);
    }

    /// The smooth branches are the ones nearly every block takes, and both
    /// halves of a two-point frame have to expand parameter bands as they
    /// interpolate: the first half from the previous frame's subband matrix
    /// towards point 0, the second between the two points. Interpolating
    /// band-indexed values as though they were subband-indexed is what emptied
    /// everything above the last band and put the wrong bands underneath it.
    #[test]
    fn smooth_two_point_frames_expand_parameter_bands_in_both_halves() {
        let object = JocObject {
            active: true,
            bands_index: Some(1), // three parameter bands
            bands: 3,
            sparse_coded: false,
            quantization_table: Some(0),
            steep_slope: false,
            data_points: 2,
            timeslot_offsets: Vec::new(),
            data: Some(JocObjectData::Dense {
                // Differential within each point, and point 1 is differential
                // against point 0: point 0 decodes to 0, 1 and 2 steps above
                // the quantizer's zero, point 1 to 2, 3 and 4 - a step being
                // clause 6.6.4's 820/4096, or 0,2001953125.
                matrices: vec![vec![vec![0, 1, 1]], vec![vec![2, 1, 1]]],
            }),
        };

        let mut mix_matrix = [vec![[0.0; 64]], vec![[0.0; 64]]];
        let mut timeslot_offsets = [0; 2];
        decode_parameter_points(&mut mix_matrix, &mut timeslot_offsets, &object, 1)
            .expect("points");
        let mut prev_matrix = vec![[0.0; 64]];
        let mut output = vec![vec![[0.0; 64]]; 4];
        build_object_timeslots(
            &mut prev_matrix,
            &mix_matrix,
            timeslot_offsets,
            &object,
            4,
            &mut output,
        )
        .expect("timeslots");

        // Table 54, three-band column: subband 0 is band 0, subbands 3 to 13 are
        // band 1, and everything from 14 up is band 2.
        const BAND_1: usize = 3;
        const BAND_2: usize = 14;

        // First half, four slots so two: from an all-zero previous matrix
        // towards point 0, reaching it on the last slot of the half.
        let half = &output[1][0];
        assert!((half[0] - 0.0).abs() < 1e-6);
        assert!((half[BAND_1] - COARSE_STEP).abs() < 1e-6);
        assert!((half[13] - COARSE_STEP).abs() < 1e-6);
        assert!((half[BAND_2] - 2.0 * COARSE_STEP).abs() < 1e-6);
        assert!((half[63] - 2.0 * COARSE_STEP).abs() < 1e-6);

        // Midway through the second half: half of the way from point 0 to
        // point 1, band by band.
        let between = &output[2][0];
        assert!((between[0] - COARSE_STEP).abs() < 1e-6);
        assert!((between[BAND_1] - 2.0 * COARSE_STEP).abs() < 1e-6);
        assert!((between[BAND_2] - 3.0 * COARSE_STEP).abs() < 1e-6);

        // And the frame ends on point 1 itself, expanded the same way.
        let end = &output[3][0];
        assert!((end[0] - 2.0 * COARSE_STEP).abs() < 1e-6);
        assert!((end[BAND_1] - 3.0 * COARSE_STEP).abs() < 1e-6);
        assert!((end[13] - 3.0 * COARSE_STEP).abs() < 1e-6);
        assert!((end[BAND_2] - 4.0 * COARSE_STEP).abs() < 1e-6);
        assert!((end[63] - 4.0 * COARSE_STEP).abs() < 1e-6);

        // The matrix carried into the next frame is the last point, expanded -
        // not the raw parameter array, which would zero the top end again on
        // the very next frame's first half.
        assert!((prev_matrix[0][BAND_2] - 4.0 * COARSE_STEP).abs() < 1e-6);
        assert!((prev_matrix[0][63] - 4.0 * COARSE_STEP).abs() < 1e-6);
    }

    /// The parameters arrive one per parameter band; the reconstruction needs
    /// one per QMF subband. A steep frame switches matrices rather than
    /// interpolating, and it still has to expand them on the way.
    #[test]
    fn steep_frames_expand_parameter_bands_across_the_subbands() {
        let object = JocObject {
            active: true,
            bands_index: Some(1), // three parameter bands
            bands: 3,
            sparse_coded: false,
            quantization_table: Some(0),
            steep_slope: true,
            data_points: 1,
            timeslot_offsets: vec![1],
            data: Some(JocObjectData::Dense {
                // Differential: band 0 stays at the centre, bands 1 and 2 each
                // step once, so the three bands decode to 0, 1 and 2 steps of
                // clause 6.6.4's 820/4096.
                matrices: vec![vec![vec![0, 1, 1]]],
            }),
        };

        let mut mix_matrix = [vec![[0.0; 64]], vec![[0.0; 64]]];
        let mut timeslot_offsets = [0; 2];
        decode_parameter_points(&mut mix_matrix, &mut timeslot_offsets, &object, 1)
            .expect("points");
        let mut prev_matrix = vec![[0.0; 64]];
        let mut output = vec![vec![[0.0; 64]]; 4];
        build_object_timeslots(
            &mut prev_matrix,
            &mix_matrix,
            timeslot_offsets,
            &object,
            4,
            &mut output,
        )
        .expect("timeslots");

        // Table 54, three-band column: subband 0 is band 0, subbands 3 to 13
        // are band 1, and everything from 14 up is band 2. Before this was
        // expanded, every subband past the third read whatever was left in the
        // parameter array - zero - and the object lost its whole top end.
        let switched = &output[3][0];
        assert!((switched[0] - 0.0).abs() < 1e-6);
        assert!((switched[3] - COARSE_STEP).abs() < 1e-6);
        assert!((switched[13] - COARSE_STEP).abs() < 1e-6);
        assert!((switched[14] - 2.0 * COARSE_STEP).abs() < 1e-6);
        assert!((switched[63] - 2.0 * COARSE_STEP).abs() < 1e-6);
    }

    #[test]
    fn steep_multi_point_switches_at_both_transmitted_offsets() {
        let object = JocObject {
            active: true,
            bands_index: Some(0),
            bands: 1,
            sparse_coded: false,
            quantization_table: Some(0),
            steep_slope: true,
            data_points: 2,
            // joc_offset_ts values, already carrying the +1 the parser applies.
            timeslot_offsets: vec![1, 3],
            data: Some(JocObjectData::Dense {
                // Point 0 decodes to 0.0, point 1 to one quantization step.
                matrices: vec![vec![vec![0]], vec![vec![1]]],
            }),
        };

        let mut prev_matrix = vec![[1.0; 64]];
        let mut mix_matrix = [vec![[0.0; 64]], vec![[0.0; 64]]];
        let mut timeslot_offsets = [0; 2];
        decode_parameter_points(&mut mix_matrix, &mut timeslot_offsets, &object, 1)
            .expect("points");
        let mut output = vec![vec![[0.0; 64]]; 4];
        build_object_timeslots(
            &mut prev_matrix,
            &mix_matrix,
            timeslot_offsets,
            &object,
            4,
            &mut output,
        )
        .expect("timeslots");

        // Clause 6.6.5 Pseudocode 6: previous matrix below the first offset,
        // point 0 between the offsets, point 1 from the second offset on.
        assert!(output[0][0].iter().all(|value| *value == 1.0));
        assert!(output[1][0].iter().all(|value| *value == 0.0));
        assert!(output[2][0].iter().all(|value| *value == 0.0));
        assert!(
            output[3][0]
                .iter()
                .all(|value| (*value - COARSE_STEP).abs() < 1e-6)
        );
        assert!(
            prev_matrix[0]
                .iter()
                .all(|value| (*value - COARSE_STEP).abs() < 1e-6)
        );
    }

    #[test]
    fn steep_single_point_never_reaches_for_a_second_slot() {
        let previous = JocObject {
            active: true,
            bands_index: Some(0),
            bands: 1,
            sparse_coded: false,
            quantization_table: Some(0),
            steep_slope: true,
            data_points: 2,
            timeslot_offsets: vec![2, 3],
            data: Some(JocObjectData::Dense {
                matrices: vec![vec![vec![0]], vec![vec![1]]],
            }),
        };
        let current = JocObject {
            active: true,
            bands_index: Some(0),
            bands: 1,
            sparse_coded: false,
            quantization_table: Some(0),
            steep_slope: true,
            data_points: 1,
            timeslot_offsets: vec![1],
            data: Some(JocObjectData::Dense {
                matrices: vec![vec![vec![0]]],
            }),
        };

        let mut mix_matrix = [vec![[0.0; 64]], vec![[0.0; 64]]];
        let mut timeslot_offsets = [0; 2];
        decode_parameter_points(&mut mix_matrix, &mut timeslot_offsets, &previous, 1)
            .expect("previous");
        decode_parameter_points(&mut mix_matrix, &mut timeslot_offsets, &current, 1)
            .expect("current");

        let mut prev_matrix = vec![[1.0; 64]];
        let mut output = vec![vec![[0.0; 64]]; 4];
        build_object_timeslots(
            &mut prev_matrix,
            &mix_matrix,
            timeslot_offsets,
            &current,
            4,
            &mut output,
        )
        .expect("timeslots");

        // The previous frame left a second data point behind in the shared
        // slot. Clause 6.6.5 gives a single-point steep frame two regions, so
        // that leftover must not appear anywhere in this frame's output.
        assert!(output[0][0].iter().all(|value| *value == 1.0));
        assert!(output[1][0].iter().all(|value| *value == 0.0));
        assert!(output[2][0].iter().all(|value| *value == 0.0));
        assert!(output[3][0].iter().all(|value| *value == 0.0));
        assert!(prev_matrix[0].iter().all(|value| *value == 0.0));
    }

    /// The AVX2 build of the slot loop and the baseline one compute the same
    /// operations in the same order, so they agree to the bit. Three frames of
    /// noise through two objects, with matrices that move between frames,
    /// surrounds whose phase is turned and a joint gain that is not unity.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_wider_reconstructions_match_the_baseline_bit_for_bit() {
        use super::{Isa, JOC_INPUT_BASE, JocObjectDecoderState, JocPayload};

        let mut seed = 0x1234_5678u32;
        let mut noise = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5
        };
        let object = |values: Vec<Vec<u16>>| JocObject {
            active: true,
            bands_index: Some(7),
            bands: 23,
            sparse_coded: false,
            quantization_table: Some(1),
            steep_slope: false,
            data_points: 1,
            timeslot_offsets: Vec::new(),
            data: Some(JocObjectData::Dense {
                matrices: vec![values],
            }),
        };
        let mut baseline = JocObjectDecoderState {
            widest: Some(Isa::Baseline),
            ..Default::default()
        };
        let mut avx2 = JocObjectDecoderState {
            widest: Some(Isa::Avx2),
            ..Default::default()
        };
        let mut dispatched = JocObjectDecoderState::default();
        for frame in 0..3u8 {
            let core = CorePcmFrame {
                sample_rate: 48_000,
                fullband_channel_order: JOC_INPUT_BASE.to_vec(),
                fullband_channels: (0..5)
                    .map(|_| (0..1536).map(|_| noise()).collect())
                    .collect(),
                lfe_channel: None,
            };
            let matrix = |shift: u16| {
                (0..5)
                    .map(|channel| {
                        (0..23)
                            .map(|band| (band * 3 + channel * 7 + shift) % 29)
                            .collect()
                    })
                    .collect()
            };
            let joc = JocPayload {
                downmix_config: 3,
                channel_count: 5,
                object_count: 2,
                gain: 0.75,
                sequence_counter: u16::from(frame) + 1,
                objects: vec![
                    object(matrix(u16::from(frame))),
                    object(matrix(u16::from(frame) + 11)),
                ],
            };
            let expected = baseline.decode_frame(&core, &joc).expect("baseline decode");
            assert!(expected.iter().flatten().any(|sample| *sample != 0.0));
            for (name, state) in [("avx2", &mut avx2), ("dispatched", &mut dispatched)] {
                let actual = state.decode_frame(&core, &joc).expect("decode");
                for (expected, actual) in expected.iter().zip(&actual) {
                    for (e, a) in expected.iter().zip(actual) {
                        assert_eq!(e.to_bits(), a.to_bits(), "{name}, frame {frame}");
                    }
                }
            }
        }
    }
}
