//! UAC elevation for one plan.
//!
//! [`UacElevation`] starts one short-lived elevated `powershell.exe` through `ShellExecuteExW`
//! with the `runas` verb (one UAC prompt per plan). The commands travel inside that process's
//! command line (`-EncodedCommand`), so there is no file an unelevated process could swap
//! between the prompt and the run. The helper runs them in order, stops at the first failure,
//! and writes the outputs as JSON into a per-run folder that the caller creates with a random
//! name and an ACL granting access only to the user and Administrators. The request carries a
//! random nonce the helper echoes in its result; a result without it is rejected. The result is
//! still only the helper's word: [`crate::DiskManager`] re-reads the inventory afterwards and
//! reports the run as failed unless the disks show the change. Nothing stays elevated, and the
//! calling process never writes to a disk itself.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use super::ffi::{create_private_dir, is_elevated, last_error, powershell_path, random_hex, wide};
use crate::error::{DiskError, Result};
use crate::runner::{
    AlreadyElevated, CommandOutput, CommandResult, CommandRunner, CommandSpec, Elevation,
};

const ERROR_CANCELLED: u32 = 1223;
/// `ShellExecuteExW` parameters are limited to 32,767 characters.
const MAX_PARAMETERS: usize = 32_000;

/// Elevate with a UAC prompt, once per plan.
#[derive(Debug, Clone)]
pub struct UacElevation {
    /// How long to wait for the elevated helper (formats of large disks take hours).
    pub timeout: Duration,
}

impl Default for UacElevation {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(12 * 3600),
        }
    }
}

#[derive(Serialize)]
struct WireCommand {
    file: String,
    args: String,
    stdin: Option<String>,
}

#[derive(Deserialize)]
struct WireResult {
    #[serde(default)]
    status: Option<i32>,
    #[serde(default)]
    stdout: Option<String>,
    #[serde(default)]
    stderr: Option<String>,
}

#[derive(Deserialize)]
struct WireOutput {
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    results: Vec<WireResult>,
    #[serde(default)]
    error: Option<String>,
}

/// Quote one argument by the rules `CommandLineToArgvW` undoes.
pub(crate) fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return a.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for c in a.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

fn wire(commands: &[CommandSpec]) -> Vec<WireCommand> {
    commands
        .iter()
        .map(|c| WireCommand {
            // PowerShell is started by absolute path, never through PATH.
            file: if c.program.eq_ignore_ascii_case("powershell.exe") {
                powershell_path()
            } else {
                c.program.clone()
            },
            args: c.args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" "),
            stdin: c.stdin.clone(),
        })
        .collect()
}

/// The helper script: runs the commands, writes `{nonce,results:[...],error}` to `result_path`.
pub(crate) fn helper_script(commands: &[CommandSpec], result_path: &str, nonce: &str) -> Result<String> {
    if nonce.len() < 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(DiskError::Elevation("the run nonce must be at least 32 hex digits".into()));
    }
    let json = serde_json::to_string(&wire(commands))?;
    let b64 = STANDARD.encode(json.as_bytes());
    let out = super::ffi::ps_quote(result_path)
        .ok_or_else(|| DiskError::Elevation("result path has a control character".into()))?;
    Ok(format!(
        "$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'; \
         $out={out}; $nonce='{nonce}'; $res=New-Object System.Collections.ArrayList; $err=$null; \
         try {{ \
         $cmds=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}')) | ConvertFrom-Json; \
         foreach ($c in @($cmds)) {{ \
         $psi=New-Object System.Diagnostics.ProcessStartInfo; $psi.FileName=$c.file; $psi.Arguments=[string]$c.args; \
         $psi.UseShellExecute=$false; $psi.CreateNoWindow=$true; \
         $psi.RedirectStandardOutput=$true; $psi.RedirectStandardError=$true; $psi.RedirectStandardInput=$true; \
         $psi.StandardOutputEncoding=[Text.Encoding]::UTF8; $psi.StandardErrorEncoding=[Text.Encoding]::UTF8; \
         $p=[System.Diagnostics.Process]::Start($psi); \
         $o=$p.StandardOutput.ReadToEndAsync(); $e=$p.StandardError.ReadToEndAsync(); \
         if ($null -ne $c.stdin) {{ $p.StandardInput.Write([string]$c.stdin) }}; $p.StandardInput.Close(); \
         $p.WaitForExit(); \
         [void]$res.Add(@{{ status=$p.ExitCode; stdout=$o.Result; stderr=$e.Result }}); \
         if ($p.ExitCode -ne 0) {{ break }} }} \
         }} catch {{ $err=$_.Exception.Message }}; \
         $json=ConvertTo-Json -InputObject @{{ nonce=$nonce; results=@($res); error=$err }} -Depth 5 -Compress; \
         [IO.File]::WriteAllText($out,$json,(New-Object Text.UTF8Encoding($false)))"
    ))
}

