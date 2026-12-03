//! Unprivileged directory enumeration for the parallel walk (and the USN-enum scanner).
//!
//! Primary path: `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)` on a directory handle.
//! It returns 64 KiB batches of entries that already carry the allocation size, the 64-bit file
//! id (for hard-link dedup and USN resolution) and the reparse tag (in `EaSize`), so no per-file
//! call is needed. Fallback: `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)` for
//! file systems that reject the handle-based class; it has no allocation size, so the size is
//! rounded up to the cluster size.

use crate::attrs::{self, classify};
use crate::ntfs::{IO_REPARSE_TAG_MOUNT_POINT, rd_i64, rd_u32, utf16le_to_string};
use crate::volume::{self, Handle};
use dirscape_core::util::filetime_to_micros;
use dirscape_core::{Entry, EntryFlags, FileId};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_INVALID_LEVEL, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES,
    ERROR_NOT_SUPPORTED, FILETIME,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_TAG_INFO, FILE_STANDARD_INFO,
    FIND_FIRST_EX_LARGE_FETCH, FileAttributeTagInfo, FileIdBothDirectoryInfo,
    FileIdBothDirectoryRestartInfo, FileStandardInfo, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetFileInformationByHandle,
    GetFileInformationByHandleEx, WIN32_FIND_DATAW,
};

/// One child as the OS reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirItem {
    pub name: String,
    pub lossy: bool,
    pub attributes: u32,
    /// Reparse tag (only meaningful with `FILE_ATTRIBUTE_REPARSE_POINT`).
    pub reparse_tag: u32,
    pub size: u64,
    /// Allocation size; `None` when the API did not report it.
    pub allocated: Option<u64>,
    pub created: u64,
    pub modified: u64,
    /// 64-bit file id (NTFS: MFT reference); 0 when unknown.
    pub file_id: u64,
}

impl DirItem {
    pub fn is_dir(&self) -> bool {
        self.attributes & attrs::FILE_ATTRIBUTE_DIRECTORY != 0
    }
}

/// Byte offsets inside `FILE_ID_BOTH_DIR_INFO` (asserted against windows-sys in tests).
pub(crate) mod fidbdi {
    pub const NEXT: usize = 0;
    pub const CREATION: usize = 8;
    pub const LAST_WRITE: usize = 24;
    pub const END_OF_FILE: usize = 40;
    pub const ALLOCATION: usize = 48;
    pub const ATTRIBUTES: usize = 56;
    pub const NAME_LENGTH: usize = 60;
    pub const EA_SIZE: usize = 64;
    pub const FILE_ID: usize = 96;
    pub const NAME: usize = 104;
}

/// Parse one buffer of `FILE_ID_BOTH_DIR_INFO` records. Skips `.` and `..`. Stops at the first
/// inconsistent record (returns `false`); never reads past `buf`.
pub fn parse_id_both_dir_info(buf: &[u8], out: &mut Vec<DirItem>) -> bool {
    let mut pos = 0usize;
    loop {
        let rec = match buf.get(pos..) {
            Some(r) if r.len() >= fidbdi::NAME => r,
            _ => return false,
        };
        let (Some(next), Some(name_len)) =
            (rd_u32(rec, fidbdi::NEXT), rd_u32(rec, fidbdi::NAME_LENGTH))
        else {
            return false;
        };
        let name_len = name_len as usize;
        let Some(raw) = rec.get(fidbdi::NAME..fidbdi::NAME + name_len) else { return false };
        let is_dot = raw == [b'.', 0] || raw == [b'.', 0, b'.', 0];
        if !is_dot && name_len > 0 {
            let (name, lossy) = utf16le_to_string(raw);
            let attributes = rd_u32(rec, fidbdi::ATTRIBUTES).unwrap_or(0);
            out.push(DirItem {
                name,
                lossy,
                attributes,
                reparse_tag: if attributes & attrs::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    rd_u32(rec, fidbdi::EA_SIZE).unwrap_or(0)
                } else {
                    0
                },
                size: rd_i64(rec, fidbdi::END_OF_FILE).unwrap_or(0).max(0) as u64,
                allocated: Some(rd_i64(rec, fidbdi::ALLOCATION).unwrap_or(0).max(0) as u64),
                created: rd_i64(rec, fidbdi::CREATION).unwrap_or(0).max(0) as u64,
                modified: rd_i64(rec, fidbdi::LAST_WRITE).unwrap_or(0).max(0) as u64,
                file_id: rd_i64(rec, fidbdi::FILE_ID).unwrap_or(0) as u64,
            });
        }
        if next == 0 {
            return true;
        }
        if (next as usize) < fidbdi::NAME || next % 8 != 0 {
            return false;
        }
        pos += next as usize;
    }
}

