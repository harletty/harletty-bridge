// SPDX-License-Identifier: Apache-2.0
use crate::speaker::oamd_speaker;
use damf::UnsupportedPayload;
use decode_session::gain::{NonNumericGain, stored_gain_db};
use eac3::{BedChannel, OamdElementKind, OamdObjectBlock, OamdObjectElement, OamdPayload};
use truehd::structs::oamd::{
    BedAssignment, BlockUpdateInfo, MDUpdateInfo, ObjectAudioMetadataPayload, ObjectBasicInfo,
    ObjectData, ObjectElement, ObjectInfoBlock, ObjectRenderInfo, ProgramAssignment,
    SpeakerLabels,
};

/// The metadata speaker of a bed channel. The metadata has no rear centre, so
/// a bed it declares never has one either: only a core's own channel order
/// does, which is not mapped here.
fn bed_channel_to_speaker(channel: BedChannel) -> Option<SpeakerLabels> {
    oamd_speaker(decode_session::eac3_bed_speaker!(channel))
}

fn convert_bed_assignment(eac3_beds: &[Vec<BedChannel>]) -> Vec<BedAssignment> {
    eac3_beds
        .iter()
        .map(|channels| {
            let mut assignment = BedAssignment::default();
            for &ch in channels {
                if let Some(speaker) = bed_channel_to_speaker(ch) {
                    assignment.0[speaker as usize] = true;
                }
            }
            assignment
        })
        .collect()
}

fn gain_to_i8(gain_db: Option<f32>) -> i8 {
    stored_gain_db(gain_db, NonNumericGain::Mute)
}

fn convert_object_block(
    eac3_block: &OamdObjectBlock,
    in_bed: bool,
) -> ObjectInfoBlock {
    let mut info = ObjectInfoBlock {
        b_object_not_active: eac3_block.inactive,
        b_object_in_bed_or_isf: in_bed,
        ..Default::default()
    };

    info.object_basic_info = ObjectBasicInfo {
        object_gain: gain_to_i8(eac3_block.gain_db),
        object_priority: eac3_block.priority.map(|p| f64::from(p) / 32.0).unwrap_or(0.0),
    };

    let mut render = ObjectRenderInfo::default();
    if let Some(pos) = eac3_block.position {
        render.pos3d = [pos.x as f64, pos.y as f64, pos.z as f64];
    }
    if let Some(size) = eac3_block.size {
        render.object_size = [size[0] as f64, size[1] as f64, size[2] as f64];
    }
    if let Some(d) = eac3_block.distance {
        render.b_object_distance_specified = true;
        render.distance_factor = Some(d as f64);
    }
    if let Some(sf) = eac3_block.screen_factor {
        render.b_object_use_screen_ref = true;
        render.screen_factor = sf as f64;
    }
    if let Some(df) = eac3_block.depth_factor {
        render.depth_factor = df as f64;
    }
    info.object_render_info = render;

    info
}

fn synthesize_object_element(
    eac3_object: &OamdObjectElement,
    bed_count: usize,
) -> ObjectElement {
    let sample_offset = eac3_object
        .block_updates
        .first()
        .map(|b| b.offset.max(0) as usize)
        .unwrap_or(0);
    let ramp_duration = eac3_object
        .block_updates
        .first()
        .map(|b| b.ramp_duration.max(0) as u16)
        .unwrap_or(0);

    let md_update_info = MDUpdateInfo {
        sample_offset,
        num_obj_info_blocks: 1,
        block_update_info: vec![BlockUpdateInfo {
            block_offset_factor_bits: 0,
            ramp_duration_code: 0,
            ramp_duration,
        }],
    };

    let mut object_data: Vec<ObjectData> = Vec::with_capacity(eac3_object.object_blocks.len());
    for (object_index, blocks) in eac3_object.object_blocks.iter().enumerate() {
        let in_bed = object_index < bed_count;
        let first_block = blocks
            .first()
            .map(|b| convert_object_block(b, in_bed))
            .unwrap_or_else(|| ObjectInfoBlock {
                b_object_not_active: true,
                b_object_in_bed_or_isf: in_bed,
                ..Default::default()
            });
        object_data.push(vec![first_block]);
    }

    ObjectElement {
        md_update_info,
        b_reserved_data_not_present: true,
        reserved_data: 0,
        object_data,
    }
}

