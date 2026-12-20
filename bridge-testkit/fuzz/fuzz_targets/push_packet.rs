// Fuzz the bridge as a host drives it: each codec family's plugin bridge
// (`PluginBridge`, what its plugin library gives a host), non-strict, fed
// the same input in turn. `bridge_testkit::fuzz` lays the input out and
// drives a bridge with it: packets handed to `push_packet`, and the stream
// description read back after each one. A host routes a stream to one
// family; here every family also gets the streams it should refuse.
//
// Panics are reported although `push_packet` catches them (and the TrueHD and
// IAMF paths catch theirs): libfuzzer-sys installs a panic hook that aborts
// the process before any unwinding, so no `catch_unwind` in the bridge ever
// sees a panic under the fuzzer. A crash here is a panic the guard would
// have turned into a pipeline reset in the field: a bug all the same.
//
// A fresh bridge per family and input keeps every crash reproducible from its
// input alone.
#![no_main]

use std::sync::Once;

use bridge_common::plugin::{self, Plugin};
use bridge_testkit::fuzz::{NewBridge, discard_log, drive};
use libfuzzer_sys::fuzz_target;

struct Dolby;

impl Plugin for Dolby {
    type Family = bridge_family_dolby::DolbyPipeline;
    const NAME: &'static str = "push_packet-dolby";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
}

struct Dts;

impl Plugin for Dts {
    type Family = bridge_family_dts::DtsPipeline;
    const NAME: &'static str = "push_packet-dts";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
}

#[cfg(feature = "iamf")]
struct Iamf;

#[cfg(feature = "iamf")]
impl Plugin for Iamf {
    type Family = bridge_family_iamf::IamfPipeline;
    const NAME: &'static str = "push_packet-iamf";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
}

const FAMILIES: &[NewBridge] = &[
    plugin::new_bridge::<Dolby>,
    plugin::new_bridge::<Dts>,
    #[cfg(feature = "iamf")]
    plugin::new_bridge::<Iamf>,
];

static INIT: Once = Once::new();

fuzz_target!(|data: &[u8]| {
    // The log sink is the process's, shared by every family.
    INIT.call_once(|| plugin::set_log_sink::<Dolby>(discard_log));
    for &new_bridge in FAMILIES {
        drive(new_bridge, data);
    }
});
