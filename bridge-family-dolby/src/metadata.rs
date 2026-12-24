// SPDX-License-Identifier: Apache-2.0
use abi_stable::std_types::RVec;
use bridge_api::RMetadataFrame;
use eac3::OamdPayload;
use std::collections::VecDeque;
#[cfg(feature = "bridge-perf")]
use std::time::Instant;
use truehd::structs::oamd::ObjectAudioMetadataPayload;

use crate::logging::{RepeatCounter, bridge_log};
use crate::shared::SharedState;

pub(crate) use bridge_common::objects::declare_object_channels;
use decode_session::gain::{NonNumericGain, stored_gain_db};

/// Build an [`RMetadataFrame`] from an OAMD payload parsed from E-AC3.
///
/// Fixed channels are described by the frame's channel labels; here we emit
/// the dynamic-object events, the LFE bed's gain, and the sparse
/// object↔channel declaration (objects sit after the `num_bed_channels`
/// fixed channels, in PCM order).
/// Names are not emitted: the engine derives fixed-channel names from labels
/// and falls back to `Obj_<id>` for unnamed objects, which matches the
/// legacy generated names exactly.
pub(crate) fn build_eac3_metadata_frame(
    oamd: &OamdPayload,
    evo_base: u64,
    frame_sample_pos: u64,
    num_bed_channels: usize,
    object_channel_count: usize,
    shared: &mut SharedState,
    warnings: &mut Eac3OamdWarnings,
) -> RMetadataFrame {
    let events = extract_eac3_events(oamd, evo_base, object_channel_count);
    let bed_gains = extract_eac3_bed_gains(oamd, num_bed_channels);
    if bed_gains.later_lfe_gain_update
        && let Some(frames) = warnings.later_lfe_gain_updates.note()
    {
        bridge_log!(
            log::Level::Warn,
            "eac3-bridge: LFE bed gain changes after the first block of an OAMD payload; only the first block's gain is applied ({frames} payload(s) so far)"
        );
    }

    let dynamic_objects = oamd
        .object_count
        .saturating_sub(oamd.bed_or_isf_objects)
        .min(object_channel_count);
    let current: RVec<bridge_api::RObjectChannel> = (0..dynamic_objects)
        .map(|k| bridge_api::RObjectChannel {
            id: (10 + k) as u32,
            channel: (num_bed_channels + k) as u32,
        })
        .collect();
    let object_channels = declare_object_channels(&mut shared.declared_object_channels, current);

    RMetadataFrame {
        events,
        object_channels,
        channel_gains: bed_gains.channel_gains,
        name_updates: RVec::new(),
        sample_pos: frame_sample_pos,
        ramp_duration: bed_gains.ramp_duration,
    }
}

/// The E-AC-3 object metadata the bridge could not use, since the last reset
/// (logged on the 1st, 2nd, 4th, 8th... payload).
#[derive(Debug, Default)]
pub(crate) struct Eac3OamdWarnings {
    /// Payloads whose LFE bed gain changes in a block after the first. The
    /// host applies a fixed channel's gain from the first sample of the
    /// frame, so a frame states one gain per channel: the first block's.
    pub(crate) later_lfe_gain_updates: RepeatCounter,
}

/// What [`extract_eac3_bed_gains`] found.
struct Eac3BedGains {
    channel_gains: RVec<bridge_api::RChannelGain>,
    /// The ramp of the payload's first block update.
    ramp_duration: u32,
    /// The LFE gain changes in a later block, and that change is dropped.
    later_lfe_gain_update: bool,
}

/// The LFE bed object's OAMD gain as a gain on the fixed LFE channel, with
/// the ramp of the payload's first block update.
///
/// In object mode the output carries the core's LFE as its only fixed
/// channel (channel 0, when `num_bed_channels` is 1); the other bed members
/// feed the JOC decode and have no output channel of their own, so their
/// gains have nothing to apply to. As on the TrueHD path, the gain is
/// re-stated on every frame.
///
/// Bed objects come first in the object list, before any ISF object
/// (ETSI TS 103 420, clause 5.6.4.8), so an LFE bed is found among them
/// whether or not the program also carries ISF objects.
fn extract_eac3_bed_gains(oamd: &OamdPayload, num_bed_channels: usize) -> Eac3BedGains {
    let mut found = Eac3BedGains {
        channel_gains: RVec::new(),
        ramp_duration: 0,
        later_lfe_gain_update: false,
    };
    if num_bed_channels == 0 {
        return found;
    }
    let Some(lfe_object) = oamd
        .bed_assignment
        .iter()
        .flatten()
        .take(oamd.bed_or_isf_objects)
        .position(|&ch| ch == eac3::BedChannel::LowFrequencyEffects)
    else {
        return found;
    };
    for element in &oamd.elements {
        let eac3::OamdElementKind::Object(ref obj_element) = element.kind else {
            continue;
        };
        let Some(block) = obj_element
            .object_blocks
            .get(lfe_object)
            .and_then(|blocks| blocks.first())
        else {
            continue;
        };
        found.ramp_duration = obj_element
            .block_updates
            .first()
            .map(|u| u.ramp_duration as u32)
            .unwrap_or(0);
        let gain_db = event_gain_db(block.gain_db);
        found.later_lfe_gain_update = obj_element.object_blocks[lfe_object]
            .iter()
            .skip(1)
            .any(|later| event_gain_db(later.gain_db) != gain_db);
        found.channel_gains.push(bridge_api::RChannelGain {
            channel: 0,
            gain_db,
        });
        break;
    }
    found
}

