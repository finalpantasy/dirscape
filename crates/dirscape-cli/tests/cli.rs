//! End-to-end tests: run the real `ds` binary with the in-process engine over temp folders.
//!
//! Every run gets its own home, config and data folders, so nothing touches a real index, and
//! the service is switched off, so nothing talks to a real service.

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

struct Env {
    /// Holds the fake home and data folders.
    home: TempDir,
    /// The folder tree under test.
    root: TempDir,
}

impl Env {
    fn new() -> Env {
        let e = Env { home: tempfile::tempdir().unwrap(), root: tempfile::tempdir().unwrap() };
        let r = e.root.path();
        write(&r.join("a/big.bin"), 300 * 1024);
        write(&r.join("a/small.txt"), 10);
        write(&r.join("b/mid.bin"), 80 * 1024);
        write(&r.join("b/c/deep.log"), 5 * 1024);
        write(&r.join("b/c/copy.bin"), 80 * 1024);
        e
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn command(&self) -> Command {
        let h = self.home.path();
        let mut c = Command::new(env!("CARGO_BIN_EXE_ds"));
        c.env("DIRSCAPE_NO_SERVICE", "1")
            .env_remove("DIRSCAPE_ENDPOINT")
            .env_remove("DIRSCAPE_ROOTS")
            .env("HOME", h)
            .env("USERPROFILE", h)
            .env("LOCALAPPDATA", h.join("local"))
            .env("APPDATA", h.join("roaming"))
            .env("PROGRAMDATA", h.join("programdata"))
            .env("XDG_DATA_HOME", h.join("xdg-data"))
            .env("XDG_CONFIG_HOME", h.join("xdg-config"))
            .env("XDG_STATE_HOME", h.join("xdg-state"))
            .env("XDG_RUNTIME_DIR", h.join("xdg-run"))
            .env("NO_COLOR", "1")
            .current_dir(self.root());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).stdin(Stdio::null()).output().expect("run ds")
    }

    fn json(&self, args: &[&str]) -> Value {
        let o = self.run(args);
        assert!(o.status.success(), "ds {args:?} failed: {}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout)
            .unwrap_or_else(|e| panic!("ds {args:?} printed invalid JSON ({e}): {}", String::from_utf8_lossy(&o.stdout)))
    }
}

fn write(path: &Path, len: usize) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Content depends on the length only, so equal-sized files are duplicates.
    std::fs::write(path, vec![b'x'; len]).unwrap();
}

fn names(items: &Value) -> Vec<String> {
    items.as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap().to_string()).collect()
}

fn root_arg(e: &Env) -> String {
    e.root().to_string_lossy().into_owned()
}

#[test]
fn top_json_lists_the_biggest_files_first() {
    let e = Env::new();
    let v = e.json(&["--json", "top", &root_arg(&e), "--files", "-n", "3"]);
    let items = names(&v["items"]);
    assert_eq!(items.len(), 3, "{v}");
    assert_eq!(items[0], "big.bin", "{v}");
    assert!(items[1..].iter().all(|n| n.ends_with(".bin")), "{v}");
    assert!(v["items"][0]["logical"].as_u64().unwrap() >= 300 * 1024);
    assert!(v["items"][0]["allocated"].as_u64().unwrap() >= v["items"][0]["logical"].as_u64().unwrap());
    assert!(v["elapsed_us"].is_u64());
}

#[test]
fn top_json_scope_totals_the_folder() {
    let e = Env::new();
    let v = e.json(&["--json", "top", &root_arg(&e), "-n", "5"]);
    let scope = &v["scope"];
    assert_eq!(scope["is_dir"], true, "{v}");
    assert_eq!(scope["files"], 5, "{v}");
    let want = (300 * 1024 + 10 + 80 * 1024 + 5 * 1024 + 80 * 1024) as u64;
    assert_eq!(scope["logical"].as_u64().unwrap(), want, "{v}");
}

#[test]
fn top_dirs_only_returns_folders() {
    let e = Env::new();
    let v = e.json(&["--json", "top", &root_arg(&e), "--dirs", "-n", "10"]);
    let items = v["items"].as_array().unwrap();
    assert!(!items.is_empty(), "{v}");
    assert!(items.iter().all(|n| n["is_dir"] == true), "{v}");
    assert_eq!(items[0]["name"], "a", "{v}");
}

