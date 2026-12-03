//! Directory links used by Relocate ("leave a link so paths keep working").
//!
//! Windows: directory junction (no privilege needed, local volumes only). macOS/Linux: symlink.

use crate::{Result, SysError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkKind {
    Junction,
    Symlink,
}

/// The link kind `create_dir_link` creates on this OS.
pub const fn default_link_kind() -> LinkKind {
    if cfg!(windows) { LinkKind::Junction } else { LinkKind::Symlink }
}

/// Create `link` pointing at the existing directory `target` (absolute). `link` must not exist.
/// `SysError::Conflict(link)` if it does. Windows junction targets must be on a local volume.
pub fn create_dir_link(link: &Path, target: &Path) -> Result<LinkKind> {
    if std::fs::symlink_metadata(link).is_ok() {
        return Err(SysError::Conflict(link.to_path_buf()));
    }
    if !target.is_absolute() {
        return Err(SysError::Other(format!("link target {} is not absolute", target.display())));
    }
    match std::fs::metadata(target) {
        Ok(md) if md.is_dir() => {}
        Ok(_) => return Err(SysError::Other(format!("{} is not a directory", target.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(SysError::NotFound(target.to_path_buf()));
        }
        Err(e) => return Err(e.into()),
    }
    imp::create_dir_link(link, target)
}

/// If `path` is a junction or symlink, its kind and target; `None` for ordinary entries.
pub fn read_dir_link(path: &Path) -> Result<Option<(LinkKind, PathBuf)>> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => imp::read_dir_link(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(SysError::NotFound(path.to_path_buf())),
        Err(e) => Err(e.into()),
    }
}

/// Remove only the link, never the target's contents. `SysError::Unsupported` if `path` is not
/// a link (safety: this must never delete a real directory).
pub fn remove_dir_link(path: &Path) -> Result<()> {
    if read_dir_link(path)?.is_none() {
        return Err(SysError::Unsupported(format!("{} is not a link", path.display())));
    }
    imp::remove_dir_link(path)
}

// ---------------------------------------------------------------------------------------------
// Reparse buffers (pure, tested on every OS)
// ---------------------------------------------------------------------------------------------

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// Build the `REPARSE_DATA_BUFFER` of a directory junction. `substitute` is the NT path
/// (`\??\C:\dir`), `print` the display path (`C:\dir`). Errors when the names do not fit.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn build_junction_buffer(substitute: &str, print: &str) -> Result<Vec<u8>> {
    let sub: Vec<u16> = substitute.encode_utf16().collect();
    let prn: Vec<u16> = print.encode_utf16().collect();
    let sub_bytes = sub.len() * 2;
    let prn_bytes = prn.len() * 2;
    // Path buffer: substitute, NUL, print, NUL. Data length counts 8 bytes of offsets/lengths.
    let data_len = 8 + sub_bytes + 2 + prn_bytes + 2;
    if data_len > 16 * 1024 - 8 {
        return Err(SysError::Other("junction target path is too long".into()));
    }
    let mut out = Vec::with_capacity(8 + data_len);
    out.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    out.extend_from_slice(&(data_len as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // substitute offset
    out.extend_from_slice(&(sub_bytes as u16).to_le_bytes());
    out.extend_from_slice(&((sub_bytes + 2) as u16).to_le_bytes()); // print offset
    out.extend_from_slice(&(prn_bytes as u16).to_le_bytes());
    for u in &sub {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    for u in &prn {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

/// What a reparse buffer describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ParsedReparse {
    /// Junction or symlink with its (NT-prefix-stripped) target.
    Link(LinkKind, String),
    /// Some other reparse tag (cloud files, dedup, WOF...).
    Other(u32),
}

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn utf16_at(b: &[u8], at: usize, bytes: usize) -> Option<String> {
    let raw = b.get(at..at.checked_add(bytes)?)?;
    let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    Some(String::from_utf16_lossy(&units))
}

/// Parse a `REPARSE_DATA_BUFFER` as returned by `FSCTL_GET_REPARSE_POINT`. `None` if truncated.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_reparse_buffer(b: &[u8]) -> Option<ParsedReparse> {
    let tag = u32::from_le_bytes(b.get(0..4)?.try_into().ok()?);
    let (kind, path_start) = match tag {
        IO_REPARSE_TAG_MOUNT_POINT => (LinkKind::Junction, 16),
        IO_REPARSE_TAG_SYMLINK => (LinkKind::Symlink, 20),
        other => return Some(ParsedReparse::Other(other)),
    };
    let sub_off = u16_at(b, 8)?;
    let sub_len = u16_at(b, 10)?;
    let prn_off = u16_at(b, 12)?;
    let prn_len = u16_at(b, 14)?;
    let mut target = utf16_at(b, path_start + sub_off, sub_len)?;
    if target.is_empty() {
        target = utf16_at(b, path_start + prn_off, prn_len)?;
    }
    // `\??\C:\x` -> `C:\x`; `\??\Volume{..}\x` stays addressable as `\\?\Volume{..}\x`.
    if let Some(rest) = target.strip_prefix(r"\??\") {
        target = if rest.as_bytes().get(1) == Some(&b':') {
            rest.to_string()
        } else {
            format!(r"\\?\{rest}")
        };
    }
    Some(ParsedReparse::Link(kind, target))
}

// ---------------------------------------------------------------------------------------------
// Unix
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
mod imp {
    use super::*;

    pub fn create_dir_link(link: &Path, target: &Path) -> Result<LinkKind> {
        match std::os::unix::fs::symlink(target, link) {
            Ok(()) => Ok(LinkKind::Symlink),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(SysError::Conflict(link.to_path_buf()))
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn read_dir_link(path: &Path) -> Result<Option<(LinkKind, PathBuf)>> {
        let md = std::fs::symlink_metadata(path)?;
        if md.file_type().is_symlink() {
            Ok(Some((LinkKind::Symlink, std::fs::read_link(path)?)))
        } else {
            Ok(None)
        }
    }

    pub fn remove_dir_link(path: &Path) -> Result<()> {
        // unlink(2) on a symlink removes the link itself and never follows it.
        std::fs::remove_file(path)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{FSCTL_GET_REPARSE_POINT, FSCTL_SET_REPARSE_POINT};

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const DRIVE_REMOTE: u32 = 4;

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn open_reparse(path: &Path, write: bool) -> std::io::Result<OwnedHandle> {
        let access = if write { GENERIC_READ | GENERIC_WRITE } else { GENERIC_READ };
        let w = wide(path);
        // SAFETY: `w` is NUL-terminated; opening the reparse point itself, not its target.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `h` is a fresh, valid handle we own.
        Ok(unsafe { OwnedHandle::from_raw_handle(h) })
    }

    pub fn create_dir_link(link: &Path, target: &Path) -> Result<LinkKind> {
        // Canonical form resolves `..` and links in the target, giving `\\?\C:\...`.
        let canon = std::fs::canonicalize(target)?;
        let canon = canon.to_string_lossy().into_owned();
        let Some(plain) = canon.strip_prefix(r"\\?\") else {
            return Err(SysError::Unsupported(format!("cannot form a junction target from {canon}")));
        };
        if plain.starts_with("UNC\\") || plain.as_bytes().get(1) != Some(&b':') {
            return Err(SysError::Unsupported(
                "junctions cannot point at network shares or volume GUID paths; use a drive letter".into(),
            ));
        }
        let root: Vec<u16> = format!("{}\\", &plain[..2]).encode_utf16().chain(Some(0)).collect();
        // SAFETY: NUL-terminated root path.
        if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_REMOTE {
            return Err(SysError::Unsupported("a junction cannot point at a network drive".into()));
        }
        let buf = build_junction_buffer(&format!(r"\??\{plain}"), plain)?;

        std::fs::create_dir(link).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                SysError::Conflict(link.to_path_buf())
            } else {
                e.into()
            }
        })?;
        let result = (|| -> Result<()> {
            let h = open_reparse(link, true)?;
            let mut returned = 0u32;
            // SAFETY: `buf` is a complete REPARSE_DATA_BUFFER; the handle is valid.
            let ok = unsafe {
                DeviceIoControl(
                    h.as_raw_handle(),
                    FSCTL_SET_REPARSE_POINT,
                    buf.as_ptr().cast(),
                    buf.len() as u32,
                    null_mut(),
                    0,
                    &mut returned,
                    null_mut(),
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        })();
        if let Err(e) = result {
            // Undo the empty directory we just made so a failed link leaves nothing behind.
            let _ = std::fs::remove_dir(link);
            return Err(e);
        }
        Ok(LinkKind::Junction)
    }

    pub fn read_dir_link(path: &Path) -> Result<Option<(LinkKind, PathBuf)>> {
        let md = std::fs::symlink_metadata(path)?;
        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return Ok(None);
        }
        let h = open_reparse(path, false)?;
        let mut buf = vec![0u8; 16 * 1024];
        let mut returned = 0u32;
        // SAFETY: `buf` is writable for its whole length.
        let ok = unsafe {
            DeviceIoControl(
                h.as_raw_handle(),
                FSCTL_GET_REPARSE_POINT,
                null(),
                0,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        buf.truncate(returned as usize);
        Ok(match parse_reparse_buffer(&buf) {
            Some(ParsedReparse::Link(kind, target)) => Some((kind, PathBuf::from(target))),
            _ => None,
        })
    }

    pub fn remove_dir_link(path: &Path) -> Result<()> {
        // RemoveDirectory on a junction or directory symlink deletes the reparse point only. A
        // file symlink needs DeleteFile.
        let md = std::fs::symlink_metadata(path)?;
        let is_dir_link = md.file_attributes() & 0x10 != 0;
        if is_dir_link {
            std::fs::remove_dir(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junction_buffer_round_trips() {
        let b = build_junction_buffer(r"\??\C:\data\cold", r"C:\data\cold").unwrap();
        assert_eq!(&b[0..4], &IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        let data_len = u16::from_le_bytes([b[4], b[5]]) as usize;
        assert_eq!(b.len(), 8 + data_len);
        assert_eq!(
            parse_reparse_buffer(&b),
            Some(ParsedReparse::Link(LinkKind::Junction, r"C:\data\cold".into()))
        );
    }

    #[test]
    fn volume_guid_target_stays_addressable() {
        let b = build_junction_buffer(r"\??\Volume{1234}\x", r"\\?\Volume{1234}\x").unwrap();
        assert_eq!(
            parse_reparse_buffer(&b),
            Some(ParsedReparse::Link(LinkKind::Junction, r"\\?\Volume{1234}\x".into()))
        );
    }

    #[test]
    fn symlink_buffer_is_parsed() {
        // tag, len, reserved, sub off/len, print off/len, flags, then names.
        let sub: Vec<u8> = r"\??\D:\t".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let prn: Vec<u8> = r"D:\t".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let mut b = Vec::new();
        b.extend_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
        b.extend_from_slice(&((12 + sub.len() + prn.len()) as u16).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&(sub.len() as u16).to_le_bytes());
        b.extend_from_slice(&(sub.len() as u16).to_le_bytes());
        b.extend_from_slice(&(prn.len() as u16).to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&sub);
        b.extend_from_slice(&prn);
        assert_eq!(
            parse_reparse_buffer(&b),
            Some(ParsedReparse::Link(LinkKind::Symlink, r"D:\t".into()))
        );
    }

    #[test]
    fn foreign_and_truncated_buffers_do_not_panic() {
        let mut b = vec![0u8; 8];
        b[..4].copy_from_slice(&0x9000_001Au32.to_le_bytes()); // cloud-files style tag
        assert_eq!(parse_reparse_buffer(&b), Some(ParsedReparse::Other(0x9000_001A)));
        assert_eq!(parse_reparse_buffer(&[1, 2]), None);
        let mut m = build_junction_buffer(r"\??\C:\a", r"C:\a").unwrap();
        m.truncate(12);
        assert_eq!(parse_reparse_buffer(&m), None);
        // Offsets pointing outside the buffer.
        let mut evil = build_junction_buffer(r"\??\C:\a", r"C:\a").unwrap();
        evil[10] = 0xFF;
        evil[11] = 0xFF;
        assert_eq!(parse_reparse_buffer(&evil), None);
    }

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("a.txt"), b"data").unwrap();
        (dir, target)
    }

    #[test]
    fn create_read_and_remove_link() {
        let (dir, target) = fixture();
        let link = dir.path().join("alias");
        let kind = create_dir_link(&link, &target).unwrap();
        assert_eq!(kind, default_link_kind());
        // Paths resolve through the link.
        assert_eq!(std::fs::read(link.join("a.txt")).unwrap(), b"data");
        let (k, t) = read_dir_link(&link).unwrap().expect("is a link");
        assert_eq!(k, kind);
        assert_eq!(
            std::fs::canonicalize(&t).unwrap(),
            std::fs::canonicalize(&target).unwrap()
        );
        // The real directory is not a link.
        assert_eq!(read_dir_link(&target).unwrap(), None);
        remove_dir_link(&link).unwrap();
        assert!(std::fs::symlink_metadata(&link).is_err());
        // Target content untouched.
        assert_eq!(std::fs::read(target.join("a.txt")).unwrap(), b"data");
    }

    #[test]
    fn existing_link_path_is_a_conflict_and_missing_target_is_not_found() {
        let (dir, target) = fixture();
        let link = dir.path().join("alias");
        create_dir_link(&link, &target).unwrap();
        assert!(matches!(create_dir_link(&link, &target), Err(SysError::Conflict(_))));
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        assert!(matches!(create_dir_link(&other, &target), Err(SysError::Conflict(_))));
        let missing = dir.path().join("nope");
        assert!(matches!(
            create_dir_link(&dir.path().join("l2"), &missing),
            Err(SysError::NotFound(_))
        ));
        assert!(!dir.path().join("l2").exists());
        assert!(matches!(
            create_dir_link(&dir.path().join("l3"), Path::new("relative")),
            Err(SysError::Other(_))
        ));
        remove_dir_link(&link).unwrap();
    }

    #[test]
    fn remove_refuses_real_directories_and_files() {
        let (dir, target) = fixture();
        assert!(matches!(remove_dir_link(&target), Err(SysError::Unsupported(_))));
        assert_eq!(std::fs::read(target.join("a.txt")).unwrap(), b"data");
        let file = target.join("a.txt");
        assert!(matches!(remove_dir_link(&file), Err(SysError::Unsupported(_))));
        assert!(file.exists());
        assert!(matches!(
            remove_dir_link(&dir.path().join("missing")),
            Err(SysError::NotFound(_))
        ));
    }

    #[test]
    fn file_target_is_rejected() {
        let (dir, target) = fixture();
        let err = create_dir_link(&dir.path().join("l"), &target.join("a.txt")).unwrap_err();
        assert!(matches!(err, SysError::Other(_)), "{err:?}");
    }

    #[test]
    fn removing_a_link_chain_leaves_nested_targets() {
        let (dir, target) = fixture();
        let l1 = dir.path().join("l1");
        create_dir_link(&l1, &target).unwrap();
        // Link to a link: target canonicalizes to the real dir.
        let l2 = dir.path().join("l2");
        create_dir_link(&l2, &l1).unwrap();
        assert_eq!(std::fs::read(l2.join("a.txt")).unwrap(), b"data");
        remove_dir_link(&l2).unwrap();
        remove_dir_link(&l1).unwrap();
        assert_eq!(std::fs::read(target.join("a.txt")).unwrap(), b"data");
    }
}