/// An E-AC3 object gain (dB, −∞ for a muted object) as an event's `gain_db`:
/// −∞ becomes the `i8::MIN` the host mutes on, an object the stream gave no
/// gain plays at 0 dB.
fn event_gain_db(gain_db: Option<f32>) -> i8 {
    stored_gain_db(gain_db, NonNumericGain::Unity)
}

/// Convert an E-AC3 OAMD payload into the dynamic-object event list
/// (`id = 10 + dynamic_idx`, matching the object↔channel declaration).
fn extract_eac3_events(
    oamd: &OamdPayload,
    base_sample_pos: u64,
    object_channel_count: usize,
) -> RVec<bridge_api::REvent> {
    let dynamic_objects = oamd
        .object_count
        .saturating_sub(oamd.bed_or_isf_objects)
        .min(object_channel_count);
    let mut events: RVec<bridge_api::REvent> = RVec::with_capacity(dynamic_objects);

    for element in &oamd.elements {
        let eac3::OamdElementKind::Object(ref obj_element) = element.kind else {
            continue;
        };

        for obj_idx in 0..obj_element.object_blocks.len() {
            let Some(blocks) = obj_element.object_blocks.get(obj_idx) else {
                continue;
            };
            let Some(block) = blocks.first() else {
                continue;
            };

            if obj_idx < oamd.bed_or_isf_objects {
                continue;
            }
            let dynamic_idx = obj_idx - oamd.bed_or_isf_objects;
            if dynamic_idx >= object_channel_count {
                continue;
            }
            let id = (10 + dynamic_idx) as u32;
            let has_pos = block.valid_position;
            let pos: [f64; 3] = if has_pos {
                match block.position.as_ref() {
                    Some(p) if !block.differential_position => [
                        ((p.x as f64).clamp(0.0, 1.0) - 0.5) * 2.0,
                        (0.5 - (p.y as f64).clamp(0.0, 1.0)) * 2.0,
                        (p.z as f64).clamp(-1.0, 1.0),
                    ],
                    Some(p) => [
                        (p.x as f64).clamp(-1.0, 1.0),
                        (-(p.y as f64)).clamp(-1.0, 1.0),
                        (p.z as f64).clamp(-1.0, 1.0),
                    ],
                    None => [0.0; 3],
                }
            } else {
                [0.0; 3]
            };
            let size: [f64; 3] = block
                .size
                .map(|s| [s[0] as f64, s[1] as f64, s[2] as f64])
                .unwrap_or([0.0, 0.0, 0.0]);

            let sample_offset = obj_element
                .block_updates
                .first()
                .map(|u| u.offset as u64)
                .unwrap_or(0);
            let ramp_duration = obj_element
                .block_updates
                .first()
                .map(|u| u.ramp_duration as u32)
                .unwrap_or(0);

            if size != [0.0, 0.0, 0.0] {
                bridge_log!(
                    log::Level::Info,
                    "[harletty][object-size] non-zero detected obj_idx={} dyn_idx={} id={} sample_pos={} sample_offset={} has_pos={} size={:?} ramp={}",
                    obj_idx,
                    dynamic_idx,
                    id,
                    base_sample_pos + sample_offset,
                    sample_offset,
                    has_pos,
                    size,
                    ramp_duration
                );
            }
            if block.distance.is_some()
                || block.screen_factor.is_some()
                || block.depth_factor.is_some()
                || block.anchor != eac3::ObjectAnchor::Room
            {
                bridge_log!(
                    log::Level::Info,
                    "[harletty][oamd] visual attrs obj_idx={} dyn_idx={} id={} sample_pos={} sample_offset={} anchor={:?} distance={:?} screen_factor={:?} depth_factor={:?} size={:?}",
                    obj_idx,
                    dynamic_idx,
                    id,
                    base_sample_pos + sample_offset,
                    sample_offset,
                    block.anchor,
                    block.distance,
                    block.screen_factor,
                    block.depth_factor,
                    size
                );
            }

            events.push(bridge_api::REvent {
                id,
                sample_pos: base_sample_pos + sample_offset,
                has_pos,
                pos,
                gain_db: event_gain_db(block.gain_db),
                size,
                ramp_duration,
            });
        }
    }

    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::SharedState;

    fn empty_oamd_payload() -> OamdPayload {
        OamdPayload {
            version: 0,
            object_count: 1,
            alternate_object_present: false,
            element_count: 0,
            beds: 1,
            bed_instances: 1,
            bed_or_isf_objects: 1,
            dynamic_objects: 0,
            isf_in_use: false,
            isf_index: None,
            bed_assignment: vec![vec![eac3::BedChannel::LowFrequencyEffects]],
            elements: Vec::new(),
        }
    }

    #[test]
    fn eac3_metadata_declares_objects_sparsely() {
        let mut shared = SharedState::new(false);
        let mut warnings = Eac3OamdWarnings::default();
        let mut payload = empty_oamd_payload();
        payload.object_count = 3;
        payload.dynamic_objects = 2;

        // Two dynamic objects after one fixed (LFE) channel: ids 10/11 on
        // channels 1/2, declared on the first frame only.
        let meta = build_eac3_metadata_frame(&payload, 0, 0, 1, 2, &mut shared, &mut warnings);
        let decl: Vec<(u32, u32)> = meta
            .object_channels
            .iter()
            .map(|oc| (oc.id, oc.channel))
            .collect();
        assert_eq!(decl, vec![(10, 1), (11, 2)]);
        assert!(meta.name_updates.is_empty());

        // Unchanged declaration → sparse (empty) re-emission.
        let again = build_eac3_metadata_frame(&payload, 0, 0, 1, 2, &mut shared, &mut warnings);
        assert!(again.object_channels.is_empty());
    }

    /// What no parser gives plays at 0 dB here, where the CLI mutes it.
    #[test]
    fn a_gain_that_is_no_number_plays_at_unity() {
        assert_eq!(event_gain_db(Some(f32::NAN)), 0);
        assert_eq!(event_gain_db(Some(f32::INFINITY)), 0);
        assert_eq!(event_gain_db(Some(f32::NEG_INFINITY)), i8::MIN);
    }

    /// An object's OAMD gain reaches its event in dB, and a muted object as
    /// the host's −∞ sentinel rather than at full level.
    #[test]
    fn eac3_extract_events_carries_the_object_gain_in_db() {
        use eac3::{OamdBlockUpdate, OamdElement, OamdElementKind, OamdObjectBlock};

        let gains = [
            Some(0.0),
            Some(-6.0),
            Some(15.0),
            Some(-49.0),
            Some(f32::NEG_INFINITY),
            None,
        ];
        let mut payload = empty_oamd_payload();
        payload.object_count = gains.len();
        payload.beds = 0;
        payload.bed_instances = 0;
        payload.bed_or_isf_objects = 0;
        payload.dynamic_objects = gains.len();
        payload.element_count = 1;
        payload.elements = vec![OamdElement {
            element_index: 1,
            byte_length: 0,
            kind: OamdElementKind::Object(eac3::OamdObjectElement {
                sample_offset: 0,
                block_updates: vec![OamdBlockUpdate {
                    offset: 0,
                    ramp_duration: 0,
                }],
                object_blocks: gains
                    .iter()
                    .map(|&gain_db| {
                        vec![OamdObjectBlock {
                            gain_db,
                            ..OamdObjectBlock::default()
                        }]
                    })
                    .collect(),
            }),
        }];

        let events = extract_eac3_events(&payload, 0, gains.len());
        let event_gains: Vec<i8> = events.iter().map(|e| e.gain_db).collect();
        assert_eq!(event_gains, [0, -6, 15, -49, i8::MIN, 0]);
    }

    /// A payload with one bed object per entry of `bed` (LFE first in the
    /// usual JOC layout), then one dynamic object, each with its own gain.
    fn payload_with_bed_gains(
        bed: &[eac3::BedChannel],
        bed_gains: &[Option<f32>],
        ramp_duration: i16,
    ) -> OamdPayload {
        use eac3::{OamdBlockUpdate, OamdElement, OamdElementKind, OamdObjectBlock};

        let mut payload = empty_oamd_payload();
        payload.object_count = bed.len() + 1;
        payload.beds = bed.len();
        payload.bed_or_isf_objects = bed.len();
        payload.dynamic_objects = 1;
        payload.bed_assignment = vec![bed.to_vec()];
        payload.element_count = 1;
        payload.elements = vec![OamdElement {
            element_index: 1,
            byte_length: 0,
            kind: OamdElementKind::Object(eac3::OamdObjectElement {
                sample_offset: 0,
                block_updates: vec![OamdBlockUpdate {
                    offset: 0,
                    ramp_duration,
                }],
                object_blocks: bed_gains
                    .iter()
                    .copied()
                    .chain([Some(-3.0)])
                    .map(|gain_db| {
                        vec![OamdObjectBlock {
                            gain_db,
                            ..OamdObjectBlock::default()
                        }]
                    })
                    .collect(),
            }),
        }];
        payload
    }

    fn gains(meta: &RMetadataFrame) -> Vec<(u32, i8)> {
        meta.channel_gains
            .iter()
            .map(|g| (g.channel, g.gain_db))
            .collect()
    }

    /// The E-AC-3 parser hands over an update's offset with `32 x
    /// block_offset_factor` in it: it is added once, on its own.
    #[test]
    fn an_eac3_update_is_dated_by_its_parsed_offset_alone() {
        let mut payload = payload_with_bed_gains(&[], &[], 0);
        let eac3::OamdElementKind::Object(object) = &mut payload.elements[0].kind else {
            panic!("an object element");
        };
        // sample_offset 5, block_offset_factor 3.
        object.sample_offset = 5;
        object.block_updates[0].offset = 5 + 3 * 32;
        let events = extract_eac3_events(&payload, 1536, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sample_pos, 1536 + 101);
    }

    /// The LFE bed object's gain reaches the fixed LFE channel in dB, with
    /// the block's ramp, as the TrueHD path states its bed gains; the
    /// dynamic object's gain stays on its event.
    #[test]
    fn eac3_metadata_carries_the_lfe_bed_gain() {
        use eac3::BedChannel::LowFrequencyEffects;

        let mut shared = SharedState::new(false);
        let mut warnings = Eac3OamdWarnings::default();
        let payload = payload_with_bed_gains(&[LowFrequencyEffects], &[Some(-10.0)], 64);
        let meta = build_eac3_metadata_frame(&payload, 0, 0, 1, 1, &mut shared, &mut warnings);
        assert_eq!(gains(&meta), [(0, -10)]);
        assert_eq!(meta.ramp_duration, 64);
        let events: Vec<(u32, i8)> = meta.events.iter().map(|e| (e.id, e.gain_db)).collect();
        assert_eq!(events, [(10, -3)]);

        // A muted LFE bed is the host's −∞ sentinel, not full level.
        let payload = payload_with_bed_gains(&[LowFrequencyEffects], &[Some(f32::NEG_INFINITY)], 0);
        let meta = build_eac3_metadata_frame(&payload, 0, 0, 1, 1, &mut shared, &mut warnings);
        assert_eq!(gains(&meta), [(0, i8::MIN)]);
    }

    /// Only the LFE has an output channel: a bed member that feeds the JOC
    /// decode gets no channel gain, and neither does an LFE bed object when
    /// the core carries no LFE channel.
    #[test]
    fn eac3_metadata_states_no_gain_for_a_bed_member_without_a_channel() {
        use eac3::BedChannel::{Center, LowFrequencyEffects};

        let mut shared = SharedState::new(false);
        let mut warnings = Eac3OamdWarnings::default();
        let payload = payload_with_bed_gains(
            &[Center, LowFrequencyEffects],
            &[Some(-20.0), Some(-4.0)],
            0,
        );
        let meta = build_eac3_metadata_frame(&payload, 0, 0, 1, 1, &mut shared, &mut warnings);
        assert_eq!(gains(&meta), [(0, -4)]);

        let payload = payload_with_bed_gains(&[LowFrequencyEffects], &[Some(-4.0)], 0);
        let meta = build_eac3_metadata_frame(&payload, 0, 0, 0, 1, &mut shared, &mut warnings);
        assert!(meta.channel_gains.is_empty());
        assert_eq!(meta.ramp_duration, 0);
    }

    /// `payload` with `isf` ISF objects at 0 dB after its bed objects, as
    /// the object list orders them (ETSI TS 103 420, clause 5.6.4.8).
    fn with_isf_objects(mut payload: OamdPayload, isf: usize) -> OamdPayload {
        let eac3::OamdElementKind::Object(ref mut element) = payload.elements[0].kind else {
            unreachable!("payload_with_bed_gains builds an object element");
        };
        let bed = payload.bed_or_isf_objects;
        for _ in 0..isf {
            element.object_blocks.insert(
                bed,
                vec![eac3::OamdObjectBlock {
                    gain_db: Some(0.0),
                    ..eac3::OamdObjectBlock::default()
                }],
            );
        }
        payload.isf_in_use = true;
        payload.isf_index = Some(0);
        payload.bed_or_isf_objects += isf;
        payload.object_count += isf;
        payload
    }

    /// An LFE bed keeps its gain when the program also carries ISF objects:
    /// the bed objects come first. Without an LFE bed there is no gain.
    #[test]
    fn eac3_metadata_carries_the_lfe_bed_gain_next_to_isf_objects() {
        use eac3::BedChannel::LowFrequencyEffects;

        let mut shared = SharedState::new(false);
        let mut warnings = Eac3OamdWarnings::default();
        let payload = with_isf_objects(
            payload_with_bed_gains(&[LowFrequencyEffects], &[Some(f32::NEG_INFINITY)], 0),
            2,
        );
        let meta = build_eac3_metadata_frame(&payload, 0, 0, 1, 1, &mut shared, &mut warnings);
        assert_eq!(gains(&meta), [(0, i8::MIN)]);
        let events: Vec<(u32, i8)> = meta.events.iter().map(|e| (e.id, e.gain_db)).collect();
        assert_eq!(events, [(10, -3)]);

        let payload = with_isf_objects(payload_with_bed_gains(&[], &[], 0), 2);
        let meta = build_eac3_metadata_frame(&payload, 0, 0, 1, 1, &mut shared, &mut warnings);
        assert!(meta.channel_gains.is_empty());
    }

    /// A frame states one gain per fixed channel, from its first sample: an
    /// LFE gain change in a later block cannot be dated, so the first
    /// block's gain is applied and the dropped change is counted.
    #[test]
    fn eac3_metadata_counts_an_lfe_gain_change_after_the_first_block() {
        use eac3::BedChannel::LowFrequencyEffects;
        use eac3::OamdObjectBlock;

        let mut shared = SharedState::new(false);
        let mut warnings = Eac3OamdWarnings::default();
        let mut payload =
            payload_with_bed_gains(&[LowFrequencyEffects], &[Some(f32::NEG_INFINITY)], 32);
        let eac3::OamdElementKind::Object(ref mut element) = payload.elements[0].kind else {
            unreachable!("payload_with_bed_gains builds an object element");
        };
        element.block_updates.push(eac3::OamdBlockUpdate {
            offset: 16,
            ramp_duration: 64,
        });
        for (object, gain_db) in [(0, Some(0.0)), (1, Some(-3.0))] {
            element.object_blocks[object].push(OamdObjectBlock {
                gain_db,
                ..OamdObjectBlock::default()
            });
        }

        let meta = build_eac3_metadata_frame(&payload, 0, 0, 1, 1, &mut shared, &mut warnings);
        assert_eq!(gains(&meta), [(0, i8::MIN)]);
        assert_eq!(meta.ramp_duration, 32);
        assert_eq!(warnings.later_lfe_gain_updates.count(), 1);

        // A later block that keeps the gain drops nothing.
        let eac3::OamdElementKind::Object(ref mut element) = payload.elements[0].kind else {
            unreachable!();
        };
        element.object_blocks[0][1].gain_db = Some(f32::NEG_INFINITY);
        let meta = build_eac3_metadata_frame(&payload, 0, 0, 1, 1, &mut shared, &mut warnings);
        assert_eq!(gains(&meta), [(0, i8::MIN)]);
        assert_eq!(warnings.later_lfe_gain_updates.count(), 1);
    }

    /// Anisotropic OAMD size [w, d, h] is preserved end-to-end without any
    /// L2-norm or single-axis collapse.
    #[test]
    fn eac3_extract_events_preserves_anisotropic_size() {
        use eac3::{
            OamdBlockUpdate, OamdElement, OamdElementKind, OamdObjectBlock, OamdObjectElement,
            ObjectAnchor, Vec3,
        };

        let block = OamdObjectBlock {
            inactive: false,
            basic_info_status: 0,
            basic_info_blocks: None,
            render_info_status: 0,
            render_info_blocks: None,
            anchor: ObjectAnchor::Room,
            gain_db: Some(0.0),
            gain_from_previous_object: false,
            priority: None,
            valid_position: true,
            differential_position: false,
            position: Some(Vec3 {
                x: 0.5,
                y: 0.5,
                z: 0.5,
            }),
            distance: None,
            // Anisotropic: width=0.2, depth=0.5, height=0.9 — must survive.
            size: Some([0.2, 0.5, 0.9]),
            screen_factor: None,
            depth_factor: None,
            additional_data_bytes: 0,
        };
        let payload = OamdPayload {
            version: 0,
            object_count: 1,
            alternate_object_present: false,
            element_count: 1,
            beds: 0,
            bed_instances: 0,
            bed_or_isf_objects: 0,
            dynamic_objects: 1,
            isf_in_use: false,
            isf_index: None,
            bed_assignment: Vec::new(),
            elements: vec![OamdElement {
                element_index: 1,
                byte_length: 0,
                kind: OamdElementKind::Object(OamdObjectElement {
                    sample_offset: 0,
                    block_updates: vec![OamdBlockUpdate {
                        offset: 0,
                        ramp_duration: 0,
                    }],
                    object_blocks: vec![vec![block]],
                }),
            }],
        };

        let events = extract_eac3_events(&payload, 0, 1);
        let dynamic = events.iter().find(|e| e.has_pos).expect("dynamic event");
        let expected: [f64; 3] = [0.2_f32 as f64, 0.5_f32 as f64, 0.9_f32 as f64];
        for axis in 0..3 {
            assert!(
                (dynamic.size[axis] - expected[axis]).abs() < 1e-6,
                "axis {axis}: got {} expected {}",
                dynamic.size[axis],
                expected[axis]
            );
        }
    }
}