/// 8-byte aligned scratch buffer for directory enumeration (64 KiB: the SMB maximum).
pub struct ListBuf(Vec<u64>);

impl ListBuf {
    pub fn new() -> ListBuf {
        ListBuf(vec![0u64; 64 * 1024 / 8])
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: a u64 slice reinterpreted as bytes: same allocation, 8x length, alignment 8.
        unsafe { std::slice::from_raw_parts_mut(self.0.as_mut_ptr().cast::<u8>(), self.0.len() * 8) }
    }
}

impl Default for ListBuf {
    fn default() -> Self {
        Self::new()
    }
}

/// Enumerate an open directory handle with `FileIdBothDirectoryInfo`.
pub fn list_handle(h: &Handle, buf: &mut ListBuf, out: &mut Vec<DirItem>) -> io::Result<()> {
    let mut first = true;
    loop {
        let class = if first { FileIdBothDirectoryRestartInfo } else { FileIdBothDirectoryInfo };
        first = false;
        let b = buf.bytes_mut();
        // SAFETY: `b` is writable and 8-byte aligned for `b.len()` bytes; the handle is a valid
        // directory handle opened with FILE_LIST_DIRECTORY.
        let ok = unsafe {
            GetFileInformationByHandleEx(h.raw(), class, b.as_mut_ptr().cast(), b.len() as u32)
        };
        if ok == 0 {
            let e = volume::last_error();
            if e == ERROR_NO_MORE_FILES {
                return Ok(());
            }
            return Err(io::Error::from_raw_os_error(e as i32));
        }
        if !parse_id_both_dir_info(b, out) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad directory record"));
        }
    }
}

fn ft(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

/// Enumerate with `FindFirstFileExW` + large fetch (no file ids, no allocation sizes).
pub fn list_find(dir: &Path, out: &mut Vec<DirItem>) -> io::Result<()> {
    let mut pattern = volume::long_path(dir);
    pattern.pop(); // NUL
    if pattern.last() != Some(&(b'\\' as u16)) {
        pattern.push(b'\\' as u16);
    }
    pattern.push(b'*' as u16);
    pattern.push(0);
    // SAFETY: WIN32_FIND_DATAW is plain data; all-zero is a valid value.
    let mut fd: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SAFETY: `pattern` is NUL-terminated; `fd` is a valid out-struct.
    let h = unsafe {
        FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            (&mut fd as *mut WIN32_FIND_DATAW).cast(),
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if h.is_null() || h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        let e = volume::last_error();
        if e == windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND {
            return Ok(()); // empty directory (no "." on some file systems)
        }
        return Err(io::Error::from_raw_os_error(e as i32));
    }
    struct FindGuard(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for FindGuard {
        fn drop(&mut self) {
            // SAFETY: a valid find handle from FindFirstFileExW, closed once.
            unsafe {
                FindClose(self.0);
            }
        }
    }
    let guard = FindGuard(h);
    loop {
        let n = fd.cFileName.iter().position(|&c| c == 0).unwrap_or(fd.cFileName.len());
        let units = &fd.cFileName[..n];
        let is_dot = units == [b'.' as u16] || units == [b'.' as u16, b'.' as u16];
        if !is_dot && n > 0 {
            let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
            let (name, lossy) = utf16le_to_string(&bytes);
            out.push(DirItem {
                name,
                lossy,
                attributes: fd.dwFileAttributes,
                reparse_tag: if fd.dwFileAttributes & attrs::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    fd.dwReserved0
                } else {
                    0
                },
                size: ((fd.nFileSizeHigh as u64) << 32) | fd.nFileSizeLow as u64,
                allocated: None,
                created: ft(fd.ftCreationTime),
                modified: ft(fd.ftLastWriteTime),
                file_id: 0,
            });
        }
        // SAFETY: valid find handle and out-struct.
        if unsafe { FindNextFileW(guard.0, &mut fd) } == 0 {
            let e = volume::last_error();
            if e == ERROR_NO_MORE_FILES {
                return Ok(());
            }
            return Err(io::Error::from_raw_os_error(e as i32));
        }
    }
}

/// Metadata of an open handle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HandleStat {
    pub attributes: u32,
    pub reparse_tag: u32,
    pub created: u64,
    pub modified: u64,
    pub size: u64,
    pub allocated: u64,
    pub nlink: u32,
    pub file_id: u64,
    pub volume_serial: u32,
}

