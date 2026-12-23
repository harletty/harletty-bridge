// SPDX-License-Identifier: Apache-2.0
//! Keeps `--metadata-payloads` off the input and the other outputs.
//!
//! Creating the export truncates what its path leads to, so whatever the
//! decode reads or writes is compared with it before anything is opened. The
//! names a run writes are not all known by then: a segment is numbered after
//! the access unit it starts at, a mono file after its channel. Such a number
//! is left open in the names compared, and two names meet when some numbers
//! make them the same.

use super::output::{create_output_paths, create_path_with_suffix, mono_path, with_suffix};
use crate::cli::command::{AudioFormat, DecodeArgs};
use anyhow::Result;
use std::path::{Path, PathBuf};

/// Stands for a number in a file name, which cannot hold a NUL.
const NUMBER: char = '\0';
const SEGMENT: &str = "_\0";
/// The links followed from one path; more is a loop.
const MAX_LINKS: usize = 40;

/// An error when the export, or the one of a later segment, could be written
/// over the input or another output. `segments` says whether the codec's
/// outputs can be split into segments.
pub fn refuse_collisions(export: &Path, args: &DecodeArgs, segments: bool) -> Result<()> {
    let mut exports = Reach::default();
    exports.add(export);
    if segments {
        let mut later = Reach::default();
        later.add(&with_suffix(export, SEGMENT));
        anyhow::ensure!(
            !exports.meets(&later) && !later.has_links_within(),
            "--metadata-payloads {} would overwrite itself: links make the files \
             of two segments the same",
            export.display()
        );
        exports.names.append(&mut later.names);
        exports.files.append(&mut later.files);
    }

    let mut input = Reach::default();
    if args.input.as_os_str() == "-" {
        input.files.extend(FileId::of_stdin());
    } else {
        input.add(&args.input);
    }
    anyhow::ensure!(
        !exports.meets(&input),
        "--metadata-payloads {} would overwrite the input",
        export.display()
    );

    for output in other_outputs(args, segments) {
        let mut other = Reach::default();
        other.add(&output);
        anyhow::ensure!(
            !exports.meets(&other),
            "--metadata-payloads {} would overwrite another output, {}",
            export.display(),
            output.to_string_lossy().replace(NUMBER, "<n>")
        );
    }
    Ok(())
}

/// Every other file the decode may write, those it only writes for a time
/// included.
fn other_outputs(args: &DecodeArgs, segments: bool) -> Vec<PathBuf> {
    let mut outputs = Vec::new();
    let Some(base) = &args.output_path else {
        return outputs;
    };
    // Only a TrueHD stream has segments, or presentations.
    let format = if segments && args.presentation == 3 {
        AudioFormat::Caf
    } else {
        args.format
    };
    let suffixes: &[&str] = if segments { &["", SEGMENT] } else { &[""] };
    for suffix in suffixes {
        let base = with_suffix(base, suffix);
        let (object_audio, metadata) = create_output_paths(&base, format, true);
        // `.` names no such file, but does not keep mono ones from being
        // written.
        if base.file_name().is_some() {
            outputs.push(create_path_with_suffix(&base, "atmos"));
            outputs.push(metadata);
        }
        if args.no_audio {
            continue;
        }
        let audio = if let Some(prefix) = &args.mono_prefix {
            mono_path(&with_suffix(prefix, suffix), NUMBER)
        } else {
            outputs.push(object_audio);
            create_output_paths(&base, format, false).0
        };
        if audio.file_name().is_none() {
            continue;
        }
        // Where audio is set aside while it is written again in another
        // layout.
        if !segments {
            outputs.push(create_path_with_suffix(&audio, "tmp"));
        } else if args.bed_conform {
            outputs.push(audio.with_extension("tmp"));
        }
        outputs.push(audio);
    }
    outputs
}

/// What writing to some paths can touch.
#[derive(Default)]
struct Reach {
    names: Vec<Name>,
    /// The files already there: another name can lead to one of them.
    files: Vec<FileId>,
}