/// Convert one E-AC-3 OAMD payload. `sample_offset` is where in its frame's
/// PCM the payload starts to apply, as `ObjectPcmFrame::oamd_payloads` dates
/// it: the frame's latency included, not the bitstream's own offset.
pub fn convert_oamd(
    eac3: &OamdPayload,
    sample_offset: u32,
) -> ObjectAudioMetadataPayload {
    let bed_assignment = convert_bed_assignment(&eac3.bed_assignment);

    let program_assignment = ProgramAssignment {
        b_bed_chan_distribute: false,
        bed_assignment,
        num_bed_objects: eac3.beds,
        num_isf_objects: 0,
        num_dynamic_objects: eac3.dynamic_objects,
    };

    let bed_count = program_assignment.beds_or_isf_count();
    let object_element = eac3
        .elements
        .iter()
        .find_map(|element| match &element.kind {
            OamdElementKind::Object(obj) => Some(synthesize_object_element(obj, bed_count)),
            _ => None,
        });

    ObjectAudioMetadataPayload {
        evo_sample_offset: u64::from(sample_offset),
        oamd_version: 0,
        object_count: eac3.object_count,
        program_assignment,
        b_alternate_object_data_present: eac3.alternate_object_present,
        object_element,
        trim_element: None,
        extended_object_element: None,
        // The elements a synthesized payload states nothing about: headphone
        // rendering intent and per-object dialogue indication.
        ..Default::default()
    }
}

/// What the metadata text cannot express of a payload as sent, by the rules
/// of [`UnsupportedPayload::of_sent`]. [`convert_oamd`] keeps only the first
/// update block of the first object element and leaves ISF objects out, so its
/// result no longer tells.
///
/// ISF objects are reported without an object element too: they put the header
/// at odds with the audio whether or not an event is written.
pub fn unsupported_payload(eac3: &OamdPayload) -> Option<UnsupportedPayload> {
    let mut elements = eac3.elements.iter().filter_map(|element| match &element.kind {
        OamdElementKind::Object(object) => Some(object.block_updates.len()),
        _ => None,
    });
    let Some(blocks) = elements.next() else {
        return isf_objects(eac3);
    };
    let further_elements = elements.count();
    if further_elements > 0 {
        Some(UnsupportedPayload::MultipleObjectElements(
            1 + further_elements,
        ))
    } else if blocks > 1 {
        Some(UnsupportedPayload::MultipleUpdateBlocks(blocks))
    } else if eac3.bed_assignment.len() != 1 {
        Some(UnsupportedPayload::MultipleBedInstances(
            eac3.bed_assignment.len(),
        ))
    } else {
        isf_objects(eac3)
    }
}

