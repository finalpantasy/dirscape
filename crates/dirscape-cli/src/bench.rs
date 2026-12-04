//! `ds bench`: cold index, warm launch, idle memory, and search latency of Dirscape on one
//! folder, side by side with whichever competitor tools are installed (Everything's `es.exe`,
//! WizTree on Windows; plocate/locate, ncdu, dust, gdu and `du` on Linux and macOS). Missing
//! tools are skipped with a note. Results go to `<out>/bench-<timestamp>.json` and `.md`.
//!
//! What is measured, and how (also written into every report):
//! * cold index: `Engine::start` with a forced rescan into an empty private data folder until
//!   every volume is searchable, best of 3.
//! * warm launch: a fresh `ds` process (`top <root> -n 1 --json`) answering from the stored
//!   index, wall time from spawn to exit, median of 5; its peak working set is reported too.
//! * idle memory: this process's working set after the cold index is built and idle for 1.5 s,
//!   minus what it held before the engine started.
//! * search: fixed query set through the in-process client (engine + protocol, no process
//!   start), 50 runs per query by default; p50/p99 over all samples. Competitors are timed as
//!   whole processes, which includes their start-up cost.

use crate::bench_agent;
use crate::cli::{BenchArgs, Global};
use crate::conn::abs;
use crate::err::{CliError, CliResult};
use crate::procstat::{Measured, find_exe, percentile_us, run_measured};
use crate::{fmt, out};
use dirscape_proto::{Client, InProcessClient, SearchRequest};
use dirscape_svc::engine::{Engine, EngineOptions, Readiness};
use dirscape_sys::dirs::{DataDirs, IndexRole};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// (Dirscape query, Everything query, locate pattern). `None` = no equivalent in that tool.
const QUERIES: &[(&str, Option<&str>, Option<&str>)] = &[
    ("a", Some("a"), Some("a")),
    ("readme", Some("readme"), Some("readme")),
    ("ext:rs", Some("ext:rs"), Some("*.rs")),
    ("ext:md;txt", Some("ext:md;txt"), None),
    ("*.json", Some("*.json"), Some("*.json")),
    ("size:>1mb", Some("size:>1mb"), None),
    ("modified:<7d", None, None),
    ("path:src ext:rs", Some("src ext:rs"), None),
    ("type:dir test", Some("folder: test"), None),
    ("!ext:o !ext:obj test", None, None),
];

