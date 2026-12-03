//! Thin, safe wrappers over the Win32 calls the scanners and the feed need: handles, wide
//! strings, long paths, volume information, elevation, positional reads, DeviceIoControl.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf, Prefix};

use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
    FILE_ID_DESCRIPTOR, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdType, GetDiskFreeSpaceExW, OpenFileById, GetDriveTypeW,
    GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, OPEN_EXISTING,
    ReadFile,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, OVERLAPPED};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub(crate) const DRIVE_REMOTE: u32 = 4;
pub(crate) const FILE_READ_ATTRIBUTES: u32 = 0x80;
pub(crate) const FILE_LIST_DIRECTORY: u32 = 0x1;
pub(crate) const SYNCHRONIZE: u32 = 0x0010_0000;

/// An owned Win32 handle, closed on drop.
#[derive(Debug)]
pub(crate) struct Handle(HANDLE);

// SAFETY: a Win32 file handle is an opaque kernel reference usable from any thread. The
// operations used here (positional ReadFile with an explicit offset, DeviceIoControl,
// GetFileInformationByHandleEx) do not depend on per-handle thread state.
unsafe impl Send for Handle {}
// SAFETY: see above; concurrent positional reads/ioctls on one handle are allowed by Win32.
unsafe impl Sync for Handle {}

