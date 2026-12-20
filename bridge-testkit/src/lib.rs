//! Development tools for the bridge plugins, one copy for all of them:
//! [`bench`](mod@bench), `bridge_bench`, which each plugin crate builds as
//! an example (`bridge_bench_dolby`, `bridge_bench_dts`,
//! `bridge_bench_iamf`), and [`fuzz`](mod@fuzz), the `push_packet` fuzz
//! input, for the fuzz target (`fuzz/`) and the seed replays
//! (`plugin-*/tests/fuzz_seeds.rs`), and [`panicking`], a family that
//! panics on demand, for the plugins' panic-guard tests.
//!
//! Never a dependency of a plugin library, only of its examples and tests:
//! no decoder here either (`scripts/check-crate-isolation.sh`).

use bridge_api::FormatBridgeBox;

pub mod bench;
pub mod fuzz;
pub mod panicking;

/// A plugin's `new_bridge` (each plugin crate's, or
/// `bridge_common::plugin::new_bridge::<P>`): a bridge as the host gets one.
pub type NewBridge = fn(bool) -> FormatBridgeBox;