#[test]
fn top_agent_output_is_tab_separated_with_relative_paths() {
    let e = Env::new();
    let o = e.run(&["--agent", "top", &root_arg(&e), "--files", "-n", "2"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let text = String::from_utf8(o.stdout).unwrap();
    assert!(text.contains('\t'), "{text:?}");
    let first = text.lines().find(|l| l.contains("big.bin")).unwrap_or_else(|| panic!("{text:?}"));
    assert!(first.starts_with("a/") || first.starts_with("a\\"), "relative path expected: {first:?}");
    assert!(!text.contains(&root_arg(&e)), "no absolute root in agent output: {text:?}");
    assert!(!first.ends_with("	0"), "no zero file count on a file row: {first:?}");
}

#[test]
fn tree_json_has_nested_folders_and_totals() {
    let e = Env::new();
    let v = e.json(&["--json", "tree", &root_arg(&e), "-d", "3"]);
    let root = &v["root"];
    assert_eq!(root["node"]["is_dir"], true, "{v}");
    let kids: Vec<String> = root["children"].as_array().unwrap().iter().map(|c| c["node"]["name"].as_str().unwrap().to_string()).collect();
    assert!(kids.contains(&"a".to_string()) && kids.contains(&"b".to_string()), "{v}");
    let b = root["children"].as_array().unwrap().iter().find(|c| c["node"]["name"] == "b").unwrap();
    assert!(b["children"].as_array().unwrap().iter().any(|c| c["node"]["name"] == "c"), "{v}");
}

#[test]
fn tree_min_size_hides_small_children_and_counts_them() {
    let e = Env::new();
    let v = e.json(&["--json", "tree", &root_arg(&e), "-d", "2", "--min-size", "100kb"]);
    let a = v["root"]["children"].as_array().unwrap().iter().find(|c| c["node"]["name"] == "a").unwrap();
    let hidden: Vec<String> = a["children"].as_array().unwrap().iter().map(|c| c["node"]["name"].as_str().unwrap().to_string()).collect();
    assert!(!hidden.contains(&"small.txt".to_string()), "{v}");
    assert!(a["omitted_children"].as_u64().unwrap() >= 1, "{v}");
}

#[test]
fn dupes_json_finds_the_identical_pair() {
    let e = Env::new();
    let v = e.json(&["--json", "dupes", &root_arg(&e), "--min-size", "1kb"]);
    let groups = v["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "{v}");
    let g = &groups[0];
    assert_eq!(g["size"], 80 * 1024, "{v}");
    assert_eq!(g["files"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(g["wasted_bytes"], 80 * 1024, "{v}");
    assert_eq!(v["complete"], true, "{v}");
    assert!(g["hash"].as_str().unwrap().len() >= 32);
}

#[test]
fn status_without_a_service_exits_4_and_says_so() {
    let e = Env::new();
    let o = e.run(&["--json", "status"]);
    assert_eq!(o.status.code(), Some(4), "{}", String::from_utf8_lossy(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["mode"], "none");
    assert!(v["note"].is_string());
}

#[test]
fn status_in_process_reports_the_volume() {
    let e = Env::new();
    let v = e.json(&["--json", "--root", &root_arg(&e), "status"]);
    assert_eq!(v["mode"], "in-process", "{v}");
    let vols = v["status"]["volumes"].as_array().unwrap();
    assert_eq!(vols.len(), 1, "{v}");
    assert!(vols[0]["entries"].as_u64().unwrap() >= 5);
    assert_eq!(v["status"]["proto"], 1);
}

#[test]
fn usage_errors_exit_2() {
    let e = Env::new();
    assert_eq!(e.run(&["--json", "--agent", "top"]).status.code(), Some(2));
    assert_eq!(e.run(&["no-such-command"]).status.code(), Some(2));
}

#[test]
fn a_bad_query_exits_3_with_a_position() {
    let e = Env::new();
    let o = e.run(&["--json", "search", "ext:"]);
    assert_eq!(o.status.code(), Some(3), "stdout {} stderr {}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let line = String::from_utf8_lossy(&o.stderr).lines().find(|l| l.contains("\"error\"")).map(str::to_string).expect("error json on stderr");
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["error"]["code"], "parse_error");
    assert!(v["error"]["pos"].is_u64());
}

#[test]
fn search_finds_files_by_name_and_extension() {
    let e = Env::new();
    let v = e.json(&["--json", "search", "ext:bin", "--files"]);
    let mut got = names(&v["hits"]);
    got.sort();
    assert_eq!(got, ["big.bin", "copy.bin", "mid.bin"], "{v}");
    assert_eq!(v["total_matches"], 3);

    let v = e.json(&["--json", "search", "deep"]);
    assert_eq!(names(&v["hits"]), ["deep.log"], "{v}");
}

#[test]
fn search_in_folder_limits_and_pages() {
    let e = Env::new();
    let dir = e.root().join("b").to_string_lossy().into_owned();
    let v = e.json(&["--json", "search", "ext:bin", "--in", &dir, "-n", "1"]);
    assert_eq!(v["total_matches"], 2, "{v}");
    assert_eq!(v["hits"].as_array().unwrap().len(), 1);
    let o = e.run(&["--agent", "search", "ext:bin", "--in", &dir, "-n", "1"]);
    let text = String::from_utf8(o.stdout).unwrap();
    assert!(text.trim_end().ends_with("2 matches; +1 more: --offset 1"), "{text:?}");
}

#[test]
fn clean_lists_without_deleting() {
    let e = Env::new();
    write(&e.root().join("proj/Cargo.toml"), 20);
    write(&e.root().join("proj/target/debug/out.bin"), 12 * 1024 * 1024);
    let v = e.json(&["--json", "clean", &root_arg(&e), "--min-size", "1mb"]);
    assert!(v["findings"].is_array(), "{v}");
    assert!(e.root().join("proj/target/debug/out.bin").exists());
}

#[test]
fn delete_without_yes_and_without_a_terminal_is_refused() {
    let e = Env::new();
    write(&e.root().join("proj/Cargo.toml"), 20);
    write(&e.root().join("proj/target/debug/out.bin"), 12 * 1024 * 1024);
    let o = e.run(&["clean", &root_arg(&e), "--min-size", "1mb", "--delete"]);
    // Either nothing matched (exit 0, nothing to delete) or it refused to act unasked (exit 5).
    assert!(matches!(o.status.code(), Some(0) | Some(5)), "{:?}", o.status);
    assert!(e.root().join("proj/target/debug/out.bin").exists(), "a refused delete must leave the file");
}

#[test]
fn diff_without_history_is_estimated_from_file_times() {
    let e = Env::new();
    let v = e.json(&["--json", "diff", "--since", "7d", &root_arg(&e)]);
    assert_eq!(v["estimated"], true, "{v}");
    // Every file in the fresh test tree was just written, so the root grew by all of it.
    assert!(v["net_logical"].as_i64().unwrap() > 0, "{v}");
    assert!(!v["entries"].as_array().unwrap().is_empty(), "{v}");
    // A range that ends in the past still needs real history.
    let o = e.run(&["--json", "diff", "--since", "7d", "--until", "1d", &root_arg(&e)]);
    assert!(matches!(o.status.code(), Some(6) | Some(4)), "{:?} {}", o.status, String::from_utf8_lossy(&o.stderr));
}

#[test]
fn undo_lists_nothing_on_a_fresh_home() {
    let e = Env::new();
    let v = e.json(&["--json", "undo"]);
    assert_eq!(v["actions"].as_array().unwrap().len(), 0, "{v}");
}

// ---- MCP -----------------------------------------------------------------------------------

struct Mcp {
    child: std::process::Child,
    out: BufReader<std::process::ChildStdout>,
}

impl Mcp {
    fn start(e: &Env) -> Mcp {
        let mut child = e.command().arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Mcp { child, out }
    }

    fn call(&mut self, request: &str) -> Value {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{request}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        self.out.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad reply {line:?}: {e}"))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        // Closing stdin ends the server. Only ever wait on the child this test started.
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_session_initialize_list_and_call_top() {
    let e = Env::new();
    let mut m = Mcp::start(&e);

    let r = m.call(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#);
    assert_eq!(r["id"], 1);
    assert_eq!(r["result"]["serverInfo"]["name"], "dirscape");

    let r = m.call(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    let tools: Vec<&str> = r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    for want in ["search", "top", "diff", "dupes", "cleanup_findings", "live_feed_snapshot"] {
        assert!(tools.contains(&want), "missing {want}: {tools:?}");
    }
    assert!(!tools.contains(&"trash_delete") && !tools.contains(&"relocate"), "write tools must be hidden by default: {tools:?}");

    let args = serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": { "name": "top", "arguments": { "path": root_arg(&e), "kind": "files", "limit": 2, "format": "json" } }
    });
    let r = m.call(&args.to_string());
    assert_eq!(r["result"]["isError"].as_bool().unwrap_or(false), false, "{r}");
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    let body: Value = serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"));
    assert_eq!(body["items"][0]["name"], "big.bin", "{body}");

    let r = m.call(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"trash_delete","arguments":{"paths":["x"]}}}"#);
    assert_eq!(r["result"]["isError"], true, "{r}");

    let r = m.call(r#"{"jsonrpc":"2.0","id":5,"method":"nope"}"#);
    assert_eq!(r["error"]["code"], -32601, "{r}");
}

#[test]
fn mcp_write_tools_appear_only_when_the_config_allows_them() {
    let e = Env::new();
    // Ask the binary where its config lives by writing the file in every platform's location;
    // the one in use is found by the tool list changing.
    let h = e.home.path();
    let toml = "[mcp]\nallow_writes = true\n";
    let candidates: Vec<PathBuf> = vec![
        h.join("xdg-config/dirscape/config.toml"),
        h.join("roaming/Dirscape/config.toml"),
        h.join("local/Dirscape/config.toml"),
        h.join("Library/Application Support/Dirscape/config.toml"),
        h.join("programdata/Dirscape/config.toml"),
    ];
    for c in &candidates {
        std::fs::create_dir_all(c.parent().unwrap()).unwrap();
        std::fs::write(c, toml).unwrap();
    }
    let mut m = Mcp::start(&e);
    let _ = m.call(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#);
    let r = m.call(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    let tools: Vec<&str> = r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(tools.contains(&"trash_delete") && tools.contains(&"relocate"), "{tools:?}");

    // A preview changes nothing on disk.
    let victim = e.root().join("a/small.txt");
    let req = serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": { "name": "trash_delete", "arguments": { "paths": [victim.to_string_lossy()] } }
    });
    let r = m.call(&req.to_string());
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
    assert!(text.contains("confirm"), "preview should ask for a token: {r}");
    assert!(victim.exists());

    // An agent tidies a folder: suggest, preview with a token, confirm, then undo restores it.
    let inbox = e.root().join("inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    std::fs::write(inbox.join("pic.png"), b"png").unwrap();
    std::fs::write(inbox.join("doc.pdf"), b"pdf").unwrap();
    let tool = |m: &mut Mcp, id: u64, name: &str, args: serde_json::Value| -> String {
        let req = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}});
        let r = m.call(&req.to_string());
        assert_ne!(r["result"]["isError"], true, "{name}: {r}");
        r["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string()
    };
    let s = tool(&mut m, 4, "organize_suggest", serde_json::json!({"dir": inbox.to_string_lossy(), "by": "type"}));
    let list = s.lines().find_map(|l| l.strip_prefix("moves for move_files: ")).expect("a JSON move list");
    let moves: serde_json::Value = serde_json::from_str(list).unwrap();
    assert_eq!(moves.as_array().unwrap().len(), 2, "{s}");
    let p = tool(&mut m, 5, "move_files", serde_json::json!({"moves": moves}));
    let token = p.split("confirm=\"").nth(1).and_then(|t| t.split('"').next()).expect("a token").to_string();
    assert!(inbox.join("pic.png").exists(), "a preview moves nothing");
    let done = tool(&mut m, 6, "move_files", serde_json::json!({"moves": moves, "confirm": token}));
    assert!(inbox.join("Images/pic.png").exists() && inbox.join("Documents/doc.pdf").exists(), "{done}");
    let id = done.split("ds undo ").nth(1).unwrap().trim().to_string();
    let o = e.run(&["undo", &id]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(inbox.join("pic.png").exists() && inbox.join("doc.pdf").exists());
    assert!(!inbox.join("Images").exists() && !inbox.join("Documents").exists(), "created folders removed");
}

#[test]
fn organize_previews_by_default_and_applies_with_a_plan_file() {
    let e = Env::new();
    let dir = e.root().join("sorted");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), b"a").unwrap();
    let v = e.json(&["--json", "organize", "--by", "ext", &dir.to_string_lossy()]);
    assert_eq!(v["applied"], false, "{v}");
    assert_eq!(v["plan"]["moves"].as_array().unwrap().len(), 1, "{v}");
    assert!(dir.join("a.txt").exists());
    // A plan file as an agent would write it, with one bad move that is skipped.
    let plan = dir.join("plan.json");
    let to = dir.join("renamed").join("b.txt");
    std::fs::write(
        &plan,
        serde_json::json!([
            {"from": dir.join("a.txt").to_string_lossy(), "to": to.to_string_lossy()},
            {"from": dir.join("missing").to_string_lossy(), "to": dir.join("x").to_string_lossy()},
        ])
        .to_string(),
    )
    .unwrap();
    let v = e.json(&["--json", "organize", "--plan", &plan.to_string_lossy(), "--apply", "--yes"]);
    assert_eq!(v["applied"], true, "{v}");
    assert_eq!(v["moved"], 1, "{v}");
    assert_eq!(v["plan"]["skipped"].as_array().unwrap().len(), 1, "{v}");
    assert!(to.exists() && !dir.join("a.txt").exists());
}

// ---- paging, fields, disks and agent integration ---------------------------------------------

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn offset_pages_a_listing_and_fields_pick_columns() {
    let e = Env::new();
    let dir = e.root().join("b").to_string_lossy().into_owned();
    let first = e.run(&["--agent", "search", "ext:bin", "--in", &dir, "-n", "1", "--fields", "name"]);
    let second = e.run(&["--agent", "search", "ext:bin", "--in", &dir, "-n", "1", "--offset", "1", "--fields", "name"]);
    let (a, b) = (text(&first), text(&second));
    let (a_first, b_first) = (a.lines().next().unwrap(), b.lines().next().unwrap());
    assert!(a_first.ends_with(".bin") && b_first.ends_with(".bin") && a_first != b_first, "{a:?} {b:?}");
    assert!(!a_first.contains('\t'), "one column asked for: {a:?}");
    assert!(a.trim_end().ends_with("2 matches; +1 more: --offset 1"), "{a:?}");
    assert!(b.trim_end().ends_with("2 matches"), "the last page has no 'more': {b:?}");
    // `--compact` is the same switch as `--agent`.
    let c = e.run(&["--compact", "search", "ext:bin", "--in", &dir, "-n", "1", "--fields", "name"]);
    assert_eq!(text(&c), a);
}

#[test]
fn top_agent_pages_with_an_open_footer_and_rejects_unknown_fields() {
    let e = Env::new();
    let p = root_arg(&e);
    let o = e.run(&["--agent", "top", &p, "--files", "-n", "2", "--fields", "name,size"]);
    let t = text(&o);
    let lines: Vec<&str> = t.lines().collect();
    // The folder itself first (first page only), then two files, then the open footer.
    assert_eq!(lines.len(), 4, "{t:?}");
    assert!(lines[1].starts_with("big.bin\t") && lines[3].contains("--offset 2"), "{t:?}");
    let o = e.run(&["--agent", "top", &p, "--fields", "bogus"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("unknown field 'bogus'"));
}

#[test]
fn disks_and_raid_read_without_changing_anything() {
    let e = Env::new();
    let o = e.run(&["--agent", "disks"]);
    // A host without a readable disk list says so (exit 6 or 1) instead of printing nothing.
    match o.status.code() {
        Some(0) => {
            let t = text(&o);
            assert!(t.trim_end().lines().last().unwrap().ends_with("disks") || t.contains(" disk"), "{t:?}");
            let j = e.json(&["--json", "disks"]);
            assert!(j["disks"].is_array(), "{j}");
        }
        Some(1) | Some(6) => assert!(!o.stderr.is_empty()),
        other => panic!("ds disks exited {other:?}"),
    }
    let o = e.run(&["--agent", "raid"]);
    assert!(matches!(o.status.code(), Some(0) | Some(1) | Some(6)), "{:?}", o.status);
    let o = e.run(&["--agent", "disks", "--fields", "bogus"]);
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn disk_changes_refuse_agent_mode_and_unknown_targets_before_doing_anything() {
    let e = Env::new();
    // --agent can never run a change, even with a confirmation.
    let o = e.run(&["--agent", "disk", "format", "nosuch", "--fs", "ntfs", "--confirm", "0000"]);
    assert_eq!(o.status.code(), Some(5), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stderr).contains("never run with --agent"));
    // There is no way to pass --force.
    let o = e.run(&["disk", "format", "nosuch", "--fs", "ntfs", "--force"]);
    assert_eq!(o.status.code(), Some(2));
    // A target that does not exist is a usage error (2), or the OS cannot list disks (1, 6).
    let o = e.run(&["disk", "format", "nosuch", "--fs", "ntfs"]);
    assert!(matches!(o.status.code(), Some(2) | Some(1) | Some(6)), "{:?}", o.status);
    assert!(!text(&o).contains("done:"));
}

#[test]
fn agent_hook_never_fails_and_warns_only_on_listing_commands() {
    let e = Env::new();
    let run = |input: &str| {
        let mut c = e.command().args(["agent", "hook"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        c.wait_with_output().unwrap()
    };
    let o = run("garbage, not json");
    assert_eq!(o.status.code(), Some(0));
    assert!(o.stdout.is_empty());
    let o = run(r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"cargo build"}}"#);
    assert_eq!(o.status.code(), Some(0));
    assert!(o.stdout.is_empty(), "no advice for an unrelated command");
    let o = run(r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"du -sh *"}}"#);
    assert_eq!(o.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&o.stdout).expect("advice is JSON");
    assert!(v["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("ds"), "{v}");
    assert!(v.get("decision").is_none() && v["hookSpecificOutput"].get("permissionDecision").is_none(), "warn only: {v}");
}

#[test]
fn agent_install_writes_only_under_the_given_home_and_is_idempotent() {
    let e = Env::new();
    let h = e.home.path();
    std::fs::create_dir_all(h.join(".claude")).unwrap();
    std::fs::create_dir_all(h.join(".codex")).unwrap();
    std::fs::write(h.join(".claude/settings.json"), r#"{"theme":"dark"}"#).unwrap();
    std::fs::write(h.join(".codex/config.toml"), "model = \"x\"\n").unwrap();

    // Without --yes and without a terminal nothing is written.
    let o = e.run(&["agent", "install", "--claude", "--codex"]);
    assert_eq!(o.status.code(), Some(5), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!h.join(".claude/skills/dirscape/SKILL.md").exists());
    assert!(text(&o).contains("[mcp_servers.dirscape]"), "the diff is shown first: {}", text(&o));

    let o = e.run(&["agent", "install", "--claude", "--codex", "--yes"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(h.join(".claude/skills/dirscape/SKILL.md").is_file());
    assert!(h.join(".agents/skills/dirscape/SKILL.md").is_file());
    let settings: Value = serde_json::from_str(&std::fs::read_to_string(h.join(".claude/settings.json")).unwrap()).unwrap();
    assert_eq!(settings["theme"], "dark", "existing settings survive");
    assert!(settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap().contains("agent hook"));
    let codex = std::fs::read_to_string(h.join(".codex/config.toml")).unwrap();
    assert!(codex.starts_with("model = \"x\"") && codex.contains("[mcp_servers.dirscape]"), "{codex}");
    assert_eq!(std::fs::read_to_string(h.join(".claude/settings.json.dirscape-bak")).unwrap(), r#"{"theme":"dark"}"#);

    // A second run changes nothing.
    let before = std::fs::read_to_string(h.join(".codex/config.toml")).unwrap();
    let o = e.run(&["agent", "install", "--claude", "--codex", "--yes"]);
    assert!(o.status.success());
    assert!(text(&o).contains("nothing to write"), "{}", text(&o));
    assert_eq!(std::fs::read_to_string(h.join(".codex/config.toml")).unwrap(), before);
    assert_eq!(codex.matches("[mcp_servers.dirscape]").count(), 1);
}

#[test]
fn mcp_lists_read_only_disk_tools_and_never_a_destructive_one() {
    let e = Env::new();
    let mut m = Mcp::start(&e);
    let _ = m.call(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#);
    let r = m.call(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    let tools: Vec<&str> = r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    for want in ["disks", "disk_health", "raid_status"] {
        assert!(tools.contains(&want), "missing {want}: {tools:?}");
    }
    for t in &tools {
        assert!(!t.contains("format") && !t.contains("partition") && !t.contains("raid_create"), "{t} must not exist");
    }
    // The default text answer is the compact one: no JSON braces.
    let r = m.call(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"raid_status","arguments":{}}}"#);
    let t = r["result"]["content"][0]["text"].as_str().unwrap_or_default();
    assert!(r["result"]["isError"].as_bool().unwrap_or(false) || !t.trim_start().starts_with('{'), "{r}");
    // Paging arguments reach the search tool.
    let args = serde_json::json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": { "name": "top", "arguments": { "path": root_arg(&e), "kind": "files", "limit": 1, "offset": 1, "fields": ["name"] } }
    });
    let r = m.call(&args.to_string());
    let t = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t.starts_with("mid.bin") || t.starts_with("copy.bin"), "second biggest file first: {t:?}");
    assert!(t.contains("--offset 2"), "{t:?}");
}
