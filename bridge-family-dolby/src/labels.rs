//! The speakers the Dolby decoders name, and their labels.

use bridge_api::RChannelLabel;
use bridge_common::labels::{Speaker, speaker_label, speaker_label_or_unknown};
use truehd::structs::channel::ChannelLabel;
use truehd::structs::oamd::SpeakerLabels;

/// The label of a TrueHD channel.
pub(crate) fn channel_label_to_r(label: &ChannelLabel) -> RChannelLabel {
    speaker_label(match label {
        ChannelLabel::L => Speaker::L,
        ChannelLabel::R => Speaker::R,
        ChannelLabel::C => Speaker::C,
        ChannelLabel::LFE => Speaker::LFE,
        ChannelLabel::Ls => Speaker::Ls,
        ChannelLabel::Rs => Speaker::Rs,
        ChannelLabel::Tfl => Speaker::Tfl,
        ChannelLabel::Tfr => Speaker::Tfr,
        ChannelLabel::Tsl => Speaker::Tsl,
        ChannelLabel::Tsr => Speaker::Tsr,
        ChannelLabel::Tbl => Speaker::Tbl,
        ChannelLabel::Tbr => Speaker::Tbr,
        ChannelLabel::Lsc => Speaker::Lsc,
        ChannelLabel::Rsc => Speaker::Rsc,
        ChannelLabel::Lb => Speaker::Lb,
        ChannelLabel::Rb => Speaker::Rb,
        ChannelLabel::Cb => Speaker::Cb,
        ChannelLabel::Tc => Speaker::Tc,
        ChannelLabel::Lsd => Speaker::Lsd,
        ChannelLabel::Rsd => Speaker::Rsd,
        ChannelLabel::Lw => Speaker::Lw,
        ChannelLabel::Rw => Speaker::Rw,
        ChannelLabel::Tfc => Speaker::Tfc,
        ChannelLabel::LFE2 => Speaker::LFE2,
    })
}

/// The label of an E-AC-3 / AC-3 bed channel.
pub(crate) fn bed_channel_to_r(ch: eac3::BedChannel) -> RChannelLabel {
    speaker_label(decode_session::eac3_bed_speaker!(ch))
}

/// The label of an object audio metadata bed channel, from its index in the
/// bed assignment, which is the code of its [`SpeakerLabels`].
pub(crate) fn oamd_speaker_to_label(speaker_index: usize) -> RChannelLabel {
    speaker_label_or_unknown(
        SpeakerLabels::ALL
            .get(speaker_index)
            .map(|label| match label {
                SpeakerLabels::L => Speaker::L,
                SpeakerLabels::R => Speaker::R,
                SpeakerLabels::C => Speaker::C,
                SpeakerLabels::LFE => Speaker::LFE,
                SpeakerLabels::Lss => Speaker::Ls,
                SpeakerLabels::Rss => Speaker::Rs,
                SpeakerLabels::Lrs => Speaker::Lb,
                SpeakerLabels::Rrs => Speaker::Rb,
                SpeakerLabels::Lfh => Speaker::Tfl,
                SpeakerLabels::Rfh => Speaker::Tfr,
                SpeakerLabels::Lts => Speaker::Tsl,
                SpeakerLabels::Rts => Speaker::Tsr,
                SpeakerLabels::Lrh => Speaker::Tbl,
                SpeakerLabels::Rrh => Speaker::Tbr,
                SpeakerLabels::Lw => Speaker::Lw,
                SpeakerLabels::Rw => Speaker::Rw,
                SpeakerLabels::LFE2 => Speaker::LFE2,
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A label is named as the decoder names the channel.
    #[test]
    fn a_truehd_channel_keeps_its_name() {
        use ChannelLabel::*;
        for label in [
            L, R, C, LFE, Ls, Rs, Tfl, Tfr, Tsl, Tsr, Tbl, Tbr, Lsc, Rsc, Lb, Rb, Cb, Tc, Lsd, Rsd,
            Lw, Rw, Tfc, LFE2,
        ] {
            assert_eq!(format!("{:?}", channel_label_to_r(&label)), label.as_str());
        }
    }

    /// The bed assignment of E-AC-3 lists its channels in the order of the
    /// metadata's speaker codes, so an index of either names one label. An
    /// index past the last is a channel kept without a name.
    #[test]
    fn a_metadata_index_has_the_label_of_the_same_bed_channel() {
        use RChannelLabel as Label;
        use eac3::BedChannel::*;
        let bed = [
            (FrontLeft, Label::L),
            (FrontRight, Label::R),
            (Center, Label::C),
            (LowFrequencyEffects, Label::LFE),
            (SurroundLeft, Label::Ls),
            (SurroundRight, Label::Rs),
            (RearLeft, Label::Lb),
            (RearRight, Label::Rb),
            (TopFrontLeft, Label::Tfl),
            (TopFrontRight, Label::Tfr),
            (TopSurroundLeft, Label::Tsl),
            (TopSurroundRight, Label::Tsr),
            (TopRearLeft, Label::Tbl),
            (TopRearRight, Label::Tbr),
            (WideLeft, Label::Lw),
            (WideRight, Label::Rw),
            (LowFrequencyEffects2, Label::LFE2),
        ];
        for (index, (channel, label)) in bed.into_iter().enumerate() {
            assert_eq!(bed_channel_to_r(channel), label);
            assert_eq!(oamd_speaker_to_label(index), label, "{index}");
        }
        assert_eq!(oamd_speaker_to_label(bed.len()), RChannelLabel::Unknown);
    }

    /// A core with one surround channel plays it behind the listener.
    #[test]
    fn the_rear_centre_has_a_label() {
        assert_eq!(
            bed_channel_to_r(eac3::BedChannel::RearCenter),
            RChannelLabel::Cb
        );
    }
}
