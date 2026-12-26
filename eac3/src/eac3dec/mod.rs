// SPDX-License-Identifier: GPL-3.0-or-later

mod aht;
mod aht_tables;
mod allocation;
mod bitstream;
mod carried;
mod decoder;
mod imdct;
mod joc;
mod metadata;
mod pcm;
mod qmf;
mod syncframe;

pub use decoder::{Decoder, PushResult};
pub use metadata::{
    JocObject, JocObjectData, JocPayload, OamdBlockUpdate, OamdElement, OamdElementKind,
    OamdObjectBlock, OamdObjectElement, OamdPayload, ParsedEmdfPayloadData, ParsedEmdfPayloadKind,
};
pub use pcm::{
    CORE_OAMD_LATENCY_SAMPLES, CorePcmFrame, JOC_LATENCY_SAMPLES, OAMD_LATENCY_SAMPLES,
    ObjectPcmDecoder, ObjectPcmFrame, ObjectPcmPushResult, PcmDecoder, PcmPushResult,
    dependent_chanmap_positions, merge_core_with_decoded_dependent, merge_core_with_dependent,
};
pub use syncframe::{
    AccessUnitInfo, AudioFrameInfo, AuxParseStatus, BlockDrcInfo, EmdfBlockInfo, EmdfPayloadInfo,
    EmdfSource, FrameType, ParseError, PayloadInfo, SkipFieldInfo, fullband_channel_order,
    inspect_access_unit, inspect_legacy_ac3_access_unit,
};
