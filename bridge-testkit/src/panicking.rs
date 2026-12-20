//! A real family that panics once when told to, for the plugins' panic-guard
//! tests: [`PluginBridge`](bridge_common::family::PluginBridge) catches a
//! decoder panic, resets the pipeline and plays on, and each plugin checks
//! that on its own family's decoders.
//!
//! [`Panicking<F>`] is `F` in every respect, except that a push after
//! [`arm`] panics once its decode has run: the decoder is left mid-stream,
//! as a panic inside it would leave it.

use std::cell::Cell;

use abi_stable::std_types::{RString, RVec};
use bridge_api::{RChannelPose, RChannelTag, RProbe, RPushResult, RSourceFamily};
use bridge_common::family::FamilyPipeline;
use bridge_common::shared::{AfterPush, SharedState};

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

/// Make the next push on this thread panic, after its decode.
pub fn arm() {
    ARMED.with(|armed| armed.set(true));
}

/// Whether a panic is still to come: no push reached the family since
/// [`arm`].
pub fn is_armed() -> bool {
    ARMED.with(Cell::get)
}

fn panic_if_armed() {
    if ARMED.with(|armed| armed.replace(false)) {
        panic!("injected panic");
    }
}

/// `F`, panicking once after [`arm`]: see the module.
pub struct Panicking<F>(F);

impl<F: FamilyPipeline> FamilyPipeline for Panicking<F> {
    type Codec = F::Codec;
    const INPUT_CODECS: &'static [&'static str] = F::INPUT_CODECS;

    fn new(shared: &SharedState) -> Self {
        Self(F::new(shared))
    }
    fn probe_raw(data: &[u8]) -> RProbe {
        F::probe_raw(data)
    }
    fn input_codec(name: &str) -> Option<Self::Codec> {
        F::input_codec(name)
    }
    fn sniff(data: &[u8]) -> Option<Self::Codec> {
        F::sniff(data)
    }
    fn unsniffed(&self) -> Option<Self::Codec> {
        self.0.unsniffed()
    }
    fn push_raw(
        &mut self,
        codec: Option<Self::Codec>,
        shared: &mut SharedState,
        data: &[u8],
        out: &mut RPushResult,
    ) -> AfterPush {
        let after = self.0.push_raw(codec, shared, data, out);
        panic_if_armed();
        after
    }
    fn accepts_data_type(data_type: u8) -> bool {
        F::accepts_data_type(data_type)
    }
    fn enter_iec61937(&mut self) {
        self.0.enter_iec61937();
    }
    fn push_iec61937(
        &mut self,
        shared: &mut SharedState,
        data: &[u8],
        data_type: u8,
        out: &mut RPushResult,
    ) -> AfterPush {
        let after = self.0.push_iec61937(shared, data, data_type, out);
        panic_if_armed();
        after
    }
    fn reset(&mut self, shared: &SharedState) {
        self.0.reset(shared);
    }
    fn leave_stream(&mut self, shared: &mut SharedState, out: &mut RPushResult) -> AfterPush {
        self.0.leave_stream(shared, out)
    }
    fn discard_after_panic(&mut self) {
        self.0.discard_after_panic();
    }
    fn configure(&mut self, key: &str, value: &str) -> Option<bool> {
        self.0.configure(key, value)
    }
    fn is_ready(&self) -> bool {
        self.0.is_ready()
    }
    fn has_objects(&self) -> bool {
        self.0.has_objects()
    }
    fn source_family(&self) -> &'static str {
        self.0.source_family()
    }
    fn source_label(&self, label: &mut String) {
        self.0.source_label(label);
    }
    fn fixed_channel_poses(&self) -> RVec<RChannelPose> {
        self.0.fixed_channel_poses()
    }
    fn channel_tags(&self) -> RVec<RChannelTag> {
        self.0.channel_tags()
    }
    fn supported_drc_modes() -> RVec<RString> {
        F::supported_drc_modes()
    }
    fn set_drc_mode(&mut self, mode: &str) -> bool {
        self.0.set_drc_mode(mode)
    }
    fn source_families(out: &mut RVec<RSourceFamily>) {
        F::source_families(out);
    }
}
