use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::byteorder::{WriteBytesBe, WriteBytesLe};
use crate::impl_u32_enum;
use truehd::structs::channel::ChannelLabel as DecodedChannelLabel;
use truehdd_macros::{ToBytes, caf_chunk_type};

pub fn write_caf_file_header<W: Write>(writer: &mut W) -> io::Result<()> {
    writer.write_all(b"caff")?;
    writer.write_all(&1u16.to_be_bytes())?;
    writer.write_all(&0u16.to_be_bytes())?;

    Ok(())
}

pub trait CAFChunk {
    fn chunk_type(&self) -> &[u8; 4];
    fn chunk_data(&self) -> Vec<u8>;

    fn write_all<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        writer.write_all(self.chunk_type())?;

        let chunk_date = self.chunk_data();
        writer.write_all(&(chunk_date.len() as u64).to_be_bytes())?;
        writer.write_all(&self.chunk_data())?;

        Ok(())
    }
}

#[derive(Debug, ToBytes)]
#[caf_chunk_type(b"desc")]
pub struct AudioFormat {
    pub sample_rate: f64,
    pub format_id: u32,
    pub format_flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub channels_per_frame: u32,
    pub bits_per_channel: u32,
}

#[derive(Debug, ToBytes)]
#[caf_chunk_type(b"chan")]
pub struct ChannelLayout {
    pub channel_layout_tag: ChannelLayoutTag,
    pub channel_bitmap: ChannelBitmap,
    /// How many descriptions follow. The field is part of the chunk whatever the
    /// layout tag, and a reader that does not find it treats the whole chunk as
    /// malformed and reports no channel layout at all.
    pub number_channel_descriptions: u32,
    pub channel_descriptions: Vec<ChannelDescription>,
}

impl ChannelLayout {
    /// A layout named by one of the standard tags.
    pub fn with_tag(channel_layout_tag: ChannelLayoutTag) -> Self {
        Self {
            channel_layout_tag,
            channel_bitmap: ChannelBitmap::Unused,
            number_channel_descriptions: 0,
            channel_descriptions: Vec::new(),
        }
    }

    /// A layout spelled out channel by channel, for orders no standard tag names.
    pub fn with_descriptions(labels: &[ChannelLabel]) -> Self {
        Self {
            channel_layout_tag: ChannelLayoutTag::UseChannelDescriptions,
            channel_bitmap: ChannelBitmap::Unused,
            number_channel_descriptions: labels.len() as u32,
            channel_descriptions: labels
                .iter()
                .map(|&channel_label| ChannelDescription {
                    channel_label,
                    channel_flags: 0,
                    coordinates: [0.0; 3],
                })
                .collect(),
        }
    }

    /// The layout that describes `labels`: the standard tag whose channel order they
    /// match exactly, or a description of each channel when no tag does.
    ///
    /// Samples are never reordered to fit a tag, so an order no tag names is described
    /// rather than relabelled.
    pub fn for_channel_labels(labels: &[ChannelLabel]) -> Self {
        match ChannelLayoutTag::for_channel_labels(labels) {
            Some(tag) => Self::with_tag(tag),
            None => Self::with_descriptions(labels),
        }
    }

    /// The layout a decode of `channel_count` channels is in, where the decoder's own
    /// labels describe every one of them.
    ///
    /// They do not always. A spatial presentation reports the labels of its bed alone:
    /// an LFE-only bed is one label for twelve channels, the other eleven being objects,
    /// which are not speakers and have no place in a channel layout. A label the
    /// decoder reports and CoreAudio does not name has the same effect, and so has one
    /// that stands for two channels. In each case the file is better left saying nothing
    /// about its layout than saying something untrue, so this returns `None`.
    pub fn for_decoded_channels(
        labels: &[DecodedChannelLabel],
        channel_count: usize,
        rear_pair: RearPairNames,
    ) -> Option<Self> {
        if labels.is_empty() || labels.len() != channel_count {
            return None;
        }

        let named = labels
            .iter()
            .map(|&label| ChannelLabel::for_decoded_label(label))
            .collect::<Option<Vec<_>>>()?;
        if (1..named.len()).any(|i| named[..i].contains(&named[i])) {
            return None;
        }

        Some(
            match (ChannelLayoutTag::for_channel_labels(&named), rear_pair) {
                (None, RearPairNames::Wav) => Self::for_channel_labels(&with_wav_surrounds(named)),
                _ => Self::for_channel_labels(&named),
            },
        )
    }

    /// The order a file of `channels` channels is taken to be in when nothing says what
    /// they are: that of a TrueHD presentation. `None` for a count with no usual order.
    pub fn assumed_order(channels: u32) -> Option<&'static [ChannelLabel]> {
        use ChannelLabel::*;

        Some(match channels {
            1 => &[Center],
            2 => &[Left, Right],
            3 => &[Left, Right, Center],
            4 => &[Left, Right, LeftSurround, RightSurround],
            5 => &[Left, Right, Center, LeftSurround, RightSurround],
            6 => &[Left, Right, Center, LFEScreen, LeftSurround, RightSurround],
            8 => &[
                Left,
                Right,
                Center,
                LFEScreen,
                LeftSurround,
                RightSurround,
                RearSurroundLeft,
                RearSurroundRight,
            ],
            _ => return None,
        })
    }
}

/// What a layout that has to describe its channels, no tag naming their order, calls a
/// rear pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RearPairNames {
    /// As CoreAudio names that of a WAV file: "Back Left" is `LeftSurround` there, and
    /// "Side Left" `LeftSurroundDirect`. The one to use: ffmpeg reads them too.
    Wav,
    /// `RearSurroundLeft` and `RearSurroundRight`, the side pair being `LeftSurround`
    /// and `RightSurround`, as in the tags. ffmpeg has no name for them in a
    /// description: it reads unknown channels and refuses to convert the file.
    RearSurround,
}

/// The labels with the names of [`RearPairNames::Wav`].
///
/// Without a side pair the rear one is the surround pair, that of a 5.1. Where the side
/// pair's names are taken by other channels the labels stay as they are.
fn with_wav_surrounds(labels: Vec<ChannelLabel>) -> Vec<ChannelLabel> {
    use ChannelLabel::*;

    let has = |pair: [ChannelLabel; 2]| labels.iter().any(|label| pair.contains(label));
    let sides = has([LeftSurround, RightSurround]);
    if !has([RearSurroundLeft, RearSurroundRight])
        || sides && has([LeftSurroundDirect, RightSurroundDirect])
    {
        return labels;
    }
    labels
        .into_iter()
        .map(|label| match label {
            LeftSurround => LeftSurroundDirect,
            RightSurround => RightSurroundDirect,
            RearSurroundLeft => LeftSurround,
            RearSurroundRight => RightSurround,
            other => other,
        })
        .collect()
}

