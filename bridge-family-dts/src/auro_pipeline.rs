// SPDX-License-Identifier: GPL-3.0-or-later
//
// Auro-3D over the DTS-HD MA path.
//
// A lossless DTS-HD track may be an Auro-Codec carrier: the low bits of its
// PCM then fold a larger layout (a 7.1 carrier holding 13.1). Whether it is
// one is only known a few blocks in, and unfolding lags input by a block,
// so the frames decoded so far are held back until the question is settled.
// If the carrier is confirmed, the held frames are replayed into the
// unfolder and every frame from then on is the unfolded layout, with the
// bed and the height layer as labelled fixed channels. If it is not, the
// held frames go out as they are and this stage steps aside for the rest
// of the stream.
//
// Costs: nothing per sample beyond the detector's ring writes; per block,
// one payload gather, one residual decode and one unmix on fixed storage.
// The unfolder and the decoders are allocated once, when the carrier is
// confirmed.

use abi_stable::std_types::RVec;
use auro::{Hold, Policy, Settled, Shape, StreamId, Unfolder, WiderFrame};
use bridge_api::{RChannelLabel, RChannelPose, RDecodedFrame};

use crate::labels::auro_stream_to_r;
use crate::logging::bridge_log;
use decode_session::speaker::dca_auro_stream;

/// When playback stops waiting for a carrier to declare itself, sooner than
/// `harletty decode` does.
const POLICY: Policy = Policy {
    // Two of the largest blocks, so a block of any size has had time to
    // complete once.
    no_block_limit: 2 * auro::block::MAX_BLOCK,
    // It carries a DTS:X presentation, which no Auro carrier does.
    wider_frame: WiderFrame::NoCarrier,
};

/// Where Auro-3D puts one of its speakers, as azimuth and elevation in
/// degrees, for the bridge's channel declaration.
///
/// Auro is a layout before it is a codec: it states an angle for every
/// speaker and asks for them all "equidistant from the main listening
/// position" — a sphere, where the renderer's own defaults are the corners
/// of a room. The values are the nominal column of Table 3, "Normative
/// Speaker Positions", of the AURO-3D Home Theater Setup Guidelines v12
/// (2024-05-16): L/R ±30°, C 0°, Ls/Rs ±110°, Lb/Rb ±150°, the height layer
/// over each of them at 30° of elevation, the Top straight overhead. A
/// 7.1-based layout uses the same rows.
///
/// `None` for the LFE, which the guidelines send wherever the room measures
/// best rather than to an angle, and for the centre surround of the old
/// 12.1 layouts, for which no Auro paper states one. Both then take the
/// renderer's own default for their label.
pub(crate) fn auro_pose(label: RChannelLabel) -> Option<(f32, f32)> {
    use RChannelLabel::*;
    Some(match label {
        L => (-30.0, 0.0),
        R => (30.0, 0.0),
        C => (0.0, 0.0),
        Ls => (-110.0, 0.0),
        Rs => (110.0, 0.0),
        Lb => (-150.0, 0.0),
        Rb => (150.0, 0.0),
        Lh => (-30.0, 30.0),
        Rh => (30.0, 30.0),
        Ch => (0.0, 30.0),
        Lhs => (-110.0, 30.0),
        Rhs => (110.0, 30.0),
        Tc => (0.0, 90.0),
        _ => return None,
    })
}

struct Held {
    frame: RDecodedFrame,
    /// DCA speaker index of each of the frame's first channels.
    speakers: Vec<usize>,
}

enum Phase {
    Undecided(Hold<Held>),
    Unfolding {
        unfolder: Unfolder,
        /// DCA speaker index of each carrier channel, in unfolder order.
        speakers: Vec<usize>,
        outputs: Vec<StreamId>,
        labels: RVec<RChannelLabel>,
        /// The original layout the carrier unfolds to, for the source label.
        layout: auro::Layout,
        sample_rate: u32,
        scratch: Vec<i32>,
    },
    Plain,
}

pub(crate) struct DtsAuroState {
    phase: Phase,
}

impl Default for DtsAuroState {
    fn default() -> Self {
        Self {
            phase: Phase::Undecided(Hold::new(POLICY)),
        }
    }
}

