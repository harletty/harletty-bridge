use crate::caf::Endianness;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use truehd::structs::channel::ChannelLabel;

// W64 GUIDs as defined in Sony Wave64 specification
pub const W64_RIFF_GUID: [u8; 16] = [
    0x72, 0x69, 0x66, 0x66, 0x2E, 0x91, 0xCF, 0x11, 0xA5, 0xD6, 0x28, 0xDB, 0x04, 0xC1, 0x00, 0x00,
];
pub const W64_WAVE_GUID: [u8; 16] = [
    0x77, 0x61, 0x76, 0x65, 0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A,
];
pub const W64_FMT_GUID: [u8; 16] = [
    0x66, 0x6D, 0x74, 0x20, 0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A,
];
pub const W64_DATA_GUID: [u8; 16] = [
    0x64, 0x61, 0x74, 0x61, 0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A,
];

/// `KSDATAFORMAT_SUBTYPE_PCM`: what the samples of an extensible `fmt ` chunk are.
const PCM_SUBTYPE_GUID: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// The bit of a speaker in the channel mask of an extensible `fmt ` chunk, `None` for
/// one the mask cannot name.
pub fn channel_mask_bit(label: ChannelLabel) -> Option<u32> {
    use ChannelLabel::*;

    Some(match label {
        L => 0x1,
        R => 0x2,
        C => 0x4,
        LFE => 0x8,
        Lb => 0x10,
        Rb => 0x20,
        Lsc => 0x40,
        Rsc => 0x80,
        Cb => 0x100,
        Ls => 0x200,
        Rs => 0x400,
        Tc => 0x800,
        Tfl => 0x1000,
        Tfc => 0x2000,
        Tfr => 0x4000,
        Tbl => 0x8000,
        Tbr => 0x20000,
        Tsl | Tsr | Lsd | Rsd | Lw | Rw | LFE2 => return None,
    })
}

/// The channel mask of a file whose channels are `labels`, in this order.
///
/// A mask says which speakers there are, not their order: the channels must be in the
/// order of its bits. `None` where they are not, or where it cannot name one of them.
pub fn channel_mask(labels: &[ChannelLabel]) -> Option<u32> {
    labels.iter().try_fold(0, |mask, &label| {
        let bit = channel_mask_bit(label)?;
        (bit > mask).then_some(mask | bit)
    })
}

/// Sony Wave64 file writer for 24-bit PCM audio (.wav extension)
pub struct WAVWriter<W: Write + Seek> {
    writer: BufWriter<W>,
    data_size_position: u64,
    data_written: u64,
    sample_rate: u32,
    channels: u32,
    bits_per_sample: u32,
    channel_mask: Option<u32>,
    file_size_position: u64,
    /// Scratch, reused across calls.
    packed: Vec<u8>,
}

impl<W: Write + Seek> WAVWriter<W> {
    /// Create a new W64 writer
    pub fn new(writer: W) -> Self {
        Self {
            writer: BufWriter::with_capacity(crate::FILE_BUFFER, writer),
            data_size_position: 0,
            data_written: 0,
            sample_rate: 48000,
            channels: 2,
            bits_per_sample: 24,
            channel_mask: None,
            file_size_position: 0,
            packed: Vec::new(),
        }
    }

