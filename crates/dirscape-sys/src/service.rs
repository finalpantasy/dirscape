//! Install, control and host the background service.
//!
//! * Windows: a real Windows service (LocalSystem, auto-start, delayed) created with the Service
//!   Control Manager. Installing needs elevation (`SysError::NotElevated` otherwise). The
//!   install records the interactive user's SID in the service's registry parameters
//!   (`HKLM\SYSTEM\CurrentControlSet\Services\<name>\Parameters\UserSid`) via the service's
//!   command line `--user-sid <SID>`; the pipe DACL uses it (design call 1).
//! * macOS: a launchd LaunchAgent plist in `~/Library/LaunchAgents`, loaded with
//!   `launchctl bootstrap gui/<uid>`; runs as the user.
//! * Linux: a systemd user unit in `~/.config/systemd/user`, enabled with
//!   `systemctl --user enable --now`. (A system unit for fanotify is a later option.)
//!
//! `render_*` are pure and compiled/tested everywhere.

use crate::{Result, SysError};
use dirscape_core::CancelToken;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

#[cfg(all(unix, any(target_os = "macos", test)))]
mod launchd;
#[cfg(all(unix, any(not(target_os = "macos"), test)))]
mod systemd;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceSpec {
    /// Service name / launchd label / unit name (`<name>.service`). Default `dirscape`.
    pub name: String,
    pub display_name: String,
    pub description: String,
    /// Absolute path of `dirscape-svc`.
    pub exe: PathBuf,
    /// Arguments after the exe (`["run"]`, plus `--user-sid <SID>` on Windows).
    pub args: Vec<String>,
    /// Log file for stdout/stderr where the OS supervisor supports redirecting it.
    pub log_path: Option<PathBuf>,
}