const COLD_RUNS: usize = 3;
const WARM_RUNS: usize = 5;
const TOOL_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueryStats {
    pub query: String,
    pub samples: usize,
    pub p50_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
    pub matches: u64,
    /// The engine's own timing for the same query (median).
    pub engine_p50_us: u64,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DirscapeResult {
    pub entries: u64,
    pub allocated_bytes: u64,
    pub scanner: String,
    pub feed: String,
    pub cold_index_ms: f64,
    pub cold_index_ms_all: Vec<f64>,
    pub warm_launch_ms: Option<f64>,
    pub warm_launch_ms_all: Vec<f64>,
    pub warm_launch_peak_rss_bytes: Option<u64>,
    pub idle_rss_delta_bytes: Option<u64>,
    pub idle_rss_bytes: Option<u64>,
    pub search: Vec<QueryStats>,
    pub search_p50_us: u64,
    pub search_p99_us: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompetitorResult {
    pub name: String,
    /// `ok`, `skipped` or `failed`.
    pub status: String,
    pub note: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub cold_scan_ms: Option<f64>,
    #[serde(default)]
    pub search_p50_ms: Option<f64>,
    #[serde(default)]
    pub search_p99_ms: Option<f64>,
    #[serde(default)]
    pub peak_rss_bytes: Option<u64>,
}

impl CompetitorResult {
    fn skipped(name: &str, note: impl Into<String>) -> Self {
        CompetitorResult {
            name: name.into(),
            status: "skipped".into(),
            note: note.into(),
            command: String::new(),
            cold_scan_ms: None,
            search_p50_ms: None,
            search_p99_ms: None,
            peak_rss_bytes: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchReport {
    pub generated_at: String,
    pub os: String,
    pub arch: String,
    pub dirscape_version: String,
    pub root: String,
    pub runs_per_query: usize,
    pub dirscape: DirscapeResult,
    pub competitors: Vec<CompetitorResult>,
    pub notes: Vec<String>,
}

pub fn run(g: &Global, a: BenchArgs) -> CliResult<()> {
    let root = match (&a.path, g.roots.first()) {
        (Some(p), _) => abs(p),
        (None, Some(r)) => abs(r),
        (None, None) => abs(&std::env::current_dir()?),
    };
    if !root.is_dir() {
        return Err(CliError::Usage(format!("{} is not a folder", root.display())));
    }
    if g.agent {
        return bench_agent::run(g, &a, &root);
    }
    let tmp = tempfile::Builder::new().prefix("dirscape-bench-").tempdir()?;
    let env = bench_env(tmp.path());
    let dirs = discover(&env)?;

    let note = |s: &str| {
        if !g.quiet {
            eprintln!("{s}");
        }
    };
    let mut notes = vec![
        "All tools ran back to back on the same warm file cache; Dirscape ran first.".to_string(),
        "Dirscape search numbers are in-process (engine + protocol); competitor numbers are whole-process times and include their start-up.".to_string(),
        "Idle memory is this process's working set after indexing, minus its working set before.".to_string(),
    ];

    note(&format!("bench: indexing {} (best of {COLD_RUNS})", root.display()));
    let dirscape = bench_dirscape(&root, &dirs, &env, a.runs.max(5), &mut notes, &note)?;

    let competitors = if a.no_competitors {
        vec![]
    } else {
        note("bench: competitors");
        bench_competitors(&root, &note)
    };

    let report = BenchReport {
        generated_at: fmt::time_iso(dirscape_core::util::now_micros()),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        dirscape_version: env!("CARGO_PKG_VERSION").to_string(),
        root: root.to_string_lossy().into_owned(),
        runs_per_query: a.runs.max(5),
        dirscape,
        competitors,
        notes,
    };
    let md = markdown(&report);
    let stamp = report.generated_at.replace([':', '-'], "").replace('T', "-").replace('Z', "");
    std::fs::create_dir_all(&a.out)?;
    let json_path = a.out.join(format!("bench-{stamp}.json"));
    let md_path = a.out.join(format!("bench-{stamp}.md"));
    std::fs::write(&json_path, serde_json::to_vec_pretty(&report).map_err(|e| CliError::Other(e.to_string()))?)?;
    std::fs::write(&md_path, &md)?;
    if g.json {
        out::json(&report);
    } else {
        out::emit(&md);
        out::emitln(&format!("\nwritten: {} and {}", json_path.display(), md_path.display()));
    }
    Ok(())
}

// ---- private data dirs -------------------------------------------------------------------

/// Environment overrides that make `DataDirs::discover` (in this process and in child `ds`
/// processes) point into `base`, so the benchmark never touches the user's own index.
fn bench_env(base: &Path) -> HashMap<String, OsString> {
    let p = |s: &str| base.join(s).into_os_string();
    let mut m: HashMap<String, OsString> = HashMap::new();
    if cfg!(windows) {
        m.insert("LOCALAPPDATA".into(), p("local"));
        m.insert("PROGRAMDATA".into(), p("programdata"));
    } else if cfg!(target_os = "macos") {
        m.insert("HOME".into(), p("home"));
    } else {
        m.insert("XDG_DATA_HOME".into(), p("data"));
        m.insert("XDG_CONFIG_HOME".into(), p("config"));
        m.insert("XDG_STATE_HOME".into(), p("state"));
        m.insert("XDG_RUNTIME_DIR".into(), p("run"));
    }
    m
}

fn discover(env: &HashMap<String, OsString>) -> CliResult<DataDirs> {
    DataDirs::discover_with(&|k| env.get(k).cloned().or_else(|| std::env::var_os(k))).map_err(CliError::from)
}

// ---- Dirscape ----------------------------------------------------------------------------

fn start_engine(root: &Path, dirs: &DataDirs, force: bool) -> CliResult<(Arc<Engine>, f64)> {
    let mut o = EngineOptions::fallback(vec![root.to_path_buf()], dirs.clone());
    o.force_rescan = force;
    o.max_index_age = None;
    o.history = false;
    let t = Instant::now();
    let e = Engine::start(o).map_err(CliError::Other)?;
    let e = Arc::new(e);
    match e.wait_ready(Duration::from_secs(3600), &mut |_| {}) {
        Readiness::Ready => {}
        Readiness::Failed(m) => return Err(CliError::Other(format!("indexing failed: {}", m.join("; ")))),
        Readiness::Building { .. } => return Err(CliError::Other("indexing did not finish".into())),
    }
    Ok((e, t.elapsed().as_secs_f64() * 1000.0))
}

fn bench_dirscape(
    root: &Path,
    dirs: &DataDirs,
    env: &HashMap<String, OsString>,
    runs: usize,
    notes: &mut Vec<String>,
    note: &dyn Fn(&str),
) -> CliResult<DirscapeResult> {
    let mut cold_all: Vec<f64> = Vec::new();
    let mut engine: Option<Arc<Engine>> = None;
    let mut idle_delta = None;
    let mut idle_rss = None;
    for i in 0..COLD_RUNS {
        if let Some(prev) = engine.take() {
            prev.stop();
        }
        let before = dirscape_svc::procmem::resident_bytes();
        // A cold run starts with no stored index: a forced rescan alone still answers from the
        // stored copy while it rescans, which would time a file load instead of a scan.
        let _ = std::fs::remove_dir_all(dirs.index_dir(IndexRole::Fallback));
        let (e, ms) = start_engine(root, dirs, true)?;
        cold_all.push(ms);
        if i == 0 {
            std::thread::sleep(Duration::from_millis(1500));
            let after = dirscape_svc::procmem::resident_bytes();
            idle_rss = after;
            idle_delta = match (before, after) {
                (Some(b), Some(a)) => Some(a.saturating_sub(b)),
                _ => None,
            };
        }
        engine = Some(e);
        if ms > 60_000.0 && cold_all.len() >= 1 {
            notes.push("cold index took over a minute; only one cold run was made".into());
            break;
        }
    }
    let engine = engine.expect("at least one run");
    let cold_best = cold_all.iter().cloned().fold(f64::MAX, f64::min);

    let mut client = InProcessClient::new(engine.clone());
    let st = client.status().map_err(CliError::from)?;
    let vol = st.volumes.first().cloned();
    let (entries, allocated, scanner, feed) = match &vol {
        Some(v) => (v.entries, v.allocated, v.scanner.clone(), v.feed.clone()),
        None => (0, 0, String::new(), String::new()),
    };
    note(&format!("bench: {entries} entries indexed by {scanner}; timing searches"));

    // Search latency (in-process).
    let mut stats = Vec::new();
    let mut all_us: Vec<u64> = Vec::new();
    for (q, _, _) in QUERIES {
        let mut req = SearchRequest::new(*q);
        req.limit = 100;
        let mut samples: Vec<u64> = Vec::with_capacity(runs);
        let mut engine_us: Vec<u64> = Vec::with_capacity(runs);
        let mut matches = 0u64;
        let mut error = None;
        for i in 0..runs + 3 {
            let t = Instant::now();
            match client.search(req.clone()) {
                Ok(r) => {
                    let us = t.elapsed().as_micros() as u64;
                    matches = r.total_matches;
                    if i >= 3 {
                        samples.push(us);
                        engine_us.push(r.elapsed_us);
                    }
                }
                Err(e) => {
                    error = Some(e.to_string());
                    break;
                }
            }
        }
        samples.sort_unstable();
        engine_us.sort_unstable();
        all_us.extend(&samples);
        stats.push(QueryStats {
            query: (*q).to_string(),
            samples: samples.len(),
            p50_us: percentile_us(&samples, 50.0),
            p99_us: percentile_us(&samples, 99.0),
            max_us: samples.last().copied().unwrap_or(0),
            matches,
            engine_p50_us: percentile_us(&engine_us, 50.0),
            error,
        });
    }
    all_us.sort_unstable();
    drop(client);
    engine.stop(); // saves the index the warm runs load
    drop(engine);

    // Warm launch: a real `ds` process answering from the stored index.
    let (warm_all, warm_peak, warm_note) = warm_launch(root, env);
    if let Some(n) = warm_note {
        notes.push(n);
    }
    let warm_median = if warm_all.is_empty() {
        None
    } else {
        let mut s = warm_all.clone();
        s.sort_by(|a, b| a.total_cmp(b));
        Some(s[s.len() / 2])
    };
    for s in &stats {
        if let Some(e) = &s.error {
            notes.push(format!("search '{}' failed: {e}", s.query));
        }
    }
    Ok(DirscapeResult {
        entries,
        allocated_bytes: allocated,
        scanner,
        feed,
        cold_index_ms: cold_best,
        cold_index_ms_all: cold_all,
        warm_launch_ms: warm_median,
        warm_launch_ms_all: warm_all,
        warm_launch_peak_rss_bytes: warm_peak,
        idle_rss_delta_bytes: idle_delta,
        idle_rss_bytes: idle_rss,
        search_p50_us: percentile_us(&all_us, 50.0),
        search_p99_us: percentile_us(&all_us, 99.0),
        search: stats,
    })
}

fn warm_launch(root: &Path, env: &HashMap<String, OsString>) -> (Vec<f64>, Option<u64>, Option<String>) {
    let Ok(exe) = std::env::current_exe() else {
        return (vec![], None, Some("warm launch skipped: cannot find this program's own path".into()));
    };
    let mut times = Vec::new();
    let mut peak: Option<u64> = None;
    for _ in 0..WARM_RUNS {
        let mut cmd = Command::new(&exe);
        cmd.args(["--no-service", "--quiet", "--json", "--root"]).arg(root).args(["top", "-n", "1"]).arg(root);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.env("DIRSCAPE_NO_SERVICE", "1").env_remove("DIRSCAPE_ROOTS");
        match run_measured(&mut cmd, Duration::from_secs(300), 0) {
            Ok(m) if m.ok() => {
                times.push(m.wall.as_secs_f64() * 1000.0);
                peak = match (peak, m.peak_rss) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
            }
            Ok(m) => {
                return (vec![], None, Some(format!("warm launch skipped: the child process failed ({:?})", m.status)));
            }
            Err(e) => return (vec![], None, Some(format!("warm launch skipped: {e}"))),
        }
    }
    (times, peak, None)
}

// ---- competitors -------------------------------------------------------------------------

fn bench_competitors(root: &Path, note: &dyn Fn(&str)) -> Vec<CompetitorResult> {
    let mut v = Vec::new();
    if cfg!(windows) {
        v.push(bench_everything(root, note));
        v.push(bench_wiztree(root, note));
    } else {
        v.push(bench_locate(root, note));
        v.push(bench_scanner("ncdu", &["ncdu"], root, note, |root, tmp| {
            let mut c = Command::new("ncdu");
            c.arg("-x").arg("-o").arg(tmp).arg(root);
            c
        }));
        v.push(bench_scanner("dust", &["dust"], root, note, |root, _| {
            let mut c = Command::new("dust");
            c.args(["-d", "1", "-n", "1"]).arg(root);
            c
        }));
        v.push(bench_scanner("gdu", &["gdu"], root, note, |root, _| {
            let mut c = Command::new("gdu");
            c.args(["-n", "-p"]).arg(root);
            c
        }));
        v.push(bench_scanner("du", &["du"], root, note, |root, _| {
            let mut c = Command::new("du");
            c.arg("-skx").arg(root);
            c
        }));
    }
    v
}

/// Time a one-shot scanner `COLD_RUNS` times (best wall time) and keep its peak memory.
fn bench_scanner(
    name: &str,
    exe_names: &[&str],
    root: &Path,
    note: &dyn Fn(&str),
    build: impl Fn(&Path, &Path) -> Command,
) -> CompetitorResult {
    let Some(exe) = exe_names.iter().find_map(|n| find_exe(n, &[])) else {
        return CompetitorResult::skipped(name, format!("{name} is not installed (not on PATH)"));
    };
    note(&format!("bench: {name}"));
    let scratch = std::env::temp_dir().join(format!("dirscape-bench-{}-{name}.out", std::process::id()));
    let mut best: Option<Measured> = None;
    let mut command = String::new();
    for _ in 0..COLD_RUNS {
        let mut cmd = build(root, &scratch);
        // Use the exact binary we found.
        let args: Vec<OsString> = cmd.get_args().map(|a| a.to_os_string()).collect();
        let mut real = Command::new(&exe);
        real.args(&args);
        command = format!("{} {}", exe.display(), args.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" "));
        let _ = &mut cmd;
        match run_measured(&mut real, TOOL_TIMEOUT, 0) {
            Ok(m) if m.ok() => {
                let slow = m.wall > Duration::from_secs(60);
                if best.as_ref().is_none_or(|b| m.wall < b.wall) {
                    best = Some(m);
                }
                if slow {
                    break;
                }
            }
            Ok(m) => {
                let _ = std::fs::remove_file(&scratch);
                return CompetitorResult {
                    name: name.into(),
                    status: "failed".into(),
                    note: if m.timed_out { "timed out".into() } else { format!("exited with {:?}", m.status) },
                    command,
                    cold_scan_ms: None,
                    search_p50_ms: None,
                    search_p99_ms: None,
                    peak_rss_bytes: m.peak_rss,
                };
            }
            Err(e) => return CompetitorResult { status: "failed".into(), note: e.to_string(), command, ..CompetitorResult::skipped(name, "") },
        }
    }
    let _ = std::fs::remove_file(&scratch);
    let b = best.expect("one run succeeded");
    CompetitorResult {
        name: name.into(),
        status: "ok".into(),
        note: "full scan of the folder; output discarded".into(),
        command,
        cold_scan_ms: Some(b.wall.as_secs_f64() * 1000.0),
        search_p50_ms: None,
        search_p99_ms: None,
        peak_rss_bytes: b.peak_rss,
    }
}

fn time_queries(exe: &Path, queries: &[(String, Vec<OsString>)], runs: usize) -> (Option<f64>, Option<f64>, Option<String>) {
    let mut all: Vec<u64> = Vec::new();
    for (_, args) in queries {
        for i in 0..runs + 1 {
            let mut cmd = Command::new(exe);
            cmd.args(args);
            match run_measured(&mut cmd, Duration::from_secs(60), 0) {
                Ok(m) if m.ok() => {
                    if i >= 1 {
                        all.push(m.wall.as_micros() as u64);
                    }
                }
                Ok(m) => {
                    return (None, None, Some(format!("a query failed ({:?}); is the tool's service/database running?", m.status)));
                }
                Err(e) => return (None, None, Some(e.to_string())),
            }
        }
    }
    all.sort_unstable();
    (
        Some(percentile_us(&all, 50.0) as f64 / 1000.0),
        Some(percentile_us(&all, 99.0) as f64 / 1000.0),
        None,
    )
}

fn bench_everything(root: &Path, note: &dyn Fn(&str)) -> CompetitorResult {
    let name = "Everything (es.exe)";
    let Some(exe) = find_exe("es", &[r"C:\Program Files\Everything", r"C:\Program Files (x86)\Everything", r"C:\Program Files\Everything 1.5a"]) else {
        return CompetitorResult::skipped(name, "es.exe not found (install Everything and its command-line tool)");
    };
    note("bench: es.exe");
    let queries: Vec<(String, Vec<OsString>)> = QUERIES
        .iter()
        .filter_map(|(_, es, _)| *es)
        .map(|q| {
            let args: Vec<OsString> = vec!["-n".into(), "100".into(), "-path".into(), root.as_os_str().to_os_string(), q.into()];
            (q.to_string(), args)
        })
        .collect();
    let (p50, p99, err) = time_queries(&exe, &queries, 20);
    CompetitorResult {
        name: name.into(),
        status: if err.is_some() { "failed".into() } else { "ok".into() },
        note: err.unwrap_or_else(|| "whole-process time per query (includes es.exe start-up and the IPC to the Everything service); only queries with an Everything equivalent were run".into()),
        command: format!("{} -n 100 -path <root> <query>", exe.display()),
        cold_scan_ms: None,
        search_p50_ms: p50,
        search_p99_ms: p99,
        peak_rss_bytes: None,
    }
}

fn bench_wiztree(root: &Path, note: &dyn Fn(&str)) -> CompetitorResult {
    let name = "WizTree";
    let Some(exe) = find_exe("WizTree64", &[r"C:\Program Files\WizTree", r"C:\Program Files (x86)\WizTree"])
        .or_else(|| find_exe("WizTree", &[r"C:\Program Files\WizTree"]))
    else {
        return CompetitorResult::skipped(name, "WizTree64.exe not found");
    };
    note("bench: WizTree");
    #[cfg(windows)]
    let elevated = dirscape_disk::windows::WindowsBackend::is_elevated();
    #[cfg(not(windows))]
    let elevated = false;
    let csv = std::env::temp_dir().join(format!("dirscape-bench-{}-wiztree.csv", std::process::id()));
    let mut best: Option<Measured> = None;
    for _ in 0..COLD_RUNS {
        let mut cmd = Command::new(&exe);
        // Elevated: /admin=1 lets WizTree read the MFT like Dirscape does (no prompt, the
        // rights are already there). Otherwise /admin=0 so it never triggers a UAC prompt.
        cmd.arg(root).arg(format!("/export={}", csv.display())).arg(if elevated { "/admin=1" } else { "/admin=0" });
        match run_measured(&mut cmd, TOOL_TIMEOUT, 0) {
            Ok(m) if m.status.is_some() && !m.timed_out => {
                if best.as_ref().is_none_or(|b| m.wall < b.wall) {
                    best = Some(m);
                }
            }
            Ok(m) => {
                let _ = std::fs::remove_file(&csv);
                return CompetitorResult {
                    status: "failed".into(),
                    note: if m.timed_out { "timed out".into() } else { "did not finish".into() },
                    ..CompetitorResult::skipped(name, "")
                };
            }
            Err(e) => return CompetitorResult { status: "failed".into(), note: e.to_string(), ..CompetitorResult::skipped(name, "") },
        }
    }
    let wrote = std::fs::metadata(&csv).map(|m| m.len()).unwrap_or(0);
    let _ = std::fs::remove_file(&csv);
    let b = best.expect("a run finished");
    CompetitorResult {
        name: name.into(),
        status: if wrote > 0 { "ok".into() } else { "failed".into() },
        note: if wrote > 0 {
            if elevated {
            "scan plus CSV export, elevated (MFT fast path, /admin=1); GUI process memory not captured".into()
        } else {
            "scan plus CSV export, run without admin rights (no MFT fast path); GUI process memory not captured".into()
        }
        } else {
            "ran but wrote no export file".into()
        },
        command: format!("{} <root> /export=<csv> /admin={}", exe.display(), u8::from(elevated)),
        cold_scan_ms: Some(b.wall.as_secs_f64() * 1000.0),
        search_p50_ms: None,
        search_p99_ms: None,
        peak_rss_bytes: b.peak_rss,
    }
}

fn bench_locate(_root: &Path, note: &dyn Fn(&str)) -> CompetitorResult {
    let (name, exe) = match (find_exe("plocate", &[]), find_exe("locate", &[])) {
        (Some(e), _) => ("plocate", e),
        (None, Some(e)) => ("locate", e),
        (None, None) => return CompetitorResult::skipped("plocate/locate", "neither plocate nor locate is installed"),
    };
    note(&format!("bench: {name}"));
    let queries: Vec<(String, Vec<OsString>)> = QUERIES
        .iter()
        .filter_map(|(_, _, loc)| *loc)
        .map(|q| (q.to_string(), vec![OsString::from("-l"), "100".into(), q.into()]))
        .collect();
    let (p50, p99, err) = time_queries(&exe, &queries, 20);
    CompetitorResult {
        name: name.into(),
        status: if err.is_some() { "failed".into() } else { "ok".into() },
        note: err.unwrap_or_else(|| "whole-process time per query against the machine-wide database (not limited to the folder; its index is built by updatedb, which needs root, so no cold scan was run)".into()),
        command: format!("{} -l 100 <pattern>", exe.display()),
        cold_scan_ms: None,
        search_p50_ms: p50,
        search_p99_ms: p99,
        peak_rss_bytes: None,
    }
}

// ---- report ------------------------------------------------------------------------------

fn ms(v: f64) -> String {
    if v >= 1000.0 { format!("{:.2} s", v / 1000.0) } else if v >= 10.0 { format!("{v:.0} ms") } else { format!("{v:.1} ms") }
}

fn us(v: u64) -> String {
    if v >= 10_000 { format!("{:.1} ms", v as f64 / 1000.0) } else if v >= 1000 { format!("{:.2} ms", v as f64 / 1000.0) } else { format!("{v} us") }
}

fn opt_ms(v: Option<f64>) -> String {
    v.map(ms).unwrap_or_else(|| "-".into())
}

fn opt_bytes(v: Option<u64>) -> String {
    v.map(|b| fmt::size(b, false)).unwrap_or_else(|| "-".into())
}

pub fn markdown(r: &BenchReport) -> String {
    let d = &r.dirscape;
    let mut s = String::new();
    s.push_str(&format!("# Dirscape benchmark\n\n{} on {} {}, Dirscape {}\n\n", r.generated_at, r.os, r.arch, r.dirscape_version));
    s.push_str(&format!(
        "Folder: `{}`: {} entries, {} on disk, scanner `{}`, change feed `{}`.\n\n",
        r.root,
        d.entries,
        fmt::size(d.allocated_bytes, false),
        d.scanner,
        d.feed
    ));
    s.push_str("## Dirscape\n\n| measure | result |\n|---|---|\n");
    s.push_str(&format!("| cold index (best of {}) | {} |\n", d.cold_index_ms_all.len(), ms(d.cold_index_ms)));
    s.push_str(&format!("| warm launch (median of {}) | {} |\n", d.warm_launch_ms_all.len(), opt_ms(d.warm_launch_ms)));
    s.push_str(&format!("| warm launch peak working set | {} |\n", opt_bytes(d.warm_launch_peak_rss_bytes)));
    s.push_str(&format!("| idle working set added by the index | {} |\n", opt_bytes(d.idle_rss_delta_bytes)));
    s.push_str(&format!("| search p50 / p99 (all queries) | {} / {} |\n\n", us(d.search_p50_us), us(d.search_p99_us)));
    s.push_str("| query | matches | p50 | p99 | max | engine p50 |\n|---|---:|---:|---:|---:|---:|\n");
    for q in &d.search {
        match &q.error {
            Some(e) => s.push_str(&format!("| `{}` | error: {} | | | | |\n", q.query, e.replace('|', "/"))),
            None => s.push_str(&format!(
                "| `{}` | {} | {} | {} | {} | {} |\n",
                q.query,
                q.matches,
                us(q.p50_us),
                us(q.p99_us),
                us(q.max_us),
                us(q.engine_p50_us)
            )),
        }
    }
    if !r.competitors.is_empty() {
        s.push_str("\n## Other tools\n\n| tool | status | cold scan | search p50 | search p99 | peak memory | note |\n|---|---|---:|---:|---:|---:|---|\n");
        for c in &r.competitors {
            s.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} |\n",
                c.name,
                c.status,
                opt_ms(c.cold_scan_ms),
                opt_ms(c.search_p50_ms),
                opt_ms(c.search_p99_ms),
                opt_bytes(c.peak_rss_bytes),
                c.note.replace('|', "/")
            ));
        }
    }
    s.push_str("\n## Method\n\n");
    for n in &r.notes {
        s.push_str(&format!("- {n}\n"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_renders_and_round_trips() {
        let r = BenchReport {
            generated_at: "2026-12-03T10:00:00Z".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            dirscape_version: "0.1.0".into(),
            root: "/r".into(),
            runs_per_query: 50,
            dirscape: DirscapeResult {
                entries: 10,
                allocated_bytes: 4096,
                scanner: "Walk".into(),
                feed: "None".into(),
                cold_index_ms: 12.5,
                cold_index_ms_all: vec![12.5, 13.0],
                warm_launch_ms: Some(8.0),
                warm_launch_ms_all: vec![8.0],
                warm_launch_peak_rss_bytes: Some(1 << 20),
                idle_rss_delta_bytes: Some(2 << 20),
                idle_rss_bytes: None,
                search: vec![QueryStats { query: "a".into(), samples: 50, p50_us: 40, p99_us: 90, max_us: 120, matches: 3, engine_p50_us: 30, error: None }],
                search_p50_us: 40,
                search_p99_us: 90,
            },
            competitors: vec![CompetitorResult::skipped("ncdu", "ncdu is not installed")],
            notes: vec!["n".into()],
        };
        let md = markdown(&r);
        assert!(md.contains("cold index"));
        assert!(md.contains("ncdu is not installed"));
        let j = serde_json::to_string(&r).unwrap();
        let back: BenchReport = serde_json::from_str(&j).unwrap();
        assert_eq!(back.dirscape.entries, 10);
    }

    #[test]
    fn bench_env_points_every_data_dir_into_the_base() {
        let base = Path::new(if cfg!(windows) { r"C:\b" } else { "/b" });
        let env = bench_env(base);
        let d = DataDirs::discover_with(&|k| env.get(k).cloned().or_else(|| std::env::var_os(k))).unwrap();
        assert!(d.user_data.starts_with(base), "{:?}", d.user_data);
        assert!(d.config.starts_with(base));
    }

    #[test]
    fn formatting() {
        assert_eq!(ms(0.5), "0.5 ms");
        assert_eq!(ms(1500.0), "1.50 s");
        assert_eq!(us(40), "40 us");
        assert_eq!(us(2500), "2.50 ms");
    }
}
