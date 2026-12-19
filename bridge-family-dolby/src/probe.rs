//! Where a Dolby stream starts in raw bytes (`BridgeLib::probe`, Omniphony's
//! `docs/multi-bridge.md`, "ABI: bridge_api 0.6"):
//!
//! - **TrueHD / MLP**: an access unit whose major sync (FBA or FBB, four
//!   bytes in) has a valid `major_sync_info` checksum, the one the decoder's
//!   own extractor checks. For FBA the checksum follows the optional
//!   `extra_channel_meaning` extension (2 × (n + 1) bytes, n on 4 bits), so
//!   a start is decided within [`TRUEHD_MAX_PROBE`] bytes.
//! - **E-AC-3 / AC-3**: the sync word, a header the decoder's framing takes
//!   (bit stream id, frame size and sample rate codes), and the frame CRC
//!   over the whole frame: within one frame, [`EAC3_MAX_PROBE`] bytes at
//!   most.
//!
//! The byte-swapped E-AC-3 sync word is not claimed: the raw framing does
//! not read that order.
//!
//! The checks are `decode_session::probe::dolby`'s, shared with the CLI's
//! codec detection; this family passes in what the decoders define (the
//! major sync checksum, the E-AC-3 framing's header rules).

use bridge_api::RProbe;
use bridge_common::probe::{Start, scan_raw};
pub use decode_session::probe::dolby::{EAC3_MAX_PROBE, TRUEHD_MAX_PROBE};
use truehd::utils::crc::{CRC_MAJOR_SYNC_INFO_ALG, Crc16};

static MAJOR_SYNC_CRC: Crc16 = Crc16::new(&CRC_MAJOR_SYNC_INFO_ALG);

/// `BridgeLib::probe` for the raw transport.
pub fn probe_raw(data: &[u8]) -> RProbe {
    scan_raw(data, start)
}

/// A Dolby stream start at the first byte of `s`: TrueHD's or E-AC-3's.
fn start(s: &[u8]) -> Start {
    decode_session::probe::dolby::start(s, major_sync_crc, eac3::raw_frame_size)
}

