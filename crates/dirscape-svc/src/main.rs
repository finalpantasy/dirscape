//! `dirscape-svc`: the background indexer.
//!
//! ```text
//! dirscape-svc run [--console] [--user-sid SID] [--root PATH]...   serve (foreground under a supervisor)
//! dirscape-svc --console                                           same as `run --console`
//! dirscape-svc install | uninstall | start | stop | status
//! ```
//!
//! Owns the indexes (one exclusive writer per index file), runs scanner + change feed per
//! volume, serves the protocol over the user-only IPC endpoint, records history snapshots, and
//! NEVER performs file actions or reads file contents (delete/move/compress/hash run in the
//! user's own process, see dirscape-tools).

use dirscape_core::CancelToken;
use dirscape_proto::Server;
use dirscape_svc::config::Config;
use dirscape_svc::engine::{Engine, EngineOptions};
use dirscape_svc::log::{self, Level};
use dirscape_svc::roots::default_roots;
use dirscape_svc::{log_error, log_info, log_warn};
use dirscape_sys::dirs::DataDirs;
use dirscape_sys::ipc::{AccessPolicy, Endpoint, IpcListener};
use dirscape_sys::service::{self, ServiceSpec, ServiceState};
use dirscape_sys::SysError;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const SERVICE_NAME: &str = "dirscape";

const USAGE: &str = "dirscape-svc: the Dirscape background indexer

usage:
  dirscape-svc run [--console] [--user-sid SID] [--root PATH]...
  dirscape-svc --console              run in the foreground, log to stderr
  dirscape-svc install                register and start the service (needs admin on Windows)
  dirscape-svc uninstall              stop and remove it (index data stays)
  dirscape-svc start | stop | status

The service indexes every fixed local volume unless config.toml names roots.";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = real_main(&args);
    std::process::exit(code);
}

#[derive(Default)]
struct RunArgs {
    console: bool,
    user_sid: Option<String>,
    roots: Vec<PathBuf>,
}

fn parse_run_args(args: &[String]) -> Result<RunArgs, String> {
    let mut out = RunArgs::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--console" => out.console = true,
            "--user-sid" => out.user_sid = Some(it.next().ok_or("--user-sid needs a value")?.clone()),
            "--root" => out.roots.push(PathBuf::from(it.next().ok_or("--root needs a value")?)),
            "run" => {}
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(out)
}

fn real_main(args: &[String]) -> i32 {
    let cmd = args.iter().find(|a| !a.starts_with('-')).map(String::as_str);
    match cmd {
        None | Some("run") => {
            if args.iter().any(|a| a == "-h" || a == "--help") {
                println!("{USAGE}");
                return 0;
            }
            match parse_run_args(args) {
                Ok(r) => run_service(r),
                Err(e) => {
                    eprintln!("dirscape-svc: {e}\n\n{USAGE}");
                    2
                }
            }
        }
        Some("install") => install(),
        Some("uninstall") => simple(|| service::uninstall(SERVICE_NAME), "service removed (index data was left in place)"),
        Some("start") => simple(|| service::start(SERVICE_NAME), "service started"),
        Some("stop") => simple(|| service::stop(SERVICE_NAME), "service stopped"),
        Some("status") => match service::status(SERVICE_NAME) {
            Ok(s) => {
                println!(
                    "{}",
                    match s {
                        ServiceState::NotInstalled => "not installed",
                        ServiceState::Stopped => "installed, stopped",
                        ServiceState::Running => "running",
                        ServiceState::Unknown => "unknown",
                    }
                );
                0
            }
            Err(e) => fail(e),
        },
        Some(other) => {
            eprintln!("dirscape-svc: unknown command {other}\n\n{USAGE}");
            2
        }
    }
}

fn fail(e: SysError) -> i32 {
    match e {
        SysError::NotElevated(m) => {
            eprintln!("dirscape-svc: this needs an administrator prompt ({m})");
            3
        }
        other => {
            eprintln!("dirscape-svc: {other}");
            1
        }
    }
}

fn simple(f: impl FnOnce() -> dirscape_sys::Result<()>, ok: &str) -> i32 {
    match f() {
        Ok(()) => {
            println!("{ok}");
            0
        }
        Err(e) => fail(e),
    }
}

