// SPDX-License-Identifier: GPL-3.0-or-later
//
// E-AC-3 IEC 61937 payload parser.
//
// E-AC-3 over S/PDIF uses data type 0x15 (IEC 61937-3).
// Unlike TrueHD (0x16), there is no MAT encapsulation.
// The burst payload contains one or more E-AC-3 syncframes, each
// prefixed by a 16-bit length code (in bits).  Padding bytes may
// fill the remainder of the burst.
//
// Reference: ffmpeg libavformat/spdifenc.c

use crate::eac3_pipeline::frame_bsid;
use crate::logging::{HexBytes, RepeatCounter, bridge_log};

/// IEC 61937 data type for E-AC-3.
const IEC61937_EAC3_DATA_TYPE: u8 = 0x15;

/// IEC 61937 data type for AC-3 (IEC 61937-3).
///
/// Legacy AC-3 rides its own burst type and its own 48 kHz carrier, but the
/// bitstream inside shares the 0x0B77 syncword with E-AC-3 and is already
/// handled here: `syncframe_size_from_header` sizes a frame with the AC-3
/// table when its `bsid` is up to 10, as the decoder takes it.
const IEC61937_AC3_DATA_TYPE: u8 = 0x01;

/// E-AC-3 syncword (16-bit big-endian: 0x0B77).
const EAC3_SYNCWORD: u16 = 0x0B77;

/// Minimum payload size: at least 2 bytes for the length code plus
/// enough for a syncword and basic header.
const _MIN_PAYLOAD_SIZE: usize = 8;

/// Bytes of a raw syncframe needed to size it: `bsid`, which says whether it
/// is AC-3 or E-AC-3, is in the sixth byte (the fifth in a word-swapped
/// stream), after every field that gives the size.
const SIZING_HEADER_BYTES: usize = 6;

/// Bytes of the length code in front of each frame of a length-prefixed
/// payload.
const LENGTH_CODE_BYTES: usize = 2;

/// Most bytes held back from the end of a payload: a length code and the
/// head of its frame, one byte short of the header that sizes it.
const HEADER_FRAGMENT_BYTES: usize = LENGTH_CODE_BYTES + SIZING_HEADER_BYTES - 1;

/// Largest syncframe a header can size: an E-AC-3 `frmsiz` of 2047 (AC-3
/// stops at 3840 bytes).
const MAX_SYNCFRAME_BYTES: usize = 4096;

/// Whether `rest`, at a frame boundary, may start a raw syncframe: it starts
/// with the syncword in either byte order, or is one byte of it, alone at the
/// end of a payload.
///
/// A length code never does. It is read little-endian, so the syncword in
/// either order would read as 0x770B or 0x0B77: both odd, while a length in
/// bits is a multiple of 8 and a length in bytes is a frame's, an even
/// number of bytes. For the same reason a length code's first byte is even
/// and never completes a lone 0x0B or 0x77 into a syncword.
///
/// A lone byte is the one case that cannot always be told apart: it may be
/// junk, or the high byte of a length code cut in two. So it is kept only
/// when the next payload completes the syncword with it and does not itself
/// start with one. That last test drops a real frame cut one byte in whose
/// third byte (a swapped frame's fourth) makes a syncword with the second,
/// as such a cut always lost it before; but a payload is made of 16-bit
/// words, so a well-formed stream is never cut at an odd byte.
fn may_start_syncframe(rest: &[u8]) -> bool {
    matches!(rest, [0x0B, 0x77, ..] | [0x77, 0x0B, ..] | [0x0B] | [0x77])
}

/// Swap adjacent bytes (16-bit word endianness swap), like the MAT
/// parser's `copy_swapped_words` but in-place.
fn unswap_words(data: &mut [u8]) {
    let even_len = data.len() & !1;
    for i in (0..even_len).step_by(2) {
        data.swap(i, i + 1);
    }
}

fn needs_unswap(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] == 0x77 && data[1] == 0x0B
}

/// The first [`SIZING_HEADER_BYTES`] of the raw syncframe at the head of
/// `data`, in bitstream order whichever order its 16-bit words arrived in;
/// `None` without a syncword or with fewer bytes.
fn sizing_header(data: &[u8]) -> Option<[u8; SIZING_HEADER_BYTES]> {
    let mut head: [u8; SIZING_HEADER_BYTES] = data.get(..SIZING_HEADER_BYTES)?.try_into().ok()?;
    match head {
        [0x0B, 0x77, ..] => Some(head),
        [0x77, 0x0B, ..] => {
            unswap_words(&mut head);
            Some(head)
        }
        _ => None,
    }
}

/// Size of the raw syncframe at the head of `data`, in either byte order.
///
/// AC-3 and E-AC-3 share the syncword and `bsid`'s place, and nothing else
/// before it: AC-3 carries `crc1`, `fscod` and `frmsizecod` where E-AC-3
/// carries `strmtyp`, `substreamid`, `frmsiz`, `fscod` and `numblkscod`. So
/// `bsid` picks the table first, with the decoders' split (legacy AC-3 up to
/// 10, E-AC-3 11 to 16): an E-AC-3 frame of 1 to 3 blocks read with the AC-3
/// table took a size that swallowed the frames after it. `None` for a header
/// that sizes nothing: another `bsid`, or a reserved sample-rate code or
/// frame size code.
fn syncframe_size_from_header(data: &[u8]) -> Option<usize> {
    let head = sizing_header(data)?;
    match frame_bsid(&head)? {
        // One sizing function for every legacy AC-3 framing site: it carries
        // the 44.1 kHz odd-`frmsizecod` padding word.
        0..=10 => eac3::legacy_ac3_frame_size(head[4] >> 6, head[4] & 0x3F),
        11..=16 => {
            // `fscod` 3 names a half rate in `fscod2`, of which 3 is reserved
            // (as `eac3::parse_header` rejects it).
            if head[4] >> 4 == 0x0F {
                return None;
            }
            let frmsiz = (usize::from(head[2] & 0x07) << 8) | usize::from(head[3]);
            Some((frmsiz + 1) * 2)
        }
        _ => None,
    }
}

#[derive(Debug)]
enum ParserState {
    WaitingForPayload,
    ReadingPayload {
        /// Remaining unprocessed bytes in the current payload.
        bytes_remaining: usize,
    },
}

/// Parses IEC 61937 payloads for E-AC-3 data type 0x15.
///
/// Each call to [`push_payload`] replaces the current payload.
/// [`next_frame`] extracts complete E-AC-3 access units one at a time.
///
/// A frame that straddles payloads is held in `pending_frame` with the size
/// its length code or header gave. While one is held,
/// `pending_frame_consumed < pending_frame_target` and `pending_frame` holds
/// exactly `pending_frame_consumed` bytes (none yet when the payload ended
/// on its length code); with none, both counts are 0 and `pending_frame` is
/// `None`. A raw syncframe whose head is too short to give its size, down to
/// one byte of its syncword, is not a pending frame: it is held in
/// `header_fragment` and read again, sized, at the start of the next payload.
/// If that payload does not complete the syncword, or the header it then
/// makes sizes nothing, the held bytes were not the head of a frame (a
/// padding tail, say): they are skipped and the payload is read on its own.
/// A length code whose frame's header is cut the same way is held with it,
/// so that the header can still override a length given in bytes.
pub struct Eac3SpdifStream {
    buffer: Vec<u8>,
    cursor: usize,
    state: ParserState,
    /// When a frame straddles the end of the current buffer, we save
    /// the incomplete portion here and resume when more data arrives.
    pending_frame: Option<Vec<u8>>,
    /// Expected total frame size from the pending_frame's length code.
    pending_frame_target: usize,
    /// Bytes already collected for the pending frame.
    pending_frame_consumed: usize,
    /// Whether the pending frame was captured in 16-bit word-swapped order.
    pending_frame_needs_unswap: bool,
    /// The head of a syncframe, raw or behind its length code, that ended
    /// its payload before the bytes that size it, put back in front of the
    /// next payload.
    header_fragment: [u8; HEADER_FRAGMENT_BYTES],
    /// Bytes of `header_fragment` in use: at most
    /// [`HEADER_FRAGMENT_BYTES`]; a raw head holds fewer than
    /// [`SIZING_HEADER_BYTES`].
    header_fragment_len: usize,
    /// Bytes at the front of `buffer` put back from `header_fragment` by
    /// the last [`push_payload`](Self::push_payload).
    /// At most [`HEADER_FRAGMENT_BYTES`], so a byte holds it.
    fragment_in_buffer: u8,
    /// Bytes still to come of the span the last length code covers, past
    /// the frames read from it: a length code may cover several syncframes,
    /// read one by one, and padding after them, which is skipped. A
    /// length code counts at most 8191 bytes, so 16 bits hold it, and keep
    /// the bridge within its stack budget.
    span_left: u16,
    /// Frames that did not start with the syncword, since the last reset.
    bad_syncwords: RepeatCounter,
    /// Frames whose length code is smaller than their header's frame size,
    /// since the last reset. Some senders state the length in bytes rather
    /// than bits, on every frame.
    length_code_mismatches: RepeatCounter,
}

