//! Keeps `integrations/` (skill, plugin, Codex snippets, bench questions) consistent with the
//! library: same skill text, hook entry shape, valid JSON/TOML-ish structure, and the ds commands
//! in the docs only use flags the classifier also emits.

use std::path::PathBuf;

fn integrations() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../integrations")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(integrations().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}")).replace("\r\n", "\n")
}

#[test]
fn plugin_skill_is_a_copy_of_the_canonical_skill() {
    assert_eq!(read("skills/dirscape/SKILL.md"), read("claude-plugin/skills/dirscape/SKILL.md"));
}

#[test]
fn skill_frontmatter_follows_the_agent_skills_spec() {
    let s = read("skills/dirscape/SKILL.md");
    assert!(s.starts_with("---\n"));
    let fm_end = s[4..].find("\n---\n").expect("closing ---") + 4;
    let fm = &s[4..fm_end];
    let get = |k: &str| fm.lines().find_map(|l| l.strip_prefix(&format!("{k}: "))).map(str::to_string);
    let name = get("name").expect("name");
    assert_eq!(name, "dirscape");
    assert!(name.len() <= 64 && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
    assert!(!name.starts_with('-') && !name.ends_with('-') && !name.contains("--"));
    let desc = get("description").expect("description");
    assert!(!desc.is_empty() && desc.len() <= 1024, "{}", desc.len());
    for trigger in ["by name", "what is using space", "largest folders", "changed", "duplicate", "disk health", "RAID"] {
        assert!(desc.contains(trigger) || desc.to_lowercase().contains(&trigger.to_lowercase()), "description lacks `{trigger}`");
    }
    assert!(get("compatibility").is_some_and(|c| c.len() <= 500));
    assert!(s.lines().count() < 150, "{} lines", s.lines().count());
}

#[test]
fn skill_ds_commands_all_use_agent_mode() {
    for line in read("skills/dirscape/SKILL.md").lines() {
        for cmd in line.split('`').skip(1).step_by(2).filter(|c| c.starts_with("ds ")) {
            // Bare mentions such as `ds search` in prose are fine; real commands carry --agent.
            if cmd.split_whitespace().count() >= 3 && !cmd.contains("--help") {
                assert!(cmd.contains("--agent"), "skill command without --agent: {cmd}");
            }
        }
    }
}

#[test]
fn plugin_manifest_and_hook_file() {
    let m: serde_json::Value = serde_json::from_str(&read("claude-plugin/.claude-plugin/plugin.json")).unwrap();
    assert_eq!(m["name"], "dirscape");
    assert_eq!(m["mcpServers"]["dirscape"]["command"], "ds");
    assert_eq!(m["mcpServers"]["dirscape"]["args"], serde_json::json!(["mcp"]));
    assert_eq!(m["userConfig"]["suggest_hook"]["type"], "boolean");
    assert_eq!(m["userConfig"]["suggest_hook"]["default"], false);

    let h: serde_json::Value = serde_json::from_str(&read("claude-plugin/hooks/hooks.json")).unwrap();
    let entry = &h["hooks"]["PreToolUse"][0];
    let want = dirscape_agent::hook::settings_entry("ds agent hook");
    assert_eq!(entry["matcher"], want["matcher"]);
    assert_eq!(entry["hooks"][0]["type"], want["hooks"][0]["type"]);
    assert_eq!(entry["hooks"][0]["command"], want["hooks"][0]["command"]);
    assert_eq!(h["hooks"].as_object().unwrap().len(), 1, "only PreToolUse");
}

#[test]
fn codex_snippets() {
    let toml = read("codex/config.snippet.toml");
    assert!(toml.contains("[mcp_servers.dirscape]"));
    assert!(toml.contains("command = \"ds\""));
    assert!(toml.contains("args = [\"mcp\"]"));
    let md = read("codex/AGENTS.snippet.md");
    assert!(md.contains("--agent") && md.contains("rg"));
    assert!(md.len() < 2500, "keep the AGENTS.md snippet small: {}", md.len());
}

#[test]
fn bench_questions_cover_the_eight_agent_questions() {
    let t = read("agent-bench/questions.toml");
    assert_eq!(t.matches("[[question]]").count(), 8);
    for id in [
        "largest-folders", "find-by-name", "files-over-1gb", "grew-7-days", "duplicates", "node-modules-target",
        "newest-20", "disk-health",
    ] {
        assert!(t.contains(&format!("id = \"{id}\"")), "{id}");
    }
    for key in ["ds = ", "bash = ", "powershell = "] {
        assert_eq!(t.matches(&format!("\n{key}")).count(), 8, "{key}");
    }
    for l in t.lines().filter(|l| l.starts_with("ds = ")) {
        assert!(l.contains("--agent"), "{l}");
    }
}

#[test]
fn bench_shell_commands_are_flagged_by_the_classifier() {
    use dirscape_agent::classify::{Shell, classify};
    // The baseline commands are the ones the hook exists for: most must be caught.
    let t = read("agent-bench/questions.toml");
    let mut caught = 0;
    let mut total = 0;
    for (key, shell) in [("bash = ", Shell::Bash), ("powershell = ", Shell::PowerShell)] {
        for l in t.lines().filter(|l| l.starts_with(key)) {
            let cmd = l[key.len()..].trim().trim_matches('"').replace("\\\\", "\\").replace("{root}", "/data");
            total += 1;
            if classify(&cmd, shell).is_some() {
                caught += 1;
            }
        }
    }
    assert_eq!(total, 16);
    assert!(caught >= 12, "classifier caught only {caught} of {total} baseline commands");
}
