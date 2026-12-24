// SPDX-License-Identifier: GPL-3.0-or-later
//! An object's gain, from the decibels a decoder reads to the whole decibels
//! both sides store.

/// The stored gain that mutes.
pub const MUTED_GAIN_DB: i8 = i8::MIN;

/// What [`stored_gain_db`] makes of a gain that is no number: NaN or +∞. No
/// parser gives one; the bridge and the CLI have always differed here, and
/// each states its own choice.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NonNumericGain {
    /// The object plays at 0 dB (the bridge's).
    Unity,
    /// The object is muted (the CLI's).
    Mute,
}

/// A gain in decibels, rounded to a whole one: −∞ is [`MUTED_GAIN_DB`], and
/// an object the stream gave no gain plays at 0 dB.
pub fn stored_gain_db(gain_db: Option<f32>, non_numeric: NonNumericGain) -> i8 {
    match gain_db {
        None => 0,
        Some(db) if db.is_finite() => db.round().clamp(-127.0, 127.0) as i8,
        Some(f32::NEG_INFINITY) => MUTED_GAIN_DB,
        Some(_) => match non_numeric {
            NonNumericGain::Unity => 0,
            NonNumericGain::Mute => MUTED_GAIN_DB,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_choices_store_the_gains_a_stream_can_state_alike() {
        for (gain_db, stored) in [
            (None, 0),
            (Some(0.0), 0),
            (Some(-6.4), -6),
            (Some(14.6), 15),
            (Some(-300.0), -127),
            (Some(300.0), 127),
            (Some(f32::NEG_INFINITY), MUTED_GAIN_DB),
        ] {
            for choice in [NonNumericGain::Unity, NonNumericGain::Mute] {
                assert_eq!(stored_gain_db(gain_db, choice), stored, "{gain_db:?}");
            }
        }
    }

    #[test]
    fn a_gain_that_is_no_number_follows_the_caller() {
        for gain_db in [f32::NAN, f32::INFINITY] {
            assert_eq!(stored_gain_db(Some(gain_db), NonNumericGain::Unity), 0);
            assert_eq!(
                stored_gain_db(Some(gain_db), NonNumericGain::Mute),
                MUTED_GAIN_DB
            );
        }
    }
}
