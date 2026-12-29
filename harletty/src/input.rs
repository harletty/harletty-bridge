// SPDX-License-Identifier: Apache-2.0
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use crate::file_id::FileId;
use anyhow::Result;

/// Unified input reader that handles both file and pipe input with buffered reading
pub struct InputReader {
    source: Source,
    is_pipe: bool,
    file_id: Option<FileId>,
}

/// Where the bytes come from.
enum Source {
    /// A regular file: it can be read again from its first byte, on the
    /// same handle.
    File(BufReader<File>),
    /// Anything read once: stdin, a named pipe, a device, or bytes already
    /// read replayed ahead of one of these.
    Stream(Box<dyn Read + Send>),
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Source::File(file) => file.read(buf),
            Source::Stream(stream) => stream.read(buf),
        }
    }
}

impl std::fmt::Debug for InputReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputReader")
            .field("is_pipe", &self.is_pipe)
            .field("can_rewind", &self.can_rewind())
            .finish_non_exhaustive()
    }
}

impl Read for InputReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.source.read(buf)
    }
}

impl InputReader {
    /// Create a new InputReader from a path
    /// Use "-" for stdin pipe input
    pub fn new<P: AsRef<Path>>(input_path: P) -> Result<Self> {
        let path_str = input_path.as_ref().to_string_lossy();
        let is_pipe = path_str == "-";

        // `Stdin` and not its lock, so the reader can move to the thread
        // that decodes; each read takes the lock, and what the shared buffer
        // holds stays in it between reads.
        let (source, file_id) = if is_pipe {
            (Source::Stream(Box::new(io::stdin())), FileId::of_stdin()?)
        } else {
            let file = File::open(input_path)?;
            let file_id = FileId::of_file(&file)?;
            let source = if file.metadata()?.is_file() {
                Source::File(BufReader::new(file))
            } else {
                Source::Stream(Box::new(BufReader::new(file)))
            };
            (source, file_id)
        };

        Ok(Self {
            source,
            is_pipe,
            file_id,
        })
    }

    /// A reader over `bytes`, as a file or as a pipe.
    #[cfg(test)]
    pub(crate) fn from_bytes(bytes: Vec<u8>, is_pipe: bool) -> Self {
        Self::from_reader(Box::new(Cursor::new(bytes)), is_pipe)
    }

    /// A reader over any `reader`, as a file or as a pipe.
    #[cfg(test)]
    pub(crate) fn from_reader(reader: Box<dyn Read + Send>, is_pipe: bool) -> Self {
        Self {
            source: Source::Stream(reader),
            is_pipe,
            file_id: None,
        }
    }

    /// Read a chunk of data into the provided buffer
    /// Returns the number of bytes read, 0 indicates EOF
    pub fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let bytes_read = self.source.read(buffer)?;
        Ok(bytes_read)
    }

    /// Check if this is pipe input
    pub fn is_pipe(&self) -> bool {
        self.is_pipe
    }

    /// The file or the pipe that is read, which nothing is to be written to.
    pub fn file_id(&self) -> Option<FileId> {
        self.file_id
    }

    /// Whether the input can be read again from its first byte: a regular
    /// file can; stdin, a named pipe or a device cannot.
    pub fn can_rewind(&self) -> bool {
        matches!(self.source, Source::File(_))
    }

    /// Back to the input's first byte, if it can be (see `can_rewind`), on
    /// the handle already open: whether it was.
    pub fn rewind(&mut self) -> io::Result<bool> {
        match &mut self.source {
            Source::File(file) => file.seek(SeekFrom::Start(0)).map(|_| true),
            Source::Stream(_) => Ok(false),
        }
    }

    /// The same input from its first byte again, once `read`, every byte
    /// read off it so far, was: a regular file is rewound, so it reads as
    /// one just opened; anything else gets `read` replayed ahead of the
    /// rest. Nothing is opened a second time, which a named pipe or a
    /// `/dev/fd` path would not survive.
    pub(crate) fn at_first_byte(mut self, read: Vec<u8>) -> io::Result<Self> {
        if self.rewind()? || read.is_empty() {
            return Ok(self);
        }
        let rest = std::mem::replace(&mut self.source, Source::Stream(Box::new(io::empty())));
        self.source = Source::Stream(Box::new(Cursor::new(read).chain(rest)));
        Ok(self)
    }

    /// Read all remaining data for non-streaming use cases
    /// Note: This should only be used for small files or when you need all data at once
    pub fn read_all(&mut self) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        self.source.read_to_end(&mut data)?;
        Ok(data)
    }

    /// Process data in chunks using a callback function
    /// The callback receives each chunk and should return Ok(true) to continue or Ok(false) to stop
    pub fn process_chunks<F>(&mut self, chunk_size: usize, mut callback: F) -> Result<()>
    where
        F: FnMut(&[u8]) -> Result<bool>,
    {
        let mut buffer = vec![0u8; chunk_size];

        loop {
            let bytes_read = self.read_chunk(&mut buffer)?;
            if bytes_read == 0 {
                break; // EOF
            }

            if !callback(&buffer[..bytes_read])? {
                break; // Callback requested stop
            }
        }

        Ok(())
    }
}
