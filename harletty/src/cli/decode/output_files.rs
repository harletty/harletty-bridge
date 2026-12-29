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
    /// For a decode of `input`, `-` being standard input.
    pub fn of_decode(input: &Path) -> Self {
        let input = if input.as_os_str() == "-" {
            FileId::of_stdin()
        } else {
            FileId::of(input)
        };
        Self(Rc::new(RefCell::new(Known {
            input,
            written: HashMap::new(),
        })))
    }

    /// Create the file at `path`, or empty the one there.
    pub fn create(&self, path: &Path, role: Role) -> Result<File> {
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        // No regular file (a pipe, a device) holds anything to lose.
        if let Some(id) = FileId::of_file(&file) {
            let mut known = self.0.borrow_mut();
            known.check(&id, path, role)?;
            file.set_len(0)?;
            let path = path.to_path_buf();
            known.written.insert(id, Written { path, role });
        }
        Ok(file)
    }

    /// Rename a file this decode created.
    pub fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        let mut known = self.0.borrow_mut();
        if let Some(id) = FileId::of(to) {
            known.check(&id, to, Role::Decode)?;
        }
        std::fs::rename(from, to)
            .with_context(|| format!("cannot rename {} to {}", from.display(), to.display()))?;
        if let Some(written) = FileId::of(to).and_then(|id| known.written.get_mut(&id)) {
            written.path = to.to_path_buf();
        }
        Ok(())
    }

    /// Remove a file this decode created.
    pub fn remove(&self, path: &Path) -> Result<()> {
        // The system may give its number to the next file created.
        if let Some(id) = FileId::of(path) {
            self.0.borrow_mut().written.remove(&id);
        }
        std::fs::remove_file(path).with_context(|| format!("cannot remove {}", path.display()))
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

/// Tells a regular file from any other, whatever name it is reached by.
#[derive(PartialEq, Eq, Hash)]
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

    fn of_file(file: &File) -> Option<Self> {
        Self::of_metadata(&file.metadata().ok()?)
    }

    /// The file standard input is redirected from.
    fn of_stdin() -> Option<Self> {
        use std::os::fd::AsFd;
        let stdin = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
        Self::of_file(&File::from(stdin))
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

    fn of_file(file: &File) -> Option<Self> {
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        same_file::Handle::from_file(file.try_clone().ok()?)
            .ok()
            .map(Self)
    }

    /// The file standard input is redirected from.
    fn of_stdin() -> Option<Self> {
        same_file::Handle::stdin().ok().map(Self)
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
            let files = OutputFiles::of_decode(&dir.join("in"));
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

    #[cfg(unix)]
    #[test]
    fn a_device_can_be_every_output() {
        let (_dir, files) = Dir::new("device");
        for role in [Role::Decode, Role::Payloads, Role::Decode] {
            files.create(Path::new("/dev/null"), role).unwrap();
        }
    }
}
