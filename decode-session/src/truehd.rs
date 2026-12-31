// SPDX-License-Identifier: GPL-3.0-or-later
//! Following the layout of a TrueHD stream, to find where it changes.

/// What a major sync states of the layout. The presentations, the substreams they
/// take and their channels follow from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamLayout {
    pub substreams: usize,
    pub substream_info: u8,
    pub extended_substream_info: u8,
}

/// The layout of the last access unit that decoded.
///
/// A loss does not clear it: the stream can resume in another layout, and
/// the decoder, which starts over there, has nothing to see the change with.
#[derive(Clone, Copy, Debug, Default)]
pub struct LayoutTracker(Option<StreamLayout>);

impl LayoutTracker {
    /// The layout `read` takes the place of, if it is another.
    pub fn replaced_by(&self, read: StreamLayout) -> Option<StreamLayout> {
        self.0.filter(|last| *last != read)
    }

    /// Notes the layout of an access unit once it has decoded, not before: the
    /// change one that fails brings is still to be found by the next.
    pub fn decoded(&mut self, layout: StreamLayout) {
        self.0 = Some(layout);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_found_until_an_access_unit_decodes_in_it() {
        let first = StreamLayout {
            substreams: 4,
            substream_info: 0xFC,
            extended_substream_info: 1,
        };
        let mut layout = LayoutTracker::default();
        assert_eq!(layout.replaced_by(first), None);
        layout.decoded(first);
        assert_eq!(layout.replaced_by(first), None);
        for other in [
            StreamLayout {
                substreams: 3,
                ..first
            },
            StreamLayout {
                substream_info: 0x3C,
                ..first
            },
            StreamLayout {
                extended_substream_info: 0,
                ..first
            },
        ] {
            assert_eq!(layout.replaced_by(other), Some(first));
            assert_eq!(layout.replaced_by(other), Some(first));
        }
    }
}
