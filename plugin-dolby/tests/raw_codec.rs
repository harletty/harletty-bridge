//! Which Dolby codec a raw packet is, when the host did not name it with
//! `input_codec`: the family's sniff, and what the plugin's bridge does with
//! a first packet nothing in it recognises.
//!
//! The bridge here is the one the plugin hands a host
//! (`PluginBridge<Dolby::Family>`, which `new_bridge` boxes), held unboxed
//! for the codec lock a host cannot see.

use bridge_common::family::{FamilyPipeline, PluginBridge};
use bridge_common::plugin::Plugin;
use bridge_family_dolby::DolbyCodec;

/// The plugin's family.
type Family = <harletty_dolby_bridge::Dolby as Plugin>::Family;

fn sniff(data: &[u8]) -> Option<DolbyCodec> {
    <Family as FamilyPipeline>::sniff(data)
}

#[test]
fn sniff_detects_eac3_syncword() {
    assert_eq!(sniff(&[0x0B, 0x77, 0x00, 0x00]), Some(DolbyCodec::Eac3));
    // Byte-swapped 16-bit order is still E-AC3.
    assert_eq!(sniff(&[0x77, 0x0B, 0x00, 0x00]), Some(DolbyCodec::Eac3));
}

#[test]
fn sniff_detects_truehd_major_sync() {
    let buf = [0x00, 0x00, 0x00, 0x00, 0xF8, 0x72, 0x6F, 0xBA];
    assert_eq!(sniff(&buf), Some(DolbyCodec::TrueHd));
}

#[test]
fn resolve_unknown_first_packet_defaults_truehd_without_locking() {
    let mut bridge = PluginBridge::<Family>::new(false);
    // No recognisable sync → treat as TrueHD for this packet but do NOT
    // lock, so a later syncful packet can still pin the codec.
    assert_eq!(
        bridge.resolve_raw_codec(&[0x12, 0x34, 0x56, 0x78]),
        Some(DolbyCodec::TrueHd)
    );
    assert_eq!(bridge.locked_codec(), None);
}