/// The object updates of one TrueHD payload, which all take effect on sample `at`.
struct HeldUpdate {
    at: u64,
    ramp_duration: u32,
    events: RVec<bridge_api::REvent>,
}

/// TrueHD object metadata for frames still to go out.
#[derive(Default)]
pub(crate) struct HeldMetadata {
    /// What a dropped access unit states but for its updates, declaration and bed
    /// gains, for the next frame, whichever it is. Empty but at a seamless branch.
    carried: Vec<RMetadataFrame>,
    /// The updates dated past the frame they came with, in time order, until the
    /// frame that plays their sample. The host cannot take back an event it was
    /// given, and a splice can end the stream that stated it first.
    updates: VecDeque<HeldUpdate>,
}

impl HeldMetadata {
    pub(crate) fn clear(&mut self) {
        self.carried.clear();
        self.updates.clear();
    }

    /// Forgets the updates due on sample `from` or later, where the stream that
    /// stated them ends.
    pub(crate) fn drop_updates_from(&mut self, from: u64) {
        let kept = self.updates.partition_point(|held| held.at < from);
        self.updates.truncate(kept);
    }

    #[cfg(test)]
    pub(crate) fn has_updates(&self) -> bool {
        !self.updates.is_empty()
    }

    /// Keeps `meta`, of a dropped access unit, for the frame that starts on its
    /// `sample_pos`. How long that frame is is not known yet: the updates wait for
    /// the one that plays them, as [`hold_from`](Self::hold_from) has them wait.
    pub(crate) fn carry(&mut self, limit: u64, mut meta: RMetadataFrame) {
        self.hold_from(meta.sample_pos, limit, &mut meta);
        self.carried.push(meta);
    }