fn install() -> i32 {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("dirscape-svc: cannot find my own path: {e}");
            return 1;
        }
    };
    let dirs = match DataDirs::discover() {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    let mut spec = ServiceSpec::new(exe);
    spec.log_path = Some(dirs.logs.join("dirscape-svc.log"));
    // The Windows service runs as LocalSystem; it needs to know whose pipe to serve (design
    // call 1). The interactive user's SID is recorded here from the elevated prompt.
    #[cfg(windows)]
    match service::interactive_user_id() {
        Ok(sid) => {
            spec.args.push("--user-sid".into());
            spec.args.push(sid);
        }
        Err(e) => return fail(e),
    }
    match service::install(&spec) {
        Ok(o) => {
            if let Some(p) = &o.definition_path {
                println!("service definition: {}", p.display());
            }
            println!("{}", if o.started { "service installed and started" } else { "service installed" });
            for n in &o.notes {
                println!("note: {n}");
            }
            0
        }
        Err(e) => fail(e),
    }
}

fn endpoint_for(sid: Option<&str>) -> Result<Endpoint, String> {
    match sid {
        Some(sid) => Endpoint::for_user(sid),
        None => Endpoint::service_default(),
    }
    .map_err(|e| e.to_string())
}

fn run_service(args: RunArgs) -> i32 {
    let console = args.console;
    let body_args = args;
    let supervised = service::run_under_supervisor(
        SERVICE_NAME,
        Box::new(move |token: CancelToken| serve(body_args, token)),
    );
    match supervised {
        Ok(code) => code,
        Err(e) => {
            eprintln!("dirscape-svc: {e}");
            if console { 1 } else { 1 }
        }
    }
}

fn serve(mut args: RunArgs, token: CancelToken) -> i32 {
    let dirs = match DataDirs::discover() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("dirscape-svc: {e}");
            return 1;
        }
    };
    log::init(Level::Info, args.console, Some(&dirs.logs.join("dirscape-svc.log")));
    let (cfg, warn) = Config::load(&dirs.config_file());
    if let Some(w) = warn {
        log_warn!("config ignored: {w}");
    }
    let roots = if !args.roots.is_empty() {
        args.roots.clone()
    } else if !cfg.root_paths().is_empty() {
        cfg.root_paths()
    } else {
        default_roots()
    };

    // Started by the supervisor without `--user-sid`: serve whoever the installer recorded.
    // A console run keeps serving the user who started it.
    if args.user_sid.is_none() && !args.console {
        args.user_sid = service::installed_user_id(SERVICE_NAME).ok().flatten();
    }
    let endpoint = match endpoint_for(args.user_sid.as_deref()) {
        Ok(e) => e,
        Err(e) => {
            log_error!("cannot work out the IPC endpoint: {e}");
            return 1;
        }
    };
    let policy = match &args.user_sid {
        Some(sid) => AccessPolicy::UserSid(sid.clone()),
        None => AccessPolicy::CurrentUserOnly,
    };
    // Bind first: a second instance fails fast, before any scanning starts.
    let listener = match IpcListener::bind(&endpoint, &policy) {
        Ok(l) => l,
        Err(e) => {
            log_error!("cannot listen on {}: {e}", endpoint.display());
            eprintln!("dirscape-svc: cannot listen on {}: {e}", endpoint.display());
            return 1;
        }
    };

    let mut opts = EngineOptions::service(roots, dirs.clone());
    opts.cancel = token.clone();
    opts.persist_interval = Duration::from_secs(cfg.service.persist_interval_secs.max(30));
    opts.rescan_interval = (cfg.service.rescan_interval_secs > 0).then(|| Duration::from_secs(cfg.service.rescan_interval_secs));
    opts.history = cfg.service.history;
    opts.exclude = cfg.exclude_paths();
    opts.allowed_user = args.user_sid.clone().or_else(|| dirscape_sys::ipc::current_user_id().ok());
    let engine = match Engine::start(opts) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            log_error!("cannot start the engine: {e}");
            eprintln!("dirscape-svc: {e}");
            return 1;
        }
    };
    log_info!("serving on {}", endpoint.display());
    let server = Server::new(engine.clone(), endpoint, policy);
    let result = server.run_on(&listener, &token);
    log_info!("stopping");
    engine.stop();
    match result {
        Ok(()) => 0,
        Err(e) => {
            log_error!("server stopped: {e}");
            1
        }
    }
}
