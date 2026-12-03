//! Unix domain socket transport (macOS and Linux).
//!
//! Security model, outermost first:
//! 1. the socket lives in a directory owned by the current user with mode 0700, so nobody else can
//!    even resolve the path;
//! 2. the socket file itself is mode 0600;
//! 3. every accepted connection is checked with `SO_PEERCRED` / `getpeereid`: only the same
//!    effective uid is returned from `accept_timeout`.

use super::{AccessPolicy, Endpoint, PeerIdentity};
use crate::{Result, SysError};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) fn current_user_id() -> Result<String> {
    Ok(euid().to_string())
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

pub struct Stream {
    sock: UnixStream,
}

impl Stream {
    pub fn try_clone(&self) -> Result<Stream> {
        Ok(Stream { sock: self.sock.try_clone()? })
    }

    pub fn peer(&self) -> Result<PeerIdentity> {
        let (uid, pid) = peer_credentials(self.sock.as_raw_fd())?;
        Ok(PeerIdentity { user: uid.to_string(), pid })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        // A zero timeout is rejected by std; the closest meaning is "return at once".
        let timeout = timeout.map(|d| if d.is_zero() { Duration::from_millis(1) } else { d });
        self.sock.set_read_timeout(timeout)?;
        Ok(())
    }

    pub fn shutdown(&self) -> Result<()> {
        match self.sock.shutdown(std::net::Shutdown::Both) {
            Ok(()) => Ok(()),
            // Already closed by the peer: the goal (closed) is met.
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.sock).read(buf)
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        (&self.sock).write(buf)
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_credentials(fd: RawFd) -> Result<(u32, Option<u32>)> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes and `len` holds the size of `cred`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let pid = if cred.pid > 0 { Some(cred.pid as u32) } else { None };
    Ok((cred.uid, pid))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn peer_credentials(fd: RawFd) -> Result<(u32, Option<u32>)> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: both out-pointers are valid for writes.
    let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // macOS: LOCAL_PEERPID (level SOL_LOCAL = 0, option 0x002) returns the peer pid.
    #[cfg(target_os = "macos")]
    let pid = {
        const SOL_LOCAL: libc::c_int = 0;
        const LOCAL_PEERPID: libc::c_int = 0x002;
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: `pid` and `len` are valid for writes and `len` holds the size of `pid`.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                SOL_LOCAL,
                LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if rc == 0 && pid > 0 { Some(pid as u32) } else { None }
    };
    #[cfg(not(target_os = "macos"))]
    let pid = None;
    Ok((uid, pid))
}

pub struct Listener {
    listener: UnixListener,
    path: PathBuf,
    endpoint: Endpoint,
    /// Held for the life of the listener: serializes binders of the same socket path.
    _lock: File,
}

fn lock_path(sock: &Path) -> PathBuf {
    let mut name = sock.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".lock");
    sock.with_file_name(name)
}

/// The directory must be ours and closed to everyone else. Creates it (0700) when missing and
/// tightens a directory we own; refuses one that belongs to someone else.
fn ensure_private_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let md = std::fs::metadata(dir)?;
    if !md.is_dir() {
        return Err(SysError::Other(format!("{} is not a directory", dir.display())));
    }
    if md.uid() != euid() {
        return Err(SysError::AccessDenied(format!(
            "{} is owned by another user (uid {})",
            dir.display(),
            md.uid()
        )));
    }
    if md.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

impl Listener {
    pub fn bind(endpoint: &Endpoint, _policy: &AccessPolicy) -> Result<Listener> {
        // Every policy means "same uid" here, see `AccessPolicy` docs.
        let path = match endpoint {
            Endpoint::UnixSocket(p) => p.clone(),
            Endpoint::NamedPipe(n) => {
                return Err(SysError::Unsupported(format!("named pipe {n} on a Unix OS")));
            }
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| SysError::Other(format!("socket path {} has no directory", path.display())))?;
        ensure_private_dir(parent)?;

        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(lock_path(&path))?;
        // SAFETY: the fd belongs to `lock`, which outlives the call.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::WouldBlock {
                Err(SysError::Conflict(path))
            } else {
                Err(err.into())
            };
        }

        match std::fs::symlink_metadata(&path) {
            Ok(md) if md.file_type().is_socket() => match UnixStream::connect(&path) {
                // Somebody without our lock (an older build, another tool) is listening.
                Ok(_) => return Err(SysError::Conflict(path)),
                Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound) => {
                    // Stale file left by a crashed listener.
                    std::fs::remove_file(&path)?;
                }
                Err(e) => return Err(e.into()),
            },
            // Never delete something that is not a socket.
            Ok(_) => return Err(SysError::Conflict(path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let listener = UnixListener::bind(&path)?;
        // The directory is 0700, so nobody could reach the socket in this instant.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Listener { listener, endpoint: Endpoint::UnixSocket(path.clone()), path, _lock: lock })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn accept_timeout(&self, timeout: Duration) -> Result<Option<Stream>> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !self.wait_readable(remaining)? {
                return Ok(None);
            }
            match self.listener.accept() {
                Ok((sock, _)) => {
                    // BSD-derived systems let the accepted socket inherit O_NONBLOCK.
                    sock.set_nonblocking(false)?;
                    match peer_credentials(sock.as_raw_fd()) {
                        Ok((uid, _)) if uid == euid() => return Ok(Some(Stream { sock })),
                        // Another user or unknown identity: close and keep waiting.
                        _ => drop(sock),
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                Err(e) => return Err(e.into()),
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }

    /// `poll(2)` the listening socket; true when a connection is waiting.
    fn wait_readable(&self, timeout: Duration) -> Result<bool> {
        let mut pfd = libc::pollfd { fd: self.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        let rc = unsafe_poll(&mut pfd, ms);
        match rc {
            n if n > 0 => Ok(true),
            0 => Ok(false),
            _ => {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted { Ok(true) } else { Err(err.into()) }
            }
        }
    }
}

fn unsafe_poll(pfd: &mut libc::pollfd, ms: libc::c_int) -> libc::c_int {
    // SAFETY: `pfd` points at exactly one valid pollfd.
    unsafe { libc::poll(pfd, 1, ms) }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(super) fn connect(endpoint: &Endpoint, _timeout: Duration) -> Result<Stream> {
    let path = match endpoint {
        Endpoint::UnixSocket(p) => p,
        Endpoint::NamedPipe(n) => {
            return Err(SysError::Unsupported(format!("named pipe {n} on a Unix OS")));
        }
    };
    let sock = UnixStream::connect(path)?;
    // The directory is private, but verify who answered anyway: our own uid, or root.
    if let Ok((uid, _)) = peer_credentials(sock.as_raw_fd()) {
        if uid != euid() && uid != 0 {
            return Err(SysError::AccessDenied(format!(
                "{} is served by uid {uid}, not the current user",
                path.display()
            )));
        }
    }
    Ok(Stream { sock })
}
