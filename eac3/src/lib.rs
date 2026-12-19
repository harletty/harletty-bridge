#![doc = include_str!("../README.md")]

mod eac3dec;
pub mod extract;
pub mod parser;
mod types;

pub use eac3dec::{
    AccessUnitInfo, AudioFrameInfo, AuxParseStatus, BlockDrcInfo, CORE_OAMD_LATENCY_SAMPLES,
    CorePcmFrame, Decoder, EmdfBlockInfo, EmdfPayloadInfo, EmdfSource, FrameType,
    JOC_LATENCY_SAMPLES, JocObject, JocObjectData, JocPayload, OAMD_LATENCY_SAMPLES,
    OamdBlockUpdate, OamdElement, OamdElementKind, OamdObjectBlock, OamdObjectElement, OamdPayload,
    ObjectPcmDecoder, ObjectPcmFrame, ObjectPcmPushResult, ParseError as AccessUnitParseError,
    ParsedEmdfPayloadData, ParsedEmdfPayloadKind, PayloadInfo, PcmDecoder, PcmPushResult,
    PushResult, SkipFieldInfo, dependent_chanmap_positions, fullband_channel_order,
    inspect_access_unit, inspect_legacy_ac3_access_unit, merge_core_with_decoded_dependent,
    merge_core_with_dependent,
};
pub use extract::{ExtractError, Extractor, Frame};
pub use parser::{
    ChannelMode, FrameInfo, ParseError as HeaderParseError, SYNCWORD, SampleRateCode, StreamType,
    legacy_ac3_frame_size, parse_header, parse_legacy_ac3_header, raw_frame_size,
};
pub use types::{BedChannel, ObjectAnchor, Vec3};
