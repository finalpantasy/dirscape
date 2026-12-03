//! The real machine, behind one set of constructors, so callers do not need `cfg` blocks.
//!
//! - [`reader`] returns the read-only side only ([`DiskInventory`] + [`DiskHealth`] +
//!   [`RaidStatus`]). The MCP server and the UI use this and nothing else: no operation can be
//!   planned or run through it.
//! - [`manager`] returns the full [`DiskManager`] (plan, then execute with a typed confirmation).
//!   Only the interactive CLI calls it.

use std::path::PathBuf;

use crate::error::Result;
use crate::traits::{DiskHealth, DiskInventory, DiskManager, RaidStatus};

/// Everything a read-only caller needs, in one object.
pub trait Reader: DiskInventory + DiskHealth + RaidStatus {}

impl<T: DiskInventory + DiskHealth + RaidStatus> Reader for T {}

/// Read-only access to this machine's disks.
pub fn reader() -> Box<dyn Reader> {
    #[cfg(target_os = "windows")]
    {
        Box::new(crate::windows::WindowsBackend::new())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(crate::linux::LinuxInventory::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(crate::macos::MacInventory::new())
    }
}

/// The disk manager for this machine. `data_dir` is the Dirscape data directory (the disk that
/// holds it is never touched); `log_path` is the JSON-lines action log.
pub fn manager(data_dir: impl Into<PathBuf>, log_path: impl Into<PathBuf>) -> Result<DiskManager> {
    #[cfg(target_os = "windows")]
    {
        crate::windows::manager(data_dir, crate::actionlog::ActionLog::new(log_path))
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::manager(data_dir, log_path)
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::manager(data_dir, log_path)
    }
}
