//! Windows named pipe transport.
//!
//! * The pipe is created with an explicit DACL (SDDL built from validated SIDs): SYSTEM and the
//!   creator get full control (so the listener can create the next instance), the configured user
//!   and Administrators get read/write without `FILE_CREATE_PIPE_INSTANCE`. Everyone else is
//!   denied by omission (`D:P`, protected, no inheritance).
//! * The first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, so a squatter that
//!   created the name earlier makes `bind` fail instead of receiving our clients.
//! * `PIPE_REJECT_REMOTE_CLIENTS` keeps the pipe off the network.
//! * All handles are overlapped. Blocking reads/writes are overlapped operations waited on with a
//!   timeout and a per-connection shutdown event, so a reader can be unblocked from another thread
//!   and `try_clone` is a cheap `Arc` clone (no handle duplication).
//! * Clients open with `SECURITY_IDENTIFICATION`, so a server can never impersonate them.

use super::{AccessPolicy, Endpoint, PeerIdentity, is_plain_sid_string};
use crate::{Result, SysError};
use std::io;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_INCOMPLETE,
    ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, FALSE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT, SetNamedPipeHandleState, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
const PIPE_BUFFER: u32 = 64 * 1024;
const MAX_IO_CHUNK: usize = 1 << 20;
/// FILE_GENERIC_READ | FILE_GENERIC_WRITE without FILE_CREATE_PIPE_INSTANCE (0x4).
const CLIENT_RIGHTS: &str = "0x12019b";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn os_err(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

fn last_err() -> io::Error {
    // SAFETY: GetLastError has no preconditions.
    os_err(unsafe { GetLastError() })
}

// ---------------------------------------------------------------------------------------------
// SIDs
// ---------------------------------------------------------------------------------------------

/// `S-1-...` string of the user of `token` (a handle opened with `TOKEN_QUERY`).
pub(crate) fn token_user_sid(token: HANDLE) -> Result<String> {
    let mut len = 0u32;
    // SAFETY: first call only asks for the required size.
    unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(last_err().into());
    }
    // 8-byte aligned storage: TOKEN_USER holds pointers.
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` is at least `len` bytes and writable.
    let ok = unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) };
    if ok == 0 {
        return Err(last_err().into());
    }
    // SAFETY: GetTokenInformation(TokenUser) filled a TOKEN_USER at the start of `buf`.
    let sid = unsafe { (*(buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    sid_to_string(sid)
}

pub(crate) fn sid_to_string(sid: *mut core::ffi::c_void) -> Result<String> {
    let mut out: *mut u16 = null_mut();
    // SAFETY: `sid` is a valid SID kept alive by the caller; `out` receives a LocalAlloc'd string.
    if unsafe { ConvertSidToStringSidW(sid, &mut out) } == 0 {
        return Err(last_err().into());
    }
    let mut n = 0;
    // SAFETY: `out` is a NUL-terminated wide string.
    while unsafe { *out.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` code units were just measured.
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(out, n) });
    // SAFETY: `out` came from ConvertSidToStringSidW, which documents LocalFree.
    unsafe { LocalFree(out.cast()) };
    Ok(s)
}

pub(super) fn current_user_id() -> Result<String> {
    let mut token: HANDLE = null_mut();
    // SAFETY: the pseudo handle of the current process is always valid.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(last_err().into());
    }
    let sid = token_user_sid(token);
    // SAFETY: `token` was opened above.
    unsafe { CloseHandle(token) };
    sid
}

/// SID of the user that owns process `pid`.
fn process_user_sid(pid: u32) -> Result<String> {
    // SAFETY: plain query-rights open of a process by id.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
    if process.is_null() {
        let code = unsafe { GetLastError() };
        return Err(if code == ERROR_ACCESS_DENIED {
            SysError::AccessDenied(format!("cannot open process {pid}"))
        } else {
            os_err(code).into()
        });
    }
    let mut token: HANDLE = null_mut();
    // SAFETY: `process` is valid until closed below.
    let ok = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) };
    let result = if ok == 0 {
        let code = unsafe { GetLastError() };
        Err(if code == ERROR_ACCESS_DENIED {
            SysError::AccessDenied(format!("cannot read the token of process {pid}"))
        } else {
            os_err(code).into()
        })
    } else {
        let r = token_user_sid(token);
        // SAFETY: `token` was opened above.
        unsafe { CloseHandle(token) };
        r
    };
    // SAFETY: `process` was opened above.
    unsafe { CloseHandle(process) };
    result
}