impl Default for Eac3SpdifStream {
    fn default() -> Self {
        Self {
            buffer: Vec::with_capacity(64 * 1024),
            cursor: 0,
            state: ParserState::WaitingForPayload,
            pending_frame: None,
            pending_frame_target: 0,
            pending_frame_consumed: 0,
            pending_frame_needs_unswap: false,
            header_fragment: [0; HEADER_FRAGMENT_BYTES],
            header_fragment_len: 0,
            fragment_in_buffer: 0,
            span_left: 0,
            bad_syncwords: RepeatCounter::default(),
            length_code_mismatches: RepeatCounter::default(),
        }
    }
}

impl Eac3SpdifStream {
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.cursor = 0;
        self.state = ParserState::WaitingForPayload;
        self.drop_pending_frame();
        self.header_fragment_len = 0;
        self.fragment_in_buffer = 0;
        self.span_left = 0;
        self.bad_syncwords = RepeatCounter::default();
        self.length_code_mismatches = RepeatCounter::default();
    }

    /// Bytes still to come of the last length code's span.
    fn span_left(&self) -> usize {
        usize::from(self.span_left)
    }

    /// A span is never longer than a length code counts (8191 bytes).
    fn set_span_left(&mut self, bytes: usize) {
        self.span_left = u16::try_from(bytes).unwrap_or(u16::MAX);
    }

    /// Forget the frame held across payloads, if any.
    fn drop_pending_frame(&mut self) {
        self.pending_frame = None;
        self.pending_frame_target = 0;
        self.pending_frame_consumed = 0;
        self.pending_frame_needs_unswap = false;
    }

    /// Report a frame that does not start with the syncword: a misframed
    /// input does so on every burst, so only the 1st, 2nd, 4th... are logged.
    fn note_frame_syncword(&mut self, frame: &[u8]) {
        if frame.len() < 2 {
            return;
        }
        let sync = u16::from_be_bytes([frame[0], frame[1]]);
        if sync != EAC3_SYNCWORD
            && let Some(frames) = self.bad_syncwords.note()
        {
            bridge_log!(
                log::Level::Warn,
                "E-AC-3 SPDIF: bad syncword 0x{:04X} (expected 0x{:04X}) in {}B frame ({frames} frame(s) so far)",
                sync,
                EAC3_SYNCWORD,
                frame.len()
            );
        }
    }

    /// Returns `true` if this parser handles the given IEC 61937 data type.
    pub fn accepts_data_type(data_type: u8) -> bool {
        matches!(data_type, IEC61937_EAC3_DATA_TYPE | IEC61937_AC3_DATA_TYPE)
    }

    /// Replace the current payload with a new one.
    ///
    /// Any unprocessed data from the previous payload is discarded.
    /// If a frame was partially received, the pending data is preserved
    /// separately and the new payload provides the continuation bytes.
    /// A syncframe head too short to size (raw, or behind its length code),
    /// left by the previous payload, is put back in front of this one. An
    /// empty payload drops both.
    pub fn push_payload(&mut self, payload: &[u8]) {
        // Log the first bytes to diagnose endianness.
        bridge_log!(
            target: "harletty-bridge::eac3_spdif",
            log::Level::Debug,
            "Eac3SpdifStream push_payload: {} bytes, preview=[{}], pending_target={}, pending_consumed={}",
            payload.len(),
            HexBytes(&payload[..payload.len().min(16)]),
            self.pending_frame_target,
            self.pending_frame_consumed
        );
        self.buffer.clear();
        self.fragment_in_buffer = 0;
        if payload.is_empty() {
            self.span_left = 0;
        } else {
            self.buffer
                .extend_from_slice(&self.header_fragment[..self.header_fragment_len]);
            self.buffer.extend_from_slice(payload);
            // `header_fragment_len` is at most `HEADER_FRAGMENT_BYTES`.
            self.fragment_in_buffer = self.header_fragment_len as u8;
        }
        self.header_fragment_len = 0;
        self.cursor = 0;
        let total = self.buffer.len();
        self.state = ParserState::ReadingPayload {
            bytes_remaining: total,
        };
    }

    fn remaining_buffer_len(&self) -> usize {
        self.buffer.len().saturating_sub(self.cursor)
    }

    fn advance(&mut self, len: usize) {
        self.cursor = self.cursor.saturating_add(len);
    }

    /// Extract the next complete E-AC-3 access unit (syncframe).
    ///
    /// Returns `Ok(Some(frame))` when a complete frame is available.
    /// Returns `Ok(None)` when more data is needed.
    /// Returns `Err(...)` on a protocol error (triggers pipeline reset).
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, String> {
        loop {
            match self.state {
                ParserState::WaitingForPayload => return Ok(None),

                ParserState::ReadingPayload { bytes_remaining } => {
                    if bytes_remaining == 0 {
                        // Only an empty payload gets here with a frame
                        // pending: a break in the stream, which drops it.
                        self.buffer.clear();
                        self.cursor = 0;
                        self.state = ParserState::WaitingForPayload;
                        self.drop_pending_frame();
                        continue;
                    }

                    // ── Continuing a pending frame? ──────────────────
                    if self.pending_frame_target > 0 {
                        // The struct's invariant keeps this above 0. Were
                        // it broken, the held bytes are dropped and the
                        // payload is read afresh, as after a reset, rather
                        // than waiting for a wrapped count of bytes.
                        let Some(needed) = self
                            .pending_frame_target
                            .checked_sub(self.pending_frame_consumed)
                            .filter(|&needed| needed > 0)
                        else {
                            bridge_log!(
                                log::Level::Warn,
                                "E-AC-3 SPDIF: pending frame of {}B already holds {}B; dropped",
                                self.pending_frame_target,
                                self.pending_frame_consumed
                            );
                            self.drop_pending_frame();
                            continue;
                        };
                        let available = self.remaining_buffer_len().min(bytes_remaining);

                        if available < needed {
                            // Still not enough data.
                            let mut pending = self.pending_frame.take().unwrap_or_default();
                            pending.extend_from_slice(
                                &self.buffer[self.cursor..self.cursor + available],
                            );
                            if !self.pending_frame_needs_unswap {
                                self.pending_frame_needs_unswap = needs_unswap(&pending);
                            }
                            self.pending_frame = Some(pending);
                            self.pending_frame_consumed += available;
                            self.buffer.clear();
                            self.cursor = 0;
                            self.state = ParserState::WaitingForPayload;
                            return Ok(None);
                        }

                        // We have enough to complete the frame.
                        let mut frame = self.pending_frame.take().unwrap_or_default();
                        frame.extend_from_slice(&self.buffer[self.cursor..self.cursor + needed]);
                        self.advance(needed);

                        let pending_needs_unswap =
                            self.pending_frame_needs_unswap || needs_unswap(&frame);
                        if pending_needs_unswap {
                            unswap_words(&mut frame);
                        }
                        self.pending_frame_needs_unswap = false;

                        // Verify syncword on the full frame.
                        self.note_frame_syncword(&frame);

                        let new_remaining = bytes_remaining.saturating_sub(needed);
                        self.pending_frame_target = 0;
                        self.pending_frame_consumed = 0;
                        self.state = ParserState::ReadingPayload {
                            bytes_remaining: new_remaining,
                        };

                        return Ok(Some(frame));
                    }

                    // ── Auto-detect payload format ─────────────────────
                    // Some SPDIF senders prepend a 16-bit length code (in bits).
                    // Others send raw E-AC3 syncframes directly.
                    // The PipeWire IEC958 transport may byte-swap 16-bit words,
                    // so we check for the syncword in both orders. A length
                    // code never starts with it (see `may_start_syncframe`),
                    // so a syncword at a frame boundary starts a raw frame
                    // however few bytes of it this payload holds.
                    let rest = &self.buffer[self.cursor..];
                    let starts_with_sync = matches!(rest, [0x0B, 0x77, ..] | [0x77, 0x0B, ..]);
                    let raw = may_start_syncframe(rest);
                    let need_unswap = rest.starts_with(&[0x77, 0x0B]);

                    if self.cursor == 0
                        && self.fragment_in_buffer == 1
                        && (!starts_with_sync
                            || matches!(rest.get(1..), Some([0x0B, 0x77, ..] | [0x77, 0x0B, ..])))
                    {
                        // A lone 0x0B or 0x77 held from the last payload
                        // that this one does not complete into a syncword,
                        // or that starts with a syncword of its own (in
                        // either order): not the start of a frame. Skip it
                        // and read this payload on its own.
                        self.fragment_in_buffer = 0;
                        self.set_span_left(self.span_left().saturating_sub(1));
                        self.advance(1);
                        self.state = ParserState::ReadingPayload {
                            bytes_remaining: bytes_remaining.saturating_sub(1),
                        };
                        continue;
                    }

                    if self.span_left() > 0 && !raw {
                        // The rest of a length code's span, after its
                        // frames, is not a syncframe: padding. Skip it, up
                        // to the span's end, rather than read it as the
                        // next length code.
                        let skipped = self.span_left().min(self.remaining_buffer_len());
                        self.set_span_left(self.span_left() - skipped);
                        self.advance(skipped);
                        self.state = ParserState::ReadingPayload {
                            bytes_remaining: bytes_remaining.saturating_sub(skipped),
                        };
                        continue;
                    }

                    if raw {
                        // Raw syncframe mode.
                        // If the syncword is byte-swapped, the entire frame is
                        // byte-swapped and we need to unswap it.
                        if starts_with_sync {
                            bridge_log!(
                                target: "harletty-bridge::eac3_spdif",
                                log::Level::Debug,
                                "Eac3SpdifStream: detected raw syncframe (no length prefix), order={}",
                                if need_unswap { "swapped" } else { "BE" }
                            );
                        }

                        // Read frame size from the syncframe header. E-AC3 and
                        // legacy AC-3 use different header layouts.
                        let available = self.remaining_buffer_len();
                        let frame_bytes = if available >= SIZING_HEADER_BYTES {
                            syncframe_size_from_header(&self.buffer[self.cursor..]).unwrap_or(0)
                        } else {
                            0
                        };

                        if frame_bytes == 0
                            && self.cursor == 0
                            && self.fragment_in_buffer > 0
                            && available >= SIZING_HEADER_BYTES
                        {
                            // A header fragment held from the last payload
                            // makes, with this one's first bytes, a header
                            // that sizes nothing: it was not the head of a
                            // frame (a real one's header is whole and valid
                            // once completed). Skip it and read this payload
                            // on its own, which may well be length-prefixed.
                            let skipped = usize::from(std::mem::take(&mut self.fragment_in_buffer));
                            bridge_log!(
                                target: "harletty-bridge::eac3_spdif",
                                log::Level::Debug,
                                "Eac3SpdifStream: held {skipped}B header fragment sizes no frame with the next payload; skipped"
                            );
                            self.set_span_left(self.span_left().saturating_sub(skipped));
                            self.advance(skipped);
                            self.state = ParserState::ReadingPayload {
                                bytes_remaining: bytes_remaining.saturating_sub(skipped),
                            };
                            continue;
                        }

                        if self.span_left() > 0
                            && available >= SIZING_HEADER_BYTES
                            && (frame_bytes == 0 || frame_bytes > self.span_left())
                        {
                            // Inside a length code's span, a syncword whose
                            // header sizes nothing, or more than the span has
                            // left, is not a frame of it: skip it with the
                            // rest of the span, as padding, rather than drop
                            // the payload or run past the next length code.
                            let skipped = self.span_left().min(available);
                            self.set_span_left(self.span_left() - skipped);
                            self.advance(skipped);
                            self.state = ParserState::ReadingPayload {
                                bytes_remaining: bytes_remaining.saturating_sub(skipped),
                            };
                            continue;
                        }

                        if frame_bytes == 0 {
                            // The payload ends inside the syncframe's header
                            // (1 to 5 bytes): its size is not known yet, so it
                            // is read again with the next payload behind it.
                            // A header that is whole and still gives no size
                            // is dropped with the rest of the payload.
                            if available < SIZING_HEADER_BYTES {
                                self.header_fragment[..available].copy_from_slice(
                                    &self.buffer[self.cursor..self.cursor + available],
                                );
                                self.header_fragment_len = available;
                            } else {
                                self.span_left = 0;
                            }
                            self.buffer.clear();
                            self.cursor = 0;
                            self.state = ParserState::WaitingForPayload;
                            return Ok(None);
                        }

                        self.set_span_left(self.span_left().saturating_sub(frame_bytes));
                        if available < frame_bytes {
                            // No frame is pending here (`pending_frame_target`
                            // is 0): this one starts afresh.
                            let mut pending = Vec::with_capacity(frame_bytes);
                            pending.extend_from_slice(
                                &self.buffer[self.cursor..self.cursor + available],
                            );
                            self.pending_frame_needs_unswap = need_unswap;
                            self.pending_frame = Some(pending);
                            self.pending_frame_target = frame_bytes;
                            self.pending_frame_consumed = available;
                            self.buffer.clear();
                            self.cursor = 0;
                            self.state = ParserState::WaitingForPayload;
                            return Ok(None);
                        }

                        let mut frame =
                            self.buffer[self.cursor..self.cursor + frame_bytes].to_vec();
                        self.advance(frame_bytes);

                        // Unswap if needed.
                        if need_unswap {
                            unswap_words(&mut frame);
                        }

                        bridge_log!(
                            target: "harletty-bridge::eac3_spdif",
                            log::Level::Debug,
                            "eac3_spdif_raw frame={}B need_unswap={} first8=[{}]",
                            frame.len(),
                            need_unswap,
                            HexBytes(&frame[..frame.len().min(8)])
                        );

                        let new_remaining = bytes_remaining.saturating_sub(frame_bytes);
                        self.state = ParserState::ReadingPayload {
                            bytes_remaining: new_remaining,
                        };

                        return Ok(Some(frame));
                    }

                    // ── Length-prefix mode ────────────────────────────
                    // Read the 16-bit length code. Some sources expose it
                    // as bits, others as bytes, so the E-AC3 header decides.
                    // A tail too short to hold one carries no frame.
                    if self.remaining_buffer_len() < LENGTH_CODE_BYTES {
                        self.buffer.clear();
                        self.cursor = 0;
                        self.state = ParserState::WaitingForPayload;
                        continue;
                    }
                    let length_code = u16::from_le_bytes([
                        self.buffer[self.cursor],
                        self.buffer[self.cursor + 1],
                    ]) as usize;
                    self.advance(LENGTH_CODE_BYTES);

                    let remaining = bytes_remaining.saturating_sub(LENGTH_CODE_BYTES);

                    bridge_log!(
                        target: "harletty-bridge::eac3_spdif",
                        log::Level::Debug,
                        "Eac3SpdifStream length_code: raw={} as_bits={}B remaining_in_payload={}",
                        length_code,
                        (length_code + 7) / 8,
                        remaining
                    );

                    if length_code == 0 {
                        // Zero length means no frame data. Skip any padding and finish.
                        self.buffer.clear();
                        self.cursor = 0;
                        self.state = ParserState::WaitingForPayload;
                        continue;
                    }

                    let length_code_bytes = length_code.div_ceil(8);
                    let rest = &self.buffer[self.cursor..];
                    if length_code_bytes > rest.len()
                        && rest.len() < SIZING_HEADER_BYTES
                        && (rest.is_empty() || may_start_syncframe(rest))
                    {
                        // The payload ends before the frame's header is
                        // whole, so whether the header overrides a length
                        // given in bytes is not known yet: put the length
                        // code and these bytes back in front of the next
                        // payload, to be read again with the header whole.
                        let held = LENGTH_CODE_BYTES + rest.len();
                        let start = self.cursor - LENGTH_CODE_BYTES;
                        self.header_fragment[..held]
                            .copy_from_slice(&self.buffer[start..start + held]);
                        self.header_fragment_len = held;
                        self.buffer.clear();
                        self.cursor = 0;
                        self.state = ParserState::WaitingForPayload;
                        return Ok(None);
                    }
                    // A header size above the length code is a length in
                    // bytes (some senders): it wins, also for a frame that
                    // goes on in the next payload. `syncframe_size_from_header`
                    // reads `bsid` first, so it is never an E-AC-3 frame
                    // sized as AC-3, and no header gives more than
                    // `MAX_SYNCFRAME_BYTES`.
                    let header_frame_bytes = syncframe_size_from_header(rest).unwrap_or(0);
                    debug_assert!(header_frame_bytes <= MAX_SYNCFRAME_BYTES);
                    let frame_bytes = if header_frame_bytes > length_code_bytes {
                        if let Some(frames) = self.length_code_mismatches.note() {
                            bridge_log!(
                                target: "harletty-bridge::eac3_spdif",
                                log::Level::Warn,
                                "Eac3SpdifStream length_code disagrees with E-AC3 header: code={} as_bits={}B header={}B; using header size ({frames} frame(s) so far)",
                                length_code, length_code_bytes, header_frame_bytes
                            );
                        }
                        header_frame_bytes
                    } else if header_frame_bytes > 0 && header_frame_bytes < length_code_bytes {
                        // The length code covers more than this frame:
                        // several syncframes (a burst of 1- to 3-block
                        // frames, or an independent frame and its
                        // dependents), or padding after it. Handed on whole,
                        // the decoder rejected the span. This frame goes
                        // alone; `span_left` reads the frames after it raw
                        // and skips what is not one, to the span's end.
                        self.set_span_left(length_code_bytes - header_frame_bytes);
                        header_frame_bytes
                    } else {
                        length_code_bytes
                    };
                    if frame_bytes > remaining || self.remaining_buffer_len() < frame_bytes {
                        // Frame crosses payload boundary — save what we have.
                        let mut pending = Vec::with_capacity(frame_bytes);
                        let available = self.remaining_buffer_len();
                        pending
                            .extend_from_slice(&self.buffer[self.cursor..self.cursor + available]);
                        self.pending_frame_needs_unswap = needs_unswap(&pending);
                        self.pending_frame = Some(pending);
                        self.pending_frame_target = frame_bytes;
                        self.pending_frame_consumed = available;
                        self.buffer.clear();
                        self.cursor = 0;
                        self.state = ParserState::WaitingForPayload;
                        return Ok(None);
                    }

                    let mut frame = self.buffer[self.cursor..self.cursor + frame_bytes].to_vec();
                    self.advance(frame_bytes);

                    let need_unswap = needs_unswap(&frame);
                    if need_unswap {
                        unswap_words(&mut frame);
                    }

                    // Verify syncword.
                    self.note_frame_syncword(&frame);

                    if need_unswap {
                        bridge_log!(
                            target: "harletty-bridge::eac3_spdif",
                            log::Level::Debug,
                            "eac3_spdif_length_prefixed unswapped frame={}B first8=[{}]",
                            frame.len(),
                            HexBytes(&frame[..frame.len().min(8)])
                        );
                    }

                    let new_remaining = remaining.saturating_sub(frame_bytes);
                    self.state = ParserState::ReadingPayload {
                        bytes_remaining: new_remaining,
                    };

                    return Ok(Some(frame));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: build an IEC 61937 E-AC-3 payload with a single frame.
    fn build_payload(frame: &[u8]) -> Vec<u8> {
        let mut payload = Vec::with_capacity(2 + frame.len());
        let length_bits = (frame.len() * 8) as u16;
        payload.extend_from_slice(&length_bits.to_le_bytes());
        payload.extend_from_slice(frame);
        payload
    }

    /// Helper: build a minimal valid-looking E-AC-3 syncframe.
    fn build_minimal_eac3_frame(frame_words: usize) -> Vec<u8> {
        let frame_size = frame_words * 2;
        let frmsiz = frame_words.saturating_sub(1) as u32;
        let mut bytes = vec![0u8; frame_size];

        // Syncword 0x0B77 (big-endian)
        bytes[0] = 0x0B;
        bytes[1] = 0x77;

        // Write the basic BSI fields into the bitstream.
        // The code below writes them MSB-first into the byte array.
        let mut bits: Vec<bool> = Vec::new();
        let push = |bits: &mut Vec<bool>, value: u32, width: usize| {
            for bit in (0..width).rev() {
                bits.push(((value >> bit) & 1) != 0);
            }
        };

        push(&mut bits, 0x0B77, 16); // syncword
        push(&mut bits, 0, 2); // frame_type = independent
        push(&mut bits, 0, 3); // substreamid
        push(&mut bits, frmsiz, 11); // frmsiz
        push(&mut bits, 0, 2); // fscod = 48 kHz
        push(&mut bits, 3, 2); // numblkscod = 6 blocks
        push(&mut bits, 7, 3); // acmod = 7 (5.1)
        push(&mut bits, 1, 1); // lfeon
        push(&mut bits, 16, 5); // bsid = 16 (E-AC-3)
        push(&mut bits, 0, 5); // dialnorm
        push(&mut bits, 0, 1); // compr
        push(&mut bits, 0, 1); // compr2
        push(&mut bits, 0, 1); // dialnorm2
        push(&mut bits, 0, 1); // compr2e

        for (index, bit) in bits.iter().enumerate() {
            if *bit {
                bytes[index >> 3] |= 1 << (7 - (index & 7));
            }
        }
        bytes
    }

    fn swapped_words(frame: &[u8]) -> Vec<u8> {
        let mut swapped = frame.to_vec();
        unswap_words(&mut swapped);
        swapped
    }

    #[test]
    fn accepts_expected_data_type() {
        assert!(Eac3SpdifStream::accepts_data_type(0x15));
        // AC-3 rides burst type 0x01, and its frames are sized and decoded by
        // this same parser.
        assert!(Eac3SpdifStream::accepts_data_type(0x01));
        // TrueHD/MAT stays with the MAT stream.
        assert!(!Eac3SpdifStream::accepts_data_type(0x16));
        // DTS types belong to the DTS path.
        assert!(!Eac3SpdifStream::accepts_data_type(0x0B));
    }

    #[test]
    fn extracts_single_frame() {
        let frame = build_minimal_eac3_frame(32);
        let payload = build_payload(&frame);

        let mut stream = Eac3SpdifStream::default();
        stream.push_payload(&payload);

        let result = stream.next_frame().unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap(), frame);

        // No more frames.
        assert_eq!(stream.next_frame().unwrap(), None);
    }

    #[test]
    fn length_prefixed_swapped_frame_is_normalized() {
        let frame = build_minimal_eac3_frame(32);
        let payload = build_payload(&swapped_words(&frame));

        let mut stream = Eac3SpdifStream::default();
        stream.push_payload(&payload);

        let result = stream.next_frame().unwrap();
        assert_eq!(result, Some(frame));
        assert_eq!(stream.next_frame().unwrap(), None);
    }

    #[test]
    fn byte_count_length_code_uses_header_frame_size() {
        let frame = build_minimal_eac3_frame(896);
        let mut payload = Vec::new();
        payload.extend_from_slice(&(frame.len() as u16).to_le_bytes());
        payload.extend_from_slice(&frame);

        let mut stream = Eac3SpdifStream::default();
        stream.push_payload(&payload);

        let result = stream.next_frame().unwrap();
        assert_eq!(result, Some(frame));
        assert_eq!(stream.next_frame().unwrap(), None);
    }

    #[test]
    fn ac3_frame_size_includes_the_44_1_khz_padding_word() {
        // 44.1 kHz / 384 kbps: frmsizecod 28 → 1670 bytes, 29 → 1672 bytes,
        // in both byte orders the burst can arrive in.
        assert_eq!(
            syncframe_size_from_header(&[0x0B, 0x77, 0x00, 0x00, 0x5C, 0x40]),
            Some(1670)
        );
        assert_eq!(
            syncframe_size_from_header(&[0x0B, 0x77, 0x00, 0x00, 0x5D, 0x40]),
            Some(1672)
        );
        assert_eq!(
            syncframe_size_from_header(&[0x77, 0x0B, 0x00, 0x00, 0x40, 0x5D]),
            Some(1672)
        );
        // 48 kHz is unaffected.
        assert_eq!(
            syncframe_size_from_header(&[0x0B, 0x77, 0x00, 0x00, 0x1D, 0x40]),
            Some(1536)
        );
    }

    #[test]
    fn extracts_multiple_frames() {
        let frame1 = build_minimal_eac3_frame(32);
        let frame2 = build_minimal_eac3_frame(64);

        let mut payload = Vec::new();
        // Frame 1
        let len1 = (frame1.len() * 8) as u16;
        payload.extend_from_slice(&len1.to_le_bytes());
        payload.extend_from_slice(&frame1);
        // Frame 2
        let len2 = (frame2.len() * 8) as u16;
        payload.extend_from_slice(&len2.to_le_bytes());
        payload.extend_from_slice(&frame2);

        let mut stream = Eac3SpdifStream::default();
        stream.push_payload(&payload);

        let result1 = stream.next_frame().unwrap();
        assert_eq!(result1, Some(frame1));

        let result2 = stream.next_frame().unwrap();
        assert_eq!(result2, Some(frame2));

        assert_eq!(stream.next_frame().unwrap(), None);
    }

    #[test]
    fn handles_padding_after_frame() {
        let frame = build_minimal_eac3_frame(32);
        let mut payload = build_payload(&frame);
        // Add zero padding after the frame.
        payload.extend_from_slice(&[0u8; 16]);

        let mut stream = Eac3SpdifStream::default();
        stream.push_payload(&payload);

        let result = stream.next_frame().unwrap();
        assert_eq!(result, Some(frame));
        assert_eq!(stream.next_frame().unwrap(), None);
    }

    #[test]
    fn pending_frame_across_payloads() {
        let frame = build_minimal_eac3_frame(128);
        let midway = frame.len() / 2;

        let mut stream = Eac3SpdifStream::default();

        // First payload: length code + first half of frame
        let len_bits = (frame.len() * 8) as u16;
        let mut payload1 = Vec::new();
        payload1.extend_from_slice(&len_bits.to_le_bytes());
        payload1.extend_from_slice(&frame[..midway]);
        stream.push_payload(&payload1);
        assert_eq!(stream.next_frame().unwrap(), None); // incomplete

        // Second payload: second half of frame
        let mut payload2 = Vec::new();
        payload2.extend_from_slice(&frame[midway..]);
        stream.push_payload(&payload2);

        let result = stream.next_frame().unwrap();
        assert_eq!(result, Some(frame));
        assert_eq!(stream.next_frame().unwrap(), None);
    }

    #[test]
    fn pending_swapped_frame_is_normalized() {
        let frame = build_minimal_eac3_frame(128);
        let swapped = swapped_words(&frame);
        let midway = swapped.len() / 2;

        let mut stream = Eac3SpdifStream::default();

        let len_bits = (swapped.len() * 8) as u16;
        let mut payload1 = Vec::new();
        payload1.extend_from_slice(&len_bits.to_le_bytes());
        payload1.extend_from_slice(&swapped[..midway]);
        stream.push_payload(&payload1);
        assert_eq!(stream.next_frame().unwrap(), None);

        stream.push_payload(&swapped[midway..]);

        let result = stream.next_frame().unwrap();
        assert_eq!(result, Some(frame));
        assert_eq!(stream.next_frame().unwrap(), None);
    }

    #[test]
    fn extracts_raw_syncframe_without_length_prefix() {
        let frame = build_minimal_eac3_frame(64);
        // Send raw syncframe directly (no length prefix).
        let payload = frame.clone();

        let mut stream = Eac3SpdifStream::default();
        stream.push_payload(&payload);

        let result = stream.next_frame().unwrap();
        assert_eq!(result, Some(frame));
        assert_eq!(stream.next_frame().unwrap(), None);
    }

    #[test]
    fn extracts_legacy_ac3_raw_frames_with_ac3_header_size() {
        let mut frame = vec![0u8; 2304];
        frame[..8].copy_from_slice(&[0x0B, 0x77, 0x2A, 0x68, 0x22, 0x30, 0xE1, 0xFF]);
        let mut payload = Vec::with_capacity(frame.len() * 2);
        payload.extend_from_slice(&frame);
        payload.extend_from_slice(&frame);

        let mut stream = Eac3SpdifStream::default();
        stream.push_payload(&payload);

        let first = stream.next_frame().unwrap().unwrap();
        let second = stream.next_frame().unwrap().unwrap();
        assert_eq!(first.len(), 2304);
        assert_eq!(second.len(), 2304);
        assert_eq!(&first[..8], &frame[..8]);
        assert_eq!(&second[..8], &frame[..8]);
        assert_eq!(stream.next_frame().unwrap(), None);
    }

    #[test]
    fn raw_swapped_syncframe_is_normalized() {
        let frame = build_minimal_eac3_frame(64);
        let payload = swapped_words(&frame);

        let mut stream = Eac3SpdifStream::default();
        stream.push_payload(&payload);

        let result = stream.next_frame().unwrap();
        assert_eq!(result, Some(frame));
        assert_eq!(stream.next_frame().unwrap(), None);
    }

    /// A frame with a bad syncword, length-prefixed in bits.
    fn misframed_payload() -> Vec<u8> {
        let mut frame = build_minimal_eac3_frame(32);
        frame[..2].copy_from_slice(&[0x12, 0x34]);
        build_payload(&frame)
    }

    #[test]
    fn bad_syncwords_are_counted_across_bursts() {
        let payload = misframed_payload();
        let mut stream = Eac3SpdifStream::default();
        for frames in 1..=20 {
            stream.push_payload(&payload);
            assert!(stream.next_frame().unwrap().is_some());
            assert_eq!(stream.next_frame().unwrap(), None);
            assert_eq!(stream.bad_syncwords.count(), frames);
        }
        stream.reset();
        assert_eq!(stream.bad_syncwords.count(), 0);
    }

    #[test]
    fn bad_syncwords_of_frames_across_bursts_are_counted() {
        let payload = misframed_payload();
        let (first, second) = payload.split_at(payload.len() / 2);
        let mut stream = Eac3SpdifStream::default();
        for frames in 1..=20 {
            stream.push_payload(first);
            assert_eq!(stream.next_frame().unwrap(), None);
            stream.push_payload(second);
            assert!(stream.next_frame().unwrap().is_some());
            assert_eq!(stream.next_frame().unwrap(), None);
            assert_eq!(stream.bad_syncwords.count(), frames);
        }
    }

    #[test]
    fn byte_count_length_codes_are_counted_across_bursts() {
        let frame = build_minimal_eac3_frame(896);
        let mut payload = Vec::new();
        payload.extend_from_slice(&(frame.len() as u16).to_le_bytes());
        payload.extend_from_slice(&frame);

        let mut stream = Eac3SpdifStream::default();
        for frames in 1..=20 {
            stream.push_payload(&payload);
            assert_eq!(stream.next_frame().unwrap().as_deref(), Some(&frame[..]));
            assert_eq!(stream.length_code_mismatches.count(), frames);
        }
        assert_eq!(stream.bad_syncwords.count(), 0);
        stream.reset();
        assert_eq!(stream.length_code_mismatches.count(), 0);
    }

    /// A payload, or the tail of one after its frame, shorter than a length
    /// code: no frame, and no read past the payload (found by the bridge's
    /// `push_packet` fuzz target).
    #[test]
    fn tail_shorter_than_a_length_code_yields_no_frame() {
        let mut stream = Eac3SpdifStream::default();
        stream.push_payload(&[0xFE]);
        assert_eq!(stream.next_frame().unwrap(), None);

        let frame = build_minimal_eac3_frame(32);
        let mut payload = build_payload(&frame);
        payload.push(0);
        stream.push_payload(&payload);
        assert_eq!(stream.next_frame().unwrap(), Some(frame));
        assert_eq!(stream.next_frame().unwrap(), None);
    }

    /// The struct's invariant on what a frame held across payloads holds.
    fn assert_pending_invariant(stream: &Eac3SpdifStream) {
        match &stream.pending_frame {
            Some(pending) => {
                assert!(stream.pending_frame_consumed < stream.pending_frame_target);
                assert_eq!(pending.len(), stream.pending_frame_consumed);
            }
            None => {
                assert_eq!(stream.pending_frame_target, 0);
                assert_eq!(stream.pending_frame_consumed, 0);
            }
        }
        assert!(stream.header_fragment_len <= HEADER_FRAGMENT_BYTES);
    }

    /// Push `payload` and take every frame it completes, checking the
    /// invariant after each step.
    fn frames_of(stream: &mut Eac3SpdifStream, payload: &[u8]) -> Vec<Vec<u8>> {
        stream.push_payload(payload);
        let mut frames = Vec::new();
        while let Some(frame) = stream.next_frame().unwrap() {
            assert_pending_invariant(stream);
            frames.push(frame);
        }
        assert_pending_invariant(stream);
        frames
    }

    /// A payload that ends 4 or 5 bytes into a raw syncframe, too early to
    /// size it, used to leave a pending frame of target 1 holding 4 or 5
    /// bytes: the next payload then computed `1 - 4` (a panic in debug, and
    /// in release a wait for ~2^64 bytes that swallowed the rest of the
    /// stream). Found by the bridge's `push_packet` fuzz target.
    #[test]
    fn raw_syncframe_head_too_short_to_size_waits_for_the_next_payload() {
        let first = build_minimal_eac3_frame(64);
        let second = build_minimal_eac3_frame(32);
        for swap in [false, true] {
            let (first, second) = if swap {
                (swapped_words(&first), swapped_words(&second))
            } else {
                (first.clone(), second.clone())
            };
            let unswapped = |frame: &[u8]| {
                if swap {
                    swapped_words(frame)
                } else {
                    frame.to_vec()
                }
            };
            for head in 4..SIZING_HEADER_BYTES {
                let mut stream = Eac3SpdifStream::default();
                let mut payload = first.clone();
                payload.extend_from_slice(&second[..head]);
                assert_eq!(frames_of(&mut stream, &payload), [unswapped(&first)]);
                assert_eq!(stream.header_fragment_len, head);
                assert_eq!(
                    frames_of(&mut stream, &second[head..]),
                    [unswapped(&second)],
                    "swap {swap}, head {head}"
                );
                // The stream goes on as before.
                assert_eq!(frames_of(&mut stream, &first), [unswapped(&first)]);
            }
        }
    }

    /// A header fragment followed by a payload still too short to complete
    /// it is held again, then sized once the header is whole.
    #[test]
    fn header_fragment_grows_over_several_payloads() {
        let frame = build_minimal_eac3_frame(32);
        let mut stream = Eac3SpdifStream::default();
        assert!(frames_of(&mut stream, &frame[..4]).is_empty());
        assert!(frames_of(&mut stream, &frame[4..5]).is_empty());
        assert_eq!(stream.header_fragment_len, 5);
        assert!(frames_of(&mut stream, &frame[5..9]).is_empty());
        assert_eq!(stream.header_fragment_len, 0);
        assert_eq!(frames_of(&mut stream, &frame[9..]), [frame]);
    }

    /// Every way two raw syncframes can be cut into two payloads comes out as
    /// the same two frames, a cut 1 to 3 bytes into a syncframe included: a
    /// tail that short used to be read as a length code.
    #[test]
    fn every_cut_of_raw_syncframes_reassembles() {
        let first = build_minimal_eac3_frame(64);
        let second = build_minimal_eac3_frame(32);
        let stream_bytes = [first.clone(), second.clone()].concat();
        for cut in 1..stream_bytes.len() {
            let mut stream = Eac3SpdifStream::default();
            let mut frames = frames_of(&mut stream, &stream_bytes[..cut]);
            frames.extend(frames_of(&mut stream, &stream_bytes[cut..]));
            assert_eq!(frames, [first.clone(), second.clone()], "cut {cut}");
        }
    }

    /// The same for length-prefixed frames, at every cut: no cut breaks the
    /// pending frame's invariant, and only a cut through a length code loses
    /// frames (a burst starts with one; half of one is not read as one).
    #[test]
    fn every_cut_of_length_prefixed_frames_reassembles() {
        let first = build_minimal_eac3_frame(64);
        let second = build_minimal_eac3_frame(32);
        let stream_bytes = [build_payload(&first), build_payload(&second)].concat();
        for cut in 1..stream_bytes.len() {
            let mut stream = Eac3SpdifStream::default();
            let mut frames = frames_of(&mut stream, &stream_bytes[..cut]);
            frames.extend(frames_of(&mut stream, &stream_bytes[cut..]));
            if cut != 1 && cut != first.len() + 3 {
                assert_eq!(frames, [first.clone(), second.clone()], "cut {cut}");
            }
        }
    }

    /// An empty payload drops a frame held across payloads, and the bytes it
    /// held: before, the counts were cleared but the bytes kept, and the next
    /// raw frame cut across payloads came out with them in front.
    #[test]
    fn empty_payload_drops_a_pending_frame_and_its_bytes() {
        let stale = build_minimal_eac3_frame(64);
        let frame = build_minimal_eac3_frame(32);
        let mut stream = Eac3SpdifStream::default();
        assert!(frames_of(&mut stream, &stale[..40]).is_empty());
        assert!(frames_of(&mut stream, &[]).is_empty());
        assert!(stream.pending_frame.is_none());
        assert!(frames_of(&mut stream, &frame[..20]).is_empty());
        assert_eq!(frames_of(&mut stream, &frame[20..]), [frame]);
    }

    /// An empty payload drops a header fragment too.
    #[test]
    fn empty_payload_drops_a_header_fragment() {
        let stale = build_minimal_eac3_frame(64);
        let frame = build_minimal_eac3_frame(32);
        let mut stream = Eac3SpdifStream::default();
        assert!(frames_of(&mut stream, &stale[..5]).is_empty());
        assert!(frames_of(&mut stream, &[]).is_empty());
        assert_eq!(frames_of(&mut stream, &frame), [frame]);
    }

    /// Were the invariant broken anyway, the held bytes are dropped and the
    /// payload read afresh, rather than a wrapped count waited for.
    #[test]
    fn a_pending_frame_holding_its_target_is_dropped() {
        let frame = build_minimal_eac3_frame(32);
        for (target, consumed) in [(1, 4), (8, 8)] {
            let mut stream = Eac3SpdifStream::default();
            stream.pending_frame = Some(vec![0x0B; consumed]);
            stream.pending_frame_target = target;
            stream.pending_frame_consumed = consumed;
            assert_eq!(
                frames_of(&mut stream, &build_payload(&frame)),
                [frame.clone()]
            );
        }
    }

    /// Five bytes after a length code, starting with a word-swapped
    /// syncword: the AC-3 sizing read the sixth (the `frmsizecod` byte of a
    /// swapped stream), past the payload. A header that short sizes nothing
    /// now, so the length code frames what follows; the bytes are garbage,
    /// and only the absence of a read past them is checked.
    #[test]
    fn swapped_header_cut_before_its_sizing_byte_is_not_read_past() {
        assert_eq!(syncframe_size_from_header(&[0x77, 0x0B, 0, 0, 0]), None);
        let mut stream = Eac3SpdifStream::default();
        frames_of(&mut stream, &[0x08, 0x00, 0x77, 0x0B, 0, 0, 0]);
    }

    /// An E-AC-3 frame of `frame_words` words whose byte 4 (`fscod` +
    /// `numblkscod`, or `fscod` 3 + `fscod2`, then `acmod` + `lfeon`) is
    /// `byte4`; `bsid` stays 16.
    fn eac3_frame_with_byte4(frame_words: usize, byte4: u8) -> Vec<u8> {
        let mut frame = build_minimal_eac3_frame(frame_words);
        frame[4] = byte4;
        frame
    }

    /// A legacy AC-3 frame: header `fscod` + `frmsizecod` and `bsid`, sized
    /// from the AC-3 table, a distinct byte through its body.
    fn ac3_frame(fscod: u8, frmsizecod: u8, bsid: u8, fill: u8) -> Vec<u8> {
        let size = eac3::legacy_ac3_frame_size(fscod, frmsizecod).unwrap();
        let mut frame = vec![fill; size];
        frame[..6].copy_from_slice(&[0x0B, 0x77, 0, 0, (fscod << 6) | frmsizecod, bsid << 3]);
        frame
    }

    /// The four forms a run of frames reaches the parser in, each as one
    /// payload: raw or length-prefixed in bits, in bitstream or word-swapped
    /// order, and length-prefixed in bytes (which the header overrides).
    fn payload_forms(frames: &[Vec<u8>]) -> Vec<(&'static str, Vec<u8>)> {
        let swapped: Vec<Vec<u8>> = frames.iter().map(|frame| swapped_words(frame)).collect();
        let prefixed = |frames: &[Vec<u8>]| -> Vec<u8> {
            frames
                .iter()
                .flat_map(|frame| build_payload(frame))
                .collect()
        };
        let prefixed_in_bytes: Vec<u8> = frames
            .iter()
            .flat_map(|frame| {
                let mut payload = (frame.len() as u16).to_le_bytes().to_vec();
                payload.extend_from_slice(frame);
                payload
            })
            .collect();
        vec![
            ("raw", frames.concat()),
            ("raw swapped", swapped.concat()),
            ("length-prefixed", prefixed(frames)),
            ("length-prefixed swapped", prefixed(&swapped)),
            ("length in bytes", prefixed_in_bytes),
        ]
    }

    fn assert_frames_come_out_whole(frames: &[Vec<u8>], what: &str) {
        for (form, payload) in payload_forms(frames) {
            let mut stream = Eac3SpdifStream::default();
            assert_eq!(frames_of(&mut stream, &payload), frames, "{what}, {form}");
        }
    }

    /// An E-AC-3 frame of 2 blocks at 48 kHz (byte 4 0x14) read as AC-3
    /// (`frmsizecod` 20: 768 bytes) took the four 200-byte frames after it
    /// into one frame, raw or length-prefixed alike (there the header's size
    /// won, being above the length code and within the payload).
    #[test]
    fn short_eac3_frames_are_not_sized_from_the_ac3_table() {
        let mut frames = vec![eac3_frame_with_byte4(100, 0x14)];
        frames.extend((0..4).map(|_| build_minimal_eac3_frame(100)));
        assert_frames_come_out_whole(&frames, "repro");
    }

    /// Every E-AC-3 byte 4: 1, 2, 3 and 6 blocks at each sample rate, every
    /// channel mode, and half rates; only `fscod` and `fscod2` both 3 is
    /// reserved.
    #[test]
    fn every_eac3_header_is_sized_from_frmsiz() {
        for byte4 in 0..=0xEFu8 {
            assert_eq!(
                syncframe_size_from_header(&eac3_frame_with_byte4(100, byte4)),
                Some(200),
                "byte 4 {byte4:#04X}"
            );
            let frames: Vec<Vec<u8>> = (0..5)
                .map(|index| eac3_frame_with_byte4(100 + index, byte4))
                .collect();
            assert_frames_come_out_whole(&frames, &format!("byte 4 {byte4:#04X}"));
        }
        for byte4 in 0xF0..=0xFFu8 {
            assert_eq!(
                syncframe_size_from_header(&eac3_frame_with_byte4(100, byte4)),
                None
            );
        }
    }

    /// Legacy AC-3 at 32, 44.1 and 48 kHz, every frame size code and every
    /// `bsid` up to 10, keeps its table size; past the table, or with the
    /// reserved sample-rate code, it sizes nothing.
    #[test]
    fn ac3_frames_keep_their_table_size() {
        for bsid in 0..=10 {
            for fscod in 0..3 {
                for frmsizecod in 0..38 {
                    let frames: Vec<Vec<u8>> = (0..3)
                        .map(|fill| ac3_frame(fscod, frmsizecod, bsid, fill))
                        .collect();
                    assert_frames_come_out_whole(
                        &frames,
                        &format!("bsid {bsid}, fscod {fscod}, frmsizecod {frmsizecod}"),
                    );
                }
            }
            for byte4 in [0x26, 0x3F, 0xC0, 0xC8] {
                assert_eq!(
                    syncframe_size_from_header(&[0x0B, 0x77, 0, 0, byte4, bsid << 3]),
                    None
                );
            }
        }
        // 384 kbps: 1536 bytes at 48 kHz, 1670 / 1672 at 44.1, 2304 at 32.
        for (fscod, frmsizecod, size) in
            [(0, 28, 1536), (1, 28, 1670), (1, 29, 1672), (2, 28, 2304)]
        {
            assert_eq!(ac3_frame(fscod, frmsizecod, 8, 0).len(), size);
        }
    }

    /// Every cut of a stream mixing AC-3 (44.1 kHz with the padding word,
    /// 32 and 48 kHz, `bsid` 6 to 10) and E-AC-3 of 1, 2, 3 and 6 blocks,
    /// raw or length-prefixed in bits, in either byte order, reassembles into
    /// the same frames, byte for byte. Only a cut through a length code is
    /// left out (its first byte alone cannot be told from padding).
    #[test]
    fn every_cut_of_a_mixed_stream_reassembles() {
        let frames = vec![
            ac3_frame(1, 3, 8, 0x11),
            eac3_frame_with_byte4(50, 0x04),
            ac3_frame(2, 0, 6, 0x22),
            eac3_frame_with_byte4(60, 0x14),
            ac3_frame(0, 1, 10, 0x33),
            eac3_frame_with_byte4(70, 0x24),
            ac3_frame(1, 2, 9, 0x44),
            eac3_frame_with_byte4(40, 0x34),
        ];
        for swap in [false, true] {
            let ordered: Vec<Vec<u8>> = frames
                .iter()
                .map(|frame| {
                    if swap {
                        swapped_words(frame)
                    } else {
                        frame.clone()
                    }
                })
                .collect();
            for prefixed in [false, true] {
                let mut stream_bytes = Vec::new();
                let mut starts = Vec::new();
                for frame in &ordered {
                    starts.push(stream_bytes.len());
                    if prefixed {
                        stream_bytes.extend_from_slice(&build_payload(frame));
                    } else {
                        stream_bytes.extend_from_slice(frame);
                    }
                }
                for cut in 1..stream_bytes.len() {
                    let start = *starts.iter().rev().find(|&&start| start <= cut).unwrap();
                    let into = cut - start;
                    if prefixed && into == 1 {
                        continue;
                    }
                    let mut stream = Eac3SpdifStream::default();
                    let mut out = frames_of(&mut stream, &stream_bytes[..cut]);
                    out.extend(frames_of(&mut stream, &stream_bytes[cut..]));
                    assert_eq!(out, frames, "swap {swap}, prefixed {prefixed}, cut {cut}");
                }
            }
        }
    }

    /// The `frmsiz` ceiling is the largest size a header gives, and what
    /// bounds a header overriding a length code.
    #[test]
    fn largest_header_size_is_the_cap() {
        assert_eq!(
            syncframe_size_from_header(&[0x0B, 0x77, 0x07, 0xFF, 0x00, 0x80]),
            Some(MAX_SYNCFRAME_BYTES)
        );
        assert_eq!(
            syncframe_size_from_header(&[0x0B, 0x77, 0, 0, 0xA5, 0x40]),
            Some(3840)
        );
    }

    /// No real length code starts with the syncword, in either order: both
    /// read as odd numbers, a length in bits is a multiple of 8 and a length
    /// in bytes a frame's even size. Length codes beside those values, cut
    /// right after them or one byte into their frame, still read as lengths.
    #[test]
    fn length_codes_beside_the_syncword_read_as_lengths() {
        assert_eq!(u16::from_le_bytes([0x0B, 0x77]) % 2, 1);
        assert_eq!(u16::from_le_bytes([0x77, 0x0B]) % 2, 1);
        let in_bits = |frame: &[u8]| build_payload(frame);
        let in_bytes = |frame: &[u8]| {
            let mut payload = (frame.len() as u16).to_le_bytes().to_vec();
            payload.extend_from_slice(frame);
            payload
        };
        // 2928 / 2944 bits next to 0x0B77 (2935), 30464 / 30480 bits next to
        // 0x770B (30475); 2934 / 2936 bytes next to 2935.
        let cases: [(usize, &dyn Fn(&[u8]) -> Vec<u8>); 6] = [
            (366, &in_bits),
            (368, &in_bits),
            (3808, &in_bits),
            (3810, &in_bits),
            (2934, &in_bytes),
            (2936, &in_bytes),
        ];
        for (size, prefix) in cases {
            let frame = build_minimal_eac3_frame(size / 2);
            let next = build_minimal_eac3_frame(32);
            for swap in [false, true] {
                let order = |bytes: &[u8]| {
                    if swap {
                        swapped_words(bytes)
                    } else {
                        bytes.to_vec()
                    }
                };
                let stream_bytes = [prefix(&order(&frame)), in_bits(&order(&next))].concat();
                for cut in [2, 3] {
                    let mut stream = Eac3SpdifStream::default();
                    let mut frames = frames_of(&mut stream, &stream_bytes[..cut]);
                    frames.extend(frames_of(&mut stream, &stream_bytes[cut..]));
                    assert_eq!(
                        frames,
                        [frame.clone(), next.clone()],
                        "size {size}, swap {swap}, cut {cut}"
                    );
                }
            }
        }
    }

    /// A payload that ends 1, 2 or 3 bytes into a raw syncframe: the frame
    /// comes out whole with the next payload, and the payloads after it are
    /// read as before. A 2- or 3-byte tail used to be read as a length code
    /// of 0x770B or 0x0B77 bits, a pending frame of 3810 or 367 bytes that
    /// swallowed the frames behind it.
    #[test]
    fn raw_syncframe_cut_one_to_three_bytes_in_is_held() {
        let frames = [
            build_minimal_eac3_frame(64),
            build_minimal_eac3_frame(32),
            build_minimal_eac3_frame(48),
            build_minimal_eac3_frame(40),
        ];
        for swap in [false, true] {
            let order = |bytes: &[u8]| {
                if swap {
                    swapped_words(bytes)
                } else {
                    bytes.to_vec()
                }
            };
            for head in 1..4 {
                let second = order(&frames[1]);
                let mut stream = Eac3SpdifStream::default();
                let mut first = order(&frames[0]);
                first.extend_from_slice(&second[..head]);
                assert_eq!(frames_of(&mut stream, &first), [frames[0].clone()]);
                assert_eq!(stream.header_fragment_len, head);
                assert_eq!(
                    frames_of(&mut stream, &second[head..]),
                    [frames[1].clone()],
                    "swap {swap}, head {head}"
                );
                assert_eq!(
                    frames_of(&mut stream, &order(&frames[2])),
                    [frames[2].clone()]
                );
                assert_eq!(
                    frames_of(&mut stream, &order(&frames[3])),
                    [frames[3].clone()]
                );
            }
        }
    }

    /// A lone 0x0B or 0x77 at the end of a payload is held, as the first
    /// byte of a syncframe may be; a next payload that does not complete the
    /// syncword with it (a length code never does, a syncframe in the same
    /// byte order does not) has it skipped, and is read whole.
    #[test]
    fn lone_syncword_byte_not_completed_is_skipped() {
        let first = build_minimal_eac3_frame(64);
        let frame = build_minimal_eac3_frame(32);
        for (byte, swap) in [(0x0B, false), (0x77, true)] {
            let order = |bytes: &[u8]| {
                if swap {
                    swapped_words(bytes)
                } else {
                    bytes.to_vec()
                }
            };
            for next in [build_payload(&order(&frame)), order(&frame)] {
                let mut stream = Eac3SpdifStream::default();
                let mut payload = order(&first);
                payload.push(byte);
                assert_eq!(frames_of(&mut stream, &payload), [first.clone()]);
                assert_eq!(stream.header_fragment_len, 1);
                assert_eq!(
                    frames_of(&mut stream, &next),
                    [frame.clone()],
                    "byte {byte:#04X}"
                );
            }
        }
    }

    /// A lone 0x0B held before raw frames in the other byte order (77 0B),
    /// or a lone 0x77 before frames in bitstream order (0B 77), would make a
    /// syncword with them, shifted one byte: a payload that starts with a
    /// syncword of its own has the held byte skipped. This is also what a
    /// length code's high byte of 0x0B or 0x77 left alone by a cut gets.
    #[test]
    fn lone_syncword_byte_before_a_syncword_is_skipped() {
        let first = build_minimal_eac3_frame(64);
        let frames: Vec<Vec<u8>> = (0..4)
            .map(|index| build_minimal_eac3_frame(32 + index))
            .collect();
        for (byte, swap_first, swap_next) in [
            (0x0B, false, true),
            (0x77, true, false),
            (0x0B, false, false),
            (0x77, true, true),
        ] {
            let order = |bytes: &[u8], swap: bool| {
                if swap {
                    swapped_words(bytes)
                } else {
                    bytes.to_vec()
                }
            };
            let mut payload = order(&first, swap_first);
            payload.push(byte);
            let next: Vec<u8> = frames
                .iter()
                .flat_map(|frame| order(frame, swap_next))
                .collect();
            let mut stream = Eac3SpdifStream::default();
            assert_eq!(frames_of(&mut stream, &payload), [first.clone()]);
            assert_eq!(
                frames_of(&mut stream, &next),
                frames,
                "byte {byte:#04X}, swap {swap_first}/{swap_next}"
            );
        }
    }

    /// A frame whose length code is in bytes, going on into the next
    /// payload: its header's size wins there too (it used to only when the
    /// frame fit in its payload, and the frame was cut at length / 8 bytes).
    #[test]
    fn length_in_bytes_holds_for_a_frame_across_payloads() {
        let frame = build_minimal_eac3_frame(896);
        let next = build_minimal_eac3_frame(64);
        let mut stream_bytes = (frame.len() as u16).to_le_bytes().to_vec();
        stream_bytes.extend_from_slice(&frame);
        stream_bytes.extend_from_slice(&(next.len() as u16).to_le_bytes());
        stream_bytes.extend_from_slice(&next);
        let mut stream = Eac3SpdifStream::default();
        assert!(frames_of(&mut stream, &stream_bytes[..1000]).is_empty());
        assert_eq!(frames_of(&mut stream, &stream_bytes[1000..]), [frame, next]);
    }

    /// The same frame with the payload ending on its length code, or 1 to 5
    /// bytes into its header: the length code is held with those bytes and
    /// read again with the header whole.
    #[test]
    fn length_in_bytes_holds_when_the_header_is_cut() {
        let frame = build_minimal_eac3_frame(896);
        let mut payload = (frame.len() as u16).to_le_bytes().to_vec();
        payload.extend_from_slice(&frame);
        for swap in [false, true] {
            let payload = if swap {
                let mut payload = payload.clone();
                unswap_words(&mut payload[2..]);
                payload
            } else {
                payload.clone()
            };
            for header in 0..SIZING_HEADER_BYTES {
                let cut = LENGTH_CODE_BYTES + header;
                let mut stream = Eac3SpdifStream::default();
                assert!(frames_of(&mut stream, &payload[..cut]).is_empty());
                assert_eq!(stream.header_fragment_len, cut);
                assert_eq!(
                    frames_of(&mut stream, &payload[cut..]),
                    [frame.clone()],
                    "swap {swap}, header {header}"
                );
            }
        }
    }

    /// Every cut of a run of frames whose length codes are in bytes, but
    /// one through a length code, reassembles.
    #[test]
    fn every_cut_of_frames_with_lengths_in_bytes_reassembles() {
        let frames = [build_minimal_eac3_frame(200), build_minimal_eac3_frame(150)];
        let mut stream_bytes = Vec::new();
        let mut starts = Vec::new();
        for frame in &frames {
            starts.push(stream_bytes.len());
            stream_bytes.extend_from_slice(&(frame.len() as u16).to_le_bytes());
            stream_bytes.extend_from_slice(frame);
        }
        for cut in 1..stream_bytes.len() {
            if starts.iter().any(|&start| cut == start + 1) {
                continue;
            }
            let mut stream = Eac3SpdifStream::default();
            let mut out = frames_of(&mut stream, &stream_bytes[..cut]);
            out.extend(frames_of(&mut stream, &stream_bytes[cut..]));
            assert_eq!(out, frames, "cut {cut}");
        }
    }

    /// Several syncframes under one length code in bits, as a burst of 1-,
    /// 2- or 3-block E-AC-3 frames or an independent frame and its dependent
    /// carries them: each comes out alone, in either byte order, at every
    /// cut of the payload but one through a length code. The span used to
    /// come out whole, and the decoder rejected it.
    #[test]
    fn syncframes_under_one_length_code_come_out_one_by_one() {
        let dependent = {
            // 121 words: a frmsiz low byte of 0x77 would make a swapped
            // frame cut one byte in look like junk before a syncword (see
            // `may_start_syncframe`).
            let mut frame = eac3_frame_with_byte4(121, 0x34);
            frame[2] |= 0x40; // strmtyp 1: dependent
            frame
        };
        let bursts: [Vec<Vec<u8>>; 4] = [
            (0..6)
                .map(|index| eac3_frame_with_byte4(40 + index, 0x04))
                .collect(),
            (0..3)
                .map(|index| eac3_frame_with_byte4(80 + index, 0x14))
                .collect(),
            (0..2)
                .map(|index| eac3_frame_with_byte4(120 + index, 0x24))
                .collect(),
            vec![build_minimal_eac3_frame(200), dependent],
        ];
        for frames in &bursts {
            for swap in [false, true] {
                let order = |bytes: &[u8]| {
                    if swap {
                        swapped_words(bytes)
                    } else {
                        bytes.to_vec()
                    }
                };
                let span: Vec<u8> = frames.iter().flat_map(|frame| order(frame)).collect();
                let mut payload = ((span.len() * 8) as u16).to_le_bytes().to_vec();
                payload.extend_from_slice(&span);
                let stream_bytes = [payload.clone(), payload].concat();
                let expected = [frames.clone(), frames.clone()].concat();
                let half = stream_bytes.len() / 2;
                for cut in 1..stream_bytes.len() {
                    if cut == 1 || cut == half + 1 {
                        continue;
                    }
                    let mut stream = Eac3SpdifStream::default();
                    let mut out = frames_of(&mut stream, &stream_bytes[..cut]);
                    out.extend(frames_of(&mut stream, &stream_bytes[cut..]));
                    assert_eq!(
                        out,
                        expected,
                        "{} frames, swap {swap}, cut {cut}",
                        frames.len()
                    );
                }
            }
        }
    }

    /// Padding inside a length code, after one frame or after several, is
    /// skipped to the span's end at every cut, and the length-prefixed frame
    /// behind it comes out (zero padding read as a length code used to drop
    /// the rest of its payload). The frame comes out alone: handed on with
    /// its padding, the decoder rejected it.
    #[test]
    fn padding_inside_a_length_code_is_skipped_at_every_cut() {
        let next = build_minimal_eac3_frame(40);
        let spans: [Vec<Vec<u8>>; 2] = [
            vec![build_minimal_eac3_frame(32)],
            (0..3)
                .map(|index| eac3_frame_with_byte4(30 + index, 0x14))
                .collect(),
        ];
        for frames in &spans {
            for padding in [[0u8; 16], [0x10; 16]] {
                for swap in [false, true] {
                    let order = |bytes: &[u8]| {
                        if swap {
                            swapped_words(bytes)
                        } else {
                            bytes.to_vec()
                        }
                    };
                    let mut span: Vec<u8> = frames.iter().flat_map(|frame| order(frame)).collect();
                    span.extend_from_slice(&padding);
                    let stream_bytes =
                        [build_payload(&span), build_payload(&order(&next))].concat();
                    let next_start = 2 + span.len();
                    let mut expected = frames.clone();
                    expected.push(next.clone());
                    for cut in 1..stream_bytes.len() {
                        if cut == 1 || cut == next_start + 1 {
                            continue;
                        }
                        let mut stream = Eac3SpdifStream::default();
                        let mut out = frames_of(&mut stream, &stream_bytes[..cut]);
                        out.extend(frames_of(&mut stream, &stream_bytes[cut..]));
                        assert_eq!(
                            out,
                            expected,
                            "{} frames, padding {:#04X}, swap {swap}, cut {cut}",
                            frames.len(),
                            padding[0]
                        );
                    }
                }
            }
        }
    }

    /// A syncword right after a span's first frame whose header sizes
    /// nothing, or more than the span has left, is not a frame of the span:
    /// it is skipped to the span's end, and the bursts after it come out,
    /// in one payload or one burst per payload.
    #[test]
    fn a_syncword_that_does_not_fit_its_span_is_skipped() {
        let first = build_minimal_eac3_frame(32);
        let next = build_minimal_eac3_frame(32);
        for bogus in [
            [0x0B, 0x77, 0x00, 0xFF, 0x30, 0x80], // 512 bytes, past the span
            [0x0B, 0x77, 0x00, 0x1F, 0x30, 0xF8], // bsid 31: sizes nothing
        ] {
            let mut span = first.clone();
            span.extend_from_slice(&bogus);
            span.resize(128, 0x55);
            let burst = build_payload(&span);
            let after = build_payload(&next);
            let mut stream = Eac3SpdifStream::default();
            assert_eq!(
                frames_of(&mut stream, &[burst.clone(), after.clone()].concat()),
                [first.clone(), next.clone()]
            );
            let mut stream = Eac3SpdifStream::default();
            assert_eq!(frames_of(&mut stream, &burst), [first.clone()]);
            assert_eq!(frames_of(&mut stream, &after), [next.clone()]);
            assert_eq!(frames_of(&mut stream, &after), [next.clone()]);
        }
    }

    /// A `bsid` neither decoder takes sizes nothing, whatever the bytes
    /// before it say.
    #[test]
    fn other_bsids_size_nothing() {
        for bsid in 17..32u8 {
            for byte4 in [0x00, 0x14, 0x3F] {
                let head = [0x0B, 0x77, 0x00, 0x63, byte4, bsid << 3];
                assert_eq!(syncframe_size_from_header(&head), None);
                assert_eq!(syncframe_size_from_header(&swapped_words(&head)), None);
            }
        }
    }

    /// A raw payload ending in 4 or 5 bytes that start with the syncword but
    /// are padding, followed by a length-prefixed payload: the header the
    /// held bytes make with the length code sizes nothing (a 152-byte frame's
    /// length code puts `fscod` 3 or `bsid` 24 in it), so they are skipped
    /// and the frame behind the length code comes out.
    ///
    /// This is a partial remedy: most length codes (128, 768, 1536 or 2048
    /// bytes, say) make a header that does size a frame, and the held bytes
    /// are then read as one, losing the frame behind them as before. Nothing
    /// cheap tells those apart from the head of a real frame.
    #[test]
    fn padding_tail_whose_merged_header_sizes_nothing_is_skipped() {
        let first = build_minimal_eac3_frame(64);
        let frame = build_minimal_eac3_frame(76);
        for swap in [false, true] {
            for tail in 4..SIZING_HEADER_BYTES {
                let order = |bytes: &[u8]| {
                    if swap {
                        swapped_words(bytes)
                    } else {
                        bytes.to_vec()
                    }
                };
                let padding = order(&[0x0B, 0x77, 0, 0, 0, 0]);
                let mut payload = order(&first);
                payload.extend_from_slice(&padding[..tail]);
                let mut stream = Eac3SpdifStream::default();
                assert_eq!(frames_of(&mut stream, &payload), [first.clone()]);
                assert_eq!(stream.header_fragment_len, tail);
                assert_eq!(
                    frames_of(&mut stream, &build_payload(&order(&frame))),
                    [frame.clone()],
                    "swap {swap}, tail {tail}"
                );
            }
        }
    }

    #[test]
    fn reset_clears_state() {
        let frame = build_minimal_eac3_frame(32);
        let payload = build_payload(&frame);

        let mut stream = Eac3SpdifStream::default();
        stream.push_payload(&payload);
        stream.reset();
        assert_eq!(stream.next_frame().unwrap(), None);
    }
}