#[allow(non_camel_case_types)]
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelLayoutTag {
    /// Use the array of AudioChannelDescriptions to define the mapping.
    UseChannelDescriptions = 0 << 16,
    /// Use the bitmap to define the mapping.
    UseChannelBitmap = 1 << 16,

    // 1 channel layout
    /// Standard mono stream
    Mono = (100 << 16) | 1,

    // 2 channel layouts
    /// Standard stereo stream (L R)
    Stereo = (101 << 16) | 2,
    /// Standard stereo stream (L R) - implied headphone playback
    StereoHeadphones = (102 << 16) | 2,
    /// Matrix encoded stereo stream (Lt, Rt)
    MatrixStereo = (103 << 16) | 2,
    /// Mid/Side recording
    MidSide = (104 << 16) | 2,
    /// Coincident mic pair (often 2 figure 8's)
    XY = (105 << 16) | 2,
    /// Binaural stereo (left, right)
    Binaural = (106 << 16) | 2,

    // Symmetric arrangements
    /// Ambisonic B Format (W, X, Y, Z)
    AmbisonicBFormat = (107 << 16) | 4,
    /// Quadraphonic (front left, front right, back left, back right)
    Quadraphonic = (108 << 16) | 4,
    /// Pentagonal (left, right, rear left, rear right, center)
    Pentagonal = (109 << 16) | 5,
    /// Hexagonal (left, right, rear left, rear right, center, rear)
    Hexagonal = (110 << 16) | 6,
    /// Octagonal (front left, front right, rear left, rear right, front center, rear center, side left, side right)
    Octagonal = (111 << 16) | 8,
    /// Cube (left, right, rear left, rear right, top left, top right, top rear left, top rear right)
    Cube = (112 << 16) | 8,

    // MPEG defined layouts
    MPEG_3_0_A = (113 << 16) | 3,        // L R C
    MPEG_3_0_B = (114 << 16) | 3,        // C L R
    MPEG_4_0_A = (115 << 16) | 4,        // L R C Cs
    MPEG_4_0_B = (116 << 16) | 4,        // C L R Cs
    MPEG_5_0_A = (117 << 16) | 5,        // L R C Ls Rs
    MPEG_5_0_B = (118 << 16) | 5,        // L R Ls Rs C
    MPEG_5_0_C = (119 << 16) | 5,        // L C R Ls Rs
    MPEG_5_0_D = (120 << 16) | 5,        // C L R Ls Rs
    MPEG_5_1_A = (121 << 16) | 6,        // L R C LFE Ls Rs
    MPEG_5_1_B = (122 << 16) | 6,        // L R Ls Rs C LFE
    MPEG_5_1_C = (123 << 16) | 6,        // L C R Ls Rs LFE
    MPEG_5_1_D = (124 << 16) | 6,        // C L R Ls Rs LFE
    MPEG_6_1_A = (125 << 16) | 7,        // L R C LFE Ls Rs Cs
    MPEG_7_1_A = (126 << 16) | 8,        // L R C LFE Ls Rs Lc Rc
    MPEG_7_1_B = (127 << 16) | 8,        // C Lc Rc L R Ls Rs LFE
    MPEG_7_1_C = (128 << 16) | 8,        // L R C LFE Ls Rs Rls Rrs
    EmagicDefault_7_1 = (129 << 16) | 8, // L R Ls Rs C LFE Lc Rc
    SMPTE_DTV = (130 << 16) | 8,         // L R C LFE Ls Rs Lt Rt

    // ITU defined layouts
    ITU_2_1 = (131 << 16) | 3, // L R Cs
    ITU_2_2 = (132 << 16) | 4, // L R Ls Rs

    // DVD defined layouts
    DVD_4 = (133 << 16) | 3,  // L R LFE
    DVD_5 = (134 << 16) | 4,  // L R LFE Cs
    DVD_6 = (135 << 16) | 5,  // L R LFE Ls Rs
    DVD_10 = (136 << 16) | 4, // L R C LFE
    DVD_11 = (137 << 16) | 5, // L R C LFE Cs
    DVD_18 = (138 << 16) | 5, // L R Ls Rs LFE
    DVD_20 = (139 << 16) | 6, // L R Ls Rs C Cs
    DVD_21 = (140 << 16) | 7, // L R Ls Rs C Rls Rrs

    // AAC/MPEG-4
    AAC_6_0 = (141 << 16) | 6,       // C L R Ls Rs Cs
    AAC_6_1 = (142 << 16) | 7,       // C L R Ls Rs Cs Lfe
    AAC_7_0 = (143 << 16) | 7,       // C L R Ls Rs Rls Rrs
    AAC_Octagonal = (144 << 16) | 8, // C L R Ls Rs Rls Rrs Cs

    // TMH
    TMH_10_2_std = (145 << 16) | 16,
    TMH_10_2_full = (146 << 16) | 21,

    /// Reserved, do not use
    ReservedDoNotUse = 147 << 16,
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelBitmap {
    /// No bitmap. What the field must hold whenever the layout is named by a tag or
    /// spelled out by descriptions, which is every layout this crate writes.
    Unused = 0,
    Left = 1 << 0,
    Right = 1 << 1,
    Center = 1 << 2,
    LFEScreen = 1 << 3,
    /// WAVE: "Back Left"
    LeftSurround = 1 << 4,
    /// WAVE: "Back Right"
    RightSurround = 1 << 5,
    LeftCenter = 1 << 6,
    RightCenter = 1 << 7,
    /// WAVE: "Back Center"
    CenterSurround = 1 << 8,
    /// WAVE: "Side Left"
    LeftSurroundDirect = 1 << 9,
    /// WAVE: "Side Right"
    RightSurroundDirect = 1 << 10,
    TopCenterSurround = 1 << 11,
    /// WAVE: "Top Front Left"
    VerticalHeightLeft = 1 << 12,
    /// WAVE: "Top Front Center"
    VerticalHeightCenter = 1 << 13,
    /// WAVE: "Top Front Right"
    VerticalHeightRight = 1 << 14,
    TopBackLeft = 1 << 15,
    TopBackCenter = 1 << 16,
    TopBackRight = 1 << 17,
}

#[derive(Debug, Clone, ToBytes)]
pub struct ChannelDescription {
    pub channel_label: ChannelLabel,
    pub channel_flags: u32,
    pub coordinates: [f32; 3],
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types, clippy::upper_case_acronyms)]
pub enum ChannelLabel {
    /// unknown role or unspecified other use for channel
    Unknown = 0xFFFFFFFF,
    /// channel is present, but has no intended role or destination
    Unused = 0,
    /// channel is described solely by the mCoordinates fields
    UseCoordinates = 100,

    Left = 1,
    Right = 2,
    Center = 3,
    LFEScreen = 4,
    /// WAVE (.wav files): "Back Left"
    LeftSurround = 5,
    /// WAVE: "Back Right"
    RightSurround = 6,
    LeftCenter = 7,
    RightCenter = 8,
    /// WAVE: "Back Center or plain \"Rear Surround\""
    CenterSurround = 9,
    /// WAVE: "Side Left"
    LeftSurroundDirect = 10,
    /// WAVE: "Side Right"
    RightSurroundDirect = 11,
    TopCenterSurround = 12,
    /// WAVE: "Top Front Left"
    VerticalHeightLeft = 13,
    /// WAVE: "Top Front Center"
    VerticalHeightCenter = 14,
    /// WAVE: "Top Front Right"
    VerticalHeightRight = 15,
    TopBackLeft = 16,
    TopBackCenter = 17,
    TopBackRight = 18,
    RearSurroundLeft = 33,
    RearSurroundRight = 34,
    LeftWide = 35,
    RightWide = 36,
    LFE2 = 37,
    /// matrix encoded 4 channels
    LeftTotal = 38,
    /// matrix encoded 4 channels
    RightTotal = 39,
    HearingImpaired = 40,
    Narration = 41,
    Mono = 42,
    DialogCentricMix = 43,
    /// back center, non diffuse
    CenterSurroundDirect = 44,