/// `-EncodedCommand` payload: base64 of UTF-16LE.
pub(crate) fn encode_command(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    STANDARD.encode(bytes)
}

/// Turn the helper's JSON into results for the commands as the plan showed them. A result that
/// does not echo this run's `nonce` was not written by this run's helper and is rejected.
pub(crate) fn parse_helper_output(
    json: &str,
    shown: &[CommandSpec],
    nonce: &str,
) -> Result<Vec<CommandResult>> {
    let wire: WireOutput = serde_json::from_str(json.trim_start_matches('\u{feff}'))?;
    if wire.nonce.as_deref() != Some(nonce) {
        return Err(DiskError::Elevation(
            "the elevated helper's result does not carry this run's nonce; it is ignored".into(),
        ));
    }
    if wire.results.len() > shown.len() {
        return Err(DiskError::Elevation(
            "the elevated helper reported more results than commands; it is ignored".into(),
        ));
    }
    let mut results: Vec<CommandResult> = wire
        .results
        .into_iter()
        .zip(shown)
        .map(|(r, cmd)| CommandResult {
            command: cmd.clone(),
            output: CommandOutput {
                status: r.status,
                stdout: r.stdout.unwrap_or_default(),
                stderr: r.stderr.unwrap_or_default(),
            },
        })
        .collect();
    if let Some(e) = wire.error.filter(|e| !e.is_empty()) {
        // The helper itself failed before or between commands: surface it as the failing step.
        let next = results.len().min(shown.len().saturating_sub(1));
        results.push(CommandResult {
            command: shown[next].clone(),
            output: CommandOutput::failed(1, format!("elevated helper error: {e}")),
        });
    }
    Ok(results)
}

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A fresh per-run folder with a random name and an ACL for the user and Administrators only.
/// Creation fails if the name already exists, so nothing can be planted in advance.
fn make_run_dir() -> Result<TempDir> {
    let name = random_hex(16)?;
    let dir = std::env::temp_dir().join(format!("dirscape-elev-{name}"));
    create_private_dir(&dir)?;
    Ok(TempDir(dir))
}

impl Elevation for UacElevation {
    fn run_elevated(
        &self,
        commands: &[CommandSpec],
        runner: &dyn CommandRunner,
    ) -> Result<Vec<CommandResult>> {
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        if is_elevated() {
            return AlreadyElevated.run_elevated(commands, runner);
        }
        let dir = make_run_dir()?;
        let nonce = random_hex(16)?;
        let result_path = dir.0.join("result.json");
        let script = helper_script(commands, &result_path.to_string_lossy(), &nonce)?;
        let params = format!(
            "-NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand {}",
            encode_command(&script)
        );
        if params.len() > MAX_PARAMETERS {
            return Err(DiskError::Elevation(format!(
                "the plan's commands are too long to pass to the elevated helper ({} characters)",
                params.len()
            )));
        }
        let exit = shell_execute_runas(&powershell_path(), &params, self.timeout)?;
        let text = std::fs::read_to_string(&result_path).map_err(|e| {
            DiskError::Elevation(format!(
                "the elevated helper exited with code {exit} and left no result ({e})"
            ))
        })?;
        parse_helper_output(&text, commands, &nonce)
    }
}

