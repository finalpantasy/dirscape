//! watch, status, rescan.

use super::fmt_for;
use crate::cli::*;
use crate::conn::{Mode, Scope, Session, abs, abs_str};
use crate::err::{CliError, CliResult};
use crate::schema::*;
use crate::{out, render};
use dirscape_proto::*;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub fn watch(g: &Global, a: WatchArgs) -> CliResult<()> {
    let path = a.path.as_deref().map(abs);
    let filter = LiveFilter {
        path_prefix: path.as_ref().map(|p| abs_str(p)),
        min_bytes_per_sec: a.min_rate,
    };
    let scope = Scope::new(path.iter().cloned().collect()).follow();
    let mut s = Session::open(g, scope)?;
    let deadline = a.for_secs.map(|n| Instant::now() + Duration::from_secs(n));
    let f = fmt_for(g, path.clone());
    let mut seen = 0usize;
    let result = s.client().call(
        Request::LiveFeedSubscribe { filter },
        &mut |ev| {
            if let Event::Write(w) = ev {
                if g.json {
                    out::json_line(&w);
                } else {
                    out::emitln(&render::write_line(&w, g.agent, f.base.as_deref()));
                }
                seen += 1;
            }
            // Progress events are the server's heartbeat; they let a quiet feed still end on time.
            if a.count.is_some_and(|c| seen >= c) || deadline.is_some_and(|d| Instant::now() >= d) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    );
    match result {
        Ok(_) => Ok(()),
        Err(ClientError::Server(e)) if e.code == ErrorCode::Cancelled => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn status(g: &Global) -> CliResult<()> {
    // Status is about the service. Only start an engine when asked to look at one explicitly.
    let explicit_local = g.no_service || !g.roots.is_empty();
    let (mut session, note) = if explicit_local {
        (Session::open(g, Scope::none())?, None)
    } else {
        match Session::open_service_only(g)? {
            Ok(s) => (s, None),
            Err(reason) => {
                if g.json {
                    out::json(&StatusOutput { mode: "none".into(), endpoint: None, note: Some(reason.clone()), status: None });
                } else if g.agent {
                    out::emitln(&format!("service\tnot running\t{reason}"));
                } else {
                    out::emitln(&format!("service: not running ({reason})"));
                    out::emitln("Install it for instant search across every volume: dirscape-svc install");
                    out::emitln("Without it, ds indexes the current folder (or --root) inside its own process.");
                }
                return Err(CliError::Exit(4));
            }
        }
    };
    let st = session.call(|c| c.status())?;
    let (mode, endpoint) = match &session.mode {
        Mode::Service { endpoint, .. } => ("service".to_string(), Some(endpoint.clone())),
        Mode::InProcess => ("in-process".to_string(), None),
    };
    let note = note.or_else(|| session.no_service_reason().map(str::to_string));
    if g.json {
        out::json(&StatusOutput { mode, endpoint, note, status: Some(st) });
    } else if g.agent {
        out::emit(&render::status_agent(&st, &mode));
    } else {
        out::emit(&render::status_human(&st, &mode));
        out::emitln("");
    }
    Ok(())
}

pub fn rescan(g: &Global, a: RescanArgs) -> CliResult<()> {
    let path = a.path.as_deref().map(abs);
    // With a folder, load the saved index as usual and rescan only that folder; without one,
    // an in-process engine is simply started with a forced full rescan.
    // Without the service, a folder inside one already indexed in-process refreshes that index
    // (the scope names the indexed ancestor; the request still names the folder).
    let base = match (&path, g.roots.is_empty()) {
        (Some(p), true) => dirscape_sys::dirs::DataDirs::discover()
            .ok()
            .and_then(|d| dirscape_svc::engine::saved_fallback_root(&d, p))
            .unwrap_or_else(|| p.clone()),
        (Some(p), false) => p.clone(),
        (None, _) => PathBuf::new(),
    };
    let scope = Scope::new(path.iter().map(|_| base.clone()).collect());
    let mut s = Session::open(g, if path.is_some() { scope } else { scope.rescan() })?;
    if !s.is_service() && path.is_none() {
        // The engine was started with a forced rescan and has finished it.
        if g.json {
            out::json(&RescanOutput { mode: "in-process".into(), job: None, finished: true });
        } else if !g.quiet {
            out::emitln("rescanned");
        }
        return Ok(());
    }
    let req = RescanRequest { path: path.as_ref().map(|p| abs_str(p)), volume: None };
    let job = s.call(|c| c.rescan(req.clone()))?;
    let mut finished = false;
    // In process, the engine stops when this command exits, so always wait for the result.
    let in_process = !s.is_service();
    if a.wait || in_process {
        let deadline = Instant::now() + Duration::from_secs(3600);
        let mut last_msg = String::new();
        loop {
            let st = s.call(|c| c.status())?;
            match st.jobs.iter().find(|j| j.id == job) {
                None => {
                    finished = true;
                    break;
                }
                Some(j) => {
                    if !g.quiet && !g.json && j.message != last_msg {
                        eprintln!("{}", j.message);
                        last_msg = j.message.clone();
                    }
                }
            }
            if Instant::now() > deadline {
                return Err(CliError::Other("the rescan is still running after an hour; check `ds status`".into()));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    if g.json {
        out::json(&RescanOutput {
            mode: if in_process { "in-process" } else { "service" }.into(),
            job: Some(job),
            finished,
        });
    } else {
        out::emitln(&if finished { format!("rescan finished (job {job})") } else { format!("rescan started (job {job}); watch it with: ds status") });
    }
    Ok(())
}
