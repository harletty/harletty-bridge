// SPDX-License-Identifier: GPL-3.0-or-later
//! The object audio metadata speaker of each [`Speaker`]: how the CLI
//! names, in the bed of a master set, the speakers the decoders name.

use decode_session::speaker::Speaker;
use truehd::structs::oamd::SpeakerLabels;

/// The speaker a bed channel is declared as, `None` for one the metadata has
/// no name for: such a channel cannot be in the bed, and what becomes of it
/// is the caller's to say.
pub fn oamd_speaker(speaker: Speaker) -> Option<SpeakerLabels> {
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
        Speaker::Cb
        | Speaker::Lsc
        | Speaker::Rsc
        | Speaker::Lsd
        | Speaker::Rsd
        | Speaker::Tfc
        | Speaker::Tc
        | Speaker::Lh
        | Speaker::Rh
        | Speaker::Ch
        | Speaker::Lhs
        | Speaker::Rhs => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every metadata speaker is that of exactly one speaker.
    #[test]
    fn every_metadata_speaker_is_reached_once() {
        let mut reached: Vec<u8> = Speaker::ALL
            .iter()
            .filter_map(|&speaker| oamd_speaker(speaker))
            .map(|label| label as u8)
            .collect();
        reached.sort_unstable();
        let all: Vec<u8> = SpeakerLabels::ALL
            .iter()
            .map(|&label| label as u8)
            .collect();
        assert_eq!(reached, all);
    }
}
