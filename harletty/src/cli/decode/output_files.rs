// SPDX-License-Identifier: Apache-2.0
//! Every file a decode writes is created, renamed and removed here, so that
//! none of them is the input or takes the place of another.
//!
//! Creating a file empties what its path leads to. The file is therefore
//! opened as it is first, and only emptied once it is known to be neither the
//! input nor something this decode wrote. Files are told apart by what they
//! are and not by name, which covers links, a directory reached by two paths
//! and file systems that ignore case, without having to know ahead what a
//! decode will write.

use crate::file_id::FileId;
use crate::input::InputReader;
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The files of one decode. Clones share them.
#[derive(Clone, Default)]
pub struct OutputFiles(Rc<RefCell<Known>>);

#[derive(Default)]
struct Known {
    input: Option<FileId>,
    written: HashMap<FileId, Written>,
}

struct Written {
    path: PathBuf,
    role: Role,
}

/// What a file is written for. An output can start its own file over, not that
/// of the other role, even where both were given the same name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The audio, and the master set beside it.
    Decode,
    /// The object-metadata payloads.
    Payloads,
}

impl OutputFiles {
    pub fn of_decode(input: &InputReader) -> Self {
        Self(Rc::new(RefCell::new(Known {
            input: input.file_id(),
            written: HashMap::new(),
        })))
    }

    /// Create the file at `path`, or empty the one there.
    pub fn create(&self, path: &Path, role: Role) -> Result<File> {
        let cannot = || format!("cannot create {}", path.display());
        // Checked by its path first: opening a named pipe waits for a reader,
        // which this decode was itself where the pipe is its input.
        if let Some(id) = FileId::of_path(path).with_context(cannot)? {
            self.0.borrow().check(&id, path, role)?;
        }
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(cannot)?;
        if let Some(id) = FileId::of_file(&file).with_context(cannot)? {
            let mut known = self.0.borrow_mut();
            known.check(&id, path, role)?;
            if id.is_regular() {
                file.set_len(0).with_context(cannot)?;
            }
            let path = path.to_path_buf();
            known.written.insert(id, Written { path, role });
        }
        Ok(file)
    }

    /// Rename a file this decode created.
    pub fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        let cannot = || format!("cannot rename {} to {}", from.display(), to.display());
        let mut known = self.0.borrow_mut();
        if let Some(id) = FileId::of_path(to).with_context(cannot)? {
            known.check(&id, to, Role::Decode)?;
        }
        let id = FileId::of_path(from).with_context(cannot)?;
        std::fs::rename(from, to).with_context(cannot)?;
        if let Some(written) = id.and_then(|id| known.written.get_mut(&id)) {
            written.path = to.to_path_buf();
        }
        Ok(())
    }

    /// Remove a file this decode created.
    pub fn remove(&self, path: &Path) -> Result<()> {
        let cannot = || format!("cannot remove {}", path.display());
        let id = FileId::of_path(path).with_context(cannot)?;
        std::fs::remove_file(path).with_context(cannot)?;
        // The system may give its number to the next file created.
        if let Some(id) = id {
            self.0.borrow_mut().written.remove(&id);
        }
        Ok(())
    }
}

