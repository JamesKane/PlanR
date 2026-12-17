//! Block device abstraction and error type for `lib/gefs`.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::format::BLKSZ;

/// Errors returned by the `gefs` storage engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GefsError {
    Io,
    BadVersion,
    Corrupt(String),
    DiskTooSmall,
    NoSpace,
    NotFound,
    AlreadyExists,
    ReadOnly,
    InvalidArg(String),
}

impl fmt::Display for GefsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io => f.write_str("gefs i/o error"),
            Self::BadVersion => f.write_str("unsupported gefs version"),
            Self::Corrupt(msg) => write!(f, "corrupt gefs: {msg}"),
            Self::DiskTooSmall => f.write_str("disk too small for gefs"),
            Self::NoSpace => f.write_str("file system full"),
            Self::NotFound => f.write_str("file does not exist"),
            Self::AlreadyExists => f.write_str("file already exists"),
            Self::ReadOnly => f.write_str("read-only file system"),
            Self::InvalidArg(msg) => f.write_str(msg),
        }
    }
}

/// 16 KiB block I/O backend for `gefs`.
pub trait BlockIo {
    /// Total byte size of the backing partition or file.
    fn len(&self) -> u64;

    /// Returns `true` when the backing device has zero length.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reads one 16 KiB block at byte offset `addr` (must be `BLKSZ`-aligned).
    fn read_block(&mut self, addr: u64, buf: &mut [u8; BLKSZ]) -> Result<(), GefsError>;

    /// Writes one 16 KiB block at byte offset `addr` (must be `BLKSZ`-aligned).
    fn write_block(&mut self, addr: u64, buf: &[u8; BLKSZ]) -> Result<(), GefsError>;

    /// Flushes device write caches to durable media.
    fn flush(&mut self) -> Result<(), GefsError> {
        Ok(())
    }
}

/// In-memory [`BlockIo`] for host tests, fuzzing, and `xtask` image generation.
#[derive(Debug, Clone)]
pub struct MemBlockIo {
    pub data: Vec<u8>,
}

impl MemBlockIo {
    #[must_use]
    pub fn new(bytes: usize) -> Self {
        Self { data: vec![0u8; bytes] }
    }

    #[must_use]
    pub fn from_vec(data: Vec<u8>) -> Self {
        Self { data }
    }
}

impl BlockIo for MemBlockIo {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_block(&mut self, addr: u64, buf: &mut [u8; BLKSZ]) -> Result<(), GefsError> {
        let off = usize::try_from(addr).map_err(|_| GefsError::Io)?;
        let end = off.checked_add(BLKSZ).ok_or(GefsError::Io)?;
        if end > self.data.len() {
            return Err(GefsError::Io);
        }
        buf.copy_from_slice(&self.data[off..end]);
        Ok(())
    }

    fn write_block(&mut self, addr: u64, buf: &[u8; BLKSZ]) -> Result<(), GefsError> {
        let off = usize::try_from(addr).map_err(|_| GefsError::Io)?;
        let end = off.checked_add(BLKSZ).ok_or(GefsError::Io)?;
        if end > self.data.len() {
            return Err(GefsError::Io);
        }
        self.data[off..end].copy_from_slice(buf);
        Ok(())
    }
}
