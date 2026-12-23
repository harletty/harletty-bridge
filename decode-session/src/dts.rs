// SPDX-License-Identifier: Apache-2.0
//! Splitting a raw DTS stream into frames: a core frame, and the extension
//! substream (EXSS) that follows it when one does.
//!
//! The realtime bridge, `harletty decode` and `harletty info` each split the
//! stream this way and decode the frames their own way. The split is the
//! same everywhere but at the end of the stream, where the realtime bridge
//! drops a frame cut short that `harletty decode` still plays the core of:
//! that difference is [`Ending`], passed by the caller. What a frame decodes
//! to, and what a failed extension decode falls back to, stay with the
//! caller.
//!
//! The core header parser and the EXSS header parser are the decoder's,
//! passed in, so this crate keeps no dependency.

use core::ops::ControlFlow;

/// The sync word every core frame starts with.
pub const CORE_SYNC: [u8; 4] = 0x7FFE_8001u32.to_be_bytes();
/// The sync word an extension substream starts with.
pub const SUBSTREAM_SYNC: [u8; 4] = 0x6458_2025u32.to_be_bytes();

/// What the decoder's core header parser made of the bytes at a core sync
/// word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreHeader<E> {
    /// A header: the core frame is this many bytes, sync word included.
    Frame(usize),
    /// Too few bytes to tell yet.
    Short,
    /// Not a core header.
    Invalid(E),
}

/// What the split hands the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a, E> {
    /// A frame: its core, and the EXSS after it, whole, when one follows.
    Frame {
        core: &'a [u8],
        exss: Option<&'a [u8]>,
    },
    /// A core sync word whose header does not parse. Continuing resumes the
    /// search past that sync word.
    InvalidHeader(E),
}

/// What the split does with a frame the buffered bytes do not complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// More input may follow: a frame waits for the four bytes after its
    /// core, which say whether an EXSS follows, and then for that EXSS whole.
    Open,
    /// The input has ended, and a whole core plays alone whatever follows it
    /// that is not a whole EXSS: nothing, a few bytes, an EXSS cut short
    /// (`harletty decode`).
    PlayCore,
    /// The input has ended, and a whole core plays alone when nothing
    /// follows it, or bytes that cannot begin an EXSS. A core followed by
    /// the head of an EXSS, or by an EXSS cut short, is cut with it and stays
    /// in the buffer (the realtime bridge).
    DropCut,
}

/// Split the frames at the start of `buf`, handing each to `on`, until a
/// frame the bytes do not complete under `ending`, or until `on` breaks.
///
/// Returns how many bytes the frames handed out took, and whether `on`
/// broke: a break on a frame counts that frame, its EXSS included; a break
/// on an invalid header stops before that header's sync word. Bytes before a core sync word are
/// skipped; at the end, all but the last three bytes are taken when no sync
/// word is found, in case one straddles the next read.
///
/// `core_header` parses a core header at the start of the slice it is given;
/// `exss_size` the size of the EXSS at the start of its slice, `None` when it
/// cannot tell, which waits for more input. That includes a header the
/// parser refuses: a core followed by one waits until the input ends, as it
/// did in each copy this replaces.
pub fn split<'a, E, B>(
    buf: &'a [u8],
    ending: Ending,
    core_header: impl Fn(&[u8]) -> CoreHeader<E>,
    exss_size: impl Fn(&[u8]) -> Option<usize>,
    mut on: impl FnMut(Event<'a, E>) -> ControlFlow<B>,
) -> (usize, ControlFlow<B>) {
    let mut consumed = 0usize;
    loop {
        let rest = &buf[consumed..];
        let Some(offset) = find(rest, &CORE_SYNC) else {
            consumed += rest.len().saturating_sub(CORE_SYNC.len() - 1);
            break;
        };
        consumed += offset;
        let rest = &buf[consumed..];

        let core_size = match core_header(rest) {
            // A frame shorter than its sync word is no frame; the decoder's
            // parser never says so, and the split must move on whatever it
            // says.
            CoreHeader::Frame(size) if size >= CORE_SYNC.len() => size,
            CoreHeader::Frame(_) => {
                consumed += CORE_SYNC.len();
                continue;
            }
            CoreHeader::Short => break,
            CoreHeader::Invalid(err) => {
                if let ControlFlow::Break(b) = on(Event::InvalidHeader(err)) {
                    return (consumed, ControlFlow::Break(b));
                }
                consumed += CORE_SYNC.len();
                continue;
            }
        };
        let Some((frame_size, exss_len)) = frame_at(rest, core_size, ending, &exss_size) else {
            break;
        };
        consumed += frame_size;
        let exss = exss_len.map(|len| &rest[core_size..core_size + len]);
        if let ControlFlow::Break(b) = on(Event::Frame {
            core: &rest[..core_size],
            exss,
        }) {
            return (consumed, ControlFlow::Break(b));
        }
    }
    (consumed, ControlFlow::Continue(()))
}