impl DtsAuroState {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// The stream ends: what the stage holds back goes out. Undecided, the
    /// held frames go out as they are, and the stage steps aside; unfolding,
    /// the samples the unfolder keeps behind its one-block latency, nothing
    /// more being pushed. A frame routed after this goes out as it is, or
    /// after the unfolder's last samples; [`Self::reset`] then starts
    /// detection over for whatever comes next.
    pub(crate) fn flush(&mut self, out: &mut RVec<RDecodedFrame>) {
        match &mut self.phase {
            Phase::Undecided(_) => self.not_a_carrier(out),
            Phase::Unfolding {
                unfolder,
                outputs,
                labels,
                sample_rate,
                scratch,
                ..
            } => {
                unfolder.finish();
                Self::drain(unfolder, outputs, labels, *sample_rate, scratch, out);
            }
            Phase::Plain => {}
        }
    }

    pub(crate) fn is_unfolding(&self) -> bool {
        matches!(self.phase, Phase::Unfolding { .. })
    }

    /// The Auro-3D layout the carrier unfolds to, once it is confirmed.
    pub(crate) fn unfolded_layout(&self) -> Option<auro::Layout> {
        match &self.phase {
            Phase::Unfolding { layout, .. } => Some(*layout),
            _ => None,
        }
    }

    /// Where Auro puts each channel of the unfolded layout
    /// ([`auro_pose`]), in the layout's channel order, for
    /// `FormatBridge::fixed_channel_poses`. Empty until the carrier is
    /// confirmed, and after it was ruled out. Built on demand: the host
    /// asks once per label change, not per frame.
    pub(crate) fn declared_poses(&self) -> RVec<RChannelPose> {
        match &self.phase {
            Phase::Unfolding { labels, .. } => labels
                .iter()
                .filter_map(|&label| {
                    auro_pose(label).map(|(azimuth_deg, elevation_deg)| RChannelPose {
                        label,
                        azimuth_deg,
                        elevation_deg,
                    })
                })
                .collect(),
            _ => RVec::new(),
        }
    }

    /// One built DTS-HD frame, whose first `speakers.len()` channels are the
    /// lossless bed in that speaker order, with the decoder's integer
    /// output for it. Appends to `out` whatever can go out now.
    pub(crate) fn route<'a>(
        &mut self,
        frame: RDecodedFrame,
        speakers: &[usize],
        lossless: impl Iterator<Item = (usize, &'a [i32])>,
        out: &mut RVec<RDecodedFrame>,
    ) {
        match &mut self.phase {
            Phase::Plain => out.push(frame),
            Phase::Unfolding {
                unfolder,
                speakers: carriers,
                outputs,
                layout: _,
                labels,
                sample_rate,
                scratch,
            } => {
                for (speaker, samples) in lossless {
                    if let Some(index) = carriers.iter().position(|&s| s == speaker) {
                        for chunk in samples.chunks(auro::unfold::MAX_PUSH) {
                            unfolder.push(index, chunk);
                        }
                    }
                }
                Self::drain(unfolder, outputs, labels, *sample_rate, scratch, out);
            }
            Phase::Undecided(hold) => {
                let shape = Shape {
                    width: speakers.iter().copied().max().map_or(0, |m| m + 1),
                    samples: frame.sample_count as usize,
                    wider_than_bed: frame.channel_count as usize != speakers.len(),
                };
                let held = Held {
                    frame,
                    speakers: speakers.to_vec(),
                };
                let settled = hold.frame(held, shape, |_, channels| {
                    for (speaker, samples) in lossless {
                        channels.push(speaker, samples);
                    }
                });
                match settled {
                    Settled::Open => {}
                    Settled::Carrier(detection, held) => self.start_unfolding(detection, held, out),
                    Settled::NoCarrier(held) => self.play_plain(held, out),
                }
            }
        }
    }

    /// A frame without lossless output (core only) cannot be a carrier.
    pub(crate) fn not_a_carrier(&mut self, out: &mut RVec<RDecodedFrame>) {
        if let Phase::Undecided(hold) = &mut self.phase {
            let held = hold.give_up();
            self.play_plain(held, out);
        }
    }

    fn play_plain(&mut self, held: Vec<Held>, out: &mut RVec<RDecodedFrame>) {
        self.phase = Phase::Plain;
        out.extend(held.into_iter().map(|h| h.frame));
    }