impl Handle {
    /// Take ownership of a handle returned by a Win32 call; `None` if it is invalid.
    pub(crate) fn from_raw(h: HANDLE) -> Option<Handle> {
        if h.is_null() || h == INVALID_HANDLE_VALUE { None } else { Some(Handle(h)) }
    }
    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: we own the handle (constructed only from a valid handle) and close it once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// NUL-terminated UTF-16 copy of an OS string.
pub(crate) fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Win32 error code of the last failed call.
pub(crate) fn last_error() -> u32 {
    // SAFETY: GetLastError has no preconditions.
    unsafe { GetLastError() }
}

pub(crate) fn last_io_error() -> io::Error {
    io::Error::from_raw_os_error(last_error() as i32)
}

/// Absolute, normalized path in `\\?\` form so paths longer than MAX_PATH work. Already
/// verbatim paths are returned unchanged.
pub(crate) fn long_path(p: &Path) -> Vec<u16> {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut comps = abs.components();
    let mut out: Vec<u16> = Vec::new();
    let push = |out: &mut Vec<u16>, s: &OsStr| out.extend(s.encode_wide());
    match comps.next() {
        Some(Component::Prefix(pre)) => match pre.kind() {
            Prefix::Verbatim(_) | Prefix::VerbatimUNC(..) | Prefix::VerbatimDisk(_) | Prefix::DeviceNS(_) => {
                return wide(abs.as_os_str());
            }
            Prefix::UNC(server, share) => {
                push(&mut out, OsStr::new(r"\\?\UNC\"));
                push(&mut out, server);
                out.push(b'\\' as u16);
                push(&mut out, share);
            }
            Prefix::Disk(letter) => {
                push(&mut out, OsStr::new(r"\\?\"));
                out.push(letter as u16);
                out.push(b':' as u16);
            }
        },
        _ => return wide(abs.as_os_str()),
    }
    for c in comps {
        match c {
            Component::RootDir => {}
            Component::Normal(s) => {
                out.push(b'\\' as u16);
                push(&mut out, s);
            }
            Component::CurDir => {}
            Component::ParentDir => {
                // `absolute` already resolved these; drop the last component defensively.
                while let Some(ch) = out.pop() {
                    if ch == b'\\' as u16 {
                        break;
                    }
                }
            }
            Component::Prefix(_) => {}
        }
    }
    // A bare drive (`\\?\C:`) names the volume, not its root directory.
    // `\\?\C:` alone names the drive's current directory; the root needs the slash.
    if out.last() == Some(&(b':' as u16)) {
        out.push(b'\\' as u16);
    }
    out.push(0);
    out
}

/// Open a file or directory for metadata/listing.
pub(crate) fn open_path(path: &Path, access: u32, flags: u32) -> io::Result<Handle> {
    let w = long_path(path);
    // SAFETY: `w` is a valid NUL-terminated wide string that outlives the call; the other
    // arguments are plain values or null.
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        )
    };
    Handle::from_raw(h).ok_or_else(last_io_error)
}

/// Open a directory for enumeration (no reparse following for the directory itself).
pub(crate) fn open_dir(path: &Path) -> io::Result<Handle> {
    open_path(
        path,
        FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_FLAG_BACKUP_SEMANTICS,
    )
}

/// Open a volume device (`\\.\C:` or `\\?\Volume{...}`) with the given access.
pub(crate) fn open_volume(device: &[u16], access: u32) -> io::Result<Handle> {
    // SAFETY: `device` is NUL-terminated (built by `volume_device`); other args are plain.
    let h = unsafe {
        CreateFileW(
            device.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    Handle::from_raw(h).ok_or_else(last_io_error)
}

pub(crate) fn open_volume_read(device: &[u16]) -> io::Result<Handle> {
    open_volume(device, GENERIC_READ)
}

fn from_wide_buf(buf: &[u16]) -> PathBuf {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
}

/// Mount root that contains `path` (`C:\`, `C:\mnt\data\`, `\\server\share\`).
pub(crate) fn volume_path_name(path: &Path) -> Option<PathBuf> {
    let w = wide(std::path::absolute(path).ok()?.as_os_str());
    let mut buf = vec![0u16; 32_768];
    // SAFETY: `w` is NUL-terminated; `buf` is writable for `buf.len()` u16s.
    let ok = unsafe { GetVolumePathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 { None } else { Some(from_wide_buf(&buf)) }
}

/// Device path for opening the volume mounted at `mount_root`, NUL-terminated, without a
/// trailing backslash (`\\?\Volume{guid}`), or `\\.\X:` for a drive letter as a fallback.
pub(crate) fn volume_device(mount_root: &Path) -> Option<Vec<u16>> {
    let mut root = wide(mount_root.as_os_str());
    root.pop();
    if root.last() != Some(&(b'\\' as u16)) {
        root.push(b'\\' as u16);
    }
    root.push(0);
    let mut buf = [0u16; 64];
    // SAFETY: `root` is NUL-terminated and ends in a backslash as the API requires; `buf` has
    // room for the documented 50-character volume GUID path.
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(root.as_ptr(), buf.as_mut_ptr(), buf.len() as u32)
    };
    if ok != 0 {
        let mut v: Vec<u16> = buf.iter().copied().take_while(|&c| c != 0).collect();
        if v.last() == Some(&(b'\\' as u16)) {
            v.pop();
        }
        v.push(0);
        return Some(v);
    }
    // Drive letter fallback.
    let s = mount_root.to_string_lossy();
    let b = s.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let mut v: Vec<u16> = r"\\.\".encode_utf16().collect();
        v.push(b[0] as u16);
        v.push(b':' as u16);
        v.push(0);
        return Some(v);
    }
    None
}

/// Whether `dir` is a volume mount point (not a plain junction).
pub(crate) fn is_volume_mount_point(dir: &Path) -> bool {
    let mut w = wide(dir.as_os_str());
    w.pop();
    if w.last() != Some(&(b'\\' as u16)) {
        w.push(b'\\' as u16);
    }
    w.push(0);
    let mut buf = [0u16; 64];
    // SAFETY: `w` is NUL-terminated with a trailing backslash; `buf` is writable.
    unsafe { GetVolumeNameForVolumeMountPointW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) != 0 }
}

/// What `GetVolumeInformationW` and friends report about a mount root.
#[derive(Clone, Debug, Default)]
pub(crate) struct VolInfo {
    pub label: String,
    pub serial: u32,
    pub fs_name: String,
    pub remote: bool,
    pub total: u64,
    pub free: u64,
}

pub(crate) fn volume_information(mount_root: &Path) -> Option<VolInfo> {
    let mut root = wide(mount_root.as_os_str());
    root.pop();
    if root.last() != Some(&(b'\\' as u16)) {
        root.push(b'\\' as u16);
    }
    root.push(0);
    let mut label = [0u16; 261];
    let mut fs = [0u16; 261];
    let mut serial = 0u32;
    let mut maxc = 0u32;
    let mut fsflags = 0u32;
    // SAFETY: all buffers are writable for the lengths passed; `root` is NUL-terminated.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            &mut serial,
            &mut maxc,
            &mut fsflags,
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: `root` is NUL-terminated.
    let dtype = unsafe { GetDriveTypeW(root.as_ptr()) };
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: out-pointers are valid u64s; `root` is NUL-terminated.
    let space = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut avail, &mut total, &mut free) };
    let s = |b: &[u16]| from_wide_buf(b).to_string_lossy().into_owned();
    Some(VolInfo {
        label: s(&label),
        serial,
        fs_name: s(&fs),
        remote: dtype == DRIVE_REMOTE,
        total: if space != 0 { total } else { 0 },
        free: if space != 0 { free } else { 0 },
    })
}

/// Whether this process runs with an elevated (administrator) token.
pub(crate) fn is_elevated() -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle; `token` receives a new handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let Some(token) = Handle::from_raw(token) else { return false };
    let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    // SAFETY: `elev` is a valid TOKEN_ELEVATION of the size passed.
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    ok != 0 && elev.TokenIsElevated != 0
}

