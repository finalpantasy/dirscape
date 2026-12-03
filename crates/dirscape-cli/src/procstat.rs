//! Run a child process and measure it: wall time, peak memory (where the OS lets us read it),
//! and how many bytes it wrote to stdout. Used by `ds bench` for competitor tools and shell
//! baselines. Never kills anything except the child it started, by PID.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Measured {
    pub wall: Duration,
    pub status: Option<ExitStatus>,
    pub timed_out: bool,
    /// Highest working set / resident size seen while it ran (`None` if this OS cannot say).
    pub peak_rss: Option<u64>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub stdout_bytes: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    pub stdout_head: Vec<u8>,
}

impl Measured {
    pub fn ok(&self) -> bool {
        !self.timed_out && self.status.is_some_and(|s| s.success())
    }
}

/// Where `name` is on PATH (or in `extra` folders), if anywhere.
pub fn find_exe(name: &str, extra: &[&str]) -> Option<PathBuf> {
    let file = if cfg!(windows) && !name.to_ascii_lowercase().ends_with(".exe") { format!("{name}.exe") } else { name.to_string() };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    dirs.extend(extra.iter().map(PathBuf::from));
    dirs.into_iter().map(|d| d.join(&file)).find(|p| p.is_file())
}

/// Run `cmd` to completion (or `timeout`), measuring it. Stdout is counted (and the first
/// `keep_head` bytes kept), stderr discarded, stdin closed.
pub fn run_measured(cmd: &mut Command, timeout: Duration, keep_head: usize) -> std::io::Result<Measured> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let start = Instant::now();
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let mut stdout = child.stdout.take().expect("piped");

    let counted = Arc::new(AtomicU64::new(0));
    let head = Arc::new(Mutex::new(Vec::<u8>::new()));
    let reader = {
        let (counted, head) = (counted.clone(), head.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        counted.fetch_add(n as u64, Ordering::Relaxed);
                        let mut h = head.lock().unwrap_or_else(|e| e.into_inner());
                        if h.len() < keep_head {
                            let take = (keep_head - h.len()).min(n);
                            h.extend_from_slice(&buf[..take]);
                        }
                    }
                }
            }
        })
    };

    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let timed_out = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicU64::new(0));
    let watcher = {
        let (done, timed_out, peak) = (done.clone(), timed_out.clone(), peak.clone());
        #[cfg(windows)]
        let handle = {
            use std::os::windows::io::AsRawHandle;
            child.as_raw_handle() as usize
        };
        std::thread::spawn(move || {
            let deadline = Instant::now() + timeout;
            let (lock, cv) = &*done;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if *finished {
                    return;
                }
                #[cfg(windows)]
                sample_peak_windows(handle, &peak);
                #[cfg(not(windows))]
                sample_peak_unix(pid, &peak);
                let now = Instant::now();
                if now >= deadline {
                    timed_out.store(true, Ordering::SeqCst);
                    kill_pid(pid);
                    return;
                }
                let wait = (deadline - now).min(Duration::from_millis(15));
                finished = cv.wait_timeout(finished, wait).unwrap_or_else(|e| e.into_inner()).0;
            }
        })
    };

    let status = child.wait().ok();
    let wall = start.elapsed();
    {
        let (lock, cv) = &*done;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
    }
    let _ = watcher.join();
    let _ = reader.join();
    let p = peak.load(Ordering::Relaxed);
    let head = head.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Ok(Measured {
        wall,
        status,
        timed_out: timed_out.load(Ordering::SeqCst),
        peak_rss: if cfg!(any(windows, target_os = "linux")) && p > 0 { Some(p) } else { None },
        stdout_bytes: counted.load(Ordering::Relaxed),
        stdout_head: head,
    })
}

#[cfg(windows)]
fn sample_peak_windows(handle: usize, peak: &AtomicU64) {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    // SAFETY: `handle` is the live child's process handle owned by the caller's `Child`, which
    // outlives the watcher thread (joined before the Child is dropped); the struct is plain data.
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(handle as _, &mut c, c.cb) != 0 {
            peak.fetch_max(c.PeakWorkingSetSize as u64, Ordering::Relaxed);
        }
    }
}

#[cfg(not(windows))]
fn sample_peak_unix(pid: u32, peak: &AtomicU64) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
            for line in s.lines() {
                if let Some(rest) = line.strip_prefix("VmHWM:") {
                    let kb: u64 = rest.trim().trim_end_matches("kB").trim().parse().unwrap_or(0);
                    peak.fetch_max(kb * 1024, Ordering::Relaxed);
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, peak);
    }
}

