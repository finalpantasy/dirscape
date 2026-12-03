//! Data, config, log and runtime directories (design: "Calls made after review" 3 and 9).
//!
//! | | service data (`service_data`) | user data (`user_data`) | config | logs | runtime (socket) |
//! |---|---|---|---|---|---|
//! | Windows | `%ProgramData%\Dirscape` | `%LocalAppData%\Dirscape` | `%LocalAppData%\Dirscape` | `<data>\logs` | pipe, no dir |
//! | macOS | `~/Library/Application Support/Dirscape` (same as user) | same | same | `~/Library/Logs/Dirscape` | `~/Library/Application Support/Dirscape` |
//! | Linux | `$XDG_DATA_HOME/dirscape` (`~/.local/share/dirscape`) (same as user) | same | `$XDG_CONFIG_HOME/dirscape` | `$XDG_STATE_HOME/dirscape/logs` (`~/.local/state/...`) | `$XDG_RUNTIME_DIR`, else `/tmp/dirscape-<uid>` (0700) |
//!
//! Sub-layout under a data dir (same on every OS):
//! `index/<volume key>.dsidx` (+ `.lock`), `history/`, and under user data only:
//! `actions/` (action log) and `config.toml` lives in `config`.

use crate::Result;
use std::ffi::OsString;
use std::path::PathBuf;

/// Which process writes the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexRole {
    /// The background service. Windows: `%ProgramData%\Dirscape\index`. Elsewhere same as
    /// `Fallback`.
    Service,
    /// The in-process fallback engine of the CLI/UI, running as the user.
    Fallback,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataDirs {
    pub service_data: PathBuf,
    pub user_data: PathBuf,
    pub config: PathBuf,
    pub logs: PathBuf,
    /// Directory holding the Unix socket. On Windows it is `user_data` and unused for IPC.
    pub runtime: PathBuf,
}

impl DataDirs {
    /// Resolve from the process environment. Does not create anything.
    pub fn discover() -> Result<DataDirs> {
        Self::discover_with(&|k| std::env::var_os(k))
    }

    /// Same with an injectable environment, for tests (`USERPROFILE`, `LOCALAPPDATA`,
    /// `PROGRAMDATA`, `HOME`, `XDG_*`).
    pub fn discover_with(env: &dyn Fn(&str) -> Option<OsString>) -> Result<DataDirs> {
        let get = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let missing = |what: &str| {
            crate::SysError::Other(format!("cannot locate {what}: environment variable missing"))
        };

        #[cfg(windows)]
        {
            let local = match get("LOCALAPPDATA") {
                Some(p) => p,
                None => get("USERPROFILE")
                    .ok_or_else(|| missing("LOCALAPPDATA"))?
                    .join("AppData")
                    .join("Local"),
            };
            let program_data =
                get("PROGRAMDATA").unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
            let user_data = local.join("Dirscape");
            Ok(DataDirs {
                logs: user_data.join("logs"),
                config: user_data.clone(),
                runtime: user_data.clone(),
                service_data: program_data.join("Dirscape"),
                user_data,
            })
        }
        #[cfg(target_os = "macos")]
        {
            let home = get("HOME").ok_or_else(|| missing("HOME"))?;
            let support = home.join("Library").join("Application Support").join("Dirscape");
            Ok(DataDirs {
                service_data: support.clone(),
                user_data: support.clone(),
                config: support.clone(),
                runtime: support,
                logs: home.join("Library").join("Logs").join("Dirscape"),
            })
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let home = get("HOME");
            let under_home = |rel: &str| -> Result<PathBuf> {
                Ok(home.clone().ok_or_else(|| missing("HOME"))?.join(rel))
            };
            let data = match get("XDG_DATA_HOME") {
                Some(p) => p,
                None => under_home(".local/share")?,
            }
            .join("dirscape");
            let config = match get("XDG_CONFIG_HOME") {
                Some(p) => p,
                None => under_home(".config")?,
            }
            .join("dirscape");
            let state = match get("XDG_STATE_HOME") {
                Some(p) => p,
                None => under_home(".local/state")?,
            }
            .join("dirscape");
            let runtime = match get("XDG_RUNTIME_DIR") {
                Some(p) => p,
                // SAFETY: getuid has no preconditions and cannot fail.
                None => PathBuf::from(format!("/tmp/dirscape-{}", unsafe { libc::getuid() })),
            };
            Ok(DataDirs {
                service_data: data.clone(),
                user_data: data,
                config,
                logs: state.join("logs"),
                runtime,
            })
        }
    }

    pub fn index_dir(&self, role: IndexRole) -> PathBuf {
        match role {
            IndexRole::Service => self.service_data.join("index"),
            IndexRole::Fallback => self.user_data.join("index"),
        }
    }
    pub fn history_dir(&self, role: IndexRole) -> PathBuf {
        match role {
            IndexRole::Service => self.service_data.join("history"),
            IndexRole::Fallback => self.user_data.join("history"),
        }
    }
    /// The action log is always the user's (all file actions run in the user's process).
    pub fn action_log_dir(&self) -> PathBuf {
        self.user_data.join("actions")
    }
    pub fn config_file(&self) -> PathBuf {
        self.config.join("config.toml")
    }
    /// Directory of cleanup-detector data files supplied by the user (builtin ones are embedded).
    pub fn detectors_dir(&self) -> PathBuf {
        self.config.join("detectors")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(*v))
    }

    #[cfg(windows)]
    #[test]
    fn windows_layout() {
        let d = DataDirs::discover_with(&env_of(&[
            ("LOCALAPPDATA", r"C:\Users\u\AppData\Local"),
            ("PROGRAMDATA", r"C:\ProgramData"),
        ]))
        .unwrap();
        assert_eq!(d.service_data, PathBuf::from(r"C:\ProgramData\Dirscape"));
        assert_eq!(
            d.index_dir(IndexRole::Fallback),
            PathBuf::from(r"C:\Users\u\AppData\Local\Dirscape\index")
        );
        assert_eq!(
            d.index_dir(IndexRole::Service),
            PathBuf::from(r"C:\ProgramData\Dirscape\index")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_layout() {
        let d = DataDirs::discover_with(&env_of(&[("HOME", "/Users/u")])).unwrap();
        assert_eq!(d.user_data, PathBuf::from("/Users/u/Library/Application Support/Dirscape"));
        assert_eq!(d.logs, PathBuf::from("/Users/u/Library/Logs/Dirscape"));
        assert_eq!(d.index_dir(IndexRole::Service), d.index_dir(IndexRole::Fallback));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn linux_layout() {
        let d = DataDirs::discover_with(&env_of(&[
            ("HOME", "/home/u"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ]))
        .unwrap();
        assert_eq!(d.user_data, PathBuf::from("/home/u/.local/share/dirscape"));
        assert_eq!(d.config, PathBuf::from("/home/u/.config/dirscape"));
        assert_eq!(d.logs, PathBuf::from("/home/u/.local/state/dirscape/logs"));
        assert_eq!(d.runtime, PathBuf::from("/run/user/1000"));
        let d = DataDirs::discover_with(&env_of(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "/x")]))
            .unwrap();
        assert_eq!(d.user_data, PathBuf::from("/x/dirscape"));
    }
}
