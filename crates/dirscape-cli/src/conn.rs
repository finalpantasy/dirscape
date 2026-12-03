//! Choosing where answers come from: the background service when it answers, else an engine in
//! this process. Command code only ever sees a [`Session`] (a `Client`), never the difference.

use crate::cli::Global;
use crate::err::{CliError, CliResult};
use crate::out;
use dirscape_proto::{Client, ClientError, ClientInfo, ClientResult, ErrorCode, InProcessClient, IpcClient};
use dirscape_svc::config::Config;
use dirscape_svc::engine::{Engine, EngineOptions, Readiness};
use dirscape_sys::dirs::DataDirs;
use dirscape_sys::ipc::Endpoint;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Environment overrides (tests, unusual installs).
pub const ENV_NO_SERVICE: &str = "DIRSCAPE_NO_SERVICE";
pub const ENV_ENDPOINT: &str = "DIRSCAPE_ENDPOINT";
pub const ENV_ROOTS: &str = "DIRSCAPE_ROOTS";

/// Lexically absolute, with `.` and `..` resolved (no filesystem access, symlinks untouched).
pub fn abs(p: &Path) -> PathBuf {
    let base = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut out = PathBuf::new();
    for c in base.components() {
        match c {
            Component::ParentDir => {
                // Never pop a root or prefix.
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn abs_str(p: &Path) -> String {
    abs(p).to_string_lossy().into_owned()
}

/// What a fallback engine indexes when nothing else says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultRoot {
    Cwd,
    Home,
}

/// What a command needs from the engine if it has to run one in this process.
#[derive(Clone, Debug)]
pub struct Scope {
    /// Folders the command is about (absolute). Used to pick fallback roots.
    pub paths: Vec<PathBuf>,
    pub default_root: DefaultRoot,
    /// Keep the index current while the command runs (watch, mcp).
    pub follow: bool,
    pub force_rescan: bool,
}

impl Scope {
    pub fn new(paths: Vec<PathBuf>) -> Scope {
        Scope { paths: paths.iter().map(|p| abs(p)).collect(), default_root: DefaultRoot::Cwd, follow: false, force_rescan: false }
    }
    pub fn none() -> Scope {
        Scope::new(Vec::new())
    }
    pub fn follow(mut self) -> Scope {
        self.follow = true;
        self
    }
    pub fn rescan(mut self) -> Scope {
        self.force_rescan = true;
        self
    }
}

#[derive(Clone, Debug)]
pub enum Mode {
    Service { endpoint: String },
    InProcess,
}

pub struct Session {
    client: Box<dyn Client>,
    pub mode: Mode,
    engine: Option<Arc<Engine>>,
    g: Global,
    scope: Scope,
    no_service_reason: Option<String>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Persist the index (and stop workers) before the process exits.
        if let Some(e) = &self.engine {
            e.stop();
        }
    }
}

fn client_info() -> ClientInfo {
    ClientInfo { name: "ds".into(), version: env!("CARGO_PKG_VERSION").into() }
}

fn env_nonempty(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

fn service_endpoint() -> ClientResult<Endpoint> {
    if let Some(v) = env_nonempty(ENV_ENDPOINT) {
        return Ok(if cfg!(windows) { Endpoint::NamedPipe(v) } else { Endpoint::UnixSocket(PathBuf::from(v)) });
    }
    Endpoint::service_default().map_err(|e| ClientError::Transport(e.to_string()))
}

/// Try the service. `Ok(None)` with the reason when it is not there.
fn try_service(g: &Global) -> CliResult<Result<(IpcClient, Mode), String>> {
    if g.no_service || env_nonempty(ENV_NO_SERVICE).is_some_and(|v| v != "0") {
        return Ok(Err("service use is switched off".into()));
    }
    let ep = match service_endpoint() {
        Ok(e) => e,
        Err(e) => return Ok(Err(e.to_string())),
    };
    match IpcClient::connect(&ep, &client_info(), Duration::from_secs(2)) {
        Ok(c) => {
            let mode = Mode::Service { endpoint: ep.display() };
            Ok(Ok((c, mode)))
        }
        Err(ClientError::NotRunning(_)) => Ok(Err(format!("not running ({})", ep.display()))),
        Err(e) => Ok(Err(e.to_string())),
    }
}

impl Session {
    /// Connect to the service, or start an engine in this process.
    pub fn open(g: &Global, scope: Scope) -> CliResult<Session> {
        match try_service(g)? {
            Ok((c, mode)) => Ok(Session {
                client: Box::new(c),
                mode,
                engine: None,
                g: g.clone(),
                scope,
                no_service_reason: None,
            }),
            Err(reason) => {
                let (engine, mode) = start_fallback(g, &scope, &reason)?;
                let client = InProcessClient::new(engine.clone());
                Ok(Session {
                    client: Box::new(client),
                    mode,
                    engine: Some(engine),
                    g: g.clone(),
                    scope,
                    no_service_reason: Some(reason),
                })
            }
        }
    }

    /// Only the service; never starts an engine.
    pub fn open_service_only(g: &Global) -> CliResult<Result<Session, String>> {
        match try_service(g)? {
            Ok((c, mode)) => Ok(Ok(Session {
                client: Box::new(c),
                mode,
                engine: None,
                g: g.clone(),
                scope: Scope::none(),
                no_service_reason: None,
            })),
            Err(reason) => Ok(Err(reason)),
        }
    }

    pub fn is_service(&self) -> bool {
        matches!(self.mode, Mode::Service { .. })
    }

    /// Replace a service connection by an in-process engine (the service does not index this
    /// path, or cannot do this work).
    fn switch_to_engine(&mut self, why: &str) -> CliResult<()> {
        let (engine, mode) = start_fallback(&self.g, &self.scope, why)?;
        self.client = Box::new(InProcessClient::new(engine.clone()));
        self.engine = Some(engine);
        self.mode = mode;
        Ok(())
    }

    /// Run `f`; wait out a service that is still indexing; fall back to an in-process engine
    /// when the service has no index for the request (and, with `local_ok`, when it cannot do
    /// the work at all, as with duplicate hashing).
    fn call_inner<T>(
        &mut self,
        local_ok: bool,
        mut f: impl FnMut(&mut dyn Client) -> ClientResult<T>,
    ) -> CliResult<T> {
        let deadline = Instant::now() + Duration::from_secs(300);
        let mut noted = false;
        loop {
            match f(&mut *self.client) {
                Ok(v) => return Ok(v),
                Err(ClientError::Server(e)) if self.is_service() => match e.code {
                    ErrorCode::Busy if Instant::now() < deadline => {
                        if !noted && !self.g.quiet {
                            eprintln!("note: the service is still indexing; waiting");
                            noted = true;
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    ErrorCode::Unavailable => {
                        self.switch_to_engine("the service does not index this path")?;
                    }
                    ErrorCode::Unsupported if local_ok => {
                        self.switch_to_engine("the service never reads file contents")?;
                    }
                    _ => return Err(ClientError::Server(e).into()),
                },
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub fn call<T>(&mut self, f: impl FnMut(&mut dyn Client) -> ClientResult<T>) -> CliResult<T> {
        self.call_inner(false, f)
    }

    /// Like [`call`](Self::call) but may run the work in this process when the service cannot.
    pub fn call_or_local<T>(&mut self, f: impl FnMut(&mut dyn Client) -> ClientResult<T>) -> CliResult<T> {
        self.call_inner(true, f)
    }

    /// The raw client, for streaming calls.
    pub fn client(&mut self) -> &mut dyn Client {
        &mut *self.client
    }

    pub fn no_service_reason(&self) -> Option<&str> {
        self.no_service_reason.as_deref()
    }
}

/// Folders a fallback engine indexes.
pub fn fallback_roots(g: &Global, scope: &Scope, cfg: &Config) -> CliResult<Vec<PathBuf>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let explicit: Vec<PathBuf> = g.roots.iter().map(|p| abs(p)).collect();
    if !explicit.is_empty() {
        roots = explicit;
    } else if let Some(v) = env_nonempty(ENV_ROOTS) {
        roots = std::env::split_paths(&v).map(|p| abs(&p)).collect();
    } else if !scope.paths.is_empty() {
        for p in &scope.paths {
            // A file or a missing path: index its folder.
            let dir = if p.is_dir() { p.clone() } else { p.parent().map(Path::to_path_buf).unwrap_or_else(|| p.clone()) };
            roots.push(dir);
        }
    } else if !cfg.roots.is_empty() {
        roots = cfg.root_paths();
    } else {
        let base = match scope.default_root {
            DefaultRoot::Cwd => std::env::current_dir().map_err(|e| CliError::Io(format!("cannot read the current folder: {e}")))?,
            DefaultRoot::Home => home_dir().unwrap_or(std::env::current_dir().map_err(|e| CliError::Io(e.to_string()))?),
        };
        roots.push(abs(&base));
    }
    roots.retain(|r| r.is_dir());
    // Drop roots inside another root (one index per tree).
    let mut kept: Vec<PathBuf> = Vec::new();
    roots.sort_by_key(|r| r.components().count());
    for r in roots {
        if !kept.iter().any(|k| r.starts_with(k)) {
            kept.push(r);
        }
    }
    if kept.is_empty() {
        return Err(CliError::Usage("no folder to index: pass a folder with --root or run from an existing folder".into()));
    }
    Ok(kept)
}

pub fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env_nonempty(var).map(PathBuf::from)
}

fn start_fallback(g: &Global, scope: &Scope, reason: &str) -> CliResult<(Arc<Engine>, Mode)> {
    let dirs = DataDirs::discover()?;
    let (cfg, cfg_warn) = Config::load(&dirs.config_file());
    if let Some(w) = cfg_warn {
        if !g.quiet {
            eprintln!("note: {w}");
        }
    }
    let roots = fallback_roots(g, scope, &cfg)?;
    let mut opts = EngineOptions::fallback(roots.clone(), dirs);
    opts.max_index_age = Some(Duration::from_secs(cfg.fallback.max_age_secs));
    opts.follow = scope.follow;
    opts.force_rescan = scope.force_rescan;
    opts.exclude = cfg.exclude_paths();
    if !g.quiet {
        let names: Vec<String> = roots.iter().map(|r| r.display().to_string()).collect();
        // The reason can carry the pipe name, which holds the account SID: keep only its head.
        let reason = reason.split(" (").next().unwrap_or_default();
        eprintln!(
            "note: no background service ({reason}); indexing {} in this process (run `dirscape-svc install` for instant answers across all volumes)",
            names.join(", ")
        );
    }
    let engine = Engine::start(opts).map_err(CliError::Other)?;
    let engine = Arc::new(engine);
    let started = Instant::now();
    let tty = out::stderr_is_terminal() && !g.quiet;
    let mut shown = false;
    let ready = engine.wait_ready(Duration::from_secs(6 * 3600), &mut |r| {
        if tty && started.elapsed() > Duration::from_millis(800) {
            if let Readiness::Building { scanned_entries } = r {
                eprint!("\rindexing... {scanned_entries} entries   ");
                shown = true;
            }
        }
    });
    if shown {
        eprintln!("\rindexed in {:.1}s                    ", started.elapsed().as_secs_f64());
    }
    match ready {
        Readiness::Ready => {}
        Readiness::Failed(msgs) => {
            // Partial failure is reported; total failure is an error.
            if msgs.len() >= roots.len() {
                return Err(CliError::Other(format!("cannot index: {}", msgs.join("; "))));
            }
            if !g.quiet {
                for m in msgs {
                    eprintln!("warning: {m}");
                }
            }
        }
        Readiness::Building { .. } => return Err(CliError::Other("indexing did not finish".into())),
    }
    Ok((engine, Mode::InProcess))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abs_resolves_dots_without_touching_disk() {
        let base = if cfg!(windows) { r"C:\a\b" } else { "/a/b" };
        let p = abs(&Path::new(base).join("..").join("c").join(".").join("d"));
        let want = if cfg!(windows) { r"C:\a\c\d" } else { "/a/c/d" };
        assert_eq!(p, PathBuf::from(want));
        // `..` at the root stays at the root.
        let root = if cfg!(windows) { r"C:\..\x" } else { "/../x" };
        let p = abs(Path::new(root));
        assert!(p.ends_with("x"));
        assert!(p.components().count() <= 3);
    }

    #[test]
    fn roots_dedupe_nested_and_need_existing_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().to_path_buf();
        let inner = outer.join("in");
        std::fs::create_dir_all(&inner).unwrap();
        let g = Global { roots: vec![inner.clone(), outer.clone(), outer.join("missing")], ..Default::default() };
        let roots = fallback_roots(&g, &Scope::none(), &Config::default()).unwrap();
        assert_eq!(roots, vec![abs(&outer)]);
        let g = Global { roots: vec![outer.join("missing")], ..Default::default() };
        assert!(fallback_roots(&g, &Scope::none(), &Config::default()).is_err());
    }

    #[test]
    fn scope_paths_pick_the_containing_folder_for_files() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, b"x").unwrap();
        let roots = fallback_roots(&Global::default(), &Scope::new(vec![f]), &Config::default()).unwrap();
        assert_eq!(roots, vec![abs(tmp.path())]);
    }
}
