//! `ds agent hook` and `ds agent install`.
//!
//! The hook is a Claude Code `PreToolUse` handler: it reads the hook JSON on stdin, may print one
//! tip that points at `ds`, never blocks, and always exits 0.
//!
//! The installer writes only under the user's home folder (`~/.claude`, `~/.agents`, `~/.codex`,
//! `~/.gemini/config`),
//! shows every change first (a line diff for files that already exist), asks y/N unless `--yes`,
//! and saves a `.dirscape-bak` copy of any existing file it edits. It never touches
//! `~/.claude.json`: for the Claude Code MCP entry it prints the `claude mcp add` command.

use super::{Global, confirm};
use crate::cli::{AgentArgs, AgentCmd, AgentInstallArgs};
use crate::err::{CliError, CliResult};
use crate::out;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The skill every agent loads, embedded so the installer works from a plain binary.
const SKILL: &str = include_str!("../../../../integrations/skills/dirscape/SKILL.md");
/// The Codex MCP entry.
const CODEX_MCP: &str = include_str!("../../../../integrations/codex/config.snippet.toml");
const HOOK_COMMAND: &str = "ds agent hook";

pub fn run(g: &Global, a: AgentArgs) -> CliResult<()> {
    match a.op {
        AgentCmd::Hook => {
            hook();
            Ok(())
        }
        AgentCmd::Install(i) => install(g, i),
    }
}

/// Never fails, never blocks: on any trouble it prints nothing.
fn hook() {
    let on = dirscape_agent::hook::enabled(
        std::env::var("DIRSCAPE_AGENT_HOOK").ok().as_deref(),
        std::env::var("CLAUDE_PLUGIN_OPTION_SUGGEST_HOOK").ok().as_deref(),
    );
    if !on {
        return;
    }
    let _ = dirscape_agent::hook::run(std::io::stdin().lock(), std::io::stdout().lock());
}

// ---- install -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Create,
    Update,
    Unchanged,
}

#[derive(Clone, Debug)]
pub struct Change {
    pub path: PathBuf,
    pub old: Option<String>,
    pub new: String,
    /// What this file is, for the plan.
    pub what: &'static str,
}

impl Change {
    pub fn action(&self) -> Action {
        match &self.old {
            None => Action::Create,
            Some(o) if *o == self.new => Action::Unchanged,
            Some(_) => Action::Update,
        }
    }
}

#[derive(Serialize)]
struct InstallOutput {
    changes: Vec<ChangeOut>,
    written: bool,
    next: Vec<String>,
}

#[derive(Serialize)]
struct ChangeOut {
    path: String,
    action: Action,
}

pub fn home_dir() -> CliResult<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| CliError::Other(format!("cannot find your home folder: {var} is not set")))
}

fn read_optional(p: &Path) -> CliResult<Option<String>> {
    match std::fs::read_to_string(p) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CliError::Io(format!("{}: {e}", p.display()))),
    }
}

/// Which agents to install for.
#[derive(Clone, Copy, Debug)]
pub struct Targets {
    pub claude: bool,
    pub codex: bool,
    pub antigravity: bool,
}

impl Targets {
    pub const ALL: Targets = Targets { claude: true, codex: true, antigravity: true };

    /// The flags given, or every agent when none was named.
    fn from_args(a: &AgentInstallArgs) -> Targets {
        if a.claude || a.codex || a.antigravity {
            Targets { claude: a.claude, codex: a.codex, antigravity: a.antigravity }
        } else {
            Targets::ALL
        }
    }
}

/// What installing for these agents would change under `home`.
pub fn plan_install(home: &Path, t: Targets) -> CliResult<Vec<Change>> {
    let Targets { claude, codex, antigravity } = t;
    let mut v = Vec::new();
    if claude {
        let skill = home.join(".claude").join("skills").join("dirscape").join("SKILL.md");
        v.push(Change { old: read_optional(&skill)?, path: skill, new: SKILL.to_string(), what: "Claude Code skill" });
        let settings = home.join(".claude").join("settings.json");
        let old = read_optional(&settings)?;
        let new = merge_hook(old.as_deref(), &settings)?;
        v.push(Change { path: settings, old, new, what: "Claude Code hook (warns only, never blocks)" });
    }
    if codex {
        let skill = home.join(".agents").join("skills").join("dirscape").join("SKILL.md");
        v.push(Change { old: read_optional(&skill)?, path: skill, new: SKILL.to_string(), what: "Codex skill" });
        let cfg = home.join(".codex").join("config.toml");
        let old = read_optional(&cfg)?;
        let new = merge_codex(old.as_deref(), &cfg)?;
        v.push(Change { path: cfg, old, new, what: "Codex MCP server" });
    }
    if antigravity {
        let gem = home.join(".gemini").join("config");
        let skill = gem.join("skills").join("dirscape").join("SKILL.md");
        v.push(Change { old: read_optional(&skill)?, path: skill, new: SKILL.to_string(), what: "Antigravity skill" });
        let cfg = gem.join("mcp_config.json");
        let old = read_optional(&cfg)?;
        let new = merge_antigravity(old.as_deref(), &cfg)?;
        v.push(Change { path: cfg, old, new, what: "Antigravity MCP server" });
    }
    Ok(v)
}