/// Kill the child we started and everything it started, by PID (never by name). On Windows that
/// is `taskkill /PID <pid> /T /F`; on Unix the child leads its own process group (`run_measured`
/// and `run_capture` spawn it that way) and the whole group gets SIGKILL.
fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status();
    }
    #[cfg(unix)]
    {
        // SAFETY: kill(2) on the process group of a child this program spawned with
        // `process_group(0)` and has not yet reaped (its PID cannot have been reused), then on
        // the child alone in case it was not a group leader.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

/// One finished (or timed-out) command with its stdout and stderr, as a person or agent would
/// see them together.
#[derive(Debug, Clone)]
pub struct Captured {
    pub wall: Duration,
    pub timed_out: bool,
    pub exit: Option<i32>,
    /// Every byte written to stdout and stderr.
    pub bytes: u64,
    /// The first `keep` bytes of stdout, then of stderr.
    pub head: Vec<u8>,
}

/// Run `cmd` for at most `timeout`. Both pipes are read to the end (or until the kill), and the
/// whole process tree is killed by PID at the deadline. A timed-out command's output is whatever
/// it had written by then, so its size is a lower bound.
pub fn run_capture(cmd: &mut Command, timeout: Duration, keep: usize) -> std::io::Result<Captured> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let start = Instant::now();
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let mut readers = Vec::new();
    let counted = Arc::new(AtomicU64::new(0));
    for pipe in [child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>), child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>)]
        .into_iter()
        .flatten()
    {
        let counted = counted.clone();
        readers.push(std::thread::spawn(move || {
            let mut pipe = pipe;
            let mut head = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        counted.fetch_add(n as u64, Ordering::Relaxed);
                        if head.len() < keep {
                            let take = (keep - head.len()).min(n);
                            head.extend_from_slice(&buf[..take]);
                        }
                    }
                }
            }
            head
        }));
    }
    let mut timed_out = false;
    let status = loop {
        match child.try_wait()? {
            Some(s) => break Some(s),
            None if start.elapsed() >= timeout => {
                timed_out = true;
                kill_pid(pid);
                break child.wait().ok();
            }
            None => std::thread::sleep(Duration::from_millis(15)),
        }
    };
    let wall = start.elapsed();
    let mut head = Vec::new();
    for r in readers {
        if let Ok(h) = r.join() {
            head.extend_from_slice(&h);
        }
    }
    Ok(Captured { wall, timed_out, exit: status.and_then(|s| s.code()), bytes: counted.load(Ordering::Relaxed), head })
}

pub fn percentile_us(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles() {
        let v: Vec<u64> = (1..=100).collect();
        assert_eq!(percentile_us(&v, 50.0), 50);
        assert_eq!(percentile_us(&v, 99.0), 99);
        assert_eq!(percentile_us(&v, 100.0), 100);
        assert_eq!(percentile_us(&[], 50.0), 0);
        assert_eq!(percentile_us(&[7], 99.0), 7);
    }

    #[test]
    fn measures_a_child_and_counts_stdout() {
        let exe = std::env::current_exe().unwrap();
        // The test binary prints its libtest usage for --help: some output, exit 0.
        let m = run_measured(Command::new(&exe).arg("--help"), Duration::from_secs(60), 16).unwrap();
        assert!(m.ok(), "{m:?}");
        assert!(m.stdout_bytes > 0);
        assert!(m.stdout_head.len() <= 16);
        assert!(m.wall > Duration::ZERO);
    }

    #[test]
    fn capture_counts_both_pipes_and_kills_the_tree() {
        let sh = |script: &str| {
            if cfg!(windows) {
                let mut c = Command::new("cmd");
                c.args(["/C", script]);
                c
            } else {
                let mut c = Command::new("sh");
                c.args(["-c", script]);
                c
            }
        };
        let c = run_capture(&mut sh("echo out && echo err 1>&2"), Duration::from_secs(30), 100).unwrap();
        assert!(!c.timed_out && c.exit == Some(0), "{c:?}");
        let text = String::from_utf8_lossy(&c.head).into_owned();
        assert!(text.contains("out") && text.contains("err"), "{text:?}");
        assert!(c.bytes >= 8);
        // A command that would run for 20 s, with a grandchild, is cut at the deadline.
        let slow = if cfg!(windows) { "ping -n 20 127.0.0.1 > nul" } else { "sleep 20; echo late" };
        let t = Instant::now();
        let c = run_capture(&mut sh(slow), Duration::from_millis(500), 100).unwrap();
        assert!(c.timed_out, "{c:?}");
        assert!(t.elapsed() < Duration::from_secs(10), "took {:?}", t.elapsed());
    }

    #[test]
    fn a_hung_child_is_killed_at_the_timeout() {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        let t = Instant::now();
        let m = run_measured(&mut cmd, Duration::from_millis(400), 0).unwrap();
        assert!(m.timed_out);
        assert!(t.elapsed() < Duration::from_secs(20));
    }
}