impl Known {
    /// An error when the file `id`, about to be written as `path`, holds
    /// something this decode reads or has written.
    fn check(&self, id: &FileId, path: &Path, role: Role) -> Result<()> {
        anyhow::ensure!(
            self.input.as_ref() != Some(id),
            "{} would overwrite the input",
            path.display()
        );
        if let Some(other) = self.written.get(id) {
            let same_name = other.path == path;
            anyhow::ensure!(
                same_name && other.role == role,
                "{} would overwrite another output{}",
                path.display(),
                if same_name {
                    " of that name".to_owned()
                } else {
                    format!(", {}", other.path.display())
                }
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct Dir(PathBuf);

    impl Dir {
        /// A directory with an input in it, and the files of its decode.
        fn new(test: &str) -> (Self, OutputFiles) {
            let name = format!("harletty-output-files-{test}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("in"), "the input").unwrap();
            let files = OutputFiles::of_decode(&InputReader::new(dir.join("in")).unwrap());
            (Self(dir), files)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.path(name)).unwrap()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[track_caller]
    fn refused<T>(result: Result<T>, message: &str) {
        let error = result.err().expect("refused").to_string();
        assert!(error.contains(message), "{error}");
    }

    #[test]
    fn the_input_is_never_emptied() {
        let (dir, files) = Dir::new("input");
        std::fs::hard_link(dir.path("in"), dir.path("hard")).unwrap();
        std::fs::create_dir(dir.path("sub")).unwrap();
        for role in [Role::Decode, Role::Payloads] {
            for name in ["in", "sub/../in", "hard"] {
                refused(files.create(&dir.path(name), role), "overwrite the input");
            }
        }
        files.create(&dir.path("out"), Role::Decode).unwrap();
        refused(
            files.rename(&dir.path("out"), &dir.path("in")),
            "overwrite the input",
        );
        assert_eq!(dir.read("in"), "the input");
    }

    #[test]
    fn an_output_does_not_take_the_place_of_another() {
        let (dir, files) = Dir::new("outputs");
        let mut audio = files.create(&dir.path("audio"), Role::Decode).unwrap();
        audio.write_all(b"audio").unwrap();
        // The same name for both, and another name for the same file.
        std::fs::hard_link(dir.path("audio"), dir.path("link")).unwrap();
        for (name, role) in [
            ("audio", Role::Payloads),
            ("link", Role::Payloads),
            ("link", Role::Decode),
        ] {
            refused(
                files.create(&dir.path(name), role),
                "overwrite another output",
            );
        }
        files.create(&dir.path("payloads"), Role::Payloads).unwrap();
        refused(
            files.rename(&dir.path("audio"), &dir.path("payloads")),
            "overwrite another output",
        );
        assert_eq!(dir.read("audio"), "audio");
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_are_followed_to_files_there_or_to_come() {
        use std::os::unix::fs::symlink;
        let (dir, files) = Dir::new("links");
        symlink("in", dir.path("to-input")).unwrap();
        symlink("later", dir.path("dangling")).unwrap();
        refused(
            files.create(&dir.path("to-input"), Role::Decode),
            "overwrite the input",
        );
        files.create(&dir.path("dangling"), Role::Payloads).unwrap();
        refused(
            files.create(&dir.path("later"), Role::Decode),
            "overwrite another output",
        );
    }

    #[test]
    fn a_file_of_an_earlier_decode_is_emptied() {
        let (dir, files) = Dir::new("earlier");
        std::fs::write(dir.path("out"), "from an earlier decode").unwrap();
        files.create(&dir.path("out"), Role::Decode).unwrap();
        assert_eq!(dir.read("out"), "");
        // An output starts over what it wrote itself.
        files.create(&dir.path("out"), Role::Decode).unwrap();
    }

    /// A file moved aside leaves its name, and one removed its number, to the
    /// next.
    #[test]
    fn names_and_numbers_can_be_used_again() {
        let (dir, files) = Dir::new("again");
        let [out, aside] = ["out", "out.tmp"].map(|name| dir.path(name));
        for _ in 0..20 {
            files.create(&out, Role::Decode).unwrap();
            files.rename(&out, &aside).unwrap();
            files.create(&out, Role::Decode).unwrap();
            files.remove(&aside).unwrap();
            files.create(&dir.path("other"), Role::Payloads).unwrap();
            files.remove(&dir.path("other")).unwrap();
            files.remove(&out).unwrap();
        }
        assert!(files.0.borrow().written.is_empty());
    }

    /// Opening a pipe for writing waits for a reader, which is there when it is
    /// the input, or feeds two outputs mixed to one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_named_pipe_is_not_written_over() {
        let (dir, _) = Dir::new("pipe");
        let pipe = dir.path("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        // Both ends, so that nothing waits.
        let open = || File::options().read(true).write(true).open(&pipe).unwrap();
        let ends = open();
        std::os::unix::fs::symlink("pipe", dir.path("link")).unwrap();

        let input = InputReader::new(&pipe).unwrap();
        let files = OutputFiles::of_decode(&input);
        // Read to its end and closed: nothing reads the pipe any more.
        drop((input, ends));
        refused(
            files.create(&dir.path("link"), Role::Payloads),
            "overwrite the input",
        );
        let files = OutputFiles::default();
        let ends = open();
        files.create(&pipe, Role::Payloads).unwrap();
        drop(ends);
        refused(
            files.create(&dir.path("link"), Role::Decode),
            "overwrite another output",
        );
    }

    /// What cannot be compared is not taken for a file that may be written.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_told_stops_the_decode() {
        let (dir, files) = Dir::new("untold");
        files.create(&dir.path("out"), Role::Decode).unwrap();
        // `in` is no directory.
        refused(
            files.rename(&dir.path("out"), &dir.path("in/below")),
            "cannot rename",
        );
        assert_eq!(dir.read("out"), "");
    }

    #[cfg(unix)]
    #[test]
    fn a_device_can_be_every_output() {
        let (_dir, files) = Dir::new("device");
        for role in [Role::Decode, Role::Payloads, Role::Decode] {
            files.create(Path::new("/dev/null"), role).unwrap();
        }
    }
}
