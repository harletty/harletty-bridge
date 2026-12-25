// SPDX-License-Identifier: GPL-3.0-or-later
//! The object audio metadata speaker of each [`Speaker`]: how the CLI
//! names, in the bed of a master set, the speakers the decoders name.

use decode_session::speaker::Speaker;
use truehd::structs::channel::ChannelLabel;
use truehd::structs::oamd::SpeakerLabels;

/// The speaker a bed channel is declared as, `None` for one the metadata has
/// no name for: such a channel cannot be in the bed, and what becomes of it
/// is the caller's to say.
pub const fn oamd_speaker(speaker: Speaker) -> Option<SpeakerLabels> {
    Some(match speaker {
        Speaker::L => SpeakerLabels::L,
        Speaker::R => SpeakerLabels::R,
        Speaker::C => SpeakerLabels::C,
        Speaker::LFE => SpeakerLabels::LFE,
        Speaker::LFE2 => SpeakerLabels::LFE2,
        Speaker::Ls => SpeakerLabels::Lss,
        Speaker::Rs => SpeakerLabels::Rss,
        Speaker::Lb => SpeakerLabels::Lrs,
        Speaker::Rb => SpeakerLabels::Rrs,
        Speaker::Lw => SpeakerLabels::Lw,
        Speaker::Rw => SpeakerLabels::Rw,
        Speaker::Tfl => SpeakerLabels::Lfh,
        Speaker::Tfr => SpeakerLabels::Rfh,
        Speaker::Tsl => SpeakerLabels::Lts,
        Speaker::Tsr => SpeakerLabels::Rts,
        Speaker::Tbl => SpeakerLabels::Lrh,
        Speaker::Tbr => SpeakerLabels::Rrh,
        // The metadata has one tier over the listener: a height speaker is
        // declared as the ceiling corner nearest to it.
        Speaker::Lh => SpeakerLabels::Lfh,
        Speaker::Rh => SpeakerLabels::Rfh,
        Speaker::Lhs => SpeakerLabels::Lrh,
        Speaker::Rhs => SpeakerLabels::Rrh,
        Speaker::Cb
        | Speaker::Lsc
        | Speaker::Rsc
        | Speaker::Lsd
        | Speaker::Rsd
        | Speaker::Tfc
        | Speaker::Tc
        | Speaker::Ch => return None,
    })
}

/// The label a file names a speaker with, `None` for one it has none for: the
/// height tier, which the labels only have at the ceiling, and which a file is
/// better left without than given another place.
pub const fn channel_label(speaker: Speaker) -> Option<ChannelLabel> {
    Some(match speaker {
        Speaker::L => ChannelLabel::L,
        Speaker::R => ChannelLabel::R,
        Speaker::C => ChannelLabel::C,
        Speaker::LFE => ChannelLabel::LFE,
        Speaker::LFE2 => ChannelLabel::LFE2,
        Speaker::Ls => ChannelLabel::Ls,
        Speaker::Rs => ChannelLabel::Rs,
        Speaker::Lb => ChannelLabel::Lb,
        Speaker::Rb => ChannelLabel::Rb,
        Speaker::Cb => ChannelLabel::Cb,
        Speaker::Lw => ChannelLabel::Lw,
        Speaker::Rw => ChannelLabel::Rw,
        Speaker::Lsc => ChannelLabel::Lsc,
        Speaker::Rsc => ChannelLabel::Rsc,
        Speaker::Lsd => ChannelLabel::Lsd,
        Speaker::Rsd => ChannelLabel::Rsd,
        Speaker::Tfl => ChannelLabel::Tfl,
        Speaker::Tfr => ChannelLabel::Tfr,
        Speaker::Tsl => ChannelLabel::Tsl,
        Speaker::Tsr => ChannelLabel::Tsr,
        Speaker::Tbl => ChannelLabel::Tbl,
        Speaker::Tbr => ChannelLabel::Tbr,
        Speaker::Tfc => ChannelLabel::Tfc,
        Speaker::Tc => ChannelLabel::Tc,
        Speaker::Lh | Speaker::Rh | Speaker::Ch | Speaker::Lhs | Speaker::Rhs => return None,
    })
}

/// The label of a bed channel declared as this metadata speaker: the audio file
/// of a master set names a channel as its metadata does, a height speaker
/// declared as a ceiling corner included.
pub const fn bed_channel_label(speaker: SpeakerLabels) -> ChannelLabel {
    match speaker {
        SpeakerLabels::L => ChannelLabel::L,
        SpeakerLabels::R => ChannelLabel::R,
        SpeakerLabels::C => ChannelLabel::C,
        SpeakerLabels::LFE => ChannelLabel::LFE,
        SpeakerLabels::Lss => ChannelLabel::Ls,
        SpeakerLabels::Rss => ChannelLabel::Rs,
        SpeakerLabels::Lrs => ChannelLabel::Lb,
        SpeakerLabels::Rrs => ChannelLabel::Rb,
        SpeakerLabels::Lfh => ChannelLabel::Tfl,
        SpeakerLabels::Rfh => ChannelLabel::Tfr,
        SpeakerLabels::Lts => ChannelLabel::Tsl,
        SpeakerLabels::Rts => ChannelLabel::Tsr,
        SpeakerLabels::Lrh => ChannelLabel::Tbl,
        SpeakerLabels::Rrh => ChannelLabel::Tbr,
        SpeakerLabels::Lw => ChannelLabel::Lw,
        SpeakerLabels::Rw => ChannelLabel::Rw,
        SpeakerLabels::LFE2 => ChannelLabel::LFE2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A speaker has one label whichever way it is reached, but for the height
    /// tier, which is a corner of the ceiling only to the metadata.
    #[test]
    fn both_routes_to_a_label_agree() {
        for &speaker in Speaker::ALL {
            if let (Some(label), Some(metadata)) = (channel_label(speaker), oamd_speaker(speaker)) {
                assert_eq!(label, bed_channel_label(metadata), "{speaker:?}");
            }
        }
        for (i, &speaker) in Speaker::ALL.iter().enumerate() {
            let label = channel_label(speaker);
            let before = &Speaker::ALL[..i];
            assert!(label.is_none() || before.iter().all(|&s| channel_label(s) != label));
        }
    }

    /// Every metadata speaker is that of one speaker, but the four ceiling
    /// corners, which a height pair is declared as too.
    #[test]
    fn a_metadata_speaker_stands_for_one_speaker_or_a_corner() {
        for &label in &SpeakerLabels::ALL {
            let speakers: Vec<Speaker> = Speaker::ALL
                .iter()
                .copied()
                .filter(|&speaker| oamd_speaker(speaker) == Some(label))
                .collect();
            match label {
                SpeakerLabels::Lfh => assert_eq!(speakers, [Speaker::Tfl, Speaker::Lh]),
                SpeakerLabels::Rfh => assert_eq!(speakers, [Speaker::Tfr, Speaker::Rh]),
                SpeakerLabels::Lrh => assert_eq!(speakers, [Speaker::Tbl, Speaker::Lhs]),
                SpeakerLabels::Rrh => assert_eq!(speakers, [Speaker::Tbr, Speaker::Rhs]),
                label => assert_eq!(speakers.len(), 1, "{label:?}"),
            }
        }
    }
}