    /// Configure audio format parameters
    pub fn configure_audio_format(
        &mut self,
        sample_rate: u32,
        channels: u32,
        bits_per_sample: u32,
    ) -> io::Result<()> {
        if self.data_written > 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot change format after writing data",
            ));
        }

        self.sample_rate = sample_rate;
        self.channels = channels;
        self.bits_per_sample = bits_per_sample;
        Ok(())
    }

    /// State which speakers the channels are for, in an extensible `fmt ` chunk. Without
    /// a mask the chunk is the plain PCM one, which leaves the layout to the reader's
    /// guess. Must be called before [`Self::write_header`].
    pub fn set_channel_mask(&mut self, mask: Option<u32>) {
        self.channel_mask = mask;
    }

    /// Write W64 file header
    pub fn write_header(&mut self) -> io::Result<()> {
        // W64 RIFF chunk
        self.writer.write_all(&W64_RIFF_GUID)?;
        self.file_size_position = self.writer.stream_position()?;
        self.writer.write_all(&0u64.to_le_bytes())?; // File size (to be updated later)
        self.writer.write_all(&W64_WAVE_GUID)?;

        // W64 fmt chunk
        self.writer.write_all(&W64_FMT_GUID)?;
        // 24 bytes for GUID + size, then the fmt data: 16 bytes, 40 when extensible.
        let (format_tag, fmt_data_size) = match self.channel_mask {
            None => (1u16, 16u64),      // PCM
            Some(_) => (0xFFFE, 40u64), // extensible
        };
        let fmt_chunk_size = 24 + fmt_data_size;
        self.writer.write_all(&fmt_chunk_size.to_le_bytes())?;

        // fmt data (same as WAV)
        self.writer.write_all(&format_tag.to_le_bytes())?;
        self.writer
            .write_all(&(self.channels as u16).to_le_bytes())?;
        self.writer.write_all(&self.sample_rate.to_le_bytes())?;

        let byte_rate = self.sample_rate * self.channels * (self.bits_per_sample / 8);
        self.writer.write_all(&byte_rate.to_le_bytes())?;

        let block_align = self.channels * (self.bits_per_sample / 8);
        self.writer.write_all(&(block_align as u16).to_le_bytes())?;
        self.writer
            .write_all(&(self.bits_per_sample as u16).to_le_bytes())?;
        if let Some(mask) = self.channel_mask {
            self.writer.write_all(&22u16.to_le_bytes())?; // bytes that follow
            self.writer
                .write_all(&(self.bits_per_sample as u16).to_le_bytes())?; // valid bits
            self.writer.write_all(&mask.to_le_bytes())?;
            self.writer.write_all(&PCM_SUBTYPE_GUID)?;
        }

        // W64 data chunk
        self.writer.write_all(&W64_DATA_GUID)?;
        self.data_size_position = self.writer.stream_position()?;
        self.writer.write_all(&0u64.to_le_bytes())?; // Data size (to be updated later)

        Ok(())
    }

    /// Write 24-bit PCM samples (input as i32, written as 24-bit little-endian)
    pub fn write_pcm_24bit_as_packed(&mut self, samples: &[i32]) -> io::Result<()> {
        crate::pack_24bit(samples, Endianness::LittleEndian, &mut self.packed);
        self.writer.write_all(&self.packed)?;
        self.data_written += self.packed.len() as u64;
        Ok(())
    }

    /// Finish writing and update file size headers
    pub fn finish(&mut self) -> io::Result<()> {
        // Flush any remaining data
        self.writer.flush()?;

        let current_pos = self.writer.stream_position()?;

        // Update data chunk size (includes GUID + size = 24 bytes)
        self.writer.seek(SeekFrom::Start(self.data_size_position))?;
        let data_chunk_size = self.data_written + 24;
        self.writer.write_all(&data_chunk_size.to_le_bytes())?;

        // Update W64 file size
        self.writer.seek(SeekFrom::Start(self.file_size_position))?;
        self.writer.write_all(&current_pos.to_le_bytes())?;

        // Return to end of file
        self.writer.seek(SeekFrom::Start(current_pos))?;
        self.writer.flush()?;

        Ok(())
    }

    /// Get the underlying writer
    pub fn into_inner(self) -> io::Result<W> {
        self.writer.into_inner().map_err(|e| e.into_error())
    }

    /// Get statistics about written data
    pub fn stats(&self) -> WAVStats {
        WAVStats {
            data_written: self.data_written,
            sample_rate: self.sample_rate,
            channels: self.channels,
            bits_per_sample: self.bits_per_sample,
        }
    }
}

