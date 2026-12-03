//! Resident memory of this process, for `status` and `bench`.

/// Current resident / working-set bytes, `None` when the OS gives no answer.
pub fn resident_bytes() -> Option<u64> {
    imp::resident_bytes()
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    pub fn resident_bytes() -> Option<u64> {
        // SAFETY: PROCESS_MEMORY_COUNTERS is plain data; we pass its true size and a valid
        // pseudo-handle for the current process.
        unsafe {
            let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) != 0 {
                Some(c.WorkingSetSize as u64)
            } else {
                None
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    pub fn resident_bytes() -> Option<u64> {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf with a valid name has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page <= 0 { None } else { Some(pages * page as u64) }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    pub fn resident_bytes() -> Option<u64> {
        // Peak resident size (bytes on macOS). Close to current for a steady-state process.
        // SAFETY: getrusage fills the struct we own; RUSAGE_SELF is always valid.
        unsafe {
            let mut ru: libc::rusage = std::mem::zeroed();
            if libc::getrusage(libc::RUSAGE_SELF, &mut ru) == 0 {
                Some(ru.ru_maxrss as u64)
            } else {
                None
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod imp {
    pub fn resident_bytes() -> Option<u64> {
        None
    }
}
