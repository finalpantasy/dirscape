//! Linux process-attributed writes through fanotify.
//!
//! A privileged (CAP_SYS_ADMIN) process can ask the kernel for `FAN_MODIFY` events on a whole
//! file system (`FAN_MARK_FILESYSTEM`, kernel 4.20+) or, failing that, on a mount. Each event
//! carries the writer's pid and an open file descriptor of the file; the path comes from
//! `/proc/self/fd/<fd>`. fanotify does not report byte counts, so the bytes of an event are the
//! growth of the file since the last event we saw for it (0 for the first sighting or when the
//! file was overwritten in place); the feed turns these into bytes/sec.
//!
//! The kernel-facing loop is thin; event parsing and byte accounting are plain functions with
//! unit tests.

use crate::live::LiveWriteFeed;
use crate::source::{Attribution, SourceHandle, SourceStatus, Unavailable};
use dirscape_core::util::now_micros;
use dirscape_core::WriteEvent;
use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const META_LEN: usize = 24;
const FAN_MODIFY: u64 = libc::FAN_MODIFY;
const FAN_Q_OVERFLOW: u64 = libc::FAN_Q_OVERFLOW;

/// One `fanotify_event_metadata` record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawEvent {
    pub mask: u64,
    /// Open descriptor of the file (the receiver must close it), or -1.
    pub fd: i32,
    pub pid: i32,
}

/// Split a `read()` buffer into events. Stops at the first malformed or foreign-version record.
pub fn parse_events(buf: &[u8]) -> Vec<RawEvent> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while buf.len() - off >= META_LEN {
        let b = &buf[off..];
        let event_len = u32::from_le_bytes(b[0..4].try_into().unwrap()) as usize;
        let vers = b[4];
        let meta_len = u16::from_le_bytes(b[6..8].try_into().unwrap()) as usize;
        if vers != libc::FANOTIFY_METADATA_VERSION || meta_len < META_LEN || event_len < meta_len || event_len > b.len() {
            break;
        }
        out.push(RawEvent {
            mask: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            fd: i32::from_le_bytes(b[16..20].try_into().unwrap()),
            pid: i32::from_le_bytes(b[20..24].try_into().unwrap()),
        });
        off += event_len;
    }
    out
}

/// Per-file size memory that turns "file modified" into "file grew by N bytes".
pub struct GrowthTracker {
    sizes: HashMap<PathBuf, u64>,
    cap: usize,
}

impl GrowthTracker {
    pub fn new(cap: usize) -> Self {
        GrowthTracker { sizes: HashMap::new(), cap }
    }

    /// Bytes gained since the previous sighting (0 on first sight, shrink or equal size).
    pub fn bytes(&mut self, path: &Path, size: u64) -> u64 {
        if self.sizes.len() >= self.cap && !self.sizes.contains_key(path) {
            self.sizes.clear();
        }
        match self.sizes.insert(path.to_path_buf(), size) {
            Some(prev) if size > prev => size - prev,
            _ => 0,
        }
    }
}

struct ProcNames {
    map: HashMap<i32, (String, Instant)>,
}

