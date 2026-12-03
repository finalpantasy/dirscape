//! Local IPC transport: one blocking, byte-stream connection type on every OS.
//!
//! * Windows: named pipe `\\.\pipe\dirscape-<user SID>` in byte mode, created with an explicit
//!   DACL (allow: the configured user SID, Administrators, SYSTEM; deny everyone else) and
//!   `PIPE_REJECT_REMOTE_CLIENTS`. First instance flag set so a squatter cannot pre-create it.
//! * macOS / Linux: Unix domain socket `dirscape.sock` in `DataDirs::runtime`, directory mode
//!   0700, socket mode 0600, peer credentials checked (`SO_PEERCRED` / `getpeereid`): only the
//!   same uid is accepted.
//!
//! Blocking I/O with threads (one per connection) is the contract; no async runtime. The
//! framing and JSON live in `dirscape-proto`, not here.
//!
//! Per-OS code goes in the `imp` module below (split into `windows.rs` / `unix.rs` when it grows).

use crate::Result;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

#[cfg(unix)]
#[path = "ipc/unix.rs"]
mod imp;
#[cfg(windows)]
#[path = "ipc/windows.rs"]
mod imp;
#[cfg(windows)]
pub(crate) use imp::{sid_to_string, token_user_sid};

/// Socket file name inside the runtime directory (Unix).
pub const SOCKET_FILE_NAME: &str = "dirscape.sock";

/// Where a service listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// Windows named pipe, full name including `\.\pipe\`.
    NamedPipe(String),
    /// Unix socket path.
    UnixSocket(PathBuf),
}

impl Endpoint {
    /// The endpoint for the current user: `\.\pipe\dirscape-<SID>` on Windows,
    /// `<runtime dir>/dirscape.sock` elsewhere. Does not create or contact anything.
    pub fn for_current_user() -> Result<Endpoint> {
        Self::for_user(&current_user_id()?)
    }

    /// The endpoint every client (CLI, UI, tray, MCP) tries first. One definition so they and the
    /// service never disagree about the name.
    pub fn service_default() -> Result<Endpoint> {
        Self::for_current_user()
    }

    /// The endpoint of `user` (a SID string on Windows, ignored on Unix where only the calling
    /// user's runtime directory is reachable). A LocalSystem service uses this with the SID it
    /// recorded at install time, because its own SID is not the one clients derive.
    pub fn for_user(user: &str) -> Result<Endpoint> {
        #[cfg(windows)]
        {
            Ok(Endpoint::NamedPipe(imp::pipe_name_for_sid(user)?))
        }
        #[cfg(unix)]
        {
            let _ = user;
            let dirs = crate::dirs::DataDirs::discover()?;
            Ok(Endpoint::UnixSocket(dirs.runtime.join(SOCKET_FILE_NAME)))
        }
    }

    /// Human-readable form for logs and `ds status`.
    pub fn display(&self) -> String {
        match self {
            Endpoint::NamedPipe(n) => n.clone(),
            Endpoint::UnixSocket(p) => p.display().to_string(),
        }
    }
}

/// Who may connect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccessPolicy {
    /// Only the user running the listener (Unix: uid check; Windows: that user's SID +
    /// Administrators + SYSTEM).
    CurrentUserOnly,
    /// Windows service running as LocalSystem: allow this SID (the interactive user recorded at
    /// install time) plus Administrators and SYSTEM. On Unix equivalent to `CurrentUserOnly`.
    UserSid(String),
}

/// Identity of the other end of a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerIdentity {
    /// SID string (Windows) or decimal uid (Unix).
    pub user: String,
    pub pid: Option<u32>,
}

/// The current user as the string used in `AccessPolicy::UserSid` and `PeerIdentity::user`:
/// SID string on Windows, decimal uid on Unix.
pub fn current_user_id() -> Result<String> {
    imp::current_user_id()
}

/// A connected, blocking, bidirectional byte stream.
pub struct IpcStream {
    inner: imp::Stream,
}

impl IpcStream {
    /// Independent handle to the same connection (one thread reads, another writes).
    ///
    /// The read timeout is shared by all clones of one connection.
    pub fn try_clone(&self) -> Result<IpcStream> {
        Ok(IpcStream { inner: self.inner.try_clone()? })
    }
    pub fn peer(&self) -> Result<PeerIdentity> {
        self.inner.peer()
    }
    /// `None` = block forever. Reads then fail with `io::ErrorKind::TimedOut`/`WouldBlock`.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        self.inner.set_read_timeout(timeout)
    }
    /// Close both directions; unblocks a reader on another clone.
    ///
    /// Unix: a socket `shutdown(2)`, so the peer sees end-of-file after the data already sent.
    /// Windows: pending and future operations on every clone end at once (reads return `Ok(0)`,
    /// writes fail with `BrokenPipe`); a named pipe cannot be half-closed, so the peer sees
    /// end-of-file when the last clone is dropped.
    pub fn shutdown(&self) -> Result<()> {
        self.inner.shutdown()
    }
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        // Writes are unbuffered on both transports.
        Ok(())
    }
}

/// Server side. Dropping removes the socket file (Unix).
pub struct IpcListener {
    inner: imp::Listener,
}

impl IpcListener {
    /// Create the endpoint with the access policy applied atomically (no window where it is open
    /// to others). Fails with `SysError::Conflict` if another listener owns the endpoint.
    pub fn bind(endpoint: &Endpoint, policy: &AccessPolicy) -> Result<IpcListener> {
        Ok(IpcListener { inner: imp::Listener::bind(endpoint, policy)? })
    }
    pub fn endpoint(&self) -> &Endpoint {
        self.inner.endpoint()
    }
    /// Wait up to `timeout` for a client. `Ok(None)` on timeout, so server loops can poll a
    /// `CancelToken`. Connections from other users are closed and not returned.
    pub fn accept_timeout(&self, timeout: Duration) -> Result<Option<IpcStream>> {
        Ok(self.inner.accept_timeout(timeout)?.map(|inner| IpcStream { inner }))
    }
}

/// Client side: connect to a listening service. Fails fast with `io::ErrorKind::NotFound` /
/// `ConnectionRefused` (wrapped in `SysError::Io`) when nothing listens; retries busy pipes up to
/// `timeout`.
pub fn connect(endpoint: &Endpoint, timeout: Duration) -> Result<IpcStream> {
    Ok(IpcStream { inner: imp::connect(endpoint, timeout)? })
}

/// Reject SID strings that could carry SDDL syntax. Pure; used by the Windows backend and
/// tested everywhere.
#[cfg(any(windows, test))]
pub(crate) fn is_plain_sid_string(s: &str) -> bool {
    s.len() >= 5
        && s.len() <= 184
        && s.starts_with("S-1-")
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests;
