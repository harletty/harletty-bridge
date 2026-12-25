// SPDX-License-Identifier: Apache-2.0
//! Project a decoded DTS frame's layout onto the OAMD payload the DAMF writer
//! consumes.
//!
//! The sibling of `eac3_to_oamd`: decoder crates expose their native metadata
//! and each consumer owns its own mapping. `dca::spatial` says which extension
//! waveform sits where; this decides how that becomes a DAMF bed and objects.
//!
//! The D1 and D3 presentations carry objects whose positions come from each
//! frame's private metadata ([`dca::XMetadata`]); every other feed is a fixed
//! channel that joins the bed. Which feeds are which is the presentation's
//! call ([`dca::XPresentation`]), so both hosts agree.

use crate::speaker::oamd_speaker;
use dca::{BedChannel, SourceRole, SpatialChannel, XMetadata, XPresentation};
use decode_session::speaker::{Speaker, auro_speaker, dca_speaker};
use truehd::structs::oamd::{
    BedAssignment, BlockUpdateInfo, MDUpdateInfo, ObjectAudioMetadataPayload, ObjectBasicInfo,
    ObjectData, ObjectElement, ObjectInfoBlock, ObjectRenderInfo, ProgramAssignment, SpeakerLabels,
};

/// Where one output bed channel's audio comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BedSource {
    /// `HdFrame::samples[i]`, or the i-th core fullband channel.
    Speaker(usize),
    /// `HdFrame::x_samples[i]` — a spatial-extension feed.
    Feed(usize),
}

/// One decoded DTS frame's channel layout, independent of whether the core or
/// the lossless HD decoder produced it.
///
/// `bed` is sorted ascending by [`SpeakerLabels`], because that is the order
/// DAMF declares a bed in: `BedAssignment` is a bitmask, so the writer emits
/// its channels in enum order regardless of the order the decoder produced
/// them. `bed_sources` is parallel to it and tells the caller which decoded
/// channel to interleave at each position — without it the `.atmos` would
/// describe channel 0 as L while the audio carried C, which is exactly what an
/// early version of this did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DtsLayout {
    /// Bed speakers, ascending by `SpeakerLabels`. A channel OAMD has no
    /// speaker for never appears here: it is the `rear_centre`, one of the
    /// `objects`, or `dropped`.
    pub bed: Vec<SpeakerLabels>,
    /// Source of each entry in `bed`, same length and order.
    pub bed_sources: Vec<BedSource>,
    /// This frame's object positions in DAMF space: `[x, y, z]`, each
    /// `-1.0..=1.0`, x left-to-right, y back-to-front, z floor-to-ceiling.
    /// An object whose position is unavailable sits at the origin.
    pub objects: Vec<[f64; 3]>,
    /// Extension feed index backing each entry in `objects`.
    pub object_sources: Vec<usize>,
    /// The decoded channel of the rear centre, as a [`BedSource::Speaker`]
    /// index. OAMD has no such speaker. A plain file has the channel all the
    /// same; a master set has it as a static object at
    /// [`REAR_CENTRE_POSITION`], after those of `objects`. It is kept apart
    /// from them because it is known by name, where an object is only a rank.
    pub rear_centre: Option<usize>,
    /// How many decoded channels are nowhere above, having no speaker the
    /// output could name: their audio is lost.
    pub dropped: usize,
}

/// Where the rear centre sits as a static object, in DAMF space: behind the
/// listener, on the back wall, at ear level.
pub const REAR_CENTRE_POSITION: [f64; 3] = [0.0, -1.0, 0.0];

/// The bed of a layout being built: what becomes of each decoded channel that
/// is not an object.
#[derive(Default)]
struct BedChannels {
    pairs: Vec<(SpeakerLabels, BedSource)>,
    rear_centre: Option<usize>,
    dropped: usize,
}

impl BedChannels {
    /// Place the decoded channel `index`, the one of `speaker`.
    fn push(&mut self, speaker: Option<Speaker>, index: usize) {
        if speaker == Some(Speaker::Cb) && self.rear_centre.is_none() {
            self.rear_centre = Some(index);
        } else {
            self.push_named(speaker.and_then(oamd_speaker), BedSource::Speaker(index));
        }
    }

    /// Place a channel by its OAMD speaker, if it has one.
    fn push_named(&mut self, speaker: Option<SpeakerLabels>, source: BedSource) {
        match speaker {
            Some(speaker) => self.pairs.push((speaker, source)),
            None => self.dropped += 1,
        }
    }
}

impl DtsLayout {
    /// Sort a `(speaker, source)` set into DAMF bed order and split it.
    fn from_pairs(
        mut pairs: Vec<(SpeakerLabels, BedSource)>,
    ) -> (Vec<SpeakerLabels>, Vec<BedSource>) {
        pairs.sort_by_key(|(speaker, _)| *speaker as u8);
        pairs.into_iter().unzip()
    }

