// SPDX-License-Identifier: Apache-2.0
//! Dumps E-AC-3 access units to files, to take a failure seen in the live
//! chain away and replay it. They run on the decode path, so only a build with
//! the `eac3-dump` feature has them; in any other these functions are empty and
//! the variables below do nothing.
//!
//! - `HARLETTY_DUMP_EAC3_REJECTS=N`: up to N rejected access units, as
//!   `/tmp/eac3_reject_*.bin`.
//! - `HARLETTY_DUMP_EAC3_OK=N`: up to N decoded ones, as `/tmp/eac3_ok_*.bin`.
//! - `HARLETTY_DUMP_EAC3_SHORT_PACKET=1`: one that ran out of bits, as
//!   `/tmp/eac3_short_packet.bin`.
//!
//! Few access units get here: one emitted on its own as it arrives (objects
//! its own channels satisfy, or a converted AC-3 frame) or rejected there, and
//! the last dependent of a presentation when its objects are decoded or fail
//! to be. A core held for a dependent, the other dependents, a presentation
//! that comes out as a plain bed and a legacy AC-3 frame are never dumped,
//! whether they decode or not: a 5.1 or 7.1 stream without objects writes
//! nothing.

#[cfg(feature = "eac3-dump")]
pub(crate) use to_files::*;

#[cfg(not(feature = "eac3-dump"))]
pub(crate) fn maybe_dump_short_packet_frame(_frame: &[u8]) {}
#[cfg(not(feature = "eac3-dump"))]
pub(crate) fn maybe_dump_reject_frame(_frame: &[u8], _reason: &str) {}
#[cfg(not(feature = "eac3-dump"))]
pub(crate) fn maybe_dump_ok_frame(_frame: &[u8], _path_kind: &str) {}

#[cfg(feature = "eac3-dump")]
mod to_files {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::logging::bridge_log;

    static SHORT_PACKET_DUMPED: AtomicBool = AtomicBool::new(false);

    pub(crate) fn maybe_dump_short_packet_frame(frame: &[u8]) {
        if std::env::var_os("HARLETTY_DUMP_EAC3_SHORT_PACKET").is_none() {
            return;
        }
        if SHORT_PACKET_DUMPED.swap(true, Ordering::SeqCst) {
            return;
        }
        let path = "/tmp/eac3_short_packet.bin";
        if let Err(err) = std::fs::write(path, frame) {
            bridge_log!(
                log::Level::Warn,
                "failed to dump short-packet frame to {path}: {err}"
            );
        } else {
            bridge_log!(
                log::Level::Warn,
                "dumped first short-packet E-AC3 frame ({} bytes) to {path}",
                frame.len()
            );
        }
    }

    static REJECT_DUMP_CAP: OnceLock<usize> = OnceLock::new();
    static REJECT_DUMP_INDEX: AtomicUsize = AtomicUsize::new(0);
    static OK_DUMP_CAP: OnceLock<usize> = OnceLock::new();
    static OK_DUMP_INDEX: AtomicUsize = AtomicUsize::new(0);

    fn read_dump_cap_env(name: &str) -> usize {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
    }

    pub(crate) fn maybe_dump_reject_frame(frame: &[u8], reason: &str) {
        let cap = *REJECT_DUMP_CAP.get_or_init(|| read_dump_cap_env("HARLETTY_DUMP_EAC3_REJECTS"));
        if cap == 0 {
            return;
        }
        let idx = REJECT_DUMP_INDEX.fetch_add(1, Ordering::SeqCst);
        if idx >= cap {
            return;
        }
        let path = format!("/tmp/eac3_reject_{idx:04}_{reason}.bin");
        if let Err(err) = std::fs::write(&path, frame) {
            bridge_log!(
                log::Level::Warn,
                "failed to dump rejected E-AC3 frame to {path}: {err}"
            );
        } else {
            bridge_log!(
                log::Level::Warn,
                "dumped rejected E-AC3 frame [{reason}] ({} bytes) to {path}",
                frame.len()
            );
        }
    }

    pub(crate) fn maybe_dump_ok_frame(frame: &[u8], path_kind: &str) {
        let cap = *OK_DUMP_CAP.get_or_init(|| read_dump_cap_env("HARLETTY_DUMP_EAC3_OK"));
        if cap == 0 {
            return;
        }
        let idx = OK_DUMP_INDEX.fetch_add(1, Ordering::SeqCst);
        if idx >= cap {
            return;
        }
        let path = format!("/tmp/eac3_ok_{idx:04}_{path_kind}.bin");
        if let Err(err) = std::fs::write(&path, frame) {
            bridge_log!(
                log::Level::Warn,
                "failed to dump accepted E-AC3 frame to {path}: {err}"
            );
        } else {
            bridge_log!(
                log::Level::Warn,
                "dumped accepted E-AC3 frame [{path_kind}] ({} bytes) to {path}",
                frame.len()
            );
        }
    }
}