/// Launch `file` elevated, wait for it, return its exit code.
fn shell_execute_runas(file: &str, params: &str, timeout: Duration) -> Result<u32> {
    let verb = wide("runas");
    let file_w = wide(file);
    let params_w = wide(params);
    // SAFETY: zeroed SHELLEXECUTEINFOW is valid; the wide strings outlive the call.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file_w.as_ptr();
    info.lpParameters = params_w.as_ptr();
    info.nShow = SW_HIDE;
    // SAFETY: `info` is fully initialized for the fields ShellExecuteExW reads.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(if last_error() == ERROR_CANCELLED {
            DiskError::Elevation("administrator permission was declined at the UAC prompt".into())
        } else {
            DiskError::Elevation(format!(
                "could not start the elevated helper (Windows error {})",
                last_error()
            ))
        });
    }
    let process = info.hProcess;
    if process.is_null() {
        return Err(DiskError::Elevation(
            "Windows did not return a handle to the elevated helper".into(),
        ));
    }
    let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: `process` is a live process handle that we own and close below.
    let waited = unsafe { WaitForSingleObject(process, ms) };
    let mut code = 0u32;
    // SAFETY: as above.
    unsafe {
        if waited == WAIT_OBJECT_0 {
            GetExitCodeProcess(process, &mut code);
        }
        CloseHandle(process);
    }
    if waited != WAIT_OBJECT_0 {
        return Err(DiskError::Elevation(
            "timed out waiting for the elevated helper; check the disks before retrying".into(),
        ));
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    #[test]
    fn quoting_follows_crt_rules() {
        assert_eq!(quote_arg("abc"), "abc");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("a b"), "\"a b\"");
        assert_eq!(quote_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(quote_arg("C:\\dir with space\\"), "\"C:\\dir with space\\\\\"");
    }

    /// Run the helper script exactly as the elevated process would, but without UAC.
    fn run_helper_locally(commands: &[CommandSpec]) -> Vec<CommandResult> {
        let dir = make_run_dir().unwrap();
        let nonce = random_hex(16).unwrap();
        let result = dir.0.join("result.json");
        let script = helper_script(commands, &result.to_string_lossy(), &nonce).unwrap();
        let status = Command::new(powershell_path())
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encode_command(&script)])
            .creation_flags(super::super::ffi::CREATE_NO_WINDOW)
            .status()
            .unwrap();
        assert!(status.success());
        let text = std::fs::read_to_string(&result).unwrap();
        parse_helper_output(&text, commands, &nonce).unwrap()
    }

    #[test]
    fn helper_runs_in_order_and_stops_at_first_failure() {
        let cmds = vec![
            CommandSpec::new("cmd.exe", ["/c", "echo", "hello world"]),
            CommandSpec::new(
                "powershell.exe",
                [
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "$t=[Console]::In.ReadToEnd(); [Console]::Out.Write('got:' + $t); [Console]::Error.Write('bad'); exit 3",
                ],
            )
            .with_stdin("abc"),
            CommandSpec::new("cmd.exe", ["/c", "echo", "never"]),
        ];
        let r = run_helper_locally(&cmds);
        assert_eq!(r.len(), 2, "third command must not run: {r:?}");
        assert_eq!(r[0].command, cmds[0]);
        assert!(r[0].output.success());
        assert!(r[0].output.stdout.contains("hello world"), "{:?}", r[0].output);
        assert_eq!(r[1].output.status, Some(3));
        assert_eq!(r[1].output.stdout, "got:abc");
        assert_eq!(r[1].output.stderr, "bad");
    }

    #[test]
    fn helper_reports_a_missing_program_as_a_failed_step() {
        let cmds = vec![CommandSpec::new(r"C:\definitely\not\here.exe", ["x"])];
        let r = run_helper_locally(&cmds);
        assert_eq!(r.len(), 1);
        assert!(!r[0].output.success());
        assert!(r[0].output.stderr.contains("elevated helper error"), "{:?}", r[0].output);
    }

    #[test]
    fn result_without_this_runs_nonce_is_rejected() {
        let cmds = vec![CommandSpec::new("cmd.exe", ["/c", "echo", "x"])];
        let nonce = "0123456789abcdef0123456789abcdef";
        let ok = format!(r#"{{"nonce":"{nonce}","results":[{{"status":0,"stdout":"x","stderr":""}}],"error":null}}"#);
        assert_eq!(parse_helper_output(&ok, &cmds, nonce).unwrap().len(), 1);
        // A result planted by someone else: no nonce, or another run's nonce.
        let none = r#"{"results":[{"status":0,"stdout":"x","stderr":""}],"error":null}"#;
        assert!(matches!(parse_helper_output(none, &cmds, nonce), Err(DiskError::Elevation(_))));
        let other = ok.replace(nonce, "ffffffffffffffffffffffffffffffff");
        assert!(matches!(parse_helper_output(&other, &cmds, nonce), Err(DiskError::Elevation(_))));
        // More results than commands is not a real run either.
        let extra = format!(
            r#"{{"nonce":"{nonce}","results":[{{"status":0}},{{"status":0}}],"error":null}}"#
        );
        assert!(parse_helper_output(&extra, &cmds, nonce).is_err());
        assert!(helper_script(&cmds, r"C:\t\r.json", "short").is_err());
    }

    #[test]
    fn run_dir_is_private_to_the_user_and_administrators() {
        let dir = make_run_dir().unwrap();
        let name = dir.0.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("dirscape-elev-") && name.len() == "dirscape-elev-".len() + 32, "{name}");
        // A second folder with the same name cannot be created (nothing can be pre-planted).
        assert!(create_private_dir(&dir.0).is_err());
        // The DACL is protected and lists exactly the user and BUILTIN\Administrators. Read it
        // straight from the OS as SDDL (no PowerShell: its output was empty on CI runners).
        let text = dacl_sddl(&dir.0);
        assert!(text.starts_with("D:P"), "DACL must be protected: {text}");
        let me = super::super::ffi::current_user_sid().unwrap();
        let mut sids: Vec<String> = text
            .split(')')
            .filter_map(|ace| ace.rsplit(';').next())
            .filter(|s| !s.is_empty())
            .map(|s| match s {
                "BA" => "S-1-5-32-544".to_string(),
                // SDDL writes the built-in Administrator account (RID 500) as `LA`.
                "LA" if me.ends_with("-500") => me.clone(),
                other => other.to_string(),
            })
            .collect();
        sids.sort();
        sids.dedup();
        let mut want = vec!["S-1-5-32-544".to_string(), me.clone()];
        want.sort();
        assert_eq!(sids, want, "only the user and Administrators: {text}");
    }

    /// The DACL of `path` in SDDL form, e.g. `D:P(A;OICI;FA;;;S-1-5-21-...)(A;OICI;FA;;;BA)`.
    fn dacl_sddl(path: &std::path::Path) -> String {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        };
        use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
        let w: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut sd = std::ptr::null_mut();
        // SAFETY: NUL-terminated path; the descriptor is LocalAlloc'd by the call and freed below.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        assert_eq!(rc, 0, "GetNamedSecurityInfoW failed with {rc}");
        let mut out: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sd` is the descriptor returned above.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut out,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "SDDL conversion failed");
        let mut n = 0;
        // SAFETY: NUL-terminated string from the call above.
        while unsafe { *out.add(n) } != 0 {
            n += 1;
        }
        let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(out, n) });
        // SAFETY: both were allocated with LocalAlloc by the calls above.
        unsafe {
            LocalFree(out.cast());
            LocalFree(sd);
        }
        text
    }

    #[test]
    fn long_plans_are_refused_instead_of_truncated() {
        let big = CommandSpec::new("cmd.exe", ["/c", &"x".repeat(20_000)]);
        let script = helper_script(&[big], r"C:\t\r.json", &"a".repeat(32)).unwrap();
        assert!(encode_command(&script).len() > MAX_PARAMETERS);
    }
}
