//! Thin, safe wrappers over the few Win32 calls the backend needs.

use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// NUL-terminated UTF-16.
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// UTF-16 up to the first NUL.
pub(crate) fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// An open Win32 handle, closed on drop.
pub(crate) struct Handle(pub(crate) HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by a successful Win32 call and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// Open a device or volume path. `access` 0 queries properties without data access, which
/// works for an unelevated user on physical drives and volumes.
pub(crate) fn open_device(path: &str, access: u32) -> io::Result<Handle> {
    let w = wide(path);
    // SAFETY: `w` is NUL-terminated and outlives the call.
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(Handle(h))
    }
}

/// `DeviceIoControl` into a caller buffer; returns the bytes written.
pub(crate) fn ioctl(h: &Handle, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
    let mut returned = 0u32;
    // SAFETY: pointers and lengths come from live slices; no overlapped I/O.
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            code,
            if input.is_empty() {
                std::ptr::null()
            } else {
                input.as_ptr().cast()
            },
            input.len() as u32,
            if out.is_empty() {
                std::ptr::null_mut()
            } else {
                out.as_mut_ptr().cast()
            },
            out.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(returned as usize)
    }
}

/// `ioctl` that retries with a larger buffer on ERROR_MORE_DATA / ERROR_INSUFFICIENT_BUFFER.
pub(crate) fn ioctl_grow(
    h: &Handle,
    code: u32,
    input: &[u8],
    start: usize,
    max: usize,
) -> io::Result<Vec<u8>> {
    let mut size = start;
    loop {
        let mut buf = vec![0u8; size];
        match ioctl(h, code, input, &mut buf) {
            Ok(n) => {
                buf.truncate(n);
                return Ok(buf);
            }
            Err(e)
                if matches!(e.raw_os_error(), Some(234) | Some(122)) && size < max =>
            {
                size *= 4;
            }
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn u16_at(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .unwrap_or(0)
}
pub(crate) fn u32_at(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .unwrap_or(0)
}
pub(crate) fn u64_at(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8)
        .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
        .unwrap_or(0)
}

/// NUL-terminated ASCII string at `offset` inside a descriptor; empty for offset 0.
pub(crate) fn cstr_at(b: &[u8], offset: usize) -> String {
    if offset == 0 || offset >= b.len() {
        return String::new();
    }
    let tail = &b[offset..];
    let end = tail.iter().position(|&c| c == 0).unwrap_or(tail.len());
    String::from_utf8_lossy(&tail[..end]).trim().to_string()
}

/// Is this process running with an elevated (administrator) token?
pub(crate) fn is_elevated() -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: standard token query on the current process.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let token = Handle(token);
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token.0,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// `n` bytes from the system CSPRNG, as lowercase hex.
pub(crate) fn random_hex(n: usize) -> io::Result<String> {
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    let mut buf = vec![0u8; n];
    // SAFETY: the buffer is `n` bytes long; a null algorithm handle with the system-preferred
    // flag is the documented way to use the default RNG.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            n as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(io::Error::other(format!("BCryptGenRandom failed: {status:#x}")));
    }
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// String SID (`S-1-5-21-...`) of the user this process runs as.
pub(crate) fn current_user_sid() -> io::Result<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{TOKEN_USER, TokenUser};
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: standard token query on the current process; every buffer is sized as passed and
    // the string the system allocates is freed with LocalFree.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Handle(token);
        let mut len = 0u32;
        GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64 storage keeps the TOKEN_USER header aligned.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        if GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut out: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut out) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut n = 0;
        while *out.add(n) != 0 {
            n += 1;
        }
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(out, n));
        LocalFree(out.cast());
        Ok(sid)
    }
}

/// Create `path` (which must not exist) with a protected DACL that grants full control to the
/// current user and to the Administrators group only. Nothing is inherited from the parent, so
/// other users cannot read, plant or replace files in it.
pub(crate) fn create_private_dir(path: &std::path::Path) -> io::Result<()> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    let sid = current_user_sid()?;
    if !sid.starts_with("S-") || sid.contains(['(', ')', ';']) {
        return Err(io::Error::other(format!("unexpected user SID {sid:?}")));
    }
    let sddl = wide(&format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;BA)"));
    let mut sd: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: NUL-terminated SDDL; the descriptor the system allocates is freed below.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let w = wide(&path.to_string_lossy());
        let ok = CreateDirectoryW(w.as_ptr(), &sa);
        let err = io::Error::last_os_error();
        LocalFree(sd);
        if ok == 0 {
            return Err(err);
        }
    }
    Ok(())
}

pub(crate) fn last_error() -> u32 {
    // SAFETY: plain thread-local read.
    unsafe { GetLastError() }
}

/// Where Windows PowerShell 5.1 lives. Used instead of a PATH lookup.
pub(crate) fn powershell_path() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe")
}

