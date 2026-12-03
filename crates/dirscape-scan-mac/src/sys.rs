//! macOS system calls: `getattrlistbulk` directory reads, `lstat` conversion, `statfs`,
//! `pathconf` and the volume name.

use crate::attrbuf::{
    ATTR_BIT_MAP_COUNT, ATTR_VOL_INFO, ATTR_VOL_NAME, BulkRec, Converted, REQ_COMMON, REQ_DIR,
    REQ_FILE, VDIR, VLNK, VREG, convert, parse_bulk, parse_volume_name,
};
use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const BULK_BUF: usize = 256 * 1024;

thread_local! {
    // u64 storage keeps the buffer 8-byte aligned (the parser reads unaligned anyway).
    static BULKBUF: RefCell<Vec<u64>> = RefCell::new(vec![0u64; BULK_BUF / 8]);
}

pub(crate) fn cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

/// Read every entry of directory `path` with `getattrlistbulk`. `each` gets the converted
/// entries; records that could not be decoded are passed as `Err(message)`.
pub(crate) fn read_bulk(
    path: &Path,
    each: &mut dyn FnMut(Result<Converted, String>),
) -> io::Result<()> {
    let c = cstring(path)?;
    // SAFETY: NUL-terminated path; the result is checked before use.
    let raw = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh descriptor owned exclusively here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: attrlist is plain old data; all-zero is a valid value.
    let mut al: libc::attrlist = unsafe { std::mem::zeroed() };
    al.bitmapcount = ATTR_BIT_MAP_COUNT;
    al.commonattr = REQ_COMMON;
    al.dirattr = REQ_DIR;
    al.fileattr = REQ_FILE;
    BULKBUF.with(|buf| {
        let mut buf = buf.borrow_mut();
        let len = buf.len() * 8;
        loop {
            // SAFETY: `al` is a valid attrlist; the buffer has `len` writable bytes; the fd is
            // an open directory.
            let n = unsafe {
                libc::getattrlistbulk(
                    fd.as_raw_fd(),
                    (&mut al as *mut libc::attrlist).cast(),
                    buf.as_mut_ptr().cast(),
                    len,
                    0,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Ok(());
            }
            // SAFETY: the u64 buffer is `len` initialized bytes; viewing it as bytes is sound.
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), len) };
            for r in parse_bulk(bytes, n as usize) {
                each(r.map(|rec| convert(&rec)).map_err(|e| e.0));
            }
        }
    })
}

/// Children of a directory (records that fail to decode are skipped).
pub(crate) fn list_conv(path: &Path) -> Option<Vec<Converted>> {
    let mut v = Vec::new();
    read_bulk(path, &mut |r| {
        if let Ok(c) = r {
            v.push(c);
        }
    })
    .ok()?;
    Some(v)
}

fn meta_conv(path: &Path, m: &std::fs::Metadata) -> Converted {
    let ft = m.file_type();
    let objtype = if ft.is_dir() {
        VDIR
    } else if ft.is_symlink() {
        VLNK
    } else if ft.is_file() {
        VREG
    } else {
        0 // fifo, socket, device: sized like a file, never descended
    };
    let rec = BulkRec {
        name: path.file_name().map(|n| n.as_bytes().to_vec()).unwrap_or_default(),
        devid: Some(m.st_dev() as i32),
        objtype: Some(objtype),
        crtime: Some((m.st_birthtime(), m.st_birthtime_nsec())),
        modtime: Some((m.st_mtime(), m.st_mtime_nsec())),
        flags: Some(m.st_flags()),
        fileid: Some(m.st_ino()),
        linkcount: Some(u32::try_from(m.st_nlink()).unwrap_or(u32::MAX)),
        alloc: Some(m.st_blocks().saturating_mul(512)),
        datalength: Some(m.st_size()),
        ..BulkRec::default()
    };
    convert(&rec)
}

/// `lstat` in the scanner's conversion (no mount status: callers compare devices).
pub(crate) fn lstat_conv(path: &Path) -> Option<Converted> {
    std::fs::symlink_metadata(path).ok().map(|m| meta_conv(path, &m))
}

/// `stat` (follows a symlinked root once).
pub(crate) fn stat_follow(path: &Path) -> io::Result<Converted> {
    std::fs::metadata(path).map(|m| meta_conv(path, &m))
}

/// `statfs`: (type name, mount point, total bytes, available bytes).
pub(crate) fn statfs_info(path: &Path) -> Option<(String, PathBuf, u64, u64)> {
    let c = cstring(path).ok()?;
    // SAFETY: statfs is plain old data; all-zero is valid; the call fills it.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: NUL-terminated path, valid out pointer.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let field = |a: &[libc::c_char]| -> Vec<u8> {
        a.iter().take_while(|&&ch| ch != 0).map(|&ch| ch as u8).collect()
    };
    let ty = String::from_utf8_lossy(&field(&st.f_fstypename)).into_owned();
    let mnt = PathBuf::from(std::ffi::OsStr::from_bytes(&field(&st.f_mntonname)));
    let bs = u64::from(st.f_bsize);
    Some((ty, mnt, st.f_blocks.saturating_mul(bs), st.f_bavail.saturating_mul(bs)))
}

/// `pathconf(_PC_CASE_SENSITIVE)`: `Some(true)` case-sensitive, `None` unknown.
pub(crate) fn case_sensitive(path: &Path) -> Option<bool> {
    let c = cstring(path).ok()?;
    // SAFETY: NUL-terminated path.
    let r = unsafe { libc::pathconf(c.as_ptr(), libc::_PC_CASE_SENSITIVE) };
    match r {
        0 => Some(false),
        r if r > 0 => Some(true),
        _ => None,
    }
}

/// Volume name of the volume mounted at `mount` (`getattrlist(ATTR_VOL_NAME)`).
pub(crate) fn volume_name(mount: &Path) -> Option<String> {
    let c = cstring(mount).ok()?;
    // SAFETY: attrlist is plain old data; all-zero is a valid value.
    let mut al: libc::attrlist = unsafe { std::mem::zeroed() };
    al.bitmapcount = ATTR_BIT_MAP_COUNT;
    al.volattr = ATTR_VOL_INFO | ATTR_VOL_NAME;
    let mut buf = vec![0u8; 4 + 8 + 1024];
    // SAFETY: valid attrlist, buffer of `buf.len()` writable bytes, NUL-terminated path.
    let r = unsafe {
        libc::getattrlist(
            c.as_ptr(),
            (&mut al as *mut libc::attrlist).cast(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
        )
    };
    if r != 0 {
        return None;
    }
    parse_volume_name(&buf).filter(|s| !s.is_empty())
}

/// Effective user is root.
pub(crate) fn is_root() -> bool {
    // SAFETY: no arguments, cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Raw bytes of a C string (for paths coming back from CoreFoundation).
pub(crate) fn cstr_path(c: &CStr) -> PathBuf {
    PathBuf::from(std::ffi::OsStr::from_bytes(c.to_bytes()))
}