pub(super) fn pipe_name_for_sid(sid: &str) -> Result<String> {
    if !is_plain_sid_string(sid) {
        return Err(SysError::Other(format!("not a SID string: {sid:?}")));
    }
    Ok(format!(r"\\.\pipe\dirscape-{sid}"))
}

/// The SDDL for the pipe (pure; unit-tested).
pub(super) fn pipe_sddl(creator: &str, user: &str) -> String {
    format!(
        "D:P(A;;GA;;;{creator})(A;;GA;;;SY)(A;;{CLIENT_RIGHTS};;;BA)(A;;{CLIENT_RIGHTS};;;{user})"
    )
}

/// Owns a security descriptor made by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
struct SecDesc {
    ptr: *mut core::ffi::c_void,
}

// SAFETY: the descriptor is immutable after creation.
unsafe impl Send for SecDesc {}
unsafe impl Sync for SecDesc {}

impl SecDesc {
    fn from_sddl(sddl: &str) -> Result<SecDesc> {
        let w = wide(sddl);
        let mut ptr = null_mut();
        // SAFETY: `w` is NUL-terminated; `ptr` receives a LocalAlloc'd descriptor.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w.as_ptr(),
                SDDL_REVISION_1,
                &mut ptr,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(last_err().into());
        }
        Ok(SecDesc { ptr })
    }
}

impl Drop for SecDesc {
    fn drop(&mut self) {
        // SAFETY: allocated by the convert function, which documents LocalFree.
        unsafe { LocalFree(self.ptr) };
    }
}

// ---------------------------------------------------------------------------------------------
// Stream
// ---------------------------------------------------------------------------------------------

struct Shared {
    handle: HANDLE,
    /// True for the end created by `CreateNamedPipe`.
    server: bool,
    closed: AtomicBool,
    /// Manual-reset event set by `shutdown`.
    shutdown_event: HANDLE,
    /// Milliseconds; `INFINITE` = block forever.
    read_timeout_ms: AtomicU32,
}

// SAFETY: kernel handles may be used from any thread.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: both handles are owned by this struct and closed exactly once.
        unsafe {
            CloseHandle(self.handle);
            CloseHandle(self.shutdown_event);
        }
    }
}

pub struct Stream {
    shared: Arc<Shared>,
}

fn new_event(manual_reset: bool) -> io::Result<HANDLE> {
    // SAFETY: unnamed event with default security.
    let h = unsafe { CreateEventW(null(), manual_reset as i32, FALSE, null()) };
    if h.is_null() { Err(last_err()) } else { Ok(h) }
}

impl Stream {
    fn from_handle(handle: HANDLE, server: bool) -> io::Result<Stream> {
        let shutdown_event = match new_event(true) {
            Ok(e) => e,
            Err(e) => {
                // SAFETY: the caller handed us ownership of `handle`.
                unsafe { CloseHandle(handle) };
                return Err(e);
            }
        };
        Ok(Stream {
            shared: Arc::new(Shared {
                handle,
                server,
                closed: AtomicBool::new(false),
                shutdown_event,
                read_timeout_ms: AtomicU32::new(INFINITE),
            }),
        })
    }

    pub fn try_clone(&self) -> Result<Stream> {
        Ok(Stream { shared: Arc::clone(&self.shared) })
    }

    pub fn peer(&self) -> Result<PeerIdentity> {
        let mut pid = 0u32;
        // SAFETY: the handle is valid while `shared` lives; `pid` is writable.
        let ok = unsafe {
            if self.shared.server {
                GetNamedPipeClientProcessId(self.shared.handle, &mut pid)
            } else {
                GetNamedPipeServerProcessId(self.shared.handle, &mut pid)
            }
        };
        if ok == 0 {
            return Err(last_err().into());
        }
        Ok(PeerIdentity { user: process_user_sid(pid)?, pid: Some(pid) })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        let ms = match timeout {
            None => INFINITE,
            // INFINITE itself is 0xFFFFFFFF; clamp below it.
            Some(d) => (d.as_millis().clamp(1, (INFINITE - 1) as u128)) as u32,
        };
        self.shared.read_timeout_ms.store(ms, Ordering::Relaxed);
        Ok(())
    }

    pub fn shutdown(&self) -> Result<()> {
        self.shared.closed.store(true, Ordering::SeqCst);
        // SAFETY: the event handle is valid while `shared` lives.
        unsafe { SetEvent(self.shared.shutdown_event) };
        Ok(())
    }

