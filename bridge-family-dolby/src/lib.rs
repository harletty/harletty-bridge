//! The Dolby codec family of the bridge: TrueHD (raw, and MAT over
//! IEC 61937) and E-AC-3 / AC-3 with their JOC objects (raw and IEC 61937).
//!
//! [`DolbyPipeline`] holds the whole family's state, decodes what a packet
//! completes, and answers the host's questions about the stream (label,
//! objects, the `presentation` key, DRC). Resetting the whole bridge is the
//! router's job: a path says when it is needed ([`AfterPush`]). As a
//! [`FamilyPipeline`], it is a bridge of its own:
//! `PluginBridge<DolbyPipeline>`.
//!
//! [`FamilyPipeline`]: bridge_common::family::FamilyPipeline
//!
//! [`AfterPush`]: bridge_common::shared::AfterPush

mod ac3_native;
mod dolby;
mod eac3_dump;
mod eac3_pipeline;
mod eac3_spdif;
mod eac3_state;
mod labels;
mod mat;
mod metadata;
mod perf;
pub mod probe;
mod truehd_pipeline;
mod truehd_state;

// What every family shares, under the `crate::` paths the modules use.
use bridge_common::{frame_builders, logging, shared};

pub use dolby::{DolbyCodec, DolbyPipeline, FAMILY_DOLBY};

/// The bridge a host loads for this family, for the tests that push packets
/// through it.
#[cfg(test)]
type Bridge = bridge_common::family::PluginBridge<DolbyPipeline>;