    // first order ambisonic channels
    AmbisonicW = 200,
    AmbisonicX = 201,
    AmbisonicY = 202,
    AmbisonicZ = 203,

    // Mid/Side Recording
    MSMid = 204,
    MSSide = 205,

    // X-Y Recording
    XYX = 206,
    XYY = 207,

    // other
    HeadphonesLeft = 301,
    HeadphonesRight = 302,
    ClickTrack = 304,
    ForeignLanguage = 305,
}

impl_u32_enum!(ChannelLayoutTag);
impl_u32_enum!(ChannelBitmap);
impl_u32_enum!(ChannelLabel);

/// The channel order each standard tag names. A tag says both which speakers are
/// present and in what order they are interleaved, so it may only be written for an
/// order that matches one of these entries exactly.
const STANDARD_LAYOUTS: &[(ChannelLayoutTag, &[ChannelLabel])] = {
    use ChannelLabel::*;
    use ChannelLayoutTag as Tag;

    &[
        (Tag::Mono, &[Center]),
        (Tag::Stereo, &[Left, Right]),
        (
            Tag::Quadraphonic,
            &[Left, Right, LeftSurround, RightSurround],
        ),
        (Tag::MPEG_3_0_A, &[Left, Right, Center]),
        (Tag::MPEG_3_0_B, &[Center, Left, Right]),
        (Tag::MPEG_4_0_A, &[Left, Right, Center, CenterSurround]),
        (Tag::MPEG_4_0_B, &[Center, Left, Right, CenterSurround]),
        (
            Tag::MPEG_5_0_A,
            &[Left, Right, Center, LeftSurround, RightSurround],
        ),
        (
            Tag::MPEG_5_0_B,
            &[Left, Right, LeftSurround, RightSurround, Center],
        ),
        (
            Tag::MPEG_5_0_C,
            &[Left, Center, Right, LeftSurround, RightSurround],
        ),
        (
            Tag::MPEG_5_0_D,
            &[Center, Left, Right, LeftSurround, RightSurround],
        ),
        (
            Tag::MPEG_5_1_A,
            &[Left, Right, Center, LFEScreen, LeftSurround, RightSurround],
        ),
        (
            Tag::MPEG_5_1_B,
            &[Left, Right, LeftSurround, RightSurround, Center, LFEScreen],
        ),
        (
            Tag::MPEG_5_1_C,
            &[Left, Center, Right, LeftSurround, RightSurround, LFEScreen],
        ),
        (
            Tag::MPEG_5_1_D,
            &[Center, Left, Right, LeftSurround, RightSurround, LFEScreen],
        ),
        (
            Tag::MPEG_6_1_A,
            &[
                Left,
                Right,
                Center,
                LFEScreen,
                LeftSurround,
                RightSurround,
                CenterSurround,
            ],
        ),
        (
            Tag::MPEG_7_1_A,
            &[
                Left,
                Right,
                Center,
                LFEScreen,
                LeftSurround,
                RightSurround,
                LeftCenter,
                RightCenter,
            ],
        ),
        (
            Tag::MPEG_7_1_B,
            &[
                Center,
                LeftCenter,
                RightCenter,
                Left,
                Right,
                LeftSurround,
                RightSurround,
                LFEScreen,
            ],
        ),
        (
            Tag::MPEG_7_1_C,
            &[
                Left,
                Right,
                Center,
                LFEScreen,
                LeftSurround,
                RightSurround,
                RearSurroundLeft,
                RearSurroundRight,
            ],
        ),
    ]
};

impl ChannelLabel {
    /// The label naming the same speaker as one the decoder reports.
    ///
    /// `Tsl`/`Tsr`, the top side pair, have no CoreAudio label. Reporting the nearest
    /// one would move a speaker, so they have none here either, and a presentation
    /// carrying them is left without a stated layout rather than with a wrong one.
    pub fn for_decoded_label(label: DecodedChannelLabel) -> Option<Self> {
        use DecodedChannelLabel as D;

        Some(match label {
            D::L => Self::Left,
            D::R => Self::Right,
            D::C => Self::Center,
            D::LFE => Self::LFEScreen,
            D::LFE2 => Self::LFE2,
            // The 5.1 surround pair. CoreAudio names this pair for what a 5.1 layout
            // puts there, and the back pair separately.
            D::Ls => Self::LeftSurround,
            D::Rs => Self::RightSurround,
            D::Lb => Self::RearSurroundLeft,
            D::Rb => Self::RearSurroundRight,
            D::Cb => Self::CenterSurround,
            D::Lsd => Self::LeftSurroundDirect,
            D::Rsd => Self::RightSurroundDirect,
            D::Lsc => Self::LeftCenter,
            D::Rsc => Self::RightCenter,
            D::Lw => Self::LeftWide,
            D::Rw => Self::RightWide,
            D::Tfl => Self::VerticalHeightLeft,
            D::Tfc => Self::VerticalHeightCenter,
            D::Tfr => Self::VerticalHeightRight,
            D::Tbl => Self::TopBackLeft,
            D::Tbr => Self::TopBackRight,
            D::Tc => Self::TopCenterSurround,
            D::Tsl | D::Tsr => return None,
        })
    }
}

impl ChannelLayoutTag {
    /// The tag whose channel order is exactly `labels`, if one names it.
    ///
    /// An order no tag names has no tag: the caller writes descriptions instead. A tag
    /// that merely has the right channel count would rename the channels the samples
    /// are actually in, which is how a rear pair ends up in front of the listener.
    pub fn for_channel_labels(labels: &[ChannelLabel]) -> Option<Self> {
        if labels.is_empty() {
            return None;
        }

        STANDARD_LAYOUTS
            .iter()
            .find(|(_, order)| *order == labels)
            .map(|&(tag, _)| tag)
    }
}

/// PCM data type (integer vs floating point)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PCMDataType {
    SignedInteger,
    Float,
}

/// Audio data endianness
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endianness {
    BigEndian,
    LittleEndian,
}

/// Linear PCM format flags builder following Core Audio specification
#[derive(Debug, Clone, Copy)]
pub struct LinearPCMFormatFlags {
    /// kLinearPCMFormatFlagIsFloat (bit 0)
    pub is_float: bool,
    /// kLinearPCMFormatFlagIsLittleEndian (bit 1)
    pub is_little_endian: bool,
}

impl LinearPCMFormatFlags {
    /// Create format flags for the given PCM configuration
    pub fn new(data_type: PCMDataType, endianness: Endianness, _bits_per_channel: u32) -> Self {
        Self {
            is_float: matches!(data_type, PCMDataType::Float),
            is_little_endian: matches!(endianness, Endianness::LittleEndian),
        }
    }

