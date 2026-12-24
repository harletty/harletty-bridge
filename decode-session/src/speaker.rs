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
