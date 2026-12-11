// SPDX-License-Identifier: GPL-3.0-or-later
//
// Auro speaker layouts and the channel-input configurations that map onto
// them.
//
// The numeric ids are the encoder's own. Their names come from the public
// reverse-engineering of the format (almirus/Orua-D3, MIT) and are used as
// labels only: nothing here derives speaker geometry from a name.

/// An Auro speaker layout, by the id the bitstream uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Layout(pub u32);

impl Layout {
    /// The layout's conventional name (`5.1_4H`, `7.1_5H_1T`, ...), or `None`
    /// for an id the public tables do not know.
    pub fn name(self) -> Option<&'static str> {
        Some(match self.0 {
            3 => "2.0",
            4 => "1.0",
            7 => "3.0",
            8 => "0.1",
            11 => "2.1",
            12 => "1.1",
            15 => "3.1",
            51 => "4.0",
            55 => "5.0",
            59 => "4.1",
            63 => "5.1",
            71 => "LCRS",
            119 => "6.0",
            127 => "6.1",
            435 => "7.0_no_C",
            439 => "7.0",
            443 => "7.1_no_C",
            447 => "7.1",
            1539 => "2.0_2H",
            1543 => "3.0_2H",
            1547 => "2.1_2H",
            1551 => "3.1_2H",
            1587 => "4.0_2H",
            1591 => "5.0_2H",
            1595 => "4.1_2H",
            1599 => "5.1_2H",
            1971 => "7.0_2H_no_C",
            1975 => "7.0_2H",
            1979 => "7.1_2H_no_C",
            1983 => "7.1_2H",
            3591 => "3.0_3H",
            3599 => "3.1_3H",
            26163 => "4.0_4H",
            26167 => "5.0_4H",
            26171 => "4.1_4H",
            26175 => "5.1_4H",
            26547 => "7.0_4H_no_C",
            26551 => "7.0_4H",
            26555 => "7.1_4H_no_C",
            26559 => "7.1_4H",
            28211 => "4.0_5H",
            28215 => "5.0_5H",
            28219 => "4.1_5H",
            28223 => "5.1_5H",
            28595 => "7.0_5H_no_C",
            28599 => "7.0_5H",
            28603 => "7.1_5H_no_C",
            28607 => "7.1_5H",
            30259 => "4.0_4H_1T",
            30263 => "5.0_4H_1T",
            30267 => "4.1_4H_1T",
            30271 => "5.1_4H_1T",
            30643 => "7.0_4H_1T_no_C",
            30647 => "7.0_4H_1T",
            30651 => "7.1_4H_1T_no_C",
            30655 => "7.1_4H_1T",
            32307 => "4.0_5H_1T",
            32311 => "5.0_5H_1T",
            32315 => "4.1_5H_1T",
            32319 => "5.1_5H_1T",
            32691 => "7.0_5H_1T_no_C",
            32695 => "7.0_5H_1T",
            32699 => "7.1_5H_1T_no_C",
            32703 => "7.1_5H_1T",
            805332543 => "5.1_4H_2T",
            805332927 => "7.1_4H_2T",
            805334591 => "5.1_5H_2T",
            805334975 => "7.1_5H_2T",
            1006659519 => "9.1_4H_2T",
            1006661567 => "9.1_5H_2T",
            2052 => "TestMix2.0",
            6148 => "TestMix3.0",
            _ => return None,
        })
    }
}

/// The stream ids a layout is made of, in the order this crate reports
/// them: bed first (the ids of [`crate::decode::StreamId`]), then heights,
/// then the top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Streams {
    pub ids: [u8; 16],
    pub len: usize,
}

impl Streams {
    pub fn as_slice(&self) -> &[u8] {
        &self.ids[..self.len]
    }
}