    /// Convert to u32 format flags value
    pub fn to_u32(self) -> u32 {
        let mut flags = 0u32;

        if self.is_float {
            flags |= 1 << 0; // kLinearPCMFormatFlagIsFloat
        }
        if self.is_little_endian {
            flags |= 1 << 1; // kLinearPCMFormatFlagIsLittleEndian
        }

        flags
    }

    /// Create flags for big-endian signed integer PCM (most common for CAF)
    pub fn big_endian_signed_integer(bits_per_channel: u32) -> Self {
        Self::new(
            PCMDataType::SignedInteger,
            Endianness::BigEndian,
            bits_per_channel,
        )
    }

    /// Create flags for little-endian signed integer PCM
    pub fn little_endian_signed_integer(bits_per_channel: u32) -> Self {
        Self::new(
            PCMDataType::SignedInteger,
            Endianness::LittleEndian,
            bits_per_channel,
        )
    }

    /// Create flags for big-endian floating point PCM
    pub fn big_endian_float(bits_per_channel: u32) -> Self {
        Self::new(PCMDataType::Float, Endianness::BigEndian, bits_per_channel)
    }

    /// Create flags for little-endian floating point PCM
    pub fn little_endian_float(bits_per_channel: u32) -> Self {
        Self::new(
            PCMDataType::Float,
            Endianness::LittleEndian,
            bits_per_channel,
        )
    }
}

/// CAF writer that supports writing headers with unknown length and updating them later
pub struct CAFWriter<W: Write + Seek> {
    writer: W,
    audio_format: Option<AudioFormat>,
    channel_layout: Option<ChannelLayout>,
    data_chunk_start: Option<u64>,
    data_size_position: Option<u64>,
    data_written: u64,
    finished: bool,
    endianness: Endianness,
    /// Whether the layout is a guess from the channel count, and where the chunk
    /// that states it starts once it is written.
    layout_guessed: bool,
    guessed_layout_at: Option<u64>,
}

/// Information extracted from parsing an existing CAF file
#[derive(Debug)]
pub struct CAFFileInfo {
    pub data_size_position: u64,
    pub data_chunk_start: u64,
    pub audio_format: Option<AudioFormat>,
    pub channel_layout: Option<ChannelLayout>,
    pub endianness: Endianness,
}

/// Parse an existing CAF file to extract header positions and metadata
pub fn parse_caf_file<R: Read + Seek>(mut reader: R) -> io::Result<CAFFileInfo> {
    // Read and verify CAF file header
    let mut header = [0u8; 8];
    reader.read_exact(&mut header)?;

    if &header[0..4] != b"caff" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Not a valid CAF file - missing 'caff' signature",
        ));
    }

    let mut audio_format = None;
    let channel_layout = None;
    let mut data_size_position = None;
    let mut data_chunk_start = None;
    let mut endianness = Endianness::BigEndian; // Default CAF endianness

    // Parse chunks until we find the data chunk
    loop {
        let current_pos = reader.stream_position()?;

        // Read chunk type (4 bytes)
        let mut chunk_type = [0u8; 4];
        match reader.read_exact(&mut chunk_type) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }

        // Read chunk size (8 bytes, big-endian)
        let mut size_bytes = [0u8; 8];
        reader.read_exact(&mut size_bytes)?;
        let chunk_size = u64::from_be_bytes(size_bytes);

        match &chunk_type {
            b"desc" => {
                // Audio description chunk
                let mut f64_bytes = [0u8; 8];
                reader.read_exact(&mut f64_bytes)?;
                let sample_rate = f64::from_be_bytes(f64_bytes);

                let mut u32_bytes = [0u8; 4];
                reader.read_exact(&mut u32_bytes)?;
                let format_id = u32::from_be_bytes(u32_bytes);

                reader.read_exact(&mut u32_bytes)?;
                let format_flags = u32::from_be_bytes(u32_bytes);

                reader.read_exact(&mut u32_bytes)?;
                let bytes_per_packet = u32::from_be_bytes(u32_bytes);

                reader.read_exact(&mut u32_bytes)?;
                let frames_per_packet = u32::from_be_bytes(u32_bytes);

                reader.read_exact(&mut u32_bytes)?;
                let channels_per_frame = u32::from_be_bytes(u32_bytes);

                reader.read_exact(&mut u32_bytes)?;
                let bits_per_channel = u32::from_be_bytes(u32_bytes);

                // Extract endianness from format flags
                // Bit 1: kLinearPCMFormatFlagIsLittleEndian
                endianness = if format_flags & (1 << 1) != 0 {
                    Endianness::LittleEndian
                } else {
                    Endianness::BigEndian
                };

                audio_format = Some(AudioFormat {
                    sample_rate,
                    format_id,
                    format_flags,
                    bytes_per_packet,
                    frames_per_packet,
                    channels_per_frame,
                    bits_per_channel,
                });
            }
            b"chan" => {
                // Channel layout chunk - skip for now since it's complex to parse
                reader.seek(SeekFrom::Current(chunk_size as i64))?;
            }
            b"data" => {
                // Data chunk found!
                data_size_position = Some(current_pos + 4); // Position after chunk type

                // Skip the chunk size (already read) and edit count (4 bytes)
                let mut u32_bytes = [0u8; 4];
                reader.read_exact(&mut u32_bytes)?;
                let _edit_count = u32::from_be_bytes(u32_bytes);
                data_chunk_start = Some(reader.stream_position()?);

                // We found the data chunk, we can stop parsing
                break;
            }
            _ => {
                // Skip unknown chunks
                reader.seek(SeekFrom::Current(chunk_size as i64))?;
            }
        }
    }

    let data_size_position = data_size_position.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "CAF file does not contain a data chunk",
        )
    })?;

    let data_chunk_start = data_chunk_start.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "CAF file data chunk is malformed",
        )
    })?;

    Ok(CAFFileInfo {
        data_size_position,
        data_chunk_start,
        audio_format,
        channel_layout,
        endianness,
    })
}

