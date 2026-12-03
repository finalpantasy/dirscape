//! `ds bench --agent`: how many bytes (and roughly how many tokens) an agent reads to answer the
//! questions in `integrations/agent-bench/questions.toml` with `ds --agent` versus the shell
//! commands agents usually reach for, and how long each takes.
//!
//! Same method as `bench-results/agent-tokens-baseline.md`: every command runs alone, its stdout
//! and stderr are counted together, tokens are the `dirscape-agent` estimate (average of bytes/4
//! and a word-based count), each command gets `timeout_secs` (60) and a timed-out command's whole
//! process tree is killed by PID, its output size then being a lower bound.
//!
//! `ds` runs as a child process of this binary, exactly as an agent would run it, so the time
//! includes process start-up and loading the index (or asking the service). A first `ds` run is
//! made before timing so the index exists; its time is reported separately.
//!
//! Output: `<out>/agent-tokens.<os>.json` for this machine, then `<out>/agent-tokens.md` rebuilt
//! from every `agent-tokens.*.json` in the folder (run it on each OS to get one page).

use crate::cli::{BenchArgs, Global};
use crate::err::{CliError, CliResult};
use crate::procstat::{Captured, find_exe, run_capture};
use crate::{fmt, out};
use dirscape_agent::tokens;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The question list shipped with the source tree; `--questions FILE` replaces it.
const BUILTIN_QUESTIONS: &str = include_str!("../../../integrations/agent-bench/questions.toml");
/// Captured output kept for the token count. Past this the estimate is scaled from the head.
const KEEP_BYTES: usize = 48 << 20;

#[derive(Deserialize)]
struct Questions {
    meta: Meta,
    question: Vec<Question>,
}

#[derive(Deserialize)]
struct Meta {
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
}

fn default_timeout() -> u64 {
    60
}