    /// One overlapped transfer. `read` selects direction. Returns the byte count; `Ok(0)` for a
    /// read means end of stream.
    fn transfer(&self, read: bool, ptr: *mut u8, len: usize, timeout_ms: u32) -> io::Result<usize> {
        let s = &*self.shared;
        if s.closed.load(Ordering::SeqCst) {
            return if read { Ok(0) } else { Err(io::ErrorKind::BrokenPipe.into()) };
        }
        let len = len.min(MAX_IO_CHUNK) as u32;
        let event = new_event(true)?;
        // SAFETY: OVERLAPPED is plain data for which all-zero is the documented initial state.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event;

        // SAFETY: `ptr` is valid for `len` bytes for the whole operation (we do not return before
        // the operation has completed or been cancelled and drained); `ov` lives on this stack.
        let started = unsafe {
            if read {
                ReadFile(s.handle, ptr.cast(), len, null_mut(), &mut ov)
            } else {
                WriteFile(s.handle, ptr.cast_const().cast(), len, null_mut(), &mut ov)
            }
        };
        let mut result: io::Result<usize> = Err(io::ErrorKind::Other.into());
        let mut finished = false;
        if started != 0 {
            finished = true;
        } else {
            let code = unsafe { GetLastError() };
            if code == ERROR_IO_PENDING {
                let handles = [event, s.shutdown_event];
                // SAFETY: both handles are valid events.
                let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, timeout_ms) };
                if w == WAIT_OBJECT_0 {
                    finished = true;
                } else {
                    let timed_out = w == WAIT_TIMEOUT;
                    // SAFETY: cancel only our own operation, then drain it so `ov` and the buffer
                    // are no longer referenced by the kernel when we return.
                    unsafe { CancelIoEx(s.handle, &ov) };
                    let mut n = 0u32;
                    let ok = unsafe { GetOverlappedResult(s.handle, &ov, &mut n, TRUE) };
                    if ok != 0 && n > 0 {
                        // It completed in the race window: keep the data.
                        result = Ok(n as usize);
                    } else if timed_out {
                        result = Err(io::ErrorKind::TimedOut.into());
                    } else {
                        result = if read { Ok(0) } else { Err(io::ErrorKind::BrokenPipe.into()) };
                    }
                }
            } else {
                result = map_io_error(code, read);
            }
        }
        if finished {
            let mut n = 0u32;
            // SAFETY: the operation has completed (event signaled or synchronous completion).
            let ok = unsafe { GetOverlappedResult(s.handle, &ov, &mut n, FALSE) };
            result = if ok != 0 {
                Ok(n as usize)
            } else {
                let code = unsafe { GetLastError() };
                if code == ERROR_IO_INCOMPLETE {
                    Err(io::ErrorKind::WouldBlock.into())
                } else {
                    map_io_error(code, read)
                }
            };
        }
        // SAFETY: `event` was created above and no operation references it any more.
        unsafe { CloseHandle(event) };
        result
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let t = self.shared.read_timeout_ms.load(Ordering::Relaxed);
        self.transfer(true, buf.as_mut_ptr(), buf.len(), t)
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.transfer(false, buf.as_ptr().cast_mut(), buf.len(), INFINITE)
    }
}

/// Broken/closed pipe is end-of-stream for reads and `BrokenPipe` for writes.
fn map_io_error(code: u32, read: bool) -> io::Result<usize> {
    match code {
        ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA | ERROR_OPERATION_ABORTED => {
            if read { Ok(0) } else { Err(io::ErrorKind::BrokenPipe.into()) }
        }
        _ => Err(os_err(code)),
    }
}

// ---------------------------------------------------------------------------------------------
// Listener
// ---------------------------------------------------------------------------------------------

struct Pending {
    handle: HANDLE,
    /// Boxed: the kernel keeps a pointer to it while `ConnectNamedPipe` is outstanding.
    ov: Box<OVERLAPPED>,
    event: HANDLE,
}

// SAFETY: only used under the listener's mutex.
unsafe impl Send for Pending {}

impl Pending {
    /// Give up the connected pipe handle; the connect event and OVERLAPPED are released.
    fn into_handle(self) -> HANDLE {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: each field is read/closed exactly once and `this` is never dropped; no
        // operation is outstanding because the connect has completed.
        unsafe {
            CloseHandle(this.event);
            drop(std::ptr::read(&this.ov));
        }
        this.handle
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut n = 0u32;
        // SAFETY: cancel the outstanding connect (a no-op if finished) and wait for it to drain
        // before the OVERLAPPED is freed; then close our two handles.
        unsafe {
            CancelIoEx(self.handle, &*self.ov);
            GetOverlappedResult(self.handle, &*self.ov, &mut n, TRUE);
            CloseHandle(self.handle);
            CloseHandle(self.event);
        }
    }
}

pub struct Listener {
    endpoint: Endpoint,
    name: Vec<u16>,
    sd: SecDesc,
    state: Mutex<ListenState>,
}