impl<W: Write + Seek> CAFWriter<W> {
    /// Create a new CAF writer
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            audio_format: None,
            channel_layout: None,
            data_chunk_start: None,
            data_size_position: None,
            data_written: 0,
            finished: false,
            endianness: Endianness::BigEndian, // Default CAF endianness
            layout_guessed: false,
            guessed_layout_at: None,
        }
    }

    /// Create a CAF writer from an existing CAF file, resuming at the end
    pub fn from_existing_file(mut writer: W) -> io::Result<Self>
    where
        W: Read,
    {
        // Parse the existing CAF file to get positions
        let file_info = {
            let current_pos = writer.stream_position()?;
            writer.seek(SeekFrom::Start(0))?;
            let info = parse_caf_file(&mut writer)?;
            writer.seek(SeekFrom::Start(current_pos))?;
            info
        };

        // Seek to the end of the file to resume writing
        writer.seek(SeekFrom::End(0))?;

        Ok(Self {
            writer,
            audio_format: file_info.audio_format,
            channel_layout: file_info.channel_layout,
            data_chunk_start: Some(file_info.data_chunk_start),
            data_size_position: Some(file_info.data_size_position),
            data_written: 0, // Will be calculated dynamically in finish()
            finished: false,
            endianness: file_info.endianness,
            layout_guessed: false,
            guessed_layout_at: None,
        })
    }

    /// Create a CAF writer from parsed file info and a writer positioned at the end
    pub fn from_parsed_info(mut writer: W, file_info: CAFFileInfo) -> io::Result<Self> {
        // Seek to the end of the file to resume writing
        writer.seek(SeekFrom::End(0))?;

        Ok(Self {
            writer,
            audio_format: file_info.audio_format,
            channel_layout: file_info.channel_layout,
            data_chunk_start: Some(file_info.data_chunk_start),
            data_size_position: Some(file_info.data_size_position),
            data_written: 0, // Will be calculated dynamically in finish()
            finished: false,
            endianness: file_info.endianness,
            layout_guessed: false,
            guessed_layout_at: None,
        })
    }

    /// Helper method to check if writer is already finished
    fn check_not_finished(&self) -> io::Result<()> {
        if self.finished {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Writer already finished",
            ));
        }
        Ok(())
    }

    /// Helper method to ensure header has been written
    fn ensure_header_written(&self) -> io::Result<()> {
        if self.data_chunk_start.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Must call write_header() before this operation",
            ));
        }
        Ok(())
    }

    /// Helper method to get data size position, ensuring header was written
    fn get_data_size_position(&self) -> io::Result<u64> {
        self.data_size_position.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Must call write_header() before finish()",
            )
        })
    }

    /// Helper method to ensure audio format is configured
    fn ensure_audio_format(&self) -> io::Result<&AudioFormat> {
        self.audio_format.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Audio format must be set before writing header",
            )
        })
    }

    /// Set audio format parameters from decoded stream info
    pub fn set_audio_format(
        &mut self,
        sample_rate: f64,
        channels: u32,
        bits_per_channel: u32,
    ) -> io::Result<()> {
        self.set_audio_format_with_options(
            sample_rate,
            channels,
            bits_per_channel,
            PCMDataType::SignedInteger,
            Endianness::BigEndian,
        )
    }

    /// Set audio format with explicit PCM data type and endianness
    pub fn set_audio_format_with_options(
        &mut self,
        sample_rate: f64,
        channels: u32,
        bits_per_channel: u32,
        data_type: PCMDataType,
        endianness: Endianness,
    ) -> io::Result<()> {
        let format_flags = LinearPCMFormatFlags::new(data_type, endianness, bits_per_channel);

        self.audio_format = Some(AudioFormat {
            sample_rate,
            format_id: u32::from_be_bytes(*b"lpcm"),
            format_flags: format_flags.to_u32(),
            bytes_per_packet: (bits_per_channel / 8) * channels,
            frames_per_packet: 1,
            channels_per_frame: channels,
            bits_per_channel,
        });

        // Store the endianness for use in data writing
        self.endianness = endianness;
        Ok(())
    }

    /// Set channel layout (optional)
    pub fn set_channel_layout(&mut self, layout: ChannelLayout) {
        self.channel_layout = Some(layout);
    }

    /// Create a channel layout from the channel count alone, assuming the order a
    /// TrueHD presentation decodes in.
    ///
    /// A count cannot tell one order from another — `L R C LFE Ls Rs` and
    /// `L R Ls Rs C LFE` are both six channels — so this states the order it assumes
    /// and derives the tag from it. Prefer [`Self::set_channel_layout`] with
    /// [`ChannelLayout::for_channel_labels`] wherever the decoded labels are at hand.
    pub fn set_basic_channel_layout(&mut self, channels: u32) -> io::Result<()> {
        if let Some(order) = ChannelLayout::assumed_order(channels) {
            self.channel_layout = Some(ChannelLayout::for_channel_labels(order));
        }
        Ok(())
    }

    /// Begin writing the CAF file. Must be called before write_data.
    pub fn write_header(&mut self) -> io::Result<()> {
        self.check_not_finished()?;
        self.ensure_audio_format()?;

        // Write CAF file header
        write_caf_file_header(&mut self.writer)?;

        // Write Audio Description chunk
        if let Some(ref audio_format) = self.audio_format {
            audio_format.write_all(&mut self.writer)?;
        }

        // Write Channel Layout chunk if present
        if let Some(ref layout) = self.channel_layout {
            if self.layout_guessed {
                self.guessed_layout_at = Some(self.writer.stream_position()?);
            }
            layout.write_all(&mut self.writer)?;
        }

        // Write Data chunk header with placeholder size (0)
        self.writer.write_all(b"data")?; // chunk type
        self.data_size_position = Some(self.writer.stream_position()?);
        self.writer.write_all(&(-1i64).to_be_bytes())?; // unknown size

        // Write edit count (always 0 for new files)
        self.writer.write_all(&0u32.to_be_bytes())?;

        self.data_chunk_start = Some(self.writer.stream_position()?);
        Ok(())
    }

    /// Take back a layout guessed from the channel count, once the channels turn out to
    /// be others. Its chunk becomes a `free` one, which a CAF reader skips: the samples
    /// after it stay where they are. A layout that is no guess stays.
    pub fn withdraw_guessed_layout(&mut self) -> io::Result<()> {
        self.check_not_finished()?;
        if let Some(at) = self.guessed_layout_at.take() {
            let end = self.writer.stream_position()?;
            self.writer.seek(SeekFrom::Start(at))?;
            self.writer.write_all(b"free")?;
            self.writer.seek(SeekFrom::Start(end))?;
            self.channel_layout = None;
        }
        Ok(())
    }

    /// Write audio data (PCM samples)
    pub fn write_data(&mut self, data: &[u8]) -> io::Result<()> {
        self.ensure_header_written()?;
        self.check_not_finished()?;

        self.writer.write_all(data)?;
        self.data_written += data.len() as u64;
        Ok(())
    }

    /// Finish writing and update the data chunk size
    pub fn finish(&mut self) -> io::Result<()> {
        if self.finished {
            return Ok(()); // Already finished
        }

        let data_size_pos = self.get_data_size_position()?;
        let data_start = self.data_chunk_start.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Must call write_header() before finish()",
            )
        })?;

        let current_pos = self.writer.stream_position()?;

        // Calculate the actual data size from file positions
        // This works even when resuming from an existing file
        let actual_data_size = current_pos - data_start;
        let chunk_size = actual_data_size + 4; // + 4 bytes for edit count

        // Seek back to data size position and update it
        self.writer.seek(SeekFrom::Start(data_size_pos))?;
        self.writer.write_all(&(chunk_size as i64).to_be_bytes())?;

        // Seek back to end of file
        self.writer.seek(SeekFrom::Start(current_pos))?;

        self.finished = true;
        Ok(())
    }

    /// Get the underlying writer (consumes the CAFWriter)
    pub fn into_inner(mut self) -> io::Result<W> {
        use std::mem::ManuallyDrop;
        use std::ptr;

        if !self.finished {
            self.finish()?;
        }

        // Convert self to ManuallyDrop to prevent Drop from running
        let manual = ManuallyDrop::new(self);

        // Safety: We're taking ownership of writer and preventing Drop from running
        unsafe { Ok(ptr::read(&manual.writer)) }
    }

    /// Get statistics about the written data
    pub fn stats(&self) -> CAFWriterStats {
        CAFWriterStats {
            data_written: self.data_written,
            finished: self.finished,
        }
    }
}