    /// Takes the events out of `meta` when they are due on sample `end` or later,
    /// but before `limit`: the host does not wait for a date a second or more
    /// ahead, and the limit bounds what a damaged stream can have held. The rest
    /// of `meta`, declaration and bed gains, stays.
    pub(crate) fn hold_from(&mut self, end: u64, limit: u64, meta: &mut RMetadataFrame) {
        // One payload states one update block: its events share their sample.
        let Some(at) = meta.events.first().map(|event| event.sample_pos) else {
            return;
        };
        if at < end || at >= limit {
            return;
        }
        // Behind those due on the same sample, which came first.
        let slot = self.updates.partition_point(|held| held.at <= at);
        self.updates.insert(
            slot,
            HeldUpdate {
                at,
                ramp_duration: meta.ramp_duration,
                events: std::mem::take(&mut meta.events),
            },
        );
    }

    /// What is due before sample `end`, for the frame that starts on `start`: what
    /// a dropped access unit left, then the updates. Allocates nothing when there
    /// is none.
    pub(crate) fn take_due(&mut self, start: u64, end: u64) -> RVec<RMetadataFrame> {
        let mut due = RVec::new();
        due.extend(self.carried.drain(..));
        while self.updates.front().is_some_and(|held| held.at < end) {
            let Some(held) = self.updates.pop_front() else {
                break;
            };
            due.push(RMetadataFrame {
                events: held.events,
                object_channels: RVec::new(),
                channel_gains: RVec::new(),
                name_updates: RVec::new(),
                sample_pos: start,
                ramp_duration: held.ramp_duration,
            });
        }
        due
    }
}

