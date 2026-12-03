//! macOS: a LaunchAgent in `~/Library/LaunchAgents`, loaded into the user's GUI domain
//! (`gui/<uid>`) with `launchctl bootstrap`. Runs as the user, so no admin rights are needed.
//!
//! `stop` unloads the agent (`bootout`), because `KeepAlive` would otherwise restart a killed
//! process at once. `start` loads it again. The plist stays, so the agent still comes back at the
//! next login until `uninstall`.

use super::unix::{Ctl, Layout, write_file_atomic};
use super::{InstallOutcome, ServiceSpec, ServiceState, render_launch_agent_plist};
use crate::{Result, SysError};
use std::path::PathBuf;

const LAUNCHCTL: &str = "launchctl";

pub(crate) fn plist_path(l: &Layout, name: &str) -> PathBuf {
    l.home.join("Library").join("LaunchAgents").join(format!("{name}.plist"))
}

fn domain(l: &Layout) -> String {
    format!("gui/{}", l.uid)
}

fn target(l: &Layout, name: &str) -> String {
    format!("gui/{}/{name}", l.uid)
}

fn ctl_err(what: &str, e: std::io::Error) -> SysError {
    SysError::Other(format!("cannot run launchctl {what}: {e}"))
}

/// `launchctl print` output to a state. Pure.
///
/// A loaded job prints `state = running` (with `pid = N`) or `state = waiting`/`not running`.
pub(crate) fn parse_print(stdout: &str) -> ServiceState {
    let mut state = None;
    let mut has_pid = false;
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("state = ") {
            state = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("pid = ") {
            has_pid = v.trim().parse::<u32>().is_ok();
        }
    }
    match state.as_deref() {
        Some("running") => ServiceState::Running,
        Some(_) if has_pid => ServiceState::Running,
        Some(_) => ServiceState::Stopped,
        None if has_pid => ServiceState::Running,
        None => ServiceState::Unknown,
    }
}

fn is_loaded(l: &Layout, ctl: &dyn Ctl, name: &str) -> Result<Option<ServiceState>> {
    let t = target(l, name);
    let out = ctl.run(LAUNCHCTL, &["print", &t]).map_err(|e| ctl_err("print", e))?;
    Ok(out.ok().then(|| parse_print(&out.stdout)))
}

fn bootstrap(l: &Layout, ctl: &dyn Ctl, plist: &std::path::Path) -> Result<std::result::Result<(), String>> {
    let d = domain(l);
    let p = plist.to_string_lossy();
    let out = ctl.run(LAUNCHCTL, &["bootstrap", &d, &p]).map_err(|e| ctl_err("bootstrap", e))?;
    Ok(if out.ok() { Ok(()) } else { Err(out.detail()) })
}

pub(crate) fn install(l: &Layout, ctl: &dyn Ctl, spec: &ServiceSpec) -> Result<InstallOutcome> {
    let path = plist_path(l, &spec.name);
    if let Some(dir) = spec.log_path.as_ref().and_then(|p| p.parent()) {
        std::fs::create_dir_all(dir)?;
    }
    write_file_atomic(&path, &render_launch_agent_plist(spec), 0o644)?;
    let mut out = InstallOutcome { definition_path: Some(path.clone()), ..Default::default() };

    // Reinstall: unload the old definition first so the new one takes effect.
    if is_loaded(l, ctl, &spec.name)?.is_some() {
        let t = target(l, &spec.name);
        let _ = ctl.run(LAUNCHCTL, &["bootout", &t]).map_err(|e| ctl_err("bootout", e))?;
    }
    match bootstrap(l, ctl, &path)? {
        Ok(()) => {
            let t = target(l, &spec.name);
            // RunAtLoad already starts it; kickstart makes sure after a quick reload.
            let _ = ctl.run(LAUNCHCTL, &["kickstart", &t]).map_err(|e| ctl_err("kickstart", e))?;
            out.started = true;
        }
        Err(why) => out.notes.push(format!(
            "The agent is installed but was not started now ({why}). It will start at your next login, or run `launchctl bootstrap {} {}` from a desktop session.",
            domain(l),
            path.display()
        )),
    }
    Ok(out)
}