    fn start_unfolding(
        &mut self,
        detection: auro::Detection,
        held: Vec<Held>,
        out: &mut RVec<RDecodedFrame>,
    ) {
        let (Some(first), Some(outputs)) = (held.first(), detection.outputs()) else {
            bridge_log!(
                log::Level::Warn,
                "dts: Auro-3D layout {:?} has no known stream list; keeping the carrier as is",
                detection.original
            );
            self.play_plain(held, out);
            return;
        };
        let name = |layout: auro::Layout| layout.name().unwrap_or("?");
        bridge_log!(
            log::Level::Info,
            "dts: Auro-3D carrier {} folded into {} ({}-sample blocks); unfolding to {} channels",
            name(detection.original),
            name(detection.carrier),
            detection.block_size,
            outputs.len()
        );
        let speakers = first.speakers.clone();
        let carrier_ids: Vec<StreamId> = speakers
            .iter()
            .map(|&s| StreamId(dca_auro_stream(s)))
            .collect();
        let labels: RVec<RChannelLabel> = outputs.iter().map(|&id| auro_stream_to_r(id)).collect();
        let sample_rate = first.frame.sampling_frequency;
        let mut unfolder = Unfolder::new(&carrier_ids, &outputs);
        unfolder.set_latency(usize::from(detection.block_size));
        let mut scratch = Vec::new();
        // Replay what was held: the frames' PCM is the lossless bed exactly.
        let mut column = Vec::new();
        for h in &held {
            let channels = h.frame.channel_count as usize;
            let n = h.frame.sample_count as usize;
            for index in 0..speakers.len() {
                column.clear();
                column.extend((0..n).map(|s| h.frame.pcm[s * channels + index]));
                for chunk in column.chunks(auro::unfold::MAX_PUSH) {
                    unfolder.push(index, chunk);
                }
            }
            Self::drain(
                &mut unfolder,
                &outputs,
                &labels,
                sample_rate,
                &mut scratch,
                out,
            );
        }
        self.phase = Phase::Unfolding {
            unfolder,
            speakers,
            outputs,
            labels,
            layout: detection.original,
            sample_rate,
            scratch,
        };
    }

