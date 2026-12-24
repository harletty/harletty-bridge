// SPDX-License-Identifier: GPL-3.0-or-later
//! The object audio metadata speaker of each [`Speaker`]: how the CLI
//! names, in the bed of a master set, the speakers the decoders name.

use decode_session::speaker::Speaker;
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

#[cfg(test)]
mod tests {
    use super::*;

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
