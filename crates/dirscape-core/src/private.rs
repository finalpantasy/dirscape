//! Owner-only file system helpers for Dirscape's own data (indexes, history, logs).
//!
//! On Unix the index and history hold a map of the whole disk, so they must not depend on the
//! process umask: directories are created `0700` and files `0600` explicitly. On Windows the
//! per-user data lives under the user's profile (already private) and the service directory
//! gets an explicit ACL from `dirscape-sys`, so these are plain create calls.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Create `dir` and any missing parents. Unix: every directory this call creates is `0700`,
/// and an already existing leaf that we may chmod is tightened to `0700` too.
pub fn create_dir_all(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let meta = std::fs::metadata(dir)?;
        if meta.is_dir() && meta.permissions().mode() & 0o077 != 0 {
            // Best effort: a directory we do not own (and cannot chmod) is left alone.
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// `OpenOptions` whose creation mode is `0600` on Unix (no effect elsewhere).
pub fn options() -> OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut o = OpenOptions::new();
        o.mode(0o600);
        o
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new()
    }
}

/// Create (or truncate) `path` for writing, `0600` on Unix.
pub fn create_file(path: &Path) -> io::Result<File> {
    options().write(true).create(true).truncate(true).open(path)
}

/// Create (or open) `path` for appending, `0600` on Unix.
pub fn append_file(path: &Path) -> io::Result<File> {
    options().append(true).create(true).open(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn dirs_and_files_ignore_a_loose_umask() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("a/b");
        create_dir_all(&d).unwrap();
        assert_eq!(mode(&d), 0o700);
        assert_eq!(mode(&t.path().join("a")), 0o700);
        let f = d.join("x.bin");
        drop(create_file(&f).unwrap());
        assert_eq!(mode(&f), 0o600);
        let g = d.join("log");
        drop(append_file(&g).unwrap());
        assert_eq!(mode(&g), 0o600);
    }

    #[test]
    fn existing_loose_leaf_is_tightened() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("idx");
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_dir_all(&d).unwrap();
        assert_eq!(mode(&d), 0o700);
    }
}
