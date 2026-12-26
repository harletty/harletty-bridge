// SPDX-License-Identifier: GPL-3.0-or-later

#![allow(
    clippy::collapsible_if,
    clippy::needless_range_loop,
    clippy::too_many_arguments
)]

use std::fmt;

use super::allocation::{
    AllocationState, BitAllocationParams, DeltaBitAllocationMode, DeltaBitAllocationState,
    LFE_END_MANTISSA, MantissaDecodeState, MantissaGroupState, grouped_exponent_count,
    sample_rate_index,
};
use super::bitstream::BitReader;
use super::carried::StateHasher;
use super::imdct::ImdctState;
use super::metadata::{
    JocPayload, MetadataParseState, ParsedEmdfPayloadData, parse_emdf_payload_body_with_state,
};
use super::pcm::CorePcmFrame;
use crate::BedChannel;
use std::hash::Hash;
use std::sync::atomic::{AtomicU8, Ordering};
use thiserror::Error;

const EAC3_BLOCKS: [u8; 4] = [1, 2, 3, 6];
const AC3_SAMPLE_RATES: [u32; 3] = [48_000, 44_100, 32_000];
const AC3_CHANNELS: [u8; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
const DEF_CPL_BNDSTRC: [bool; 18] = [
    false, false, false, false, false, false, false, false, true, false, true, true, false, true,
    true, true, true, true,
];
/// Most stereo rematrixing bands a block can carry (TS 102 366 Table 4.10).
const MAX_REMATRIX_BANDS: usize = 4;
const ECPL_SUBBAND_TAB: [usize; 23] = [
    13, 19, 25, 31, 37, 49, 61, 73, 85, 97, 109, 121, 133, 145, 157, 169, 181, 193, 205, 217, 229,
    241, 253,
];
const SPX_MAX_SUBBANDS: usize = 17;
/// Default spectral extension banding structure (TS 102 366 Table E.1.10),
/// indexed by sub-band. Applied at block 0 when the band structure is not
/// transmitted; persists across the frame otherwise.
const DEF_SPX_BNDSTRC: [bool; SPX_MAX_SUBBANDS] = [
    false, false, false, false, false, false, false, false, true, false, true, false, true, false,
    true, false, true,
];
const FRM_EXP_STRATEGIES: [[u8; 6]; 32] = [
    [1, 0, 0, 0, 0, 0],
    [1, 0, 0, 0, 0, 3],
    [1, 0, 0, 0, 2, 0],
    [1, 0, 0, 0, 3, 3],
    [2, 0, 0, 2, 0, 0],
    [2, 0, 0, 2, 0, 3],
    [2, 0, 0, 3, 2, 0],
    [2, 0, 0, 3, 3, 3],
    [2, 0, 1, 0, 0, 0],
    [2, 0, 2, 0, 0, 3],
    [2, 0, 2, 0, 2, 0],
    [2, 0, 2, 0, 3, 3],
    [2, 0, 3, 2, 0, 0],
    [2, 0, 3, 2, 0, 3],
    [2, 0, 3, 3, 2, 0],
    [2, 0, 3, 3, 3, 3],
    [3, 1, 0, 0, 0, 0],
    [3, 1, 0, 0, 0, 3],
    [3, 2, 0, 0, 2, 0],
    [3, 2, 0, 0, 3, 3],
    [3, 2, 0, 2, 0, 0],
    [3, 2, 0, 2, 0, 3],
    [3, 2, 0, 3, 2, 0],
    [3, 2, 0, 3, 3, 3],
    [3, 3, 1, 0, 0, 0],
    [3, 3, 2, 0, 0, 3],
    [3, 3, 2, 0, 2, 0],
    [3, 3, 2, 0, 3, 3],
    [3, 3, 3, 2, 0, 0],
    [3, 3, 3, 2, 0, 3],
    [3, 3, 3, 3, 2, 0],
    [3, 3, 3, 3, 3, 3],
];

const LOG_LEVEL_ERROR: u8 = 1;
const LOG_LEVEL_WARN: u8 = 2;
const LOG_LEVEL_INFO: u8 = 3;
const LOG_LEVEL_DEBUG: u8 = 4;
const LOG_LEVEL_TRACE: u8 = 5;

static AUX_LOG_LEVEL: AtomicU8 = AtomicU8::new(LOG_LEVEL_DEBUG);

const fn encode_log_level(level: log::Level) -> u8 {
    match level {
        log::Level::Error => LOG_LEVEL_ERROR,
        log::Level::Warn => LOG_LEVEL_WARN,
        log::Level::Info => LOG_LEVEL_INFO,
        log::Level::Debug => LOG_LEVEL_DEBUG,
        log::Level::Trace => LOG_LEVEL_TRACE,
    }
}

const fn decode_log_level(level: u8) -> log::Level {
    match level {
        LOG_LEVEL_ERROR => log::Level::Error,
        LOG_LEVEL_WARN => log::Level::Warn,
        LOG_LEVEL_INFO => log::Level::Info,
        LOG_LEVEL_TRACE => log::Level::Trace,
        _ => log::Level::Debug,
    }
}

pub(crate) fn set_aux_log_level(level: log::Level) {
    AUX_LOG_LEVEL.store(encode_log_level(level), Ordering::Relaxed);
}

fn aux_log_level() -> log::Level {
    decode_log_level(AUX_LOG_LEVEL.load(Ordering::Relaxed))
}

const AUX_LOG_TARGET: &str = "starmine_ad::eac3dec::aux";

fn emit_aux_debug(args: fmt::Arguments<'_>) {
    log::log!(target: AUX_LOG_TARGET, aux_log_level(), "{args}");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// E-AC-3 frame coding mode.
pub enum FrameType {
    LegacyAc3,
    Independent,
    Dependent,
    Ac3Convert,
}

impl fmt::Display for FrameType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameType::LegacyAc3 => f.write_str("legacy-ac3"),
            FrameType::Independent => f.write_str("independent"),
            FrameType::Dependent => f.write_str("dependent"),
            FrameType::Ac3Convert => f.write_str("ac3-convert"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Where the EMDF payloads were recovered from for this access unit.
pub enum EmdfSource {
    None,
    AuxData,
    FrameScanFallback,
}

impl fmt::Display for EmdfSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EmdfSource::None => f.write_str("none"),
            EmdfSource::AuxData => f.write_str("aux-data"),
            EmdfSource::FrameScanFallback => f.write_str("frame-scan"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Outcome of the auxiliary-data extraction path.
pub enum AuxParseStatus {
    Disabled,
    Extracted,
    SyncAnchoredRecovery,
    NoBlockStartInfo,
    UnsupportedSyntax,
    SyntaxMismatch,
}

impl fmt::Display for AuxParseStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuxParseStatus::Disabled => f.write_str("disabled"),
            AuxParseStatus::Extracted => f.write_str("extracted"),
            AuxParseStatus::SyncAnchoredRecovery => f.write_str("sync-anchored"),
            AuxParseStatus::NoBlockStartInfo => f.write_str("no-blkstart"),
            AuxParseStatus::UnsupportedSyntax => f.write_str("unsupported"),
            AuxParseStatus::SyntaxMismatch => f.write_str("syntax-mismatch"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpStrategy {
    Reuse,
    D15,
    D25,
    D45,
}

impl ExpStrategy {
    fn from_bits(bits: u32) -> Result<Self, ParseError> {
        match bits {
            0 => Ok(Self::Reuse),
            1 => Ok(Self::D15),
            2 => Ok(Self::D25),
            3 => Ok(Self::D45),
            _ => Err(ParseError::InvalidHeader("expstr")),
        }
    }

    fn from_frame_code(code: u8, block: usize) -> Result<Self, ParseError> {
        FRM_EXP_STRATEGIES
            .get(code as usize)
            .and_then(|row| row.get(block))
            .copied()
            .ok_or(ParseError::InvalidHeader("frm-expstr"))
            .and_then(|value| Self::from_bits(value as u32))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
/// Parse errors returned by the low-level access-unit inspection and decode helpers.
pub enum ParseError {
    #[error("short-packet")]
    ShortPacket,
    #[error("bad-syncword")]
    BadSyncword,
    #[error("not-eac3")]
    NotEac3,
    #[error("invalid-header:{0}")]
    InvalidHeader(&'static str),
    #[error("unsupported-feature:{0}")]
    UnsupportedFeature(&'static str),
    #[error("truncated-frame expected={expected} available={available}")]
    TruncatedFrame { expected: usize, available: usize },
    #[error("trailing-data expected={expected} provided={provided}")]
    TrailingData { expected: usize, provided: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Lightweight description of one EMDF payload inside an access unit.
pub struct PayloadInfo {
    pub emdf_block_index: usize,
    pub payload_id: u8,
    pub payload_size_bytes: usize,
    pub sample_offset: Option<u16>,
}

impl PayloadInfo {
    /// Human-readable payload kind derived from `payload_id`.
    pub fn payload_name(&self) -> &'static str {
        payload_name(self.payload_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// One recovered skip-field payload.
pub struct SkipFieldInfo {
    pub block_index: Option<usize>,
    pub bit_offset: usize,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
/// Parsed EMDF payload plus its raw bytes.
pub struct EmdfPayloadInfo {
    pub info: PayloadInfo,
    pub bytes: Vec<u8>,
    pub parsed: ParsedEmdfPayloadData,
    pub parse_error: Option<ParseError>,
}

impl EmdfPayloadInfo {
    /// Human-readable payload kind derived from [`PayloadInfo::payload_id`].
    pub fn payload_name(&self) -> &'static str {
        self.info.payload_name()
    }

    /// Short one-line summary suitable for logs and debugging output.
    pub fn short_summary(&self) -> Option<String> {
        self.parsed.short_summary()
    }
}

#[derive(Debug, Clone, PartialEq)]
/// One EMDF block recovered from the frame or auxiliary data.
pub struct EmdfBlockInfo {
    pub sync_offset: usize,
    pub payloads: Vec<EmdfPayloadInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransientProcessorInfo {
    pub location: u16,
    pub length: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioFrameInfo {
    pub exponent_strategies_embedded: bool,
    pub adaptive_hybrid_transform_enabled: bool,
    /// Whether the coupling channel carries its mantissas as an AHT payload in
    /// block 0 (`chahtinu` for the coupling channel).
    pub coupling_uses_aht: bool,
    /// Per fullband channel `chahtinu` flag.
    pub channel_uses_aht: Vec<bool>,
    /// `chahtinu` flag for the LFE channel.
    pub lfe_uses_aht: bool,
    pub snr_offset_strategy: u8,
    pub transient_processing_enabled: bool,
    pub block_switching_enabled: bool,
    pub dithering_enabled: bool,
    pub bit_allocation_mode_enabled: bool,
    pub frame_gain_syntax_enabled: bool,
    pub delta_bit_allocation_enabled: bool,
    pub skip_field_syntax_enabled: bool,
    pub spectral_extension_attenuation_enabled: bool,
    pub coupling_strategy_updates: Vec<bool>,
    pub coupling_in_use: Vec<bool>,
    pub coupling_exponent_strategy: Vec<Option<ExpStrategy>>,
    pub channel_exponent_strategy: Vec<Vec<ExpStrategy>>,
    pub lfe_exponent_strategy: Vec<bool>,
    pub converter_exponent_strategy_present: bool,
    pub converter_exponent_strategy: Vec<u8>,
    pub frame_csnr_offset: Option<u8>,
    pub frame_fsnr_offset: Option<u8>,
    pub transient_processors: Vec<Option<TransientProcessorInfo>>,
    pub spectral_extension_attenuation: Vec<Option<u8>>,
    pub block_start_info_present: bool,
    pub block_start_info_bit_len: usize,
    pub block_payload_start_bit_offset: usize,
}

impl AudioFrameInfo {
    /// Make `self` a copy of `source`, reusing `self`'s vectors: the decoder
    /// copies each frame's fields into the one it updates block by block.
    /// `source` is destructured, so a field added to the struct and not here
    /// does not compile.
    fn copy_from(&mut self, source: &Self) {
        let Self {
            exponent_strategies_embedded,
            adaptive_hybrid_transform_enabled,
            coupling_uses_aht,
            channel_uses_aht,
            lfe_uses_aht,
            snr_offset_strategy,
            transient_processing_enabled,
            block_switching_enabled,
            dithering_enabled,
            bit_allocation_mode_enabled,
            frame_gain_syntax_enabled,
            delta_bit_allocation_enabled,
            skip_field_syntax_enabled,
            spectral_extension_attenuation_enabled,
            coupling_strategy_updates,
            coupling_in_use,
            coupling_exponent_strategy,
            channel_exponent_strategy,
            lfe_exponent_strategy,
            converter_exponent_strategy_present,
            converter_exponent_strategy,
            frame_csnr_offset,
            frame_fsnr_offset,
            transient_processors,
            spectral_extension_attenuation,
            block_start_info_present,
            block_start_info_bit_len,
            block_payload_start_bit_offset,
        } = source;
        self.exponent_strategies_embedded = *exponent_strategies_embedded;
        self.adaptive_hybrid_transform_enabled = *adaptive_hybrid_transform_enabled;
        self.coupling_uses_aht = *coupling_uses_aht;
        self.channel_uses_aht.clone_from(channel_uses_aht);
        self.lfe_uses_aht = *lfe_uses_aht;
        self.snr_offset_strategy = *snr_offset_strategy;
        self.transient_processing_enabled = *transient_processing_enabled;
        self.block_switching_enabled = *block_switching_enabled;
        self.dithering_enabled = *dithering_enabled;
        self.bit_allocation_mode_enabled = *bit_allocation_mode_enabled;
        self.frame_gain_syntax_enabled = *frame_gain_syntax_enabled;
        self.delta_bit_allocation_enabled = *delta_bit_allocation_enabled;
        self.skip_field_syntax_enabled = *skip_field_syntax_enabled;
        self.spectral_extension_attenuation_enabled = *spectral_extension_attenuation_enabled;
        self.coupling_strategy_updates
            .clone_from(coupling_strategy_updates);
        self.coupling_in_use.clone_from(coupling_in_use);
        self.coupling_exponent_strategy
            .clone_from(coupling_exponent_strategy);
        self.channel_exponent_strategy
            .clone_from(channel_exponent_strategy);
        self.lfe_exponent_strategy.clone_from(lfe_exponent_strategy);
        self.converter_exponent_strategy_present = *converter_exponent_strategy_present;
        self.converter_exponent_strategy
            .clone_from(converter_exponent_strategy);
        self.frame_csnr_offset = *frame_csnr_offset;
        self.frame_fsnr_offset = *frame_fsnr_offset;
        self.transient_processors.clone_from(transient_processors);
        self.spectral_extension_attenuation
            .clone_from(spectral_extension_attenuation);
        self.block_start_info_present = *block_start_info_present;
        self.block_start_info_bit_len = *block_start_info_bit_len;
        self.block_payload_start_bit_offset = *block_payload_start_bit_offset;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BlockDrcInfo {
    pub dynamic_range_exists: [bool; 2],
    pub dynamic_range_word: [u8; 2],
}

#[derive(Debug, Clone, PartialEq)]
/// Parsed summary for one complete E-AC-3 access unit.
///
/// The struct keeps both header-level information and any recovered EMDF payloads so callers can
/// choose how deep they want to inspect the frame before moving on to PCM decoding.
pub struct AccessUnitInfo {
    pub frame_size: usize,
    pub bitstream_id: u8,
    pub frame_type: FrameType,
    pub substreamid: u8,
    pub sample_rate: u32,
    pub num_blocks: u8,
    pub channel_mode: u8,
    pub channels: u8,
    pub fullband_channels: u8,
    pub lfe_on: bool,
    /// Dependent-substream custom channel map (16-bit `chanmap`), when present
    /// (`strmtyp == dependent` and `chanmape == 1`). Identifies the extra
    /// speaker positions this dependent substream carries (e.g. the back
    /// surrounds for a 7.1 extension). `None` for independent / AC-3 frames.
    pub dependent_channel_map: Option<u16>,
    pub dialogue_normalization: [i8; 2],
    pub heavy_compression_exists: [bool; 2],
    pub heavy_compression_word: [u8; 2],
    pub addbsi_present: bool,
    pub extension_type_a: bool,
    pub complexity_index_type_a: u8,
    pub mixing_metadata_present: bool,
    pub informational_metadata_present: bool,
    pub addbsi_bytes: Vec<u8>,
    pub body_start_bit_offset: usize,
    pub audio_frame: AudioFrameInfo,
    pub block_drc: Vec<BlockDrcInfo>,
    pub skip_fields: Vec<SkipFieldInfo>,
    pub trailing_aux_data: Vec<u8>,
    pub aux_data: Vec<u8>,
    pub aux_parse_status: AuxParseStatus,
    pub emdf_source: EmdfSource,
    pub emdf_blocks: Vec<EmdfBlockInfo>,
    pub emdf_block_count: usize,
    pub first_emdf_sync_offset: Option<usize>,
}

impl AccessUnitInfo {
    /// Iterate over all EMDF payloads in block order.
    pub fn payloads(&self) -> impl Iterator<Item = &EmdfPayloadInfo> {
        self.emdf_blocks
            .iter()
            .flat_map(|block| block.payloads.iter())
    }

    /// Number of EMDF payloads that failed to parse after their bytes were recovered.
    pub fn payload_parse_error_count(&self) -> usize {
        self.payloads()
            .filter(|payload| payload.parse_error.is_some())
            .count()
    }

    /// Number of JOC payloads present in this access unit.
    pub fn joc_payload_count(&self) -> usize {
        self.payloads()
            .filter(|payload| payload.info.payload_id == 14)
            .count()
    }

    /// First JOC payload parsed out of this access unit, if any.
    ///
    /// The payload is decoded during inspection, so callers that only need the
    /// header it declares — the downmix configuration, the object count — can
    /// read it here instead of parsing the access unit again.
    pub fn first_joc_payload(&self) -> Option<&JocPayload> {
        self.payloads().find_map(|payload| match &payload.parsed {
            ParsedEmdfPayloadData::Joc(joc) => Some(joc),
            _ => None,
        })
    }

    /// Number of OAMD payloads present in this access unit.
    pub fn oamd_payload_count(&self) -> usize {
        self.payloads()
            .filter(|payload| payload.info.payload_id == 11)
            .count()
    }

    /// Total recovered skip-field bytes across all blocks.
    pub fn skip_field_bytes_len(&self) -> usize {
        self.skip_fields.iter().map(|field| field.bytes.len()).sum()
    }

    /// Compact text summary intended for logs and offline comparison tools.
    pub fn summary(&self) -> String {
        let coupling_blocks = self
            .audio_frame
            .coupling_in_use
            .iter()
            .filter(|in_use| **in_use)
            .count();

        let mut out = format!(
            "frame={} bsid={} type={} ssid={} sr={} blocks={} acmod={} ch={} lfe={} addbsi={} extA={} complexity={} body={}bit block0={}bit expmode={} skipfield={} cpl={}/{} aux={}B skip={}B/{}blk auxparse={} emdfsrc={} emdf={} payloads={} joc={} oamd={}",
            self.frame_size,
            self.bitstream_id,
            self.frame_type,
            self.substreamid,
            self.sample_rate,
            self.num_blocks,
            self.channel_mode,
            self.channels,
            if self.lfe_on { 1 } else { 0 },
            if self.addbsi_present { 1 } else { 0 },
            if self.extension_type_a { 1 } else { 0 },
            self.complexity_index_type_a,
            self.body_start_bit_offset,
            self.audio_frame.block_payload_start_bit_offset,
            if self.audio_frame.exponent_strategies_embedded {
                "per-block"
            } else {
                "frame-code"
            },
            if self.audio_frame.skip_field_syntax_enabled {
                1
            } else {
                0
            },
            coupling_blocks,
            self.num_blocks,
            self.aux_data.len(),
            self.skip_field_bytes_len(),
            self.skip_fields.len(),
            self.aux_parse_status,
            self.emdf_source,
            self.emdf_block_count,
            self.payloads().count(),
            self.joc_payload_count(),
            self.oamd_payload_count(),
        );

        let parse_error_count = self.payload_parse_error_count();
        if parse_error_count != 0 {
            out.push_str(&format!(" emdferr={parse_error_count}"));
        }

        if let Some(first_sync) = self.first_emdf_sync_offset {
            out.push_str(&format!(" first_sync={first_sync}"));
        }
        let mut payloads = self.payloads().peekable();
        if payloads.peek().is_some() {
            out.push_str(" payloads=[");
            for (index, payload) in payloads.enumerate() {
                if index != 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{}/{}:{}B",
                    payload.info.payload_id,
                    payload.payload_name(),
                    payload.info.payload_size_bytes
                ));
                if let Some(sample_offset) = payload.info.sample_offset {
                    out.push_str(&format!("@{sample_offset}"));
                }
                if let Some(summary) = payload.short_summary() {
                    out.push('{');
                    out.push_str(&summary);
                    out.push('}');
                }
                if let Some(err) = &payload.parse_error {
                    out.push('!');
                    out.push_str(&err.to_string());
                }
            }
            out.push(']');
        }
        out
    }
}

struct ParsedAudioFrame {
    info: AudioFrameInfo,
    block_start_bit_offsets: Option<Vec<usize>>,
}

/// Each fullband channel's end mantissa for one block. `acmod` allows at
/// most five fullband channels, so this lives on the stack.
struct BlockAllocationInfo {
    end_mantissas: [usize; MAX_FULLBAND_CHANNELS],
    channels: usize,
}

impl BlockAllocationInfo {
    fn new(end_mantissas: &[usize]) -> Self {
        let mut stored = [0; MAX_FULLBAND_CHANNELS];
        stored[..end_mantissas.len()].copy_from_slice(end_mantissas);
        Self {
            end_mantissas: stored,
            channels: end_mantissas.len(),
        }
    }

    fn channel_end_mantissas(&self) -> &[usize] {
        &self.end_mantissas[..self.channels]
    }
}

/// The most fullband channels an `acmod` describes (3/2).
const MAX_FULLBAND_CHANNELS: usize = 5;

#[derive(Debug, Default)]
struct TrailingAuxDataInfo {
    start_bit_offset: usize,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct BlockSyntaxState {
    /// AHT pre-mantissas decoded from block 0, indexed `[channel][bin][block]`
    /// for fullband channels plus dedicated buffers for the coupling and LFE
    /// channels. Empty until the stream actually uses AHT; sized once and
    /// reused afterwards.
    aht_channel_pre_mantissas: Vec<Vec<[i32; 6]>>,
    aht_coupling_pre_mantissas: Vec<[i32; 6]>,
    aht_lfe_pre_mantissas: Vec<[i32; 6]>,
    /// The transform coefficients of the block being decoded, kept between
    /// blocks so no block starts by zeroing them (every decoder writes its
    /// whole target). Taken out for the length of a block; a clone of the
    /// state starts without it.
    coefficients: CoefficientScratch,
    bit_allocation_params: BitAllocationParams,
    /// Per-channel end mantissa, refreshed only when a channel transmits new
    /// exponents and reused across `Reuse` blocks (FFmpeg `end_freq`).
    channel_end_mantissas: Vec<usize>,
    coupling_allocation: AllocationState,
    coupling_coordinates: Vec<[f32; DEF_CPL_BNDSTRC.len()]>,
    coupling_delta_bit_allocation: DeltaBitAllocationState,
    channel_allocations: Vec<AllocationState>,
    channel_delta_bit_allocation: Vec<DeltaBitAllocationState>,
    cpl_fast_leak: i32,
    cpl_fgain_code: u8,
    cpl_fsnr_offset: i32,
    cpl_slow_leak: i32,
    channel_fgain_codes: Vec<u8>,
    channel_fsnr_offsets: Vec<i32>,
    chbwcod: Vec<u8>,
    chincpl: Vec<bool>,
    chinspx: Vec<bool>,
    csnr_offset: i32,
    cplbegf: usize,
    cpl_band_struct: [bool; DEF_CPL_BNDSTRC.len()],
    cplendf: usize,
    ecplinu: bool,
    first_cpl_coords: Vec<bool>,
    first_cpl_leak: bool,
    first_spx_coords: Vec<bool>,
    lfe_allocation: Option<AllocationState>,
    lfe_fgain_code: u8,
    lfe_fsnr_offset: i32,
    ncplbnd: usize,
    ncplsubnd: usize,
    phsflginu: bool,
    /// Stereo rematrixing (2/0 mode only): number of active rematrixing bands
    /// and the per-band flags. Persist across blocks (reused when a block omits
    /// the strategy); re-established by block 0 of every frame.
    num_rematrixing_bands: usize,
    rematrixing_flags: [bool; MAX_REMATRIX_BANDS],
    sample_rate_index: usize,
    spxbegf: usize,
    spx_begin_subbnd: usize,
    spx_end_subbnd: usize,
    spx_in_use: bool,
    nspxbnds: usize,
    /// Persistent SPX banding structure (`spxbndstrc[]`), indexed by
    /// absolute sub-band.
    spx_band_struct: [bool; SPX_MAX_SUBBANDS],
    /// Bin count of each SPX band, derived from the banding structure.
    spx_band_sizes: Vec<usize>,
    /// First bin of the copy region the extension is synthesized from.
    spx_dst_start_freq: usize,
    /// One past the last extension bin (used for the noise-blend ratio).
    spx_dst_end_freq: usize,
    /// Per-channel, per-band signal scale: SPX coordinate times the signal
    /// blending factor. The matching noise term is deliberately not modeled
    /// (this decoder never injects dither noise).
    spx_signal_blend: Vec<Vec<f32>>,
}

/// One block's transform coefficients: a fullband channel's (two in 2/0
/// mode, where rematrixing needs both before either is transformed; the LFE
/// takes the first once the fullband channels are done) and the coupling
/// channel's.
#[derive(Debug, Default)]
struct CoefficientScratch(Option<Box<BlockCoefficients>>);

#[derive(Debug)]
struct BlockCoefficients {
    channel: [[f32; 256]; 2],
    coupling: [f32; 256],
}

impl CoefficientScratch {
    /// The buffers, allocated the first time they are asked for. Their
    /// content is whatever the last block left: a decoder writes all of its
    /// target before anything reads it.
    fn take(&mut self) -> Box<BlockCoefficients> {
        self.0.take().unwrap_or_else(|| {
            Box::new(BlockCoefficients {
                channel: [[0.0; 256]; 2],
                coupling: [0.0; 256],
            })
        })
    }

    fn put_back(&mut self, coefficients: Box<BlockCoefficients>) {
        self.0 = Some(coefficients);
    }
}

impl Clone for CoefficientScratch {
    fn clone(&self) -> Self {
        Self(None)
    }
}

impl BlockSyntaxState {
    fn new(fullband_channels: usize, lfe_on: bool, sample_rate_index: usize) -> Self {
        Self {
            aht_channel_pre_mantissas: vec![Vec::new(); fullband_channels],
            aht_coupling_pre_mantissas: Vec::new(),
            aht_lfe_pre_mantissas: Vec::new(),
            coefficients: CoefficientScratch::default(),
            bit_allocation_params: BitAllocationParams::default(),
            channel_end_mantissas: vec![0; fullband_channels],
            coupling_allocation: AllocationState::new(),
            coupling_coordinates: vec![[0.0; DEF_CPL_BNDSTRC.len()]; fullband_channels],
            coupling_delta_bit_allocation: DeltaBitAllocationState::default(),
            channel_allocations: (0..fullband_channels)
                .map(|_| AllocationState::new())
                .collect(),
            channel_delta_bit_allocation: (0..fullband_channels)
                .map(|_| DeltaBitAllocationState::default())
                .collect(),
            cpl_fast_leak: 0,
            cpl_fgain_code: 4,
            cpl_fsnr_offset: 0,
            cpl_slow_leak: 0,
            channel_fgain_codes: vec![4; fullband_channels],
            channel_fsnr_offsets: vec![0; fullband_channels],
            chbwcod: vec![0; fullband_channels],
            chincpl: vec![false; fullband_channels],
            chinspx: vec![false; fullband_channels],
            csnr_offset: 0,
            cplbegf: 0,
            cpl_band_struct: DEF_CPL_BNDSTRC,
            cplendf: 0,
            ecplinu: false,
            first_cpl_coords: vec![true; fullband_channels],
            first_cpl_leak: true,
            first_spx_coords: vec![true; fullband_channels],
            lfe_allocation: lfe_on.then(AllocationState::new),
            lfe_fgain_code: 4,
            lfe_fsnr_offset: 0,
            ncplbnd: 0,
            ncplsubnd: 0,
            phsflginu: false,
            num_rematrixing_bands: 0,
            rematrixing_flags: [false; MAX_REMATRIX_BANDS],
            sample_rate_index,
            spxbegf: 0,
            spx_begin_subbnd: 0,
            spx_end_subbnd: 0,
            spx_in_use: false,
            nspxbnds: 0,
            spx_band_struct: DEF_SPX_BNDSTRC,
            spx_band_sizes: Vec::new(),
            spx_dst_start_freq: 0,
            spx_dst_end_freq: 0,
            spx_signal_blend: Vec::new(),
        }
    }

    /// Feed `state` what a frame may read before it writes it.
    ///
    /// Mostly each frame's first block says everything again, but some of it
    /// a block may leave as it was, and then the value is that of an earlier
    /// frame, whatever the standard has it start from: the bit allocation
    /// parameters, SNR offsets and delta segments, the exponents, the banding
    /// structures and the coupling coordinates.
    fn hash_carried(&self, state: &mut StateHasher) {
        // Every field is named, so that a new one is sorted too.
        let Self {
            // Read from the first block of the frame that uses them.
            aht_channel_pre_mantissas: _,
            aht_coupling_pre_mantissas: _,
            aht_lfe_pre_mantissas: _,
            // Written whole before they are read.
            coefficients: _,
            bit_allocation_params,
            channel_end_mantissas,
            coupling_allocation,
            coupling_coordinates,
            coupling_delta_bit_allocation,
            channel_allocations,
            channel_delta_bit_allocation,
            cpl_fast_leak,
            cpl_fgain_code,
            cpl_fsnr_offset,
            cpl_slow_leak,
            channel_fgain_codes,
            channel_fsnr_offsets,
            chbwcod,
            chincpl,
            chinspx,
            csnr_offset,
            cplbegf,
            cpl_band_struct,
            cplendf,
            ecplinu,
            // Set at the start of every frame.
            first_cpl_coords: _,
            first_cpl_leak: _,
            first_spx_coords: _,
            lfe_allocation,
            lfe_fgain_code,
            lfe_fsnr_offset,
            ncplbnd,
            ncplsubnd,
            phsflginu,
            num_rematrixing_bands,
            rematrixing_flags,
            sample_rate_index,
            spxbegf,
            spx_begin_subbnd,
            spx_end_subbnd,
            spx_in_use,
            nspxbnds,
            spx_band_struct,
            spx_band_sizes,
            spx_dst_start_freq,
            spx_dst_end_freq,
            spx_signal_blend,
        } = self;

        bit_allocation_params.hash(state);
        (csnr_offset, channel_fsnr_offsets, channel_fgain_codes).hash(state);
        (lfe_fsnr_offset, lfe_fgain_code).hash(state);
        (cpl_fsnr_offset, cpl_fgain_code).hash(state);
        (cpl_fast_leak, cpl_slow_leak).hash(state);
        (coupling_delta_bit_allocation, channel_delta_bit_allocation).hash(state);
        (chincpl, ecplinu, cplbegf, cplendf, ncplbnd, ncplsubnd).hash(state);
        (phsflginu, cpl_band_struct, sample_rate_index).hash(state);
        // The flags past the band count are those of an earlier strategy:
        // one that has more bands sends all of its flags.
        rematrixing_flags[..*num_rematrixing_bands].hash(state);
        (chinspx, spx_in_use, spxbegf, spx_begin_subbnd).hash(state);
        (spx_end_subbnd, nspxbnds, spx_band_struct, spx_band_sizes).hash(state);
        (spx_dst_start_freq, spx_dst_end_freq).hash(state);
        // A channel that enters spectral extension sends its coordinates.
        for (blend, _) in spx_signal_blend.iter().zip(chinspx).filter(|(_, on)| **on) {
            state.samples(blend);
        }
        for coordinates in coupling_coordinates {
            state.samples(coordinates);
        }
        // A channel without new exponents keeps its end mantissa with them.
        channel_end_mantissas.hash(state);
        for (allocation, &end) in channel_allocations.iter().zip(channel_end_mantissas) {
            allocation.hash_carried(0..end, state);
        }
        if let Some(lfe) = lfe_allocation {
            lfe.hash_carried(0..LFE_END_MANTISSA, state);
        }
        // The range of the coupling channel is the next frame's to say.
        coupling_allocation.hash_carried(37..253, state);
        // A bandwidth code is read by the block that uses it. Past that only
        // the block walk's debug trace shows it.
        if log::log_enabled!(target: AUX_LOG_TARGET, aux_log_level()) {
            chbwcod.hash(state);
        }
    }

    fn clear_spx(&mut self) {
        self.spx_in_use = false;
        self.nspxbnds = 0;
        self.spx_begin_subbnd = 0;
        self.spx_end_subbnd = 0;
        self.spxbegf = 0;
        self.spx_band_sizes.clear();
        self.spx_dst_start_freq = 0;
        self.spx_dst_end_freq = 0;
        self.spx_signal_blend.clear();
        for in_use in &mut self.chinspx {
            *in_use = false;
        }
        for first in &mut self.first_spx_coords {
            *first = true;
        }
    }

    fn clear_coupling(&mut self) {
        self.ecplinu = false;
        self.cplbegf = 0;
        self.cplendf = 0;
        self.cpl_fast_leak = 0;
        self.cpl_fgain_code = 4;
        self.cpl_fsnr_offset = 0;
        self.cpl_slow_leak = 0;
        self.phsflginu = false;
        self.ncplbnd = 0;
        self.ncplsubnd = 0;
        self.coupling_delta_bit_allocation = DeltaBitAllocationState::default();
        self.coupling_allocation.clear_bap();
        for in_use in &mut self.chincpl {
            *in_use = false;
        }
        for first in &mut self.first_cpl_coords {
            *first = true;
        }
        self.first_cpl_leak = true;
    }
}

#[derive(Debug, Default)]
pub(crate) struct AuxDataDecodeState {
    fullband_channels: usize,
    lfe_on: bool,
    sample_rate_index: Option<usize>,
    block_syntax: Option<BlockSyntaxState>,
}

/// Feed `state` the configuration a decode state was set up for, and its
/// block syntax.
fn hash_configured(
    configured: (usize, bool, Option<usize>),
    block_syntax: &Option<BlockSyntaxState>,
    state: &mut StateHasher,
) {
    (configured, block_syntax.is_some()).hash(state);
    if let Some(syntax) = block_syntax {
        syntax.hash_carried(state);
    }
}

impl AuxDataDecodeState {
    pub(crate) fn hash_carried(&self, state: &mut StateHasher) {
        let configured = (self.fullband_channels, self.lfe_on, self.sample_rate_index);
        hash_configured(configured, &self.block_syntax, state);
    }

    pub(crate) fn reset(&mut self) {
        self.fullband_channels = 0;
        self.lfe_on = false;
        self.sample_rate_index = None;
        self.block_syntax = None;
    }

    fn prepare_block_syntax(
        &mut self,
        fullband_channels: usize,
        lfe_on: bool,
        sample_rate_index: usize,
    ) -> BlockSyntaxState {
        let needs_reset = self.sample_rate_index != Some(sample_rate_index)
            || self.fullband_channels != fullband_channels
            || self.lfe_on != lfe_on
            || self.block_syntax.is_none();
        if needs_reset {
            self.fullband_channels = fullband_channels;
            self.lfe_on = lfe_on;
            self.sample_rate_index = Some(sample_rate_index);
            self.block_syntax = Some(BlockSyntaxState::new(
                fullband_channels,
                lfe_on,
                sample_rate_index,
            ));
        }
        self.block_syntax
            .clone()
            .unwrap_or_else(|| BlockSyntaxState::new(fullband_channels, lfe_on, sample_rate_index))
    }

    fn commit_block_syntax(&mut self, state: BlockSyntaxState) {
        self.block_syntax = Some(state);
    }
}

#[derive(Debug, Default)]
pub(crate) struct CoreDecodeState {
    fullband_channels: usize,
    lfe_on: bool,
    sample_rate_index: Option<usize>,
    block_syntax: Option<BlockSyntaxState>,
    imdct: Vec<ImdctState>,
    lfe_imdct: Option<ImdctState>,
    /// The frame's audio frame fields, which the block loop updates as it
    /// goes; kept between frames only so its vectors are reused.
    audio_frame: Option<AudioFrameInfo>,
}

impl CoreDecodeState {
    /// `audio_frame` is left out: every frame starts by writing its own.
    pub(crate) fn hash_carried(&self, state: &mut StateHasher) {
        let configured = (self.fullband_channels, self.lfe_on, self.sample_rate_index);
        hash_configured(configured, &self.block_syntax, state);
        for imdct in self.imdct.iter().chain(&self.lfe_imdct) {
            imdct.hash_carried(state);
        }
    }

    pub(crate) fn reset(&mut self) {
        self.fullband_channels = 0;
        self.lfe_on = false;
        self.sample_rate_index = None;
        self.block_syntax = None;
        self.imdct.clear();
        self.lfe_imdct = None;
    }

    /// Snapshot of `state.spx_in_use` at the end of the most recently
    /// decoded block. Used by tools (e.g. `spx_probe`) to detect whether
    /// a stream actually exercises Spectral Extension.
    pub(crate) fn spx_in_use_snapshot(&self) -> bool {
        self.block_syntax
            .as_ref()
            .map(|b| b.spx_in_use)
            .unwrap_or(false)
    }

    /// Snapshot of `state.chinspx[ch]` at the end of the most recently
    /// decoded block. Empty slice if no block has been decoded yet.
    pub(crate) fn chinspx_snapshot(&self) -> &[bool] {
        self.block_syntax
            .as_ref()
            .map(|b| b.chinspx.as_slice())
            .unwrap_or(&[])
    }

    /// Snapshot of the stereo rematrixing flags (`rematflg[rbnd]`, one per
    /// active rematrixing band) at the end of the most recently decoded
    /// block. Empty outside 2/0 mode or before the first frame.
    pub(crate) fn rematrixing_flags_snapshot(&self) -> &[bool] {
        self.block_syntax
            .as_ref()
            .map(|b| {
                let bands = b.num_rematrixing_bands.min(b.rematrixing_flags.len());
                &b.rematrixing_flags[..bands]
            })
            .unwrap_or(&[])
    }

    fn reconfigure(&mut self, fullband_channels: usize, lfe_on: bool, sample_rate_index: usize) {
        let needs_reset = self.sample_rate_index != Some(sample_rate_index)
            || self.fullband_channels != fullband_channels
            || self.lfe_on != lfe_on
            || self.block_syntax.is_none();
        if needs_reset {
            self.fullband_channels = fullband_channels;
            self.lfe_on = lfe_on;
            self.sample_rate_index = Some(sample_rate_index);
            self.block_syntax = Some(BlockSyntaxState::new(
                fullband_channels,
                lfe_on,
                sample_rate_index,
            ));
            self.imdct = (0..fullband_channels).map(|_| ImdctState::new()).collect();
            self.lfe_imdct = lfe_on.then(ImdctState::new);
        }
    }
}

/// Parse one complete access unit without keeping any cross-frame state.
///
/// Use this helper for one-off inspection, tests, or tools that already manage stream boundaries
/// externally. Stateful callers should prefer [`crate::Decoder`].
pub fn inspect_access_unit(data: &[u8]) -> Result<AccessUnitInfo, ParseError> {
    let mut metadata_state = MetadataParseState::default();
    inspect_access_unit_with_metadata_state(data, &mut metadata_state, None)
}

/// Parse one complete legacy AC-3 access unit.
///
/// This path is intentionally narrow: it exposes the core PCM syntax needed by
/// E-AC-3 dependent/JOC streams that carry their 5.1 core as a legacy AC-3
/// syncframe.  Metadata/aux payload recovery remains E-AC-3 only.
pub fn inspect_legacy_ac3_access_unit(data: &[u8]) -> Result<AccessUnitInfo, ParseError> {
    if data.len() < 7 {
        return Err(ParseError::ShortPacket);
    }

    let mut reader = BitReader::new(data);
    let sync = reader.read_bits(16).ok_or(ParseError::ShortPacket)?;
    if sync != 0x0B77 {
        return Err(ParseError::BadSyncword);
    }

    reader.skip_bits(16).ok_or(ParseError::ShortPacket)?; // crc1
    let fscod = reader.read_bits(2).ok_or(ParseError::ShortPacket)? as u8;
    let frmsizecod = reader.read_bits(6).ok_or(ParseError::ShortPacket)? as u8;
    let sample_rate = *AC3_SAMPLE_RATES
        .get(usize::from(fscod))
        .ok_or(ParseError::InvalidHeader("sample-rate"))?;
    let frame_size = legacy_ac3_frame_size(fscod, frmsizecod)?;
    if data.len() < frame_size {
        return Err(ParseError::TruncatedFrame {
            expected: frame_size,
            available: data.len(),
        });
    }

    let frame = &data[..frame_size];
    let mut reader = BitReader::with_offset(frame, 40);
    let bitstream_id = reader.read_bits(5).ok_or(ParseError::ShortPacket)? as u8;
    if bitstream_id > 10 {
        return Err(ParseError::InvalidHeader("legacy-bsid"));
    }
    let substreamid = reader.read_bits(3).ok_or(ParseError::ShortPacket)? as u8; // bsmod
    let channel_mode = reader.read_bits(3).ok_or(ParseError::ShortPacket)? as u8;
    if (channel_mode & 0x01) != 0 && channel_mode != 1 {
        reader.skip_bits(2).ok_or(ParseError::ShortPacket)?; // cmixlev
    }
    if (channel_mode & 0x04) != 0 {
        reader.skip_bits(2).ok_or(ParseError::ShortPacket)?; // surmixlev
    }
    if channel_mode == 2 {
        reader.skip_bits(2).ok_or(ParseError::ShortPacket)?; // dsurmod
    }
    let lfe_on = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    let fullband_channels = AC3_CHANNELS[channel_mode as usize];
    let channels = fullband_channels + u8::from(lfe_on);

    let (dialogue_normalization, heavy_compression_exists, heavy_compression_word) =
        legacy_ac3_volume_control(&mut reader, channel_mode)?;

    skip_legacy_ac3_bsi_tail_after_volume_control(&mut reader, channel_mode)?;
    let body_start_bit_offset = reader.position();
    let audio_frame =
        legacy_ac3_audio_frame_info(body_start_bit_offset, fullband_channels as usize, lfe_on);

    Ok(AccessUnitInfo {
        frame_size,
        bitstream_id,
        frame_type: FrameType::LegacyAc3,
        substreamid,
        sample_rate,
        num_blocks: 6,
        channel_mode,
        channels,
        fullband_channels,
        lfe_on,
        dependent_channel_map: None,
        dialogue_normalization,
        heavy_compression_exists,
        heavy_compression_word,
        addbsi_present: false,
        extension_type_a: false,
        complexity_index_type_a: 0,
        mixing_metadata_present: false,
        informational_metadata_present: false,
        addbsi_bytes: Vec::new(),
        body_start_bit_offset,
        audio_frame,
        block_drc: Vec::new(),
        skip_fields: Vec::new(),
        trailing_aux_data: Vec::new(),
        aux_data: Vec::new(),
        aux_parse_status: AuxParseStatus::Disabled,
        emdf_source: EmdfSource::None,
        emdf_blocks: Vec::new(),
        emdf_block_count: 0,
        first_emdf_sync_offset: None,
    })
}

/// Everything in an E-AC-3 access unit up to its audio blocks: the
/// syncinfo, bit stream information and audio frame fields, and the trailing
/// aux data located from the end of the frame. Reading it costs a few hundred
/// bits; the blocks behind it are what a walk or a decode then goes through.
struct AccessUnitPrefix<'a> {
    frame: &'a [u8],
    info: AccessUnitInfo,
    sample_rate_index: usize,
    block_start_bit_offsets: Option<Vec<usize>>,
    trailing_aux_data: TrailingAuxDataInfo,
}

fn parse_access_unit_prefix(data: &[u8]) -> Result<AccessUnitPrefix<'_>, ParseError> {
    if data.len() < 7 {
        return Err(ParseError::ShortPacket);
    }

    let mut reader = BitReader::new(data);
    let sync = reader.read_bits(16).ok_or(ParseError::ShortPacket)?;
    if sync != 0x0B77 {
        return Err(ParseError::BadSyncword);
    }

    let bitstream_id = (reader.show_bits(29).ok_or(ParseError::ShortPacket)? & 0x1F) as u8;
    if bitstream_id <= 10 {
        return Err(ParseError::NotEac3);
    }
    if bitstream_id > 16 {
        return Err(ParseError::InvalidHeader("bsid"));
    }

    reader.skip_bits(2).ok_or(ParseError::ShortPacket)?;
    reader.skip_bits(3).ok_or(ParseError::ShortPacket)?;
    let frame_size = ((reader.read_bits(11).ok_or(ParseError::ShortPacket)? as usize) + 1) << 1;
    if frame_size < 2 {
        return Err(ParseError::InvalidHeader("frame-size"));
    }

    let frame = &data[..frame_size.min(data.len())];
    let mut reader = BitReader::new(frame);
    let sync = reader.read_bits(16).ok_or(ParseError::ShortPacket)?;
    if sync != 0x0B77 {
        return Err(ParseError::BadSyncword);
    }

    let frame_type = match reader.read_bits(2).ok_or(ParseError::ShortPacket)? {
        0 => FrameType::Independent,
        1 => FrameType::Dependent,
        2 => FrameType::Ac3Convert,
        _ => return Err(ParseError::InvalidHeader("frame-type")),
    };

    let substreamid = reader.read_bits(3).ok_or(ParseError::ShortPacket)? as u8;
    let frame_size_again =
        ((reader.read_bits(11).ok_or(ParseError::ShortPacket)? as usize) + 1) << 1;
    debug_assert_eq!(frame_size_again, frame_size);

    let sr_code = reader.read_bits(2).ok_or(ParseError::ShortPacket)?;
    let (sample_rate, num_blocks) = if sr_code == 3 {
        let sr_code2 = reader.read_bits(2).ok_or(ParseError::ShortPacket)?;
        if sr_code2 == 3 {
            return Err(ParseError::InvalidHeader("sample-rate"));
        }
        (AC3_SAMPLE_RATES[sr_code2 as usize] / 2, 6)
    } else {
        let num_blocks_code = reader.read_bits(2).ok_or(ParseError::ShortPacket)?;
        (
            AC3_SAMPLE_RATES[sr_code as usize],
            EAC3_BLOCKS[num_blocks_code as usize],
        )
    };
    let sample_rate_index =
        sample_rate_index(sample_rate).ok_or(ParseError::InvalidHeader("sample-rate"))?;

    let channel_mode = reader.read_bits(3).ok_or(ParseError::ShortPacket)? as u8;
    let lfe_on = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    let fullband_channels = AC3_CHANNELS[channel_mode as usize];
    let channels = fullband_channels + if lfe_on { 1 } else { 0 };

    reader.skip_bits(5).ok_or(ParseError::ShortPacket)?;

    let volume_programs = if channel_mode == 0 { 2 } else { 1 };
    let mut dialogue_normalization = [-31i8; 2];
    let mut heavy_compression_exists = [false; 2];
    let mut heavy_compression_word = [0u8; 2];
    for program in 0..volume_programs {
        let dialnorm = reader.read_bits(5).ok_or(ParseError::ShortPacket)? as i8;
        dialogue_normalization[program] = if dialnorm == 0 { -31 } else { -dialnorm };
        let compr_exists = reader.read_bit().ok_or(ParseError::ShortPacket)?;
        heavy_compression_exists[program] = compr_exists;
        if compr_exists {
            heavy_compression_word[program] =
                reader.read_bits(8).ok_or(ParseError::ShortPacket)? as u8;
        }
    }

    let mut dependent_channel_map: Option<u16> = None;
    if matches!(frame_type, FrameType::Dependent)
        && reader.read_bit().ok_or(ParseError::ShortPacket)?
    {
        dependent_channel_map = Some(reader.read_bits(16).ok_or(ParseError::ShortPacket)? as u16);
    }

    let mixing_metadata_present = read_mixing_metadata(
        &mut reader,
        frame_type,
        channel_mode,
        lfe_on,
        num_blocks as usize,
        volume_programs,
    )?;

    let informational_metadata_present =
        read_informational_metadata(&mut reader, channel_mode, sample_rate, volume_programs)?;

    if matches!(frame_type, FrameType::Independent) && num_blocks != 6 {
        reader.skip_bits(1).ok_or(ParseError::ShortPacket)?;
    }

    if matches!(frame_type, FrameType::Ac3Convert) {
        let has_original_size = if num_blocks == 6 {
            true
        } else {
            reader.read_bit().ok_or(ParseError::ShortPacket)?
        };
        if has_original_size {
            reader.skip_bits(6).ok_or(ParseError::ShortPacket)?;
        }
    }

    let mut addbsi_bytes = Vec::new();
    let mut addbsi_present = false;
    if reader.read_bit().ok_or(ParseError::ShortPacket)? {
        addbsi_present = true;
        let addbsi_len = reader.read_bits(6).ok_or(ParseError::ShortPacket)? as usize + 1;
        addbsi_bytes = reader
            .read_bytes(addbsi_len)
            .ok_or(ParseError::ShortPacket)?;
    }

    let extension_type_a = addbsi_bytes.first().is_some_and(|byte| (byte & 0x01) != 0);
    let complexity_index_type_a = if extension_type_a {
        addbsi_bytes.get(1).copied().unwrap_or_default()
    } else {
        0
    };

    let body_start_bit_offset = reader.position();
    let mut body_reader = reader;
    body_reader.set_limit_bits(frame.len() * 8);
    let audio_frame = parse_audio_frame(
        &mut body_reader,
        frame_type,
        frame_size / 2,
        num_blocks as usize,
        channel_mode,
        fullband_channels as usize,
        lfe_on,
    )?;

    let trailing_aux_data = extract_trailing_aux_data(frame);

    Ok(AccessUnitPrefix {
        frame,
        info: AccessUnitInfo {
            frame_size,
            bitstream_id,
            frame_type,
            substreamid,
            sample_rate,
            num_blocks,
            channel_mode,
            channels,
            fullband_channels,
            lfe_on,
            dependent_channel_map,
            dialogue_normalization,
            heavy_compression_exists,
            heavy_compression_word,
            addbsi_present,
            extension_type_a,
            complexity_index_type_a,
            mixing_metadata_present,
            informational_metadata_present,
            addbsi_bytes,
            body_start_bit_offset,
            audio_frame: audio_frame.info,
            block_drc: Vec::new(),
            skip_fields: Vec::new(),
            trailing_aux_data: Vec::new(),
            aux_data: Vec::new(),
            aux_parse_status: AuxParseStatus::Disabled,
            emdf_source: EmdfSource::None,
            emdf_blocks: Vec::new(),
            emdf_block_count: 0,
            first_emdf_sync_offset: None,
        },
        sample_rate_index,
        block_start_bit_offsets: audio_frame.block_start_bit_offsets,
        trailing_aux_data,
    })
}

pub(crate) fn inspect_access_unit_with_metadata_state(
    data: &[u8],
    metadata_state: &mut MetadataParseState,
    mut aux_state: Option<&mut AuxDataDecodeState>,
) -> Result<AccessUnitInfo, ParseError> {
    let AccessUnitPrefix {
        frame,
        mut info,
        sample_rate_index,
        block_start_bit_offsets,
        trailing_aux_data,
    } = parse_access_unit_prefix(data)?;
    let AccessUnitInfo {
        frame_type,
        num_blocks,
        channel_mode,
        fullband_channels,
        lfe_on,
        ..
    } = info;
    let audio_frame = &info.audio_frame;

    let mut block_drc = Vec::with_capacity(num_blocks as usize);
    let mut skip_fields = Vec::new();
    let mut aux_parse_status = AuxParseStatus::Disabled;
    if audio_frame.skip_field_syntax_enabled {
        if num_blocks == 1 || block_start_bit_offsets.is_some() {
            match collect_skip_fields(
                frame,
                frame_type,
                num_blocks as usize,
                channel_mode,
                fullband_channels as usize,
                lfe_on,
                audio_frame,
                block_start_bit_offsets.as_deref(),
                trailing_aux_data.start_bit_offset,
                sample_rate_index,
                &mut block_drc,
            ) {
                Ok(fields) => {
                    skip_fields = fields;
                    aux_parse_status = AuxParseStatus::Extracted;
                }
                // TODO: Implement the remaining block syntaxes so real aux extraction works
                // without falling back to frame scanning on these streams.
                Err(ParseError::UnsupportedFeature(_)) => {
                    aux_parse_status = AuxParseStatus::UnsupportedSyntax
                }
                // TODO: Once the block walker covers more syntax, promote unexpected
                // syntax mismatches to hard parse failures instead of silent fallback.
                Err(ParseError::ShortPacket)
                | Err(ParseError::InvalidHeader("block-start-info")) => {
                    aux_parse_status = AuxParseStatus::SyntaxMismatch;
                }
                Err(err) => return Err(err),
            }
        } else {
            let mut walk_state = if let Some(state) = aux_state.as_deref_mut() {
                state.prepare_block_syntax(fullband_channels as usize, lfe_on, sample_rate_index)
            } else {
                BlockSyntaxState::new(fullband_channels as usize, lfe_on, sample_rate_index)
            };
            // Per FFmpeg eac3dec.c:507-511, the same per-frame state reset that
            // decode_core_pcm_frame_with_state_into applies must also run here:
            // reusing a stateful walk_state across access units (the aux-walk
            // path inside push_access_unit) preserves first_cpl_coords /
            // first_cpl_leak / first_spx_coords from the previous frame,
            // accumulating a per-frame bit drift that misreads chbwcod on
            // coupling-strategy-update-mid-frame patterns. Symptom: a frame
            // that decodes cleanly with a fresh decoder errors on
            // invalid-header:chbwcod when run through the live PipeWire chain.
            for first in &mut walk_state.first_cpl_coords {
                *first = true;
            }
            walk_state.first_cpl_leak = true;
            for first in &mut walk_state.first_spx_coords {
                *first = true;
            }
            match collect_skip_fields_without_block_start(
                frame,
                frame_type,
                num_blocks as usize,
                channel_mode,
                fullband_channels as usize,
                lfe_on,
                audio_frame,
                trailing_aux_data.start_bit_offset,
                &mut walk_state,
                &mut block_drc,
            ) {
                Ok(fields) => {
                    skip_fields = fields;
                    aux_parse_status = AuxParseStatus::Extracted;
                    if let Some(state) = aux_state.as_deref_mut() {
                        state.commit_block_syntax(walk_state);
                    }
                }
                Err(err @ ParseError::UnsupportedFeature(_)) => {
                    emit_aux_debug(format_args!(
                        "no-blkstart frame sequential parse error: {err}"
                    ));
                    // TODO: Delete this EMDF-anchored fallback once no-blkstrtinfo walking
                    // covers coupling/SPX and other remaining unsupported syntaxes.
                    if let Some(recovered_fields) = recover_skip_fields_from_emdf_markers(frame) {
                        skip_fields = recovered_fields;
                        aux_parse_status = AuxParseStatus::SyncAnchoredRecovery;
                    } else {
                        aux_parse_status = AuxParseStatus::UnsupportedSyntax;
                    }
                }
                Err(
                    err @ (ParseError::ShortPacket
                    | ParseError::InvalidHeader("block-end")
                    | ParseError::InvalidHeader("mantissa-range")
                    | ParseError::InvalidHeader("spx-range")
                    | ParseError::InvalidHeader("spx-copy-start")),
                ) => {
                    emit_aux_debug(format_args!(
                        "no-blkstart frame sequential parse error: {err}"
                    ));
                    if let Some(recovered_fields) = recover_skip_fields_from_emdf_markers(frame) {
                        skip_fields = recovered_fields;
                        aux_parse_status = AuxParseStatus::SyncAnchoredRecovery;
                    } else {
                        aux_parse_status = AuxParseStatus::NoBlockStartInfo;
                    }
                }
                Err(err) => return Err(err),
            }
        }
    } else {
        match collect_block_drc(
            frame,
            frame_type,
            num_blocks as usize,
            channel_mode,
            fullband_channels as usize,
            lfe_on,
            audio_frame,
            block_start_bit_offsets.as_deref(),
            trailing_aux_data.start_bit_offset,
            sample_rate_index,
            &mut block_drc,
        ) {
            Ok(()) => {}
            Err(err) => {
                emit_aux_debug(format_args!("block DRC parse error: {err}"));
            }
        }
    }

    info.block_drc = block_drc;
    info.skip_fields = skip_fields;
    info.aux_parse_status = aux_parse_status;
    finish_access_unit_info(&mut info, frame, trailing_aux_data, metadata_state);
    Ok(info)
}

/// Gather the aux data the skip fields and the frame's tail carry and parse
/// the EMDF in it, completing `info` once its blocks have been read.
fn finish_access_unit_info(
    info: &mut AccessUnitInfo,
    frame: &[u8],
    trailing_aux_data: TrailingAuxDataInfo,
    metadata_state: &mut MetadataParseState,
) {
    let skip_fields = &info.skip_fields;
    let mut aux_data = Vec::new();
    for field in skip_fields {
        aux_data.extend_from_slice(&field.bytes);
    }
    aux_data.extend_from_slice(&trailing_aux_data.bytes);

    let (emdf_source, emdf_blocks) = if aux_data.is_empty() {
        scan_frame_for_emdf(frame, metadata_state)
    } else {
        let emdf_blocks = scan_emdf_blocks_with_metadata_state(&aux_data, metadata_state);
        if emdf_blocks.is_empty() {
            scan_frame_for_emdf(frame, metadata_state)
        } else {
            (EmdfSource::AuxData, emdf_blocks)
        }
    };
    let first_emdf_sync_offset = emdf_blocks.first().map(|block| block.sync_offset);

    info.trailing_aux_data = trailing_aux_data.bytes;
    info.aux_data = aux_data;
    info.emdf_source = emdf_source;
    info.emdf_block_count = emdf_blocks.len();
    info.first_emdf_sync_offset = first_emdf_sync_offset;
    info.emdf_blocks = emdf_blocks;
}

/// Frame size of a legacy AC-3 syncframe; one table for the whole crate (the
/// raw extractor frames with it too), see [`crate::parser::legacy_ac3_frame_size`].
fn legacy_ac3_frame_size(fscod: u8, frmsizecod: u8) -> Result<usize, ParseError> {
    crate::parser::legacy_ac3_frame_size(fscod, frmsizecod)
        .ok_or(ParseError::InvalidHeader("frame-size"))
}

fn legacy_ac3_volume_control(
    reader: &mut BitReader<'_>,
    channel_mode: u8,
) -> Result<([i8; 2], [bool; 2], [u8; 2]), ParseError> {
    let mut dialogue_normalization = [-31i8; 2];
    let mut heavy_compression_exists = [false; 2];
    let mut heavy_compression_word = [0u8; 2];

    let volume_programs = if channel_mode == 0 { 2 } else { 1 };
    for program in 0..volume_programs {
        let dialnorm = reader.read_bits(5).ok_or(ParseError::ShortPacket)? as i8;
        dialogue_normalization[program] = if dialnorm == 0 { -31 } else { -dialnorm };

        let compr_exists = reader.read_bit().ok_or(ParseError::ShortPacket)?;
        heavy_compression_exists[program] = compr_exists;
        if compr_exists {
            heavy_compression_word[program] =
                reader.read_bits(8).ok_or(ParseError::ShortPacket)? as u8;
        }
    }

    Ok((
        dialogue_normalization,
        heavy_compression_exists,
        heavy_compression_word,
    ))
}

fn skip_legacy_ac3_bsi_tail_after_volume_control(
    reader: &mut BitReader<'_>,
    channel_mode: u8,
) -> Result<(), ParseError> {
    let dual_mono = channel_mode == 0;
    skip_conditional_bits(reader, 8)?; // langcode/langcod
    if dual_mono {
        skip_conditional_bits(reader, 8)?; // langcod2e/langcod2
    }
    if reader.read_bit().ok_or(ParseError::ShortPacket)? {
        reader.skip_bits(7).ok_or(ParseError::ShortPacket)?; // mixlevel + roomtyp
    }
    if dual_mono && reader.read_bit().ok_or(ParseError::ShortPacket)? {
        reader.skip_bits(7).ok_or(ParseError::ShortPacket)?; // mixlevel2 + roomtyp2
    }
    reader.skip_bits(2).ok_or(ParseError::ShortPacket)?; // copyrightb + origbs
    skip_conditional_bits(reader, 14)?; // timecod1e/timecod1
    skip_conditional_bits(reader, 14)?; // timecod2e/timecod2
    if reader.read_bit().ok_or(ParseError::ShortPacket)? {
        let addbsil = reader.read_bits(6).ok_or(ParseError::ShortPacket)? as usize + 1;
        reader
            .skip_bits(addbsil * 8)
            .ok_or(ParseError::ShortPacket)?;
    }
    Ok(())
}

fn legacy_ac3_audio_frame_info(
    block_payload_start_bit_offset: usize,
    fullband_channels: usize,
    lfe_on: bool,
) -> AudioFrameInfo {
    let num_blocks = 6usize;
    let lfe_exponent_strategy = if lfe_on {
        vec![false; num_blocks]
    } else {
        Vec::new()
    };
    AudioFrameInfo {
        exponent_strategies_embedded: true,
        adaptive_hybrid_transform_enabled: false,
        coupling_uses_aht: false,
        channel_uses_aht: vec![false; fullband_channels],
        lfe_uses_aht: false,
        snr_offset_strategy: 2,
        transient_processing_enabled: false,
        block_switching_enabled: true,
        dithering_enabled: true,
        bit_allocation_mode_enabled: true,
        frame_gain_syntax_enabled: false,
        delta_bit_allocation_enabled: true,
        skip_field_syntax_enabled: true,
        spectral_extension_attenuation_enabled: false,
        coupling_strategy_updates: vec![false; num_blocks],
        coupling_in_use: vec![false; num_blocks],
        coupling_exponent_strategy: vec![None; num_blocks],
        channel_exponent_strategy: vec![vec![ExpStrategy::Reuse; fullband_channels]; num_blocks],
        lfe_exponent_strategy,
        converter_exponent_strategy_present: false,
        converter_exponent_strategy: Vec::new(),
        frame_csnr_offset: None,
        frame_fsnr_offset: None,
        transient_processors: vec![None; fullband_channels],
        spectral_extension_attenuation: vec![None; fullband_channels],
        block_start_info_present: false,
        block_start_info_bit_len: 0,
        block_payload_start_bit_offset,
    }
}

fn read_mixing_metadata(
    reader: &mut BitReader<'_>,
    frame_type: FrameType,
    channel_mode: u8,
    lfe_on: bool,
    num_blocks: usize,
    volume_programs: usize,
) -> Result<bool, ParseError> {
    let enabled = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    if !enabled {
        return Ok(false);
    }

    if channel_mode > 2 {
        reader.skip_bits(2).ok_or(ParseError::ShortPacket)?;
    }
    if (channel_mode & 1) != 0 && channel_mode > 2 {
        reader.skip_bits(6).ok_or(ParseError::ShortPacket)?;
    }
    if (channel_mode & 0x4) != 0 {
        reader.skip_bits(6).ok_or(ParseError::ShortPacket)?;
    }
    if lfe_on && reader.read_bit().ok_or(ParseError::ShortPacket)? {
        reader.skip_bits(5).ok_or(ParseError::ShortPacket)?;
    }

    if matches!(frame_type, FrameType::Independent) {
        for _ in 0..volume_programs {
            if reader.read_bit().ok_or(ParseError::ShortPacket)? {
                reader.skip_bits(6).ok_or(ParseError::ShortPacket)?;
            }
        }
        if reader.read_bit().ok_or(ParseError::ShortPacket)? {
            reader.skip_bits(6).ok_or(ParseError::ShortPacket)?;
        }

        match reader.read_bits(2).ok_or(ParseError::ShortPacket)? {
            1 => reader.skip_bits(5).ok_or(ParseError::ShortPacket)?,
            2 => reader.skip_bits(12).ok_or(ParseError::ShortPacket)?,
            3 => {
                let mixdata_len = reader.read_bits(5).ok_or(ParseError::ShortPacket)? as usize + 2;
                reader
                    .skip_bits(mixdata_len * 8)
                    .ok_or(ParseError::ShortPacket)?;
            }
            _ => {}
        }

        if channel_mode < 2 {
            if reader.read_bit().ok_or(ParseError::ShortPacket)? {
                reader.skip_bits(14).ok_or(ParseError::ShortPacket)?;
            }
            if channel_mode == 0 && reader.read_bit().ok_or(ParseError::ShortPacket)? {
                reader.skip_bits(14).ok_or(ParseError::ShortPacket)?;
            }
        }

        if reader.read_bit().ok_or(ParseError::ShortPacket)? {
            if num_blocks == 1 {
                reader.skip_bits(5).ok_or(ParseError::ShortPacket)?;
            } else {
                for _ in 0..num_blocks {
                    if reader.read_bit().ok_or(ParseError::ShortPacket)? {
                        reader.skip_bits(5).ok_or(ParseError::ShortPacket)?;
                    }
                }
            }
        }
    }

    Ok(true)
}

fn read_informational_metadata(
    reader: &mut BitReader<'_>,
    channel_mode: u8,
    sample_rate: u32,
    volume_programs: usize,
) -> Result<bool, ParseError> {
    let enabled = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    if !enabled {
        return Ok(false);
    }

    reader.skip_bits(3).ok_or(ParseError::ShortPacket)?;
    reader.skip_bits(2).ok_or(ParseError::ShortPacket)?;
    if channel_mode == 2 {
        reader.skip_bits(4).ok_or(ParseError::ShortPacket)?;
    } else if channel_mode >= 6 {
        reader.skip_bits(2).ok_or(ParseError::ShortPacket)?;
    }

    for _ in 0..volume_programs {
        if reader.read_bit().ok_or(ParseError::ShortPacket)? {
            reader.skip_bits(8).ok_or(ParseError::ShortPacket)?;
        }
    }

    if (32_000..=48_000).contains(&sample_rate) {
        reader.skip_bits(1).ok_or(ParseError::ShortPacket)?;
    }

    Ok(true)
}

fn parse_audio_frame(
    reader: &mut BitReader<'_>,
    frame_type: FrameType,
    words_per_syncframe: usize,
    num_blocks: usize,
    channel_mode: u8,
    fullband_channels: usize,
    lfe_on: bool,
) -> Result<ParsedAudioFrame, ParseError> {
    let exponent_strategies_embedded = if num_blocks != 6 {
        true
    } else {
        reader.read_bit().ok_or(ParseError::ShortPacket)?
    };
    let adaptive_hybrid_transform_enabled = if num_blocks == 6 {
        reader.read_bit().ok_or(ParseError::ShortPacket)?
    } else {
        false
    };

    let snr_offset_strategy = reader.read_bits(2).ok_or(ParseError::ShortPacket)? as u8;
    let transient_processing_enabled = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    let block_switching_enabled = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    let dithering_enabled = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    let bit_allocation_mode_enabled = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    let frame_gain_syntax_enabled = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    let delta_bit_allocation_enabled = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    let skip_field_syntax_enabled = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    let spectral_extension_attenuation_enabled =
        reader.read_bit().ok_or(ParseError::ShortPacket)?;

    let mut coupling_strategy_updates = vec![false; num_blocks];
    let mut coupling_in_use = vec![false; num_blocks];
    if channel_mode > 1 {
        coupling_strategy_updates[0] = true;
        coupling_in_use[0] = reader.read_bit().ok_or(ParseError::ShortPacket)?;
        for block in 1..num_blocks {
            coupling_strategy_updates[block] = reader.read_bit().ok_or(ParseError::ShortPacket)?;
            if coupling_strategy_updates[block] {
                coupling_in_use[block] = reader.read_bit().ok_or(ParseError::ShortPacket)?;
            } else {
                coupling_in_use[block] = coupling_in_use[block - 1];
            }
        }
    }

    let mut coupling_exponent_strategy = vec![None; num_blocks];
    let mut channel_exponent_strategy =
        vec![vec![ExpStrategy::Reuse; fullband_channels]; num_blocks];

    if exponent_strategies_embedded {
        for block in 0..num_blocks {
            if coupling_in_use[block] {
                coupling_exponent_strategy[block] = Some(ExpStrategy::from_bits(
                    reader.read_bits(2).ok_or(ParseError::ShortPacket)?,
                )?);
            }
            for channel in 0..fullband_channels {
                channel_exponent_strategy[block][channel] =
                    ExpStrategy::from_bits(reader.read_bits(2).ok_or(ParseError::ShortPacket)?)?;
            }
        }
    } else {
        let frame_coupling_code =
            if channel_mode > 1 && coupling_in_use.iter().any(|in_use| *in_use) {
                Some(reader.read_bits(5).ok_or(ParseError::ShortPacket)? as u8)
            } else {
                None
            };
        let mut frame_channel_codes = vec![0u8; fullband_channels];
        for code in &mut frame_channel_codes {
            *code = reader.read_bits(5).ok_or(ParseError::ShortPacket)? as u8;
        }

        for block in 0..num_blocks {
            if coupling_in_use[block] {
                if let Some(code) = frame_coupling_code {
                    coupling_exponent_strategy[block] =
                        Some(ExpStrategy::from_frame_code(code, block)?);
                }
            }
            for channel in 0..fullband_channels {
                channel_exponent_strategy[block][channel] =
                    ExpStrategy::from_frame_code(frame_channel_codes[channel], block)?;
            }
        }
    }

    let mut lfe_exponent_strategy = Vec::new();
    if lfe_on {
        lfe_exponent_strategy.reserve(num_blocks);
        for _ in 0..num_blocks {
            lfe_exponent_strategy.push(reader.read_bit().ok_or(ParseError::ShortPacket)?);
        }
    }

    let converter_exponent_strategy_present = matches!(frame_type, FrameType::Independent)
        && if num_blocks == 6 {
            true
        } else {
            reader.read_bit().ok_or(ParseError::ShortPacket)?
        };
    let mut converter_exponent_strategy = Vec::new();
    if converter_exponent_strategy_present {
        converter_exponent_strategy.reserve(fullband_channels);
        for _ in 0..fullband_channels {
            converter_exponent_strategy
                .push(reader.read_bits(5).ok_or(ParseError::ShortPacket)? as u8);
        }
    }

    // Determine which channels use AHT (`chahtinu`). The flag is only present
    // for channels whose exponent strategy reuses block 0's exponents in every
    // later block; the coupling channel additionally requires coupling in use
    // in all six blocks with no mid-frame strategy update (TS 102 366
    // clause E.1.2.3 audfrm syntax; E.1.3.2.16 - E.1.3.2.18).
    // `adaptive_hybrid_transform_enabled` implies num_blocks == 6.
    let mut coupling_uses_aht = false;
    let mut channel_uses_aht = vec![false; fullband_channels];
    let mut lfe_uses_aht = false;
    if adaptive_hybrid_transform_enabled {
        if coupling_in_use.iter().all(|in_use| *in_use) {
            let eligible = (1..num_blocks).all(|blk| {
                !coupling_strategy_updates[blk]
                    && coupling_exponent_strategy[blk] == Some(ExpStrategy::Reuse)
            });
            if eligible {
                coupling_uses_aht = reader.read_bit().ok_or(ParseError::ShortPacket)?;
            }
        }
        for channel in 0..fullband_channels {
            let eligible = (1..num_blocks)
                .all(|blk| channel_exponent_strategy[blk][channel] == ExpStrategy::Reuse);
            if eligible {
                channel_uses_aht[channel] = reader.read_bit().ok_or(ParseError::ShortPacket)?;
            }
        }
        if lfe_on {
            let eligible = (1..num_blocks).all(|blk| !lfe_exponent_strategy[blk]);
            if eligible {
                lfe_uses_aht = reader.read_bit().ok_or(ParseError::ShortPacket)?;
            }
        }
    }

    let (frame_csnr_offset, frame_fsnr_offset) = if snr_offset_strategy == 0 {
        (
            Some(reader.read_bits(6).ok_or(ParseError::ShortPacket)? as u8),
            Some(reader.read_bits(4).ok_or(ParseError::ShortPacket)? as u8),
        )
    } else {
        (None, None)
    };

    let mut transient_processors = vec![None; fullband_channels];
    if transient_processing_enabled {
        for processor in &mut transient_processors {
            if reader.read_bit().ok_or(ParseError::ShortPacket)? {
                *processor = Some(TransientProcessorInfo {
                    location: reader.read_bits(10).ok_or(ParseError::ShortPacket)? as u16,
                    length: reader.read_bits(8).ok_or(ParseError::ShortPacket)? as u8,
                });
            }
        }
    }

    let mut spectral_extension_attenuation = vec![None; fullband_channels];
    if spectral_extension_attenuation_enabled {
        for attenuation in &mut spectral_extension_attenuation {
            if reader.read_bit().ok_or(ParseError::ShortPacket)? {
                *attenuation = Some(reader.read_bits(5).ok_or(ParseError::ShortPacket)? as u8);
            }
        }
    }

    let mut block_start_info_present = false;
    let mut block_start_info_bit_len = 0usize;
    let mut block_start_bit_offsets = None;
    if num_blocks != 1 && reader.read_bit().ok_or(ParseError::ShortPacket)? {
        block_start_info_present = true;
        let bits_per_block_start = 4 + log2_ceil(words_per_syncframe);
        block_start_info_bit_len = (num_blocks - 1) * bits_per_block_start;
        let mut offsets = Vec::with_capacity(num_blocks);
        for _ in 1..num_blocks {
            offsets.push(
                reader
                    .read_bits(bits_per_block_start)
                    .ok_or(ParseError::ShortPacket)? as usize,
            );
        }

        let mut resolved_offsets = Vec::with_capacity(num_blocks);
        resolved_offsets.push(reader.position());
        resolved_offsets.extend(offsets);
        if block_start_offsets_are_valid(&resolved_offsets, words_per_syncframe * 16) {
            block_start_bit_offsets = Some(resolved_offsets);
        }
    }

    Ok(ParsedAudioFrame {
        info: AudioFrameInfo {
            exponent_strategies_embedded,
            adaptive_hybrid_transform_enabled,
            coupling_uses_aht,
            channel_uses_aht,
            lfe_uses_aht,
            snr_offset_strategy,
            transient_processing_enabled,
            block_switching_enabled,
            dithering_enabled,
            bit_allocation_mode_enabled,
            frame_gain_syntax_enabled,
            delta_bit_allocation_enabled,
            skip_field_syntax_enabled,
            spectral_extension_attenuation_enabled,
            coupling_strategy_updates,
            coupling_in_use,
            coupling_exponent_strategy,
            channel_exponent_strategy,
            lfe_exponent_strategy,
            converter_exponent_strategy_present,
            converter_exponent_strategy,
            frame_csnr_offset,
            frame_fsnr_offset,
            transient_processors,
            spectral_extension_attenuation,
            block_start_info_present,
            block_start_info_bit_len,
            block_payload_start_bit_offset: reader.position(),
        },
        block_start_bit_offsets,
    })
}

fn block_start_offsets_are_valid(offsets: &[usize], frame_bits: usize) -> bool {
    if offsets.is_empty() || offsets[0] >= frame_bits {
        return false;
    }

    let mut previous = offsets[0];
    for &offset in &offsets[1..] {
        if offset <= previous || offset >= frame_bits {
            return false;
        }
        previous = offset;
    }
    true
}

fn extract_trailing_aux_data(frame: &[u8]) -> TrailingAuxDataInfo {
    let frame_bits = frame.len() * 8;
    let trailer_start = frame_bits.saturating_sub(32);
    if frame_bits < 32 {
        return TrailingAuxDataInfo {
            start_bit_offset: trailer_start,
            bytes: Vec::new(),
        };
    }

    let mut footer = BitReader::with_offset(frame, trailer_start);
    let aux_length = match footer.read_bits(14) {
        Some(length) => length as usize,
        None => {
            return TrailingAuxDataInfo {
                start_bit_offset: frame_bits,
                bytes: Vec::new(),
            };
        }
    };
    let aux_present = footer.read_bit().unwrap_or(false);
    if !aux_present {
        return TrailingAuxDataInfo {
            start_bit_offset: frame_bits,
            bytes: Vec::new(),
        };
    }

    // TODO: Reconfirm the trailer aux length unit against a second decoder reference.
    // Existing decoder implementations disagree around this field.
    let Some(aux_start_bit_offset) = trailer_start.checked_sub(aux_length * 8) else {
        return TrailingAuxDataInfo {
            start_bit_offset: frame_bits,
            bytes: Vec::new(),
        };
    };

    let mut reader = BitReader::with_offset(frame, aux_start_bit_offset);
    let bytes = reader.read_bytes(aux_length).unwrap_or_default();
    if bytes.len() != aux_length {
        return TrailingAuxDataInfo {
            start_bit_offset: frame_bits,
            bytes: Vec::new(),
        };
    }

    TrailingAuxDataInfo {
        start_bit_offset: aux_start_bit_offset,
        bytes,
    }
}

fn collect_skip_fields(
    frame: &[u8],
    frame_type: FrameType,
    num_blocks: usize,
    channel_mode: u8,
    fullband_channels: usize,
    lfe_on: bool,
    audio_frame: &AudioFrameInfo,
    block_start_bit_offsets: Option<&[usize]>,
    audio_payload_end_bit: usize,
    sample_rate_index: usize,
    block_drc: &mut Vec<BlockDrcInfo>,
) -> Result<Vec<SkipFieldInfo>, ParseError> {
    let block_starts = match (num_blocks, block_start_bit_offsets) {
        (1, _) => vec![audio_frame.block_payload_start_bit_offset],
        (_, Some(offsets)) if offsets.len() == num_blocks => offsets.to_vec(),
        _ => return Err(ParseError::InvalidHeader("block-start-info")),
    };

    if audio_payload_end_bit > frame.len() * 8 {
        return Err(ParseError::InvalidHeader("block-start-info"));
    }

    let mut state = BlockSyntaxState::new(fullband_channels, lfe_on, sample_rate_index);
    let mut audio_frame = audio_frame.clone();
    let mut skip_fields = Vec::new();
    for block in 0..num_blocks {
        let block_start = block_starts[block];
        let block_end = if block + 1 < block_starts.len() {
            block_starts[block + 1]
        } else {
            audio_payload_end_bit
        };
        if block_end < block_start {
            return Err(ParseError::InvalidHeader("block-start-info"));
        }

        let mut reader = BitReader::with_offset(frame, block_start);
        reader.set_limit_bits(block_end);
        if let Some(skip_field) = parse_block(
            &mut reader,
            block,
            frame_type,
            channel_mode,
            fullband_channels,
            lfe_on,
            &mut audio_frame,
            &mut state,
            false,
            Some(block_drc),
        )? {
            skip_fields.push(skip_field);
        }
    }

    Ok(skip_fields)
}

fn collect_skip_fields_without_block_start(
    frame: &[u8],
    frame_type: FrameType,
    num_blocks: usize,
    channel_mode: u8,
    fullband_channels: usize,
    lfe_on: bool,
    audio_frame: &AudioFrameInfo,
    audio_payload_end_bit: usize,
    state: &mut BlockSyntaxState,
    block_drc: &mut Vec<BlockDrcInfo>,
) -> Result<Vec<SkipFieldInfo>, ParseError> {
    let mut audio_frame = audio_frame.clone();
    let mut reader = BitReader::with_offset(frame, audio_frame.block_payload_start_bit_offset);
    reader.set_limit_bits(audio_payload_end_bit);

    let mut skip_fields = Vec::new();
    for block in 0..num_blocks {
        if let Some(skip_field) = parse_block(
            &mut reader,
            block,
            frame_type,
            channel_mode,
            fullband_channels,
            lfe_on,
            &mut audio_frame,
            state,
            true,
            Some(block_drc),
        )? {
            skip_fields.push(skip_field);
        }
        let skip_len = skip_fields
            .last()
            .filter(|field| field.block_index == Some(block))
            .map(|field| field.bytes.len())
            .unwrap_or(0);
        emit_aux_debug(format_args!(
            "no-blkstart block={block} pos={} skip={}B",
            reader.position(),
            skip_len,
        ));
    }

    if reader.position() > audio_payload_end_bit {
        emit_aux_debug(format_args!(
            "no-blkstart end mismatch pos={} expected={audio_payload_end_bit}",
            reader.position(),
        ));
        return Err(ParseError::InvalidHeader("block-end"));
    }

    if reader.position() < audio_payload_end_bit {
        emit_aux_debug(format_args!(
            "no-blkstart trailing-tail pos={} expected={audio_payload_end_bit}",
            reader.position(),
        ));
    }
    // Existing decoder implementations decode the declared blocks and then read the syncframe
    // tail from the back without asserting an exact forward reader end position. Keep that tail
    // tolerance until the footer / trailing aux layout is modeled precisely enough to tighten the
    // validation again.
    // TODO: Replace this tail tolerance with a verified syncframe footer parser.

    Ok(skip_fields)
}

fn collect_block_drc(
    frame: &[u8],
    frame_type: FrameType,
    num_blocks: usize,
    channel_mode: u8,
    fullband_channels: usize,
    lfe_on: bool,
    audio_frame: &AudioFrameInfo,
    block_start_bit_offsets: Option<&[usize]>,
    audio_payload_end_bit: usize,
    sample_rate_index: usize,
    block_drc: &mut Vec<BlockDrcInfo>,
) -> Result<(), ParseError> {
    if num_blocks == 1 || block_start_bit_offsets.is_some() {
        let _ = collect_skip_fields(
            frame,
            frame_type,
            num_blocks,
            channel_mode,
            fullband_channels,
            lfe_on,
            audio_frame,
            block_start_bit_offsets,
            audio_payload_end_bit,
            sample_rate_index,
            block_drc,
        )?;
    } else {
        let mut state = BlockSyntaxState::new(fullband_channels, lfe_on, sample_rate_index);
        let _ = collect_skip_fields_without_block_start(
            frame,
            frame_type,
            num_blocks,
            channel_mode,
            fullband_channels,
            lfe_on,
            audio_frame,
            audio_payload_end_bit,
            &mut state,
            block_drc,
        )?;
    }
    Ok(())
}

fn recover_skip_fields_from_emdf_markers(frame: &[u8]) -> Option<Vec<SkipFieldInfo>> {
    // TODO: Replace this EMDF-anchored recovery path with a full no-blkstrtinfo block walk.
    let mut recovered: Vec<SkipFieldInfo> = Vec::new();
    for emdf_block in scan_emdf_blocks(frame) {
        if let Some(skip_field) = recover_skip_field_before_offset(frame, emdf_block.sync_offset) {
            if !recovered
                .iter()
                .any(|existing| existing.bit_offset == skip_field.bit_offset)
            {
                recovered.push(skip_field);
            }
        }
    }

    if recovered.is_empty() {
        None
    } else {
        recovered.sort_by_key(|field| field.bit_offset);
        Some(recovered)
    }
}

fn recover_skip_field_before_offset(frame: &[u8], sync_offset: usize) -> Option<SkipFieldInfo> {
    let sync_bit_offset = sync_offset.checked_mul(8)?;
    let header_bit_offset = sync_bit_offset.checked_sub(10)?;
    let mut reader = BitReader::with_offset(frame, header_bit_offset);
    if !reader.read_bit()? {
        return None;
    }

    let skip_length = reader.read_bits(9)? as usize;
    let bytes = reader.read_bytes(skip_length)?;
    if bytes.len() != skip_length
        || bytes.first().copied() != Some(0x58)
        || bytes.get(1).copied() != Some(0x38)
    {
        return None;
    }
    if scan_emdf_blocks(&bytes).is_empty() {
        return None;
    }

    Some(SkipFieldInfo {
        block_index: None,
        bit_offset: sync_bit_offset,
        bytes,
    })
}

fn parse_block(
    reader: &mut BitReader<'_>,
    block: usize,
    frame_type: FrameType,
    channel_mode: u8,
    fullband_channels: usize,
    lfe_on: bool,
    audio_frame: &mut AudioFrameInfo,
    state: &mut BlockSyntaxState,
    consume_mantissas: bool,
    block_drc: Option<&mut Vec<BlockDrcInfo>>,
) -> Result<Option<SkipFieldInfo>, ParseError> {
    let block_start = reader.position();
    if audio_frame.block_switching_enabled {
        reader
            .skip_bits(fullband_channels)
            .ok_or(ParseError::ShortPacket)?;
    }
    if audio_frame.dithering_enabled {
        reader
            .skip_bits(fullband_channels)
            .ok_or(ParseError::ShortPacket)?;
    }

    let mut drc_info = BlockDrcInfo::default();
    drc_info.dynamic_range_exists[0] = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    if drc_info.dynamic_range_exists[0] {
        drc_info.dynamic_range_word[0] =
            reader.read_bits(8).ok_or(ParseError::ShortPacket)? as u8;
    }
    if channel_mode == 0 {
        drc_info.dynamic_range_exists[1] = reader.read_bit().ok_or(ParseError::ShortPacket)?;
        if drc_info.dynamic_range_exists[1] {
            drc_info.dynamic_range_word[1] =
                reader.read_bits(8).ok_or(ParseError::ShortPacket)? as u8;
        }
    }
    if let Some(block_drc) = block_drc {
        block_drc.push(drc_info);
    }

    if matches!(frame_type, FrameType::LegacyAc3) {
        read_legacy_ac3_coupling_strategy(
            reader,
            block,
            channel_mode,
            fullband_channels,
            audio_frame,
            state,
        )?;
        read_legacy_ac3_coupling_coordinates(
            reader,
            block,
            channel_mode,
            fullband_channels,
            audio_frame,
            state,
        )?;
        read_rematrixing(reader, block, channel_mode, false, audio_frame, state)?;
        read_legacy_ac3_exponent_strategies(reader, block, fullband_channels, lfe_on, audio_frame)?;
    } else {
        read_spx(reader, block, channel_mode, fullband_channels, state)?;
        read_coupling_strategy(
            reader,
            block,
            channel_mode,
            fullband_channels,
            audio_frame,
            state,
        )?;
        read_coupling_coordinates(
            reader,
            block,
            channel_mode,
            fullband_channels,
            audio_frame,
            state,
        )?;
        // Stereo rematrixing sits between the coupling coordinates and the
        // exponents; the walker used to skip it, desyncing every 2/0 block
        // that transmits a rematrixing strategy (up to 4 bits per block).
        read_rematrixing(reader, block, channel_mode, true, audio_frame, state)?;
    }
    let allocation = read_exponents(reader, block, fullband_channels, lfe_on, audio_frame, state)?;

    read_bit_allocation_params(reader, block, audio_frame, state)?;
    read_snr_offsets(
        reader,
        block,
        frame_type,
        fullband_channels,
        lfe_on,
        audio_frame,
        state,
    )?;
    if !matches!(frame_type, FrameType::LegacyAc3) {
        read_frame_gain_codes(reader, block, fullband_channels, lfe_on, audio_frame, state)?;
    }

    if matches!(frame_type, FrameType::Independent)
        && reader.read_bit().ok_or(ParseError::ShortPacket)?
    {
        reader.skip_bits(10).ok_or(ParseError::ShortPacket)?;
    }

    if matches!(frame_type, FrameType::LegacyAc3) {
        read_legacy_ac3_coupling_leak_info(reader, audio_frame.coupling_in_use[block], state)?;
    } else {
        read_coupling_leak_info(reader, audio_frame.coupling_in_use[block], state)?;
    }

    read_delta_bit_allocation(reader, block, fullband_channels, audio_frame, state)?;

    let mut skip_field = None;
    if audio_frame.skip_field_syntax_enabled && reader.read_bit().ok_or(ParseError::ShortPacket)? {
        let skip_length = reader.read_bits(9).ok_or(ParseError::ShortPacket)? as usize;
        let bit_offset = reader.position();
        let bytes = reader
            .read_bytes(skip_length)
            .ok_or(ParseError::ShortPacket)?;
        skip_field = Some(SkipFieldInfo {
            block_index: Some(block),
            bit_offset,
            bytes,
        });
    }

    let syntax_end = reader.position();
    if consume_mantissas {
        consume_block_mantissas(reader, block, lfe_on, audio_frame, state, &allocation)?;
    }
    let skip_bits = skip_field
        .as_ref()
        .map(|field| 10 + field.bytes.len() * 8)
        .unwrap_or(0);
    emit_aux_debug(format_args!(
        "block={block} parse start={block_start} syntax_end={syntax_end} end={} syntax_bits={} skip_bits={skip_bits} spx={} spxbegf={} spx_begin_sbnd={} chbwcod={:?} chexp={:?} lfeexp={}",
        reader.position(),
        syntax_end - block_start,
        state.spx_in_use as u8,
        state.spxbegf,
        state.spx_begin_subbnd,
        state.chbwcod,
        audio_frame.channel_exponent_strategy[block],
        audio_frame
            .lfe_exponent_strategy
            .get(block)
            .copied()
            .unwrap_or(false) as u8,
    ));

    Ok(skip_field)
}

fn skip_conditional_bits(reader: &mut BitReader<'_>, bits: usize) -> Result<(), ParseError> {
    if reader.read_bit().ok_or(ParseError::ShortPacket)? {
        reader.skip_bits(bits).ok_or(ParseError::ShortPacket)?;
    }
    Ok(())
}

fn read_legacy_ac3_coupling_strategy(
    reader: &mut BitReader<'_>,
    block: usize,
    channel_mode: u8,
    fullband_channels: usize,
    audio_frame: &mut AudioFrameInfo,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    let update = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    if block == 0 && !update {
        return Err(ParseError::InvalidHeader("cplstrat"));
    }
    audio_frame.coupling_strategy_updates[block] = update;
    if update {
        let in_use = reader.read_bit().ok_or(ParseError::ShortPacket)?;
        // Legacy AC-3 transmits cplstre/cplinu in every audblk regardless of
        // acmod — mono and dual-mono included (skipping them desyncs the whole
        // block). Coupling itself needs two full-bandwidth channels, so
        // cplinu=1 there is invalid data (FFmpeg errors identically).
        if in_use && channel_mode <= 1 {
            return Err(ParseError::InvalidHeader("cpl-mono"));
        }
        audio_frame.coupling_in_use[block] = in_use;
        state.ecplinu = false;
        if in_use {
            // Legacy AC-3 transmits `chincpl` per fbw channel even in 2/0 stereo;
            // only E-AC-3 forces both stereo channels into coupling without a bit
            // (FFmpeg ac3dec.c gates the no-read force path on `s->eac3`). Reading
            // it unconditionally here keeps the bitstream aligned for 2/0 AC-3.
            for channel in 0..fullband_channels {
                state.chincpl[channel] = reader.read_bit().ok_or(ParseError::ShortPacket)?;
            }

            state.phsflginu = if channel_mode == 2 {
                reader.read_bit().ok_or(ParseError::ShortPacket)?
            } else {
                false
            };
            state.cplbegf = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as usize;
            state.cplendf = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as usize;
            // The coupled subband range is [cplbegf, cplendf + 3), so
            // `cplendf < cplbegf` alone is legal (high-band coupling with up to
            // 2 subbands). Only an empty range is invalid, and it must be a
            // hard error: bailing out mid-syntax would desync every field
            // after cplbndstrc (FFmpeg ac3dec.c rejects
            // `cpl_start_subband >= cpl_end_subband` the same way).
            if state.cplbegf >= state.cplendf + 3 {
                return Err(ParseError::InvalidHeader("cpl-band-range"));
            }
            state.ncplsubnd = 3 + state.cplendf - state.cplbegf;
            state.ncplbnd = state.ncplsubnd;
            for band in 1..state.ncplsubnd {
                let index = state.cplbegf + band;
                let band_reuse = reader.read_bit().ok_or(ParseError::ShortPacket)?;
                let Some(slot) = state.cpl_band_struct.get_mut(index) else {
                    return Err(ParseError::InvalidHeader("cplbndstrc"));
                };
                *slot = band_reuse;
                if band_reuse {
                    state.ncplbnd -= 1;
                }
            }
        } else {
            state.clear_coupling();
        }
    } else {
        audio_frame.coupling_in_use[block] = audio_frame.coupling_in_use[block - 1];
    }

    Ok(())
}

fn read_legacy_ac3_exponent_strategies(
    reader: &mut BitReader<'_>,
    block: usize,
    fullband_channels: usize,
    lfe_on: bool,
    audio_frame: &mut AudioFrameInfo,
) -> Result<(), ParseError> {
    if audio_frame.coupling_in_use[block] {
        audio_frame.coupling_exponent_strategy[block] = Some(ExpStrategy::from_bits(
            reader.read_bits(2).ok_or(ParseError::ShortPacket)?,
        )?);
    } else {
        audio_frame.coupling_exponent_strategy[block] = None;
    }

    for channel in 0..fullband_channels {
        audio_frame.channel_exponent_strategy[block][channel] =
            ExpStrategy::from_bits(reader.read_bits(2).ok_or(ParseError::ShortPacket)?)?;
    }
    if lfe_on {
        audio_frame.lfe_exponent_strategy[block] =
            reader.read_bit().ok_or(ParseError::ShortPacket)?;
    }

    Ok(())
}

fn decode_coupling_coordinate(exponent: i32, mantissa: i32, master_coord: i32) -> f32 {
    let shift = if exponent != 15 {
        15 - exponent - master_coord
    } else {
        15 - master_coord
    };
    let base = if exponent != 15 {
        mantissa + 16
    } else {
        mantissa
    };
    let scaled = if shift >= 0 {
        base.checked_shl(shift as u32).unwrap_or(0)
    } else {
        base >> (-shift) as u32
    };
    scaled as f32 / 131_072.0
}

fn coupling_start_mantissa(state: &BlockSyntaxState) -> usize {
    37 + 12 * state.cplbegf
}

fn read_coupling_leak_info(
    reader: &mut BitReader<'_>,
    coupling_in_use: bool,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    if !coupling_in_use {
        return Ok(());
    }

    let coupling_leak_present = if state.first_cpl_leak {
        state.first_cpl_leak = false;
        true
    } else {
        reader.read_bit().ok_or(ParseError::ShortPacket)?
    };
    if coupling_leak_present {
        state.cpl_fast_leak =
            ((reader.read_bits(3).ok_or(ParseError::ShortPacket)? as i32) << 8) + 768;
        state.cpl_slow_leak =
            ((reader.read_bits(3).ok_or(ParseError::ShortPacket)? as i32) << 8) + 768;
    }

    Ok(())
}

fn read_legacy_ac3_coupling_leak_info(
    reader: &mut BitReader<'_>,
    coupling_in_use: bool,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    if !coupling_in_use {
        return Ok(());
    }

    if reader.read_bit().ok_or(ParseError::ShortPacket)? {
        state.cpl_fast_leak =
            ((reader.read_bits(3).ok_or(ParseError::ShortPacket)? as i32) << 8) + 768;
        state.cpl_slow_leak =
            ((reader.read_bits(3).ok_or(ParseError::ShortPacket)? as i32) << 8) + 768;
    }

    Ok(())
}

fn coupling_end_mantissa(state: &BlockSyntaxState) -> Result<usize, ParseError> {
    if state.ecplinu {
        let begin = *ECPL_SUBBAND_TAB
            .get(state.cplbegf)
            .ok_or(ParseError::InvalidHeader("ecplbegf"))?;
        let end = *ECPL_SUBBAND_TAB
            .get(state.cplendf)
            .ok_or(ParseError::InvalidHeader("ecplendf"))?;
        if end < begin {
            return Err(ParseError::InvalidHeader("ecplendf"));
        }
        Ok(end)
    } else {
        Ok(37 + 12 * (state.cplendf + 3))
    }
}

fn allocate_coupling_channel(state: &mut BlockSyntaxState, aht: bool) -> Result<(), ParseError> {
    let cplendmant = coupling_end_mantissa(state)?;
    let coupling_snr_offset = (((state.csnr_offset - 15) << 4) + state.cpl_fsnr_offset) << 2;
    if state.csnr_offset == 0 && state.cpl_fsnr_offset == 0 {
        state.coupling_allocation.clear_bap();
        return Ok(());
    }

    state.coupling_allocation.allocate(
        coupling_start_mantissa(state),
        cplendmant,
        state.cpl_fgain_code,
        coupling_snr_offset,
        state.bit_allocation_params,
        state.sample_rate_index,
        &state.coupling_delta_bit_allocation,
        state.cpl_fast_leak,
        state.cpl_slow_leak,
        aht,
    )
}

fn apply_standard_coupling(
    state: &BlockSyntaxState,
    channel: usize,
    coeffs: &mut [f32; 256],
    coupling_coeffs: &[f32; 256],
) {
    let mut used_band = 0usize;
    for subband in 0..state.ncplsubnd {
        if subband != 0
            && !state
                .cpl_band_struct
                .get(state.cplbegf + subband)
                .copied()
                .unwrap_or(false)
        {
            used_band += 1;
        }
        let gain = state.coupling_coordinates[channel]
            .get(used_band)
            .copied()
            .unwrap_or_default();
        let offset = (state.cplbegf + subband) * 12 + 37;
        for bin in 0..12 {
            coeffs[bin + offset] = coupling_coeffs[bin + offset] * gain;
        }
    }
}

fn read_spx(
    reader: &mut BitReader<'_>,
    block: usize,
    channel_mode: u8,
    fullband_channels: usize,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    let spx_strategy_updates = if block == 0 {
        true
    } else {
        reader.read_bit().ok_or(ParseError::ShortPacket)?
    };
    if spx_strategy_updates {
        if reader.read_bit().ok_or(ParseError::ShortPacket)? {
            state.spx_in_use = true;
            if channel_mode == 1 {
                for in_use in &mut state.chinspx {
                    *in_use = false;
                }
                if !state.chinspx.is_empty() {
                    state.chinspx[0] = true;
                }
            } else {
                for channel in 0..fullband_channels {
                    state.chinspx[channel] = reader.read_bit().ok_or(ParseError::ShortPacket)?;
                }
            }
            let spxstrtf = reader.read_bits(2).ok_or(ParseError::ShortPacket)? as usize;
            state.spxbegf = reader.read_bits(3).ok_or(ParseError::ShortPacket)? as usize;
            let spxendf = reader.read_bits(3).ok_or(ParseError::ShortPacket)? as usize;
            let SpxLayout {
                begin_subbnd,
                end_subbnd,
            } = spx_layout(spxstrtf, state.spxbegf, spxendf)?;
            state.spx_begin_subbnd = begin_subbnd;
            state.spx_end_subbnd = end_subbnd;
            state.spx_dst_start_freq = spxstrtf * 12 + 25;
            state.spx_dst_end_freq = end_subbnd * 12 + 25;

            // Banding structure (TS 102 366 clause E.2.6.2): reset to the
            // default table on block 0, optionally overridden from the
            // bitstream, and persistent across the remaining blocks.
            if block == 0 {
                state.spx_band_struct = DEF_SPX_BNDSTRC;
            }
            if reader.read_bit().ok_or(ParseError::ShortPacket)? {
                for subbnd in (begin_subbnd + 1)..end_subbnd {
                    let merged = reader.read_bit().ok_or(ParseError::ShortPacket)?;
                    let Some(slot) = state.spx_band_struct.get_mut(subbnd) else {
                        return Err(ParseError::InvalidHeader("spxbndstrc"));
                    };
                    *slot = merged;
                }
            }
            state.spx_band_sizes.clear();
            state.spx_band_sizes.push(12);
            for subbnd in (begin_subbnd + 1)..end_subbnd {
                if state.spx_band_struct.get(subbnd).copied().unwrap_or(false) {
                    if let Some(last) = state.spx_band_sizes.last_mut() {
                        *last += 12;
                    }
                } else {
                    state.spx_band_sizes.push(12);
                }
            }
            state.nspxbnds = state.spx_band_sizes.len();
        } else {
            state.clear_spx();
        }
    }

    if state.spx_in_use {
        for channel in 0..fullband_channels {
            if state.chinspx[channel] {
                let coordinates_present = if state.first_spx_coords[channel] {
                    state.first_spx_coords[channel] = false;
                    true
                } else {
                    reader.read_bit().ok_or(ParseError::ShortPacket)?
                };
                if coordinates_present {
                    // spxblnd (5), mstrspxco (2), then per band spxcoexp (4)
                    // and spxcomant (2): TS 102 366 clause E.1.2.4.
                    let spxblnd = reader.read_bits(5).ok_or(ParseError::ShortPacket)? as u8;
                    let mstrspxco = reader.read_bits(2).ok_or(ParseError::ShortPacket)? as u8;
                    let bands = state.nspxbnds.min(SPX_MAX_SUBBANDS);
                    let mut spxcoexp = [0u8; SPX_MAX_SUBBANDS];
                    let mut spxcomant = [0u8; SPX_MAX_SUBBANDS];
                    for band in 0..bands {
                        spxcoexp[band] = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as u8;
                        spxcomant[band] = reader.read_bits(2).ok_or(ParseError::ShortPacket)? as u8;
                    }
                    while state.spx_signal_blend.len() <= channel {
                        state.spx_signal_blend.push(Vec::new());
                    }
                    let mut scales = std::mem::take(&mut state.spx_signal_blend[channel]);
                    scales.clear();
                    scales.resize(bands, 0.0);
                    spx_band_scales(
                        &SpxLayout {
                            begin_subbnd: state.spx_begin_subbnd,
                            end_subbnd: state.spx_end_subbnd,
                        },
                        state.spx_band_sizes.get(..bands).unwrap_or(&[]),
                        spxblnd,
                        mstrspxco,
                        &spxcoexp[..bands],
                        &spxcomant[..bands],
                        &mut scales,
                    );
                    state.spx_signal_blend[channel] = scales;
                }
            } else {
                state.first_spx_coords[channel] = true;
            }
        }
    }

    Ok(())
}

/// Spectral extension sub-band range derived from one SPX strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpxLayout {
    /// `spx_begin_subbnd`: the first spectral extension sub-band.
    begin_subbnd: usize,
    /// `spx_end_subbnd`: one past the last spectral extension sub-band.
    end_subbnd: usize,
}

/// First transform coefficient of spectral extension sub-band `subbnd`
/// (`spxbandtable[]`, TS 102 366 Table E.2.11: 12 coefficients per sub-band
/// from coefficient 25; entry 17 is the end of the last sub-band).
const fn spx_band_start(subbnd: usize) -> usize {
    25 + 12 * subbnd
}

/// Derive the spectral extension sub-band range from the transmitted
/// frequency codes and check it against the copy start.
fn spx_layout(spxstrtf: usize, spxbegf: usize, spxendf: usize) -> Result<SpxLayout, ParseError> {
    // spx_begin_subbnd from spxbegf (clause E.1.3.3.5) and spx_end_subbnd
    // from spxendf (clause E.1.3.3.6); Table E.2.11 lists both mappings.
    let begin_subbnd = if spxbegf < 6 {
        spxbegf + 2
    } else {
        spxbegf * 2 - 3
    };
    let end_subbnd = if spxendf < 3 {
        spxendf + 5
    } else {
        spxendf * 2 + 3
    };
    // The extension region must hold at least one sub-band and stay inside
    // Table E.2.11 (clause E.2.6.2).
    if begin_subbnd >= end_subbnd || end_subbnd > SPX_MAX_SUBBANDS {
        return Err(ParseError::InvalidHeader("spx-range"));
    }
    // The translation copies from copystartmant = spxbandtable[spxstrtf] up to
    // copyendmant = spxbandtable[spx_begin_subbnd] (clause E.2.6.4.1): an
    // empty copy region leaves nothing to translate.
    if spx_band_start(spxstrtf) >= spx_band_start(begin_subbnd) {
        return Err(ParseError::InvalidHeader("spx-copy-start"));
    }
    Ok(SpxLayout {
        begin_subbnd,
        end_subbnd,
    })
}

/// One channel's per-band spectral extension scale factors: for each SPX
/// band, the signal blending factor (clause E.2.6.4.2.1) times the SPX
/// coordinate (clause E.2.6.3) times the fixed gain of 32 (clause
/// E.2.6.4.3). The noise path of clause E.2.6.4.2 is not modelled.
fn spx_band_scales(
    layout: &SpxLayout,
    band_sizes: &[usize],
    spxblnd: u8,
    mstrspxco: u8,
    spxcoexp: &[u8],
    spxcomant: &[u8],
    scales: &mut [f32],
) {
    // Clause E.2.6.4.2.1: noffset = spxblnd / 32; each band's noise ratio is
    // its mid-point over spxbandtable[spx_end_subbnd], less noffset, clamped
    // to [0, 1]; the signal keeps sqrt(1 - nratio).
    let noffset = f32::from(spxblnd) / 32.0;
    let end_bin = spx_band_start(layout.end_subbnd) as f32;
    let master_shift = 3 * u32::from(mstrspxco & 3);
    let mut spxmant = spx_band_start(layout.begin_subbnd);
    for (((scale, &band_size), &exponent), &mantissa) in scales
        .iter_mut()
        .zip(band_sizes)
        .zip(spxcoexp)
        .zip(spxcomant)
    {
        let mid_point = spxmant as f32 + 0.5 * band_size as f32;
        let nratio = (mid_point / end_bin - noffset).clamp(0.0, 1.0);
        let signal_blend = (1.0 - nratio).sqrt();
        spxmant += band_size;

        // Clause E.2.6.3: the mantissa is spxcomant / 4 when the exponent is
        // 15, otherwise (spxcomant + 4) / 8 (implicit leading one); the
        // coordinate is that mantissa shifted right by spxcoexp + 3 *
        // mstrspxco. Folding in the gain of 32 of clause E.2.6.4.3 makes the
        // mantissa factor 8 * spxcomant or 4 * (spxcomant + 4), and the
        // shift at most 15 + 9 = 24, so every step but the blend is exact.
        let exponent = u32::from(exponent & 0x0f);
        let mantissa = u32::from(mantissa & 3);
        let scaled_mantissa = if exponent == 15 {
            8 * mantissa
        } else {
            4 * (mantissa + 4)
        };
        let coordinate = scaled_mantissa as f32 / (1u32 << (exponent + master_shift)) as f32;
        *scale = signal_blend * coordinate;
    }
    // Bands the inputs do not cover (mismatched lengths) carry no signal.
    let written = band_sizes.len().min(spxcoexp.len()).min(spxcomant.len());
    if let Some(rest) = scales.get_mut(written..) {
        rest.fill(0.0);
    }
}

fn read_coupling_strategy(
    reader: &mut BitReader<'_>,
    block: usize,
    channel_mode: u8,
    fullband_channels: usize,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    if channel_mode <= 1 {
        state.clear_coupling();
        return Ok(());
    }

    if audio_frame.coupling_strategy_updates[block] {
        if audio_frame.coupling_in_use[block] {
            state.ecplinu = reader.read_bit().ok_or(ParseError::ShortPacket)?;
            if channel_mode == 2 {
                for in_use in &mut state.chincpl {
                    *in_use = true;
                }
            } else {
                for channel in 0..fullband_channels {
                    state.chincpl[channel] = reader.read_bit().ok_or(ParseError::ShortPacket)?;
                }
            }

            if state.ecplinu {
                // TODO: Walk enhanced coupling (`ecplinu`) instead of falling back to frame-scan.
                state.clear_coupling();
                return Ok(());
            }

            state.phsflginu = if channel_mode == 2 {
                reader.read_bit().ok_or(ParseError::ShortPacket)?
            } else {
                false
            };
            state.cplbegf = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as usize;
            state.cplendf = if !state.spx_in_use {
                reader.read_bits(4).ok_or(ParseError::ShortPacket)? as usize
            } else if state.spxbegf < 6 {
                state.spxbegf.saturating_sub(2)
            } else {
                state.spxbegf * 2 - 7
            };

            // Same range rule as legacy AC-3: coupled subbands span
            // [cplbegf, cplendf + 3), so only an empty range is invalid, and
            // continuing after clearing coupling would desync the remaining
            // block syntax.
            if state.cplbegf >= state.cplendf + 3 {
                return Err(ParseError::InvalidHeader("cpl-band-range"));
            }

            state.ncplsubnd = 3 + state.cplendf - state.cplbegf;
            state.ncplbnd = state.ncplsubnd;

            if reader.read_bit().ok_or(ParseError::ShortPacket)? {
                for band in 1..state.ncplsubnd {
                    let index = state.cplbegf + band;
                    let band_reuse = reader.read_bit().ok_or(ParseError::ShortPacket)?;
                    let Some(slot) = state.cpl_band_struct.get_mut(index) else {
                        return Err(ParseError::InvalidHeader("cplbndstrc"));
                    };
                    *slot = band_reuse;
                    if band_reuse {
                        state.ncplbnd -= 1;
                    }
                }
            } else {
                for band in 1..state.ncplsubnd {
                    let index = state.cplbegf + band;
                    if state.cpl_band_struct.get(index).copied().unwrap_or(false) {
                        state.ncplbnd -= 1;
                    }
                }
            }
        } else {
            state.clear_coupling();
        }
    }

    Ok(())
}

fn read_coupling_coordinates(
    reader: &mut BitReader<'_>,
    block: usize,
    channel_mode: u8,
    fullband_channels: usize,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    if !audio_frame.coupling_in_use[block] {
        return Ok(());
    }
    if state.ecplinu {
        // TODO: Walk enhanced coupling coordinates instead of falling back to frame-scan.
        state.clear_coupling();
        return Ok(());
    }

    let mut stereo_phase_flags_required = false;
    for channel in 0..fullband_channels {
        if state.chincpl[channel] {
            let coordinates_present = if state.first_cpl_coords[channel] {
                state.first_cpl_coords[channel] = false;
                true
            } else {
                reader.read_bit().ok_or(ParseError::ShortPacket)?
            };
            if coordinates_present {
                let master_coord = reader.read_bits(2).ok_or(ParseError::ShortPacket)? as i32 * 3;
                for band in 0..state.ncplbnd {
                    let exponent = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
                    let mantissa = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
                    state.coupling_coordinates[channel][band] =
                        decode_coupling_coordinate(exponent, mantissa, master_coord);
                }
                stereo_phase_flags_required |= channel_mode == 2;
            }
        } else {
            state.first_cpl_coords[channel] = true;
        }
    }

    read_stereo_coupling_phase_flags(reader, channel_mode, stereo_phase_flags_required, state)?;

    Ok(())
}

fn read_legacy_ac3_coupling_coordinates(
    reader: &mut BitReader<'_>,
    block: usize,
    channel_mode: u8,
    fullband_channels: usize,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    if !audio_frame.coupling_in_use[block] {
        return Ok(());
    }

    let mut stereo_phase_flags_required = false;
    for channel in 0..fullband_channels {
        if state.chincpl[channel] {
            let coordinates_present = reader.read_bit().ok_or(ParseError::ShortPacket)?;
            if coordinates_present {
                let master_coord = reader.read_bits(2).ok_or(ParseError::ShortPacket)? as i32 * 3;
                for band in 0..state.ncplbnd {
                    let exponent = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
                    let mantissa = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
                    state.coupling_coordinates[channel][band] =
                        decode_coupling_coordinate(exponent, mantissa, master_coord);
                }
                stereo_phase_flags_required |= channel_mode == 2;
            }
        }
    }

    read_stereo_coupling_phase_flags(reader, channel_mode, stereo_phase_flags_required, state)?;

    Ok(())
}

/// Consume the stereo coupling phase flags and apply them (A/52 §5.4.3.7).
///
/// In 2/0 mode with `phsflginu` set and at least one channel's coupling
/// coordinates present this block, the bitstream carries one `phsflg` bit per
/// coupling band. A set flag phase-inverts the right channel's (index 1)
/// coupling coordinate for that band, so the channel is multiplied by a negative
/// gain in `apply_standard_coupling`. The bits must be consumed even when no
/// inversion is applied, to keep the block bit-aligned.
fn read_stereo_coupling_phase_flags(
    reader: &mut BitReader<'_>,
    channel_mode: u8,
    stereo_phase_flags_required: bool,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    if channel_mode != 2 || !state.phsflginu || !stereo_phase_flags_required {
        return Ok(());
    }
    for band in 0..state.ncplbnd {
        let invert = reader.read_bit().ok_or(ParseError::ShortPacket)?;
        if invert {
            if let Some(coord) = state.coupling_coordinates.get_mut(1).and_then(|c| c.get_mut(band))
            {
                *coord = -*coord;
            }
        }
    }
    Ok(())
}

/// Stereo rematrixing strategy and flags (`rematstr`, `rematflg[rbnd]`),
/// present only in 2/0 mode.
fn read_rematrixing(
    reader: &mut BitReader<'_>,
    block: usize,
    channel_mode: u8,
    is_eac3: bool,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    if channel_mode != 2 {
        return Ok(());
    }
    // rematstr (clause 4.4.3.19): always 1 in E-AC-3 block 0, where it is not
    // transmitted (clause E.1.2.4); a 1-bit field otherwise. When it is 0 the
    // previous band count and flags stay in force. Legacy AC-3 forbids 0 in
    // block 0; the previous values are then simply kept.
    let rematstr = if is_eac3 && block == 0 {
        true
    } else {
        reader.read_bit().ok_or(ParseError::ShortPacket)?
    };
    if !rematstr {
        return Ok(());
    }
    // nrematbd: Table 4.10 for standard coupling, extended by clause E.2.3.2
    // for spectral extension (E-AC-3 only). Enhanced coupling is never active
    // here (`ecplinu` is not decoded), so its branch of E.2.3.2 is not needed.
    let coupling_in_use = audio_frame
        .coupling_in_use
        .get(block)
        .copied()
        .unwrap_or(false);
    let bands = if coupling_in_use {
        match state.cplbegf {
            0 => 2,
            1 | 2 => 3,
            _ => 4,
        }
    } else if is_eac3 && state.spx_in_use {
        if state.spxbegf < 2 { 3 } else { 4 }
    } else {
        4
    };
    for flag in &mut state.rematrixing_flags[..bands] {
        *flag = reader.read_bit().ok_or(ParseError::ShortPacket)?;
    }
    state.num_rematrixing_bands = bands;
    Ok(())
}

fn read_exponents(
    reader: &mut BitReader<'_>,
    block: usize,
    fullband_channels: usize,
    lfe_on: bool,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
) -> Result<BlockAllocationInfo, ParseError> {
    for channel in 0..fullband_channels {
        if audio_frame.channel_exponent_strategy[block][channel] != ExpStrategy::Reuse
            && !state.chincpl[channel]
            && !state.chinspx[channel]
        {
            state.chbwcod[channel] = reader.read_bits(6).ok_or(ParseError::ShortPacket)? as u8;
        }
    }

    let cplstrtmant = 37 + 12 * state.cplbegf;
    let cplendmant = 37 + 12 * (state.cplendf + 3);
    if audio_frame.coupling_in_use[block] {
        if state.ecplinu {
            // TODO: Derive exponent group sizes for enhanced coupling instead of falling back.
            state.clear_coupling();
            return Ok(BlockAllocationInfo::new(
                &[0; MAX_FULLBAND_CHANNELS][..fullband_channels],
            ));
        }
        if let Some(strategy) = audio_frame.coupling_exponent_strategy[block] {
            // Reuse means no exponent payload at all — neither the absolute
            // exponent nor any grouped data. Per FFmpeg ac3dec.c:1109, the
            // absexp + decode_exponents call is gated on `strategy != REUSE`.
            if strategy != ExpStrategy::Reuse {
                // Coupling uses (end - start) / (3 << (strategy - 1)) per FFmpeg
                // ac3dec.c:1086, which differs from the fullband formula on D15
                // (no `+ group_size - 4` adjust).
                let cpl_range = cplendmant.saturating_sub(cplstrtmant);
                let group_size = match strategy {
                    ExpStrategy::Reuse => 0,
                    ExpStrategy::D15 => 3,
                    ExpStrategy::D25 => 6,
                    ExpStrategy::D45 => 12,
                };
                let ncplgrps = if group_size == 0 {
                    0
                } else {
                    cpl_range / group_size
                };
                state.coupling_allocation.read_coupling_exponents(
                    reader,
                    strategy,
                    cplstrtmant,
                    cplendmant,
                    ncplgrps,
                )?;
            }
        }
    }

    for channel in 0..fullband_channels {
        // Per FFmpeg ac3dec.c "channel bandwidth": the end mantissa is chosen
        // from this channel's own coupling / SPX flags, and is only refreshed
        // when the channel transmits new exponents — a `Reuse` block keeps the
        // previous block's value. Deriving it from the frame-wide `spx_in_use`
        // instead of the per-channel `chinspx` made every non-SPX channel in an
        // SPX frame read its exponent groups against the wrong end mantissa
        // (the 6-bit chbwcod was parsed and then discarded), desyncing the
        // block.
        if audio_frame.channel_exponent_strategy[block][channel] == ExpStrategy::Reuse {
            continue;
        }

        let endmant = if state.ecplinu {
            // TODO: Derive `endmant` for enhanced coupling instead of falling back.
            state.spx_begin_subbnd * 12 + 25
        } else if state.chincpl[channel] {
            cplstrtmant
        } else if state.chinspx[channel] {
            state.spx_begin_subbnd * 12 + 25
        } else {
            if state.chbwcod[channel] > 60 {
                return Err(ParseError::InvalidHeader("chbwcod"));
            }
            (state.chbwcod[channel] as usize + 12) * 3 + 37
        };

        state.channel_end_mantissas[channel] = endmant;
        let group_count = grouped_exponent_count(
            endmant,
            audio_frame.channel_exponent_strategy[block][channel],
        )?;
        state.channel_allocations[channel].read_channel_exponents(
            reader,
            audio_frame.channel_exponent_strategy[block][channel],
            group_count,
            endmant,
        )?;
    }
    let allocation = BlockAllocationInfo::new(&state.channel_end_mantissas);

    if lfe_on
        && audio_frame
            .lfe_exponent_strategy
            .get(block)
            .copied()
            .unwrap_or(false)
    {
        if let Some(lfe_allocation) = state.lfe_allocation.as_mut() {
            lfe_allocation.read_lfe_exponents(reader)?;
        }
    }

    Ok(allocation)
}

fn read_bit_allocation_params(
    reader: &mut BitReader<'_>,
    block: usize,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    if audio_frame.bit_allocation_mode_enabled {
        if reader.read_bit().ok_or(ParseError::ShortPacket)? {
            state.bit_allocation_params = BitAllocationParams {
                slow_decay_code: reader.read_bits(2).ok_or(ParseError::ShortPacket)? as usize,
                fast_decay_code: reader.read_bits(2).ok_or(ParseError::ShortPacket)? as usize,
                slow_gain_code: reader.read_bits(2).ok_or(ParseError::ShortPacket)? as usize,
                db_per_bit_code: reader.read_bits(2).ok_or(ParseError::ShortPacket)? as usize,
                floor_code: reader.read_bits(3).ok_or(ParseError::ShortPacket)? as usize,
            };
        }
    } else if block == 0 {
        // Per FFmpeg eac3dec.c:387-394 — when bit_allocation_syntax is disabled at
        // frame level, set default bit-allocation parameters ONCE per frame using
        // specific table indices (NOT the zero default).
        state.bit_allocation_params = BitAllocationParams {
            slow_decay_code: 2,
            fast_decay_code: 1,
            slow_gain_code: 1,
            db_per_bit_code: 2,
            floor_code: 7,
        };
    }
    Ok(())
}

fn read_snr_offsets(
    reader: &mut BitReader<'_>,
    block: usize,
    frame_type: FrameType,
    fullband_channels: usize,
    lfe_on: bool,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    if matches!(frame_type, FrameType::LegacyAc3) {
        if !reader.read_bit().ok_or(ParseError::ShortPacket)? {
            return Ok(());
        }
        state.csnr_offset = reader.read_bits(6).ok_or(ParseError::ShortPacket)? as i32;
        if audio_frame.coupling_in_use[block] {
            state.cpl_fsnr_offset = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
            state.cpl_fgain_code = reader.read_bits(3).ok_or(ParseError::ShortPacket)? as u8;
        }
        for channel in 0..fullband_channels {
            state.channel_fsnr_offsets[channel] =
                reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
            state.channel_fgain_codes[channel] =
                reader.read_bits(3).ok_or(ParseError::ShortPacket)? as u8;
        }
        if lfe_on {
            state.lfe_fsnr_offset = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
            state.lfe_fgain_code = reader.read_bits(3).ok_or(ParseError::ShortPacket)? as u8;
        }
        return Ok(());
    }

    if audio_frame.snr_offset_strategy == 0 {
        state.csnr_offset = audio_frame.frame_csnr_offset.unwrap_or_default() as i32;
        let fsnr = audio_frame.frame_fsnr_offset.unwrap_or_default() as i32;
        state.cpl_fsnr_offset = fsnr;
        for offset in &mut state.channel_fsnr_offsets {
            *offset = fsnr;
        }
        if lfe_on {
            state.lfe_fsnr_offset = fsnr;
        }
        return Ok(());
    }

    // E-AC-3 transmits per-block SNR offsets only in block 0, behind a
    // presence flag; later blocks carry nothing and keep block 0's values
    // (FFmpeg ac3dec.c: `if (!s->eac3 || !blk)`).
    if block != 0 {
        return Ok(());
    }
    if !reader.read_bit().ok_or(ParseError::ShortPacket)? {
        return Ok(());
    }

    state.csnr_offset = reader.read_bits(6).ok_or(ParseError::ShortPacket)? as i32;
    match audio_frame.snr_offset_strategy {
        1 => {
            let block_fsnr = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
            state.cpl_fsnr_offset = block_fsnr;
            for offset in &mut state.channel_fsnr_offsets {
                *offset = block_fsnr;
            }
            if lfe_on {
                state.lfe_fsnr_offset = block_fsnr;
            }
        }
        2 => {
            if audio_frame.coupling_in_use[block] {
                state.cpl_fsnr_offset = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
            }
            for channel in 0..fullband_channels {
                state.channel_fsnr_offsets[channel] =
                    reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
            }
            if lfe_on {
                state.lfe_fsnr_offset = reader.read_bits(4).ok_or(ParseError::ShortPacket)? as i32;
            }
        }
        _ => {}
    }
    Ok(())
}

fn read_frame_gain_codes(
    reader: &mut BitReader<'_>,
    block: usize,
    fullband_channels: usize,
    lfe_on: bool,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    let frame_gain_present = audio_frame.frame_gain_syntax_enabled
        && reader.read_bit().ok_or(ParseError::ShortPacket)?;
    if frame_gain_present {
        if audio_frame.coupling_in_use[block] {
            state.cpl_fgain_code = reader.read_bits(3).ok_or(ParseError::ShortPacket)? as u8;
        }
        for channel in 0..fullband_channels {
            state.channel_fgain_codes[channel] =
                reader.read_bits(3).ok_or(ParseError::ShortPacket)? as u8;
        }
        if lfe_on {
            state.lfe_fgain_code = reader.read_bits(3).ok_or(ParseError::ShortPacket)? as u8;
        }
    } else if block == 0 {
        // Per FFmpeg ac3dec.c:1162 — for E-AC-3 with no per-block fast-gain flag,
        // reset to default ONLY on block 0. Subsequent blocks keep the previous
        // fgain values to allow them to persist across the frame.
        state.cpl_fgain_code = 4;
        for fgain in &mut state.channel_fgain_codes {
            *fgain = 4;
        }
        if lfe_on {
            state.lfe_fgain_code = 4;
        }
    }
    Ok(())
}

fn read_delta_bit_allocation(
    reader: &mut BitReader<'_>,
    block: usize,
    fullband_channels: usize,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
) -> Result<(), ParseError> {
    if !audio_frame.delta_bit_allocation_enabled
        || !reader.read_bit().ok_or(ParseError::ShortPacket)?
    {
        return Ok(());
    }

    let coupling_mode = if audio_frame.coupling_in_use[block] {
        let mode = DeltaBitAllocationMode::from_bits(
            reader.read_bits(2).ok_or(ParseError::ShortPacket)? as u8,
        )?;
        state.coupling_delta_bit_allocation.mode = mode;
        Some(mode)
    } else {
        None
    };

    for channel in 0..fullband_channels {
        state.channel_delta_bit_allocation[channel].mode = DeltaBitAllocationMode::from_bits(
            reader.read_bits(2).ok_or(ParseError::ShortPacket)? as u8,
        )?;
    }

    if coupling_mode == Some(DeltaBitAllocationMode::NewInfoFollows) {
        state.coupling_delta_bit_allocation.read_segments(reader)?;
    }
    for channel in 0..fullband_channels {
        if state.channel_delta_bit_allocation[channel].mode
            == DeltaBitAllocationMode::NewInfoFollows
        {
            state.channel_delta_bit_allocation[channel].read_segments(reader)?;
        }
    }
    Ok(())
}

fn consume_block_mantissas(
    reader: &mut BitReader<'_>,
    block: usize,
    lfe_on: bool,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
    allocation: &BlockAllocationInfo,
) -> Result<(), ParseError> {
    if state.spx_in_use {
        // SPX channels only carry mantissas for the baseband portion (up to
        // spx_begin_subbnd * 12 + 25). count_mantissa_bits already uses the
        // truncated end_mantissa from read_exponents, so the bit accounting is
        // correct. The extension bands are filled by the SPX synthesis pass
        // during actual decode and don't consume mantissa bits here.
    }

    let mut mantissa_groups = MantissaGroupState::new_block();
    let mut total_mantissa_bits = 0usize;
    let first_coupled_channel = if audio_frame.coupling_in_use[block] {
        if !audio_frame.coupling_uses_aht {
            allocate_coupling_channel(state, false)?;
        } else if block == 0 {
            allocate_coupling_channel(state, true)?;
        }
        state.chincpl.iter().position(|in_use| *in_use)
    } else {
        None
    };
    for (channel, &end_mantissa) in allocation.channel_end_mantissas().iter().enumerate() {
        if end_mantissa > 256 {
            return Err(ParseError::InvalidHeader("mantissa-range"));
        }

        let uses_aht = audio_frame
            .channel_uses_aht
            .get(channel)
            .copied()
            .unwrap_or(false);
        let channel_snr_offset =
            (((state.csnr_offset - 15) << 4) + state.channel_fsnr_offsets[channel]) << 2;
        if (!uses_aht || block == 0)
            && state.csnr_offset == 0
            && state.channel_fsnr_offsets[channel] == 0
        {
            state.channel_allocations[channel].clear_bap();
        } else if !uses_aht || block == 0 {
            state.channel_allocations[channel].allocate(
                0,
                end_mantissa,
                state.channel_fgain_codes[channel],
                channel_snr_offset,
                state.bit_allocation_params,
                state.sample_rate_index,
                &state.channel_delta_bit_allocation[channel],
                0,
                0,
                uses_aht,
            )?;
        }

        if uses_aht {
            // AHT payloads have data-dependent length (GAQ escape codes), so
            // the walker decodes them for real instead of counting bits.
            let start_pos = reader.position();
            if block == 0 {
                state.channel_allocations[channel].decode_aht_mantissas(
                    reader,
                    0,
                    end_mantissa,
                    &mut state.aht_channel_pre_mantissas[channel],
                )?;
            }
            let mantissa_bits = reader.position() - start_pos;
            total_mantissa_bits += mantissa_bits;
            emit_aux_debug(format_args!(
                "block={block} ch={channel} endmant={end_mantissa} aht=1 mantissa_bits={mantissa_bits}",
            ));
        } else {
            let mantissa_bits = state.channel_allocations[channel].count_mantissa_bits(
                0,
                end_mantissa,
                &mut mantissa_groups,
            );
            total_mantissa_bits += mantissa_bits;
            emit_aux_debug(format_args!(
                "block={block} ch={channel} endmant={end_mantissa} csnr={} fsnr={} fgain={} mantissa_bits={mantissa_bits}",
                state.csnr_offset,
                state.channel_fsnr_offsets[channel],
                state.channel_fgain_codes[channel],
            ));
            reader
                .skip_bits(mantissa_bits)
                .ok_or(ParseError::ShortPacket)?;
        }

        if first_coupled_channel == Some(channel) {
            let cpl_start = coupling_start_mantissa(state);
            let cpl_end = coupling_end_mantissa(state)?;
            if audio_frame.coupling_uses_aht {
                let start_pos = reader.position();
                if block == 0 {
                    state.coupling_allocation.decode_aht_mantissas(
                        reader,
                        cpl_start,
                        cpl_end,
                        &mut state.aht_coupling_pre_mantissas,
                    )?;
                }
                let coupling_bits = reader.position() - start_pos;
                total_mantissa_bits += coupling_bits;
                emit_aux_debug(format_args!(
                    "block={block} cpl startmant={cpl_start} endmant={cpl_end} aht=1 mantissa_bits={coupling_bits}",
                ));
            } else {
                let coupling_bits = state.coupling_allocation.count_mantissa_bits(
                    cpl_start,
                    cpl_end,
                    &mut mantissa_groups,
                );
                total_mantissa_bits += coupling_bits;
                emit_aux_debug(format_args!(
                    "block={block} cpl startmant={cpl_start} endmant={cpl_end} csnr={} fsnr={} fgain={} mantissa_bits={coupling_bits}",
                    state.csnr_offset, state.cpl_fsnr_offset, state.cpl_fgain_code,
                ));
                reader
                    .skip_bits(coupling_bits)
                    .ok_or(ParseError::ShortPacket)?;
            }
        }
    }

    if lfe_on {
        if let Some(lfe_allocation) = state.lfe_allocation.as_mut() {
            let uses_aht = audio_frame.lfe_uses_aht;
            let lfe_snr_offset = (((state.csnr_offset - 15) << 4) + state.lfe_fsnr_offset) << 2;
            if (!uses_aht || block == 0) && state.csnr_offset == 0 && state.lfe_fsnr_offset == 0 {
                lfe_allocation.clear_bap();
            } else if !uses_aht || block == 0 {
                lfe_allocation.allocate(
                    0,
                    LFE_END_MANTISSA,
                    state.lfe_fgain_code,
                    lfe_snr_offset,
                    state.bit_allocation_params,
                    state.sample_rate_index,
                    &DeltaBitAllocationState::default(),
                    0,
                    0,
                    uses_aht,
                )?;
            }
            if uses_aht {
                let start_pos = reader.position();
                if block == 0 {
                    lfe_allocation.decode_aht_mantissas(
                        reader,
                        0,
                        LFE_END_MANTISSA,
                        &mut state.aht_lfe_pre_mantissas,
                    )?;
                }
                let mantissa_bits = reader.position() - start_pos;
                total_mantissa_bits += mantissa_bits;
                emit_aux_debug(format_args!(
                    "block={block} lfe endmant={} aht=1 mantissa_bits={mantissa_bits}",
                    LFE_END_MANTISSA,
                ));
            } else {
                let mantissa_bits =
                    lfe_allocation.count_mantissa_bits(0, LFE_END_MANTISSA, &mut mantissa_groups);
                total_mantissa_bits += mantissa_bits;
                emit_aux_debug(format_args!(
                    "block={block} lfe endmant={} csnr={} fsnr={} fgain={} mantissa_bits={mantissa_bits}",
                    LFE_END_MANTISSA,
                    state.csnr_offset,
                    state.lfe_fsnr_offset,
                    state.lfe_fgain_code,
                ));
                reader
                    .skip_bits(mantissa_bits)
                    .ok_or(ParseError::ShortPacket)?;
            }
        }
    }

    emit_aux_debug(format_args!(
        "block={block} total_mantissa_bits={total_mantissa_bits}"
    ));

    Ok(())
}

pub(crate) fn decode_core_pcm_frame_with_state(
    frame: &[u8],
    info: &AccessUnitInfo,
    state: &mut CoreDecodeState,
) -> Result<CorePcmFrame, ParseError> {
    let mut pcm = CorePcmFrame::empty();
    decode_core_pcm_frame_with_state_into(frame, info, state, &mut pcm, None)?;
    Ok(pcm)
}

/// What the inspection walk reads out of the audio blocks, recorded by a
/// decode that goes through the same syntax anyway.
#[derive(Debug, Default)]
struct BlockSideInfo {
    block_drc: Vec<BlockDrcInfo>,
    skip_fields: Vec<SkipFieldInfo>,
}

/// Decode one E-AC-3 access unit and describe it, reading its audio blocks
/// once.
///
/// [`inspect_access_unit_with_metadata_state`] walks every block - exponents,
/// bit allocation, mantissa bit counts - to find the skip fields that carry
/// the EMDF (and the per-block DRC words), and a decode then reads the same
/// blocks again. Here the decode records both on its way through, so the
/// result is the inspection's `AccessUnitInfo` plus the PCM for one pass over
/// the blocks instead of two.
///
/// Frames the decode does not walk the way the inspection does - a single
/// block or block start offsets (the inspection reads each block from its
/// declared start), or a buffer that is not exactly one frame (the inspection
/// reports its errors first) - take the two-pass path, which is what this
/// replaces and so gives the same result by construction.
pub(crate) fn decode_access_unit_with_metadata_state(
    data: &[u8],
    metadata_state: &mut MetadataParseState,
    aux_state: &mut AuxDataDecodeState,
    core_state: &mut CoreDecodeState,
    pcm: &mut CorePcmFrame,
) -> Result<AccessUnitInfo, ParseError> {
    let prefix = parse_access_unit_prefix(data)?;
    if data.len() != prefix.info.frame_size
        || prefix.info.num_blocks == 1
        || prefix.block_start_bit_offsets.is_some()
    {
        let info = inspect_access_unit_with_metadata_state(data, metadata_state, Some(aux_state))?;
        check_access_unit_size(data, &info)?;
        decode_core_pcm_frame_with_state_into(data, &info, core_state, pcm, None)?;
        return Ok(info);
    }

    let AccessUnitPrefix {
        frame,
        mut info,
        trailing_aux_data,
        ..
    } = prefix;
    let mut side = BlockSideInfo {
        block_drc: Vec::with_capacity(info.num_blocks as usize),
        skip_fields: Vec::new(),
    };
    decode_core_pcm_frame_with_state_into(frame, &info, core_state, pcm, Some(&mut side))?;
    info.aux_parse_status = if info.audio_frame.skip_field_syntax_enabled {
        AuxParseStatus::Extracted
    } else {
        AuxParseStatus::Disabled
    };
    info.block_drc = side.block_drc;
    info.skip_fields = side.skip_fields;
    finish_access_unit_info(&mut info, frame, trailing_aux_data, metadata_state);
    Ok(info)
}

/// The decoders take exactly one syncframe per access unit.
pub(crate) fn check_access_unit_size(
    access_unit: &[u8],
    info: &AccessUnitInfo,
) -> Result<(), ParseError> {
    if access_unit.len() < info.frame_size {
        return Err(ParseError::TruncatedFrame {
            expected: info.frame_size,
            available: access_unit.len(),
        });
    }
    if access_unit.len() != info.frame_size {
        return Err(ParseError::TrailingData {
            expected: info.frame_size,
            provided: access_unit.len(),
        });
    }
    Ok(())
}

fn decode_core_pcm_frame_with_state_into(
    frame: &[u8],
    info: &AccessUnitInfo,
    state: &mut CoreDecodeState,
    pcm: &mut CorePcmFrame,
    mut side: Option<&mut BlockSideInfo>,
) -> Result<(), ParseError> {
    // Dependent substreams are decoded here too (4 coded channels for a 7.1
    // extension); the caller remaps them to their real speaker positions via the
    // `dependent_channel_map` and merges them with the independent/AC-3 core.
    let sample_rate_index =
        sample_rate_index(info.sample_rate).ok_or(ParseError::InvalidHeader("sample-rate"))?;
    let trailing_aux = extract_trailing_aux_data(frame);
    let mut reader = BitReader::with_offset(frame, info.audio_frame.block_payload_start_bit_offset);
    reader.set_limit_bits(trailing_aux.start_bit_offset);

    let fullband_order = fullband_channel_order(info.channel_mode)?;
    if fullband_order.len() != info.fullband_channels as usize {
        return Err(ParseError::InvalidHeader("channel-mode"));
    }

    let frame_samples = info.num_blocks as usize * 256;
    pcm.sample_rate = info.sample_rate;
    pcm.fullband_channel_order.clear();
    pcm.fullband_channel_order.extend_from_slice(fullband_order);
    prepare_core_channel_storage(
        &mut pcm.fullband_channels,
        info.fullband_channels as usize,
        frame_samples,
    );
    prepare_lfe_channel_storage(&mut pcm.lfe_channel, info.lfe_on, frame_samples);
    state.reconfigure(
        info.fullband_channels as usize,
        info.lfe_on,
        sample_rate_index,
    );
    let CoreDecodeState {
        block_syntax,
        imdct,
        lfe_imdct,
        audio_frame,
        ..
    } = state;
    let block_syntax = block_syntax
        .as_mut()
        .ok_or(ParseError::InvalidHeader("core-decode-state"))?;

    // Per FFmpeg eac3dec.c:507-511 — at the end of `eac3_decode_audio_frame_header`
    // (i.e. once per access unit, before the block loop) reset the "first time
    // we see this state in the frame" flags so the first block of every frame
    // forces a fresh read of coupling coordinates / leak / SPX coordinates.
    // Without this reset, after the first frame harletty starts reading 1-bit
    // presence flags that FFmpeg unconditionally skips on block 0, accumulating
    // a per-frame bit drift that re-introduces parser desync in stateful
    // streaming decode (the live PipeWire chain) even when fresh per-frame
    // decoding in tests passes.
    for first in &mut block_syntax.first_cpl_coords {
        *first = true;
    }
    block_syntax.first_cpl_leak = true;
    for first in &mut block_syntax.first_spx_coords {
        *first = true;
    }

    let audio_frame = match audio_frame {
        Some(audio_frame) => {
            audio_frame.copy_from(&info.audio_frame);
            audio_frame
        }
        None => audio_frame.insert(info.audio_frame.clone()),
    };
    for block in 0..info.num_blocks as usize {
        decode_block_core_pcm(
            &mut reader,
            block,
            info,
            audio_frame,
            block_syntax,
            imdct,
            lfe_imdct.as_mut(),
            &mut pcm.fullband_channels,
            pcm.lfe_channel.as_mut(),
            side.as_deref_mut(),
        )?;
    }

    Ok(())
}

fn prepare_core_channel_storage(channels: &mut Vec<Vec<f32>>, count: usize, samples: usize) {
    channels.resize_with(count, Vec::new);
    if channels.len() > count {
        channels.truncate(count);
    }
    for channel in channels.iter_mut() {
        if channel.len() != samples {
            channel.resize(samples, 0.0);
        }
    }
}

fn prepare_lfe_channel_storage(channel: &mut Option<Vec<f32>>, enabled: bool, samples: usize) {
    if enabled {
        let storage = channel.get_or_insert_with(Vec::new);
        if storage.len() != samples {
            storage.resize(samples, 0.0);
        }
    } else {
        *channel = None;
    }
}

/// Bitstream order of the fullband channels for an AC-3 / E-AC-3 `acmod`
/// (ATSC A/52 Table 5.8). This is the order `CorePcmFrame::fullband_channel_order`
/// reports, so a host that has to fabricate a frame for one it could not decode
/// (silence substitution) can label it exactly like the decoded neighbours.
pub fn fullband_channel_order(channel_mode: u8) -> Result<&'static [BedChannel], ParseError> {
    match channel_mode {
        0 => Ok(&[BedChannel::Center, BedChannel::Center]),
        1 => Ok(&[BedChannel::Center]),
        2 => Ok(&[BedChannel::FrontLeft, BedChannel::FrontRight]),
        3 => Ok(&[
            BedChannel::FrontLeft,
            BedChannel::Center,
            BedChannel::FrontRight,
        ]),
        4 => Ok(&[
            BedChannel::FrontLeft,
            BedChannel::FrontRight,
            BedChannel::RearCenter,
        ]),
        5 => Ok(&[
            BedChannel::FrontLeft,
            BedChannel::Center,
            BedChannel::FrontRight,
            BedChannel::RearCenter,
        ]),
        6 => Ok(&[
            BedChannel::FrontLeft,
            BedChannel::FrontRight,
            BedChannel::SurroundLeft,
            BedChannel::SurroundRight,
        ]),
        7 => Ok(&[
            BedChannel::FrontLeft,
            BedChannel::Center,
            BedChannel::FrontRight,
            BedChannel::SurroundLeft,
            BedChannel::SurroundRight,
        ]),
        _ => Err(ParseError::InvalidHeader("channel-mode")),
    }
}

fn bittrace_enabled() -> bool {
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("HARLETTY_EAC3_BITTRACE").is_some())
}

#[inline]
fn bittrace(tag: &str, block: usize, pos: usize) {
    if bittrace_enabled() {
        eprintln!("BITTRACE\tblk={block}\ttag={tag}\tbit_pos={pos}");
    }
}

#[inline]
pub(crate) fn bittrace_ch(tag: &str, block: usize, ch: i32, pos: usize) {
    if bittrace_enabled() {
        eprintln!("BITTRACE\tblk={block}\tch={ch}\ttag={tag}\tbit_pos={pos}");
    }
}

fn decode_block_core_pcm(
    reader: &mut BitReader<'_>,
    block: usize,
    info: &AccessUnitInfo,
    audio_frame: &mut AudioFrameInfo,
    state: &mut BlockSyntaxState,
    imdct: &mut [ImdctState],
    lfe_imdct: Option<&mut ImdctState>,
    fullband_channels: &mut [Vec<f32>],
    lfe_channel: Option<&mut Vec<f32>>,
    mut side: Option<&mut BlockSideInfo>,
) -> Result<(), ParseError> {
    let fullband_count = info.fullband_channels as usize;
    let mut block_switch_flags = [false; MAX_FULLBAND_CHANNELS];
    let block_switch = &mut block_switch_flags[..fullband_count];

    bittrace("audblk_start", block, reader.position());

    if audio_frame.block_switching_enabled {
        for flag in block_switch.iter_mut() {
            *flag = reader.read_bit().ok_or(ParseError::ShortPacket)?;
        }
    }
    if audio_frame.dithering_enabled {
        for _ in 0..fullband_count {
            // TODO: Inject AC-3 dithering for zero-BAP bins if it matters in practice.
            reader.read_bit().ok_or(ParseError::ShortPacket)?;
        }
    }

    let mut drc_info = BlockDrcInfo::default();
    for program in 0..if info.channel_mode == 0 { 2 } else { 1 } {
        drc_info.dynamic_range_exists[program] =
            reader.read_bit().ok_or(ParseError::ShortPacket)?;
        if drc_info.dynamic_range_exists[program] {
            drc_info.dynamic_range_word[program] =
                reader.read_bits(8).ok_or(ParseError::ShortPacket)? as u8;
        }
    }
    if let Some(side) = side.as_deref_mut() {
        side.block_drc.push(drc_info);
    }
    bittrace("after_dynrng", block, reader.position());

    if matches!(info.frame_type, FrameType::LegacyAc3) {
        read_legacy_ac3_coupling_strategy(
            reader,
            block,
            info.channel_mode,
            fullband_count,
            audio_frame,
            state,
        )?;
        bittrace("after_cpl_strategy", block, reader.position());
        read_legacy_ac3_coupling_coordinates(
            reader,
            block,
            info.channel_mode,
            fullband_count,
            audio_frame,
            state,
        )?;
        bittrace("after_cpl_coords", block, reader.position());
        read_rematrixing(reader, block, info.channel_mode, false, audio_frame, state)?;
        bittrace("after_rematrixing", block, reader.position());
        read_legacy_ac3_exponent_strategies(
            reader,
            block,
            fullband_count,
            info.lfe_on,
            audio_frame,
        )?;
    } else {
        read_spx(reader, block, info.channel_mode, fullband_count, state)?;
        bittrace("after_spx", block, reader.position());
        read_coupling_strategy(
            reader,
            block,
            info.channel_mode,
            fullband_count,
            audio_frame,
            state,
        )?;
        bittrace("after_cpl_strategy", block, reader.position());
        read_coupling_coordinates(
            reader,
            block,
            info.channel_mode,
            fullband_count,
            audio_frame,
            state,
        )?;
        bittrace("after_cpl_coords", block, reader.position());
        read_rematrixing(reader, block, info.channel_mode, true, audio_frame, state)?;
        bittrace("after_rematrixing", block, reader.position());
    }

    let allocation = read_exponents(
        reader,
        block,
        fullband_count,
        info.lfe_on,
        audio_frame,
        state,
    )?;
    bittrace("after_exponents", block, reader.position());
    read_bit_allocation_params(reader, block, audio_frame, state)?;
    bittrace("after_bit_alloc", block, reader.position());
    read_snr_offsets(
        reader,
        block,
        info.frame_type,
        fullband_count,
        info.lfe_on,
        audio_frame,
        state,
    )?;
    bittrace("after_snr", block, reader.position());
    if !matches!(info.frame_type, FrameType::LegacyAc3) {
        read_frame_gain_codes(
            reader,
            block,
            fullband_count,
            info.lfe_on,
            audio_frame,
            state,
        )?;
        bittrace("after_fast_gain", block, reader.position());
    }

    if info.frame_type == FrameType::Independent
        && reader.read_bit().ok_or(ParseError::ShortPacket)?
    {
        reader.skip_bits(10).ok_or(ParseError::ShortPacket)?;
    }
    bittrace("after_convsnr", block, reader.position());

    if matches!(info.frame_type, FrameType::LegacyAc3) {
        read_legacy_ac3_coupling_leak_info(reader, audio_frame.coupling_in_use[block], state)?;
    } else {
        read_coupling_leak_info(reader, audio_frame.coupling_in_use[block], state)?;
    }
    bittrace("after_cpl_leak", block, reader.position());

    read_delta_bit_allocation(reader, block, fullband_count, audio_frame, state)?;
    bittrace("after_dba", block, reader.position());

    if audio_frame.skip_field_syntax_enabled && reader.read_bit().ok_or(ParseError::ShortPacket)? {
        let skip_length = reader.read_bits(9).ok_or(ParseError::ShortPacket)? as usize;
        if let Some(side) = side {
            let bit_offset = reader.position();
            let bytes = reader
                .read_bytes(skip_length)
                .ok_or(ParseError::ShortPacket)?;
            side.skip_fields.push(SkipFieldInfo {
                block_index: Some(block),
                bit_offset,
                bytes,
            });
        } else {
            reader
                .skip_bits(skip_length * 8)
                .ok_or(ParseError::ShortPacket)?;
        }
    }
    bittrace("after_skip", block, reader.position());

    let block_offset = block * 256;
    decode_block_pcm_mantissas(
        reader,
        block,
        block_offset,
        info.lfe_on,
        audio_frame,
        state,
        &allocation,
        block_switch,
        imdct,
        lfe_imdct,
        fullband_channels,
        lfe_channel,
    )?;
    bittrace("audblk_end", block, reader.position());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_block_pcm_mantissas(
    reader: &mut BitReader<'_>,
    block: usize,
    block_offset: usize,
    lfe_on: bool,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
    allocation: &BlockAllocationInfo,
    block_switch: &[bool],
    imdct: &mut [ImdctState],
    lfe_imdct: Option<&mut ImdctState>,
    fullband_channels: &mut [Vec<f32>],
    lfe_channel: Option<&mut Vec<f32>>,
) -> Result<(), ParseError> {
    // The coefficient buffers leave the state for the block, so a channel's
    // decoder (a borrow of the state) can write them; back on every exit.
    let mut coefficients = state.coefficients.take();
    let decoded = decode_block_pcm_mantissas_into(
        reader,
        block,
        block_offset,
        lfe_on,
        audio_frame,
        state,
        allocation,
        block_switch,
        imdct,
        lfe_imdct,
        fullband_channels,
        lfe_channel,
        &mut coefficients,
    );
    state.coefficients.put_back(coefficients);
    decoded
}

fn decode_block_pcm_mantissas_into(
    reader: &mut BitReader<'_>,
    block: usize,
    block_offset: usize,
    lfe_on: bool,
    audio_frame: &AudioFrameInfo,
    state: &mut BlockSyntaxState,
    allocation: &BlockAllocationInfo,
    block_switch: &[bool],
    imdct: &mut [ImdctState],
    lfe_imdct: Option<&mut ImdctState>,
    fullband_channels: &mut [Vec<f32>],
    lfe_channel: Option<&mut Vec<f32>>,
    coefficients: &mut BlockCoefficients,
) -> Result<(), ParseError> {
    let mut mantissa_state = MantissaDecodeState::new_block();
    let BlockCoefficients {
        channel: channel_coeffs,
        coupling: coupling_coeffs,
    } = coefficients;
    let first_coupled_channel = if state.chincpl.iter().any(|in_use| *in_use) {
        // AHT channels transmit their whole frame in block 0, so their bit
        // allocation is computed once there (with the high-efficiency bap
        // table) and left untouched afterwards.
        if !audio_frame.coupling_uses_aht {
            allocate_coupling_channel(state, false)?;
        } else if block == 0 {
            allocate_coupling_channel(state, true)?;
        }
        state.chincpl.iter().position(|in_use| *in_use)
    } else {
        None
    };

    // Stereo rematrixing mixes the two channels' coefficients before the IMDCT,
    // so in 2/0 mode (exactly two fullband channels) the per-channel transforms
    // are deferred: decode both channels' coeffs into their own buffer,
    // rematrix, then IMDCT. Other modes IMDCT each channel immediately, all
    // from the first buffer.
    let stereo = allocation.channel_end_mantissas().len() == 2;

    for (channel, &end_mantissa) in allocation.channel_end_mantissas().iter().enumerate() {
        if end_mantissa > 256 {
            return Err(ParseError::InvalidHeader("mantissa-range"));
        }

        let uses_aht = audio_frame
            .channel_uses_aht
            .get(channel)
            .copied()
            .unwrap_or(false);
        let channel_snr_offset =
            (((state.csnr_offset - 15) << 4) + state.channel_fsnr_offsets[channel]) << 2;
        if (!uses_aht || block == 0)
            && state.csnr_offset == 0
            && state.channel_fsnr_offsets[channel] == 0
        {
            state.channel_allocations[channel].clear_bap();
        } else if !uses_aht || block == 0 {
            state.channel_allocations[channel].allocate(
                0,
                end_mantissa,
                state.channel_fgain_codes[channel],
                channel_snr_offset,
                state.bit_allocation_params,
                state.sample_rate_index,
                &state.channel_delta_bit_allocation[channel],
                0,
                0,
                uses_aht,
            )?;
        }

        bittrace_ch(
            "mantissas_ch_start",
            block,
            channel as i32,
            reader.position(),
        );
        let coeffs = &mut channel_coeffs[if stereo { channel } else { 0 }];
        if uses_aht {
            if block == 0 {
                state.channel_allocations[channel].decode_aht_mantissas(
                    reader,
                    0,
                    end_mantissa,
                    &mut state.aht_channel_pre_mantissas[channel],
                )?;
            }
            state.channel_allocations[channel].extract_aht_coeffs(
                &state.aht_channel_pre_mantissas[channel],
                block,
                coeffs,
                0,
                end_mantissa,
            );
        } else {
            state.channel_allocations[channel].decode_transform_coeffs(
                reader,
                coeffs,
                0,
                end_mantissa,
                &mut mantissa_state,
            )?;
        }
        if first_coupled_channel == Some(channel) {
            bittrace_ch("mantissas_cpl_start", block, -1, reader.position());
            let cpl_start = coupling_start_mantissa(state);
            let cpl_end = coupling_end_mantissa(state)?;
            if audio_frame.coupling_uses_aht {
                if block == 0 {
                    state.coupling_allocation.decode_aht_mantissas(
                        reader,
                        cpl_start,
                        cpl_end,
                        &mut state.aht_coupling_pre_mantissas,
                    )?;
                }
                state.coupling_allocation.extract_aht_coeffs(
                    &state.aht_coupling_pre_mantissas,
                    block,
                    coupling_coeffs,
                    cpl_start,
                    cpl_end,
                );
            } else {
                state.coupling_allocation.decode_transform_coeffs(
                    reader,
                    coupling_coeffs,
                    cpl_start,
                    cpl_end,
                    &mut mantissa_state,
                )?;
            }
        }
        if state.chincpl[channel] {
            apply_standard_coupling(state, channel, coeffs, coupling_coeffs);
        }
        if !stereo {
            // FFmpeg applies spectral extension after rematrixing; outside 2/0
            // there is no rematrixing, so SPX runs right away.
            if state.spx_in_use && state.chinspx[channel] {
                apply_spx_extension(
                    coeffs,
                    state,
                    channel,
                    spx_attenuation_code(audio_frame, channel),
                );
            }
            imdct[channel].apply(
                coeffs,
                block_switch.get(channel).copied().unwrap_or(false),
                &mut fullband_channels[channel][block_offset..block_offset + 256],
            );
        }
    }

    if stereo {
        apply_rematrixing(channel_coeffs, allocation, state);
        for (channel, coeffs) in channel_coeffs.iter_mut().enumerate() {
            // SPX copies from the sub-extension region, which rematrixing may
            // have just rewritten — keep FFmpeg's rematrix-then-SPX order.
            if state.spx_in_use && state.chinspx[channel] {
                apply_spx_extension(
                    coeffs,
                    state,
                    channel,
                    spx_attenuation_code(audio_frame, channel),
                );
            }
            imdct[channel].apply(
                coeffs,
                block_switch.get(channel).copied().unwrap_or(false),
                &mut fullband_channels[channel][block_offset..block_offset + 256],
            );
        }
    }

    if lfe_on {
        if let (Some(lfe_allocation), Some(lfe_imdct), Some(lfe_channel)) =
            (state.lfe_allocation.as_mut(), lfe_imdct, lfe_channel)
        {
            let uses_aht = audio_frame.lfe_uses_aht;
            let lfe_snr_offset = (((state.csnr_offset - 15) << 4) + state.lfe_fsnr_offset) << 2;
            if (!uses_aht || block == 0) && state.csnr_offset == 0 && state.lfe_fsnr_offset == 0 {
                lfe_allocation.clear_bap();
            } else if !uses_aht || block == 0 {
                lfe_allocation.allocate(
                    0,
                    LFE_END_MANTISSA,
                    state.lfe_fgain_code,
                    lfe_snr_offset,
                    state.bit_allocation_params,
                    state.sample_rate_index,
                    &DeltaBitAllocationState::default(),
                    0,
                    0,
                    uses_aht,
                )?;
            }

            bittrace_ch("mantissas_lfe_start", block, -2, reader.position());
            let coeffs = &mut channel_coeffs[0];
            if uses_aht {
                if block == 0 {
                    lfe_allocation.decode_aht_mantissas(
                        reader,
                        0,
                        LFE_END_MANTISSA,
                        &mut state.aht_lfe_pre_mantissas,
                    )?;
                }
                lfe_allocation.extract_aht_coeffs(
                    &state.aht_lfe_pre_mantissas,
                    block,
                    coeffs,
                    0,
                    LFE_END_MANTISSA,
                );
            } else {
                lfe_allocation.decode_transform_coeffs(
                    reader,
                    coeffs,
                    0,
                    LFE_END_MANTISSA,
                    &mut mantissa_state,
                )?;
            }
            lfe_imdct.apply(
                coeffs,
                false,
                &mut lfe_channel[block_offset..block_offset + 256],
            );
        }
    }

    Ok(())
}

/// First transform coefficient of each rematrixing band, plus the end of the
/// last one (TS 102 366 Table 6.25: coefficients 13-24, 25-36, 37-60 and
/// 61-252). Tables 6.26-6.28 and clause E.2.3.2 only end the top band
/// earlier, where coupling or spectral extension begins, which is where the
/// channels' end mantissas stop anyway.
const REMATRIX_BAND_EDGES: [usize; MAX_REMATRIX_BANDS + 1] = [13, 25, 37, 61, 253];

/// Apply stereo rematrixing to the two fullband channels' transform
/// coefficients in place.
fn apply_rematrixing(
    coeffs: &mut [[f32; 256]; 2],
    allocation: &BlockAllocationInfo,
    state: &BlockSyntaxState,
) {
    // Rematrixing only reaches the lower bandwidth of the two channels
    // (clause 6.5.4); above it lie coupled or extension coefficients.
    let end = allocation
        .channel_end_mantissas()
        .iter()
        .take(2)
        .copied()
        .min()
        .unwrap_or(0)
        .min(256);
    let bands = state.num_rematrixing_bands.min(MAX_REMATRIX_BANDS);
    let [left, right] = coeffs;
    for (band, _) in state.rematrixing_flags[..bands]
        .iter()
        .enumerate()
        .filter(|(_, flag)| **flag)
    {
        let low = REMATRIX_BAND_EDGES[band].min(end);
        let high = REMATRIX_BAND_EDGES[band + 1].min(end);
        // Clause 6.5.4: left = received left + received right, right =
        // received left - received right.
        for (l, r) in left[low..high].iter_mut().zip(&mut right[low..high]) {
            let (sum, difference) = (*l + *r, *l - *r);
            *l = sum;
            *r = difference;
        }
    }
}

/// Apply spectral extension to fill the high-frequency bins of `coeffs`.
///
/// After mantissa decode, SPX channels only carry transform coefficients up to
/// the extension start. The extension region is synthesized by repeatedly
/// copying the low-frequency copy region `[spx_dst_start_freq,
/// spx_src_start_freq)`, wrapping at band boundaries that do not fit, applying
/// an optional notch attenuation at each wrap point, and scaling every band by
/// its signal-blend coordinate (TS 102 366 clause E.2.6.4), without the
/// noise blend (this decoder never models dither).
fn apply_spx_extension(
    coeffs: &mut [f32; 256],
    state: &BlockSyntaxState,
    channel: usize,
    attenuation_code: Option<u8>,
) {
    let Some(blends) = state.spx_signal_blend.get(channel) else {
        emit_aux_debug(format_args!(
            "spx_ext: no coordinates for channel {channel} (spx_in_use={} blend_len={})",
            state.spx_in_use,
            state.spx_signal_blend.len(),
        ));
        return;
    };
    let src_start = state.spx_begin_subbnd * 12 + 25;
    let dst_start = state.spx_dst_start_freq;
    if dst_start >= src_start || state.nspxbnds == 0 || blends.len() < state.nspxbnds {
        return;
    }

    // Fill the extension by cycling through the copy region. The source
    // restarts at `dst_start` when a whole band no longer fits (a wrap,
    // notched below) or when it reaches the extension start; writes stay at
    // or above `src_start`, so the source bins are never clobbered — this is
    // position-identical to FFmpeg's copy-section memcpy loop.
    let mut wrap_flags = [false; SPX_MAX_SUBBANDS];
    wrap_flags[0] = true;
    let mut src = dst_start;
    let mut dst = src_start;
    for band in 0..state.nspxbnds {
        let band_size = state.spx_band_sizes.get(band).copied().unwrap_or_default();
        if src + band_size > src_start {
            src = dst_start;
            if let Some(flag) = wrap_flags.get_mut(band) {
                *flag = true;
            }
        }
        for _ in 0..band_size {
            if src == src_start {
                src = dst_start;
            }
            if dst >= 256 {
                break;
            }
            coeffs[dst] = coeffs[src];
            dst += 1;
            src += 1;
        }
    }

    // Notch filter around the extension start and every wrap point.
    if let Some(code) = attenuation_code {
        let atten = spx_attenuation_factors(code);
        let mut bin = src_start - 2;
        for band in 0..state.nspxbnds {
            if wrap_flags.get(band).copied().unwrap_or(false) && bin + 5 <= 256 {
                coeffs[bin] *= atten[0];
                coeffs[bin + 1] *= atten[1];
                coeffs[bin + 2] *= atten[2];
                coeffs[bin + 3] *= atten[1];
                coeffs[bin + 4] *= atten[0];
            }
            bin += state.spx_band_sizes.get(band).copied().unwrap_or_default();
        }
    }

    // Scale each band by its signal-blend coordinate. The reference decoder
    // additionally adds RMS-scaled noise here; deliberately omitted.
    let mut bin = src_start;
    for band in 0..state.nspxbnds {
        let band_size = state.spx_band_sizes.get(band).copied().unwrap_or_default();
        let scale = blends[band];
        let end = (bin + band_size).min(256);
        for coeff in &mut coeffs[bin.min(256)..end] {
            *coeff *= scale;
        }
        bin = end;
    }
}

/// SPX attenuation code for one channel, when transmitted in this frame's
/// header (FFmpeg `spx_atten_code`, -1 when absent).
fn spx_attenuation_code(audio_frame: &AudioFrameInfo, channel: usize) -> Option<u8> {
    audio_frame
        .spectral_extension_attenuation
        .get(channel)
        .copied()
        .flatten()
}

/// Notch attenuation factors for one 5-bit SPX attenuation code
/// (`ff_eac3_spx_atten_tab[code][bin] = 2^((bin+1)*(code+1)/-15)`).
fn spx_attenuation_factors(code: u8) -> [f32; 3] {
    SPX_ATTENUATION_FACTORS[usize::from(code & 0x1f)]
}

/// [`spx_attenuation_factors`] for every code: `2^(k * (code + 1) / -15)`
/// for k = 1, 2, 3, computed in f64 and rounded to f32 (the test below holds
/// the table to that).
const SPX_ATTENUATION_FACTORS: [[f32; 3]; 32] = [
    [0.9548416, 0.9117225, 0.8705506],
    [0.9117225, 0.8312379, 0.7578583],
    [0.8705506, 0.7578583, 0.659754],
    [0.8312379, 0.6909564, 0.57434916],
    [0.7937005, 0.62996054, 0.5],
    [0.7578583, 0.57434916, 0.4352753],
    [0.7236346, 0.52364707, 0.37892914],
    [0.6909564, 0.4774208, 0.329877],
    [0.659754, 0.4352753, 0.28717458],
    [0.62996054, 0.39685026, 0.25],
    [0.6015125, 0.3618173, 0.21763764],
    [0.57434916, 0.329877, 0.18946457],
    [0.5484125, 0.30075625, 0.1649385],
    [0.52364707, 0.27420625, 0.14358729],
    [0.5, 0.25, 0.125],
    [0.4774208, 0.22793062, 0.10881882],
    [0.45586124, 0.20780948, 0.094732285],
    [0.4352753, 0.18946457, 0.08246925],
    [0.41561896, 0.1727391, 0.071793646],
    [0.39685026, 0.15749013, 0.0625],
    [0.37892914, 0.14358729, 0.05440941],
    [0.3618173, 0.13091177, 0.047366142],
    [0.3454782, 0.1193552, 0.041234624],
    [0.329877, 0.10881882, 0.035896823],
    [0.31498027, 0.099212565, 0.03125],
    [0.30075625, 0.090454325, 0.027204705],
    [0.28717458, 0.08246925, 0.023683071],
    [0.27420625, 0.07518906, 0.020617312],
    [0.26182353, 0.06855156, 0.017948411],
    [0.25, 0.0625, 0.015625],
    [0.2387104, 0.056982655, 0.013602353],
    [0.22793062, 0.05195237, 0.011841536],
];

fn scan_frame_for_emdf(
    frame: &[u8],
    metadata_state: &mut MetadataParseState,
) -> (EmdfSource, Vec<EmdfBlockInfo>) {
    let blocks = scan_emdf_blocks_with_metadata_state(frame, metadata_state);
    let source = if blocks.is_empty() {
        EmdfSource::None
    } else {
        EmdfSource::FrameScanFallback
    };
    (source, blocks)
}

fn scan_emdf_blocks(data: &[u8]) -> Vec<EmdfBlockInfo> {
    let mut metadata_state = MetadataParseState::default();
    scan_emdf_blocks_with_metadata_state(data, &mut metadata_state)
}

fn scan_emdf_blocks_with_metadata_state(
    data: &[u8],
    metadata_state: &mut MetadataParseState,
) -> Vec<EmdfBlockInfo> {
    let mut blocks = Vec::new();
    let mut offset = 0usize;

    while offset + 4 <= data.len() {
        if data[offset] == 0x58 && data[offset + 1] == 0x38 {
            if let Some((block, next_offset)) =
                parse_emdf_block(data, offset, blocks.len(), metadata_state)
            {
                blocks.push(block);
                offset = next_offset;
                continue;
            }
        }
        offset += 1;
    }
    blocks
}

fn parse_emdf_block(
    frame: &[u8],
    sync_offset: usize,
    block_index: usize,
    metadata_state: &mut MetadataParseState,
) -> Option<(EmdfBlockInfo, usize)> {
    let mut reader = BitReader::with_offset(frame, sync_offset * 8);
    let sync = reader.read_bits(16)?;
    if sync != 0x5838 {
        return None;
    }
    let length = reader.read_bits(16)? as usize;
    let block_end_bit = reader.position() + length * 8;
    if block_end_bit > frame.len() * 8 {
        return None;
    }

    let version = match reader.read_bits(2)? {
        3 => reader.read_variable_bits(2)?.checked_add(3)?,
        other => other,
    };
    if version != 0 {
        return None;
    }

    let key = match reader.read_bits(3)? {
        7 => reader.read_variable_bits(3)?.checked_add(7)?,
        other => other,
    };
    if key != 0 {
        return None;
    }

    let mut payloads = Vec::new();
    let mut skipped_payloads = false;
    while reader.position() < block_end_bit {
        let mut payload_id = reader.read_bits(5)?;
        if payload_id == 0 {
            break;
        }
        if payload_id == 0x1F {
            payload_id = reader.read_variable_bits(5)?.checked_add(0x1F)?;
        }
        // No payload this decoder knows has an id past a byte. A larger one
        // is skipped below, never truncated: `267 as u8` would read as OAMD.
        let payload_id = u8::try_from(payload_id).ok();

        let has_sample_offset = reader.read_bit()?;
        let sample_offset = if has_sample_offset {
            Some((reader.read_bits(12)? >> 1) as u16)
        } else {
            None
        };

        if reader.read_bit()? {
            reader.skip_variable_bits(11)?;
        }
        if reader.read_bit()? {
            reader.skip_variable_bits(2)?;
        }
        if reader.read_bit()? {
            reader.skip_bits(8)?;
        }

        let frame_not_aligned = reader.read_bit()?;
        if !frame_not_aligned {
            let mut frame_aligned = false;
            if !has_sample_offset {
                frame_aligned = reader.read_bit()?;
                if frame_aligned {
                    reader.skip_bits(2)?;
                }
            }
            if has_sample_offset || frame_aligned {
                reader.skip_bits(7)?;
            }
        }

        // Bounded by what is left of the block before it is scaled to bits,
        // so no size a stream can write overflows the check, on any target.
        let payload_size_bytes = usize::try_from(reader.read_variable_bits(8)?).ok()?;
        let block_bits_left = block_end_bit.checked_sub(reader.position())?;
        if payload_size_bytes > block_bits_left / 8 {
            return None;
        }

        let Some(payload_id) = payload_id else {
            reader.skip_bits(payload_size_bytes * 8)?;
            skipped_payloads = true;
            continue;
        };
        let info = PayloadInfo {
            emdf_block_index: block_index,
            payload_id,
            payload_size_bytes,
            sample_offset,
        };
        let bytes = reader.read_bytes(payload_size_bytes)?;
        let (parsed, parse_error) =
            match parse_emdf_payload_body_with_state(info.payload_id, &bytes, metadata_state) {
                Ok(parsed) => (parsed, None),
                Err(err) => (ParsedEmdfPayloadData::Unknown, Some(err)),
            };

        payloads.push(EmdfPayloadInfo {
            info,
            bytes,
            parsed,
            parse_error,
        });
    }

    // A block whose payloads were all skipped still parsed: the scan goes
    // on after it, not inside its body, where payload bytes could pass for
    // another block.
    if payloads.is_empty() && !skipped_payloads {
        return None;
    }

    Some((
        EmdfBlockInfo {
            sync_offset,
            payloads,
        },
        block_end_bit.div_ceil(8),
    ))
}

fn payload_name(payload_id: u8) -> &'static str {
    match payload_id {
        11 => "oamd",
        14 => "joc",
        _ => "unknown",
    }
}

fn log2_ceil(value: usize) -> usize {
    if value <= 1 {
        0
    } else {
        usize::BITS as usize - (value - 1).leading_zeros() as usize
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AccessUnitInfo, AudioFrameInfo, BlockSyntaxState, CoreDecodeState, EmdfSource, ExpStrategy,
        FrameType, ParseError, apply_spx_extension, decode_block_core_pcm, inspect_access_unit,
        inspect_legacy_ac3_access_unit,
    };
    use crate::BedChannel;

    /// The overlap of any channel is part of the fingerprint.
    #[test]
    fn the_fingerprint_holds_every_overlap() {
        use super::{ImdctState, StateHasher};
        use std::hash::Hasher;
        let print = |change: fn(&mut CoreDecodeState) -> Option<&mut ImdctState>| {
            let mut state = CoreDecodeState {
                imdct: vec![ImdctState::new(); 2],
                lfe_imdct: Some(ImdctState::new()),
                ..Default::default()
            };
            if let Some(imdct) = change(&mut state) {
                imdct.apply(&[0.5; 256], false, &mut [0.0; 256]);
            }
            let mut hasher = StateHasher::default();
            state.hash_carried(&mut hasher);
            hasher.finish()
        };
        let silent = print(|_| None);
        assert_ne!(print(|state| state.imdct.last_mut()), silent);
        assert_ne!(print(|state| state.lfe_imdct.as_mut()), silent);
    }

    #[test]
    fn spx_attenuation_table_is_the_formula() {
        for code in 0..32u8 {
            let x = f64::from(code) + 1.0;
            let computed = [
                2f64.powf(x / -15.0) as f32,
                2f64.powf(2.0 * x / -15.0) as f32,
                2f64.powf(3.0 * x / -15.0) as f32,
            ];
            assert_eq!(
                super::spx_attenuation_factors(code).map(f32::to_bits),
                computed.map(f32::to_bits),
                "code {code}"
            );
        }
        // The code is five bits: higher bits are ignored.
        assert_eq!(
            super::spx_attenuation_factors(0x3f),
            super::spx_attenuation_factors(0x1f)
        );
    }

    #[test]
    fn legacy_ac3_inspect_sizes_44_1_khz_odd_frmsizecod_frames() {
        // 44.1 kHz, 384 kbps, frmsizecod=29: 836 words = 1672 bytes, not the
        // 1670 of the even neighbour. bsid=8, acmod=7 (3/2) with LFE.
        let mut frame = vec![0u8; 1672];
        frame[..7].copy_from_slice(&[0x0B, 0x77, 0x00, 0x00, 0x5D, 0x40, 0xE1]);

        let info = inspect_legacy_ac3_access_unit(&frame).expect("legacy AC-3 header");
        assert_eq!(info.frame_type, FrameType::LegacyAc3);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.frame_size, 1672);
        assert_eq!(info.channels, 6);
        assert!(info.lfe_on);

        // The two-bytes-short slice the old sizing produced is now rejected up
        // front instead of being decoded with its tail missing.
        assert!(matches!(
            inspect_legacy_ac3_access_unit(&frame[..1670]),
            Err(ParseError::TruncatedFrame {
                expected: 1672,
                available: 1670,
            })
        ));
    }

    fn push_bits(bits: &mut Vec<bool>, value: u32, width: usize) {
        for bit in (0..width).rev() {
            bits.push(((value >> bit) & 1) != 0);
        }
    }

    fn push_variable_bits(bits: &mut Vec<bool>, value: u32, width: usize) {
        push_bits(bits, value, width);
        bits.push(false);
    }

    fn bits_to_bytes(bits: &[bool], frame_size: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; frame_size];
        for (index, bit) in bits.iter().copied().enumerate() {
            if bit {
                bytes[index >> 3] |= 1 << (7 - (index & 7));
            }
        }
        bytes
    }

    fn build_emdf_block(payload_id: u8, payload_bytes: &[u8]) -> Vec<u8> {
        let mut payload_bits = Vec::new();
        push_bits(&mut payload_bits, 0, 2);
        push_bits(&mut payload_bits, 0, 3);
        push_bits(&mut payload_bits, payload_id as u32, 5);
        push_bits(&mut payload_bits, 0, 1);
        push_bits(&mut payload_bits, 0, 1);
        push_bits(&mut payload_bits, 0, 1);
        push_bits(&mut payload_bits, 0, 1);
        push_bits(&mut payload_bits, 1, 1);
        push_variable_bits(&mut payload_bits, payload_bytes.len() as u32, 8);
        for &byte in payload_bytes {
            push_bits(&mut payload_bits, byte as u32, 8);
        }
        push_bits(&mut payload_bits, 0, 5);
        while payload_bits.len() % 8 != 0 {
            payload_bits.push(false);
        }

        let mut bits = Vec::new();
        push_bits(&mut bits, 0x5838, 16);
        push_bits(&mut bits, (payload_bits.len() / 8) as u32, 16);
        bits.extend(payload_bits);
        bits_to_bytes(&bits, bits.len().div_ceil(8))
    }

    pub(crate) fn build_minimal_eac3_frame(frame_size: usize) -> Vec<u8> {
        let mut bits = Vec::new();
        let frmsiz = ((frame_size / 2) - 1) as u32;

        push_bits(&mut bits, 0x0B77, 16);
        push_bits(&mut bits, 0, 2);
        push_bits(&mut bits, 0, 3);
        push_bits(&mut bits, frmsiz, 11);
        push_bits(&mut bits, 0, 2);
        push_bits(&mut bits, 3, 2);
        push_bits(&mut bits, 7, 3);
        push_bits(&mut bits, 1, 1);
        push_bits(&mut bits, 16, 5);
        push_bits(&mut bits, 0, 5);
        push_bits(&mut bits, 0, 1);
        push_bits(&mut bits, 0, 1);
        push_bits(&mut bits, 0, 1);
        push_bits(&mut bits, 0, 1);

        let mut bytes = vec![0u8; frame_size];
        for (index, bit) in bits.iter().copied().enumerate() {
            if bit {
                bytes[index >> 3] |= 1 << (7 - (index & 7));
            }
        }
        bytes
    }

    fn push_zeroed_channel_exponents(
        bits: &mut Vec<bool>,
        strategy: ExpStrategy,
        end_mantissa: usize,
    ) {
        let groups = super::grouped_exponent_count(end_mantissa, strategy)
            .expect("channel exponent group count");
        push_bits(bits, 0, 4);
        for _ in 0..groups {
            push_bits(bits, 0, 7);
        }
        push_bits(bits, 0, 2);
    }

    fn push_zeroed_coupling_exponents(
        bits: &mut Vec<bool>,
        strategy: ExpStrategy,
        start_mantissa: usize,
        end_mantissa: usize,
    ) {
        let groups =
            super::grouped_exponent_count(end_mantissa.saturating_sub(start_mantissa), strategy)
                .expect("coupling exponent group count");
        push_bits(bits, 0, 4);
        for _ in 0..groups {
            push_bits(bits, 0, 7);
        }
    }

    fn build_single_block_payload(frame_type: FrameType, skip_bytes: &[u8]) -> Vec<u8> {
        let mut bits = Vec::new();
        push_bits(&mut bits, 0, 1);
        push_bits(&mut bits, 0, 1);
        push_bits(&mut bits, 0, 6);
        push_zeroed_channel_exponents(&mut bits, ExpStrategy::D45, 73);
        if frame_type == FrameType::Independent {
            push_bits(&mut bits, 0, 1);
        }
        push_bits(&mut bits, 1, 1);
        push_bits(&mut bits, skip_bytes.len() as u32, 9);
        for &byte in skip_bytes {
            push_bits(&mut bits, byte as u32, 8);
        }
        bits_to_bytes(&bits, bits.len().div_ceil(8))
    }

    fn build_single_block_coupling_payload(frame_type: FrameType, skip_bytes: &[u8]) -> Vec<u8> {
        let mut bits = Vec::new();
        push_bits(&mut bits, 0, 1);
        push_bits(&mut bits, 0, 1);
        push_bits(&mut bits, 0, 1);
        push_bits(&mut bits, 1, 1);
        push_bits(&mut bits, 1, 1);
        push_bits(&mut bits, 1, 1);
        push_bits(&mut bits, 0, 4);
        push_bits(&mut bits, 0, 4);
        push_bits(&mut bits, 0, 1);
        for _ in 0..3 {
            push_bits(&mut bits, 0, 2);
            for _ in 0..3 {
                push_bits(&mut bits, 0, 4);
                push_bits(&mut bits, 0, 4);
            }
        }
        push_zeroed_coupling_exponents(&mut bits, ExpStrategy::D45, 37, 73);
        for _ in 0..3 {
            push_zeroed_channel_exponents(&mut bits, ExpStrategy::D45, 37);
        }
        if frame_type == FrameType::Independent {
            push_bits(&mut bits, 0, 1);
        }
        push_bits(&mut bits, 0, 3);
        push_bits(&mut bits, 0, 3);
        push_bits(&mut bits, 1, 1);
        push_bits(&mut bits, skip_bytes.len() as u32, 9);
        for &byte in skip_bytes {
            push_bits(&mut bits, byte as u32, 8);
        }
        bits_to_bytes(&bits, bits.len().div_ceil(8))
    }

    fn single_block_audio_frame(fullband_channels: usize, coupling_in_use: bool) -> AudioFrameInfo {
        AudioFrameInfo {
            exponent_strategies_embedded: true,
            adaptive_hybrid_transform_enabled: false,
            coupling_uses_aht: false,
            channel_uses_aht: Vec::new(),
            lfe_uses_aht: false,
            snr_offset_strategy: 0,
            transient_processing_enabled: false,
            block_switching_enabled: false,
            dithering_enabled: false,
            bit_allocation_mode_enabled: false,
            frame_gain_syntax_enabled: false,
            delta_bit_allocation_enabled: false,
            skip_field_syntax_enabled: true,
            spectral_extension_attenuation_enabled: false,
            coupling_strategy_updates: vec![coupling_in_use],
            coupling_in_use: vec![coupling_in_use],
            coupling_exponent_strategy: vec![coupling_in_use.then_some(ExpStrategy::D45)],
            channel_exponent_strategy: vec![vec![ExpStrategy::D45; fullband_channels]],
            lfe_exponent_strategy: Vec::new(),
            converter_exponent_strategy_present: false,
            converter_exponent_strategy: Vec::new(),
            frame_csnr_offset: Some(0),
            frame_fsnr_offset: Some(0),
            transient_processors: vec![None],
            spectral_extension_attenuation: vec![None],
            block_start_info_present: false,
            block_start_info_bit_len: 0,
            block_payload_start_bit_offset: 0,
        }
    }

    #[test]
    fn inspects_minimal_access_unit() {
        let frame = build_minimal_eac3_frame(32);
        let info = inspect_access_unit(&frame).expect("access unit should parse");
        assert_eq!(info.frame_size, 32);
        assert_eq!(info.bitstream_id, 16);
        assert_eq!(info.frame_type, FrameType::Independent);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.num_blocks, 6);
        assert!(info.lfe_on);
        assert_eq!(info.channels, 6);
        assert_eq!(info.fullband_channels, 5);
        assert_eq!(info.audio_frame.channel_exponent_strategy.len(), 6);
        assert_eq!(
            info.audio_frame.channel_exponent_strategy[0][0],
            ExpStrategy::D15
        );
        assert!(info.audio_frame.converter_exponent_strategy_present);
        assert_eq!(info.emdf_source, EmdfSource::None);
    }

    #[test]
    fn rejects_short_input() {
        let err = inspect_access_unit(&[0x0B, 0x77, 0x00]).expect_err("short input");
        assert_eq!(err, ParseError::ShortPacket);
    }

    #[test]
    fn extracts_aux_data_from_single_block_skip_field() {
        let emdf = build_emdf_block(14, &[0xAA]);
        assert_eq!(super::scan_emdf_blocks(&emdf).len(), 1);
        let block_payload = build_single_block_payload(FrameType::Independent, &emdf);
        let audio_frame = super::AudioFrameInfo {
            exponent_strategies_embedded: true,
            adaptive_hybrid_transform_enabled: false,
            coupling_uses_aht: false,
            channel_uses_aht: Vec::new(),
            lfe_uses_aht: false,
            snr_offset_strategy: 0,
            transient_processing_enabled: false,
            block_switching_enabled: false,
            dithering_enabled: false,
            bit_allocation_mode_enabled: false,
            frame_gain_syntax_enabled: false,
            delta_bit_allocation_enabled: false,
            skip_field_syntax_enabled: true,
            spectral_extension_attenuation_enabled: false,
            coupling_strategy_updates: vec![false],
            coupling_in_use: vec![false],
            coupling_exponent_strategy: vec![None],
            channel_exponent_strategy: vec![vec![ExpStrategy::D45]],
            lfe_exponent_strategy: Vec::new(),
            converter_exponent_strategy_present: false,
            converter_exponent_strategy: Vec::new(),
            frame_csnr_offset: Some(0),
            frame_fsnr_offset: Some(0),
            transient_processors: vec![None],
            spectral_extension_attenuation: vec![None],
            block_start_info_present: false,
            block_start_info_bit_len: 0,
            block_payload_start_bit_offset: 0,
        };

        let skip_fields = super::collect_skip_fields(
            &block_payload,
            FrameType::Independent,
            1,
            1,
            1,
            false,
            &audio_frame,
            None,
            block_payload.len() * 8,
            0,
            &mut Vec::new(),
        )
        .expect("single-block payload should parse");

        assert_eq!(skip_fields.len(), 1);
        assert_eq!(skip_fields[0].block_index, Some(0));
        assert_eq!(skip_fields[0].bytes, emdf);
        assert_eq!(super::scan_emdf_blocks(&skip_fields[0].bytes).len(), 1);
    }

    #[test]
    fn accepts_zero_padded_tail_without_block_start_info() {
        let emdf = build_emdf_block(14, &[0xAA]);
        let mut block_payload = build_single_block_payload(FrameType::Independent, &emdf);
        block_payload.extend_from_slice(&[0u8; 16]);

        let audio_frame = single_block_audio_frame(1, false);
        let mut state = BlockSyntaxState::new(1, false, 0);

        let skip_fields = super::collect_skip_fields_without_block_start(
            &block_payload,
            FrameType::Independent,
            1,
            1,
            1,
            false,
            &audio_frame,
            block_payload.len() * 8,
            &mut state,
            &mut Vec::new(),
        )
        .expect("single-block payload with zero padding should parse");

        assert_eq!(skip_fields.len(), 1);
        assert_eq!(skip_fields[0].bytes, emdf);
    }

    #[test]
    fn accepts_zero_padded_tail_with_footer_prefix_without_block_start_info() {
        let emdf = build_emdf_block(14, &[0xAA]);
        let mut block_payload = build_single_block_payload(FrameType::Independent, &emdf);
        block_payload.extend_from_slice(&[0u8; 16]);
        block_payload.push(0x02);

        let audio_frame = single_block_audio_frame(1, false);
        let mut state = BlockSyntaxState::new(1, false, 0);

        let skip_fields = super::collect_skip_fields_without_block_start(
            &block_payload,
            FrameType::Independent,
            1,
            1,
            1,
            false,
            &audio_frame,
            block_payload.len() * 8,
            &mut state,
            &mut Vec::new(),
        )
        .expect("single-block payload with footer prefix should parse");

        assert_eq!(skip_fields.len(), 1);
        assert_eq!(skip_fields[0].bytes, emdf);
    }

    #[test]
    fn extracts_aux_data_from_single_block_coupling_without_block_start_info() {
        let emdf = build_emdf_block(14, &[0xAA]);
        let block_payload = build_single_block_coupling_payload(FrameType::Independent, &emdf);
        let audio_frame = single_block_audio_frame(3, true);
        let mut state = BlockSyntaxState::new(3, false, 0);

        let skip_fields = super::collect_skip_fields_without_block_start(
            &block_payload,
            FrameType::Independent,
            1,
            3,
            3,
            false,
            &audio_frame,
            block_payload.len() * 8,
            &mut state,
            &mut Vec::new(),
        )
        .expect("single-block payload with coupling should parse");

        assert_eq!(skip_fields.len(), 1);
        assert_eq!(skip_fields[0].bytes, emdf);
    }

    #[test]
    fn decodes_single_block_coupling_pcm_to_silence() {
        let payload = build_single_block_coupling_payload(FrameType::Independent, &[]);
        let mut audio_frame = single_block_audio_frame(3, true);
        let info = AccessUnitInfo {
            frame_size: payload.len(),
            bitstream_id: 16,
            frame_type: FrameType::Independent,
            substreamid: 0,
            sample_rate: 48_000,
            num_blocks: 1,
            channel_mode: 3,
            channels: 3,
            fullband_channels: 3,
            lfe_on: false,
            dependent_channel_map: None,
            dialogue_normalization: [-31, -31],
            heavy_compression_exists: [false, false],
            heavy_compression_word: [0, 0],
            addbsi_present: false,
            extension_type_a: false,
            complexity_index_type_a: 0,
            mixing_metadata_present: false,
            informational_metadata_present: false,
            addbsi_bytes: Vec::new(),
            body_start_bit_offset: 0,
            audio_frame: audio_frame.clone(),
            block_drc: Vec::new(),
            skip_fields: Vec::new(),
            trailing_aux_data: Vec::new(),
            aux_data: Vec::new(),
            aux_parse_status: super::AuxParseStatus::Disabled,
            emdf_source: EmdfSource::None,
            emdf_blocks: Vec::new(),
            emdf_block_count: 0,
            first_emdf_sync_offset: None,
        };
        let mut state = BlockSyntaxState::new(3, false, 0);
        let mut reader = super::BitReader::new(&payload);
        let mut imdct = vec![
            super::ImdctState::new(),
            super::ImdctState::new(),
            super::ImdctState::new(),
        ];
        let mut channels = vec![vec![1.0f32; 256], vec![1.0f32; 256], vec![1.0f32; 256]];

        decode_block_core_pcm(
            &mut reader,
            0,
            &info,
            &mut audio_frame,
            &mut state,
            &mut imdct,
            None,
            &mut channels,
            None,
            None,
        )
        .expect("coupling PCM block should decode");

        assert!(
            channels
                .iter()
                .flat_map(|channel| channel.iter())
                .all(|sample| sample.abs() < 1e-6)
        );
    }

    #[test]
    fn pcm_channel_order_supports_dual_mono_and_rear_center_layouts() {
        assert_eq!(
            super::fullband_channel_order(0).expect("dual mono should map"),
            &[BedChannel::Center, BedChannel::Center]
        );
        assert_eq!(
            super::fullband_channel_order(4).expect("rear-center stereo should map"),
            &[
                BedChannel::FrontLeft,
                BedChannel::FrontRight,
                BedChannel::RearCenter,
            ]
        );
        assert_eq!(
            super::fullband_channel_order(5).expect("rear-center 4.0 should map"),
            &[
                BedChannel::FrontLeft,
                BedChannel::Center,
                BedChannel::FrontRight,
                BedChannel::RearCenter,
            ]
        );
    }

    #[test]
    fn ac3_convert_frame_type_uses_general_pcm_path() {
        let mut frame = build_single_block_payload(FrameType::Ac3Convert, &[]);
        frame.resize(32, 0);
        let info = AccessUnitInfo {
            frame_size: frame.len(),
            bitstream_id: 16,
            frame_type: FrameType::Ac3Convert,
            substreamid: 0,
            sample_rate: 48_000,
            num_blocks: 1,
            channel_mode: 1,
            channels: 1,
            fullband_channels: 1,
            lfe_on: false,
            dependent_channel_map: None,
            dialogue_normalization: [-31, -31],
            heavy_compression_exists: [false, false],
            heavy_compression_word: [0, 0],
            addbsi_present: false,
            extension_type_a: false,
            complexity_index_type_a: 0,
            mixing_metadata_present: false,
            informational_metadata_present: false,
            addbsi_bytes: Vec::new(),
            body_start_bit_offset: 0,
            audio_frame: single_block_audio_frame(1, false),
            block_drc: Vec::new(),
            skip_fields: Vec::new(),
            trailing_aux_data: Vec::new(),
            aux_data: Vec::new(),
            aux_parse_status: super::AuxParseStatus::Disabled,
            emdf_source: EmdfSource::None,
            emdf_blocks: Vec::new(),
            emdf_block_count: 0,
            first_emdf_sync_offset: None,
        };

        let mut state = CoreDecodeState::default();
        let pcm = super::decode_core_pcm_frame_with_state(&frame, &info, &mut state)
            .expect("converted frame should decode through PCM path");
        assert_eq!(pcm.sample_rate, 48_000);
        assert_eq!(pcm.fullband_channel_order, vec![BedChannel::Center]);
    }

    #[test]
    fn spx_extension_copies_low_band_and_applies_signal_blend() {
        // Extension bins are filled by walking the copy region
        // [spx_dst_start_freq, spx_src_start_freq) once per band, then scaled
        // by that band's signal-blend coordinate (FFmpeg
        // ff_eac3_apply_spectral_extension).
        const BLENDS: [f32; 6] = [0.5, 2.0, 1.0, 0.25, 4.0, 0.125];
        let mut state = BlockSyntaxState::new(1, false, 0);
        state.spx_in_use = true;
        state.spx_begin_subbnd = 8;
        state.spx_end_subbnd = 14;
        state.spx_dst_start_freq = 25;
        state.spx_dst_end_freq = 14 * 12 + 25;
        state.spx_band_sizes = vec![12; 6];
        state.nspxbnds = 6;
        state.spx_signal_blend = vec![BLENDS.to_vec()];
        state.chinspx = vec![true];

        // src_start = 8 * 12 + 25; the copy region [25, 121) holds 96 bins,
        // enough for all 6 bands of 12 without wrapping.
        let src_start = 8 * 12 + 25;
        let mut coeffs = [0.0f32; 256];
        for bin in 0..src_start {
            coeffs[bin] = bin as f32;
        }

        apply_spx_extension(&mut coeffs, &state, 0, None);

        for (band, scale) in BLENDS.iter().enumerate() {
            for offset in 0..12 {
                let dst = src_start + band * 12 + offset;
                let src = state.spx_dst_start_freq + band * 12 + offset;
                let expected = src as f32 * scale;
                assert!(
                    (coeffs[dst] - expected).abs() < 1e-3,
                    "band {band} bin {dst}: expected {expected}, got {}",
                    coeffs[dst]
                );
            }
        }

        // The source region below the extension is left untouched.
        for bin in 0..src_start {
            assert!((coeffs[bin] - bin as f32).abs() < 1e-6);
        }
        // Nothing is written past the extension end (14 * 12 + 25).
        for bin in (14 * 12 + 25)..256 {
            assert!(coeffs[bin].abs() < 1e-6, "bin {bin} should stay zero");
        }
    }

    /// The coupled subband range is [cplbegf, cplendf + 3), so `cplendf <
    /// cplbegf` alone is a legal high-band coupling configuration (BD-style
    /// DD+ 7.1 cores encode e.g. cplbegf=13/cplendf=12 on nearly every
    /// frame). Rejecting it desyncs the whole remaining block syntax.
    #[test]
    fn legacy_coupling_accepts_high_band_range() {
        let fullband_channels = 5usize;
        let mut bits = Vec::new();
        push_bits(&mut bits, 1, 1); // cplstre
        push_bits(&mut bits, 1, 1); // cplinu
        push_bits(&mut bits, 0b11111, 5); // chincpl, all coupled
        push_bits(&mut bits, 13, 4); // cplbegf
        push_bits(&mut bits, 12, 4); // cplendf -> ncplsubnd = 2
        push_bits(&mut bits, 1, 1); // cplbndstrc for band 1
        let bytes = bits_to_bytes(&bits, 4);

        let mut reader = super::BitReader::new(&bytes);
        let mut audio_frame = super::legacy_ac3_audio_frame_info(0, fullband_channels, true);
        let mut state = BlockSyntaxState::new(fullband_channels, true, 0);
        super::read_legacy_ac3_coupling_strategy(
            &mut reader,
            0,
            7,
            fullband_channels,
            &mut audio_frame,
            &mut state,
        )
        .expect("high-band coupling range must parse");
        assert!(audio_frame.coupling_in_use[0]);
        assert_eq!(state.ncplsubnd, 2);
        assert_eq!(state.ncplbnd, 1); // band 1 folded into band 0
        assert_eq!(reader.position(), 16); // every strategy bit consumed
    }

    /// Legacy AC-3 transmits cplstre/cplinu in every audblk regardless of
    /// acmod — mono included. Skipping the bits desyncs the whole block
    /// (real-world mono BD tracks then fail every frame).
    #[test]
    fn legacy_coupling_reads_strategy_bits_in_mono() {
        let mut bits = Vec::new();
        push_bits(&mut bits, 1, 1); // cplstre
        push_bits(&mut bits, 0, 1); // cplinu = 0 (mandatory in mono)
        let bytes = bits_to_bytes(&bits, 1);

        let mut reader = super::BitReader::new(&bytes);
        let mut audio_frame = super::legacy_ac3_audio_frame_info(0, 1, false);
        let mut state = BlockSyntaxState::new(1, false, 0);
        super::read_legacy_ac3_coupling_strategy(&mut reader, 0, 1, 1, &mut audio_frame, &mut state)
            .expect("mono coupling strategy bits must parse");
        assert!(!audio_frame.coupling_in_use[0]);
        assert_eq!(reader.position(), 2); // cplstre + cplinu consumed

        // cplinu=1 with fewer than two full-bandwidth channels is invalid data.
        let mut bits = Vec::new();
        push_bits(&mut bits, 1, 1); // cplstre
        push_bits(&mut bits, 1, 1); // cplinu = 1
        let bytes = bits_to_bytes(&bits, 1);
        let mut reader = super::BitReader::new(&bytes);
        let mut audio_frame = super::legacy_ac3_audio_frame_info(0, 1, false);
        let mut state = BlockSyntaxState::new(1, false, 0);
        let err = super::read_legacy_ac3_coupling_strategy(
            &mut reader,
            0,
            1,
            1,
            &mut audio_frame,
            &mut state,
        )
        .expect_err("coupling in mono must be rejected");
        assert!(matches!(err, ParseError::InvalidHeader("cpl-mono")));
    }

    /// An empty coupling range is a hard parse error: silently clearing
    /// coupling and returning Ok would leave the reader misaligned for every
    /// field after cplbndstrc.
    #[test]
    fn legacy_coupling_rejects_empty_range() {
        let fullband_channels = 5usize;
        let mut bits = Vec::new();
        push_bits(&mut bits, 1, 1); // cplstre
        push_bits(&mut bits, 1, 1); // cplinu
        push_bits(&mut bits, 0b11111, 5); // chincpl
        push_bits(&mut bits, 15, 4); // cplbegf
        push_bits(&mut bits, 0, 4); // cplendf -> ncplsubnd would be -12
        let bytes = bits_to_bytes(&bits, 4);

        let mut reader = super::BitReader::new(&bytes);
        let mut audio_frame = super::legacy_ac3_audio_frame_info(0, fullband_channels, true);
        let mut state = BlockSyntaxState::new(fullband_channels, true, 0);
        let err = super::read_legacy_ac3_coupling_strategy(
            &mut reader,
            0,
            7,
            fullband_channels,
            &mut audio_frame,
            &mut state,
        )
        .expect_err("empty coupling range must be rejected");
        assert!(matches!(err, ParseError::InvalidHeader("cpl-band-range")));
    }
}

/// Every value `parse_emdf_block` reads with `variable_bits` and then adds
/// to, converts or scales: refused when it does not fit, never wrapped or
/// truncated, and a payload size bounded by what is left of the block.
#[cfg(test)]
mod emdf_variable_bits_tests {
    use super::{MetadataParseState, parse_emdf_block};

    #[derive(Default)]
    struct Bits(Vec<bool>);

    impl Bits {
        fn put(&mut self, value: u32, width: usize) -> &mut Self {
            self.0
                .extend((0..width).rev().map(|bit| (value >> bit) & 1 != 0));
            self
        }

        /// `value` as `variable_bits(width)`, in as few groups as it takes.
        fn put_variable(&mut self, value: u32, width: usize) -> &mut Self {
            let mut groups = Vec::new();
            let mut rest = u64::from(value);
            loop {
                groups.push((rest & ((1 << width) - 1)) as u32);
                rest >>= width;
                if rest == 0 {
                    break;
                }
                rest -= 1;
            }
            self.put_groups(groups.iter().rev().copied(), width)
        }

        fn put_groups(
            &mut self,
            groups: impl ExactSizeIterator<Item = u32>,
            width: usize,
        ) -> &mut Self {
            let count = groups.len();
            for (index, group) in groups.enumerate() {
                self.put(group, width);
                self.0.push(index + 1 < count);
            }
            self
        }

        /// A `variable_bits(width)` whose value does not fit a `u32`.
        fn put_too_long(&mut self, width: usize) -> &mut Self {
            let all_ones = (1u32 << width) - 1;
            self.put_groups(std::iter::repeat_n(all_ones, 64 / width + 2), width)
        }

        /// Version 0, key 0.
        fn header(&mut self) -> &mut Self {
            self.put(0, 2).put(0, 3)
        }

        /// A payload header after its id: no sample offset, no duration or
        /// group id, no codec data, frame not aligned, then its size.
        fn after_id(&mut self, size: u32) -> &mut Self {
            self.put(0, 1)
                .put(0, 1)
                .put(0, 1)
                .put(0, 1)
                .put(1, 1)
                .put_variable(size, 8)
        }

        fn payload(&mut self, id: u32, bytes: &[u8]) -> &mut Self {
            if id < 0x1f {
                self.put(id, 5);
            } else {
                self.put(0x1f, 5).put_variable(id - 0x1f, 5);
            }
            self.after_id(bytes.len() as u32);
            for &byte in bytes {
                self.put(u32::from(byte), 8);
            }
            self
        }

        /// The block: sync, length in bytes, this body padded to a byte.
        fn block(&self) -> Vec<u8> {
            let mut body = self.0.clone();
            body.resize(body.len().div_ceil(8) * 8, false);
            let mut all = Bits::default();
            all.put(0x5838, 16).put((body.len() / 8) as u32, 16);
            all.0.extend(body);
            let mut bytes = vec![0u8; all.0.len() / 8];
            for (index, bit) in all.0.into_iter().enumerate() {
                bytes[index >> 3] |= u8::from(bit) << (7 - (index & 7));
            }
            bytes
        }
    }

    /// The ids of the payloads `parse_emdf_block` keeps, `None` for a
    /// rejected block.
    fn parse(block: &[u8]) -> Option<Vec<u8>> {
        let mut state = MetadataParseState::default();
        parse_emdf_block(block, 0, 0, &mut state)
            .map(|(info, _)| info.payloads.iter().map(|p| p.info.payload_id).collect())
    }

    #[test]
    fn a_plain_block_parses() {
        let block = Bits::default()
            .header()
            .payload(2, &[0xaa])
            .put(0, 5)
            .block();
        assert_eq!(parse(&block), Some(vec![2]));
        // An id past 0x1f is read through its `variable_bits` extension.
        let block = Bits::default()
            .header()
            .payload(0x1f + 40, &[0xaa])
            .put(0, 5)
            .block();
        assert_eq!(parse(&block), Some(vec![0x1f + 40]));
    }

    #[test]
    fn a_version_that_overflows_is_refused() {
        // 3 + (u32::MAX - 2) wrapped to version 0 in a release build: an
        // escaped version taken for the only one this parser reads.
        let mut bits = Bits::default();
        bits.put(3, 2)
            .put_variable(u32::MAX - 2, 2)
            .put(0, 3)
            .payload(2, &[0xaa])
            .put(0, 5);
        assert_eq!(parse(&bits.block()), None);
        let mut bits = Bits::default();
        bits.put(3, 2).put_too_long(2);
        assert_eq!(parse(&bits.block()), None);
    }

    #[test]
    fn a_key_that_overflows_is_refused() {
        let mut bits = Bits::default();
        bits.put(0, 2)
            .put(7, 3)
            .put_variable(u32::MAX - 6, 3)
            .payload(2, &[0xaa])
            .put(0, 5);
        assert_eq!(parse(&bits.block()), None);
        let mut bits = Bits::default();
        bits.put(0, 2).put(7, 3).put_too_long(3);
        assert_eq!(parse(&bits.block()), None);
    }

    #[test]
    fn a_payload_id_that_overflows_is_refused() {
        let mut bits = Bits::default();
        bits.header()
            .put(0x1f, 5)
            .put_variable(u32::MAX - 0x1e, 5)
            .after_id(1)
            .put(0, 8);
        assert_eq!(parse(&bits.block()), None);
        let mut bits = Bits::default();
        bits.header().put(0x1f, 5).put_too_long(5);
        assert_eq!(parse(&bits.block()), None);
    }

    #[test]
    fn a_payload_id_past_a_byte_is_skipped_not_truncated() {
        // 267 = 0x10b: `as u8` made it 11, an OAMD payload. It is skipped,
        // and the payload after it still read.
        let block = Bits::default()
            .header()
            .payload(0x100 + 11, &[0xaa, 0xbb])
            .payload(2, &[0xcc])
            .put(0, 5)
            .block();
        assert_eq!(parse(&block), Some(vec![2]));
    }

    #[test]
    fn a_block_of_skipped_payloads_is_still_consumed() {
        // Its only payload carries bytes that look like a block of their
        // own with an OAMD payload; the scan must step over all of it.
        let inner = Bits::default()
            .header()
            .payload(11, &[0x00])
            .put(0, 5)
            .block();
        let outer = Bits::default()
            .header()
            .payload(300, &inner)
            .put(0, 5)
            .block();
        let mut state = MetadataParseState::default();
        let (info, next) =
            parse_emdf_block(&outer, 0, 0, &mut state).expect("the outer block parses");
        assert!(info.payloads.is_empty());
        assert_eq!(next, outer.len());
        let blocks = super::scan_emdf_blocks(&outer);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].payloads.is_empty());
    }

    #[test]
    fn skipped_variable_fields_that_overflow_are_refused() {
        // The duration field (width 11) and the group id (width 2): the
        // fuzz crash ran the group id over.
        for (flags, width) in [((1, 0), 11), ((0, 1), 2)] {
            let mut bits = Bits::default();
            bits.header().put(2, 5).put(0, 1);
            bits.put(flags.0, 1);
            if flags.0 == 1 {
                bits.put_too_long(width);
            }
            bits.put(flags.1, 1);
            if flags.1 == 1 {
                bits.put_too_long(width);
            }
            bits.put(0, 1)
                .put(1, 1)
                .put_variable(1, 8)
                .put(0xaa, 8)
                .put(0, 5);
            assert_eq!(parse(&bits.block()), None, "width {width}");
        }
    }

    #[test]
    fn a_payload_size_that_overflows_is_refused() {
        let mut bits = Bits::default();
        bits.header()
            .put(2, 5)
            .put(0, 1)
            .put(0, 1)
            .put(0, 1)
            .put(0, 1)
            .put(1, 1)
            .put_too_long(8);
        assert_eq!(parse(&bits.block()), None);
    }

    #[test]
    fn a_payload_size_is_bounded_by_the_block() {
        // The largest size a stream can write is refused before anything is
        // allocated for it. On a 64-bit host the old check refused it too;
        // where `usize` is 32 bits, its `size * 8` wrapped and let it through
        // to a `Vec::with_capacity` of 4 GiB, which no test here can run.
        let mut bits = Bits::default();
        bits.header().put(2, 5).after_id(u32::MAX).put(0, 8);
        assert_eq!(parse(&bits.block()), None);

        // Exactly the bytes left in the block fit; one more does not.
        let body = |declared: u32| {
            let mut bits = Bits::default();
            bits.header().put(2, 5).after_id(declared);
            for _ in 0..4 {
                bits.put(0xaa, 8);
            }
            bits.block()
        };
        assert_eq!(parse(&body(4)), Some(vec![2]));
        assert_eq!(parse(&body(5)), None);
    }
}
