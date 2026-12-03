//! Claude Code `PreToolUse` hook for `ds agent hook`.
//!
//! Protocol (Claude Code hooks reference): the hook gets one JSON object on stdin, for example
//!
//! ```json
//! {"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"find / -name x"},
//!  "cwd":"...","session_id":"...","tool_use_id":"..."}
//! ```
//!
//! and may print one JSON object on stdout, exit code 0. This hook only ever adds context:
//!
//! ```json
//! {"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"Dirscape: ..."}}
//! ```
//!
//! It never sets `permissionDecision`, never exits 2, and prints nothing for commands that are
//! fine, for other tools, and for input it cannot parse. Claude Code turns `additionalContext`
//! into a system reminder next to the tool result, so the agent sees the suggestion and the
//! command still runs.

use crate::classify::{Shell, Suggestion, classify};
use serde_json::{Value, json};
use std::io::{Read, Write};

/// What the hook decided for one stdin payload.
pub fn evaluate(stdin: &str) -> Option<Suggestion> {
    let v: Value = serde_json::from_str(stdin).ok()?;
    if v.get("hook_event_name").and_then(Value::as_str).is_some_and(|ev| ev != "PreToolUse") {
        return None;
    }
    let shell = match v.get("tool_name")?.as_str()? {
        "Bash" => Shell::Bash,
        "PowerShell" => Shell::PowerShell,
        _ => return None,
    };
    let command = v.get("tool_input")?.get("command")?.as_str()?;
    classify(command, shell)
}

/// The JSON to print on stdout, if any.
pub fn handle(stdin: &str) -> Option<String> {
    let s = evaluate(stdin)?;
    Some(
        json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "additionalContext": s.message(),
            }
        })
        .to_string(),
    )
}

/// Read stdin, write stdout, return the process exit code (always 0: the hook never blocks and
/// never fails the tool call).
pub fn run(mut input: impl Read, mut out: impl Write) -> i32 {
    let mut buf = String::new();
    if input.read_to_string(&mut buf).is_err() {
        return 0;
    }
    if let Some(json) = handle(&buf) {
        let _ = writeln!(out, "{json}");
    }
    0
}

/// Whether the hook should speak at all.
///
/// * `DIRSCAPE_AGENT_HOOK=0|off|false|no` turns it off everywhere.
/// * Inside the Claude Code plugin the `suggest_hook` option arrives as
///   `CLAUDE_PLUGIN_OPTION_SUGGEST_HOOK`; anything other than true/1/yes/on keeps it silent
///   (the option defaults to false: the hook is off unless the user opts in).
/// * Installed directly into `settings.json` neither variable is set, so it is on.
pub fn enabled(kill_switch: Option<&str>, plugin_option: Option<&str>) -> bool {
    let is = |v: &str, set: &[&str]| set.contains(&v.trim().to_ascii_lowercase().as_str());
    if kill_switch.is_some_and(|v| is(v, &["0", "off", "false", "no"])) {
        return false;
    }
    plugin_option.is_none_or(|v| is(v, &["1", "true", "yes", "on"]))
}

/// The hook entry that `ds agent install` merges into a `settings.json` `hooks.PreToolUse` array.
pub fn settings_entry(command: &str) -> Value {
    json!({
        "matcher": "Bash|PowerShell",
        "hooks": [{ "type": "command", "command": command, "timeout": 5 }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(tool: &str, cmd: &str) -> String {
        json!({
            "session_id": "abc",
            "cwd": "/work",
            "permission_mode": "default",
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": { "command": cmd, "description": "x" },
            "tool_use_id": "toolu_1"
        })
        .to_string()
    }

    #[test]
    fn bash_listing_gets_context_only() {
        let out = handle(&payload("Bash", "find / -name '*.log' 2>/dev/null")).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let h = &v["hookSpecificOutput"];
        assert_eq!(h["hookEventName"], "PreToolUse");
        let ctx = h["additionalContext"].as_str().unwrap();
        assert!(ctx.contains("ds search '*.log' --in / --agent"), "{ctx}");
        // Warn only: no decision fields at all.
        assert!(h.get("permissionDecision").is_none());
        assert!(h.get("permissionDecisionReason").is_none());
        assert!(v.get("decision").is_none());
        assert_eq!(v.as_object().unwrap().len(), 1);
    }

    #[test]
    fn powershell_listing() {
        let out = handle(&payload("PowerShell", "Get-ChildItem -Recurse -File | Measure-Object -Property Length -Sum")).unwrap();
        assert!(out.contains("ds top"));
    }

    #[test]
    fn silent_cases() {
        assert!(handle(&payload("Bash", "ls -la")).is_none());
        assert!(handle(&payload("Bash", "git ls-files")).is_none());
        assert!(handle(&payload("Read", "find / -name x")).is_none());
        assert!(handle("").is_none());
        assert!(handle("not json").is_none());
        assert!(handle("{}").is_none());
        assert!(handle(r#"{"tool_name":"Bash"}"#).is_none());
        assert!(handle(r#"{"tool_name":"Bash","tool_input":{"command":42}}"#).is_none());
        assert!(handle(r#"{"tool_name":"Bash","tool_input":{"file_path":"x"}}"#).is_none());
        let other = json!({"hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"find / -name x"}});
        assert!(handle(&other.to_string()).is_none());
    }

    #[test]
    fn missing_event_name_is_accepted() {
        let p = json!({"tool_name":"Bash","tool_input":{"command":"ls -R /"}});
        assert!(handle(&p.to_string()).is_some());
    }

    #[test]
    fn run_always_exits_zero() {
        let mut out = Vec::new();
        assert_eq!(run(payload("Bash", "du -sh *").as_bytes(), &mut out), 0);
        assert!(String::from_utf8(out).unwrap().ends_with("}\n"));
        let mut out = Vec::new();
        assert_eq!(run(&b"\xff\xfe garbage"[..], &mut out), 0);
        assert!(out.is_empty());
        struct Bad;
        impl Read for Bad {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("boom"))
            }
        }
        let mut out = Vec::new();
        assert_eq!(run(Bad, &mut out), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn enable_switches() {
        assert!(enabled(None, None));
        assert!(enabled(Some("1"), None));
        assert!(!enabled(Some("0"), None));
        assert!(!enabled(Some("Off"), Some("true")));
        assert!(!enabled(None, Some("false")));
        assert!(!enabled(None, Some("")));
        assert!(enabled(None, Some("true")));
        assert!(enabled(None, Some(" TRUE ")));
    }

    #[test]
    fn settings_entry_shape() {
        let e = settings_entry("ds agent hook");
        assert_eq!(e["matcher"], "Bash|PowerShell");
        assert_eq!(e["hooks"][0]["type"], "command");
        assert_eq!(e["hooks"][0]["command"], "ds agent hook");
    }
}
