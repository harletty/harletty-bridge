// SPDX-License-Identifier: Apache-2.0
//! Telling one file from another, whatever names lead to it.

use std::fs::File;
use std::io;
use std::path::Path;

/// What tells a file, or a named pipe on Unix, from any other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileId {
    /// The device, or the volume on Windows.
    volume: u64,
    /// The inode, or the file index.
    index: u64,
    is_pipe: bool,
}

/// `None` is for what has nothing to be mistaken for: a device, a socket. A
/// file that cannot be told is an error, never `None`.
impl FileId {
    /// A file, and not a pipe: it keeps what is written to it.
    pub fn is_regular(&self) -> bool {
        !self.is_pipe
    }

    /// The file at `path`, `None` as well when there is none.
    pub fn of_path(path: &Path) -> io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(metadata) => Self::at(path, &metadata),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(unix)]
impl FileId {
    pub fn of_file(file: &File) -> io::Result<Option<Self>> {
        Ok(Self::of_metadata(&file.metadata()?))
    }

    /// What standard input is redirected from.
    pub fn of_stdin() -> io::Result<Option<Self>> {
        use std::os::fd::AsFd;
        Self::of_file(&File::from(io::stdin().as_fd().try_clone_to_owned()?))
    }

    fn at(_: &Path, metadata: &std::fs::Metadata) -> io::Result<Option<Self>> {
        Ok(Self::of_metadata(metadata))
    }

    fn of_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let is_pipe = metadata.file_type().is_fifo();
        (is_pipe || metadata.is_file()).then(|| Self {
            volume: metadata.dev(),
            index: metadata.ino(),
            is_pipe,
        })
    }
}

#[cfg(windows)]
impl FileId {
    pub fn of_file(file: &File) -> io::Result<Option<Self>> {
        Self::of_handle(file)
    }

    /// What standard input is redirected from.
    pub fn of_stdin() -> io::Result<Option<Self>> {
        Self::of_handle(io::stdin())
    }

    fn at(path: &Path, metadata: &std::fs::Metadata) -> io::Result<Option<Self>> {
        // Opening anything else could wait for its other end.
        if !metadata.is_file() {
            return Ok(None);
        }
        // An output may be writable and not readable: ask for no access to what
        // it holds, as `metadata` does.
        use std::os::windows::fs::OpenOptionsExt;
        Self::of_file(&File::options().access_mode(0).open(path)?)
    }

    fn of_handle(handle: impl winapi_util::AsHandleRef) -> io::Result<Option<Self>> {
        // Only a file on a disk has an index, and asking a pipe for it fails.
        if !winapi_util::file::typ(&handle)?.is_disk() {
            return Ok(None);
        }
        let information = winapi_util::file::information(&handle)?;
        Ok(Some(Self {
            volume: information.volume_serial_number(),
            index: information.file_index(),
            is_pipe: false,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_cannot_be_told_is_an_error() {
        let name = format!("harletty-file-id-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file");
        assert_eq!(FileId::of_path(&path).unwrap(), None, "there is none");
        let file = File::create(&path).unwrap();
        let id = FileId::of_path(&path).unwrap();
        assert!(id.is_some_and(|id| id.is_regular()));
        assert_eq!(FileId::of_file(&file).unwrap(), id);
        // Told all the same where its content cannot be read, here for its being
        // open and shared for nothing.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            drop(file);
            let mut alone = File::options();
            let _alone = alone.write(true).share_mode(0).open(&path).unwrap();
            File::open(&path).unwrap_err();
            assert_eq!(FileId::of_path(&path).unwrap(), id);
        }
        // Neither there nor missing: `path` is no directory.
        #[cfg(unix)]
        FileId::of_path(&path.join("below")).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