    fn new(channels: BedChannels, objects: Vec<[f64; 3]>, object_sources: Vec<usize>) -> Self {
        let (bed, bed_sources) = Self::from_pairs(channels.pairs);
        Self {
            bed,
            bed_sources,
            objects,
            object_sources,
            rear_centre: channels.rear_centre,
            dropped: channels.dropped,
        }
    }

    /// Channels of a file holding this layout.
    pub fn channel_count(&self) -> usize {
        self.bed.len() + self.objects.len() + usize::from(self.rear_centre.is_some())
    }
}

/// The metadata speaker of a fixed channel of a DTS:X extension.
///
/// `TopFrontCenter` has none and is dropped, with a warning. No presentation puts a feed there
/// any more - D0's centre-height feed is now the object it declares itself to
/// be, and reaches the export with a position - so no feed is lost by it.
pub fn spatial_channel_to_speaker(channel: SpatialChannel) -> Option<SpeakerLabels> {
    oamd_speaker(decode_session::dca_spatial_speaker!(channel))
}

/// Whether an OAMD speaker belongs to the Atmos bed (up to 7.1.2). Anything
/// else a DTS:X or Auro-3D layout puts in the bed — the four corner heights,
/// the wides — has no place in a bed an Atmos encoder accepts.
pub(crate) fn is_atmos_bed_speaker(speaker: SpeakerLabels) -> bool {
    matches!(
        speaker,
        SpeakerLabels::L
            | SpeakerLabels::R
            | SpeakerLabels::C
            | SpeakerLabels::LFE
            | SpeakerLabels::Lss
            | SpeakerLabels::Rss
            | SpeakerLabels::Lrs
            | SpeakerLabels::Rrs
            | SpeakerLabels::Lts
            | SpeakerLabels::Rts
    )
}

/// Where a bed speaker sits as a static object, in DAMF space (x right,
/// y front, z up, each -1..=1): the heights at the ceiling corners, the
/// wides on the side walls ahead of the listener.
pub(crate) fn static_speaker_position(speaker: SpeakerLabels) -> [f64; 3] {
    match speaker {
        SpeakerLabels::Lfh => [-1.0, 1.0, 1.0],
        SpeakerLabels::Rfh => [1.0, 1.0, 1.0],
        SpeakerLabels::Lrh => [-1.0, -1.0, 1.0],
        SpeakerLabels::Rrh => [1.0, -1.0, 1.0],
        SpeakerLabels::Lw => [-1.0, 0.5, 0.0],
        SpeakerLabels::Rw => [1.0, 0.5, 0.0],
        SpeakerLabels::Lts => [-1.0, 0.0, 1.0],
        SpeakerLabels::Rts => [1.0, 0.0, 1.0],
        SpeakerLabels::L => [-1.0, 1.0, 0.0],
        SpeakerLabels::R => [1.0, 1.0, 0.0],
        SpeakerLabels::C | SpeakerLabels::LFE | SpeakerLabels::LFE2 => [0.0, 1.0, 0.0],
        SpeakerLabels::Lss => [-1.0, 0.0, 0.0],
        SpeakerLabels::Rss => [1.0, 0.0, 0.0],
        SpeakerLabels::Lrs => [-1.0, -1.0, 0.0],
        SpeakerLabels::Rrs => [1.0, -1.0, 0.0],
    }
}

impl DtsLayout {
    /// Move every bed speaker an Atmos bed cannot hold out of `pairs` and
    /// into the objects, as a static object at the speaker's position. The
    /// object's source is the pair's source index, whichever kind it was.
    fn conform_bed(
        pairs: &mut Vec<(SpeakerLabels, BedSource)>,
        objects: &mut Vec<[f64; 3]>,
        object_sources: &mut Vec<usize>,
    ) {
        let mut kept = Vec::with_capacity(pairs.len());
        for (speaker, source) in pairs.drain(..) {
            if is_atmos_bed_speaker(speaker) {
                kept.push((speaker, source));
            } else {
                objects.push(static_speaker_position(speaker));
                object_sources.push(match source {
                    BedSource::Speaker(index) | BedSource::Feed(index) => index,
                });
            }
        }
        *pairs = kept;
    }

    /// Layout of a plain DTS core frame: a bed, no objects.
    ///
    /// The decoder hands back fullband channels then LFE; this reorders them
    /// into DAMF bed order and records where each came from.
    pub fn from_core(channel_order: &[BedChannel], has_lfe: bool) -> Self {
        let mut channels = BedChannels::default();
        for (index, channel) in channel_order.iter().enumerate() {
            channels.push(Some(decode_session::dca_bed_speaker!(*channel)), index);
        }
        if has_lfe {
            // LFE trails the fullband channels in the decoder's output.
            channels.push(Some(Speaker::LFE), channel_order.len());
        }
        Self::new(channels, Vec::new(), Vec::new())
    }