struct ListenState {
    pending: Option<Pending>,
}

impl Listener {
    pub fn bind(endpoint: &Endpoint, policy: &AccessPolicy) -> Result<Listener> {
        let name = match endpoint {
            Endpoint::NamedPipe(n) => n,
            Endpoint::UnixSocket(p) => {
                return Err(SysError::Unsupported(format!("unix socket {} on Windows", p.display())));
            }
        };
        let creator = current_user_id()?;
        let user = match policy {
            AccessPolicy::CurrentUserOnly => creator.clone(),
            AccessPolicy::UserSid(sid) => sid.clone(),
        };
        for sid in [&creator, &user] {
            if !is_plain_sid_string(sid) {
                return Err(SysError::Other(format!("not a SID string: {sid:?}")));
            }
        }
        let sd = SecDesc::from_sddl(&pipe_sddl(&creator, &user))?;
        let listener = Listener {
            endpoint: endpoint.clone(),
            name: wide(name),
            sd,
            state: Mutex::new(ListenState { pending: None }),
        };
        {
            let mut st = listener.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending = Some(listener.create_instance(true)?);
        }
        Ok(listener)
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Create one pipe instance and start an overlapped `ConnectNamedPipe` on it.
    fn create_instance(&self, first: bool) -> Result<Pending> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.ptr,
            bInheritHandle: FALSE,
        };
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        // SAFETY: `name` is NUL-terminated and `sa` (with the descriptor) outlives the call.
        let handle = unsafe {
            CreateNamedPipeW(
                self.name.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUFFER,
                PIPE_BUFFER,
                0,
                &sa,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let code = unsafe { GetLastError() };
            // The first instance fails like this when the name already exists.
            if first && (code == ERROR_ACCESS_DENIED || code == ERROR_PIPE_BUSY) {
                return Err(SysError::Conflict(PathBuf::from(self.endpoint.display())));
            }
            return Err(os_err(code).into());
        }
        let event = match new_event(true) {
            Ok(e) => e,
            Err(e) => {
                // SAFETY: just created above.
                unsafe { CloseHandle(handle) };
                return Err(e.into());
            }
        };
        // SAFETY: all-zero OVERLAPPED is the documented initial state.
        let mut ov: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        ov.hEvent = event;
        let mut pending = Pending { handle, ov, event };
        // SAFETY: the OVERLAPPED is heap allocated and owned by `pending`, which cancels and
        // drains the operation before freeing it.
        let ok = unsafe { ConnectNamedPipe(pending.handle, &mut *pending.ov) };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            match code {
                ERROR_IO_PENDING => {}
                // A client connected between create and connect: report it as completed.
                ERROR_PIPE_CONNECTED => {
                    // SAFETY: valid event.
                    unsafe { SetEvent(pending.event) };
                }
                other => return Err(os_err(other).into()),
            }
        }
        Ok(pending)
    }

    pub fn accept_timeout(&self, timeout: Duration) -> Result<Option<Stream>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.pending.is_none() {
            st.pending = Some(self.create_instance(false)?);
        }
        let ms = timeout.as_millis().min((INFINITE - 1) as u128) as u32;
        let event = st.pending.as_ref().map(|p| p.event).unwrap_or(null_mut());
        // SAFETY: the event belongs to the pending instance, which `st` keeps alive.
        let w = unsafe { WaitForSingleObject(event, ms) };
        if w == WAIT_TIMEOUT {
            return Ok(None);
        }
        if w != WAIT_OBJECT_0 {
            return Err(last_err().into());
        }
        let pending = st.pending.take().expect("checked above");
        let mut n = 0u32;
        // SAFETY: the connect has completed.
        let ok = unsafe { GetOverlappedResult(pending.handle, &*pending.ov, &mut n, FALSE) };
        if ok == 0 {
            // Failed connect (for example the client vanished): drop this instance, try again
            // on the next call.
            return Ok(None);
        }
        let handle = pending.into_handle();
        let stream = Stream::from_handle(handle, true)?;
        // Make the next instance right away so clients never see a missing pipe. A failure is
        // retried (and reported) by the next call.
        if let Ok(next) = self.create_instance(false) {
            st.pending = Some(next);
        }
        Ok(Some(stream))
    }
}

/// SID of LocalSystem, the account the service runs as.
const SYSTEM_SID: &str = "S-1-5-18";
/// SID of the built-in Administrators group.
const ADMINS_SID: &str = "S-1-5-32-544";

