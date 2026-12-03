//! Error type for dirscape-core and everything that returns core results.

use std::path::PathBuf;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Another process (or another handle in this process) holds the exclusive index lock.
    #[error("index is locked by another writer: {0}")]
    Locked(PathBuf),
    #[error("index file is corrupt: {0}")]
    Corrupt(String),
    #[error("index file format version {found} is not supported (this build reads {supported})")]
    UnsupportedVersion { found: u32, supported: u32 },
    #[error("operation cancelled")]
    Cancelled,
    #[error("invalid index construction: {0}")]
    Build(String),
    #[error("path is outside the indexed root: {0}")]
    OutsideRoot(PathBuf),
    #[error("not supported on this platform or filesystem: {0}")]
    Unsupported(String),
    #[error("{0}")]
    Other(String),
}

impl Error {
    pub fn other(msg: impl Into<String>) -> Self {
        Error::Other(msg.into())
    }
}