    fn drain(
        unfolder: &mut Unfolder,
        outputs: &[StreamId],
        labels: &RVec<RChannelLabel>,
        sample_rate: u32,
        scratch: &mut Vec<i32>,
        out: &mut RVec<RDecodedFrame>,
    ) {
        let ready = unfolder.ready();
        if ready == 0 {
            return;
        }
        scratch.clear();
        scratch.resize(ready * outputs.len(), 0);
        let frames = unfolder.take(outputs, scratch);
        scratch.truncate(frames * outputs.len());
        let mut pcm: RVec<i32> = RVec::with_capacity(scratch.len());
        pcm.extend(scratch.iter().copied());
        out.push(RDecodedFrame {
            sampling_frequency: sample_rate,
            sample_count: frames as u32,
            channel_count: outputs.len() as u32,
            pcm,
            channel_labels: labels.clone(),
            metadata: RVec::new(),
            drc_gain: 1.0,
            drc_ramp_duration: 0,
            dialogue_level: None.into(),
            is_new_segment: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use auro::block::{SYNC_SAMPLES, bit_location, block_crc};

    const BLOCK: usize = 1024;
    const M: usize = 3;

    fn set_bit(samples: &mut [i32], idx: usize, bit: u32, value: u32) {
        let mask = 1i32 << bit;
        if value & 1 != 0 {
            samples[idx] |= mask;
        } else {
            samples[idx] &= !mask;
        }
    }

    /// One block whose payload announces a single stream `id` on channel
    /// configuration `config`, over `audio` (its low bits are replaced).
    fn block(audio: &[i32], config: u8, id: u8) -> Vec<i32> {
        let mut s: Vec<i32> = audio.iter().map(|&v| v & !0b111).collect();
        for v in s.iter_mut().take(SYNC_SAMPLES) {
            *v |= 1;
        }
        let size_code = ((BLOCK - SYNC_SAMPLES) >> 4) as u32;
        for i in 0..8 {
            set_bit(&mut s, i, 2, (size_code >> (7 - i)) & 1);
        }
        let width_code = 14 - M as u32;
        for i in 12..16 {
            set_bit(&mut s, i, 2, (width_code >> (15 - i)) & 1);
        }
        let mut pos = 48usize;
        let mut put = |s: &mut [i32], bits: u32, value: u32| {
            for i in (0..bits).rev() {
                let (idx, b) = bit_location(pos, M, true);
                set_bit(s, idx, b, (value >> i) & 1);
                pos += 1;
            }
        };
        put(&mut s, 8, 1);
        put(&mut s, 8, 10);
        put(&mut s, 8, 0); // fixed Rice parameter 0
        put(&mut s, 8, 0); // codebook count code
        put(&mut s, 8, 1); // one ADOL block
        put(&mut s, 8, 0); // codebook width
        put(&mut s, 8, u32::from(id));
        for _ in 0..3 {
            put(&mut s, 8, 0xff);
        }
        for _ in 0..4 {
            put(&mut s, 8, 0);
        }
        put(&mut s, 8, 1);
        put(&mut s, 8, 0x1E);
        put(&mut s, 8, u32::from(config));
        put(&mut s, 8, 0);
        // Everything after the announcement is zero; clear the reserved bits.
        let mut rp = 17 * M - 1;
        while rp < M * BLOCK {
            let (idx, b) = bit_location(rp, M, false);
            set_bit(&mut s, idx, b, 0);
            rp += SYNC_SAMPLES * M;
        }
        let crc = block_crc(&s);
        for i in 0..16 {
            set_bit(&mut s, i, 1, u32::from((crc >> (15 - i)) & 1));
        }
        s
    }

    fn frame(channels: &[&[i32]], speakers: &[usize]) -> RDecodedFrame {
        let n = channels[0].len();
        let mut pcm = RVec::with_capacity(n * channels.len());
        for s in 0..n {
            for c in channels {
                pcm.push(c[s]);
            }
        }
        RDecodedFrame {
            sampling_frequency: 48_000,
            sample_count: n as u32,
            channel_count: channels.len() as u32,
            pcm,
            channel_labels: speakers
                .iter()
                .map(|&s| crate::labels::dca_speaker_to_r(s))
                .collect(),
            metadata: RVec::new(),
            drc_gain: 1.0,
            drc_ramp_duration: 0,
            dialogue_level: None.into(),
            is_new_segment: false,
        }
    }

    #[test]
    fn a_carrier_announcing_a_height_plays_it_on_the_height_channel() {
        // Carrier 4.0 (config 20: 4.0_4H): DCA speakers L=1, R=2, Ls=3, Rs=4.
        let speakers = [1usize, 2, 3, 4];
        let blocks = 6;
        let mut carrier: Vec<Vec<i32>> = Vec::new();
        for (c, &id) in [9u8, 1, 4, 5].iter().enumerate() {
            let mut ch = Vec::new();
            for b in 0..blocks {
                let audio: Vec<i32> = (0..BLOCK)
                    .map(|i| (((i + b * BLOCK) as i32 * 37 + c as i32 * 1000) % 20000 - 10000) * 8)
                    .collect();
                ch.extend(block(&audio, 20, id));
            }
            carrier.push(ch);
        }
        let total = blocks * BLOCK;
        let mut state = DtsAuroState::default();
        let mut out = RVec::new();
        let step = 512;
        for start in (0..total).step_by(step) {
            let chans: Vec<&[i32]> = carrier.iter().map(|c| &c[start..start + step]).collect();
            let f = frame(&chans, &speakers);
            let lossless = speakers.iter().copied().zip(chans.iter().copied());
            state.route(f, &speakers, lossless, &mut out);
        }
        assert!(state.is_unfolding());
        let emitted: usize = out.iter().map(|f| f.sample_count as usize).sum();
        // Everything but one block of latency is out, and none of it as the
        // carrier: every frame has the eight unfolded channels.
        assert_eq!(emitted, total - BLOCK);
        assert!(out.iter().all(|f| f.channel_count == 8));
        let labels = &out[0].channel_labels;
        assert_eq!(
            labels.as_slice(),
            &[
                RChannelLabel::L,
                RChannelLabel::R,
                RChannelLabel::Ls,
                RChannelLabel::Rs,
                RChannelLabel::Lh,
                RChannelLabel::Rh,
                RChannelLabel::Lhs,
                RChannelLabel::Rhs,
            ]
        );
        // Every unfolded channel is declared at Auro's angle, in label order:
        // the height layer over the floor speaker beneath it, at 30°.
        let poses = state.declared_poses();
        let pose = |label: RChannelLabel| {
            poses
                .iter()
                .find(|p| p.label == label)
                .map(|p| (p.azimuth_deg, p.elevation_deg))
        };
        assert_eq!(poses.len(), 8);
        assert_eq!(pose(RChannelLabel::Ls), Some((-110.0, 0.0)));
        assert_eq!(pose(RChannelLabel::Lh), Some((-30.0, 30.0)));
        assert_eq!(pose(RChannelLabel::Rhs), Some((110.0, 30.0)));
        // Sample 100: the L carrier announced HL, so L is silent and Lh
        // carries the carrier with its borrowed bits cleared; R plays as R.
        let f = &out[0];
        let row = |s: usize| &f.pcm[s * 8..(s + 1) * 8];
        let s = 100;
        assert_eq!(row(s)[0], 0, "L is not part of the fold");
        assert_eq!(
            row(s)[4],
            carrier[0][s] & !0b111,
            "HL comes off the L carrier"
        );
        assert_eq!(row(s)[1], carrier[1][s] & !0b111, "R plays as R");
        assert_eq!(row(s)[5], 0, "HR was never announced");
    }

    /// Flushing a confirmed carrier puts out what the unfolder keeps behind
    /// its latency: every sample routed comes out, the last whole block
    /// unfolded as the rest, the half block after it as the bed it was
    /// authored as. A reset then starts detection over.
    #[test]
    fn flushing_an_unfolding_carrier_puts_out_its_last_samples() {
        let speakers = [1usize, 2, 3, 4];
        let blocks = 7;
        let mut carrier: Vec<Vec<i32>> = Vec::new();
        for (c, &id) in [9u8, 1, 4, 5].iter().enumerate() {
            let mut ch = Vec::new();
            for b in 0..blocks {
                let audio: Vec<i32> = (0..BLOCK)
                    .map(|i| (((i + b * BLOCK) as i32 * 37 + c as i32 * 1000) % 20000 - 10000) * 8)
                    .collect();
                ch.extend(block(&audio, 20, id));
            }
            carrier.push(ch);
        }
        // Six whole blocks, then half of the seventh: the stream is cut.
        let routed = 6 * BLOCK + BLOCK / 2;
        let mut state = DtsAuroState::default();
        let mut out = RVec::new();
        for start in (0..routed).step_by(512) {
            let chans: Vec<&[i32]> = carrier.iter().map(|c| &c[start..start + 512]).collect();
            let f = frame(&chans, &speakers);
            let lossless = speakers.iter().copied().zip(chans.iter().copied());
            state.route(f, &speakers, lossless, &mut out);
        }
        assert!(state.is_unfolding());
        let emitted = |out: &RVec<RDecodedFrame>| -> usize {
            out.iter().map(|f| f.sample_count as usize).sum()
        };
        assert!(emitted(&out) < routed);
        state.flush(&mut out);
        assert_eq!(emitted(&out), routed);
        assert!(out.iter().all(|f| f.channel_count == 8));
        let rows: Vec<&[i32]> = out.iter().flat_map(|f| f.pcm.chunks(8)).collect();
        // In the last whole block, as at its start: L announced HL, so L
        // is silent and Lh carries the carrier with its borrowed bits
        // cleared; R plays as R.
        let s = 5 * BLOCK + 100;
        assert_eq!(rows[s][0], 0, "L is not part of the fold");
        assert_eq!(rows[s][4], carrier[0][s] & !0b111, "HL off the L carrier");
        assert_eq!(rows[s][1], carrier[1][s] & !0b111, "R plays as R");
        // In the half block no block decoded: the bed plays the carrier.
        let s = 6 * BLOCK + 100;
        assert_eq!(rows[s][4], 0, "no height without its block");
        assert_eq!(rows[s][1] & !0b111, carrier[1][s] & !0b111);
        state.reset();
        assert!(!state.is_unfolding());
        let before = out.len();
        state.flush(&mut out);
        assert_eq!(out.len(), before, "nothing held after a reset");
    }

    /// Flushing while undecided puts the held frames out as they are.
    #[test]
    fn flushing_while_undecided_puts_out_the_held_frames() {
        let speakers = [1usize, 2];
        let chans: Vec<Vec<i32>> = (0..2).map(|c| vec![c * 100 + 7; 256]).collect();
        let refs: Vec<&[i32]> = chans.iter().map(|c| c.as_slice()).collect();
        let mut state = DtsAuroState::default();
        let mut out = RVec::new();
        let f = frame(&refs, &speakers);
        let pcm = f.pcm.clone();
        let lossless = speakers.iter().copied().zip(refs.iter().copied());
        state.route(f, &speakers, lossless, &mut out);
        assert!(out.is_empty(), "held while undecided");
        state.flush(&mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].pcm, pcm);
    }

    #[test]
    fn plain_pcm_is_released_unchanged_once_the_stage_gives_up() {
        let speakers = [1usize, 2];
        let mut state = DtsAuroState::default();
        let mut out = RVec::new();
        let n = 512;
        let mut pushed = 0usize;
        while pushed < 3 * auro::block::MAX_BLOCK {
            let l: Vec<i32> = (0..n).map(|i| (pushed + i) as i32 * 3).collect();
            let r: Vec<i32> = (0..n).map(|i| -((pushed + i) as i32) * 3).collect();
            let chans: Vec<&[i32]> = vec![&l, &r];
            let f = frame(&chans, &speakers);
            let lossless = speakers.iter().copied().zip(chans.iter().copied());
            state.route(f, &speakers, lossless, &mut out);
            pushed += n;
        }
        assert!(!state.is_unfolding());
        let emitted: usize = out.iter().map(|f| f.sample_count as usize).sum();
        assert_eq!(emitted, pushed, "every held frame came out");
        assert!(out.iter().all(|f| f.channel_count == 2));
        assert_eq!(out[1].pcm[0], 512 * 3, "frames came out in order");
    }

    /// Routes `lead` samples of noise without a sync run, then a 4.0 carrier
    /// (4.0_4H), and returns the stage with what came out of it.
    fn route_carrier_after(lead: usize) -> (DtsAuroState, RVec<RDecodedFrame>, usize) {
        let speakers = [1usize, 2, 3, 4];
        let carrier: Vec<Vec<i32>> = [9u8, 1, 4, 5]
            .iter()
            .map(|&id| {
                let audio = |i: usize| ((i as i32 * 37 + 500) % 20000 - 10000) * 8;
                let mut ch: Vec<i32> = (0..lead).map(audio).collect();
                for _ in 0..12 {
                    ch.extend(block(&(0..BLOCK).map(audio).collect::<Vec<_>>(), 20, id));
                }
                ch
            })
            .collect();
        let mut state = DtsAuroState::default();
        let mut out = RVec::new();
        let step = 512;
        let total = carrier[0].len() / step * step;
        for start in (0..total).step_by(step) {
            let chans: Vec<&[i32]> = carrier.iter().map(|c| &c[start..start + step]).collect();
            let lossless = speakers.iter().copied().zip(chans.iter().copied());
            state.route(frame(&chans, &speakers), &speakers, lossless, &mut out);
        }
        (state, out, total)
    }

    /// Playback waits for a first valid block for two of the largest blocks,
    /// not for the four `harletty decode` allows: a carrier whose first block
    /// comes in between is played folded.
    #[test]
    fn a_carrier_whose_first_block_comes_late_plays_folded() {
        let (state, out, _) = route_carrier_after(4000);
        assert!(state.is_unfolding());
        assert!(out.iter().all(|f| f.channel_count == 8));

        let (state, out, total) = route_carrier_after(10_000);
        assert!(!state.is_unfolding());
        assert!(out.iter().all(|f| f.channel_count == 4));
        let emitted: usize = out.iter().map(|f| f.sample_count as usize).sum();
        assert_eq!(emitted, total, "every frame came out");
    }

    /// A frame with more channels than its bed settles it at once: what was
    /// held goes out, then that frame, and what follows is not held.
    #[test]
    fn a_frame_wider_than_its_bed_is_no_carrier() {
        let mut state = DtsAuroState::default();
        let mut out = RVec::new();
        let chans = [vec![1; 512], vec![2; 512], vec![3; 512]];
        let chans: Vec<&[i32]> = chans.iter().map(Vec::as_slice).collect();
        for width in [2, 3] {
            assert!(out.is_empty());
            let lossless = [1usize, 2].into_iter().zip(chans.iter().copied());
            let f = frame(&chans[..width], &[1, 2, 5][..width]);
            state.route(f, &[1, 2], lossless, &mut out);
        }
        let widths: Vec<u32> = out.iter().map(|f| f.channel_count).collect();
        assert_eq!(widths, [2, 3]);
        let lossless = [1usize, 2].into_iter().zip(chans.iter().copied());
        state.route(frame(&chans[..2], &[1, 2]), &[1, 2], lossless, &mut out);
        assert_eq!(out.len(), 3, "nothing is held any more");
    }
}