impl Layout {
    /// Which streams the layout holds, read off its name: `7.1_5H_1T` is
    /// L R C LFE Ls Rs Lb Rb, then HL HR HC HLs HRs, then T. `None` when
    /// the name is unknown or does not follow the bed/height/top grammar.
    pub fn streams(self) -> Option<Streams> {
        let name = self.name()?;
        let mut ids = [0u8; 16];
        let mut len = 0usize;
        let mut push = |id: u8| {
            if len < 16 {
                ids[len] = id;
                len += 1;
            }
        };
        let mut parts = name.split('_');
        let bed = parts.next()?;
        let (fronts, lfe) = bed.split_once('.')?;
        let fronts: u8 = fronts.parse().ok()?;
        let lfe: u8 = lfe.parse().ok()?;
        let no_c = name.ends_with("_no_C");
        match fronts {
            1 => push(2),
            2 => {
                push(0);
                push(1);
            }
            3 => {
                push(0);
                push(1);
                push(2);
            }
            4 => {
                push(0);
                push(1);
                push(4);
                push(5);
            }
            5 | 6 => {
                push(0);
                push(1);
                push(2);
                push(4);
                push(5);
                if fronts == 6 {
                    push(6);
                }
            }
            7 => {
                push(0);
                push(1);
                if !no_c {
                    push(2);
                }
                push(4);
                push(5);
                push(7);
                push(8);
            }
            _ => return None,
        }
        if lfe == 1 {
            push(3);
        }
        for part in parts {
            match part {
                "2H" => {
                    push(9);
                    push(10);
                }
                "3H" => {
                    push(9);
                    push(10);
                    push(11);
                }
                "4H" => {
                    push(9);
                    push(10);
                    push(13);
                    push(14);
                }
                "5H" => {
                    push(9);
                    push(10);
                    push(11);
                    push(13);
                    push(14);
                }
                "1T" => push(12),
                "2T" => {
                    push(12);
                    push(15);
                }
                "no" | "C" => {}
                _ => return None,
            }
        }
        Some(Streams { ids, len })
    }
}

impl Layout {
    /// The label a decoded stream is catalogued under, by the channel count
    /// of the layout: `Auro-3D-13.1` for `7.1_5H_1T`, `Auro-3D-9.1` for
    /// `5.1_4H`, and the bare `Auro-3D` for the layouts with no common
    /// name. Shared by the DAMF `sourceCodec` and the catalogue's probe so
    /// the same layout is never stored under two strings.
    pub fn source_codec_label(self) -> &'static str {
        match self.streams().map(|s| s.len) {
            Some(10) => "Auro-3D-9.1",
            Some(11) => "Auro-3D-10.1",
            Some(12) => "Auro-3D-11.1",
            Some(14) => "Auro-3D-13.1",
            _ => "Auro-3D",
        }
    }

    /// The Auro-3D name of this layout by its channel count — `9.1`,
    /// `10.1`, `11.1`, `13.1` — for the layouts that have a common one.
    /// [`Self::source_codec_label`] is `Auro-3D-` followed by it.
    pub fn auro_name(self) -> Option<&'static str> {
        match self.streams().map(|s| s.len) {
            Some(10) => Some("9.1"),
            Some(11) => Some("10.1"),
            Some(12) => Some("11.1"),
            Some(14) => Some("13.1"),
            _ => None,
        }
    }
}

#[cfg(test)]
mod auro_name_tests {
    use super::Layout;

    /// The two names agree for every layout the stream list knows.
    #[test]
    fn auro_name_is_the_source_codec_label_without_its_prefix() {
        let mut named = 0;
        for code in 0..=0xFFFFu32 {
            let layout = Layout(code);
            let expected = match layout.auro_name() {
                Some(name) => {
                    named += 1;
                    format!("Auro-3D-{name}")
                }
                None => "Auro-3D".to_string(),
            };
            assert_eq!(layout.source_codec_label(), expected, "layout {code}");
        }
        assert!(named > 0, "no layout has an Auro-3D name");
    }
}

/// A channel-input configuration: which original layout was folded into
/// which carrier. Announced by ADOL instruction `0x1E`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChannelConfig(pub u8);