impl ServiceSpec {
    pub fn new(exe: impl Into<PathBuf>) -> Self {
        ServiceSpec {
            name: "dirscape".into(),
            display_name: "Dirscape indexer".into(),
            description: "Keeps a live index of your files for Dirscape search and disk maps."
                .into(),
            exe: exe.into(),
            args: vec!["run".into()],
            log_path: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceState {
    NotInstalled,
    Stopped,
    Running,
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallOutcome {
    /// Unit file / plist written, if any.
    pub definition_path: Option<PathBuf>,
    pub started: bool,
    /// Things the user should know ("log in again for the group change").
    pub notes: Vec<String>,
}

/// Names end up in file names, launchd labels and registry keys, so keep them boring.
pub(crate) fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['.', '-'])
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(SysError::Other(format!(
            "invalid service name {name:?}: use 1-64 letters, digits, '.', '_' or '-'"
        )))
    }
}

pub(crate) fn validate_spec(spec: &ServiceSpec) -> Result<()> {
    validate_name(&spec.name)?;
    if !spec.exe.is_absolute() {
        return Err(SysError::Other(format!("service executable {} is not an absolute path", spec.exe.display())));
    }
    let nul = |s: &str| s.contains('\0');
    if nul(&spec.display_name)
        || nul(&spec.description)
        || spec.args.iter().any(|a| nul(a))
        || nul(&spec.exe.to_string_lossy())
    {
        return Err(SysError::Other("service definition contains a NUL character".into()));
    }
    Ok(())
}

/// `args` plus `--user-sid <sid>` unless the caller already passed one. Pure.
#[cfg(any(windows, test))]
pub(crate) fn with_user_sid(args: &[String], sid: &str) -> Vec<String> {
    let mut out = args.to_vec();
    if !out.iter().any(|a| a == "--user-sid" || a.starts_with("--user-sid=")) {
        out.push("--user-sid".into());
        out.push(sid.into());
    }
    out
}

/// Create the service definition and start it. Idempotent: reinstalling updates the definition.
///
/// Windows needs an elevated process (`SysError::NotElevated` otherwise). macOS and Linux install
/// for the current user and never need root.
pub fn install(spec: &ServiceSpec) -> Result<InstallOutcome> {
    validate_spec(spec)?;
    imp::install(spec)
}

/// Stop and remove the service definition. Never touches index data. Removing a service that is
/// not installed succeeds.
pub fn uninstall(name: &str) -> Result<()> {
    validate_name(name)?;
    imp::uninstall(name)
}

pub fn start(name: &str) -> Result<()> {
    validate_name(name)?;
    imp::start(name)
}

pub fn stop(name: &str) -> Result<()> {
    validate_name(name)?;
    imp::stop(name)
}

/// Works without elevation on every OS.
pub fn status(name: &str) -> Result<ServiceState> {
    validate_name(name)?;
    imp::status(name)
}

/// SID of the interactive (console session) user, for `dirscape-svc install` run from an
/// elevated prompt: Windows asks for the active console session's user (a service-grade token
/// when this process may request one, otherwise the session's user name, resolved to a SID),
/// falling back to the current token user. Unix: the current uid as a string.
pub fn interactive_user_id() -> Result<String> {
    imp::interactive_user_id()
}

/// The user id the installed service was told to serve: the SID recorded at install time on
/// Windows (`Parameters\UserSid`), the current uid elsewhere. `None` when nothing was recorded.
/// The daemon uses it when it was started without `--user-sid`.
pub fn installed_user_id(name: &str) -> Result<Option<String>> {
    validate_name(name)?;
    imp::installed_user_id(name)
}

/// Run the service body under the platform supervisor.
///
/// Windows: when launched by the SCM, registers the control handler, reports `RUNNING`, calls
/// `body` with a token that is cancelled on STOP/SHUTDOWN, then reports `STOPPED`. When started
/// from a console (not by the SCM) and on macOS/Linux it simply calls `body` with a token that
/// is cancelled on Ctrl-C / SIGTERM. Returns the exit code `body` returned (101 if `body`
/// panicked).
pub fn run_under_supervisor(
    name: &str,
    body: Box<dyn FnOnce(CancelToken) -> i32 + Send>,
) -> Result<i32> {
    validate_name(name)?;
    imp::run_under_supervisor(name, body)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// launchd LaunchAgent plist text (macOS). Pure.
pub fn render_launch_agent_plist(spec: &ServiceSpec) -> String {
    let mut args = String::new();
    args.push_str(&format!("    <string>{}</string>\n", xml_escape(&spec.exe.to_string_lossy())));
    for a in &spec.args {
        args.push_str(&format!("    <string>{}</string>\n", xml_escape(a)));
    }
    let log = match &spec.log_path {
        Some(p) => {
            let p = xml_escape(&p.to_string_lossy());
            format!(
                "  <key>StandardOutPath</key>\n  <string>{p}</string>\n  <key>StandardErrorPath</key>\n  <string>{p}</string>\n"
            )
        }
        None => String::new(),
    };
    let label = xml_escape(&spec.name);
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    out.push_str("<plist version=\"1.0\">\n<dict>\n");
    out.push_str(&format!("  <key>Label</key>\n  <string>{label}</string>\n"));
    out.push_str(&format!("  <key>ProgramArguments</key>\n  <array>\n{args}  </array>\n"));
    out.push_str("  <key>RunAtLoad</key>\n  <true/>\n");
    out.push_str("  <key>KeepAlive</key>\n  <true/>\n");
    out.push_str("  <key>ProcessType</key>\n  <string>Background</string>\n");
    out.push_str("  <key>LowPriorityIO</key>\n  <true/>\n");
    out.push_str(&log);
    out.push_str("</dict>\n</plist>\n");
    out
}

fn systemd_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// systemd user unit text (Linux). Pure.
pub fn render_systemd_user_unit(spec: &ServiceSpec) -> String {
    let mut exec = systemd_quote(&spec.exe.to_string_lossy());
    for a in &spec.args {
        exec.push(' ');
        exec.push_str(&systemd_quote(a));
    }
    let desc = spec.description.replace('\n', " ");
    // `append:` needs systemd 240 or newer; `%` is the specifier escape character.
    let log = match &spec.log_path {
        Some(p) => {
            let p = p.to_string_lossy().replace('%', "%%");
            format!("StandardOutput=append:{p}\nStandardError=append:{p}\n")
        }
        None => String::new(),
    };
    format!(
        "[Unit]\nDescription={desc}\n\n[Service]\nType=simple\nExecStart={exec}\nRestart=on-failure\nRestartSec=5\nNice=10\nIOSchedulingClass=idle\n{log}\n[Install]\nWantedBy=default.target\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_is_well_formed() {
        let mut spec = ServiceSpec::new("/Applications/Dirscape & Co/dirscape-svc");
        spec.log_path = Some("/tmp/ds.log".into());
        let p = render_launch_agent_plist(&spec);
        assert!(p.contains("<string>dirscape</string>"));
        assert!(p.contains("Dirscape &amp; Co"));
        assert!(p.contains("<string>run</string>"));
        assert!(p.contains("StandardOutPath"));
        assert!(p.starts_with("<?xml"));
        assert!(p.trim_end().ends_with("</plist>"));
    }

    #[test]
    fn unit_quotes_arguments() {
        let mut spec = ServiceSpec::new("/opt/my apps/dirscape-svc");
        spec.args = vec!["run".into(), "--note=50%".into()];
        let u = render_systemd_user_unit(&spec);
        assert!(u.contains("ExecStart=\"/opt/my apps/dirscape-svc\" \"run\" \"--note=50%%\""));
        assert!(u.contains("WantedBy=default.target"));
    }

    #[test]
    fn plist_snapshot() {
        let spec = ServiceSpec::new("/opt/dirscape/dirscape-svc");
        let expected = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>dirscape</string>
  <key>ProgramArguments</key>
  <array>
    <string>/opt/dirscape/dirscape-svc</string>
    <string>run</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ProcessType</key>
  <string>Background</string>
  <key>LowPriorityIO</key>
  <true/>
</dict>
</plist>
"#;
        assert_eq!(render_launch_agent_plist(&spec), expected);
    }

    #[test]
    fn plist_with_log_snapshot_tail() {
        let mut spec = ServiceSpec::new("/opt/dirscape/dirscape-svc");
        spec.log_path = Some("/Users/x/Library/Logs/dirscape/svc.log".into());
        let p = render_launch_agent_plist(&spec);
        let tail = "  <key>StandardOutPath</key>\n  <string>/Users/x/Library/Logs/dirscape/svc.log</string>\n  <key>StandardErrorPath</key>\n  <string>/Users/x/Library/Logs/dirscape/svc.log</string>\n</dict>\n</plist>\n";
        assert!(p.ends_with(tail), "{p}");
    }

    #[test]
    fn unit_snapshot() {
        let spec = ServiceSpec::new("/opt/dirscape/dirscape-svc");
        let expected = "[Unit]
Description=Keeps a live index of your files for Dirscape search and disk maps.

[Service]
Type=simple
ExecStart=\"/opt/dirscape/dirscape-svc\" \"run\"
Restart=on-failure
RestartSec=5
Nice=10
IOSchedulingClass=idle

[Install]
WantedBy=default.target
";
        assert_eq!(render_systemd_user_unit(&spec), expected);
    }

    #[test]
    fn unit_with_log_and_hostile_text() {
        let mut spec = ServiceSpec::new("/opt/d/dirscape-svc");
        spec.description = "line one\nline two".into();
        spec.args = vec!["run".into(), "a\"b$HOME".into()];
        spec.log_path = Some("/var/log/100%/ds.log".into());
        let u = render_systemd_user_unit(&spec);
        assert!(u.contains("Description=line one line two\n"));
        assert!(u.contains("ExecStart=\"/opt/d/dirscape-svc\" \"run\" \"a\\\"b$$HOME\"\n"), "{u}");
        assert!(u.contains("StandardOutput=append:/var/log/100%%/ds.log\nStandardError=append:/var/log/100%%/ds.log\n"));
        assert!(u.ends_with("\n[Install]\nWantedBy=default.target\n"));
    }

    #[test]
    fn names_and_specs_are_validated() {
        for ok in ["dirscape", "dirscape-svc", "a.b_c-1", "com.example.dirscape"] {
            validate_name(ok).unwrap();
        }
        let long = "a".repeat(65);
        for bad in ["", ".hidden", "-x", "a/b", "a b", "..", "a\\b", "x\0y", long.as_str()] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        let mut spec = ServiceSpec::new("relative/dirscape-svc");
        assert!(validate_spec(&spec).is_err());
        spec.exe = if cfg!(windows) { "C:\\x\\dirscape-svc.exe".into() } else { "/x/dirscape-svc".into() };
        validate_spec(&spec).unwrap();
        spec.args.push("bad\0arg".into());
        assert!(validate_spec(&spec).is_err());
        assert!(install(&ServiceSpec::new("relative")).is_err());
        assert!(status("../evil").is_err());
    }

    #[test]
    fn user_sid_is_appended_once() {
        let args = vec!["run".to_string()];
        assert_eq!(with_user_sid(&args, "S-1-5-18"), ["run", "--user-sid", "S-1-5-18"]);
        let given = vec!["run".to_string(), "--user-sid".into(), "S-1-5-21-1".into()];
        assert_eq!(with_user_sid(&given, "S-1-5-18"), given);
        let eq = vec!["--user-sid=S-1-5-21-1".to_string()];
        assert_eq!(with_user_sid(&eq, "S-1-5-18"), eq);
    }

    #[test]
    fn a_service_that_was_never_installed_reports_so() {
        // A name no test or user installs; works without elevation on every OS.
        assert_eq!(status("dirscape-test-never-installed").unwrap(), ServiceState::NotInstalled);
    }
}