/// Statistics about W64 file writing
#[derive(Debug, Clone)]
pub struct WAVStats {
    pub data_written: u64,
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_w64_header_write() -> io::Result<()> {
        let buffer = Vec::new();
        let cursor = Cursor::new(buffer);
        let mut writer = WAVWriter::new(cursor);

        writer.configure_audio_format(48000, 2, 24)?;
        writer.write_header()?;

        let cursor = writer.into_inner()?;
        let buffer = cursor.into_inner();

        // Check W64 RIFF GUID
        assert_eq!(&buffer[0..16], &W64_RIFF_GUID);
        // Check W64 WAVE GUID (starts at offset 24)
        assert_eq!(&buffer[24..40], &W64_WAVE_GUID);
        // Check W64 FMT GUID (starts at offset 40)
        assert_eq!(&buffer[40..56], &W64_FMT_GUID);

        Ok(())
    }

    /// A mask turns the `fmt ` chunk into the extensible one and moves the data by the 24
    /// bytes it adds; without one the header is the plain PCM one it always was.
    #[test]
    fn a_channel_mask_is_written_in_an_extensible_fmt_chunk() -> io::Result<()> {
        let header = |mask| -> io::Result<Vec<u8>> {
            let mut writer = WAVWriter::new(Cursor::new(Vec::new()));
            writer.configure_audio_format(48000, 4, 24)?;
            writer.set_channel_mask(mask);
            writer.write_header()?;
            Ok(writer.into_inner()?.into_inner())
        };
        let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);

        let plain = header(None)?;
        assert_eq!(plain.len(), 104);
        assert_eq!(plain[56..64], 40u64.to_le_bytes());
        assert_eq!(u16_at(&plain, 64), 1);

        let masked = header(Some(0x107))?;
        assert_eq!(masked.len(), 128);
        assert_eq!(masked[56..64], 64u64.to_le_bytes());
        assert_eq!(u16_at(&masked, 64), 0xFFFE);
        assert_eq!(masked[66..80], plain[66..80], "the fields both chunks have");
        assert_eq!(u16_at(&masked, 80), 22);
        assert_eq!(u16_at(&masked, 82), 24);
        assert_eq!(masked[84..88], 0x107u32.to_le_bytes());
        assert_eq!(masked[88..104], PCM_SUBTYPE_GUID);
        assert_eq!(masked[104..120], W64_DATA_GUID);
        Ok(())
    }

    /// A mask is only for channels in the order of its bits, each named by one of them.
    #[test]
    fn a_channel_mask_needs_the_order_of_its_bits() {
        use ChannelLabel::*;
        assert_eq!(channel_mask(&[L, R, C, Cb]), Some(0x107));
        assert_eq!(channel_mask(&[L, R, C, LFE, Cb, Ls, Rs]), Some(0x70F));
        assert_eq!(
            channel_mask(&[L, R, C, LFE, Lb, Rb, Cb, Ls, Rs]),
            Some(0x73F)
        );
        assert_eq!(channel_mask(&[L, R, C, LFE, Ls, Rs, Cb]), None, "order");
        assert_eq!(channel_mask(&[L, L]), None, "twice the same");
        assert_eq!(channel_mask(&[L, R, Lw, Rw]), None, "no bit for a wide");
    }

    #[test]
    fn test_w64_sample_write() -> io::Result<()> {
        let buffer = Vec::new();
        let cursor = Cursor::new(buffer);
        let mut writer = WAVWriter::new(cursor);

        writer.configure_audio_format(48000, 2, 24)?;
        writer.write_header()?;

        // Write some test samples
        let samples = vec![0x123456i32, 0x789ABCi32];
        writer.write_pcm_24bit_as_packed(&samples)?;

        let stats = writer.stats();
        assert_eq!(stats.data_written, 6); // 2 samples × 3 bytes each

        writer.finish()?;

        Ok(())
    }
}