/// Statistics about the CAF writer
#[derive(Debug, Clone)]
pub struct CAFWriterStats {
    pub data_written: u64,
    pub finished: bool,
}

/// Helper methods for working with TrueHD streams
impl<W: Write + Seek> CAFWriter<W> {
    /// Configure the writer from decoded stream parameters.
    ///
    /// `labels` are the speakers of the channels, in file order, and what the layout is
    /// named from. Where they do not cover every channel, the others being objects, or
    /// include one CoreAudio cannot name, the file states no layout. `None` is for
    /// channels nothing is known about: the layout then falls back to the order this many
    /// are assumed to decode in, which is a guess and is documented as one.
    pub fn configure_audio_format(
        &mut self,
        sample_rate: u32,
        channels: u32,
        bits_per_channel: u32,
        labels: Option<&[DecodedChannelLabel]>,
        rear_pair: RearPairNames,
    ) -> io::Result<()> {
        self.set_audio_format(sample_rate as f64, channels, bits_per_channel)?;

        match labels {
            Some(labels) => {
                self.channel_layout =
                    ChannelLayout::for_decoded_channels(labels, channels as usize, rear_pair);
            }
            None => {
                self.set_basic_channel_layout(channels)?;
                self.layout_guessed = true;
            }
        }

        Ok(())
    }

    /// Convenience method to write 24-bit PCM data from TrueHD decoder
    /// Expects interleaved samples in i32 format (with 24-bit of effective data)
    pub fn write_pcm_24bit_as_packed(&mut self, samples: &[i32]) -> io::Result<()> {
        let mut buffer = Vec::with_capacity(samples.len() * 3);

        for &sample in samples {
            match self.endianness {
                Endianness::BigEndian => {
                    // Convert i32 to 24-bit big-endian
                    let bytes = sample.to_be_bytes();
                    buffer.extend_from_slice(&bytes[1..4]); // Skip the most significant byte for 24-bit
                }
                Endianness::LittleEndian => {
                    // Convert i32 to 24-bit little-endian
                    let bytes = sample.to_le_bytes();
                    buffer.extend_from_slice(&bytes[0..3]); // Take the 3 least significant bytes
                }
            }
        }

        self.write_data(&buffer)
    }
}

// Implement Drop to ensure finish() is called
impl<W: Write + Seek> Drop for CAFWriter<W> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_caf_writer_basic() -> io::Result<()> {
        let buffer = Vec::new();
        let cursor = Cursor::new(buffer);
        let mut writer = CAFWriter::new(cursor);

        // Configure for stereo 24-bit at 48kHz
        writer.set_audio_format(48000.0, 2, 24)?;
        writer.set_basic_channel_layout(2)?;
        writer.write_header()?;

        // Write some dummy audio data
        let audio_data = vec![0u8; 1024];
        writer.write_data(&audio_data)?;

        writer.finish()?;

        // Get the buffer back from the writer
        let cursor = writer.into_inner()?;
        let buffer = cursor.into_inner();

        // Check that we have a valid CAF file
        assert_eq!(&buffer[0..4], b"caff");
        assert!(buffer.len() > 50); // Should have header + chunks

