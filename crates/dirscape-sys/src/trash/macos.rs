//! Finder trash through `NSFileManager trashItemAtURL:resultingItemURL:error:`.
//!
//! Foundation reports the URL the item has in the trash (`~/.Trash/<name>`, or
//! `/Volumes/<vol>/.Trashes/<uid>/<name>` on other volumes); that is the receipt's `location`.
//! Restore moves it back without replacing anything. The Finder's "Put Back" metadata is not
//! recreated: Dirscape's own action log is the undo source.
//!
//! Only compile-checked on non-macOS hosts; the pure parts are tested everywhere.

use super::TrashReceipt;
use crate::{Result, SysError};
use objc2_foundation::{NSFileManager, NSString, NSURL};
use std::path::{Path, PathBuf};

/// `NSFileNoSuchFileError`, `NSFileReadNoPermissionError`, `NSFileWriteNoPermissionError`
/// (Cocoa error domain codes).
const NS_FILE_NO_SUCH_FILE: isize = 4;
const NS_FILE_READ_NO_PERMISSION: isize = 257;
const NS_FILE_WRITE_NO_PERMISSION: isize = 513;
const NS_FEATURE_UNSUPPORTED: isize = 3328;

/// Map a Cocoa error code and message to our error type. Pure; unit-tested.
pub(super) fn map_cocoa_error(code: isize, message: &str, path: &Path) -> SysError {
    match code {
        NS_FILE_NO_SUCH_FILE => SysError::NotFound(path.to_path_buf()),
        NS_FILE_READ_NO_PERMISSION | NS_FILE_WRITE_NO_PERMISSION => {
            SysError::AccessDenied(format!("{}: {message}", path.display()))
        }
        NS_FEATURE_UNSUPPORTED => SysError::Unsupported(format!(
            "this volume has no trash ({}): {message}",
            path.display()
        )),
        _ => SysError::Other(format!("trashing {} failed ({code}): {message}", path.display())),
    }
}

pub fn trash(abs: &Path) -> Result<TrashReceipt> {
    let size = crate::util::tree_size(abs, 200_000).unwrap_or(0);
    let path_str = abs
        .to_str()
        .ok_or_else(|| SysError::Unsupported(format!("{} is not valid UTF-8", abs.display())))?;
    let ns_path = NSString::from_str(path_str);
    let url = NSURL::fileURLWithPath(&ns_path);
    let manager = NSFileManager::defaultManager();
    let mut resulting = None;
    let outcome = manager.trashItemAtURL_resultingItemURL_error(&url, Some(&mut resulting));
    if let Err(err) = outcome {
        let message = err.localizedDescription().to_string();
        return Err(map_cocoa_error(err.code(), &message, abs));
    }
    let location: Option<PathBuf> = resulting
        .and_then(|u: objc2::rc::Retained<NSURL>| u.path())
        .map(|p| PathBuf::from(p.to_string()));
    let token = location
        .as_ref()
        .and_then(|l| l.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(TrashReceipt { original: abs.to_path_buf(), location, token, size })
}

/// The trash locations an item can be restored from. Pure; unit-tested.
pub(super) fn looks_like_trash_path(p: &Path) -> bool {
    p.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s == ".Trash" || s == ".Trashes"
    })
}

pub fn restore(receipt: &TrashReceipt) -> Result<PathBuf> {
    let location = receipt
        .location
        .as_ref()
        .ok_or_else(|| SysError::NotFound(receipt.original.clone()))?;
    if !looks_like_trash_path(location) {
        return Err(SysError::Other(format!(
            "{} is not inside a trash folder; refusing to move it",
            location.display()
        )));
    }
    super::move_back(location, &receipt.original)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cocoa_errors_map() {
        let p = Path::new("/x/y");
        assert!(matches!(map_cocoa_error(4, "m", p), SysError::NotFound(_)));
        assert!(matches!(map_cocoa_error(513, "m", p), SysError::AccessDenied(_)));
        assert!(matches!(map_cocoa_error(3328, "m", p), SysError::Unsupported(_)));
        assert!(matches!(map_cocoa_error(1, "m", p), SysError::Other(_)));
    }

    #[test]
    fn trash_path_shape() {
        assert!(looks_like_trash_path(Path::new("/Users/u/.Trash/a")));
        assert!(looks_like_trash_path(Path::new("/Volumes/X/.Trashes/501/a")));
        assert!(!looks_like_trash_path(Path::new("/Users/u/Documents/a")));
    }

    #[test]
    fn trash_and_restore_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mac.txt");
        std::fs::write(&file, b"finder").unwrap();
        let r = crate::trash::trash(&file).unwrap();
        assert!(!file.exists());
        assert!(looks_like_trash_path(r.location.as_ref().unwrap()));
        crate::trash::restore(&r).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"finder");
    }
}