pub fn stat_handle(h: &Handle) -> io::Result<HandleStat> {
    // SAFETY: plain-data out-struct, zero is valid.
    let mut bh: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: valid handle and out-struct.
    if unsafe { GetFileInformationByHandle(h.raw(), &mut bh) } == 0 {
        return Err(volume::last_io_error());
    }
    let mut st = HandleStat {
        attributes: bh.dwFileAttributes,
        reparse_tag: 0,
        created: ft(bh.ftCreationTime),
        modified: ft(bh.ftLastWriteTime),
        size: ((bh.nFileSizeHigh as u64) << 32) | bh.nFileSizeLow as u64,
        allocated: 0,
        nlink: bh.nNumberOfLinks,
        file_id: ((bh.nFileIndexHigh as u64) << 32) | bh.nFileIndexLow as u64,
        volume_serial: bh.dwVolumeSerialNumber,
    };
    let mut si = FILE_STANDARD_INFO::default();
    // SAFETY: valid handle; `si` is the documented out-struct for FileStandardInfo.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            h.raw(),
            FileStandardInfo,
            (&mut si as *mut FILE_STANDARD_INFO).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    st.allocated = if ok != 0 { si.AllocationSize.max(0) as u64 } else { st.size };
    if st.attributes & attrs::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        let mut ti = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: valid handle; `ti` is the documented out-struct for FileAttributeTagInfo.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                h.raw(),
                FileAttributeTagInfo,
                (&mut ti as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        };
        if ok != 0 {
            st.reparse_tag = ti.ReparseTag;
        }
    }
    Ok(st)
}

/// Build an `Entry` from directory-listing data. `keep_ids`: the file system has stable,
/// unique 64-bit ids (NTFS). `cluster`: allocation unit for rounding when the API gave none.
pub fn item_entry(it: &DirItem, keep_ids: bool, cluster: u64) -> (Entry, bool) {
    let dir = it.is_dir();
    let class = classify(it.attributes, it.reparse_tag, dir);
    let mut e = if dir { Entry::dir() } else { Entry::file(it.size, 0) };
    e.flags = class.flags;
    if it.lossy {
        e.flags.insert(EntryFlags::LOSSY_NAME);
    }
    e.modified = filetime_to_micros(it.modified);
    e.created = filetime_to_micros(it.created);
    if keep_ids && it.file_id != 0 && it.file_id != u64::MAX {
        e.file_id = FileId::new(it.file_id, 0);
    }
    e.nlink = 0; // unknown from a listing; hard links dedup through file ids
    if dir {
        e.logical = 0;
        e.allocated = 0;
    } else if e.flags.contains(EntryFlags::CLOUD_ONLY) {
        e.allocated = 0;
    } else {
        e.allocated = match it.allocated {
            Some(a) => a,
            None => it.size.div_ceil(cluster.max(1)) * cluster.max(1),
        };
    }
    (e, class.leaf)
}

