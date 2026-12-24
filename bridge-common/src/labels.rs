//! The renderer's channel label of each [`Speaker`]: how the bridge names, in
//! the ABI, the speakers the decoders name.

use bridge_api::RChannelLabel;
pub use decode_session::speaker::Speaker;

/// The label of a fixed channel. The ABI names every speaker.
pub const fn speaker_label(speaker: Speaker) -> RChannelLabel {
    match speaker {
        Speaker::L => RChannelLabel::L,
        Speaker::R => RChannelLabel::R,
        Speaker::C => RChannelLabel::C,
        Speaker::LFE => RChannelLabel::LFE,
        Speaker::LFE2 => RChannelLabel::LFE2,
        Speaker::Ls => RChannelLabel::Ls,
        Speaker::Rs => RChannelLabel::Rs,
        Speaker::Lb => RChannelLabel::Lb,
        Speaker::Rb => RChannelLabel::Rb,
        Speaker::Cb => RChannelLabel::Cb,
        Speaker::Lw => RChannelLabel::Lw,
        Speaker::Rw => RChannelLabel::Rw,
        Speaker::Lsc => RChannelLabel::Lsc,
        Speaker::Rsc => RChannelLabel::Rsc,
        Speaker::Lsd => RChannelLabel::Lsd,
        Speaker::Rsd => RChannelLabel::Rsd,
        Speaker::Tfl => RChannelLabel::Tfl,
        Speaker::Tfr => RChannelLabel::Tfr,
        Speaker::Tsl => RChannelLabel::Tsl,
        Speaker::Tsr => RChannelLabel::Tsr,
        Speaker::Tbl => RChannelLabel::Tbl,
        Speaker::Tbr => RChannelLabel::Tbr,
        Speaker::Tfc => RChannelLabel::Tfc,
        Speaker::Tc => RChannelLabel::Tc,
        Speaker::Lh => RChannelLabel::Lh,
        Speaker::Rh => RChannelLabel::Rh,
        Speaker::Ch => RChannelLabel::Ch,
        Speaker::Lhs => RChannelLabel::Lhs,
        Speaker::Rhs => RChannelLabel::Rhs,
    }
}

/// The label of a channel whose speaker may have no name here: the bridge
/// keeps the channel, and says it does not know where it goes.
pub fn speaker_label_or_unknown(speaker: Option<Speaker>) -> RChannelLabel {
    speaker.map_or(RChannelLabel::Unknown, speaker_label)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A speaker and its label have the same name, so no two speakers share
    /// a label and none is an object or unknown.
    #[test]
    fn a_label_has_the_name_of_its_speaker() {
        for &speaker in Speaker::ALL {
            assert_eq!(
                format!("{:?}", speaker_label(speaker)),
                format!("{speaker:?}")
            );
        }
        assert_eq!(speaker_label_or_unknown(None), RChannelLabel::Unknown);
    }
}