impl Reach {
    fn add(&mut self, path: &Path) {
        let Some(name) = Name::of(path) else {
            return;
        };
        let existing = if name.tokens.contains(&Token::Number) {
            name.entries()
        } else {
            vec![path.to_path_buf()]
        };
        self.names.push(name);
        for path in existing {
            // Creating a file through a link creates what it points at.
            let target = follow_links(&path);
            if target != path {
                self.names.extend(Name::of(&target));
            }
            self.files.extend(FileId::of(&path));
        }
    }

    /// Whether two of the files the one path added stands for are the same.
    fn has_links_within(&self) -> bool {
        let Some((name, targets)) = self.names.split_first() else {
            return false;
        };
        targets.iter().any(|target| target.meets(name))
            || (1..self.files.len()).any(|at| self.files[..at].contains(&self.files[at]))
    }

    fn meets(&self, other: &Self) -> bool {
        self.files.iter().any(|file| other.files.contains(file))
            || self
                .names
                .iter()
                .any(|name| other.names.iter().any(|other| name.meets(other)))
    }
}

/// A file name in its directory, with its numbers left open.
struct Name {
    directory: PathBuf,
    tokens: Vec<Token>,
}

#[derive(Clone, Copy, PartialEq)]
enum Token {
    Char(char),
    /// One digit or more.
    Number,
}

impl Name {
    fn of(path: &Path) -> Option<Self> {
        let name = path.file_name()?;
        let directory = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        Some(Self {
            directory: directory
                .canonicalize()
                .or_else(|_| std::path::absolute(directory))
                .unwrap_or_else(|_| directory.to_path_buf()),
            tokens: tokens(&name.to_string_lossy()),
        })
    }

    fn meets(&self, other: &Self) -> bool {
        self.directory == other.directory && meet(&self.tokens, &other.tokens)
    }

    /// The directory entries this name stands for.
    fn entries(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                meet(
                    &self.tokens,
                    &tokens(&entry.file_name().to_string_lossy()),
                )
            })
            .map(|entry| entry.path())
            .collect()
    }
}

fn tokens(name: &str) -> Vec<Token> {
    // The file systems these have by default ignore case.
    let folded = if cfg!(any(windows, target_vendor = "apple")) {
        name.to_lowercase()
    } else {
        name.to_owned()
    };
    folded
        .chars()
        .map(|c| match c {
            NUMBER => Token::Number,
            c => Token::Char(c),
        })
        .collect()
}

/// Whether some numbers make the two names the same.
fn meet(a: &[Token], b: &[Token]) -> bool {
    let (Some((first_a, rest_a)), Some((first_b, rest_b))) = (a.split_first(), b.split_first())
    else {
        return a.is_empty() && b.is_empty();
    };
    // One character of both names at a time; a number may go on after it.
    match (first_a, first_b) {
        (Token::Char(x), Token::Char(y)) => x == y && meet(rest_a, rest_b),
        (Token::Number, Token::Char(c)) => {
            c.is_ascii_digit() && (meet(rest_a, rest_b) || meet(a, rest_b))
        }
        (Token::Char(c), Token::Number) => {
            c.is_ascii_digit() && (meet(rest_a, rest_b) || meet(rest_a, b))
        }
        (Token::Number, Token::Number) => {
            meet(rest_a, rest_b) || meet(a, rest_b) || meet(rest_a, b)
        }
    }
}

/// Where the symbolic links from `path` end, whether or not there is a file.
fn follow_links(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        let Ok(target) = std::fs::read_link(&path) else {
            break;
        };
        path = path.parent().unwrap_or(Path::new("")).join(target);
    }
    path
}

/// Tells a regular file from any other, whatever name it is reached by.
#[derive(PartialEq)]
struct FileId(
    /// Device and inode.
    #[cfg(unix)]
    (u64, u64),
    /// Volume and file index, which stay the file's while this is open.
    #[cfg(not(unix))]
    same_file::Handle,
);

#[cfg(unix)]
impl FileId {
    fn of(path: &Path) -> Option<Self> {
        Self::of_metadata(&std::fs::metadata(path).ok()?)
    }