/// The TrueHD major sync checksum the decoder's extractor checks.
fn major_sync_crc(info: &[u8]) -> u16 {
    MAJOR_SYNC_CRC.update(MAJOR_SYNC_CRC.init, info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge_api::RProbeVerdict;
    use bridge_common::probe::{replay, replay_split};
    use truehd::process::{EXAMPLE_DATA, EXAMPLE_DATA_FBB};

    /// The access-unit header in front of a major sync.
    const AU_HEADER: usize = 4;

    const EAC3: &[u8] = include_bytes!("../../harletty/tests/fixtures/joc_atmos_1s.eac3");
    const DTS: &[u8] = include_bytes!("../../harletty/tests/fixtures/dts_core_tone_10f.dts");

    /// Every way a host can cut the opening of `stream`: one read of every
    /// length up to `bound` then the rest, and fixed reads of a few sizes.
    /// Each one claims `start`, having read no more than `bound` past it.
    fn assert_claimed_however_cut(stream: &[u8], start: usize, bound: usize) {
        for first in start.saturating_sub(16).max(1)..=start + bound + 1 {
            let replay = replay_split(probe_raw, stream, first);
            assert_eq!(replay.claim, Some(start), "split at {first}");
        }
        for read in [1, 2, 3, 5, 7, 64, 997, 4096] {
            let replay = replay(probe_raw, stream, read);
            assert_eq!(replay.claim, Some(start), "reads of {read}");
            assert!(replay.most_needed <= bound, "reads of {read}: {replay:?}");
            assert!(
                replay.read - start <= bound + read,
                "reads of {read}: claimed after {} bytes",
                replay.read
            );
        }
    }

    #[test]
    fn a_truehd_stream_is_claimed_at_its_first_access_unit() {
        // The example opens with the 16-byte timestamp some files carry in
        // front of the first access unit: the stream starts after it.
        assert_eq!(&EXAMPLE_DATA[20..24], &[0xF8, 0x72, 0x6F, 0xBA]);
        assert_eq!(probe_raw(EXAMPLE_DATA), RProbe::claim(16));
        assert_claimed_however_cut(EXAMPLE_DATA, 16, TRUEHD_MAX_PROBE);
        // An FBB (MLP) major sync too.
        assert_eq!(probe_raw(EXAMPLE_DATA_FBB).verdict, RProbeVerdict::Claim);
        // Behind bytes that belong to no stream.
        let mut late = vec![0x5Au8; 1001];
        late.extend_from_slice(&EXAMPLE_DATA[16..]);
        assert_claimed_however_cut(&late, 1001, TRUEHD_MAX_PROBE);
    }

    /// A major sync with the longest extra_channel_meaning extension, n = 15:
    /// its checksum sits at 62, and it is decided at 64 bytes, not before.
    #[test]
    fn the_longest_major_sync_is_claimed_at_64_bytes() {
        let mut au = vec![0u8; 256];
        // check nibble 0, access_unit_length 128 words, input timing 0.
        au[0] = 0x00;
        au[1] = 0x80;
        au[4..8].copy_from_slice(&[0xF8, 0x72, 0x6F, 0xBA]);
        au[29] = 0x01; // extra_channel_meaning_present
        au[30] = 0xF0; // 15: 2 × 16 bytes of extension
        let info_len = 28 + 30;
        let crc = MAJOR_SYNC_CRC.update(MAJOR_SYNC_CRC.init, &au[4..4 + info_len]);
        au[4 + info_len..6 + info_len].copy_from_slice(&crc.to_be_bytes());
        assert_eq!(probe_raw(&au), RProbe::claim(0));
        for len in 1..TRUEHD_MAX_PROBE {
            let answer = probe_raw(&au[..len]);
            assert_eq!(answer.verdict, RProbeVerdict::Pending, "{len} bytes");
            assert_eq!(answer.offset, 0);
            assert!(answer.needed as usize <= TRUEHD_MAX_PROBE);
        }
        assert_eq!(probe_raw(&au[..TRUEHD_MAX_PROBE]), RProbe::claim(0));
        let replay = replay(probe_raw, &au, 1);
        assert_eq!((replay.claim, replay.read), (Some(0), TRUEHD_MAX_PROBE));
        assert_claimed_however_cut(&au, 0, TRUEHD_MAX_PROBE);
        // A checksum off by one bit is no start.
        au[62] ^= 0x01;
        assert_ne!(probe_raw(&au).verdict, RProbeVerdict::Claim);
        assert_ne!(probe_raw(&au).offset, 0);
    }

    #[test]
    fn an_eac3_stream_is_claimed_at_its_first_frame() {
        assert_eq!(probe_raw(EAC3), RProbe::claim(0));
        assert_claimed_however_cut(EAC3, 0, EAC3_MAX_PROBE);
        let mut late = vec![0x00u8; 333];
        late.extend_from_slice(EAC3);
        assert_claimed_however_cut(&late, 333, EAC3_MAX_PROBE);
        // Read from inside its first frame: the stream starts at the second.
        let first = ((usize::from(EAC3[2] & 0x07) << 8) | usize::from(EAC3[3])) * 2 + 2;
        assert_eq!(probe_raw(&EAC3[100..]), RProbe::claim((first - 100) as u32));
        assert_claimed_however_cut(&EAC3[100..], first - 100, EAC3_MAX_PROBE);
    }

    #[test]
    fn a_corrupt_eac3_frame_is_not_claimed() {
        let size = ((usize::from(EAC3[2] & 0x07) << 8) | usize::from(EAC3[3])) * 2 + 2;
        let mut frame = EAC3[..size].to_vec();
        frame[size / 2] ^= 0x10;
        let answer = probe_raw(&frame);
        assert_ne!(answer.verdict, RProbeVerdict::Claim);
        assert!(answer.offset > 0, "{answer:?}");
    }

    #[test]
    fn other_families_streams_are_not_claimed() {
        let answer = probe_raw(DTS);
        assert_ne!(answer.verdict, RProbeVerdict::Claim);
        // Nothing but the tail, which a TrueHD access unit could still start.
        assert!(
            answer.offset as usize >= DTS.len() - AU_HEADER,
            "{answer:?}"
        );
        let iamf = [0xF8, 0x06, b'i', b'a', b'm', b'f', 0x00, 0x00, 0x00, 0x00];
        assert_ne!(probe_raw(&iamf).verdict, RProbeVerdict::Claim);
    }

    /// Bytes no family's stream starts in are each shown a bounded number
    /// of times, however they are read.
    #[test]
    fn undecidable_bytes_cost_a_bounded_number_of_looks() {
        let mut noise = Vec::with_capacity(1 << 20);
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        while noise.len() < 1 << 20 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            noise.push(seed as u8);
        }
        for read in [1, 13, 4096] {
            let replay = replay(probe_raw, &noise, read);
            assert_eq!(replay.claim, None);
            assert!(
                replay.shown <= 8 * noise.len() + EAC3_MAX_PROBE,
                "reads of {read}: {} bytes shown for {}",
                replay.shown,
                noise.len()
            );
        }
    }
}