/// The frame a core of `core_size` bytes at the start of `rest` makes: its
/// size and the size of its EXSS, or `None` while it is not complete.
fn frame_at(
    rest: &[u8],
    core_size: usize,
    ending: Ending,
    exss_size: &impl Fn(&[u8]) -> Option<usize>,
) -> Option<(usize, Option<usize>)> {
    let tail = rest.get(core_size..)?;
    if tail.len() < SUBSTREAM_SYNC.len() {
        return match ending {
            Ending::Open => None,
            Ending::PlayCore => Some((core_size, None)),
            Ending::DropCut => {
                (tail.is_empty() || !SUBSTREAM_SYNC.starts_with(tail)).then_some((core_size, None))
            }
        };
    }
    if tail[..SUBSTREAM_SYNC.len()] != SUBSTREAM_SYNC {
        return Some((core_size, None));
    }
    match exss_size(tail).filter(|&size| size <= tail.len()) {
        Some(size) => Some((core_size + size, Some(size))),
        None => match ending {
            Ending::PlayCore => Some((core_size, None)),
            Ending::Open | Ending::DropCut => None,
        },
    }
}

fn find(data: &[u8], needle: &[u8; 4]) -> Option<usize> {
    data.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test core header: the sync word, then the frame size in one byte;
    /// 0xEE there is no header.
    fn core_header(s: &[u8]) -> CoreHeader<u8> {
        match s.get(4) {
            None => CoreHeader::Short,
            Some(&0xEE) => CoreHeader::Invalid(0xEE),
            Some(&size) => CoreHeader::Frame(usize::from(size)),
        }
    }

    /// A test EXSS header: the sync word, then its size in one byte.
    fn exss_size(s: &[u8]) -> Option<usize> {
        s.get(4).map(|&size| usize::from(size))
    }

    fn core(size: u8) -> Vec<u8> {
        let mut frame = CORE_SYNC.to_vec();
        frame.push(size);
        frame.resize(usize::from(size), 0x11);
        frame
    }

    fn exss(size: u8) -> Vec<u8> {
        let mut frame = SUBSTREAM_SYNC.to_vec();
        frame.push(size);
        frame.resize(usize::from(size), 0x22);
        frame
    }

    /// Every frame `split` hands out, as (core size, EXSS size), with what it
    /// consumed.
    fn frames(buf: &[u8], ending: Ending) -> (Vec<(usize, Option<usize>)>, usize) {
        let mut seen = Vec::new();
        let (consumed, flow) = split(buf, ending, core_header, exss_size, |event| {
            if let Event::Frame { core, exss } = event {
                seen.push((core.len(), exss.map(<[u8]>::len)));
            }
            // No test stream holds this many: a split that stops moving on
            // fails here rather than running forever.
            assert!(seen.len() < 64, "the split does not move on");
            ControlFlow::<()>::Continue(())
        });
        assert_eq!(flow, ControlFlow::Continue(()));
        (seen, consumed)
    }

    const ENDINGS: [Ending; 3] = [Ending::Open, Ending::PlayCore, Ending::DropCut];

    #[test]
    fn whole_frames_split_alike_under_every_ending() {
        let mut stream = vec![0x55; 3];
        stream.extend(core(20));
        stream.extend(exss(30));
        stream.extend(core(20));
        stream.extend(core(24));
        stream.extend(exss(12));
        stream.extend(core(20));
        stream.extend(&SUBSTREAM_SYNC[..1]);
        stream.extend([0x33; 3]); // the four bytes after the last core
        for ending in ENDINGS {
            assert_eq!(
                frames(&stream, ending),
                (
                    vec![(20, Some(30)), (20, None), (24, Some(12)), (20, None)],
                    // All but the last three bytes: no sync word in them.
                    stream.len() - 3
                ),
                "{ending:?}"
            );
        }
    }

    #[test]
    fn a_core_with_nothing_after_it() {
        let stream = core(20);
        assert_eq!(frames(&stream, Ending::Open), (vec![], 0));
        assert_eq!(frames(&stream, Ending::PlayCore), (vec![(20, None)], 20));
        assert_eq!(frames(&stream, Ending::DropCut), (vec![(20, None)], 20));
        // A core not whole yet waits under every ending.
        for ending in ENDINGS {
            assert_eq!(frames(&stream[..19], ending), (vec![], 0), "{ending:?}");
        }
    }

    #[test]
    fn a_core_followed_by_too_few_bytes_to_tell() {
        let mut other = core(20);
        other.extend([0x64, 0x00]);
        let mut head = core(20);
        head.extend(&SUBSTREAM_SYNC[..3]);
        for stream in [&other, &head] {
            assert_eq!(frames(stream, Ending::Open), (vec![], 0));
            assert_eq!(frames(stream, Ending::PlayCore), (vec![(20, None)], 20));
        }
        // Bytes that cannot begin an EXSS end the stream; the head of one
        // is an EXSS cut short, and goes with its core.
        assert_eq!(frames(&other, Ending::DropCut), (vec![(20, None)], 20));
        assert_eq!(frames(&head, Ending::DropCut), (vec![], 0));
    }

    #[test]
    fn a_core_followed_by_an_exss_cut_short() {
        let mut stream = core(20);
        stream.extend(&exss(30)[..29]);
        assert_eq!(frames(&stream, Ending::Open), (vec![], 0));
        assert_eq!(frames(&stream, Ending::DropCut), (vec![], 0));
        // The core plays; what is left of the EXSS holds no core sync word,
        // so all but its last three bytes go.
        assert_eq!(
            frames(&stream, Ending::PlayCore),
            (vec![(20, None)], stream.len() - 3)
        );
        // An EXSS header too short to size waits the same way.
        let mut stream = core(20);
        stream.extend(SUBSTREAM_SYNC);
        assert_eq!(frames(&stream, Ending::Open), (vec![], 0));
        assert_eq!(frames(&stream, Ending::DropCut), (vec![], 0));
        assert_eq!(frames(&stream, Ending::PlayCore).0, vec![(20, None)]);
    }

    #[test]
    fn an_invalid_header_is_reported_and_skipped() {
        let mut stream = CORE_SYNC.to_vec();
        stream.push(0xEE);
        stream.extend(core(20));
        stream.extend([0; 4]);
        let mut events = Vec::new();
        let (consumed, flow) = split(&stream, Ending::Open, core_header, exss_size, |event| {
            events.push(match event {
                Event::Frame { core, .. } => Err(core.len()),
                Event::InvalidHeader(err) => Ok(err),
            });
            assert!(events.len() < 64, "the split does not move on");
            ControlFlow::<()>::Continue(())
        });
        assert_eq!(events, [Ok(0xEE), Err(20)]);
        assert_eq!((consumed, flow), (5 + 20 + 1, ControlFlow::Continue(())));
        // Breaking on it stops there, before the sync word.
        let (consumed, flow) =
            split(
                &stream,
                Ending::Open,
                core_header,
                exss_size,
                |event| match event {
                    Event::InvalidHeader(err) => ControlFlow::Break(err),
                    Event::Frame { .. } => panic!("no frame after a break"),
                },
            );
        assert_eq!((consumed, flow), (0, ControlFlow::Break(0xEE)));
    }

    #[test]
    fn a_break_on_a_frame_counts_that_frame() {
        let mut stream = vec![0x55; 2];
        stream.extend(core(20));
        stream.extend(core(20));
        stream.extend(core(20));
        stream.extend([0; 4]);
        let mut seen = 0;
        let (consumed, flow) = split(&stream, Ending::Open, core_header, exss_size, |_| {
            seen += 1;
            assert!(seen < 64, "the split does not move on");
            if seen == 2 {
                ControlFlow::Break("stop")
            } else {
                ControlFlow::Continue(())
            }
        });
        assert_eq!((consumed, flow), (2 + 40, ControlFlow::Break("stop")));
    }

    #[test]
    fn a_break_on_a_frame_counts_its_exss() {
        let mut stream = core(20);
        stream.extend(exss(30));
        stream.extend(core(20));
        stream.extend([0; 4]);
        let (consumed, flow) =
            split(
                &stream,
                Ending::Open,
                core_header,
                exss_size,
                |event| match event {
                    Event::Frame { exss, .. } => ControlFlow::Break(exss.map(<[u8]>::len)),
                    Event::InvalidHeader(_) => panic!("no invalid header here"),
                },
            );
        assert_eq!((consumed, flow), (20 + 30, ControlFlow::Break(Some(30))));
    }

    /// Whatever sizes the parsers give, the split moves on or waits: it
    /// neither loops nor reads past the buffer.
    #[test]
    fn odd_parser_sizes_move_on_or_wait() {
        let mut stream = core(20);
        stream.extend(exss(30));
        stream.extend([0; 4]);
        let huge_core = |_: &[u8]| CoreHeader::<u8>::Frame(usize::MAX);
        let huge_exss = |_: &[u8]| Some(usize::MAX);
        let empty_exss = |_: &[u8]| Some(0);
        for ending in ENDINGS {
            let mut seen = 0;
            let (consumed, _) = split(&stream, ending, huge_core, exss_size, |_| {
                seen += 1;
                ControlFlow::<()>::Continue(())
            });
            assert_eq!((seen, consumed), (0, 0), "{ending:?}");
            let mut frames = Vec::new();
            let _ = split(&stream, ending, core_header, huge_exss, |event| {
                if let Event::Frame { core, exss } = event {
                    frames.push((core.len(), exss.map(<[u8]>::len)));
                }
                assert!(frames.len() < 64, "the split does not move on");
                ControlFlow::<()>::Continue(())
            });
            let expected: &[_] = if ending == Ending::PlayCore {
                &[(20, None)]
            } else {
                &[]
            };
            assert_eq!(frames, expected, "{ending:?}");
            let mut frames = Vec::new();
            let _ = split(&stream, ending, core_header, empty_exss, |event| {
                if let Event::Frame { core, exss } = event {
                    frames.push((core.len(), exss.map(<[u8]>::len)));
                }
                assert!(frames.len() < 64, "the split does not move on");
                ControlFlow::<()>::Continue(())
            });
            assert_eq!(frames[0], (20, Some(0)), "{ending:?}");
        }
    }

    #[test]
    fn a_short_header_waits_and_no_sync_keeps_three_bytes() {
        assert_eq!(frames(&CORE_SYNC, Ending::PlayCore), (vec![], 0));
        let mut stream = vec![0x55; 10];
        stream.extend(&CORE_SYNC[..3]);
        for ending in ENDINGS {
            assert_eq!(frames(&stream, ending), (vec![], 10), "{ending:?}");
        }
        assert_eq!(frames(&[0x55; 2], Ending::Open), (vec![], 0));
    }

    #[test]
    fn a_frame_size_inside_the_sync_word_is_skipped() {
        let mut stream = CORE_SYNC.to_vec();
        stream.push(3);
        stream.extend(core(20));
        stream.extend([0; 4]);
        assert_eq!(
            frames(&stream, Ending::Open),
            (vec![(20, None)], 5 + 20 + 1)
        );
    }
}