/// DeviceIoControl with byte buffers. Returns bytes written to `out`.
pub(crate) fn ioctl(h: &Handle, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
    let mut ret = 0u32;
    // SAFETY: input/output pointers are valid for the lengths passed (or null with length 0);
    // the call is synchronous (no OVERLAPPED).
    let ok = unsafe {
        DeviceIoControl(
            h.raw(),
            code,
            if input.is_empty() { std::ptr::null() } else { input.as_ptr().cast() },
            input.len() as u32,
            if out.is_empty() { std::ptr::null_mut() } else { out.as_mut_ptr().cast() },
            out.len() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 { Err(last_io_error()) } else { Ok(ret as usize) }
}

/// View a plain-old-data value as bytes (for ioctl input structs).
pub(crate) fn pod_bytes<T: Copy>(v: &T) -> &[u8] {
    // SAFETY: `T: Copy` input structs here are `repr(C)` windows-sys structs without padding
    // that could leak uninitialized bytes into the kernel in a harmful way; we only read
    // `size_of::<T>()` bytes from a valid reference.
    unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), std::mem::size_of::<T>()) }
}

/// Positional read (synchronous handle, explicit offset). Returns bytes read.
pub(crate) fn read_at(h: &Handle, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut ov = OVERLAPPED::default();
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    let mut got = 0u32;
    let len = u32::try_from(buf.len()).map_err(|_| io::Error::other("read too large"))?;
    // SAFETY: `buf` is writable for `len` bytes; `ov` lives across the synchronous call.
    let ok = unsafe { ReadFile(h.raw(), buf.as_mut_ptr(), len, &mut got, &mut ov) };
    if ok == 0 { Err(last_io_error()) } else { Ok(got as usize) }
}

/// Heap buffer aligned for unbuffered volume I/O.
pub(crate) struct AlignedBuf {
    ptr: std::ptr::NonNull<u8>,
    len: usize,
    layout: std::alloc::Layout,
}

// SAFETY: AlignedBuf exclusively owns its allocation, like a Vec<u8>.
unsafe impl Send for AlignedBuf {}
// SAFETY: shared access only hands out `&[u8]`.
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub(crate) const ALIGN: usize = 4096;
    pub(crate) fn new(len: usize) -> AlignedBuf {
        let size = len.max(1).div_ceil(Self::ALIGN) * Self::ALIGN;
        let layout = std::alloc::Layout::from_size_align(size, Self::ALIGN).expect("layout");
        // SAFETY: `layout` has non-zero size.
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        let ptr = std::ptr::NonNull::new(p).unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        AlignedBuf { ptr, len, layout }
    }
}

impl std::ops::Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: `ptr` is valid for `layout.size() >= len` initialized (zeroed) bytes.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}
impl std::ops::DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and we hold `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}
impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with exactly this layout.
        unsafe { std::alloc::dealloc(self.ptr.as_ptr(), self.layout) }
    }
}

/// Open a file by its 64-bit id on the volume of `hint` (no reparse following).
pub(crate) fn open_by_id(hint: &Handle, id: dirscape_core::FileId, access: u32) -> io::Result<Handle> {
    let mut desc = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        ..Default::default()
    };
    desc.Anonymous.FileId = id.lo as i64;
    // SAFETY: `desc` is a valid FILE_ID_DESCRIPTOR; `hint` is an open handle on the volume.
    let h = unsafe {
        OpenFileById(
            hint.raw(),
            &desc,
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    Handle::from_raw(h).ok_or_else(last_io_error)
}

