//! Small helpers shared by several modules. Private to the crate.

use crate::{Result, SysError};
use std::io;
use std::path::{Path, PathBuf};

/// Map an I/O error to the typed errors callers match on.
pub(crate) fn map_io(e: io::Error, path: &Path) -> SysError {
    match e.kind() {
        io::ErrorKind::NotFound => SysError::NotFound(path.to_path_buf()),
        io::ErrorKind::PermissionDenied => SysError::AccessDenied(format!("{}: {e}", path.display())),
        io::ErrorKind::AlreadyExists => SysError::Conflict(path.to_path_buf()),
        _ => SysError::Io(e),
    }
}

/// `path` as an absolute path without touching the filesystem and without `\\?\` on Windows
/// (the shell APIs and `compact.exe` do not like it).
pub(crate) fn absolute(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path)?;
    #[cfg(windows)]
    {
        let s = abs.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            if rest.as_bytes().get(1) == Some(&b':') {
                return Ok(PathBuf::from(rest.to_string()));
            }
        }
    }
    Ok(abs)
}

/// True for `/`, `C:\`, a UNC share root: anything with no parent directory.
pub(crate) fn is_filesystem_root(abs: &Path) -> bool {
    abs.parent().is_none() || abs.file_name().is_none()
}

/// Rename `from` to `to` and fail instead of replacing an existing `to` (files or directories).
pub(crate) fn rename_noreplace(from: &Path, to: &Path) -> Result<()> {
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(SysError::Conflict(to.to_path_buf()));
    }
    imp::rename_noreplace(from, to).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => SysError::Conflict(to.to_path_buf()),
        io::ErrorKind::NotFound => SysError::NotFound(from.to_path_buf()),
        io::ErrorKind::PermissionDenied => {
            SysError::AccessDenied(format!("{}: {e}", from.display()))
        }
        io::ErrorKind::CrossesDevices => SysError::Unsupported(format!(
            "{} and {} are on different volumes",
            from.display(),
            to.display()
        )),
        _ => SysError::Io(e),
    })
}

/// Total bytes of regular files under `path` (the file's own size for a file). Stops and returns
/// `None` after `budget` directory entries so trashing a huge tree stays cheap.
pub(crate) fn tree_size(path: &Path, budget: usize) -> Option<u64> {
    let md = std::fs::symlink_metadata(path).ok()?;
    if !md.is_dir() {
        return Some(md.len());
    }
    let mut left = budget;
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = std::fs::read_dir(&dir).ok()?;
        for entry in rd.flatten() {
            left = left.checked_sub(1)?;
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    Some(total)
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
        let w = |p: &Path| p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<u16>>();
        let (f, t) = (w(from), w(to));
        // SAFETY: both are NUL-terminated; flags 0 means "do not replace an existing target".
        if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
        let c = |p: &Path| {
            CString::new(p.as_os_str().as_bytes())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
        };
        let (f, t) = (c(from)?, c(to)?);
        // SAFETY: both strings are NUL-terminated and outlive the call.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                f.as_ptr(),
                libc::AT_FDCWD,
                t.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            // Filesystem or kernel without RENAME_NOREPLACE: the caller already checked that the
            // target is absent, so a plain rename is the best available.
            Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::ENOTSUP) => std::fs::rename(from, to),
            Some(libc::EEXIST) | Some(libc::ENOTEMPTY) => Err(io::ErrorKind::AlreadyExists.into()),
            _ => Err(err),
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
        let c = |p: &Path| {
            CString::new(p.as_os_str().as_bytes())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
        };
        let (f, t) = (c(from)?, c(to)?);
        // SAFETY: both strings are NUL-terminated and outlive the call. RENAME_EXCL (0x4) makes
        // renamex_np fail with EEXIST instead of replacing the target.
        let rc = unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), 0x4) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOTSUP) | Some(libc::EINVAL) => std::fs::rename(from, to),
            Some(libc::EEXIST) | Some(libc::ENOTEMPTY) => Err(io::ErrorKind::AlreadyExists.into()),
            _ => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_are_detected() {
        #[cfg(windows)]
        {
            assert!(is_filesystem_root(Path::new(r"C:\")));
            assert!(!is_filesystem_root(Path::new(r"C:\x")));
        }
        #[cfg(unix)]
        {
            assert!(is_filesystem_root(Path::new("/")));
            assert!(!is_filesystem_root(Path::new("/x")));
        }
    }

    #[test]
    fn noreplace_never_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::write(&a, b"A").unwrap();
        std::fs::write(&b, b"B").unwrap();
        assert!(matches!(rename_noreplace(&a, &b), Err(SysError::Conflict(_))));
        assert_eq!(std::fs::read(&b).unwrap(), b"B");
        let c = d.path().join("c");
        rename_noreplace(&a, &c).unwrap();
        assert_eq!(std::fs::read(&c).unwrap(), b"A");
        assert!(matches!(rename_noreplace(&a, &d.path().join("z")), Err(SysError::NotFound(_))));
        // Directories too.
        let (d1, d2) = (d.path().join("d1"), d.path().join("d2"));
        std::fs::create_dir(&d1).unwrap();
        std::fs::create_dir(&d2).unwrap();
        assert!(matches!(rename_noreplace(&d1, &d2), Err(SysError::Conflict(_))));
    }

    #[test]
    fn tree_size_sums_and_respects_budget() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("s")).unwrap();
        std::fs::write(d.path().join("s/a"), [0u8; 10]).unwrap();
        std::fs::write(d.path().join("b"), [0u8; 5]).unwrap();
        assert_eq!(tree_size(d.path(), 100), Some(15));
        assert_eq!(tree_size(&d.path().join("b"), 0), Some(5));
        assert_eq!(tree_size(d.path(), 1), None);
    }
}
