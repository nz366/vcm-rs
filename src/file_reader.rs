//! Seekable byte sources used by the demuxer.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

/// A seekable source of media bytes. Implement this to read media from custom
/// storage (memory, an archive, a network cache, and so on).
pub trait FileReader: Send {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize>;
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64>;

    /// Returns the source length while preserving its current position.
    fn size(&mut self) -> io::Result<u64> {
        let current = self.seek(SeekFrom::Current(0))?;
        let end = self.seek(SeekFrom::End(0))?;
        self.seek(SeekFrom::Start(current))?;
        Ok(end)
    }
}

/// The standard local-file reader used by the path-based APIs.
pub struct DefaultFileReader(File);

impl DefaultFileReader {
    pub fn open(path: impl AsRef<std::path::Path>) -> io::Result<Self> {
        File::open(path).map(Self)
    }
}

impl FileReader for DefaultFileReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }

    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.0.seek(position)
    }
}