/// `mcp_config.json` with `mcpServers.dirscape` added. Other servers and keys are kept (key
/// order included); an existing `dirscape` entry is left alone.
fn merge_antigravity(old: Option<&str>, path: &Path) -> CliResult<String> {
    let mut root: Value = match old {
        Some(text) if !text.trim().is_empty() => serde_json::from_str(text).map_err(|e| {
            CliError::Refused(format!("{} is not valid JSON ({e}); fix it by hand, nothing was changed", path.display()))
        })?,
        _ => json!({}),
    };
    let bad = || CliError::Refused(format!("{} has an unexpected shape under \"mcpServers\"; edit it by hand", path.display()));
    let servers = root.as_object_mut().ok_or_else(bad)?.entry("mcpServers").or_insert_with(|| json!({}));
    let servers = servers.as_object_mut().ok_or_else(bad)?;
    if servers.contains_key("dirscape") {
        return Ok(old.unwrap_or_default().to_string());
    }
    servers.insert("dirscape".into(), json!({ "command": "ds", "args": ["mcp"], "disabled": false }));
    let mut text = serde_json::to_string_pretty(&root).map_err(|e| CliError::Other(e.to_string()))?;
    text.push('\n');
    Ok(text)
}

fn has_hook(entries: &[Value]) -> bool {
    entries.iter().any(|e| {
        e.get("hooks")
            .and_then(Value::as_array)
            .is_some_and(|hs| hs.iter().any(|h| h.get("command").and_then(Value::as_str) == Some(HOOK_COMMAND)))
    })
}

/// `settings.json` with the Dirscape hook added to `hooks.PreToolUse`. Everything else in the
/// file is kept as it was (key order included).
fn merge_hook(old: Option<&str>, path: &Path) -> CliResult<String> {
    let mut root: Value = match old {
        Some(text) if !text.trim().is_empty() => serde_json::from_str(text).map_err(|e| {
            CliError::Refused(format!("{} is not valid JSON ({e}); fix it by hand, nothing was changed", path.display()))
        })?,
        _ => json!({}),
    };
    let bad = || CliError::Refused(format!("{} has an unexpected shape under \"hooks\"; edit it by hand", path.display()));
    let obj = root.as_object_mut().ok_or_else(bad)?;
    let hooks = obj.entry("hooks").or_insert_with(|| json!({}));
    let hooks = hooks.as_object_mut().ok_or_else(bad)?;
    let pre = hooks.entry("PreToolUse").or_insert_with(|| json!([]));
    let pre = pre.as_array_mut().ok_or_else(bad)?;
    if has_hook(pre) {
        return Ok(old.unwrap_or_default().to_string());
    }
    pre.push(dirscape_agent::hook::settings_entry(HOOK_COMMAND));
    let mut text = serde_json::to_string_pretty(&root).map_err(|e| CliError::Other(e.to_string()))?;
    text.push('\n');
    Ok(text)
}

fn has_codex_entry(text: &str) -> CliResult<bool> {
    let doc: toml::Table = text
        .parse()
        .map_err(|e| CliError::Refused(format!("config.toml is not valid TOML ({e}); fix it by hand, nothing was changed")))?;
    Ok(doc.get("mcp_servers").and_then(|v| v.get("dirscape")).is_some())
}

/// `config.toml` with `[mcp_servers.dirscape]` appended (the existing text is not touched).
fn merge_codex(old: Option<&str>, _path: &Path) -> CliResult<String> {
    let old_text = old.unwrap_or_default();
    if !old_text.trim().is_empty() && has_codex_entry(old_text)? {
        return Ok(old_text.to_string());
    }
    // Drop the snippet's own comment line; the table is what matters.
    let snippet: String = CODEX_MCP.lines().filter(|l| !l.trim_start().starts_with('#')).collect::<Vec<_>>().join("\n");
    let mut text = old_text.to_string();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if !text.trim().is_empty() {
        text.push('\n');
    }
    text.push_str(snippet.trim_end());
    text.push('\n');
    Ok(text)
}