/// The TrueHD object metadata the bridge could not use, since the last reset.
///
/// Object content the bridge does not support (ISF objects, say) shows the
/// same condition on every OAMD frame, so each is logged on its 1st, 2nd,
/// 4th, 8th... frame only.
#[derive(Debug, Default)]
pub(crate) struct OamdWarnings {
    /// Frames skipped for a `num_obj_info_blocks` other than 1.
    pub(crate) unsupported_obj_info_blocks: RepeatCounter,
    /// Frames skipped for a bed assignment count other than 1.
    pub(crate) unsupported_bed_assignments: RepeatCounter,
    /// Frames skipped for carrying ISF objects.
    pub(crate) unsupported_isf_objects: RepeatCounter,
    /// Frames with objects missing their object data.
    pub(crate) missing_object_data: RepeatCounter,
    /// Frames with objects whose object data holds no block.
    pub(crate) empty_object_blocks: RepeatCounter,
    /// Frames with bed objects past the bed assignment.
    pub(crate) bed_index_out_of_range: RepeatCounter,
    /// Frames with objects that have no DAMF position.
    pub(crate) missing_damf_positions: RepeatCounter,
}

/// Build an [`RMetadataFrame`] from a TrueHD OAMD payload.
///
/// Fixed channels are described by the frame's channel labels; the metadata
/// carries the dynamic-object events, the sparse object↔channel declaration
/// and the OAMD bed-gain automation. Names are not emitted: the engine
/// derives fixed-channel names from labels and falls back to `Obj_<id>`,
/// matching the legacy generated names.
pub(crate) fn build_metadata_frame_from_oamd(
    oamd: &ObjectAudioMetadataPayload,
    evo_base: u64,
    frame_sample_pos: u64,
    declared_object_channels: &mut Option<RVec<bridge_api::RObjectChannel>>,
    warnings: &mut OamdWarnings,
    #[cfg(feature = "bridge-perf")] perf: &mut crate::perf::PerfStats,
) -> RMetadataFrame {
    #[cfg(feature = "bridge-perf")]
    let events_started = Instant::now();
    let mut extracted = extract_events(oamd, evo_base, warnings);
    // An update of an access unit that was dropped can be due before the frame
    // it goes out with: it takes effect on that frame's first sample.
    for event in extracted.events.iter_mut() {
        event.sample_pos = event.sample_pos.max(frame_sample_pos);
    }
    #[cfg(feature = "bridge-perf")]
    perf.record_build_metadata_events(events_started.elapsed());

    let current: RVec<bridge_api::RObjectChannel> = extracted
        .objects
        .iter()
        .map(|&(id, channel)| bridge_api::RObjectChannel {
            id,
            channel: channel as u32,
        })
        .collect();
    let object_channels = declare_object_channels(declared_object_channels, current);

    let ramp_duration = oamd
        .object_element
        .as_ref()
        .and_then(|e| e.md_update_info.block_update_info.first())
        .map(|b| b.ramp_duration as u32)
        .unwrap_or(0);

    RMetadataFrame {
        events: extracted.events,
        object_channels,
        channel_gains: extracted.channel_gains,
        name_updates: RVec::new(),
        sample_pos: frame_sample_pos,
        ramp_duration,
    }
}