impl ProcNames {
    fn name(&mut self, pid: i32) -> Option<String> {
        if let Some((n, t)) = self.map.get(&pid) {
            if t.elapsed() < Duration::from_secs(10) {
                return Some(n.clone());
            }
        }
        let n = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let n = n.trim().to_string();
        if self.map.len() > 4096 {
            self.map.clear();
        }
        self.map.insert(pid, (n.clone(), Instant::now()));
        Some(n)
    }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Start the fanotify reader. `roots` are marked as whole file systems (falling back to
/// mounts); an empty list marks `/`.
pub fn start(feed: LiveWriteFeed, roots: &[PathBuf]) -> Result<SourceHandle, Unavailable> {
    let flags = libc::FAN_CLOEXEC | libc::FAN_CLASS_NOTIF | libc::FAN_NONBLOCK;
    let event_flags = (libc::O_RDONLY | libc::O_LARGEFILE | libc::O_CLOEXEC) as libc::c_uint;
    // SAFETY: plain syscall wrapper with integer arguments.
    let fd = unsafe { libc::fanotify_init(flags, event_flags) };
    if fd < 0 {
        let e = errno();
        let msg = std::io::Error::from_raw_os_error(e).to_string();
        return Err(match e {
            libc::EPERM | libc::EACCES => Unavailable::NeedsPrivilege(format!("fanotify_init: {msg}")),
            libc::ENOSYS => Unavailable::Unsupported("this kernel has no fanotify"),
            _ => Unavailable::Failed(format!("fanotify_init: {msg}")),
        });
    }
    let default_root = [PathBuf::from("/")];
    let targets: &[PathBuf] = if roots.is_empty() { &default_root } else { roots };
    let mut marked = 0;
    let mut last_err = String::new();
    for r in targets {
        let Ok(c) = CString::new(r.as_os_str().as_bytes()) else { continue };
        let mut ok = false;
        for scope in [libc::FAN_MARK_FILESYSTEM, libc::FAN_MARK_MOUNT] {
            // SAFETY: `fd` is a valid fanotify descriptor and `c` is NUL-terminated.
            let rc = unsafe {
                libc::fanotify_mark(fd, libc::FAN_MARK_ADD | scope, FAN_MODIFY, libc::AT_FDCWD, c.as_ptr())
            };
            if rc == 0 {
                ok = true;
                break;
            }
            last_err = format!("fanotify_mark({}): {}", r.display(), std::io::Error::last_os_error());
        }
        if ok {
            marked += 1;
        }
    }
    if marked == 0 {
        // SAFETY: closing the descriptor we opened.
        unsafe { libc::close(fd) };
        return Err(Unavailable::Failed(last_err));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = stop.clone();
    let join = std::thread::Builder::new()
        .name("dirscape-fanotify".into())
        .spawn(move || run(fd, feed, stop_t))
        .map_err(|e| {
            // SAFETY: the thread never started, so we still own the descriptor.
            unsafe { libc::close(fd) };
            Unavailable::Failed(format!("thread: {e}"))
        })?;
    Ok(SourceHandle::new(
        SourceStatus { attribution: Attribution::Process, source: "fanotify" },
        Box::new(move || stop.store(true, Ordering::SeqCst)),
        join,
    ))
}

fn run(fd: i32, feed: LiveWriteFeed, stop: Arc<AtomicBool>) {
    let me = std::process::id() as i32;
    let mut buf = vec![0u8; 64 * 1024];
    let mut growth = GrowthTracker::new(65_536);
    let mut names = ProcNames { map: HashMap::new() };
    let mut batch: Vec<WriteEvent> = Vec::new();
    let mut last_flush = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd, bounded timeout so `stop` is honored promptly.
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        if rc > 0 && pfd.revents & libc::POLLIN != 0 {
            // SAFETY: reading into our own buffer from our own descriptor.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                for ev in parse_events(&buf[..n as usize]) {
                    if ev.mask & FAN_Q_OVERFLOW != 0 || ev.fd < 0 {
                        continue;
                    }
                    if ev.mask & FAN_MODIFY != 0 && ev.pid != me {
                        if let Some(e) = describe(ev, &mut growth, &mut names) {
                            batch.push(e);
                        }
                    }
                    // SAFETY: the kernel gave us this descriptor; each is closed exactly once.
                    unsafe { libc::close(ev.fd) };
                }
            }
        }
        if !batch.is_empty() && (batch.len() >= 256 || last_flush.elapsed() >= Duration::from_millis(50)) {
            feed.publish(&batch);
            batch.clear();
            last_flush = Instant::now();
        }
    }
    if !batch.is_empty() {
        feed.publish(&batch);
    }
    // SAFETY: closing the descriptor this thread owns.
    unsafe { libc::close(fd) };
}