/// A small line diff (LCS) for the plan: changed lines with two lines of context.
pub fn line_diff(old: &str, new: &str) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let (n, m) = (a.len(), b.len());
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }
    // (marker, text)
    let mut ops: Vec<(char, &str)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push((' ', a[i]));
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            ops.push(('-', a[i]));
            i += 1;
        } else {
            ops.push(('+', b[j]));
            j += 1;
        }
    }
    ops.extend(a[i..].iter().map(|l| ('-', *l)));
    ops.extend(b[j..].iter().map(|l| ('+', *l)));
    let keep: Vec<bool> = (0..ops.len())
        .map(|k| {
            let lo = k.saturating_sub(2);
            let hi = (k + 2).min(ops.len().saturating_sub(1));
            ops[lo..=hi].iter().any(|(m, _)| *m != ' ')
        })
        .collect();
    let mut out = String::new();
    let mut skipped = false;
    for (k, (mark, line)) in ops.iter().enumerate() {
        if keep[k] {
            if skipped {
                out.push_str("  ...\n");
                skipped = false;
            }
            out.push_str(&format!("  {mark} {line}\n"));
        } else {
            skipped = true;
        }
    }
    out
}

fn describe(c: &Change) -> String {
    let mut s = format!("{:<9} {}  ({})\n", format!("{:?}", c.action()).to_lowercase(), c.path.display(), c.what);
    match (c.action(), &c.old) {
        (Action::Create, _) if c.path.extension().is_some_and(|e| e == "md") => {
            s.push_str(&format!("          {} lines, the embedded integrations/skills/dirscape/SKILL.md\n", c.new.lines().count()));
        }
        (Action::Create, _) => {
            for l in c.new.lines() {
                s.push_str(&format!("          + {l}\n"));
            }
        }
        (Action::Update, Some(old)) if c.path.extension().is_some_and(|e| e == "md") => {
            s.push_str(&format!(
                "          replaces {} lines with the embedded SKILL.md ({} lines)\n",
                old.lines().count(),
                c.new.lines().count()
            ));
        }
        (Action::Update, Some(old)) => {
            for l in line_diff(old, &c.new).lines() {
                s.push_str(&format!("      {l}\n"));
            }
        }
        _ => {}
    }
    s
}

