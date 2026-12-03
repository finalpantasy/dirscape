//! Linux: a systemd user unit in `~/.config/systemd/user`, managed with `systemctl --user`.
//! Runs as the user, so no root is needed. A user manager only runs while the user is logged in
//! unless lingering is enabled; the install notes say how to turn that on.

use super::unix::{Ctl, Layout, write_file_atomic};
use super::{InstallOutcome, ServiceSpec, ServiceState, render_systemd_user_unit};
use crate::{Result, SysError};
use std::path::PathBuf;

const SYSTEMCTL: &str = "systemctl";

pub(crate) fn unit_path(l: &Layout, name: &str) -> PathBuf {
    l.config_home.join("systemd").join("user").join(format!("{name}.service"))
}

fn ctl_err(what: &str, e: std::io::Error) -> SysError {
    SysError::Other(format!("cannot run systemctl {what}: {e}"))
}

/// `systemctl --user show -p LoadState -p ActiveState` output to a state. Pure.
pub(crate) fn parse_show(stdout: &str) -> ServiceState {
    let (mut load, mut active) = (None, None);
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("LoadState=") {
            load = Some(v.trim());
        } else if let Some(v) = line.strip_prefix("ActiveState=") {
            active = Some(v.trim());
        }
    }
    match (load, active) {
        (Some("not-found"), _) => ServiceState::NotInstalled,
        (_, Some("active" | "activating" | "reloading")) => ServiceState::Running,
        (_, Some("inactive" | "failed" | "deactivating")) => ServiceState::Stopped,
        _ => ServiceState::Unknown,
    }
}

/// A user manager that cannot be reached (no session bus, not logged in).
fn is_no_manager(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    d.contains("failed to connect to bus")
        || d.contains("no medium found")
        || d.contains("xdg_runtime_dir")
        || d.contains("not been booted with systemd")
        || d.contains("system has not been booted")
}

fn user(ctl: &dyn Ctl, args: &[&str]) -> Result<super::unix::CmdOut> {
    let mut full = vec!["--user"];
    full.extend_from_slice(args);
    ctl.run(SYSTEMCTL, &full).map_err(|e| ctl_err(args.first().copied().unwrap_or(""), e))
}

pub(crate) fn install(l: &Layout, ctl: &dyn Ctl, spec: &ServiceSpec) -> Result<InstallOutcome> {
    let path = unit_path(l, &spec.name);
    if let Some(dir) = spec.log_path.as_ref().and_then(|p| p.parent()) {
        std::fs::create_dir_all(dir)?;
    }
    write_file_atomic(&path, &render_systemd_user_unit(spec), 0o644)?;
    let mut out = InstallOutcome { definition_path: Some(path), ..Default::default() };
    let unit = format!("{}.service", spec.name);

    let reload = user(ctl, &["daemon-reload"])?;
    if !reload.ok() {
        let why = reload.detail();
        out.notes.push(if is_no_manager(&why) {
            format!("The unit file is written, but no systemd user session is reachable ({why}). Log in normally, then run `systemctl --user enable --now {unit}`.")
        } else {
            format!("The unit file is written, but systemctl daemon-reload failed: {why}")
        });
        return Ok(out);
    }
    let enable = user(ctl, &["enable", "--now", &unit])?;
    if enable.ok() {
        out.started = true;
        // A restart picks up a changed unit when reinstalling over a running one.
        let _ = user(ctl, &["try-restart", &unit])?;
    } else {
        out.notes.push(format!("systemctl enable failed: {}", enable.detail()));
    }
    out.notes.push(format!(
        "A user service runs only while you are logged in. To keep it running after logout, run `loginctl enable-linger {}`.",
        l.uid
    ));
    Ok(out)
}

