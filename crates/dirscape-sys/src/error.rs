use std::path::PathBuf;

pub type Result<T, E = SysError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum SysError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The operation does not exist on this OS or filesystem.
    #[error("not supported here: {0}")]
    Unsupported(String),
    /// Needs administrator/root rights that this process does not have.
    #[error("administrator or root rights required: {0}")]
    NotElevated(String),
    #[error("access denied: {0}")]
    AccessDenied(String),
    /// Restore target already exists, or similar name clash.
    #[error("already exists: {0}")]
    Conflict(PathBuf),
    #[error("not found: {0}")]
    NotFound(PathBuf),
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Other(String),
}

impl From<dirscape_core::Error> for SysError {
    fn from(e: dirscape_core::Error) -> Self {
        match e {
            dirscape_core::Error::Io(io) => SysError::Io(io),
            dirscape_core::Error::Cancelled => SysError::Cancelled,
            other => SysError::Other(other.to_string()),
        }
    }
}
