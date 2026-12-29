// SPDX-License-Identifier: GPL-3.0-or-later
//! What a decode session does that the realtime bridge plugins and the
//! offline `harletty` CLI both need, written once.
//!
//! The bridge drives a session from an audio callback through the Omniphony
//! bridge ABI; the CLI owns a file and writes master files. Each used to
//! carry its own copy of the session logic between the decoder crates and
//! its output, and the copies drifted apart. This crate holds the part they
//! share and depends on neither side: no bridge ABI (`bridge_api`, `spdif`,
//! `abi_stable`) and no CLI machinery (`damf`, `clap`, `indicatif`, a
//! logger), so a plugin and the CLI can both depend on it without either
//! carrying the other's crates (`scripts/check-crate-isolation.sh`). It has
//! no dependency at all, not even an optional one: the plugins and the CLI
//! are built in one cargo invocation, where a dependency here would land in
//! every one of them. Shared code that needs a decoder goes in that codec's
//! crate, or takes what it needs from the decoder as a function the caller
//! passes in; a table from a decoder's enum to one of this crate's types is a
//! macro that expands in the caller ([`speaker`]).
//!
//! Where the two sides behave differently on purpose, the difference is a
//! parameter the caller passes, never a choice made here.

pub mod dts;
pub mod gain;
pub mod iamf;
pub mod pcm;
pub mod probe;
pub mod speaker;
pub mod truehd;