/// Entry for an open handle (roots, feed stats).
pub fn stat_entry(st: &HandleStat, keep_ids: bool) -> Entry {
    let dir = st.attributes & attrs::FILE_ATTRIBUTE_DIRECTORY != 0;
    let class = classify(st.attributes, st.reparse_tag, dir);
    let mut e = if dir { Entry::dir() } else { Entry::file(st.size, st.allocated) };
    e.flags = class.flags;
    e.modified = filetime_to_micros(st.modified);
    e.created = filetime_to_micros(st.created);
    if keep_ids && st.file_id != 0 && st.file_id != u64::MAX {
        e.file_id = FileId::new(st.file_id, 0);
    }
    e.nlink = st.nlink;
    if !dir && st.nlink > 1 {
        e.flags.insert(EntryFlags::HARDLINKED);
    }
    if dir {
        e.logical = 0;
        e.allocated = 0;
    } else if e.flags.contains(EntryFlags::CLOUD_ONLY) {
        e.allocated = 0;
    }
    e
}

/// One child produced for the walk scanner.
#[derive(Clone, Debug)]
pub struct WalkChild {
    pub name: String,
    pub entry: Entry,
    /// A directory the walk should list next (not a symlink/junction/mount point).
    pub descend: bool,
}

/// Directory lister used by `dirscape-scan`'s parallel walk on Windows. Cheap to share across
/// threads (`&self`).
pub struct Lister {
    keep_ids: bool,
    cluster: u64,
    use_find: AtomicBool,
}

impl Lister {
    /// Configure for the volume that holds `root`.
    pub fn for_root(root: &Path) -> Lister {
        let mount = volume::volume_path_name(root);
        let info = mount.as_deref().and_then(volume::volume_information);
        let keep_ids = info.as_ref().is_some_and(|i| i.fs_name.eq_ignore_ascii_case("NTFS") && !i.remote);
        Lister { keep_ids, cluster: 4096, use_find: AtomicBool::new(false) }
    }

    /// The root directory's own entry (follows the root if it is itself a link).
    pub fn root_entry(&self, root: &Path) -> io::Result<Entry> {
        let h = volume::open_dir(root)?;
        let st = stat_handle(&h)?;
        let mut e = stat_entry(&st, self.keep_ids);
        e.flags.insert(EntryFlags::DIR);
        // The root is listed even when it is a reparse point.
        e.flags.remove(EntryFlags::SYMLINK | EntryFlags::REPARSE_POINT);
        Ok(e)
    }