/// Extract spatial events from a TrueHD OAMD frame.
struct ExtractedTruehdMetadata {
    /// Dynamic-object events (ids match `objects`).
    events: RVec<bridge_api::REvent>,
    /// OAMD gain automation for the bed members, by PCM channel.
    channel_gains: RVec<bridge_api::RChannelGain>,
    /// Dynamic-object declaration: (id, PCM channel).
    objects: Vec<(u32, usize)>,
}

impl ExtractedTruehdMetadata {
    fn empty() -> Self {
        Self {
            events: RVec::new(),
            channel_gains: RVec::new(),
            objects: Vec::new(),
        }
    }
}

fn extract_events(
    oamd: &ObjectAudioMetadataPayload,
    base_sample_pos: u64,
    warnings: &mut OamdWarnings,
) -> ExtractedTruehdMetadata {
    let object_count = oamd.object_count;
    let Some(object_element) = &oamd.object_element else {
        return ExtractedTruehdMetadata::empty();
    };

    if object_element.md_update_info.num_obj_info_blocks != 1 {
        if let Some(frames) = warnings.unsupported_obj_info_blocks.note() {
            bridge_log!(
                log::Level::Warn,
                "atmos-bridge: unsupported OAMD with num_obj_info_blocks={} (expected 1); skipping metadata frame ({frames} frame(s) so far)",
                object_element.md_update_info.num_obj_info_blocks
            );
        }
        return ExtractedTruehdMetadata::empty();
    }
    if oamd.program_assignment.bed_assignment.len() != 1 {
        if let Some(frames) = warnings.unsupported_bed_assignments.note() {
            bridge_log!(
                log::Level::Warn,
                "atmos-bridge: unsupported OAMD with bed_assignment_count={} (expected 1); skipping metadata frame ({frames} frame(s) so far)",
                oamd.program_assignment.bed_assignment.len()
            );
        }
        return ExtractedTruehdMetadata::empty();
    }
    if oamd.program_assignment.num_isf_objects != 0 {
        if let Some(frames) = warnings.unsupported_isf_objects.note() {
            bridge_log!(
                log::Level::Warn,
                "atmos-bridge: unsupported OAMD with num_isf_objects={} (expected 0); skipping metadata frame ({frames} frame(s) so far)",
                oamd.program_assignment.num_isf_objects
            );
        }
        return ExtractedTruehdMetadata::empty();
    }

    let sample_offset = object_element.md_update_info.sample_offset as u64;
    let first_update = &object_element.md_update_info.block_update_info[0];
    let ramp_duration = first_update.ramp_duration as u32;
    // ETSI TS 103 420, clause 5.3.2: an update starts at `sample_offset +
    // 32 x block_offset_factor`. That can be past the end of the access unit:
    // the update is then held until its sample ([`HeldMetadata`]).
    let block_offset = 32 * u64::from(first_update.block_offset_factor_bits);
    let sample_pos = base_sample_pos + sample_offset + block_offset;

    let pos_vec = oamd.get_damf_pos();
    let bed_index_vec = oamd
        .program_assignment
        .bed_assignment
        .first()
        .map(|b| b.to_index_vec())
        .unwrap_or_default();

    let mut events: RVec<bridge_api::REvent> = RVec::with_capacity(object_count);
    let mut channel_gains: RVec<bridge_api::RChannelGain> = RVec::new();
    let mut objects: Vec<(u32, usize)> = Vec::new();
    let mut missing_object_data = 0usize;
    let mut empty_object_blocks = 0usize;
    let mut bed_index_oob = 0usize;
    let mut missing_damf_pos = 0usize;

    for i in 0..object_count {
        let Some(object_blocks) = object_element.object_data.get(i) else {
            missing_object_data += 1;
            continue;
        };
        let Some(object_data) = object_blocks.first() else {
            empty_object_blocks += 1;
            continue;
        };

        if object_data.b_object_in_bed_or_isf {
            // Bed member: its channel is fixed (described by the frame's
            // labels); OAMD only contributes live gain automation.
            if bed_index_vec.get(i).is_none() {
                bed_index_oob += 1;
                continue;
            }
            channel_gains.push(bridge_api::RChannelGain {
                channel: i as u32,
                gain_db: object_data.object_basic_info.object_gain,
            });
            continue;
        }

        let id = (i + 10 - bed_index_vec.len()) as u32;
        let render = &object_data.object_render_info;
        let (has_pos, pos, size) = match pos_vec.get(i).and_then(|raw_blocks| raw_blocks.first()) {
            Some(raw) if raw.len() >= 3 => (true, [raw[0], raw[1], raw[2]], render.object_size),
            Some(_) => (false, [0.0; 3], [0.0; 3]),
            None => {
                missing_damf_pos += 1;
                (false, [0.0; 3], [0.0; 3])
            }
        };

        objects.push((id, i));
        events.push(bridge_api::REvent {
            id,
            sample_pos,
            has_pos,
            pos,
            gain_db: object_data.object_basic_info.object_gain,
            size,
            ramp_duration,
        });
    }

    if missing_object_data > 0
        && let Some(frames) = warnings.missing_object_data.note()
    {
        bridge_log!(
            log::Level::Warn,
            "atmos-bridge: missing object_data for {} object(s) (object_count={}); skipped ({frames} frame(s) so far)",
            missing_object_data,
            object_count
        );
    }
    if empty_object_blocks > 0
        && let Some(frames) = warnings.empty_object_blocks.note()
    {
        bridge_log!(
            log::Level::Warn,
            "atmos-bridge: empty object_data blocks for {} object(s); skipped ({frames} frame(s) so far)",
            empty_object_blocks
        );
    }
    if bed_index_oob > 0
        && let Some(frames) = warnings.bed_index_out_of_range.note()
    {
        bridge_log!(
            log::Level::Warn,
            "atmos-bridge: bed index out-of-range for {} object(s) (bed_index_len={}); skipped ({frames} frame(s) so far)",
            bed_index_oob,
            bed_index_vec.len()
        );
    }
    if missing_damf_pos > 0
        && let Some(frames) = warnings.missing_damf_positions.note()
    {
        bridge_log!(
            log::Level::Warn,
            "atmos-bridge: missing DAMF position for {} object(s); positions omitted ({frames} frame(s) so far)",
            missing_damf_pos
        );
    }

    ExtractedTruehdMetadata {
        events,
        channel_gains,
        objects,
    }
}

