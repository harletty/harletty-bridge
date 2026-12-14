// SPDX-License-Identifier: Apache-2.0
#![cfg(feature = "dolby")]

use abi_stable::std_types::{RSlice, RStr};
use bridge_api::{RInputTransport, RLogLevel};
use std::sync::atomic::{AtomicUsize, Ordering};

static WARNINGS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn sink(level: RLogLevel, _: RStr<'_>, message: RStr<'_>) {
    if matches!(level, RLogLevel::Warn) && message.as_str().contains("Accepting nonstandard TrueHD")
    {
        WARNINGS.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn the_host_hears_about_wide_residuals_once_across_crc_recovery() {
    harletty_bridge::set_log_sink(sink);
    let mut bridge = harletty_bridge::new_bridge(false);
    assert!(bridge.configure("log_level".into(), "warn".into()));
    let good = include_bytes!("../../harletty/tests/fixtures/wide_residual.thd");
    let mut damaged = *good;
    *damaged.last_mut().unwrap() ^= 1;
    let first = bridge.push_packet(RSlice::from_slice(&damaged), RInputTransport::Raw, 0);
    assert_eq!(first.frames.len(), 2);
    assert!(first.frames[1].pcm.iter().all(|&s| s == 0));
    assert_eq!(WARNINGS.load(Ordering::Relaxed), 1);

    let resumed = bridge.push_packet(RSlice::from_slice(good), RInputTransport::Raw, 0);
    assert_eq!(resumed.frames.len(), 2);
    assert!(resumed.frames[1].pcm.iter().any(|&s| s != 0));
    assert_eq!(WARNINGS.load(Ordering::Relaxed), 1);
}