fn write_change(c: &Change) -> CliResult<()> {
    if let Some(dir) = c.path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if c.old.is_some() {
        let mut bak = c.path.clone().into_os_string();
        bak.push(".dirscape-bak");
        std::fs::copy(&c.path, PathBuf::from(bak))?;
    }
    let mut tmp = c.path.clone().into_os_string();
    tmp.push(".dirscape-tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, &c.new)?;
    std::fs::rename(&tmp, &c.path)?;
    Ok(())
}

fn install(g: &Global, a: AgentInstallArgs) -> CliResult<()> {
    let t = Targets::from_args(&a);
    let home = home_dir()?;
    let changes = plan_install(&home, t)?;
    let todo: Vec<&Change> = changes.iter().filter(|c| c.action() != Action::Unchanged).collect();

    let mut next = Vec::new();
    if t.claude {
        next.push("Claude Code MCP server (read-only tools): claude mcp add dirscape -- ds mcp".to_string());
        next.push("Start a new Claude Code session to load the skill and the hook.".to_string());
    }
    if t.codex {
        next.push("Restart Codex to load the skill and the MCP server.".to_string());
    }
    if t.antigravity {
        next.push("Restart Antigravity (or refresh Manage MCP Servers) to load the skill and the MCP server.".to_string());
    }

    if !g.json {
        for c in &changes {
            out::emit(&describe(c));
        }
        if todo.is_empty() {
            out::emitln("\nAlready installed: nothing to write.");
        }
    }
    if !todo.is_empty() {
        if g.agent {
            return Err(CliError::Refused(
                "agent install changes files in the home folder; run it in a terminal (or add --yes yourself)".into(),
            ));
        }
        confirm(&format!("Write {} file(s) under {}?", todo.len(), home.display()), a.yes)?;
        for c in &todo {
            write_change(c)?;
        }
    }
    if g.json {
        out::json(&InstallOutput {
            changes: changes.iter().map(|c| ChangeOut { path: c.path.to_string_lossy().into_owned(), action: c.action() }).collect(),
            written: !todo.is_empty(),
            next,
        });
    } else {
        if !todo.is_empty() {
            out::emitln(&format!("\nWrote {} file(s). Existing files were copied to <name>.dirscape-bak first.", todo.len()));
        }
        for n in &next {
            out::emitln(n);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_is_merged_once_and_other_settings_survive() {
        let old = r#"{ "model": "opus", "hooks": { "PreToolUse": [ {"matcher":"Edit","hooks":[{"type":"command","command":"x"}]} ], "Stop": [] } }"#;
        let p = Path::new("settings.json");
        let new = merge_hook(Some(old), p).unwrap();
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v["model"], "opus");
        assert_eq!(v["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        assert!(v["hooks"]["Stop"].is_array());
        // Second run changes nothing.
        let again = merge_hook(Some(&new), p).unwrap();
        assert_eq!(again, new);
        // New file.
        let fresh: Value = serde_json::from_str(&merge_hook(None, p).unwrap()).unwrap();
        assert_eq!(fresh["hooks"]["PreToolUse"][0]["hooks"][0]["command"], HOOK_COMMAND);
        // Warn-only: the entry sets no decision.
        assert_eq!(fresh["hooks"]["PreToolUse"][0]["matcher"], "Bash|PowerShell");
    }

    #[test]
    fn broken_settings_are_refused_not_overwritten() {
        let e = merge_hook(Some("{ not json"), Path::new("s.json")).unwrap_err();
        assert_eq!(e.exit_code(), 5);
        let e = merge_hook(Some(r#"{"hooks":{"PreToolUse":{}}}"#), Path::new("s.json")).unwrap_err();
        assert_eq!(e.exit_code(), 5);
    }

    #[test]
    fn codex_entry_is_appended_once() {
        let p = Path::new("config.toml");
        let old = "model = \"gpt\"\n\n[mcp_servers.other]\ncommand = \"o\"\n";
        let new = merge_codex(Some(old), p).unwrap();
        assert!(new.starts_with(old));
        assert!(new.contains("[mcp_servers.dirscape]"));
        assert!(new.contains("args = [\"mcp\"]"));
        assert!(!new.contains('#'), "snippet comment is dropped");
        assert_eq!(merge_codex(Some(&new), p).unwrap(), new);
        let fresh = merge_codex(None, p).unwrap();
        assert!(fresh.starts_with("[mcp_servers.dirscape]"));
        assert!(merge_codex(Some("= broken ["), p).is_err());
    }

    #[test]
    fn antigravity_entry_is_added_once_and_other_servers_survive() {
        let p = Path::new("mcp_config.json");
        let old = r#"{"mcpServers":{"gaw":{"command":"gaw","args":["mcp"],"disabled":false,"env":{"A":"1"}}},"other":true}"#;
        let new = merge_antigravity(Some(old), p).unwrap();
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v["mcpServers"]["gaw"]["env"]["A"], "1");
        assert_eq!(v["other"], true);
        assert_eq!(v["mcpServers"]["dirscape"]["command"], "ds");
        assert_eq!(v["mcpServers"]["dirscape"]["args"][0], "mcp");
        assert_eq!(v["mcpServers"]["dirscape"]["disabled"], false);
        // Key order kept: the existing server stays first.
        assert!(new.find("\"gaw\"").unwrap() < new.find("\"dirscape\"").unwrap());
        assert_eq!(merge_antigravity(Some(&new), p).unwrap(), new);
        let fresh: Value = serde_json::from_str(&merge_antigravity(None, p).unwrap()).unwrap();
        assert_eq!(fresh["mcpServers"]["dirscape"]["command"], "ds");
        assert_eq!(merge_antigravity(Some("{ bad"), p).unwrap_err().exit_code(), 5);
        assert_eq!(merge_antigravity(Some(r#"{"mcpServers":[]}"#), p).unwrap_err().exit_code(), 5);
    }

    #[test]
    fn diff_marks_added_and_removed_lines() {
        let d = line_diff("a\nb\nc\n", "a\nB\nc\nd\n");
        assert!(d.contains("- b") && d.contains("+ B") && d.contains("+ d"), "{d}");
        assert!(!d.contains("- a"));
        assert_eq!(line_diff("x\n", "x\n"), "");
    }

    #[test]
    fn plan_for_a_temp_home_writes_nothing_until_asked() {
        let home = tempfile::tempdir().unwrap();
        let changes = plan_install(home.path(), Targets::ALL).unwrap();
        assert_eq!(changes.len(), 6);
        assert!(changes.iter().all(|c| c.action() == Action::Create));
        assert!(!home.path().join(".claude").exists());
        for c in &changes {
            write_change(c).unwrap();
        }
        assert!(home.path().join(".claude/skills/dirscape/SKILL.md").exists());
        assert!(home.path().join(".agents/skills/dirscape/SKILL.md").exists());
        assert!(home.path().join(".gemini/config/skills/dirscape/SKILL.md").exists());
        let second = plan_install(home.path(), Targets::ALL).unwrap();
        assert!(second.iter().all(|c| c.action() == Action::Unchanged), "{:?}", second.iter().map(|c| c.action()).collect::<Vec<_>>());
    }
}