/// Whether a pipe server may be trusted: its process runs as the current user or as SYSTEM.
/// When Windows will not show us the server's token (a SYSTEM service seen from a normal user),
/// the owner of the pipe object stands in for it: only the current user, SYSTEM or an
/// elevated administrator can have created a pipe that carries one of those owners.
/// Anything else, including any failure to find out, is refused (pure; unit-tested).
pub(super) fn server_trusted(
    server_sid: &Result<String>,
    pipe_owner: impl FnOnce() -> Result<String>,
    me: &str,
) -> std::result::Result<(), String> {
    match server_sid {
        Ok(sid) if sid == me || sid == SYSTEM_SID => Ok(()),
        Ok(sid) => Err(format!("the pipe is served by {sid}, not by the current user or SYSTEM")),
        Err(SysError::AccessDenied(_)) => match pipe_owner() {
            Ok(owner) if owner == me || owner == SYSTEM_SID || owner == ADMINS_SID => Ok(()),
            Ok(owner) => Err(format!("the pipe is owned by {owner}, not by the current user or SYSTEM")),
            Err(e) => Err(format!("cannot tell who owns the pipe: {e}")),
        },
        Err(e) => Err(format!("cannot tell who serves the pipe: {e}")),
    }
}

/// SID string of the owner of the kernel object `handle`.
fn object_owner_sid(handle: HANDLE) -> Result<String> {
    let mut owner: *mut core::ffi::c_void = null_mut();
    let mut sd: *mut core::ffi::c_void = null_mut();
    // SAFETY: `handle` is a valid pipe handle; the owner SID points into `sd`, which is
    // LocalAlloc'd by the call and freed below after the SID has been converted.
    let rc = unsafe {
        GetSecurityInfo(handle, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, null_mut(), null_mut(), null_mut(), &mut sd)
    };
    if rc != 0 {
        return Err(os_err(rc).into());
    }
    let r = if owner.is_null() { Err(SysError::Other("the pipe has no owner".into())) } else { sid_to_string(owner) };
    // SAFETY: `sd` came from GetSecurityInfo, which documents LocalFree.
    unsafe { LocalFree(sd.cast()) };
    r
}

/// Check, before a single byte is sent, that whoever is serving the pipe is us or SYSTEM: any
/// local user can create a pipe with the well-known name first.
fn verify_server(handle: HANDLE, me: &str) -> std::result::Result<(), String> {
    let mut pid = 0u32;
    // SAFETY: `handle` is a valid pipe client handle and `pid` is writable.
    if unsafe { GetNamedPipeServerProcessId(handle, &mut pid) } == 0 {
        return Err(format!("cannot tell which process serves the pipe: {}", last_err()));
    }
    server_trusted(&process_user_sid(pid), || object_owner_sid(handle), me)
}

pub(super) fn connect(endpoint: &Endpoint, timeout: Duration) -> Result<Stream> {
    connect_as(endpoint, timeout, &current_user_id()?)
}

/// [`connect`] treating `me` as the current user's SID (a test passes another one to prove a
/// server that is not trusted is refused).
pub(super) fn connect_as(endpoint: &Endpoint, timeout: Duration, me: &str) -> Result<Stream> {
    let name = match endpoint {
        Endpoint::NamedPipe(n) => n,
        Endpoint::UnixSocket(p) => {
            return Err(SysError::Unsupported(format!("unix socket {} on Windows", p.display())));
        }
    };
    let w = wide(name);
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: `w` is NUL-terminated; no security attributes or template.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            if let Err(why) = verify_server(h, me) {
                // SAFETY: `h` was opened above and is not used again.
                unsafe { CloseHandle(h) };
                return Err(SysError::AccessDenied(format!("refusing to talk to pipe {name}: {why}")));
            }
            let mode = PIPE_READMODE_BYTE;
            // SAFETY: valid pipe handle; byte mode is already the default, this is explicit.
            unsafe { SetNamedPipeHandleState(h, &mode, null(), null()) };
            return Ok(Stream::from_handle(h, false)?);
        }
        let code = unsafe { GetLastError() };
        match code {
            ERROR_FILE_NOT_FOUND => return Err(io::Error::from(io::ErrorKind::NotFound).into()),
            ERROR_ACCESS_DENIED => {
                return Err(SysError::AccessDenied(format!("pipe {name} refused this user")));
            }
            ERROR_PIPE_BUSY => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::from(io::ErrorKind::TimedOut).into());
                }
                let ms = left.as_millis().clamp(1, 1000) as u32;
                // SAFETY: `w` is NUL-terminated. Failure just means we poll again.
                unsafe { WaitNamedPipeW(w.as_ptr(), ms) };
            }
            other => return Err(os_err(other).into()),
        }
    }
}
