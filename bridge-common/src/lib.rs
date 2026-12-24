//! What every codec family of the bridge shares, and nothing that decodes:
//! the bridge a family becomes ([`family`]: the `FamilyPipeline` a family
//! implements and the `PluginBridge` around it), the state a codec path reads
//! besides its own ([`shared`]), the host log sink ([`logging`]), PCM and
//! frame helpers ([`frame_builders`]), the word order of an IEC 61937 payload
//! ([`iec61937`]), the label of each speaker ([`labels`]), the sparse
//! object↔channel declaration ([`objects`]), what a family's probe is built
//! from ([`probe`]) and the root module a plugin library exports
//! ([`plugin`]).
//!
//! No decoder crate may be a dependency here: a family crate depends on this
//! one and on its own decoders only (`scripts/check-crate-isolation.sh`).

pub mod family;
pub mod frame_builders;
pub mod iec61937;
pub mod labels;
pub mod logging;
pub mod objects;
pub mod plugin;
pub mod probe;
pub mod shared;