        Ok(())
    }

    #[test]
    fn test_caf_writer_pcm_conversion() -> io::Result<()> {
        let buffer = Vec::new();
        let cursor = Cursor::new(buffer);
        let mut writer = CAFWriter::new(cursor);

        writer.configure_audio_format(48000, 2, 24, None, RearPairNames::Wav)?;
        writer.write_header()?;

        // Test PCM conversion
        let samples = vec![0x123456i32, 0x789ABCi32]; // 24-bit samples
        writer.write_pcm_24bit_as_packed(&samples)?;

        let stats = writer.stats();
        assert_eq!(stats.data_written, 6); // 2 samples × 3 bytes each

        writer.finish()?;

        Ok(())
    }

    #[test]
    fn test_endianness_detection_big_endian() -> io::Result<()> {
        let buffer = Vec::new();
        let cursor = Cursor::new(buffer);
        let mut writer = CAFWriter::new(cursor);

        // Configure for big-endian (default CAF)
        writer.set_audio_format_with_options(
            48000.0,
            2,
            24,
            PCMDataType::SignedInteger,
            Endianness::BigEndian,
        )?;
        writer.write_header()?;
        writer.finish()?;

        // Get the buffer back and parse it
        let cursor = writer.into_inner()?;
        let buffer = cursor.into_inner();
        let cursor = Cursor::new(buffer);

        let file_info = parse_caf_file(cursor)?;
        assert_eq!(file_info.endianness, Endianness::BigEndian);
        assert!(file_info.audio_format.is_some());

        Ok(())
    }

    #[test]
    fn test_endianness_detection_little_endian() -> io::Result<()> {
        let buffer = Vec::new();
        let cursor = Cursor::new(buffer);
        let mut writer = CAFWriter::new(cursor);

        // Configure for little-endian (like wrapped PCM)
        writer.set_audio_format_with_options(
            48000.0,
            2,
            24,
            PCMDataType::SignedInteger,
            Endianness::LittleEndian,
        )?;
        writer.write_header()?;
        writer.finish()?;

        // Get the buffer back and parse it
        let cursor = writer.into_inner()?;
        let buffer = cursor.into_inner();
        let cursor = Cursor::new(buffer);

        let file_info = parse_caf_file(cursor)?;
        assert_eq!(file_info.endianness, Endianness::LittleEndian);
        assert!(file_info.audio_format.is_some());

        Ok(())
    }

    #[test]
    fn test_caf_writer_from_existing_file() -> io::Result<()> {
        // First, create a CAF file with little-endian format
        let buffer = Vec::new();
        let cursor = Cursor::new(buffer);
        let mut writer = CAFWriter::new(cursor);

        writer.set_audio_format_with_options(
            48000.0,
            2,
            24,
            PCMDataType::SignedInteger,
            Endianness::LittleEndian,
        )?;
        writer.write_header()?;

        // Write some initial data
        let initial_samples = vec![0x123456i32, 0x789ABCi32];
        writer.write_pcm_24bit_as_packed(&initial_samples)?;
        writer.finish()?;

        // Get the buffer
        let cursor = writer.into_inner()?;
        let buffer = cursor.into_inner();

        // Now create a new writer from the existing file
        let cursor = Cursor::new(buffer);
        let mut resumed_writer = CAFWriter::from_existing_file(cursor)?;

        // Verify it detected the correct endianness
        assert_eq!(resumed_writer.endianness, Endianness::LittleEndian);

        // Write additional data
        let additional_samples = vec![0xABCDEFi32, 0x111222i32];
        resumed_writer.write_pcm_24bit_as_packed(&additional_samples)?;
        resumed_writer.finish()?;

        // Get the final buffer and verify the data size is correct
        let cursor = resumed_writer.into_inner()?;
        let final_buffer = cursor.into_inner();
        let cursor = Cursor::new(final_buffer);

        let file_info = parse_caf_file(cursor)?;
        assert_eq!(file_info.endianness, Endianness::LittleEndian);

        Ok(())
    }

    #[test]
    fn test_pcm_endianness_conversion() -> io::Result<()> {
        // Test big-endian sample conversion
        let buffer = Vec::new();
        let cursor = Cursor::new(buffer);
        let mut be_writer = CAFWriter::new(cursor);
        be_writer.set_audio_format_with_options(
            48000.0,
            1,
            24,
            PCMDataType::SignedInteger,
            Endianness::BigEndian,
        )?;
        be_writer.write_header()?;

        let sample = 0x123456i32;
        be_writer.write_pcm_24bit_as_packed(&[sample])?;
        be_writer.finish()?;

        let cursor = be_writer.into_inner()?;
        let be_buffer = cursor.into_inner();

        // Test little-endian sample conversion
        let buffer = Vec::new();
        let cursor = Cursor::new(buffer);
        let mut le_writer = CAFWriter::new(cursor);
        le_writer.set_audio_format_with_options(
            48000.0,
            1,
            24,
            PCMDataType::SignedInteger,
            Endianness::LittleEndian,
        )?;
        le_writer.write_header()?;

        le_writer.write_pcm_24bit_as_packed(&[sample])?;
        le_writer.finish()?;

        let cursor = le_writer.into_inner()?;
        let le_buffer = cursor.into_inner();

        // The PCM data should be different due to endianness
        assert_ne!(be_buffer, le_buffer);

        // Parse both and verify endianness
        let be_info = parse_caf_file(Cursor::new(&be_buffer))?;
        let le_info = parse_caf_file(Cursor::new(&le_buffer))?;

        assert_eq!(be_info.endianness, Endianness::BigEndian);
        assert_eq!(le_info.endianness, Endianness::LittleEndian);

        Ok(())
    }

    #[test]
    fn test_caf_parsing_positions() -> io::Result<()> {
        let buffer = Vec::new();
        let cursor = Cursor::new(buffer);
        let mut writer = CAFWriter::new(cursor);

        writer.configure_audio_format(48000, 2, 24, None, RearPairNames::Wav)?;
        writer.write_header()?;

        // Write some data
        let samples = vec![0x123456i32; 100]; // 100 samples
        writer.write_pcm_24bit_as_packed(&samples)?;
        writer.finish()?;

        // Parse the file and verify positions
        let cursor = writer.into_inner()?;
        let buffer = cursor.into_inner();
        let cursor = Cursor::new(buffer.clone());

        let file_info = parse_caf_file(cursor)?;

        // Verify that positions are reasonable
        assert!(file_info.data_size_position > 8); // After CAF header
        assert!(file_info.data_chunk_start > file_info.data_size_position + 8); // After data chunk header

        // Verify that the calculated data size matches what we wrote
        let expected_data_size = 100 * 3; // 100 samples × 3 bytes each
        let file_size = buffer.len() as u64;
        let actual_data_size = file_size - file_info.data_chunk_start;
        assert_eq!(actual_data_size, expected_data_size as u64);

        Ok(())
    }

    /// The `chan` chunk is a layout tag, a bitmap, a description count and then that
    /// many descriptions. Written without the count, the chunk is malformed and a
    /// reader reports no channel layout at all rather than the one we meant.
    #[test]
    fn chan_chunk_carries_its_description_count() {
        let tagged = ChannelLayout::with_tag(ChannelLayoutTag::Stereo);
        let bytes = tagged.chunk_data();

        assert_eq!(bytes.len(), 12, "tag + bitmap + count");
        assert_eq!(
            &bytes[0..4],
            &(ChannelLayoutTag::Stereo as u32).to_be_bytes()
        );
        assert_eq!(&bytes[4..8], &0u32.to_be_bytes(), "no stray bitmap bit");
        assert_eq!(&bytes[8..12], &0u32.to_be_bytes(), "no descriptions");

        let described =
            ChannelLayout::with_descriptions(&[ChannelLabel::Left, ChannelLabel::Right]);
        let bytes = described.chunk_data();

        assert_eq!(
            &bytes[0..4],
            &(ChannelLayoutTag::UseChannelDescriptions as u32).to_be_bytes()
        );
        assert_eq!(&bytes[8..12], &2u32.to_be_bytes());
        // Each description is a label, its flags and three coordinates.
        assert_eq!(bytes.len(), 12 + 2 * (4 + 4 + 12));
    }

    /// A tag names an order, not just a channel count. Eight channels decoded as
    /// `L R C LFE Ls Rs Rls Rrs` are `MPEG_7_1_C`; `MPEG_7_1_A` ends in a front centre
    /// pair, which puts the rear surrounds in front of the listener.
    #[test]
    fn channel_count_layouts_name_the_order_they_assume() {
        let layout_for = |channels: u32| {
            let mut writer = CAFWriter::new(Cursor::new(Vec::new()));
            writer.set_basic_channel_layout(channels).unwrap();
            writer.channel_layout.as_ref().map(|l| l.channel_layout_tag)
        };

        assert_eq!(layout_for(8), Some(ChannelLayoutTag::MPEG_7_1_C));
        assert_eq!(layout_for(6), Some(ChannelLayoutTag::MPEG_5_1_A));
        assert_eq!(layout_for(2), Some(ChannelLayoutTag::Stereo));
        assert_eq!(layout_for(7), None, "no standard layout for seven channels");
    }

    /// Samples are never reordered to fit a tag, so an order no tag names is spelled
    /// out channel by channel instead of being given the tag that merely has the right
    /// channel count.
    #[test]
    fn an_order_no_tag_names_is_described_rather_than_relabelled() {
        use ChannelLabel::*;

        let named = ChannelLayout::for_channel_labels(&[
            Left,
            Right,
            LeftSurround,
            RightSurround,
            Center,
            LFEScreen,
        ]);
        assert_eq!(named.channel_layout_tag, ChannelLayoutTag::MPEG_5_1_B);
        assert_eq!(named.number_channel_descriptions, 0);

        let unnamed = ChannelLayout::for_channel_labels(&[Left, Right, LFEScreen]);
        assert_eq!(
            unnamed.channel_layout_tag,
            ChannelLayoutTag::UseChannelDescriptions
        );
        assert_eq!(unnamed.number_channel_descriptions, 3);
        assert_eq!(
            unnamed.channel_descriptions.len(),
            unnamed.number_channel_descriptions as usize
        );
    }

    /// The orders this decoder actually reports, measured on real streams: presentation
    /// 0 is `L R`, 1 is `L R C LFE Ls Rs`, 2 is `L R C LFE Ls Rs Lb Rb`. The last is the
    /// one a channel count gets wrong — its back pair is a *rear* pair, not the front
    /// centre pair `MPEG_7_1_A` names.
    #[test]
    fn decoded_labels_name_the_layout_the_decoder_reports() {
        use DecodedChannelLabel as D;

        let tag_for = |labels: &[D], channels: usize| {
            ChannelLayout::for_decoded_channels(labels, channels, RearPairNames::Wav)
                .map(|l| l.channel_layout_tag)
        };

        assert_eq!(tag_for(&[D::L, D::R], 2), Some(ChannelLayoutTag::Stereo));
        assert_eq!(
            tag_for(&[D::L, D::R, D::C, D::LFE, D::Ls, D::Rs], 6),
            Some(ChannelLayoutTag::MPEG_5_1_A)
        );
        assert_eq!(
            tag_for(&[D::L, D::R, D::C, D::LFE, D::Ls, D::Rs, D::Lb, D::Rb], 8),
            Some(ChannelLayoutTag::MPEG_7_1_C)
        );

        // Where the labels earn their keep: six channels whose surround pair is a
        // height pair are not the 5.1 that a channel count would call them. No tag
        // names that order, so it is spelled out instead.
        let heights = ChannelLayout::for_decoded_channels(
            &[D::L, D::R, D::C, D::LFE, D::Tfl, D::Tfr],
            6,
            RearPairNames::Wav,
        )
        .unwrap();
        assert_eq!(
            heights.channel_layout_tag,
            ChannelLayoutTag::UseChannelDescriptions
        );
        assert_eq!(heights.number_channel_descriptions, 6);
        assert_eq!(
            heights.channel_descriptions[4].channel_label,
            ChannelLabel::VerticalHeightLeft
        );
    }

    /// A spatial presentation reports its bed's labels alone. Measured on real streams:
    /// an LFE-only bed is one label for twelve channels, the other eleven being objects.
    /// Naming a layout from that would describe eleven objects as speakers.
    #[test]
    fn a_layout_is_not_named_from_labels_that_describe_part_of_the_file() {
        use DecodedChannelLabel as D;

        assert!(
            ChannelLayout::for_decoded_channels(&[D::LFE], 12, RearPairNames::Wav).is_none(),
            "an LFE-only bed with eleven objects states no layout"
        );
        assert!(ChannelLayout::for_decoded_channels(&[], 6, RearPairNames::Wav).is_none());
        assert!(
            ChannelLayout::for_decoded_channels(&[D::L, D::R], 6, RearPairNames::Wav).is_none(),
            "fewer labels than channels states no layout"
        );
        assert!(
            ChannelLayout::for_decoded_channels(
                &[D::L, D::R, D::Tsl, D::Tsr],
                4,
                RearPairNames::Wav
            )
            .is_none(),
            "a label CoreAudio cannot name leaves the whole layout unstated"
        );
        assert!(
            ChannelLayout::for_decoded_channels(&[D::C, D::C], 2, RearPairNames::Wav).is_none(),
            "one speaker for two channels names neither"
        );
    }

    /// A rear pair in an order no tag names has the labels a WAV file's would have,
    /// which ffmpeg reads too.
    #[test]
    fn a_described_rear_pair_is_named_as_in_a_wav_file() {
        use DecodedChannelLabel as D;

        let layout_of = |labels: &[D]| {
            let layout =
                ChannelLayout::for_decoded_channels(labels, labels.len(), RearPairNames::Wav)
                    .unwrap();
            let described = layout.channel_descriptions.iter();
            let labels: Vec<u32> = described.map(|d| d.channel_label as u32).collect();
            (layout.channel_layout_tag, labels)
        };
        const DESCRIBED: ChannelLayoutTag = ChannelLayoutTag::UseChannelDescriptions;

        assert_eq!(
            layout_of(&[D::L, D::C, D::R, D::Ls, D::Rs, D::Lb, D::Rb, D::LFE]),
            (DESCRIBED, vec![1, 3, 2, 10, 11, 5, 6, 4])
        );
        assert_eq!(
            layout_of(&[D::L, D::R, D::C, D::LFE, D::Lb, D::Rb]),
            (ChannelLayoutTag::MPEG_5_1_A, vec![]),
            "the only surround pair"
        );
        assert_eq!(
            layout_of(&[D::L, D::R, D::C, D::LFE, D::Lsd, D::Rsd, D::Lb, D::Rb]),
            (DESCRIBED, vec![1, 2, 3, 4, 10, 11, 5, 6]),
            "behind a pair that has the WAV names of the sides already"
        );
        assert_eq!(
            layout_of(&[D::L, D::R, D::Lsd, D::Rsd, D::Ls, D::Rs, D::Lb, D::Rb]),
            (DESCRIBED, vec![1, 2, 10, 11, 5, 6, 33, 34]),
            "three pairs, and WAV names for two"
        );

        // The names kept for TrueHD files.
        let labels = [D::L, D::C, D::R, D::Ls, D::Rs, D::Lb, D::Rb, D::LFE];
        let kept = ChannelLayout::for_decoded_channels(&labels, 8, RearPairNames::RearSurround);
        let kept: Vec<u32> = kept
            .unwrap()
            .channel_descriptions
            .iter()
            .map(|d| d.channel_label as u32)
            .collect();
        assert_eq!(kept, [1, 3, 2, 5, 6, 33, 34, 4]);
    }

    /// A guess is taken back in place: the chunk no longer states a layout, and
    /// everything after it is where it was.
    #[test]
    fn a_guessed_layout_can_be_withdrawn() {
        use DecodedChannelLabel as D;

        let file = |labels: Option<&[D]>, withdraw: bool| {
            let mut writer = CAFWriter::new(Cursor::new(Vec::new()));
            writer
                .configure_audio_format(48_000, 2, 24, labels, RearPairNames::Wav)
                .unwrap();
            writer.write_header().unwrap();
            writer.write_data(&[1, 2, 3, 4, 5, 6]).unwrap();
            if withdraw {
                writer.withdraw_guessed_layout().unwrap();
            }
            writer.write_data(&[7, 8, 9, 10, 11, 12]).unwrap();
            writer.into_inner().unwrap().into_inner()
        };
        let guessed = file(None, false);
        let withdrawn = file(None, true);
        let at = guessed.windows(4).position(|w| w == b"chan").unwrap();
        assert_eq!(withdrawn[at..at + 4], *b"free");
        assert_eq!(withdrawn[..at], guessed[..at]);
        assert_eq!(withdrawn[at + 4..], guessed[at + 4..]);
        let info = parse_caf_file(Cursor::new(&withdrawn)).unwrap();
        assert_eq!(withdrawn.len() as u64 - info.data_chunk_start, 12);

        let named = Some(&[D::L, D::R][..]);
        assert_eq!(file(named, true), file(named, false), "no guess");
    }

    /// The count only decides where nothing is known. Labels that do not name every
    /// channel still say that the guess would be wrong: eight channels of which one is a
    /// bed LFE and seven are objects are not a 7.1.
    #[test]
    fn the_channel_count_is_not_asked_when_labels_are_given() {
        use DecodedChannelLabel as D;

        let layout_for = |channels: u32, labels: Option<&[D]>| {
            let mut writer = CAFWriter::new(Cursor::new(Vec::new()));
            writer
                .configure_audio_format(48_000, channels, 24, labels, RearPairNames::Wav)
                .unwrap();
            writer.channel_layout.as_ref().map(|l| l.channel_layout_tag)
        };

        use ChannelLayoutTag as Tag;
        assert_eq!(layout_for(8, None), Some(Tag::MPEG_7_1_C));
        assert_eq!(layout_for(8, Some(&[D::LFE])), None);
        assert_eq!(layout_for(6, Some(&[])), None, "six objects");
        assert_eq!(
            layout_for(3, Some(&[D::L, D::R, D::LFE])),
            Some(Tag::UseChannelDescriptions)
        );
        assert_eq!(
            layout_for(6, Some(&[D::L, D::C, D::R, D::Ls, D::Rs, D::LFE])),
            Some(Tag::MPEG_5_1_C)
        );
    }
}