pub(crate) fn uninstall(l: &Layout, ctl: &dyn Ctl, name: &str) -> Result<()> {
    let t = target(l, name);
    // Not loaded is fine.
    let _ = ctl.run(LAUNCHCTL, &["bootout", &t]).map_err(|e| ctl_err("bootout", e))?;
    match std::fs::remove_file(plist_path(l, name)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn start(l: &Layout, ctl: &dyn Ctl, name: &str) -> Result<()> {
    let path = plist_path(l, name);
    if !path.is_file() {
        return Err(SysError::NotFound(path));
    }
    if is_loaded(l, ctl, name)?.is_none() {
        if let Err(why) = bootstrap(l, ctl, &path)? {
            return Err(SysError::Other(format!("launchctl bootstrap failed: {why}")));
        }
    }
    let t = target(l, name);
    let out = ctl.run(LAUNCHCTL, &["kickstart", &t]).map_err(|e| ctl_err("kickstart", e))?;
    if out.ok() { Ok(()) } else { Err(SysError::Other(format!("launchctl kickstart failed: {}", out.detail()))) }
}

pub(crate) fn stop(l: &Layout, ctl: &dyn Ctl, name: &str) -> Result<()> {
    let path = plist_path(l, name);
    if !path.is_file() {
        return Err(SysError::NotFound(path));
    }
    if is_loaded(l, ctl, name)?.is_none() {
        return Ok(());
    }
    let t = target(l, name);
    let out = ctl.run(LAUNCHCTL, &["bootout", &t]).map_err(|e| ctl_err("bootout", e))?;
    if out.ok() { Ok(()) } else { Err(SysError::Other(format!("launchctl bootout failed: {}", out.detail()))) }
}

pub(crate) fn status(l: &Layout, ctl: &dyn Ctl, name: &str) -> Result<ServiceState> {
    if !plist_path(l, name).is_file() {
        return Ok(ServiceState::NotInstalled);
    }
    Ok(is_loaded(l, ctl, name)?.unwrap_or(ServiceState::Stopped))
}

#[cfg(test)]
mod tests {
    use super::super::unix::fake::{FakeCtl, out};
    use super::*;

    fn layout(d: &tempfile::TempDir) -> Layout {
        Layout { home: d.path().to_path_buf(), config_home: d.path().join(".config"), uid: 501 }
    }

    const RUNNING: &str = "gui/501/dirscape = {\n\tstate = running\n\tpid = 4242\n}\n";
    const WAITING: &str = "gui/501/dirscape = {\n\tstate = not running\n}\n";

    #[test]
    fn print_output_is_classified() {
        assert_eq!(parse_print(RUNNING), ServiceState::Running);
        assert_eq!(parse_print(WAITING), ServiceState::Stopped);
        assert_eq!(parse_print("state = waiting\n\tpid = 7\n"), ServiceState::Running);
        assert_eq!(parse_print(""), ServiceState::Unknown);
    }

    #[test]
    fn install_writes_the_plist_then_loads_and_kicks() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let spec = ServiceSpec::new("/opt/dirscape/dirscape-svc");
        let ctl = FakeCtl::default();
        ctl.when("print", Ok(out(113, "", "Could not find service")));
        let res = install(&l, &ctl, &spec).unwrap();
        assert!(res.started, "{res:?}");
        let plist = plist_path(&l, "dirscape");
        assert_eq!(res.definition_path.as_deref(), Some(plist.as_path()));
        assert_eq!(std::fs::read_to_string(&plist).unwrap(), render_launch_agent_plist(&spec));
        assert_eq!(
            ctl.lines(),
            vec![
                "launchctl print gui/501/dirscape".to_string(),
                format!("launchctl bootstrap gui/501 {}", plist.display()),
                "launchctl kickstart gui/501/dirscape".to_string(),
            ]
        );
    }

    #[test]
    fn reinstall_boots_out_the_loaded_definition_first() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let ctl = FakeCtl::default();
        ctl.when("print", Ok(out(0, RUNNING, "")));
        install(&l, &ctl, &ServiceSpec::new("/opt/x/dirscape-svc")).unwrap();
        let lines = ctl.lines();
        assert_eq!(lines[1], "launchctl bootout gui/501/dirscape");
        assert!(lines[2].starts_with("launchctl bootstrap gui/501 "));
    }

    #[test]
    fn install_without_a_gui_session_keeps_the_plist_and_explains() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let ctl = FakeCtl::default();
        ctl.when("print", Ok(out(113, "", "")));
        ctl.when("bootstrap", Ok(out(5, "", "Bootstrap failed: 5: Input/output error")));
        let res = install(&l, &ctl, &ServiceSpec::new("/opt/x/dirscape-svc")).unwrap();
        assert!(!res.started);
        assert!(res.notes[0].contains("next login"), "{:?}", res.notes);
        assert!(plist_path(&l, "dirscape").is_file());
        assert!(!ctl.lines().iter().any(|c| c.contains("kickstart")));
    }

    #[test]
    fn status_start_stop_uninstall() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let ctl = FakeCtl::default();
        assert_eq!(status(&l, &ctl, "dirscape").unwrap(), ServiceState::NotInstalled);
        assert!(matches!(start(&l, &ctl, "dirscape"), Err(SysError::NotFound(_))));
        assert!(matches!(stop(&l, &ctl, "dirscape"), Err(SysError::NotFound(_))));
        assert!(ctl.lines().is_empty(), "no launchctl calls for an uninstalled agent");

        write_file_atomic(&plist_path(&l, "dirscape"), "x", 0o644).unwrap();
        ctl.when("print", Ok(out(0, RUNNING, "")));
        assert_eq!(status(&l, &ctl, "dirscape").unwrap(), ServiceState::Running);
        ctl.when("print", Ok(out(113, "", "")));
        assert_eq!(status(&l, &ctl, "dirscape").unwrap(), ServiceState::Stopped);

        // stop: loaded -> bootout; not loaded -> nothing more.
        let ctl = FakeCtl::default();
        ctl.when("print", Ok(out(0, RUNNING, "")));
        stop(&l, &ctl, "dirscape").unwrap();
        assert_eq!(ctl.lines()[1], "launchctl bootout gui/501/dirscape");
        let ctl = FakeCtl::default();
        ctl.when("print", Ok(out(113, "", "")));
        stop(&l, &ctl, "dirscape").unwrap();
        assert_eq!(ctl.lines().len(), 1);

        // start: not loaded -> bootstrap + kickstart.
        let ctl = FakeCtl::default();
        ctl.when("print", Ok(out(113, "", "")));
        start(&l, &ctl, "dirscape").unwrap();
        let lines = ctl.lines();
        assert!(lines[1].starts_with("launchctl bootstrap"));
        assert_eq!(lines[2], "launchctl kickstart gui/501/dirscape");

        uninstall(&l, &FakeCtl::default(), "dirscape").unwrap();
        assert!(!plist_path(&l, "dirscape").exists());
        uninstall(&l, &FakeCtl::default(), "dirscape").unwrap();
    }

    #[test]
    fn a_missing_launchctl_is_an_error_not_a_panic() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let ctl = FakeCtl::default();
        ctl.when("print", Err(std::io::Error::from(std::io::ErrorKind::NotFound)));
        assert!(install(&l, &ctl, &ServiceSpec::new("/opt/x/dirscape-svc")).is_err());
    }
}