pub(crate) fn uninstall(l: &Layout, ctl: &dyn Ctl, name: &str) -> Result<()> {
    let unit = format!("{name}.service");
    // Failure here (not installed, no manager) must not block removing the file.
    let _ = user(ctl, &["disable", "--now", &unit])?;
    match std::fs::remove_file(unit_path(l, name)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let _ = user(ctl, &["daemon-reload"])?;
    Ok(())
}

fn control(l: &Layout, ctl: &dyn Ctl, name: &str, verb: &str) -> Result<()> {
    let path = unit_path(l, name);
    if !path.is_file() {
        return Err(SysError::NotFound(path));
    }
    let out = user(ctl, &[verb, &format!("{name}.service")])?;
    if out.ok() { Ok(()) } else { Err(SysError::Other(format!("systemctl {verb} failed: {}", out.detail()))) }
}

pub(crate) fn start(l: &Layout, ctl: &dyn Ctl, name: &str) -> Result<()> {
    control(l, ctl, name, "start")
}

pub(crate) fn stop(l: &Layout, ctl: &dyn Ctl, name: &str) -> Result<()> {
    control(l, ctl, name, "stop")
}

pub(crate) fn status(l: &Layout, ctl: &dyn Ctl, name: &str) -> Result<ServiceState> {
    if !unit_path(l, name).is_file() {
        return Ok(ServiceState::NotInstalled);
    }
    let out = match ctl.run(SYSTEMCTL, &["--user", "show", &format!("{name}.service"), "-p", "LoadState", "-p", "ActiveState"]) {
        Ok(o) => o,
        // No systemctl at all: the file exists, the state cannot be known.
        Err(_) => return Ok(ServiceState::Unknown),
    };
    if !out.ok() {
        return Ok(ServiceState::Unknown);
    }
    Ok(match parse_show(&out.stdout) {
        // The file is there but systemd has not loaded it yet (before a daemon-reload).
        ServiceState::NotInstalled => ServiceState::Stopped,
        s => s,
    })
}

#[cfg(test)]
mod tests {
    use super::super::unix::fake::{FakeCtl, out};
    use super::*;

    fn layout(d: &tempfile::TempDir) -> Layout {
        Layout { home: d.path().to_path_buf(), config_home: d.path().join(".config"), uid: 1000 }
    }

    #[test]
    fn show_output_is_classified() {
        assert_eq!(parse_show("LoadState=loaded\nActiveState=active\n"), ServiceState::Running);
        assert_eq!(parse_show("LoadState=loaded\nActiveState=activating\n"), ServiceState::Running);
        assert_eq!(parse_show("LoadState=loaded\nActiveState=inactive\n"), ServiceState::Stopped);
        assert_eq!(parse_show("LoadState=loaded\nActiveState=failed\n"), ServiceState::Stopped);
        assert_eq!(parse_show("LoadState=not-found\nActiveState=inactive\n"), ServiceState::NotInstalled);
        assert_eq!(parse_show(""), ServiceState::Unknown);
    }

    #[test]
    fn install_writes_the_unit_reloads_enables_and_notes_linger() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let spec = ServiceSpec::new("/opt/dirscape/dirscape-svc");
        let ctl = FakeCtl::default();
        let res = install(&l, &ctl, &spec).unwrap();
        assert!(res.started, "{res:?}");
        let path = unit_path(&l, "dirscape");
        assert_eq!(path, d.path().join(".config/systemd/user/dirscape.service"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), render_systemd_user_unit(&spec));
        assert_eq!(
            ctl.lines(),
            [
                "systemctl --user daemon-reload",
                "systemctl --user enable --now dirscape.service",
                "systemctl --user try-restart dirscape.service",
            ]
        );
        assert!(res.notes.iter().any(|n| n.contains("enable-linger")), "{:?}", res.notes);
    }

    #[test]
    fn install_without_a_user_session_leaves_the_unit_and_says_what_to_do() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let ctl = FakeCtl::default();
        ctl.when("daemon-reload", Ok(out(1, "", "Failed to connect to bus: No medium found")));
        let res = install(&l, &ctl, &ServiceSpec::new("/opt/x/dirscape-svc")).unwrap();
        assert!(!res.started);
        assert!(res.notes[0].contains("no systemd user session"), "{:?}", res.notes);
        assert!(unit_path(&l, "dirscape").is_file());
        assert_eq!(ctl.lines().len(), 1);
    }

    #[test]
    fn controls_refuse_when_not_installed_and_otherwise_forward() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let ctl = FakeCtl::default();
        assert_eq!(status(&l, &ctl, "dirscape").unwrap(), ServiceState::NotInstalled);
        assert!(matches!(start(&l, &ctl, "dirscape"), Err(SysError::NotFound(_))));
        assert!(ctl.lines().is_empty());

        write_file_atomic(&unit_path(&l, "dirscape"), "x", 0o644).unwrap();
        start(&l, &ctl, "dirscape").unwrap();
        stop(&l, &ctl, "dirscape").unwrap();
        assert_eq!(ctl.lines(), ["systemctl --user start dirscape.service", "systemctl --user stop dirscape.service"]);

        let ctl = FakeCtl::default();
        ctl.when("stop", Ok(out(5, "", "Unit dirscape.service not loaded.")));
        assert!(stop(&l, &ctl, "dirscape").is_err());

        let ctl = FakeCtl::default();
        ctl.when("show", Ok(out(0, "LoadState=loaded\nActiveState=active\n", "")));
        assert_eq!(status(&l, &ctl, "dirscape").unwrap(), ServiceState::Running);
        let ctl = FakeCtl::default();
        ctl.when("show", Ok(out(0, "LoadState=not-found\nActiveState=inactive\n", "")));
        assert_eq!(status(&l, &ctl, "dirscape").unwrap(), ServiceState::Stopped);
        let ctl = FakeCtl::default();
        ctl.when("show", Err(std::io::Error::from(std::io::ErrorKind::NotFound)));
        assert_eq!(status(&l, &ctl, "dirscape").unwrap(), ServiceState::Unknown);
    }

    #[test]
    fn uninstall_removes_the_file_even_when_systemctl_complains() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        write_file_atomic(&unit_path(&l, "dirscape"), "x", 0o644).unwrap();
        let ctl = FakeCtl::default();
        ctl.when("disable", Ok(out(1, "", "Failed to connect to bus")));
        uninstall(&l, &ctl, "dirscape").unwrap();
        assert!(!unit_path(&l, "dirscape").exists());
        assert_eq!(ctl.lines().last().unwrap(), "systemctl --user daemon-reload");
        uninstall(&l, &FakeCtl::default(), "dirscape").unwrap();
    }
}
