//! Linux syscall shell: `statx` through rustix, statfs/statvfs through libc.

use crate::statconv::{StatFields, StatInfo};
use crate::translate::StatSource;
use dirscape_core::Entry;
use rustix::fd::AsFd;
use rustix::fs::{AtFlags, CWD, Statx, StatxFlags};
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub(crate) fn want() -> StatxFlags {
    StatxFlags::TYPE
        | StatxFlags::MODE
        | StatxFlags::NLINK
        | StatxFlags::INO
        | StatxFlags::SIZE
        | StatxFlags::BLOCKS
        | StatxFlags::MTIME
        | StatxFlags::BTIME
}

pub(crate) fn fields(s: &Statx) -> StatFields {
    StatFields {
        mask: s.stx_mask,
        mode: u32::from(s.stx_mode),
        nlink: s.stx_nlink,
        ino: s.stx_ino,
        dev_major: s.stx_dev_major,
        dev_minor: s.stx_dev_minor,
        size: s.stx_size,
        blocks: s.stx_blocks,
        mtime_sec: s.stx_mtime.tv_sec,
        mtime_nsec: s.stx_mtime.tv_nsec,
        btime_sec: s.stx_btime.tv_sec,
        btime_nsec: s.stx_btime.tv_nsec,
        attributes: s.stx_attributes.bits(),
        attributes_mask: s.stx_attributes_mask.bits(),
    }
}

/// `statx` of `name` relative to `dirfd`, never following a final symlink, never triggering
/// an automount, never forcing a network sync.
pub(crate) fn statx_at<Fd: AsFd>(dirfd: Fd, name: &std::ffi::CStr) -> io::Result<StatInfo> {
    let flags = AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT | AtFlags::STATX_DONT_SYNC;
    let s = rustix::fs::statx(dirfd, name, flags, want()).map_err(io::Error::from)?;
    Ok(fields(&s).to_info())
}

/// `statx` of an absolute path (lstat semantics unless `follow`).
pub(crate) fn statx_path(path: &Path, follow: bool) -> io::Result<StatInfo> {
    let mut flags = AtFlags::NO_AUTOMOUNT | AtFlags::STATX_DONT_SYNC;
    if !follow {
        flags |= AtFlags::SYMLINK_NOFOLLOW;
    }
    let s = rustix::fs::statx(CWD, path, flags, want()).map_err(io::Error::from)?;
    Ok(fields(&s).to_info())
}

/// lstat through statx, as a `StatSource` for the feeds.
pub(crate) struct LiveStat;
impl StatSource for LiveStat {
    fn stat(&self, path: &Path) -> Option<Entry> {
        statx_path(path, false).ok().map(|i| i.entry)
    }
}

pub(crate) fn cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

/// statfs `f_type` of an open descriptor.
pub(crate) fn fstatfs_magic(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: fd is a valid open descriptor borrowed for the call; `st` is a writable statfs.
    let r = unsafe { libc::fstatfs(fd.as_raw_fd(), st.as_mut_ptr()) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatfs returned 0, so the struct is initialized.
    let st = unsafe { st.assume_init() };
    Ok(st.f_type as u32)
}

/// statfs `f_type` of a path.
pub(crate) fn statfs_magic(path: &Path) -> io::Result<u32> {
    let c = cstring(path)?;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c` is a NUL-terminated path; `st` is a writable statfs.
    let r = unsafe { libc::statfs(c.as_ptr(), st.as_mut_ptr()) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statfs returned 0, so the struct is initialized.
    let st = unsafe { st.assume_init() };
    Ok(st.f_type as u32)
}

/// (total, available-to-user) bytes of the filesystem holding `path`.
pub(crate) fn space(path: &Path) -> io::Result<(u64, u64)> {
    let c = cstring(path)?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `c` is a NUL-terminated path; `st` is a writable statvfs.
    let r = unsafe { libc::statvfs(c.as_ptr(), st.as_mut_ptr()) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statvfs returned 0, so the struct is initialized.
    let st = unsafe { st.assume_init() };
    let frsize = st.f_frsize;
    Ok((st.f_blocks.saturating_mul(frsize), st.f_bavail.saturating_mul(frsize)))
}
