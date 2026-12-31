// SPDX-License-Identifier: Apache-2.0
// Carried over from upstream. Four helpers are unreachable today
// (CAFWriter::{close_and_drop,flush}, create_caf_writer_from_existing_file,
// describe_codec, Input::read_all); they are kept rather than deleted because
// they are the extension points the DTS path plugs into, and because keeping
// this tree diffable against reference-sources/truehdd is worth more than the
// four lints.
#![allow(dead_code)]

use anyhow::Result;
use clap::Parser as ClapParser;
use cli::command::{Cli, Commands, LogFormat};
use cli::decode::cmd_decode;
use cli::info::cmd_info;
use indicatif::MultiProgress;
use indicatif_log_bridge::LogWrapper;
use log::info;

// The DAMF/CAF/WAV writers these used to sit next to now live in the `damf`
// crate; what stays here is CLI-shaped: argument parsing, input probing, the
// decode pipeline, and the codec->OAMD mapping that feeds the writers.
mod bit_depth;
mod cli;
mod codec_probe;
mod dts_to_oamd;
mod eac3_to_oamd;
#[cfg(feature = "iamf")]
mod iamf;
#[cfg(feature = "iamf")]
mod iamf_to_oamd;
mod file_id;
mod input;
mod log_mute;
mod pcm;
mod settings;
mod signature;
mod speaker;
pub(crate) mod timestamp;

/// Identifies this binary in the `creationTool` field of every master set it
/// writes. Provenance only: no consumer reads it, so masters written before
/// this tool was renamed still say "truehdd" and nothing cares.
pub(crate) const CREATION_TOOL: damf::CreationTool = damf::CreationTool {
    name: env!("CARGO_PKG_NAME"),
    version: env!("CARGO_PKG_VERSION"),
};

fn main() -> Result<()> {
    let cli = Cli::parse();

    let base_level = cli.loglevel.to_level_filter();

    let multi = MultiProgress::new();

    let mut env_builder = env_logger::Builder::from_default_env();
    env_builder.filter_level(base_level);
    match cli.log_format {
        LogFormat::Plain => {
            env_builder.format_timestamp_secs();
        }
        LogFormat::Json => {
            env_builder.format(|buf, record| {
                use std::io::Write;
                writeln!(
                    buf,
                    "{{\"ts\":{},\"lvl\":\"{}\",\"msg\":\"{}\"}}",
                    buf.timestamp(),
                    record.level(),
                    record.args()
                )
            });
        }
    }

    let logger = env_builder.build();
    let pb = if cli.progress {
        LogWrapper::new(multi.clone(), log_mute::Mutable(logger)).try_init()?;
        Some(&multi)
    } else {
        // What `env_logger`'s own `try_init` does, around the wrapper.
        let max_level = logger.filter();
        log::set_boxed_logger(Box::new(log_mute::Mutable(logger)))?;
        log::set_max_level(max_level);
        None
    };

    info!("{}", cli::command::VERSION_INFO);

    match cli.command {
        Commands::Decode(ref args) => cmd_decode(args, &cli, pb)?,
        Commands::Info(ref args) => cmd_info(args, &cli, pb)?,
        Commands::Taxonomy => cli::info_report::cmd_taxonomy()?,
    }

    Ok(())
}
