// SPDX-License-Identifier: Apache-2.0
pub mod atmos;
pub mod auro_stage;
pub mod auro_unfold;
mod decode_impl;
pub mod decoder_thread;
mod driver;
pub mod dts_handler;
pub mod dts_parallel;
pub mod dts_thread;
pub mod eac3_handler;
mod eac3_parallel;
pub mod eac3_thread;
pub mod handler;
#[cfg(feature = "iamf")]
pub mod iamf_handler;
#[cfg(feature = "iamf")]
pub mod iamf_parallel;
pub mod master_set;
pub mod output;
mod output_files;
pub mod parallel;
pub mod payloads;
pub mod pcm_auro;
pub mod processor;
pub mod progress;
mod runs;

// Re-export the main decode function
pub use decode_impl::cmd_decode;
