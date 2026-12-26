//! Bounded random-access reads over a single open file handle.

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const CHUNK: usize = 1 << 16;

#[derive(Debug, Clone)]
pub struct FileError(pub String);

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FileError {}

impl From<std::io::Error> for FileError {
    fn from(err: std::io::Error) -> Self {
        Self(err.to_string())
    }
}

pub struct FileWindow {
    file: File,
    pub size: u64,
}

impl FileWindow {
    pub fn open(path: &Path) -> Result<Self, FileError> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        Ok(Self { file, size })
    }

    /// Reads up to `length` bytes at `offset`; short reads are not an error.
    pub fn read_at(&mut self, offset: u64, length: usize) -> Result<Vec<u8>, FileError> {
        if length == 0 || offset >= self.size {
            return Ok(Vec::new());
        }
        let avail = (self.size - offset).min(length as u64) as usize;
        self.file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; avail];
        let mut filled = 0;
        while filled < avail {
            let n = self.file.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        buf.truncate(filled);
        Ok(buf)
    }

    /// Chunked literal search returning the absolute offset if found in `[start, stop)`.
    pub fn find(
        &mut self,
        needle: &[u8],
        start: u64,
        stop: Option<u64>,
    ) -> Result<Option<u64>, FileError> {
        if needle.is_empty() {
            return Ok(None);
        }
        let stop = stop.map_or(self.size, |s| s.min(self.size));
        let overlap = needle.len() - 1;
        let mut pos = start;
        while pos < stop {
            let span = (stop - pos).min(CHUNK as u64) as usize;
            let block = self.read_at(pos, span.saturating_add(overlap))?;
            if block.is_empty() {
                return Ok(None);
            }
            if let Some(hit) = find_bytes(&block, needle) {
                let abs_end = pos + hit as u64 + needle.len() as u64;
                if abs_end <= stop {
                    return Ok(Some(pos + hit as u64));
                }
            }
            if block.len() <= overlap {
                return Ok(None);
            }
            pos += (block.len() - overlap) as u64;
        }
        Ok(None)
    }
}

pub fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}
