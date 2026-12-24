// SPDX-License-Identifier: GPL-3.0-or-later
//! The speakers the decoders name, as one enum between each codec's names and
//! each side's own type.
//!
//! A codec's names are mapped to a [`Speaker`] once, here or in the one crate
//! that reads them. Each side then maps a [`Speaker`] to its own type once:
//! the bridge plugins to the renderer's channel label, which names every one
//! of them, the CLI to an object audio metadata speaker, which some of them do
//! not have. What becomes of a channel without a speaker, or of a speaker
//! without a type, is each side's own choice.
//!
//! Every `match` on these enums is exhaustive, without a catch-all arm: a new
//! speaker does not compile until each side has decided on it.

macro_rules! speakers {
    ($($(#[$doc:meta])* $name:ident,)*) => {
        /// A place a fixed channel can have. An object, or a channel whose
        /// place no table knows, has none: that is an `Option`.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Speaker {
            $($(#[$doc])* $name,)*
        }

        impl Speaker {
            /// Every speaker, in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$name,)*];
        }
    };
}

speakers! {
    L,
    R,
    C,
    LFE,
    /// A second subwoofer.
    LFE2,
    /// Left surround: the side pair of a 7.1 layout, the only pair of a 5.1.
    Ls,
    Rs,
    /// Left back: the rear pair of a 7.1 layout.
    Lb,
    Rb,
    /// Centre back.
    Cb,
    /// Left wide, between L and Ls.
    Lw,
    Rw,
    /// Left screen, between L and C.
    Lsc,
    Rsc,
    /// Left surround direct.
    Lsd,
    Rsd,
    /// The top tier, at the ceiling: front, side and back pairs, then the
    /// front centre and the one overhead.
    Tfl,
    Tfr,
    Tsl,
    Tsr,
    Tbl,
    Tbr,
    Tfc,
    Tc,
    /// The height tier, about 30° over the ear-level speaker of the same
    /// name, below the top tier: left, right, centre, then the surrounds.
    Lh,
    Rh,
    Ch,
    Lhs,
    Rhs,
}

/// The [`Speaker`] of an `eac3::BedChannel`.
///
/// A macro, because neither crate can hold the table as a function: this one
/// may have no decoder, and a decoder crate stands on its own, without this
/// one. It expands in the crate of either side, which has both, so the table
/// is written once and its `match` is exhaustive there.
#[macro_export]
macro_rules! eac3_bed_speaker {
    ($channel:expr) => {{
        // Bound outside the block below, whose imports would otherwise
        // capture the names in it.
        let channel: ::eac3::BedChannel = $channel;
        {
            use ::eac3::BedChannel;
            use $crate::speaker::Speaker;
            match channel {
                BedChannel::FrontLeft => Speaker::L,
                BedChannel::FrontRight => Speaker::R,
                BedChannel::Center => Speaker::C,
                BedChannel::LowFrequencyEffects => Speaker::LFE,
                BedChannel::SurroundLeft => Speaker::Ls,
                BedChannel::SurroundRight => Speaker::Rs,
                BedChannel::RearCenter => Speaker::Cb,
                BedChannel::RearLeft => Speaker::Lb,
                BedChannel::RearRight => Speaker::Rb,
                BedChannel::TopFrontLeft => Speaker::Tfl,
                BedChannel::TopFrontRight => Speaker::Tfr,
                BedChannel::TopSurroundLeft => Speaker::Tsl,
                BedChannel::TopSurroundRight => Speaker::Tsr,
                BedChannel::TopRearLeft => Speaker::Tbl,
                BedChannel::TopRearRight => Speaker::Tbr,
                BedChannel::WideLeft => Speaker::Lw,
                BedChannel::WideRight => Speaker::Rw,
                BedChannel::LowFrequencyEffects2 => Speaker::LFE2,
            }
        }
    }};
}

/// The [`Speaker`] of a `dca::BedChannel`, a channel of a DTS core bed. A
/// macro like [`eac3_bed_speaker!`](crate::eac3_bed_speaker), and here the
/// licence settles it: `dca` is LGPL, and depending on this crate would put it
/// under the GPL.
#[macro_export]
macro_rules! dca_bed_speaker {
    ($channel:expr) => {{
        let channel: ::dca::BedChannel = $channel;
        {
            use ::dca::BedChannel;
            use $crate::speaker::Speaker;
            match channel {
                BedChannel::FrontLeft => Speaker::L,
                BedChannel::FrontRight => Speaker::R,
                BedChannel::Center => Speaker::C,
                BedChannel::LowFrequencyEffects => Speaker::LFE,
                BedChannel::SurroundLeft => Speaker::Ls,
                BedChannel::SurroundRight => Speaker::Rs,
                BedChannel::RearCenter => Speaker::Cb,
                BedChannel::RearLeft => Speaker::Lb,
                BedChannel::RearRight => Speaker::Rb,
                BedChannel::WideLeft => Speaker::Lw,
                BedChannel::WideRight => Speaker::Rw,
            }
        }
    }};
}

/// The [`Speaker`] of a `dca::SpatialChannel`, a fixed channel of a DTS:X
/// extension. Which waveform sits at which position is codec knowledge and
/// stays in `dca::spatial`. A macro like
/// [`dca_bed_speaker!`](crate::dca_bed_speaker).
#[macro_export]
macro_rules! dca_spatial_speaker {
    ($channel:expr) => {{
        let channel: ::dca::SpatialChannel = $channel;
        {
            use ::dca::SpatialChannel;
            use $crate::speaker::Speaker;
            match channel {
                SpatialChannel::TopFrontLeft => Speaker::Tfl,
                SpatialChannel::TopFrontRight => Speaker::Tfr,
                SpatialChannel::TopFrontCenter => Speaker::Tfc,
                SpatialChannel::TopSideLeft => Speaker::Tsl,
                SpatialChannel::TopSideRight => Speaker::Tsr,
                SpatialChannel::TopBackLeft => Speaker::Tbl,
                SpatialChannel::TopBackRight => Speaker::Tbr,
                SpatialChannel::WideLeft => Speaker::Lw,
                SpatialChannel::WideRight => Speaker::Rw,
            }
        }
    }};
}

/// The speaker of a channel of a DTS-HD bed, from its DCA speaker index.
///
/// `None` past the 7.1 set. A bed may carry one of those: the bridge hands it
/// on without a name, the CLI leaves it out of what it writes.
pub fn dca_speaker(index: usize) -> Option<Speaker> {
    Some(match index {
        0 => Speaker::C,
        1 => Speaker::L,
        2 => Speaker::R,
        3 => Speaker::Ls,
        4 => Speaker::Rs,
        5 => Speaker::LFE,
        6 => Speaker::Cb,
        7 => Speaker::Lb,
        8 => Speaker::Rb,
        _ => return None,
    })
}

/// The speaker of an Auro-3D stream, from its number.
///
/// The floor is the 7.1 set. The height layer is the height tier, 30° over
/// the floor speaker of the same name, not the top tier at the ceiling; the
/// top is the one overhead. `None` past them: stream 15, the second top of
/// the `_2T` layouts, has no public position.
pub fn auro_speaker(stream: u8) -> Option<Speaker> {
    Some(match stream {
        0 => Speaker::L,
        1 => Speaker::R,
        2 => Speaker::C,
        3 => Speaker::LFE,
        4 => Speaker::Ls,
        5 => Speaker::Rs,
        6 => Speaker::Cb,
        7 => Speaker::Lb,
        8 => Speaker::Rb,
        9 => Speaker::Lh,
        10 => Speaker::Rh,
        11 => Speaker::Ch,
        12 => Speaker::Tc,
        13 => Speaker::Lhs,
        14 => Speaker::Rhs,
        _ => return None,
    })
}

/// The number of the Auro-3D bed stream a DCA speaker index plays as, in a
/// DTS-HD track that carries an Auro-3D fold; 0xff, no stream, past the 7.1
/// set.
pub fn dca_auro_stream(index: usize) -> u8 {
    match index {
        0 => 2,
        1 => 0,
        2 => 1,
        3 => 4,
        4 => 5,
        5 => 3,
        6 => 6,
        7 => 7,
        8 => 8,
        _ => 0xff,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DTS-HD channel and the Auro-3D stream it carries are one speaker.
    #[test]
    fn a_carrier_channel_and_its_stream_are_the_same_speaker() {
        for index in 0..32 {
            assert_eq!(
                dca_speaker(index),
                auro_speaker(dca_auro_stream(index)),
                "{index}"
            );
        }
        assert_eq!((0..32).filter_map(dca_speaker).count(), 9);
        // No stream at all, not one without a known place.
        assert!((9..32).all(|index| dca_auro_stream(index) == 0xff));
    }
}