/// The order of `obj_basic_info_bits` in the parser the TrueHD decoder reads
/// object metadata with: the gain on bit 1 and the priority on bit 0, as
/// `eac3` reads the same syntax. The crates.io `oamd` has them the other way
/// round, so these fail when the `oamd` pin of the root manifest is dropped
/// before a release has the order.
#[cfg(test)]
mod truehd_oamd_basic_info_mask {
    use truehd::structs::oamd::ObjectAudioMetadataPayload;

    /// The gain `object_gain_idx` 1 codes: minus infinity.
    const MUTED: i8 = -128;

    /// One dynamic object over two info blocks. The first codes a gain of 6 dB
    /// and the default priority. `PRIORITY_ONLY` then updates the priority alone
    /// (`obj_basic_info_bits` 1) to 16/32, and `GAIN_ONLY` the gain alone
    /// (`obj_basic_info_bits` 2) to minus infinity.
    const PRIORITY_ONLY: [u8; 13] = [
        0x01, 0x04, 0x64, 0x08, 0x00, 0x05, 0x13, 0x7d, 0xf8, 0x00, 0x0d, 0x40, 0x00,
    ];
    const GAIN_ONLY: [u8; 12] = [
        0x01, 0x04, 0x60, 0x08, 0x00, 0x05, 0x13, 0x7d, 0xf8, 0x00, 0x0e, 0x40,
    ];

    /// The gain and the priority of the object in each of its two blocks.
    fn basic_info(payload: &[u8]) -> [(i8, f64); 2] {
        let payload = ObjectAudioMetadataPayload::read(payload).expect("the payload parses");
        let blocks = &payload
            .object_element
            .expect("an object element")
            .object_data[0];

        [0, 1].map(|block| {
            let info = &blocks[block].object_basic_info;
            (info.object_gain, info.object_priority)
        })
    }