    /// Layout of a DTS-HD frame: the lossless bed, extended by whatever spatial
    /// presentation the frame carries, with object positions from `metadata`.
    ///
    /// `active_speakers` are the DCA speaker indices present in the frame, in
    /// ascending order — the same order the realtime pipeline emits channels
    /// in, so the ADM channel order matches the audio it describes.
    ///
    /// `conform`: keep only what an Atmos bed can hold (up to 7.1.2) in the
    /// bed; the corner heights and wides become static objects at their
    /// speaker positions, so the master set can feed an Atmos encoder.
    pub fn from_hd(
        active_speakers: &[usize],
        presentation: Option<XPresentation>,
        metadata: Option<&XMetadata>,
        conform: bool,
    ) -> Self {
        let mut channels = BedChannels::default();
        for (position, speaker) in active_speakers.iter().enumerate() {
            channels.push(dca_speaker(*speaker), position);
        }
        let mut objects = Vec::new();
        let mut object_sources = Vec::new();

        if let Some(p) = presentation {
            // Fixed feeds extend the bed; object feeds become objects.
            for (feed, channel) in p.fixed_feeds().zip(p.fixed_channels()) {
                channels.push_named(spatial_channel_to_speaker(*channel), BedSource::Feed(feed));
            }
            for feed in p.object_feeds() {
                let position = metadata
                    .and_then(|metadata| metadata.source(feed))
                    .and_then(|source| match source.role {
                        SourceRole::Object { position, .. } => Some(position.to_adm_cartesian()),
                        SourceRole::Height(_) => None,
                    })
                    .unwrap_or([0.0; 3]);
                objects.push(position);
                object_sources.push(feed);
            }
        }
        if conform {
            Self::conform_bed(&mut channels.pairs, &mut objects, &mut object_sources);
        }
        Self::new(channels, objects, object_sources)
    }
}

/// Where an Auro stream with no OAMD speaker sits, in DAMF space: the
/// centre height on the front wall at the ceiling, the top overhead.
pub fn auro_stream_object_position(stream: auro::StreamId) -> Option<[f64; 3]> {
    Some(match stream.0 {
        11 => [0.0, 1.0, 1.0],
        12 => [0.0, 0.0, 1.0],
        _ => return None,
    })
}

impl DtsLayout {
    /// Layout of an unfolded Auro-3D stream: `streams` in the order the
    /// unfolder interleaves them. Streams with a speaker name join the bed;
    /// the centre height and the top become objects at fixed positions, and
    /// the rear centre is kept apart; anything else is dropped.
    ///
    /// `conform` as in [`DtsLayout::from_hd`]: the corner heights leave the
    /// bed for static objects too.
    pub fn from_auro(streams: &[auro::StreamId], conform: bool) -> Self {
        let mut channels = BedChannels::default();
        let mut objects = Vec::new();
        let mut object_sources = Vec::new();
        for (index, stream) in streams.iter().enumerate() {
            if let Some(position) = auro_stream_object_position(*stream) {
                objects.push(position);
                object_sources.push(index);
            } else {
                channels.push(auro_speaker(stream.0), index);
            }
        }
        if conform {
            Self::conform_bed(&mut channels.pairs, &mut objects, &mut object_sources);
        }
        Self::new(channels, objects, object_sources)
    }
}

/// Convert a DAMF-space coordinate (`-1.0..=1.0`) to the OAMD `pos3d` encoding.
///
/// OAMD stores x and y in `0.0..=1.0` and z in `-1.0..=1.0`, and its y axis runs
/// the other way: `ObjectAudioMetadataPayload::get_damf_pos` reads it back as
/// `(0.5 - y) * 2`. Getting this backwards silently mirrors every object
/// front-to-back, so it is asserted by a round-trip test below. The value read
/// back is the one given to within the rounding of the halving.
///
/// Shared with `iamf_to_oamd`.
pub(crate) fn damf_pos_to_oamd(pos: [f64; 3]) -> [f64; 3] {
    [
        pos[0].clamp(-1.0, 1.0) / 2.0 + 0.5,
        0.5 - pos[1].clamp(-1.0, 1.0) / 2.0,
        pos[2].clamp(-1.0, 1.0),
    ]
}

