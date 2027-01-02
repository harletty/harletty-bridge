// SPDX-License-Identifier: Apache-2.0
use std::path::PathBuf;

use clap::{Args, Parser as ClapParser, Subcommand, ValueEnum};

/// The crate version, then what identifies the build: `git describe` (a bare
/// commit hash when the checkout had no tags), the decoder library's version
/// and the build time. What `--version` prints after the name, what the log
/// opens with, and `info --json`'s `build`.
pub const VERSION_INFO: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("VERGEN_GIT_DESCRIBE"),
    ", truehd library ",
    env!("TRUEHD_VERSION"),
    ") Built: ",
    env!("BUILD_TIMESTAMP")
);

#[derive(Debug, ClapParser)]
#[command(
    name       = env!("CARGO_PKG_NAME"),
    version    = VERSION_INFO,
    author     = env!("CARGO_PKG_AUTHORS"),
    about      = env!("CARGO_PKG_DESCRIPTION"),
    long_about = None,
)]
pub struct Cli {
    /// Set the log level
    #[arg(long, global = true, value_enum, default_value_t = LogLevel::Info)]
    pub loglevel: LogLevel,

    /// Treat warnings as fatal errors (fail on first warning).
    #[arg(long, global = true)]
    pub strict: bool,

    /// Log output format.
    #[arg(long, global = true, value_enum, default_value_t = LogFormat::Plain)]
    pub log_format: LogFormat,

    /// Show progress bars during operations.
    #[arg(long, global = true)]
    pub progress: bool,

    /// Input codec. Use `auto` to detect by the first stream start that validates (default).
    #[arg(long, global = true, value_enum, default_value_t = crate::codec_probe::Codec::Auto)]
    pub codec: crate::codec_probe::Codec,

    /// Local settings file, holding what belongs to this machine rather than
    /// to the input: today the key a stream's Evolution protection word is
    /// signed with. Defaults to `~/.config/harletty/config.yaml`; see
    /// `crate::settings`.
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Choose an operation to perform.
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Decode the specified TrueHD stream into PCM audio.
    Decode(DecodeArgs),

    /// Print stream information
    Info(InfoArgs),

    /// Print, as JSON, the version of the label taxonomy `info --json` and
    /// `decode` emit, and the binary's version.
    Taxonomy,
}

#[derive(Debug, Args)]
pub struct DecodeArgs {
    /// Input TrueHD bitstream (use "-" for stdin).
    #[arg(value_name = "INPUT")]
    pub input: PathBuf,

    /// Output path for audio and metadata files.
    #[arg(long, value_name = "PATH")]
    pub output_path: Option<PathBuf>,

    /// Audio format. Presentation 3 forces CAF and rejects f32le.
    #[arg(long, value_enum, default_value_t = AudioFormat::Caf)]
    pub format: AudioFormat,

    /// Write the audio as one mono 24-bit WAV per channel, `<PREFIX>_<n>.wav`
    /// with n from 0 in the order of the interleaved file (a master set's bed,
    /// then its objects), instead of one interleaved file. The `.atmos` and
    /// `.atmos.metadata` files are written as usual; the header still names
    /// the interleaved audio file, which is not written.
    #[arg(long, value_name = "PREFIX")]
    pub mono_prefix: Option<PathBuf>,

    /// Write every object-metadata payload of a TrueHD or E-AC-3 stream as it
    /// was sent, repeated ones included, with its position in the decoded
    /// audio: JSON Lines, described in docs/harletty-cli.md, "Metadata
    /// payloads". Works with or without --output-path.
    #[arg(long, value_name = "FILE")]
    pub metadata_payloads: Option<PathBuf>,

    /// Write into the --metadata-payloads file the gains of the dynamic range
    /// control of the stream as well, as it states them.
    #[arg(long, requires = "metadata_payloads")]
    pub dynamic_range: bool,

    /// Disable audio file output (metadata files are still generated when available).
    #[arg(long)]
    pub no_audio: bool,

    /// Measure the word length the decoded samples of a TrueHD presentation
    /// use, second by second, and print it as one line of JSON on stdout at
    /// the end. See docs/harletty-cli.md, "Bit depth".
    #[arg(long)]
    pub bit_depth: bool,

    /// Presentation index (0-3).
    #[arg(long, value_name = "INDEX", default_value_t = 3)]
    pub presentation: u8,

    /// Disable progress estimation
    #[arg(long)]
    pub no_estimate_progress: bool,

    /// Keep the bed to what an Atmos bed can hold. TrueHD: declare a 7.1.2
    /// bed. DTS:X and Auro-3D: the corner heights and wides leave the bed for
    /// static objects at their speaker positions.
    #[arg(long)]
    pub bed_conform: bool,