/// The ISF objects of a payload, if it has any. They are elements of the
/// stream that a master set has no name for: without them the header and the
/// events no longer number the channels of the audio, so nothing can be written
/// from such a payload.
pub fn isf_objects(eac3: &OamdPayload) -> Option<UnsupportedPayload> {
    let count = eac3.bed_or_isf_objects.saturating_sub(eac3.beds);
    (count != 0).then_some(UnsupportedPayload::IsfObjects(count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use damf::{Data, SourceCodec};
    use eac3::{OamdBlockUpdate, OamdElement, OamdElementKind, ObjectAnchor, Vec3};
    use std::path::Path;

    fn empty_eac3_payload() -> OamdPayload {
        OamdPayload {
            version: 0,
            object_count: 0,
            alternate_object_present: false,
            element_count: 0,
            beds: 0,
            bed_instances: 0,
            bed_or_isf_objects: 0,
            dynamic_objects: 0,
            isf_in_use: false,
            isf_index: None,
            bed_assignment: Vec::new(),
            elements: Vec::new(),
        }
    }

    #[test]
    fn maps_5_1_bed() {
        let mut payload = empty_eac3_payload();
        payload.beds = 6;
        payload.object_count = 6;
        payload.bed_instances = 1;
        payload.bed_or_isf_objects = 6;
        payload.bed_assignment = vec![vec![
            BedChannel::FrontLeft,
            BedChannel::FrontRight,
            BedChannel::Center,
            BedChannel::LowFrequencyEffects,
            BedChannel::SurroundLeft,
            BedChannel::SurroundRight,
        ]];
        let out = convert_oamd(&payload, 0);
        let bed = &out.program_assignment.bed_assignment[0];
        assert!(bed.0[SpeakerLabels::L as usize]);
        assert!(bed.0[SpeakerLabels::R as usize]);
        assert!(bed.0[SpeakerLabels::C as usize]);
        assert!(bed.0[SpeakerLabels::LFE as usize]);
        assert!(bed.0[SpeakerLabels::Lss as usize]);
        assert!(bed.0[SpeakerLabels::Rss as usize]);
    }

    /// The bed assignment is indexed by speaker code. The one bed channel
    /// without a speaker is the rear centre, which has a label in the bridge.
    #[test]
    fn each_bed_channel_has_its_speaker_but_the_rear_centre() {
        use BedChannel::*;
        let bed = [
            (FrontLeft, SpeakerLabels::L),
            (FrontRight, SpeakerLabels::R),
            (Center, SpeakerLabels::C),
            (LowFrequencyEffects, SpeakerLabels::LFE),
            (SurroundLeft, SpeakerLabels::Lss),
            (SurroundRight, SpeakerLabels::Rss),
            (RearLeft, SpeakerLabels::Lrs),
            (RearRight, SpeakerLabels::Rrs),
            (TopFrontLeft, SpeakerLabels::Lfh),
            (TopFrontRight, SpeakerLabels::Rfh),
            (TopSurroundLeft, SpeakerLabels::Lts),
            (TopSurroundRight, SpeakerLabels::Rts),
            (TopRearLeft, SpeakerLabels::Lrh),
            (TopRearRight, SpeakerLabels::Rrh),
            (WideLeft, SpeakerLabels::Lw),
            (WideRight, SpeakerLabels::Rw),
            (LowFrequencyEffects2, SpeakerLabels::LFE2),
        ];
        for (channel, speaker) in bed {
            assert_eq!(bed_channel_to_speaker(channel), Some(speaker));
        }
        assert_eq!(bed_channel_to_speaker(RearCenter), None);
        let every: Vec<BedChannel> = bed.iter().map(|&(channel, _)| channel).collect();
        let assignment = convert_bed_assignment(&[every, vec![RearCenter]]);
        assert_eq!(assignment[0].to_index_vec(), (0..17).collect::<Vec<_>>());
        assert!(assignment[1].to_index_vec().is_empty());
    }

    #[test]
    fn object_gain_converts_as_db() {
        assert_eq!(gain_to_i8(Some(0.0)), 0);
        assert_eq!(gain_to_i8(Some(-6.0)), -6);
        assert_eq!(gain_to_i8(Some(15.0)), 15);
        assert_eq!(gain_to_i8(Some(f32::NEG_INFINITY)), i8::MIN);
        assert_eq!(gain_to_i8(None), 0);
        // What no parser gives is muted, where the bridge plays it at 0 dB.
        assert_eq!(gain_to_i8(Some(f32::NAN)), i8::MIN);
        assert_eq!(gain_to_i8(Some(f32::INFINITY)), i8::MIN);
    }

    #[test]
    fn converts_object_with_position() {
        let block = OamdObjectBlock {
            inactive: false,
            basic_info_status: 1,
            basic_info_blocks: Some(3),
            render_info_status: 1,
            render_info_blocks: Some(15),
            anchor: ObjectAnchor::Room,
            gain_db: Some(0.0),
            gain_from_previous_object: false,
            priority: Some(31),
            valid_position: true,
            differential_position: false,
            position: Some(Vec3 { x: 0.25, y: 0.5, z: 0.0 }),
            distance: None,
            size: Some([0.0, 0.0, 0.0]),
            screen_factor: None,
            depth_factor: None,
            additional_data_bytes: 0,
        };
        let element = OamdObjectElement {
            sample_offset: 0,
            block_updates: vec![OamdBlockUpdate {
                offset: 0,
                ramp_duration: 1536,
            }],
            object_blocks: vec![vec![block]],
        };
        let mut payload = empty_eac3_payload();
        payload.object_count = 1;
        payload.dynamic_objects = 1;
        payload.element_count = 1;
        payload.elements = vec![OamdElement {
            element_index: 0,
            byte_length: 0,
            kind: OamdElementKind::Object(element),
        }];
        let out = convert_oamd(&payload, 8);
        assert_eq!(out.evo_sample_offset, 8);
        let oe = out.object_element.expect("element");
        assert_eq!(oe.md_update_info.num_obj_info_blocks, 1);
        assert_eq!(oe.md_update_info.block_update_info[0].ramp_duration, 1536);
        assert_eq!(oe.object_data.len(), 1);
        let info = &oe.object_data[0][0];
        assert!(!info.b_object_in_bed_or_isf);
        assert_eq!(info.object_render_info.pos3d, [0.25, 0.5, 0.0]);
        assert_eq!(info.object_basic_info.object_gain, 0);
    }

    /// The E-AC-3 parser adds the block's `32 x block_offset_factor` to the
    /// update's offset, so the text must count it once.
    #[test]
    fn a_block_offset_dates_the_event_once() {
        let mut payload = empty_eac3_payload();
        payload.object_count = 1;
        payload.dynamic_objects = 1;
        payload.bed_instances = 1;
        payload.bed_assignment = vec![Vec::new()];
        payload.element_count = 1;
        payload.elements = vec![OamdElement {
            element_index: 0,
            byte_length: 0,
            kind: OamdElementKind::Object(OamdObjectElement {
                sample_offset: 8,
                block_updates: vec![OamdBlockUpdate {
                    offset: 8 + 32 * 10,
                    ramp_duration: 1536,
                }],
                object_blocks: vec![vec![OamdObjectBlock::default()]],
            }),
        }];

        let converted = convert_oamd(&payload, 833);
        let mut conf =
            damf::Configuration::with_oamd_payload(&converted, 48_000, 1536).expect("payload");
        let written = conf.serialize_events(true);
        assert_eq!(written.matches("samplePos:").count(), 1, "{written}");
        assert!(written.contains("samplePos: 2697"), "{written}");
    }

    #[test]
    fn round_trip_into_damf_writer() {
        // Mimics a real EAC3 JOC payload: LFE-only bed + one dynamic object.
        let lfe_bed_block = OamdObjectBlock {
            inactive: false,
            basic_info_status: 1,
            basic_info_blocks: Some(3),
            render_info_status: 0,
            render_info_blocks: None,
            anchor: ObjectAnchor::Speaker,
            gain_db: Some(0.0),
            gain_from_previous_object: false,
            priority: Some(31),
            valid_position: false,
            differential_position: false,
            position: None,
            distance: None,
            size: None,
            screen_factor: None,
            depth_factor: None,
            additional_data_bytes: 0,
        };
        let object_block = OamdObjectBlock {
            inactive: false,
            basic_info_status: 1,
            basic_info_blocks: Some(3),
            render_info_status: 1,
            render_info_blocks: Some(15),
            anchor: ObjectAnchor::Room,
            gain_db: Some(0.0),
            gain_from_previous_object: false,
            priority: Some(31),
            valid_position: true,
            differential_position: false,
            position: Some(Vec3 { x: 0.0, y: 0.0, z: 0.0 }),
            distance: None,
            size: Some([0.0, 0.0, 0.0]),
            screen_factor: None,
            depth_factor: None,
            additional_data_bytes: 0,
        };
        let element = OamdObjectElement {
            sample_offset: 0,
            block_updates: vec![OamdBlockUpdate {
                offset: 0,
                ramp_duration: 1536,
            }],
            object_blocks: vec![vec![lfe_bed_block], vec![object_block]],
        };
        let mut payload = empty_eac3_payload();
        payload.object_count = 2;
        payload.beds = 1;
        payload.bed_or_isf_objects = 1;
        payload.bed_instances = 1;
        payload.dynamic_objects = 1;
        payload.element_count = 1;
        payload.bed_assignment = vec![vec![BedChannel::LowFrequencyEffects]];
        payload.elements = vec![OamdElement {
            element_index: 0,
            byte_length: 0,
            kind: OamdElementKind::Object(element),
        }];

        let converted = convert_oamd(&payload, 0);
        let data = Data::with_oamd_payload(&converted, Path::new("sample"), SourceCodec::Eac3Joc, crate::CREATION_TOOL);
        let yaml = serde_yaml_ng::to_string(&data).unwrap();
        assert!(yaml.contains("sourceCodec: EAC3-JOC"));
        assert!(yaml.contains("- ID: 10"));
    }
}