/// Run a read-only PowerShell script, hidden, with a deadline. Returns stdout.
///
/// The script gets `$ErrorActionPreference = 'Stop'`, UTF-8 output and no progress bars.
pub(crate) fn run_powershell(script: &str, timeout: Duration) -> io::Result<String> {
    let full = format!(
        "$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'; \
         try {{ [Console]::OutputEncoding=[Text.Encoding]::UTF8 }} catch {{ }}; {script}"
    );
    let mut child = Command::new(powershell_path())
        .args(["-NoProfile", "-NonInteractive", "-OutputFormat", "Text", "-Command", &full])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let out_t = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = io::Read::read_to_end(&mut stdout, &mut v);
        v
    });
    let err_t = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = io::Read::read_to_end(&mut stderr, &mut v);
        v
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() >= deadline {
            let _ = child.kill(); // this child only, by handle
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "powershell timed out"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = out_t.join().unwrap_or_default();
    let err = err_t.join().unwrap_or_default();
    if !status.success() {
        let mut msg = error_text(&String::from_utf8_lossy(&err));
        if msg.is_empty() {
            // Some hosts print the error on stdout; keep the tail so the cause is not lost.
            let o = String::from_utf8_lossy(&out);
            let tail: Vec<&str> = o.lines().rev().take(5).collect();
            msg = tail.into_iter().rev().collect::<Vec<_>>().join("; ").trim().to_string();
        }
        return Err(io::Error::other(if msg.is_empty() {
            format!("powershell exited with {:?}", status.code())
        } else {
            msg
        }));
    }
    Ok(String::from_utf8_lossy(&out).trim_start_matches('\u{feff}').to_string())
}

/// Readable text from PowerShell's stderr. Windows PowerShell 5.1 sometimes wraps errors in
/// CLIXML (`#< CLIXML`, then XML with `_x000D__x000A_` escapes) when it is not attached to a
/// console; this pulls the error strings out of that and passes plain text through.
pub(crate) fn error_text(raw: &str) -> String {
    let raw = raw.trim_start_matches('\u{feff}').trim();
    if !raw.starts_with("#< CLIXML") {
        return raw.to_string();
    }
    const OPEN: &str = "<S S=\"Error\">";
    let mut parts = Vec::new();
    let mut rest = raw;
    while let Some(i) = rest.find(OPEN) {
        rest = &rest[i + OPEN.len()..];
        let Some(end) = rest.find("</S>") else { break };
        let t = rest[..end]
            .replace("_x000D__x000A_", "\n")
            .replace("_x000A_", "\n")
            .replace("_x000D_", "")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&");
        let t = t.trim();
        if !t.is_empty() {
            parts.push(t.to_string());
        }
        rest = &rest[end..];
    }
    if parts.is_empty() { raw.to_string() } else { parts.join("\n") }
}

/// Single-quote a value for a PowerShell script. Returns `None` when the text holds a control
/// character, which could change the shape of the script.
pub(crate) fn ps_quote(s: &str) -> Option<String> {
    if s.chars().any(|c| c.is_control()) {
        return None;
    }
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            // PowerShell treats these four as single quotes too; double them like `'`.
            '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => {
                out.push(c);
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out.push('\'');
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_doubles_every_quote_flavor() {
        assert_eq!(ps_quote("it's").unwrap(), "'it''s'");
        assert_eq!(ps_quote("a\u{2019}b").unwrap(), "'a\u{2019}\u{2019}b'");
        assert!(ps_quote("a\nb").is_none());
    }

    /// A generous limit: this test is about the output and the error text, not speed. Under
    /// heavy CPU load Windows PowerShell can take over 30 seconds just to start, which made this
    /// test fail once with "powershell timed out" (reproduced with 48 busy processes).
    const SLOW_HOST: Duration = Duration::from_secs(240);

    #[test]
    fn powershell_runs_and_reports_errors() {
        let ok = run_powershell("'hi'", SLOW_HOST).unwrap();
        assert_eq!(ok.trim(), "hi");
        let err = run_powershell("throw 'boom'", SLOW_HOST).unwrap_err();
        assert!(err.to_string().contains("boom"), "{err}");
        assert!(!err.to_string().contains("CLIXML"), "{err}");
    }

    #[test]
    fn powershell_is_stopped_at_the_deadline() {
        let t = Instant::now();
        let err = run_powershell("Start-Sleep -Seconds 120", Duration::from_secs(2)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert!(t.elapsed() < Duration::from_secs(100), "the child must be stopped, not waited for");
    }

    #[test]
    fn clixml_errors_become_plain_text() {
        let raw = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\"><S S=\"Error\">boom_x000D__x000A_</S>\
                   <S S=\"Error\">at &lt;here&gt;_x000D__x000A_</S></Objs>";
        assert_eq!(error_text(raw), "boom\nat <here>");
        assert_eq!(error_text("  plain failure \n"), "plain failure");
        assert_eq!(error_text("#< CLIXML\nno error strings"), "#< CLIXML\nno error strings");
    }
}