impl ChannelConfig {
    /// The layout the encoder was fed, i.e. what a full decode restores.
    pub fn original(self) -> Option<Layout> {
        Some(Layout(match self.0 {
            1 => 55,
            2 => 63,
            8 => 71,
            11 => 1587,
            12 => 51,
            15 => 1599,
            20 => 26163,
            30 => 26175,
            40 => 30271,
            50 => 32319,
            54 => 26559,
            62 => 32703,
            64 => 3,
            66 => 7,
            67 => 119,
            68 => 127,
            69 => 439,
            70 => 447,
            71 => 26167,
            72 => 30263,
            73 => 32311,
            74 => 26551,
            75 => 1983,
            76 => 30647,
            77 => 30655,
            78 => 32695,
            128 => 4,
            129 => 2052,
            130 => 6148,
            _ => return None,
        }))
    }

    /// The layout physically present in the PCM, i.e. what plays without a
    /// decoder.
    pub fn carrier(self) -> Option<Layout> {
        Some(Layout(match self.0 {
            1 | 8 | 11 | 12 | 66 => 3,
            2 => 11,
            15 | 30 | 40 | 50 | 68 | 70 => 63,
            20 => 51,
            54 | 62 | 75 | 77 => 447,
            64 | 128 | 129 | 130 => 4,
            67 | 69 | 71 | 72 | 73 => 55,
            74 | 76 | 78 => 439,
            _ => return None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_configuration_names_both_of_its_layouts() {
        for id in 0..=255u8 {
            let cfg = ChannelConfig(id);
            match (cfg.original(), cfg.carrier()) {
                (None, None) => {}
                (Some(original), Some(carrier)) => {
                    assert!(
                        original.name().is_some(),
                        "config {id}: original {original:?}"
                    );
                    assert!(carrier.name().is_some(), "config {id}: carrier {carrier:?}");
                }
                other => panic!("config {id} is half-defined: {other:?}"),
            }
        }
    }

    #[test]
    fn layout_names_expand_to_stream_ids() {
        assert_eq!(
            Layout(32703).streams().unwrap().as_slice(),
            &[0, 1, 2, 4, 5, 7, 8, 3, 9, 10, 11, 13, 14, 12]
        );
        assert_eq!(
            Layout(26175).streams().unwrap().as_slice(),
            &[0, 1, 2, 4, 5, 3, 9, 10, 13, 14]
        );
        assert_eq!(
            Layout(63).streams().unwrap().as_slice(),
            &[0, 1, 2, 4, 5, 3]
        );
        assert_eq!(Layout(11).streams().unwrap().as_slice(), &[0, 1, 3]);
        assert_eq!(
            Layout(26163).streams().unwrap().as_slice(),
            &[0, 1, 4, 5, 9, 10, 13, 14]
        );
        assert_eq!(
            Layout(26555).streams().unwrap().as_slice(),
            &[0, 1, 4, 5, 7, 8, 3, 9, 10, 13, 14]
        );
        assert!(Layout(0xFFFFFF).streams().is_none());
    }

    #[test]
    fn catalogue_labels_count_the_channels() {
        assert_eq!(Layout(32703).source_codec_label(), "Auro-3D-13.1");
        assert_eq!(Layout(26175).source_codec_label(), "Auro-3D-9.1");
        assert_eq!(Layout(32319).source_codec_label(), "Auro-3D-11.1");
        assert_eq!(Layout(26559).source_codec_label(), "Auro-3D-11.1");
        assert_eq!(Layout(30271).source_codec_label(), "Auro-3D-10.1");
        assert_eq!(Layout(26163).source_codec_label(), "Auro-3D");
    }

    #[test]
    fn the_thirteen_one_demo_configuration() {
        let cfg = ChannelConfig(62);
        assert_eq!(cfg.original().and_then(Layout::name), Some("7.1_5H_1T"));
        assert_eq!(cfg.carrier().and_then(Layout::name), Some("7.1"));
    }
}