    /// Keep a DTS:X waveform whose bed fold the stream does not state in the
    /// bed, muted on its own channel, instead of estimating its fold from
    /// the bed and playing it at its position.
    #[arg(long)]
    pub no_fold_estimate: bool,

    /// Keep a DTS:X object the encoder rendered into the bed from its
    /// position (a record without reference rows) out of the recomputed
    /// fold: it is then estimated from the bed, or kept there muted with
    /// `--no-fold-estimate`.
    #[arg(long)]
    pub no_fold_render: bool,

    /// Specify warp mode when not present in metadata
    #[arg(long, value_enum)]
    pub warp_mode: Option<WarpMode>,

    /// Decode on this many threads, 0 for one per core. The stream is cut into
    /// runs decoded side by side, or for IAMF its packets are; the output is
    /// the same. With 1, and always with `--strict`, one thread decodes the
    /// stream in order.
    #[arg(long, value_name = "N", default_value_t = 1, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(0..=256))]
    pub threads: usize,
}

#[derive(Debug, Args)]
pub struct InfoArgs {
    /// Input TrueHD bitstream.
    #[arg(value_name = "INPUT")]
    pub input: PathBuf,

    /// Print every matrix the stream declares, as it is declared or changed.
    #[arg(long)]
    pub matrices: bool,

    /// Print each block's channel parameters: which channels say anything, and what.
    #[arg(long)]
    pub params: bool,

    /// Print every prediction filter as it is restated, taps scaled to real numbers.
    #[arg(long)]
    pub filters: bool,

    /// Total the block-level coding choices over the stream, per substream.
    #[arg(long)]
    pub stats: bool,

    /// Stop after this many access units.
    #[arg(long, value_name = "N")]
    pub units: Option<usize>,

    /// Print one JSON object instead of the report: codec, bed, the spatial
    /// presentation as `decode` labels it, and the taxonomy version those
    /// labels belong to. See docs/harletty-cli.md, "Machine-readable info".
    #[arg(long)]
    pub json: bool,

    /// Stop after about this many seconds of audio, whatever the codec. The
    /// DTS report already stops on its own within twenty seconds; TrueHD
    /// and E-AC-3 otherwise read the whole input.
    #[arg(long, value_name = "SECONDS")]
    pub max_seconds: Option<f64>,

    /// Add to the `truehd` block of `--json` the word length the samples use,
    /// second by second. It takes a decode of all that is read, of the
    /// highest presentation. See docs/harletty-cli.md, "Bit depth".
    #[arg(long, requires = "json")]
    pub bit_depth: bool,

    /// Do not check the stream's signature even when a key is configured.
    /// Checking one means parsing every access unit rather than the first
    /// few, which is most of what a bounded report costs; the report then
    /// says `unchecked`.
    #[arg(long)]
    pub no_signature: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum LogLevel {
    /// Disable logging output.
    Off,
    /// No output except errors.
    Error,
    /// Show warnings and errors.
    Warn,
    /// Show info, warnings and errors (default).
    Info,
    /// Show debug, info, warnings and errors.
    Debug,
    /// Show all log messages including trace.
    Trace,
}

impl LogLevel {
    /// Convert LogLevel to log::LevelFilter
    pub fn to_level_filter(self) -> log::LevelFilter {
        match self {
            LogLevel::Off => log::LevelFilter::Off,
            LogLevel::Error => log::LevelFilter::Error,
            LogLevel::Warn => log::LevelFilter::Warn,
            LogLevel::Info => log::LevelFilter::Info,
            LogLevel::Debug => log::LevelFilter::Debug,
            LogLevel::Trace => log::LevelFilter::Trace,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum LogFormat {
    /// Colorized human-readable text.
    Plain,
    /// Structured JSON per log record.
    Json,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq)]
pub enum AudioFormat {
    /// Core Audio Format.
    Caf,
    /// Raw PCM format (24-bit little-endian).
    Pcm,
    /// Interleaved raw 32-bit float, little-endian. TrueHD presentations 0-2
    /// only. Requires --output-path. Peaks can exceed unity.
    F32le,
    /// Wave64 format (.wav extension).
    W64,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum WarpMode {
    /// Direct render
    Normal,
    /// Direct render with room balance
    Warping,
    /// Dolby Pro Logic IIx
    #[value(name = "prologiciix")]
    ProLogicIIx,
    /// Standard (Lo/Ro)
    #[value(name = "loro")]
    LoRo,
}

impl From<WarpMode> for damf::WarpMode {
    fn from(warp_mode: WarpMode) -> Self {
        match warp_mode {
            WarpMode::Normal => Self::Normal,
            WarpMode::Warping => Self::Warping,
            WarpMode::ProLogicIIx => Self::ProLogicIIx,
            WarpMode::LoRo => Self::LoRo,
        }
    }
}
