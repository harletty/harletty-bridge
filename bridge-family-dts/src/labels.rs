use abi_stable::std_types::RVec;
use bridge_api::{RChannelLabel, RChannelPose};
use bridge_common::labels::{speaker_label, speaker_label_or_unknown};
use decode_session::speaker::{auro_speaker, dca_speaker};

/// Where DTS puts its lower-layer speakers, as azimuth in degrees at ear
/// level, for the bridge's channel declaration: the "approximate angle in
/// horizontal plane" column of Table 6-22 (Loudspeaker Masks) of ETSI
/// TS 102 114 V1.6.1 — C 0°, L/R ±30°, Ls/Rs ±110° ("on side in rear"),
/// Lss/Rss ±90° ("on side"), Lsr/Rsr ±150°, Cs 180°, Lc/Rc ±15°, Lw/Rw
/// ±60°. The table gives the height speakers no angle, so they are not
/// declared and take the renderer's own nominal directions. Every label is
/// declared whatever the presentation carries: the renderer ignores the
/// ones absent from the frame.
///
/// The decoder plays both Ls/Rs and Lss/Rss through the renderer's `Ls`/`Rs`
/// pair, so the pair's angle follows what the carrier named
/// (`surrounds_on_side`, [`dca::HdFrame::surrounds_on_side`]): a 7.1 bed
/// normally codes its sides as Lss/Rss and gets ±90°, a 5.1 bed codes
/// Ls/Rs and gets ±110°.
pub(crate) fn dts_declared_poses(surrounds_on_side: bool) -> RVec<RChannelPose> {
    use RChannelLabel::*;
    let surround = if surrounds_on_side { 90.0 } else { 110.0 };
    [
        (C, 0.0),
        (L, -30.0),
        (R, 30.0),
        (Ls, -surround),
        (Rs, surround),
        (Lb, -150.0),
        (Rb, 150.0),
        (Cb, 180.0),
        (Lsc, -15.0),
        (Rsc, 15.0),
        (Lw, -60.0),
        (Rw, 60.0),
    ]
    .into_iter()
    .map(|(label, azimuth_deg)| RChannelPose {
        label,
        azimuth_deg,
        elevation_deg: 0.0,
    })
    .collect()
}

/// The label of a DTS core bed channel.
pub(crate) fn dca_bed_channel_to_r(ch: dca::BedChannel) -> RChannelLabel {
    speaker_label(decode_session::dca_bed_speaker!(ch))
}

/// The label of a DTS-HD bed channel, from its DCA speaker index. A channel
/// past the 7.1 set is handed on without a name, which leaves the renderer
/// nowhere to put it.
pub(crate) fn dca_speaker_to_r(index: usize) -> RChannelLabel {
    speaker_label_or_unknown(dca_speaker(index))
}

/// The label of a fixed channel of a DTS:X extension.
pub(crate) fn dca_spatial_channel_to_r(ch: dca::SpatialChannel) -> RChannelLabel {
    speaker_label(decode_session::dca_spatial_speaker!(ch))
}

/// The label of an Auro stream. Where each of them sits is declared alongside
/// ([`crate::auro_pipeline::auro_pose`]), so the renderer places the height
/// layer at Auro's own angles whatever its room ratio is.
pub(crate) fn auro_stream_to_r(stream: auro::StreamId) -> RChannelLabel {
    speaker_label_or_unknown(auro_speaker(stream.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The labels of the DTS and Auro-3D channels, those the CLI leaves out
    /// of a master set or makes objects of included.
    #[test]
    fn every_channel_has_its_label() {
        use RChannelLabel::*;
        let hd: Vec<_> = (0..10).map(dca_speaker_to_r).collect();
        assert_eq!(hd, [C, L, R, Ls, Rs, LFE, Cb, Lb, Rb, Unknown]);
        let auro: Vec<_> = (0..16)
            .map(|stream| auro_stream_to_r(auro::StreamId(stream)))
            .collect();
        assert_eq!(
            auro,
            [
                L, R, C, LFE, Ls, Rs, Cb, Lb, Rb, Lh, Rh, Ch, Tc, Lhs, Rhs, Unknown
            ]
        );

        use dca::BedChannel::*;
        let core = [
            (FrontLeft, L),
            (FrontRight, R),
            (Center, C),
            (LowFrequencyEffects, LFE),
            (SurroundLeft, Ls),
            (SurroundRight, Rs),
            (RearCenter, Cb),
            (RearLeft, Lb),
            (RearRight, Rb),
            (WideLeft, Lw),
            (WideRight, Rw),
        ];
        for (channel, label) in core {
            assert_eq!(dca_bed_channel_to_r(channel), label);
        }
        use dca::SpatialChannel as X;
        let fixed = [
            (X::TopFrontLeft, Tfl),
            (X::TopFrontRight, Tfr),
            (X::TopFrontCenter, Tfc),
            (X::TopSideLeft, Tsl),
            (X::TopSideRight, Tsr),
            (X::TopBackLeft, Tbl),
            (X::TopBackRight, Tbr),
            (X::WideLeft, Lw),
            (X::WideRight, Rw),
        ];
        for (channel, label) in fixed {
            assert_eq!(dca_spatial_channel_to_r(channel), label);
        }
    }

    #[test]
    fn dts_declares_its_lower_layer_at_the_etsi_angles_and_no_heights() {
        let poses = dts_declared_poses(false);
        let angle = |label: RChannelLabel| {
            poses
                .iter()
                .find(|p| p.label == label)
                .map(|p| (p.azimuth_deg, p.elevation_deg))
        };
        assert_eq!(angle(RChannelLabel::Ls), Some((-110.0, 0.0)));
        assert_eq!(angle(RChannelLabel::Rb), Some((150.0, 0.0)));
        assert_eq!(angle(RChannelLabel::Cb), Some((180.0, 0.0)));
        assert_eq!(angle(RChannelLabel::LFE), None, "a subwoofer has no angle");
        assert_eq!(
            angle(RChannelLabel::Tfl),
            None,
            "heights take the renderer's directions"
        );
        assert!(poses.iter().all(|p| p.elevation_deg == 0.0));
    }

    /// A carrier that names its surround pair Lss/Rss put it on the side:
    /// the pair is declared at ±90°, everything else stays where it was.
    #[test]
    fn a_side_surround_pair_is_declared_on_the_side() {
        let rear = dts_declared_poses(false);
        let side = dts_declared_poses(true);
        let angle = |poses: &RVec<RChannelPose>, label: RChannelLabel| {
            poses
                .iter()
                .find(|p| p.label == label)
                .map(|p| p.azimuth_deg)
        };
        assert_eq!(angle(&side, RChannelLabel::Ls), Some(-90.0));
        assert_eq!(angle(&side, RChannelLabel::Rs), Some(90.0));
        assert_eq!(angle(&side, RChannelLabel::Lb), Some(-150.0));
        for (r, s) in rear.iter().zip(side.iter()) {
            assert_eq!(r.label, s.label);
            if !matches!(r.label, RChannelLabel::Ls | RChannelLabel::Rs) {
                assert_eq!(
                    (r.azimuth_deg, r.elevation_deg),
                    (s.azimuth_deg, s.elevation_deg)
                );
            }
        }
    }
}