    #[test]
    fn a_priority_update_leaves_the_gain() {
        assert_eq!(basic_info(&PRIORITY_ONLY), [(6, 1.0), (6, 0.5)]);
    }

    #[test]
    fn a_gain_update_leaves_the_priority() {
        assert_eq!(basic_info(&GAIN_ONLY), [(6, 1.0), (MUTED, 1.0)]);
    }
}

/// TrueHD object metadata the bridge cannot use is counted once per frame.
#[cfg(test)]
mod truehd_oamd_warnings {
    use super::{OamdWarnings, extract_events};
    use truehd::structs::oamd::{
        BedAssignment, BlockUpdateInfo, MDUpdateInfo, ObjectAudioMetadataPayload, ObjectElement,
        ObjectInfoBlock, ProgramAssignment,
    };

    /// One LFE bed object, then a dynamic one: what the bridge reads.
    fn usable() -> ObjectAudioMetadataPayload {
        let bed = ObjectInfoBlock {
            b_object_in_bed_or_isf: true,
            ..Default::default()
        };
        ObjectAudioMetadataPayload {
            object_count: 2,
            program_assignment: ProgramAssignment {
                bed_assignment: vec![BedAssignment::with_lfe_only()],
                ..Default::default()
            },
            object_element: Some(ObjectElement {
                md_update_info: MDUpdateInfo {
                    num_obj_info_blocks: 1,
                    block_update_info: vec![BlockUpdateInfo::default()],
                    ..Default::default()
                },
                object_data: vec![vec![bed], vec![ObjectInfoBlock::default()]],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn element(oamd: &mut ObjectAudioMetadataPayload) -> &mut ObjectElement {
        oamd.object_element.as_mut().unwrap()
    }

    fn total(warnings: &OamdWarnings) -> u64 {
        [
            warnings.unsupported_obj_info_blocks,
            warnings.unsupported_bed_assignments,
            warnings.unsupported_isf_objects,
            warnings.missing_object_data,
            warnings.empty_object_blocks,
            warnings.bed_index_out_of_range,
            warnings.missing_damf_positions,
        ]
        .iter()
        .map(|counter: &crate::logging::RepeatCounter| counter.count())
        .sum()
    }

    /// Feed the same frame repeatedly: its condition is counted once per
    /// frame, and nothing else is.
    fn assert_counted_per_frame(
        oamd: &ObjectAudioMetadataPayload,
        counter: fn(&OamdWarnings) -> u64,
    ) {
        let mut warnings = OamdWarnings::default();
        for frames in 1..=20 {
            extract_events(oamd, 0, &mut warnings);
            assert_eq!(counter(&warnings), frames);
            assert_eq!(total(&warnings), frames, "{warnings:?}");
        }
    }

    #[test]
    fn a_usable_frame_counts_nothing() {
        let mut warnings = OamdWarnings::default();
        for _ in 0..3 {
            let extracted = extract_events(&usable(), 0, &mut warnings);
            assert_eq!(extracted.events.len(), 1);
            assert_eq!(extracted.channel_gains.len(), 1);
        }
        assert_eq!(total(&warnings), 0);
    }

    /// An update block starts 32 samples per `block_offset_factor` after the
    /// payload's own offset (ETSI TS 103 420, clause 5.3.2); the six bits of
    /// the factor reach past the access unit.
    #[test]
    fn an_update_block_is_dated_by_its_offset_factor() {
        let mut oamd = usable();
        element(&mut oamd).md_update_info.sample_offset = 16;
        for (factor, expected) in [(0, 5136), (1, 5168), (10, 5456), (63, 7152)] {
            element(&mut oamd).md_update_info.block_update_info[0].block_offset_factor_bits =
                factor;
            let extracted = extract_events(&oamd, 5120, &mut OamdWarnings::default());
            assert_eq!(extracted.events.len(), 1);
            assert_eq!(extracted.events[0].sample_pos, expected, "factor {factor}");
        }
    }

    #[test]
    fn several_obj_info_blocks_are_counted_per_frame() {
        let mut oamd = usable();
        element(&mut oamd).md_update_info.num_obj_info_blocks = 2;
        assert_counted_per_frame(&oamd, |w| w.unsupported_obj_info_blocks.count());
    }

    #[test]
    fn a_bed_assignment_count_other_than_one_is_counted_per_frame() {
        let mut oamd = usable();
        oamd.program_assignment.bed_assignment.clear();
        assert_counted_per_frame(&oamd, |w| w.unsupported_bed_assignments.count());
    }

    #[test]
    fn isf_objects_are_counted_per_frame() {
        let mut oamd = usable();
        oamd.program_assignment.num_isf_objects = 4;
        assert_counted_per_frame(&oamd, |w| w.unsupported_isf_objects.count());
    }

    #[test]
    fn missing_object_data_is_counted_per_frame() {
        let mut oamd = usable();
        oamd.object_count = 3;
        assert_counted_per_frame(&oamd, |w| w.missing_object_data.count());
    }

    #[test]
    fn empty_object_data_blocks_are_counted_per_frame() {
        let mut oamd = usable();
        element(&mut oamd).object_data[1].clear();
        assert_counted_per_frame(&oamd, |w| w.empty_object_blocks.count());
    }

    #[test]
    fn a_bed_object_past_the_bed_assignment_is_counted_per_frame() {
        let mut oamd = usable();
        element(&mut oamd).object_data[1][0].b_object_in_bed_or_isf = true;
        assert_counted_per_frame(&oamd, |w| w.bed_index_out_of_range.count());
    }
}