#[derive(Deserialize, Clone)]
pub struct Question {
    pub id: String,
    pub question: String,
    pub ds: String,
    #[serde(default)]
    pub bash: Option<String>,
    #[serde(default)]
    pub powershell: Option<String>,
    #[serde(default)]
    pub skip_if_missing: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

pub fn parse_questions(text: &str) -> Result<(Vec<Question>, u64), String> {
    let q: Questions = toml::from_str(text).map_err(|e| format!("questions file: {e}"))?;
    Ok((q.question, q.meta.timeout_secs))
}

/// One side of a row: what a command printed.
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Side {
    pub bytes: u64,
    pub tokens: u64,
    pub lines: u64,
    pub seconds: f64,
    pub timed_out: bool,
    #[serde(default)]
    pub exit: Option<i32>,
    /// Why this side has no numbers (tool missing, no command for this shell).
    #[serde(default)]
    pub skipped: Option<String>,
}

impl Side {
    fn result(&self) -> String {
        if let Some(s) = &self.skipped {
            format!("skipped: {s}")
        } else if self.timed_out {
            "TIMEOUT".into()
        } else if self.exit.is_some_and(|c| c != 0) {
            format!("exit {}", self.exit.unwrap_or(0))
        } else {
            "ok".into()
        }
    }
    fn counted(&self) -> bool {
        self.skipped.is_none()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Row {
    pub id: String,
    pub question: String,
    pub ds_command: String,
    pub shell: String,
    pub shell_command: String,
    pub ds: Side,
    pub sh: Side,
    #[serde(default)]
    pub note: Option<String>,
}

impl Row {
    /// shell tokens / ds tokens, when both ran; `lower_bound` when the shell timed out.
    pub fn ratio(&self) -> Option<(f64, bool)> {
        if !self.ds.counted() || !self.sh.counted() || self.ds.timed_out || self.ds.tokens == 0 {
            return None;
        }
        // ds answered with an error (for example "history does not reach back that far"): its
        // error text is not an answer, so a ratio against it would invent a saving.
        if self.ds_failed() {
            return None;
        }
        if self.sh.exit.is_some_and(|c| c != 0) && !self.sh.timed_out {
            return None;
        }
        // A shell command killed before it wrote anything gave no answer at all: a ratio against
        // zero tokens would read as "no saving", which is the opposite of what happened.
        if self.sh.timed_out && self.sh.tokens == 0 {
            return None;
        }
        Some((self.sh.tokens as f64 / self.ds.tokens as f64, self.sh.timed_out))
    }

    /// ds ran to completion but exited non-zero.
    pub fn ds_failed(&self) -> bool {
        self.ds.counted() && !self.ds.timed_out && self.ds.exit.is_some_and(|c| c != 0)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentReport {
    pub generated_at: String,
    pub os: String,
    pub arch: String,
    pub dirscape_version: String,
    pub root: String,
    pub shell: String,
    pub timeout_secs: u64,
    /// Seconds the unmeasured first `ds` run took (builds or loads the index).
    pub ds_first_run_seconds: f64,
    pub rows: Vec<Row>,
    pub notes: Vec<String>,
}

// ---- quoting and splitting ---------------------------------------------------------------

/// `{root}` as the shell wants it: one single-quoted word.
pub fn quote_for(shell: &str, root: &str) -> String {
    match shell {
        "powershell" => format!("'{}'", root.replace('\'', "''")),
        _ => format!("'{}'", root.replace('\'', "'\\''")),
    }
}

/// Split a `ds ...` command line into arguments. Single and double quotes group words; there are
/// no escapes (Windows paths keep their backslashes).
pub fn split_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut have = false;
    for c in s.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                have = true;
            }
            (None, c) if c.is_whitespace() => {
                if have || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if have || !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn ds_args(template: &str, root: &str) -> Vec<String> {
    // Quote the root so a folder with spaces stays one word, whichever quote it contains.
    let word = if root.contains('"') { format!("'{root}'") } else { format!("\"{root}\"") };
    let mut words = split_words(&template.replace("{root}", &word));
    if words.first().is_some_and(|w| w == "ds" || w == "dirscape") {
        words.remove(0);
    }
    words
}

// ---- measuring ---------------------------------------------------------------------------

fn side_from(c: &Captured) -> Side {
    let text = String::from_utf8_lossy(&c.head);
    let est = tokens::estimate(&text);
    // Past the kept head, scale the token count by size.
    let tokens = if (c.head.len() as u64) < c.bytes && !c.head.is_empty() {
        (est.tokens as f64 * c.bytes as f64 / c.head.len() as f64).ceil() as u64
    } else {
        est.tokens as u64
    };
    let lines = if c.head.len() as u64 >= c.bytes {
        text.lines().count() as u64
    } else {
        (text.lines().count() as f64 * c.bytes as f64 / c.head.len().max(1) as f64) as u64
    };
    Side {
        bytes: c.bytes,
        tokens,
        lines,
        seconds: c.wall.as_secs_f64(),
        timed_out: c.timed_out,
        exit: c.exit,
        skipped: None,
    }
}

fn skipped(why: impl Into<String>) -> Side {
    Side { skipped: Some(why.into()), ..Default::default() }
}

fn run_ds(args: &[String], root: &Path, timeout: Duration) -> CliResult<Captured> {
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.args(args).current_dir(root);
    run_capture(&mut cmd, timeout, KEEP_BYTES).map_err(|e| CliError::Other(format!("cannot run ds: {e}")))
}

fn run_shell(shell: &str, script: &str, root: &Path, timeout: Duration) -> CliResult<Captured> {
    let mut cmd = if shell == "powershell" {
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        c
    } else {
        let mut c = Command::new("bash");
        c.args(["-c", script]);
        c
    };
    cmd.current_dir(root);
    run_capture(&mut cmd, timeout, KEEP_BYTES).map_err(|e| CliError::Other(format!("cannot run {shell}: {e}")))
}

pub fn run(g: &Global, a: &BenchArgs, root: &Path) -> CliResult<()> {
    let text = match &a.questions {
        Some(p) => std::fs::read_to_string(p).map_err(|e| CliError::Usage(format!("{}: {e}", p.display())))?,
        None => BUILTIN_QUESTIONS.to_string(),
    };
    let (questions, timeout_secs) = parse_questions(&text).map_err(CliError::Usage)?;
    let timeout = Duration::from_secs(timeout_secs.max(1));
    let shell = if cfg!(windows) { "powershell" } else { "bash" };
    let root_text = root.to_string_lossy().into_owned();
    let say = |s: &str| {
        if !g.quiet {
            eprintln!("{s}");
        }
    };

    // Unmeasured first run: makes sure the index for this folder exists.
    let warm_args = questions.first().map(|q| ds_args(&q.ds, &root_text)).unwrap_or_default();
    say(&format!("bench --agent: warming up ds on {}", root.display()));
    let warm = run_ds(&warm_args, root, Duration::from_secs(600))?;

    let mut rows = Vec::new();
    for q in &questions {
        say(&format!("bench --agent: {}", q.id));
        let ds_args = ds_args(&q.ds, &root_text);
        let ds_cmd = format!("ds {}", ds_args.iter().map(|w| if w.contains(' ') { format!("\"{w}\"") } else { w.clone() }).collect::<Vec<_>>().join(" "));
        let ds = side_from(&run_ds(&ds_args, root, timeout)?);

        let template = if shell == "powershell" { q.powershell.as_deref() } else { q.bash.as_deref() };
        let (sh, shell_command) = match template {
            None => (skipped(format!("no {shell} command")), String::new()),
            Some(t) => {
                let script = t.replace("{root}", &quote_for(shell, &root_text));
                let missing = if shell == "bash" { q.skip_if_missing.as_deref().filter(|tool| find_exe(tool, &[]).is_none()) } else { None };
                match missing {
                    Some(tool) => (skipped(format!("{tool} not installed")), script),
                    None => (side_from(&run_shell(shell, &script, root, timeout)?), script),
                }
            }
        };
        rows.push(Row {
            id: q.id.clone(),
            question: q.question.replace("{root}", &root_text),
            ds_command: ds_cmd,
            shell: shell.to_string(),
            shell_command,
            ds,
            sh,
            note: q.note.clone(),
        });
    }

    let report = AgentReport {
        generated_at: fmt::time_iso(dirscape_core::util::now_micros()),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        dirscape_version: env!("CARGO_PKG_VERSION").to_string(),
        root: root_text,
        shell: shell.to_string(),
        timeout_secs,
        ds_first_run_seconds: warm.wall.as_secs_f64(),
        rows,
        notes: vec![
            "Tokens: average of bytes/4 and a word-based count (dirscape-agent tokens::estimate). Good for ratios, not billing.".into(),
            "stdout and stderr are counted together. A timed-out command's tree was killed by PID; its bytes and tokens are what it had written by then, so its row is a lower bound.".into(),
            "ds ran as a child process (start-up and index load included), after one unmeasured run. Shell commands are the untuned forms in questions.toml.".into(),
        ],
    };

    std::fs::create_dir_all(&a.out)?;
    let json_path = a.out.join(format!("agent-tokens.{}.json", report.os));
    std::fs::write(&json_path, serde_json::to_vec_pretty(&report).map_err(|e| CliError::Other(e.to_string()))?)?;
    let md = markdown(&load_reports(&a.out));
    let md_path = a.out.join("agent-tokens.md");
    std::fs::write(&md_path, &md)?;
    if g.json {
        out::json(&report);
    } else {
        out::emit(&markdown(std::slice::from_ref(&report)));
        out::emitln(&format!("\nwritten: {} and {}", md_path.display(), json_path.display()));
    }
    Ok(())
}

/// Every `agent-tokens.<os>.json` in `dir`, newest OS name order (windows, linux, macos).
pub fn load_reports(dir: &Path) -> Vec<AgentReport> {
    let mut v: Vec<AgentReport> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with("agent-tokens.") && name.ends_with(".json") {
                if let Some(r) = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<AgentReport>(&b).ok()) {
                    v.push(r);
                }
            }
        }
    }
    v
}

fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out.chars().rev().collect()
}

fn secs(s: f64) -> String {
    if s < 10.0 { format!("{s:.2} s") } else { format!("{s:.1} s") }
}

pub fn markdown(reports: &[AgentReport]) -> String {
    let mut s = String::from(
        "# Agent output: `ds --agent` vs the shell\n\n\
What an agent reads, and how long it waits, for the same question answered with `ds --agent` and with the shell commands agents usually type. Questions: `integrations/agent-bench/questions.toml`. Regenerate with `ds bench --agent <folder>` on each OS.\n\n",
    );
    for r in reports {
        s.push_str(&format!(
            "## {} on `{}` ({}, {} per command limit)\n\n{} on {} {}, ds {}. First `ds` run (index build or load, not in the table): {}.\n\n",
            r.shell,
            r.root,
            r.os,
            format!("{} s", r.timeout_secs),
            r.generated_at,
            r.os,
            r.arch,
            r.dirscape_version,
            secs(r.ds_first_run_seconds)
        ));
        s.push_str("| Question | ds output | ds tokens | ds time | shell output | shell tokens | shell time | shell result | tokens saved |\n|---|---:|---:|---:|---:|---:|---:|---|---:|\n");
        let (mut ds_tok, mut sh_tok, mut n) = (0u64, 0u64, 0u32);
        let mut lower = false;
        for q in &r.rows {
            let ratio = match q.ratio() {
                Some((x, lb)) => format!("{}{:.1}x", if lb { ">= " } else { "" }, x),
                None if q.ds_failed() => {
                    format!("ds error (exit {}), not counted", q.ds.exit.unwrap_or_default())
                }
                None if q.sh.timed_out && q.sh.tokens == 0 && q.sh.skipped.is_none() && !q.ds.timed_out => {
                    format!("shell: no answer in {} s", r.timeout_secs)
                }
                None => "-".into(),
            };
            if q.ratio().is_some() {
                ds_tok += q.ds.tokens;
                sh_tok += q.sh.tokens;
                n += 1;
                lower |= q.sh.timed_out;
            }
            let sh_cells = if q.sh.skipped.is_some() {
                "| | | |".to_string()
            } else {
                format!("| {} B | {} | {} |", count(q.sh.bytes), count(q.sh.tokens), secs(q.sh.seconds))
            };
            s.push_str(&format!(
                "| {} | {} B | {} | {} {} {} | {} |\n",
                q.question,
                count(q.ds.bytes),
                count(q.ds.tokens),
                secs(q.ds.seconds),
                sh_cells,
                q.sh.result(),
                ratio
            ));
        }
        if n > 0 && ds_tok > 0 {
            s.push_str(&format!(
                "\nTotal over the {n} questions both sides answered: ds {} tokens, shell {}{} tokens, {}{:.1}x fewer.\n",
                count(ds_tok),
                if lower { "at least " } else { "" },
                count(sh_tok),
                if lower { "at least " } else { "" },
                sh_tok as f64 / ds_tok as f64
            ));
        }
        s.push_str("\nCommands:\n\n");
        for q in &r.rows {
            s.push_str(&format!("- {}: `{}`\n", q.id, q.ds_command));
            if let Some(n) = &q.note {
                s.push_str(&format!("  - note: {n}\n"));
            }
        }
        s.push_str("\nMethod:\n\n");
        for n in &r.notes {
            s.push_str(&format!("- {n}\n"));
        }
        s.push('\n');
    }
    if reports.is_empty() {
        s.push_str("No measurements yet.\n");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_questions_parse() {
        let (qs, t) = parse_questions(BUILTIN_QUESTIONS).unwrap();
        assert_eq!(t, 60);
        assert!(qs.len() >= 8, "{}", qs.len());
        for q in &qs {
            assert!(q.ds.contains("--agent"), "{}", q.id);
            assert!(q.bash.is_some() && q.powershell.is_some(), "{}", q.id);
            assert!(q.question.len() > 5);
        }
        assert!(qs.iter().any(|q| q.id == "disk-health" && q.ds.starts_with("ds disks")));
    }

    #[test]
    fn roots_are_quoted_per_shell() {
        assert_eq!(quote_for("bash", "/a b/it's"), "'/a b/it'\\''s'");
        assert_eq!(quote_for("powershell", "C:\\a b\\it's"), "'C:\\a b\\it''s'");
    }

    #[test]
    fn ds_commands_split_into_words() {
        assert_eq!(
            ds_args("ds top {root} --dirs -n 20 --agent", "/work space"),
            ["top", "/work space", "--dirs", "-n", "20", "--agent"]
        );
        assert_eq!(
            ds_args("ds search 'size:>1gb' --in {root} --agent", "C:\\dev"),
            ["search", "size:>1gb", "--in", "C:\\dev", "--agent"]
        );
        assert_eq!(split_words("a  'b c' \"\" d"), ["a", "b c", "", "d"]);
    }

    #[test]
    fn rows_ratio_and_markdown() {
        let side = |bytes, tokens, secs| Side { bytes, tokens, lines: 1, seconds: secs, ..Default::default() };
        let mut slow = side(4000, 1000, 61.0);
        slow.timed_out = true;
        let rows = vec![
            Row {
                id: "a".into(),
                question: "Q one".into(),
                ds_command: "ds x --agent".into(),
                shell: "bash".into(),
                shell_command: "find".into(),
                ds: side(40, 10, 0.05),
                sh: side(4000, 1000, 2.0),
                note: None,
            },
            Row {
                id: "b".into(),
                question: "Q two".into(),
                ds_command: "ds y --agent".into(),
                shell: "bash".into(),
                shell_command: "find".into(),
                ds: side(40, 10, 0.05),
                sh: slow,
                note: Some("n".into()),
            },
            Row {
                id: "c".into(),
                question: "Q three".into(),
                ds_command: "ds z".into(),
                shell: "bash".into(),
                shell_command: "".into(),
                ds: side(40, 10, 0.05),
                sh: skipped("lsblk not installed"),
                note: None,
            },
        ];
        assert_eq!(rows[0].ratio(), Some((100.0, false)));
        assert_eq!(rows[1].ratio(), Some((100.0, true)));
        assert_eq!(rows[2].ratio(), None);
        let r = AgentReport {
            generated_at: "t".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            dirscape_version: "0.1.0".into(),
            root: "/r".into(),
            shell: "bash".into(),
            timeout_secs: 60,
            ds_first_run_seconds: 1.5,
            rows,
            notes: vec!["n1".into()],
        };
        let md = markdown(&[r]);
        assert!(md.contains("100.0x"), "{md}");
        assert!(md.contains(">= 100.0x") && md.contains("TIMEOUT"), "{md}");
        assert!(md.contains("skipped: lsblk not installed"));
        assert!(md.contains("Total over the 2 questions"), "{md}");
        assert_eq!(count(1234567), "1,234,567");
    }

    #[test]
    fn a_ds_error_is_not_counted_as_an_answer() {
        let side = |bytes, tokens, secs| Side { bytes, tokens, lines: 1, seconds: secs, ..Default::default() };
        let mut failed = side(325, 87, 0.05);
        failed.exit = Some(4);
        let row = Row {
            id: "g".into(),
            question: "Q grew".into(),
            ds_command: "ds diff --since 7d --agent".into(),
            shell: "bash".into(),
            shell_command: "find . -mtime -7".into(),
            ds: failed,
            sh: side(130_000, 32_515, 4.0),
            note: None,
        };
        assert!(row.ds_failed());
        assert_eq!(row.ratio(), None);
        let r = AgentReport {
            generated_at: "t".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            dirscape_version: "0.1.0".into(),
            root: "/usr".into(),
            shell: "bash".into(),
            timeout_secs: 60,
            ds_first_run_seconds: 1.0,
            rows: vec![row],
            notes: vec![],
        };
        let md = markdown(&[r]);
        assert!(md.contains("ds error (exit 4), not counted"), "{md}");
        assert!(!md.contains("Total over"), "{md}");
    }

    #[test]
    fn a_shell_command_killed_before_any_output_gave_no_answer_not_a_zero_ratio() {
        let side = |bytes, tokens, secs| Side { bytes, tokens, lines: 1, seconds: secs, ..Default::default() };
        let mut silent = side(0, 0, 60.0);
        silent.timed_out = true;
        let row = Row {
            id: "d".into(),
            question: "Q four".into(),
            ds_command: "ds w --agent".into(),
            shell: "powershell".into(),
            shell_command: "Get-ChildItem".into(),
            ds: side(40, 10, 0.05),
            sh: silent,
            note: None,
        };
        assert_eq!(row.ratio(), None);
        let r = AgentReport {
            generated_at: "t".into(),
            os: "windows".into(),
            arch: "x86_64".into(),
            dirscape_version: "0.1.0".into(),
            root: "C:/r".into(),
            shell: "powershell".into(),
            timeout_secs: 60,
            ds_first_run_seconds: 1.0,
            rows: vec![row],
            notes: vec![],
        };
        let md = markdown(&[r]);
        assert!(md.contains("shell: no answer in 60 s"), "{md}");
        assert!(!md.contains(">= 0.0x"), "{md}");
    }
}
