//! Shared Unix plumbing for the per-user service backends (launchd, systemd) and the signal
//! based supervisor. The backends take a [`Layout`] and a [`Ctl`], so their flows are unit-tested
//! with a fake `launchctl` / `systemctl` and a temp home directory on any Unix.

use super::{InstallOutcome, ServiceSpec, ServiceState};
use crate::{Result, SysError};
use dirscape_core::CancelToken;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

// ---------------------------------------------------------------------------------------------
// Locations
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct Layout {
    /// Used by launchd (`~/Library/LaunchAgents`).
    #[allow(dead_code)]
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME` or `~/.config`. Used by systemd.
    #[allow(dead_code)]
    pub config_home: PathBuf,
    pub uid: u32,
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

fn passwd_home(uid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0u8; 4096];
    loop {
        // SAFETY: zeroed passwd is a valid out-parameter for getpwuid_r.
        let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
        let mut res: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: all pointers are valid for the sizes passed; `buf` outlives the use of `pw`.
        let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
        if rc == libc::ERANGE && buf.len() < (1 << 20) {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || res.is_null() || pw.pw_dir.is_null() {
            return None;
        }
        // SAFETY: on success pw_dir points at a NUL-terminated string inside `buf`.
        let dir = unsafe { std::ffi::CStr::from_ptr(pw.pw_dir) };
        let p = PathBuf::from(OsStr::from_bytes(dir.to_bytes()));
        return p.is_absolute().then_some(p);
    }
}

impl Layout {
    pub(crate) fn from_env() -> Result<Layout> {
        let uid = euid();
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| passwd_home(uid))
            .ok_or_else(|| SysError::Other("cannot determine the home directory".into()))?;
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        Ok(Layout { home, config_home, uid })
    }
}

// ---------------------------------------------------------------------------------------------
// Running `launchctl` / `systemctl`
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub(crate) struct CmdOut {
    /// `None` when killed by a signal.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOut {
    pub(crate) fn ok(&self) -> bool {
        self.code == Some(0)
    }
    /// First non-empty line of stderr (or stdout), for messages.
    pub(crate) fn detail(&self) -> String {
        let text = if self.stderr.trim().is_empty() { &self.stdout } else { &self.stderr };
        text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(200).collect()
    }
}

pub(crate) trait Ctl {
    /// `Err` only when the program could not be started at all.
    fn run(&self, program: &str, args: &[&str]) -> io::Result<CmdOut>;
}

pub(crate) struct SystemCtl;

impl Ctl for SystemCtl {
    fn run(&self, program: &str, args: &[&str]) -> io::Result<CmdOut> {
        let out = Command::new(program).args(args).stdin(Stdio::null()).output()?;
        Ok(CmdOut {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Write `contents` to `path` through a temp sibling and a rename, creating the directory.
pub(crate) fn write_file_atomic(path: &Path, contents: &str, mode: u32) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().ok_or_else(|| SysError::Other(format!("{} has no directory", path.display())))?;
    std::fs::create_dir_all(dir)?;
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp{}", std::process::id()));
    let tmp = dir.join(tmp_name);
    let result = (|| -> io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(Into::into)
}

// ---------------------------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------------------------

#[cfg(target_os = "macos")]
use super::launchd as backend;
#[cfg(not(target_os = "macos"))]
use super::systemd as backend;

pub(super) fn install(spec: &ServiceSpec) -> Result<InstallOutcome> {
    backend::install(&Layout::from_env()?, &SystemCtl, spec)
}

pub(super) fn uninstall(name: &str) -> Result<()> {
    backend::uninstall(&Layout::from_env()?, &SystemCtl, name)
}

pub(super) fn start(name: &str) -> Result<()> {
    backend::start(&Layout::from_env()?, &SystemCtl, name)
}

pub(super) fn stop(name: &str) -> Result<()> {
    backend::stop(&Layout::from_env()?, &SystemCtl, name)
}

pub(super) fn status(name: &str) -> Result<ServiceState> {
    backend::status(&Layout::from_env()?, &SystemCtl, name)
}

pub(super) fn interactive_user_id() -> Result<String> {
    Ok(euid().to_string())
}

pub(super) fn installed_user_id(_name: &str) -> Result<Option<String>> {
    Ok(Some(euid().to_string()))
}

// ---------------------------------------------------------------------------------------------
// Signals: SIGINT/SIGTERM/SIGHUP cancel the token
// ---------------------------------------------------------------------------------------------

/// Write end of the self-pipe the signal handler pokes. Only one supervisor runs at a time.
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);
static ACTIVE: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: documented to return the calling thread's errno location.
    unsafe { libc::__errno_location() }
}
#[cfg(not(target_os = "linux"))]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: documented to return the calling thread's errno location.
    unsafe { libc::__error() }
}

extern "C" fn on_signal(_sig: libc::c_int) {
    // SAFETY: only async-signal-safe calls: errno save/restore, an atomic load and write(2).
    unsafe {
        let saved = *errno_ptr();
        let fd = WAKE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let byte = 1u8;
            libc::write(fd, (&byte as *const u8).cast(), 1);
        }
        *errno_ptr() = saved;
    }
}

const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

struct Installed {
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

fn install_handlers() -> io::Result<Installed> {
    let mut previous = Vec::new();
    for sig in SIGNALS {
        // SAFETY: zeroed sigaction is valid; the handler is an `extern "C" fn(c_int)` that only
        // uses async-signal-safe calls.
        let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
        act.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
        act.sa_flags = libc::SA_RESTART;
        // SAFETY: `act.sa_mask` is a valid sigset_t to initialize.
        unsafe { libc::sigemptyset(&mut act.sa_mask) };
        // SAFETY: zeroed sigaction receives the previous disposition.
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are valid for the call.
        if unsafe { libc::sigaction(sig, &act, &mut old) } != 0 {
            let err = io::Error::last_os_error();
            restore_handlers(&Installed { previous });
            return Err(err);
        }
        previous.push((sig, old));
    }
    Ok(Installed { previous })
}

fn restore_handlers(h: &Installed) {
    for (sig, old) in &h.previous {
        // SAFETY: `old` is a disposition previously returned by sigaction.
        unsafe { libc::sigaction(*sig, old, std::ptr::null_mut()) };
    }
}

pub(super) fn run_under_supervisor(
    _name: &str,
    body: Box<dyn FnOnce(CancelToken) -> i32 + Send>,
) -> Result<i32> {
    if ACTIVE.swap(true, Ordering::SeqCst) {
        return Err(SysError::Other("a service supervisor is already running in this process".into()));
    }
    let result = supervise(body);
    ACTIVE.store(false, Ordering::SeqCst);
    result
}

fn supervise(body: Box<dyn FnOnce(CancelToken) -> i32 + Send>) -> Result<i32> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` has room for the two descriptors pipe(2) writes.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let (rd, wr) = (fds[0], fds[1]);
    for fd in [rd, wr] {
        // SAFETY: fcntl on descriptors we own.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
    // SAFETY: nonblocking write end so the handler can never stall.
    unsafe {
        let flags = libc::fcntl(wr, libc::F_GETFL);
        libc::fcntl(wr, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    WAKE_FD.store(wr, Ordering::SeqCst);
    let handlers = match install_handlers() {
        Ok(h) => h,
        Err(e) => {
            WAKE_FD.store(-1, Ordering::SeqCst);
            // SAFETY: closing descriptors opened above.
            unsafe {
                libc::close(rd);
                libc::close(wr);
            }
            return Err(e.into());
        }
    };

    let token = CancelToken::new();
    let watcher = {
        let token = token.clone();
        std::thread::Builder::new().name("dirscape-signals".into()).spawn(move || {
            let mut byte = 0u8;
            loop {
                // SAFETY: reading one byte into a valid buffer from the pipe's read end.
                let n = unsafe { libc::read(rd, (&mut byte as *mut u8).cast(), 1) };
                if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // 1 = a signal arrived, 2 = the body finished and we are being told to leave.
                if n == 1 && byte == 1 {
                    token.cancel();
                    continue;
                }
                break;
            }
        })
    };
    let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(token))).unwrap_or(101);

    restore_handlers(&handlers);
    WAKE_FD.store(-1, Ordering::SeqCst);
    // SAFETY: tell the watcher to leave (byte 2), then close both ends once it is gone.
    unsafe {
        let stop = 2u8;
        libc::write(wr, (&stop as *const u8).cast(), 1);
    }
    if let Ok(w) = watcher {
        let _ = w.join();
    }
    // SAFETY: closing descriptors opened above; nothing else uses them now.
    unsafe {
        libc::close(rd);
        libc::close(wr);
    }
    Ok(code)
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    /// Records every call and answers from a script; unscripted calls succeed with no output.
    #[derive(Default)]
    pub(crate) struct FakeCtl {
        pub calls: RefCell<Vec<String>>,
        replies: RefCell<VecDeque<(String, io::Result<CmdOut>)>>,
    }

    impl FakeCtl {
        /// The next call whose command line contains `needle` gets `reply`.
        pub(crate) fn when(&self, needle: &str, reply: io::Result<CmdOut>) -> &Self {
            self.replies.borrow_mut().push_back((needle.to_string(), reply));
            self
        }
        pub(crate) fn lines(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    pub(crate) fn out(code: i32, stdout: &str, stderr: &str) -> CmdOut {
        CmdOut { code: Some(code), stdout: stdout.into(), stderr: stderr.into() }
    }

    impl Ctl for FakeCtl {
        fn run(&self, program: &str, args: &[&str]) -> io::Result<CmdOut> {
            let line = format!("{program} {}", args.join(" "));
            self.calls.borrow_mut().push(line.clone());
            let mut replies = self.replies.borrow_mut();
            if let Some(pos) = replies.iter().position(|(n, _)| line.contains(n.as_str())) {
                return replies.remove(pos).unwrap().1;
            }
            Ok(out(0, "", ""))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn supervisor_returns_the_body_exit_code_and_reuses_cleanly() {
        let _g = super::tests_lock();
        assert_eq!(run_under_supervisor("t", Box::new(|_| 7)).unwrap(), 7);
        assert_eq!(run_under_supervisor("t", Box::new(|_| 0)).unwrap(), 0);
        assert_eq!(WAKE_FD.load(Ordering::SeqCst), -1);
    }

    #[test]
    fn a_panicking_body_becomes_exit_code_101() {
        let _g = super::tests_lock();
        let code = run_under_supervisor("t", Box::new(|_| panic!("boom"))).unwrap();
        assert_eq!(code, 101);
    }

    #[test]
    fn sigterm_cancels_the_token_and_the_old_handler_returns() {
        let _g = super::tests_lock();
        // SAFETY: reading the current disposition without changing it.
        let before = unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut old);
            old.sa_sigaction
        };
        let code = run_under_supervisor(
            "t",
            Box::new(|token| {
                let t0 = std::time::Instant::now();
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(150));
                    // SAFETY: signalling our own process; a handler is installed meanwhile.
                    unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
                });
                while !token.is_cancelled() && t0.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if token.is_cancelled() { 3 } else { 4 }
            }),
        )
        .unwrap();
        assert_eq!(code, 3, "SIGTERM must cancel the token");
        // SAFETY: as above.
        let after = unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut old);
            old.sa_sigaction
        };
        assert_eq!(before, after, "previous SIGTERM disposition restored");
    }

    #[test]
    fn a_second_supervisor_is_refused() {
        let _g = super::tests_lock();
        let inner = std::sync::Arc::new(std::sync::Mutex::new(None));
        let i2 = inner.clone();
        run_under_supervisor(
            "t",
            Box::new(move |_| {
                *i2.lock().unwrap() = Some(run_under_supervisor("t", Box::new(|_| 0)).is_err());
                0
            }),
        )
        .unwrap();
        assert_eq!(*inner.lock().unwrap(), Some(true));
    }

    #[test]
    fn layout_prefers_absolute_xdg_and_home() {
        let l = Layout::from_env().unwrap();
        assert!(l.home.is_absolute());
        assert!(l.config_home.is_absolute());
    }

    #[test]
    fn atomic_write_replaces_and_sets_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a/b/x.conf");
        write_file_atomic(&p, "one", 0o644).unwrap();
        write_file_atomic(&p, "two", 0o644).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "two");
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o644);
        let leftovers: Vec<_> = std::fs::read_dir(p.parent().unwrap()).unwrap().flatten().collect();
        assert_eq!(leftovers.len(), 1);
    }
}

/// Signal tests share process-wide state; run them one at a time.
#[cfg(test)]
fn tests_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