fn describe(ev: RawEvent, growth: &mut GrowthTracker, names: &mut ProcNames) -> Option<WriteEvent> {
    let link = std::fs::read_link(format!("/proc/self/fd/{}", ev.fd)).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `ev.fd` is open and `st` is a valid out-pointer.
    if unsafe { libc::fstat(ev.fd, &mut st) } != 0 {
        return None;
    }
    // Only regular files are writes we care about.
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return None;
    }
    let path = clean_deleted(link);
    let bytes = growth.bytes(&path, st.st_size.max(0) as u64);
    Some(WriteEvent {
        at: now_micros(),
        path,
        bytes,
        pid: Some(ev.pid as u32),
        process: names.name(ev.pid),
    })
}

/// `/proc/self/fd` links of unlinked files end in " (deleted)".
fn clean_deleted(p: PathBuf) -> PathBuf {
    let s = p.as_os_str().as_bytes();
    match s.strip_suffix(b" (deleted)") {
        Some(rest) => PathBuf::from(std::ffi::OsStr::from_bytes(rest)),
        None => p,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(mask: u64, fd: i32, pid: i32, extra: usize) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&((META_LEN + extra) as u32).to_le_bytes());
        v.push(libc::FANOTIFY_METADATA_VERSION);
        v.push(0);
        v.extend_from_slice(&(META_LEN as u16).to_le_bytes());
        v.extend_from_slice(&mask.to_le_bytes());
        v.extend_from_slice(&fd.to_le_bytes());
        v.extend_from_slice(&pid.to_le_bytes());
        v.extend(std::iter::repeat_n(0u8, extra));
        v
    }

    #[test]
    fn parses_back_to_back_records() {
        let mut buf = record(FAN_MODIFY, 7, 1234, 0);
        buf.extend(record(FAN_Q_OVERFLOW, -1, 0, 0));
        buf.extend(record(FAN_MODIFY, 9, 55, 16)); // trailing info record is skipped by event_len
        buf.extend(record(FAN_MODIFY, 11, 66, 0));
        let evs = parse_events(&buf);
        assert_eq!(evs.len(), 4);
        assert_eq!(evs[0], RawEvent { mask: FAN_MODIFY, fd: 7, pid: 1234 });
        assert_eq!(evs[1].fd, -1);
        assert_eq!(evs[2].pid, 55);
        assert_eq!(evs[3].fd, 11);
    }

    #[test]
    fn rejects_garbage_and_truncation() {
        assert!(parse_events(&[]).is_empty());
        assert!(parse_events(&[1, 2, 3]).is_empty());
        let mut buf = record(FAN_MODIFY, 7, 1, 0);
        buf[4] = 2; // wrong metadata version
        assert!(parse_events(&buf).is_empty());
        let good = record(FAN_MODIFY, 7, 1, 0);
        assert!(parse_events(&good[..good.len() - 1]).is_empty());
        let mut lying = record(FAN_MODIFY, 7, 1, 0);
        lying[0..4].copy_from_slice(&1000u32.to_le_bytes());
        assert!(parse_events(&lying).is_empty());
    }

    #[test]
    fn growth_accounting() {
        let mut g = GrowthTracker::new(2);
        let p = Path::new("/a");
        assert_eq!(g.bytes(p, 100), 0, "first sighting is unknown");
        assert_eq!(g.bytes(p, 350), 250);
        assert_eq!(g.bytes(p, 350), 0);
        assert_eq!(g.bytes(p, 10), 0, "truncation is not a write of bytes");
        assert_eq!(g.bytes(p, 40), 30);
        // Cap: new paths evict everything rather than growing without bound.
        g.bytes(Path::new("/b"), 1);
        g.bytes(Path::new("/c"), 1);
        assert!(g.sizes.len() <= 2);
    }

    #[test]
    fn deleted_suffix_is_stripped() {
        assert_eq!(clean_deleted(PathBuf::from("/tmp/x (deleted)")), PathBuf::from("/tmp/x"));
        assert_eq!(clean_deleted(PathBuf::from("/tmp/x")), PathBuf::from("/tmp/x"));
    }
}
