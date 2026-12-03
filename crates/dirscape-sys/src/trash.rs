//! Move to the OS trash, and restore from it (action log undo).
//!
//! * Windows: Recycle Bin via `IFileOperation` (`FOF_ALLOWUNDO`), no UI (`FOF_SILENT |
//!   FOF_NOCONFIRMATION | FOFX_RECYCLEONDELETE`). Location found by reading `$Recycle.Bin` `$I`
//!   records. Restore moves the `$R` item back.
//! * macOS: `NSFileManager trashItem:resultingItemURL:` (via `objc2` or a `osascript`-free
//!   Foundation call); restore moves the resulting URL back.
//! * Linux: freedesktop trash spec (`$XDG_DATA_HOME/Trash/{files,info}` or the per-volume
//!   `.Trash-<uid>`), writing the `.trashinfo`; restore reads it.
//!
//! The `trash` crate (5.4) was evaluated and not used: `delete` returns no receipt, and listing and
//! restoring exist only on Windows and freedesktop, never macOS, so undo could not work on all
//! three OSes.
//!
//! Always runs in the caller's (user's) process, never the service. Refuses to trash a path
//! that is a filesystem root.

use crate::{Result, SysError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(all(unix, not(target_os = "macos")))]
#[path = "trash/linux.rs"]
mod imp;
#[cfg(target_os = "macos")]
#[path = "trash/macos.rs"]
mod imp;
#[cfg(windows)]
#[path = "trash/windows.rs"]
mod imp;

pub(crate) mod formats;

/// What the action log stores to undo a trash. `token` is opaque to everyone but this crate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashReceipt {
    /// The path the item had before.
    pub original: PathBuf,
    /// Where it is now, when the OS tells us.
    pub location: Option<PathBuf>,
    /// OS-specific restore handle (Windows: `$R` path or recycle id; freedesktop: trash name).
    pub token: String,
    /// Size in bytes of the item when trashed (0 if unknown); informational.
    pub size: u64,
}

/// Move `path` (file or directory tree) to the trash. `SysError::NotFound` if it does not
/// exist; `AccessDenied` if the user cannot delete it. Never falls back to permanent delete.
pub fn trash(path: &Path) -> Result<TrashReceipt> {
    let abs = crate::util::absolute(path)?;
    if crate::util::is_filesystem_root(&abs) {
        return Err(SysError::Unsupported(format!(
            "refusing to trash the filesystem root {}",
            abs.display()
        )));
    }
    if std::fs::symlink_metadata(&abs).is_err() {
        return Err(SysError::NotFound(abs));
    }
    imp::trash(&abs)
}

/// Put a trashed item back at `receipt.original`. `SysError::Conflict(original)` if something
/// is there now (the caller decides; this function never overwrites). Returns the restored path.
pub fn restore(receipt: &TrashReceipt) -> Result<PathBuf> {
    if std::fs::symlink_metadata(&receipt.original).is_ok() {
        return Err(SysError::Conflict(receipt.original.clone()));
    }
    imp::restore(receipt)
}

/// Shared tail of every restore: create missing parents, then move without replacing.
pub(crate) fn move_back(location: &Path, original: &Path) -> Result<PathBuf> {
    if std::fs::symlink_metadata(location).is_err() {
        return Err(SysError::NotFound(location.to_path_buf()));
    }
    if let Some(parent) = original.parent() {
        std::fs::create_dir_all(parent).map_err(|e| crate::util::map_io(e, parent))?;
    }
    crate::util::rename_noreplace(location, original)?;
    Ok(original.to_path_buf())
}