    /// The file standard input is redirected from.
    fn of_stdin() -> Option<Self> {
        use std::os::fd::AsFd;
        let stdin = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
        Self::of_metadata(&std::fs::File::from(stdin).metadata().ok()?)
    }

    fn of_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        metadata
            .is_file()
            .then(|| Self((metadata.dev(), metadata.ino())))
    }
}

#[cfg(not(unix))]
impl FileId {
    fn of(path: &Path) -> Option<Self> {
        // Opening anything else could wait for its other end.
        if !path.is_file() {
            return None;
        }
        same_file::Handle::from_path(path).ok().map(Self)
    }

    /// The file standard input is redirected from.
    fn of_stdin() -> Option<Self> {
        same_file::Handle::stdin().ok().map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::command::{Cli, Commands};
    use clap::Parser as _;

    fn out_dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harletty-collisions-{test}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Whether `export` is refused for `in.thd`, in `dir` like every path.
    fn refused(dir: &Path, export: &str, options: &[&str], segments: bool) -> bool {
        let input = dir.join("in.thd");
        let mut words = vec!["harletty".to_owned(), "decode".to_owned()];
        for option in options {
            words.push(match option.strip_prefix('@') {
                Some(name) => dir.join(name).to_str().unwrap().to_owned(),
                None => (*option).to_owned(),
            });
        }
        words.push(input.to_str().unwrap().to_owned());
        let cli = Cli::try_parse_from(words).unwrap();
        let Commands::Decode(args) = &cli.command else {
            unreachable!()
        };
        refuse_collisions(&dir.join(export), args, segments).is_err()
    }

    #[test]
    fn numbers_meet_the_digits_they_can_stand_for() {
        let meets = |a: &str, b: &str| {
            let (a, b) = (tokens(a), tokens(b));
            assert_eq!(meet(&a, &b), meet(&b, &a));
            meet(&a, &b)
        };
        assert!(meets("a_\0.wav", "a_120.wav"));
        assert!(meets("a_\0.wav", "a_1\0.wav"));
        assert!(meets("a_\0_\0.wav", "a_3_\0.wav"));
        assert!(!meets("a_\0.wav", "a_.wav"));
        assert!(!meets("a_\0.wav", "a_1b.wav"));
        assert!(!meets("a_\0.wav", "a_\0.caf"));
        assert!(!meets("a_\0.wav", "a_1_\0.wav"));
    }

    #[test]
    fn an_export_named_as_another_file_of_the_run_is_refused() {
        let dir = out_dir("names");
        let base = &["--output-path", "@out"][..];
        let pcm = &["--output-path", "@out", "--format", "pcm", "--presentation", "2"][..];
        let mono = &["--output-path", "@out", "--mono-prefix", "@ch"][..];
        let silent = &["--output-path", "@out", "--no-audio"][..];
        let conform = &["--output-path", "@out", "--bed-conform"][..];
        // Refused with segments, and without.
        for (export, options, with, without) in [
            ("in.thd", &[][..], true, true),
            ("./in.thd", &[][..], true, true),
            ("other.thd", &[][..], false, false),
            ("out.jsonl", base, false, false),
            ("out.atmos", base, true, true),
            ("out.atmos.metadata", base, true, true),
            ("out.atmos.metadata", &[][..], false, false),
            ("out.atmos.metadata", silent, true, true),
            ("out.atmos.audio", base, true, true),
            ("out.atmos.audio", silent, false, false),
            ("out.caf", base, true, true),
            ("out.pcm", base, false, false),
            ("out.pcm", pcm, true, true),
            ("out.tmp", conform, true, false),
            ("out.caf.tmp", base, false, true),
            ("ch_12.wav", mono, true, true),
            ("ch_12.wav.tmp", mono, false, true),
            ("ch.wav", mono, true, false), // its segment 3 is ch_3.wav
            ("out.caf", mono, false, false),
            // Files of later segments.
            ("out_80.atmos.metadata", base, true, false),
            ("out_80.atmos", base, true, false),
            ("out_80.caf", base, true, false),
            ("out_80.jsonl", base, false, false),
            ("ch_80_1.wav", mono, true, false),
            ("ch_80.wav", mono, true, true),
        ] {
            assert_eq!(refused(&dir, export, options, true), with, "{export} {options:?}");
            assert_eq!(
                refused(&dir, export, options, false),
                without,
                "{export} {options:?}, no segments"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mono_files_beside_a_nameless_output_are_covered() {
        let dir = out_dir("nameless");
        let options = ["--output-path", ".", "--mono-prefix", "@ch"];
        for segments in [true, false] {
            assert!(refused(&dir, "ch_0.wav", &options, segments));
            assert!(!refused(&dir, "ch.jsonl", &options, segments));
            assert!(!refused(&dir, "p.jsonl", &options[..2], segments));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The payloads of a later segment do not go over the input either.
    #[test]
    fn a_segment_of_the_export_named_as_the_input_is_refused() {
        let dir = out_dir("segment-input");
        let cli = Cli::try_parse_from([
            "harletty",
            "decode",
            dir.join("a_160.thd").to_str().unwrap(),
        ])
        .unwrap();
        let Commands::Decode(args) = &cli.command else {
            unreachable!()
        };
        assert!(refuse_collisions(&dir.join("a.thd"), args, true).is_err());
        assert!(refuse_collisions(&dir.join("a.thd"), args, false).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_export_that_is_another_file_by_a_hard_link_is_refused() {
        let dir = out_dir("hard-links");
        let base = &["--output-path", "@out"][..];
        for (file, link) in [
            ("in.thd", "input"),
            ("out.atmos", "header"),
            ("in.thd", "late_7.jsonl"), // a later segment
            ("p.jsonl", "p_80.jsonl"),  // over the start of the export
        ] {
            std::fs::write(dir.join(file), "old").unwrap();
            std::fs::hard_link(dir.join(file), dir.join(link)).unwrap();
        }
        std::fs::write(dir.join("free"), "old").unwrap();
        for (export, with, without) in [
            ("input", true, true),
            ("header", true, true),
            ("late.jsonl", true, false),
            ("p.jsonl", true, false),
            ("free", false, false),
        ] {
            assert_eq!(refused(&dir, export, base, true), with, "{export}");
            assert_eq!(refused(&dir, export, base, false), without, "{export}, no segments");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Symbolic links lead to the same file under another name, or will.
    #[cfg(unix)]
    #[test]
    fn an_export_linked_to_another_file_of_the_run_is_refused() {
        use std::os::unix::fs::symlink;
        let dir = out_dir("links");
        let base = &["--output-path", "@out"][..];
        std::fs::write(dir.join("in.thd"), "in").unwrap();
        symlink("in.thd", dir.join("soft")).unwrap();
        symlink("out.atmos.metadata", dir.join("dangling")).unwrap();
        symlink(&dir, dir.join("sub")).unwrap();
        // What a later segment would be written to.
        symlink("in.thd", dir.join("late_7.jsonl")).unwrap();
        symlink("free", dir.join("free-link")).unwrap();
        for (export, expected) in [
            ("soft", true),
            ("sub/in.thd", true),
            ("dangling", true),
            ("sub/out.caf", true),
            ("late.jsonl", true),
            ("free-link", false),
        ] {
            assert_eq!(refused(&dir, export, base, true), expected, "{export}");
        }

        // Segments that would go over the start of the export, or each other.
        symlink("q.jsonl", dir.join("q_80.jsonl")).unwrap();
        symlink("r_90.jsonl", dir.join("r_80.jsonl")).unwrap();
        std::fs::write(dir.join("s_80.jsonl"), "old").unwrap();
        std::fs::write(dir.join("s_90.jsonl"), "old").unwrap();
        for (export, expected) in [
            ("q.jsonl", true),
            ("r.jsonl", true),
            ("s.jsonl", false),
        ] {
            assert_eq!(refused(&dir, export, base, true), expected, "{export}");
            assert!(!refused(&dir, export, base, false), "{export}, no segments");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