fn static_object_block(position: [f64; 3]) -> ObjectInfoBlock {
    ObjectInfoBlock {
        b_object_not_active: false,
        b_object_in_bed_or_isf: false,
        object_basic_info: ObjectBasicInfo {
            object_gain: 0,
            object_priority: 0.0,
        },
        object_render_info: ObjectRenderInfo {
            pos3d: damf_pos_to_oamd(position),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Build the OAMD payload describing `layout` as a master set: its bed, its
/// objects, then the rear centre as one more.
pub fn convert_dts(layout: &DtsLayout) -> ObjectAudioMetadataPayload {
    let mut assignment = BedAssignment::default();
    for speaker in &layout.bed {
        assignment.0[*speaker as usize] = true;
    }

    let positions: Vec<[f64; 3]> = layout
        .objects
        .iter()
        .copied()
        .chain(layout.rear_centre.map(|_| REAR_CENTRE_POSITION))
        .collect();

    let program_assignment = ProgramAssignment {
        b_bed_chan_distribute: false,
        bed_assignment: vec![assignment],
        num_bed_objects: layout.bed.len(),
        num_isf_objects: 0,
        num_dynamic_objects: positions.len(),
    };

    // One block per object, at a fixed position for the whole frame. Per-frame
    // coordinates from the extension blob would become several blocks here.
    let object_element = (!positions.is_empty()).then(|| ObjectElement {
        md_update_info: MDUpdateInfo {
            sample_offset: 0,
            num_obj_info_blocks: 1,
            block_update_info: vec![BlockUpdateInfo {
                block_offset_factor_bits: 0,
                ramp_duration_code: 0,
                ramp_duration: 0,
            }],
        },
        b_reserved_data_not_present: true,
        reserved_data: 0,
        object_data: positions
            .iter()
            .map(|position| -> ObjectData { vec![static_object_block(*position)] })
            .collect(),
    });

    ObjectAudioMetadataPayload {
        evo_sample_offset: 0,
        oamd_version: 0,
        object_count: positions.len(),
        program_assignment,
        b_alternate_object_data_present: false,
        object_element,
        trim_element: None,
        extended_object_element: None,
        // The elements a synthesized payload states nothing about: headphone
        // rendering intent and per-object dialogue indication.
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole point of `damf_pos_to_oamd`: what the DAMF writer reads back
    /// must be what `dca::spatial` declared, y axis included.
    #[test]
    fn object_positions_survive_the_round_trip_to_damf() {
        let layout = DtsLayout {
            bed: vec![SpeakerLabels::L, SpeakerLabels::R],
            bed_sources: vec![BedSource::Speaker(0), BedSource::Speaker(1)],
            objects: vec![[-0.5, 0.75, 0.25], [0.5, -0.75, 0.0], [0.0, 0.0, 1.0]],
            object_sources: (0..3).collect(),
            ..DtsLayout::default()
        };
        let oamd = convert_dts(&layout);
        let read_back = oamd.get_damf_pos();

        assert_eq!(read_back.len(), layout.objects.len());
        for (index, expected) in layout.objects.iter().enumerate() {
            let actual = read_back[index][0];
            for axis in 0..3 {
                assert!(
                    (actual[axis] - expected[axis]).abs() < 1e-9,
                    "object {index} axis {axis}: got {} want {}",
                    actual[axis],
                    expected[axis]
                );
            }
        }
    }

    /// Guards the y inversion specifically — a mirrored mapping would still
    /// round-trip if it were applied symmetrically, so pin the encoding too.
    /// The metadata events must carry the IDs the header declares for the
    /// objects (10, 11, …), or a DAMF reader cannot pair them with their
    /// tracks. A synthesised payload lists no bed objects, which once made
    /// the IDs wrap below zero.
    #[test]
    fn event_ids_match_the_declared_objects() {
        use damf::{Configuration, CreationTool, Data, SourceCodec};

        let layout = DtsLayout {
            bed: vec![SpeakerLabels::L, SpeakerLabels::R, SpeakerLabels::C],
            bed_sources: vec![
                BedSource::Speaker(1),
                BedSource::Speaker(2),
                BedSource::Speaker(0),
            ],
            objects: vec![[-0.5, 0.75, 0.25], [0.5, -0.75, 0.0], [0.0, 0.0, 1.0]],
            object_sources: vec![0, 1, 2],
            ..DtsLayout::default()
        };
        let oamd = convert_dts(&layout);
        let tool = CreationTool {
            name: "test",
            version: "0",
        };
        let header = Data::with_oamd_payload(
            &oamd,
            std::path::Path::new("test"),
            SourceCodec::DtsX714Plus4,
            tool,
        );
        // Read the IDs back from the serialised YAML, the form a reader sees.
        let ids_in = |yaml: &str| -> Vec<u32> {
            yaml.lines()
                .filter_map(|line| line.trim().strip_prefix("- ID: "))
                .filter_map(|id| id.trim().parse().ok())
                .collect()
        };
        let declared: Vec<u32> = ids_in(&header.serialize_damf())
            .into_iter()
            .filter(|id| *id >= 10)
            .collect();
        assert_eq!(declared, vec![10, 11, 12]);

        let mut events = Configuration::with_oamd_payload(&oamd, 48_000, 0).expect("payload");
        let ids = ids_in(&events.serialize_events(false));
        assert_eq!(ids, declared, "events name the declared objects");
    }

    /// With `conform`, a 7.1.4 DTS:X layout keeps a 7.1 bed and carries the
    /// four heights as static objects at the ceiling corners, so an Atmos
    /// encoder can take the master set.
    #[test]
    fn conform_moves_the_heights_out_of_the_bed_into_static_objects() {
        let free = DtsLayout::from_hd(
            &[0, 1, 2, 3, 4, 5, 7, 8],
            Some(XPresentation::Height),
            None,
            false,
        );
        assert_eq!(free.bed.len(), 12);
        assert!(free.objects.is_empty());

        let layout = DtsLayout::from_hd(
            &[0, 1, 2, 3, 4, 5, 7, 8],
            Some(XPresentation::Height),
            None,
            true,
        );
        assert_eq!(layout.bed.len(), 8, "7.1 stays");
        assert!(!layout.bed.contains(&SpeakerLabels::Lfh));
        assert_eq!(layout.objects.len(), 4);
        assert_eq!(
            layout.object_sources,
            vec![0, 1, 2, 3],
            "the height feeds, in feed order"
        );
        assert_eq!(
            layout.objects[0],
            [-1.0, 1.0, 1.0],
            "TFL at the front-left corner"
        );
        assert_eq!(
            layout.objects[3],
            [1.0, -1.0, 1.0],
            "TBR at the back-right corner"
        );

        // Objects declared by the stream come first, then the heights.
        let d4 = DtsLayout::from_hd(
            &[0, 1, 2, 3, 4, 5, 7, 8],
            Some(XPresentation::ObjectsD4),
            None,
            true,
        );
        assert_eq!(d4.bed.len(), 8);
        assert_eq!(d4.object_sources, vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(d4.objects[5], [-1.0, 1.0, 1.0]);
    }

    #[test]
    fn conform_keeps_an_unfolded_auro_bed_to_seven_one() {
        let streams: Vec<auro::StreamId> = (0..=14).map(auro::StreamId).collect();
        let layout = DtsLayout::from_auro(&streams, true);
        assert_eq!(layout.bed.len(), 8);
        assert!(layout.bed.iter().all(|s| !matches!(
            s,
            SpeakerLabels::Lfh | SpeakerLabels::Rfh | SpeakerLabels::Lrh | SpeakerLabels::Rrh
        )));
        // Centre height, top, then the four corner heights.
        assert_eq!(layout.object_sources, vec![11, 12, 9, 10, 13, 14]);
        assert_eq!(layout.objects[2], [-1.0, 1.0, 1.0]);
    }

    #[test]
    fn oamd_y_axis_is_inverted_relative_to_damf() {
        let front = damf_pos_to_oamd([0.0, 1.0, 0.0]);
        let back = damf_pos_to_oamd([0.0, -1.0, 0.0]);
        assert_eq!(front[1], 0.0, "damf front must encode as oamd y = 0");
        assert_eq!(back[1], 1.0, "damf back must encode as oamd y = 1");
        // x is not inverted.
        assert_eq!(damf_pos_to_oamd([-1.0, 0.0, 0.0])[0], 0.0);
        assert_eq!(damf_pos_to_oamd([1.0, 0.0, 0.0])[0], 1.0);
        // z passes through untouched.
        assert_eq!(damf_pos_to_oamd([0.0, 0.0, -1.0])[2], -1.0);
        assert_eq!(damf_pos_to_oamd([0.0, 0.0, 1.0])[2], 1.0);
    }

    #[test]
    fn core_layout_is_a_bed_with_no_objects() {
        let layout = DtsLayout::from_core(
            &[
                BedChannel::FrontLeft,
                BedChannel::FrontRight,
                BedChannel::Center,
                BedChannel::SurroundLeft,
                BedChannel::SurroundRight,
            ],
            true,
        );
        assert_eq!(
            layout.bed,
            vec![
                SpeakerLabels::L,
                SpeakerLabels::R,
                SpeakerLabels::C,
                SpeakerLabels::LFE,
                SpeakerLabels::Lss,
                SpeakerLabels::Rss,
            ],
            "declared in DAMF order, so LFE sits third rather than last"
        );
        assert!(layout.objects.is_empty());

        let oamd = convert_dts(&layout);
        assert_eq!(oamd.program_assignment.num_bed_objects, 6);
        assert_eq!(oamd.program_assignment.num_dynamic_objects, 0);
        assert!(oamd.object_element.is_none());
    }

    /// What a layout of the one decoded channel makes of it.
    #[derive(Debug, PartialEq)]
    enum Placed {
        Bed(SpeakerLabels),
        RearCentre,
        Object([f64; 3]),
        Dropped,
    }

    fn placed(layout: DtsLayout) -> Placed {
        assert_eq!(layout.channel_count() + layout.dropped, 1, "{layout:?}");
        if let [speaker] = layout.bed[..] {
            assert_eq!(layout.bed_sources, [BedSource::Speaker(0)]);
            Placed::Bed(speaker)
        } else if let [position] = layout.objects[..] {
            assert_eq!(layout.object_sources, [0]);
            Placed::Object(position)
        } else if layout.rear_centre.is_some() {
            assert_eq!(layout.rear_centre, Some(0));
            Placed::RearCentre
        } else {
            Placed::Dropped
        }
    }

    /// Where every DTS and Auro-3D channel goes. None of a known place is
    /// lost, and one of no known place is counted.
    #[test]
    fn every_channel_is_placed_or_counted_as_dropped() {
        use Placed::{Bed, Dropped, Object, RearCentre};
        use SpeakerLabels::*;
        let hd: Vec<_> = (0..11)
            .map(|index| placed(DtsLayout::from_hd(&[index], None, None, false)))
            .collect();
        assert_eq!(
            hd,
            [
                Bed(C),
                Bed(L),
                Bed(R),
                Bed(Lss),
                Bed(Rss),
                Bed(LFE),
                RearCentre,
                Bed(Lrs),
                Bed(Rrs),
                Dropped,
                Dropped,
            ]
        );
        let auro: Vec<_> = (0..16)
            .map(|stream| placed(DtsLayout::from_auro(&[auro::StreamId(stream)], false)))
            .collect();
        assert_eq!(
            auro,
            [
                Bed(L),
                Bed(R),
                Bed(C),
                Bed(LFE),
                Bed(Lss),
                Bed(Rss),
                RearCentre,
                Bed(Lrs),
                Bed(Rrs),
                Bed(Lfh),
                Bed(Rfh),
                Object([0.0, 1.0, 1.0]),
                Object([0.0, 0.0, 1.0]),
                Bed(Lrh),
                Bed(Rrh),
                Dropped,
            ]
        );
        use dca::BedChannel as B;
        for (channel, expected) in [
            (B::FrontLeft, Bed(L)),
            (B::FrontRight, Bed(R)),
            (B::Center, Bed(C)),
            (B::LowFrequencyEffects, Bed(LFE)),
            (B::SurroundLeft, Bed(Lss)),
            (B::SurroundRight, Bed(Rss)),
            (B::RearCenter, RearCentre),
            (B::RearLeft, Bed(Lrs)),
            (B::RearRight, Bed(Rrs)),
            (B::WideLeft, Bed(Lw)),
            (B::WideRight, Bed(Rw)),
        ] {
            assert_eq!(placed(DtsLayout::from_core(&[channel], false)), expected);
        }
        use dca::SpatialChannel as X;
        for (channel, speaker) in [
            (X::TopFrontLeft, Some(Lfh)),
            (X::TopFrontRight, Some(Rfh)),
            (X::TopFrontCenter, None),
            (X::TopSideLeft, Some(Lts)),
            (X::TopSideRight, Some(Rts)),
            (X::TopBackLeft, Some(Lrh)),
            (X::TopBackRight, Some(Rrh)),
            (X::WideLeft, Some(Lw)),
            (X::WideRight, Some(Rw)),
        ] {
            assert_eq!(spatial_channel_to_speaker(channel), speaker);
        }
    }

    /// A channel without a place is counted whatever else the frame has: the
    /// feeds of a spatial presentation once made up for it in a comparison of
    /// totals.
    #[test]
    fn extension_feeds_do_not_hide_a_dropped_channel() {
        let layout = DtsLayout::from_hd(
            &[0, 1, 2, 3, 4, 5, 6, 11],
            Some(XPresentation::Height),
            None,
            false,
        );
        assert_eq!(layout.dropped, 1);
        assert_eq!(layout.channel_count(), 6 + 4 + 1);
    }

    /// The rear centre exists in DTS but not in OAMD. It is never mapped onto
    /// another speaker: the metadata has it as a static object behind the
    /// listener at ear level, after the others.
    #[test]
    fn rear_centre_is_the_last_object_of_a_master_set() {
        let layout = DtsLayout::from_core(&[BedChannel::FrontLeft, BedChannel::RearCenter], false);
        assert_eq!(layout.bed, vec![SpeakerLabels::L]);
        assert_eq!(layout.rear_centre, Some(1));
        assert_eq!(convert_dts(&layout).get_damf_pos(), [[[0.0, -1.0, 0.0]]]);

        for conform in [false, true] {
            let layout = DtsLayout::from_hd(
                &[0, 1, 2, 3, 4, 5, 6],
                Some(XPresentation::Height),
                None,
                conform,
            );
            assert_eq!(layout.rear_centre, Some(6), "conform {conform}");
            let oamd = convert_dts(&layout);
            let heights = if conform { 4 } else { 0 };
            assert_eq!(oamd.program_assignment.num_bed_objects, 10 - heights);
            assert_eq!(oamd.program_assignment.num_dynamic_objects, heights + 1);
            assert_eq!(oamd.object_count, heights + 1);
            assert_eq!(oamd.get_damf_pos()[heights], [[0.0, -1.0, 0.0]]);
        }
    }

    #[test]
    fn standard_height_extends_the_bed_to_7_1_4() {
        // A full 7.1 lossless bed: every DCA speaker except rear centre.
        let layout = DtsLayout::from_hd(
            &[0, 1, 2, 3, 4, 5, 7, 8],
            Some(XPresentation::Height),
            None,
            false,
        );
        assert_eq!(
            layout.bed,
            vec![
                SpeakerLabels::L,
                SpeakerLabels::R,
                SpeakerLabels::C,
                SpeakerLabels::LFE,
                SpeakerLabels::Lss,
                SpeakerLabels::Rss,
                SpeakerLabels::Lrs,
                SpeakerLabels::Rrs,
                SpeakerLabels::Lfh,
                SpeakerLabels::Rfh,
                SpeakerLabels::Lrh,
                SpeakerLabels::Rrh,
            ],
            "7.1 bed plus the four height feeds, in DAMF order"
        );
        assert!(
            layout.objects.is_empty(),
            "heights are channels, not objects"
        );
    }

    /// D0's first feed is the object its record declares, so the bed comes
    /// out as 7.1.4 and the feed is exported as an object with a position.
    /// It used to be presented as a fixed top-front-centre channel, which
    /// OAMD cannot name: the bed came out the same size and the feed was
    /// dropped outright, after its fold had already been taken out of the
    /// bed.
    #[test]
    fn d0_first_feed_is_an_object() {
        let layout = DtsLayout::from_hd(
            &[0, 1, 2, 3, 4, 5, 7, 8],
            Some(XPresentation::ObjectD0),
            None,
            false,
        );
        assert_eq!(
            XPresentation::ObjectD0.feed_count(),
            5,
            "D0 carries five feeds"
        );
        assert_eq!(
            layout.bed.len(),
            8 + 4,
            "the four heights join the bed; the object does not"
        );
        assert_eq!(layout.bed.len(), layout.bed_sources.len());
        assert_eq!(
            layout.object_sources,
            vec![0],
            "feed 0 is exported as an object, not dropped"
        );
    }

    #[test]
    fn three_component_d0_form_is_three_objects_and_four_heights() {
        let bed_only = DtsLayout::from_hd(&[0, 1, 2, 3, 4, 5, 7, 8], None, None, false);
        let layout = DtsLayout::from_hd(
            &[0, 1, 2, 3, 4, 5, 7, 8],
            Some(XPresentation::ObjectsD0),
            None,
            false,
        );
        assert_eq!(
            layout.bed.len(),
            bed_only.bed.len() + 4,
            "the four heights join the bed"
        );
        assert_eq!(
            layout.object_sources,
            vec![0, 1, 2],
            "the three components are the objects"
        );
        let feeds: Vec<_> = layout
            .bed_sources
            .iter()
            .filter_map(|s| match s {
                BedSource::Feed(feed) => Some(*feed),
                BedSource::Speaker(_) => None,
            })
            .collect();
        assert_eq!(
            feeds,
            vec![3, 4, 5, 6],
            "heights are feeds 3..7, in bed order"
        );
    }

    #[test]
    fn d1_is_two_objects_and_four_heights() {
        let bed_only = DtsLayout::from_hd(&[0, 1, 2, 3, 4, 5, 7, 8], None, None, false);
        let layout = DtsLayout::from_hd(
            &[0, 1, 2, 3, 4, 5, 7, 8],
            Some(XPresentation::ObjectsD1),
            None,
            false,
        );
        assert_eq!(
            layout.bed.len(),
            bed_only.bed.len() + 4,
            "the four heights join the bed"
        );
        assert!(
            layout.bed.contains(&SpeakerLabels::Lfh) && layout.bed.contains(&SpeakerLabels::Rrh)
        );
        assert!(
            !layout.bed.contains(&SpeakerLabels::Lw),
            "D1 has no wide channels"
        );
        assert_eq!(
            layout.object_sources,
            vec![0, 1],
            "the first two feeds are the objects"
        );
        assert_eq!(
            layout.objects,
            vec![[0.0; 3]; 2],
            "no metadata: objects sit at the origin"
        );
        let feeds: Vec<_> = layout
            .bed_sources
            .iter()
            .filter_map(|s| match s {
                BedSource::Feed(feed) => Some(*feed),
                BedSource::Speaker(_) => None,
            })
            .collect();
        assert_eq!(
            feeds,
            vec![2, 3, 4, 5],
            "heights are feeds 2..6, in bed order"
        );
    }

    #[test]
    fn d3_is_four_objects_and_four_heights_positioned_by_metadata() {
        use dca::{BedFold, SourceMetadata, SphericalPosition};

        let object = |azimuth: i16, elevation: i16| SourceMetadata {
            role: SourceRole::Object {
                position: SphericalPosition {
                    azimuth_half_degrees: azimuth,
                    elevation_half_degrees: elevation,
                    distance_64ths: 64,
                },
                centre_height_alternative: false,
            },
            fold: BedFold::Known([0.0; 8]),
        };
        let height = |channel: SpatialChannel| SourceMetadata {
            role: SourceRole::Height(channel),
            fold: BedFold::Known([0.0; 8]),
        };
        let metadata = XMetadata::from_sources(&[
            object(-291, 57),
            object(291, 54),
            object(-300, 0),
            object(300, 0),
            height(SpatialChannel::TopFrontLeft),
            height(SpatialChannel::TopFrontRight),
            height(SpatialChannel::TopBackLeft),
            height(SpatialChannel::TopBackRight),
        ])
        .unwrap();

        let bed_only = DtsLayout::from_hd(&[0, 1, 2, 3, 4, 5, 7, 8], None, None, false);
        let layout = DtsLayout::from_hd(
            &[0, 1, 2, 3, 4, 5, 7, 8],
            Some(XPresentation::ObjectsD3),
            Some(&metadata),
            false,
        );
        assert_eq!(layout.bed.len(), bed_only.bed.len() + 4);
        assert_eq!(layout.object_sources, vec![0, 1, 2, 3]);
        assert_eq!(layout.objects.len(), 4);
        // Object 0 is rear-left and raised; object 3 is rear-right at ear level.
        assert!(
            layout.objects[0][0] < 0.0 && layout.objects[0][1] < 0.0 && layout.objects[0][2] > 0.0
        );
        assert!(layout.objects[3][0] > 0.0 && layout.objects[3][1] < 0.0);
        assert!(layout.objects[3][2].abs() < 1e-9);

        let oamd = convert_dts(&layout);
        assert_eq!(oamd.program_assignment.num_dynamic_objects, 4);
        assert_eq!(oamd.object_count, 4);
        let element = oamd
            .object_element
            .as_ref()
            .expect("D3 must emit an object element");
        assert_eq!(element.object_data.len(), 4);
        assert!(
            element
                .object_data
                .iter()
                .all(|blocks| blocks.len() == 1 && !blocks[0].b_object_in_bed_or_isf),
            "each object gets one block and none of them are bed channels"
        );
        let read_back = oamd.get_damf_pos();
        for (index, expected) in layout.objects.iter().enumerate() {
            for axis in 0..3 {
                assert!((read_back[index][0][axis] - expected[axis]).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn an_unfolded_thirteen_one_is_a_twelve_channel_bed_plus_two_objects() {
        let streams: Vec<auro::StreamId> = auro::Layout(32703)
            .streams()
            .unwrap()
            .as_slice()
            .iter()
            .map(|&id| auro::StreamId(id))
            .collect();
        let layout = DtsLayout::from_auro(&streams, false);
        assert_eq!(layout.bed.len(), 12);
        assert_eq!(layout.objects.len(), 2);
        // HC (index 10 in the stream order) then T (index 13).
        assert_eq!(layout.object_sources, vec![10, 13]);
        assert_eq!(layout.objects[0], [0.0, 1.0, 1.0]);
        assert_eq!(layout.objects[1], [0.0, 0.0, 1.0]);
        // The bed is declared in DAMF order with matching sources.
        assert_eq!(layout.bed[0], SpeakerLabels::L);
        assert_eq!(layout.bed_sources[0], BedSource::Speaker(0));
        assert_eq!(layout.bed[3], SpeakerLabels::LFE);
        assert_eq!(layout.bed_sources[3], BedSource::Speaker(7));
    }

    #[test]
    fn a_frame_with_no_presentation_is_just_its_bed() {
        let layout = DtsLayout::from_hd(&[1, 2], None, None, false);
        assert_eq!(layout.bed, vec![SpeakerLabels::L, SpeakerLabels::R]);
        assert!(layout.objects.is_empty());
    }

    /// Regression guard. The decoders emit channels in their own order (DCA
    /// core is C L R Ls Rs with LFE last), but DAMF declares a bed in
    /// `SpeakerLabels` order. Interleaving in decoder order while declaring in
    /// DAMF order silently mislabels every channel — verified against an
    /// external reference decode, which showed a pure permutation.
    #[test]
    fn bed_is_declared_in_damf_order_with_matching_sources() {
        // DCA core hands back C L R Ls Rs, then LFE.
        let layout = DtsLayout::from_core(
            &[
                BedChannel::Center,
                BedChannel::FrontLeft,
                BedChannel::FrontRight,
                BedChannel::SurroundLeft,
                BedChannel::SurroundRight,
            ],
            true,
        );

        assert_eq!(
            layout.bed,
            vec![
                SpeakerLabels::L,
                SpeakerLabels::R,
                SpeakerLabels::C,
                SpeakerLabels::LFE,
                SpeakerLabels::Lss,
                SpeakerLabels::Rss,
            ],
            "declared bed must be ascending by SpeakerLabels"
        );
        assert_eq!(
            layout.bed_sources,
            vec![
                BedSource::Speaker(1), // L was decoded second
                BedSource::Speaker(2), // R third
                BedSource::Speaker(0), // C first
                BedSource::Speaker(5), // LFE trails the fullband channels
                BedSource::Speaker(3),
                BedSource::Speaker(4),
            ],
            "each declared position must point at the channel that carries it"
        );

        // The invariant that matters: bed and sources stay parallel.
        assert_eq!(layout.bed.len(), layout.bed_sources.len());
    }

    /// The same ordering rule applies once height feeds join the bed: they are
    /// sorted in among the speakers, not appended.
    #[test]
    fn height_feeds_sort_into_the_bed_rather_than_trailing_it() {
        let layout = DtsLayout::from_hd(
            &[0, 1, 2, 3, 4, 5, 7, 8],
            Some(XPresentation::Height),
            None,
            false,
        );
        assert_eq!(layout.bed.len(), layout.bed_sources.len());

        let mut sorted = layout.bed.clone();
        sorted.sort_by_key(|s| *s as u8);
        assert_eq!(layout.bed, sorted, "bed must already be in DAMF order");

        // Heights come from extension feeds, the 7.1 bed from speakers.
        let feeds: Vec<_> = layout
            .bed_sources
            .iter()
            .filter(|s| matches!(s, BedSource::Feed(_)))
            .collect();
        assert_eq!(feeds.len(), 4, "four height feeds land in the bed");
    }
}