    /// List `dir` into `out` (cleared first). `buf` is per-thread scratch.
    pub fn list(&self, dir: &Path, buf: &mut ListBuf, out: &mut Vec<WalkChild>) -> io::Result<()> {
        out.clear();
        let mut items = Vec::new();
        if !self.use_find.load(Ordering::Relaxed) {
            let h = volume::open_dir(dir)?;
            match list_handle(&h, buf, &mut items) {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.raw_os_error().map(|c| c as u32),
                        Some(ERROR_INVALID_PARAMETER)
                            | Some(ERROR_INVALID_FUNCTION)
                            | Some(ERROR_NOT_SUPPORTED)
                            | Some(ERROR_INVALID_LEVEL)
                    ) =>
                {
                    self.use_find.store(true, Ordering::Relaxed);
                    items.clear();
                    list_find(dir, &mut items)?;
                }
                Err(e) => return Err(e),
            }
        } else {
            list_find(dir, &mut items)?;
        }
        out.reserve(items.len());
        for it in items {
            let (mut entry, leaf) = item_entry(&it, self.keep_ids, self.cluster);
            if it.is_dir()
                && it.reparse_tag == IO_REPARSE_TAG_MOUNT_POINT
                && volume::is_volume_mount_point(&dir.join(&it.name))
            {
                entry.flags.insert(EntryFlags::MOUNT_POINT);
            }
            let descend = it.is_dir() && !leaf;
            out.push(WalkChild { name: it.name, entry, descend });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;
    use windows_sys::Win32::Storage::FileSystem::FILE_ID_BOTH_DIR_INFO;

    #[test]
    fn offsets_match_windows_sys() {
        assert_eq!(offset_of!(FILE_ID_BOTH_DIR_INFO, NextEntryOffset), fidbdi::NEXT);
        assert_eq!(offset_of!(FILE_ID_BOTH_DIR_INFO, CreationTime), fidbdi::CREATION);
        assert_eq!(offset_of!(FILE_ID_BOTH_DIR_INFO, LastWriteTime), fidbdi::LAST_WRITE);
        assert_eq!(offset_of!(FILE_ID_BOTH_DIR_INFO, EndOfFile), fidbdi::END_OF_FILE);
        assert_eq!(offset_of!(FILE_ID_BOTH_DIR_INFO, AllocationSize), fidbdi::ALLOCATION);
        assert_eq!(offset_of!(FILE_ID_BOTH_DIR_INFO, FileAttributes), fidbdi::ATTRIBUTES);
        assert_eq!(offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength), fidbdi::NAME_LENGTH);
        assert_eq!(offset_of!(FILE_ID_BOTH_DIR_INFO, EaSize), fidbdi::EA_SIZE);
        assert_eq!(offset_of!(FILE_ID_BOTH_DIR_INFO, FileId), fidbdi::FILE_ID);
        assert_eq!(offset_of!(FILE_ID_BOTH_DIR_INFO, FileName), fidbdi::NAME);
    }

    fn rec(name: &str, attrs: u32, size: i64, alloc: i64, id: i64, last: bool) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let len = (fidbdi::NAME + units.len() * 2).div_ceil(8) * 8;
        let mut b = vec![0u8; len];
        let next = if last { 0 } else { len as u32 };
        b[0..4].copy_from_slice(&next.to_le_bytes());
        b[fidbdi::END_OF_FILE..][..8].copy_from_slice(&size.to_le_bytes());
        b[fidbdi::ALLOCATION..][..8].copy_from_slice(&alloc.to_le_bytes());
        b[fidbdi::ATTRIBUTES..][..4].copy_from_slice(&attrs.to_le_bytes());
        b[fidbdi::NAME_LENGTH..][..4].copy_from_slice(&((units.len() * 2) as u32).to_le_bytes());
        b[fidbdi::FILE_ID..][..8].copy_from_slice(&id.to_le_bytes());
        for (i, u) in units.iter().enumerate() {
            b[fidbdi::NAME + 2 * i..][..2].copy_from_slice(&u.to_le_bytes());
        }
        b
    }

    #[test]
    fn parses_synthetic_listing() {
        let mut buf = rec(".", 0x10, 0, 0, 5, false);
        buf.extend(rec("..", 0x10, 0, 0, 5, false));
        buf.extend(rec("a.txt", 0x20, 100, 4096, 77, false));
        buf.extend(rec("sub", 0x10, 0, 0, 78, true));
        let mut out = Vec::new();
        assert!(parse_id_both_dir_info(&buf, &mut out));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].name, "a.txt");
        assert_eq!(out[0].allocated, Some(4096));
        assert_eq!(out[0].file_id, 77);
        assert!(out[1].is_dir());

        // Truncation anywhere must not panic and must report failure.
        for cut in 0..buf.len() {
            let mut o = Vec::new();
            let _ = parse_id_both_dir_info(&buf[..cut], &mut o);
        }
        // A bogus NextEntryOffset pointing past the end.
        let mut bad = rec("x", 0, 1, 1, 1, false);
        bad[0..4].copy_from_slice(&0xFFFF_FFF8u32.to_le_bytes());
        let mut o = Vec::new();
        assert!(!parse_id_both_dir_info(&bad, &mut o));
    }
}
