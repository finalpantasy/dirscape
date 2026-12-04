//! `ds mcp`: a Model Context Protocol server on stdio (JSON-RPC 2.0, one message per line).
//!
//! Hand-rolled instead of an SDK: the surface is four methods (`initialize`, `ping`,
//! `tools/list`, `tools/call`) and it keeps the dependency tree small.
//!
//! Read tools answer in the same token-lean text as `--agent` (or JSON with `format:"json"`).
//! Write tools (`trash_delete`, `relocate`) exist only when `[mcp] allow_writes = true` is set in
//! the config file; each returns a preview and a confirmation token first, and only a second call
//! carrying that token acts. Disks are exposed read-only (`disks`, `disk_health`, `raid_status`);
//! changing a disk is never possible here, with or without `allow_writes`.

use crate::cli::Global;
use crate::conn::{Scope, Session, abs, abs_str};
use crate::err::{CliError, CliResult};
use crate::diskfmt;
use crate::render::{self, Fmt};
use crate::{fmt, when};
use dirscape_core::CancelToken;
use dirscape_proto::*;
use dirscape_svc::config::Config;
use dirscape_sys::dirs::DataDirs;
use dirscape_tools::confirm::{ActionHash, ActionHasher, Confirmations};
use dirscape_tools::{ActionSource, delete, organize as torganize, relocate as trelocate};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

pub fn run(g: &Global) -> CliResult<()> {
    let mut g = g.clone();
    g.quiet = true;
    let allow_writes = DataDirs::discover()
        .ok()
        .map(|d| Config::load(&d.config_file()).0.mcp.allow_writes)
        .unwrap_or(false);
    let mut server = McpServer::new(g, allow_writes);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = server.handle_line(&line) {
            let mut o = stdout.lock();
            if writeln!(o, "{reply}").and_then(|_| o.flush()).is_err() {
                break; // the client went away
            }
        }
    }
    Ok(())
}

/// What a confirmation token was issued for. Everything that defines the action, and what it
/// would affect, is in the hash stored with the token.
enum Pending {
    Trash,
    Relocate,
    Organize,
}

/// Hash of a `move_files` batch as previewed: every checked move and every skip.
fn organize_hash(plan: &torganize::OrganizePlan) -> ActionHash {
    let mut h = ActionHasher::new("move_files");
    h.num(plan.moves.len() as u64);
    for m in &plan.moves {
        h.str(&m.from).str(&m.to).flag(m.is_dir).num(m.bytes);
    }
    for k in &plan.skipped {
        h.str(&k.path).str(&k.reason);
    }
    h.finish()
}

/// Hash of a `trash_delete` as previewed: the paths and what the preview found there.
fn trash_hash(paths: &[PathBuf], pv: &delete::DeletePreview) -> ActionHash {
    let mut h = ActionHasher::new("trash_delete");
    h.num(paths.len() as u64);
    for p in paths {
        h.str(&p.to_string_lossy());
    }
    h.num(pv.files).num(pv.dirs).num(pv.total_bytes);
    for p in &pv.paths {
        h.str(p);
    }
    for r in &pv.refused {
        h.str(&r.path).str(&r.reason);
    }
    h.finish()
}

/// Hash of a `relocate` as previewed: both ends, the link choice and the size of the job.
fn relocate_hash(plan: &trelocate::RelocatePlan, leave_link: bool) -> ActionHash {
    let mut h = ActionHasher::new("relocate");
    h.str(&plan.from.to_string_lossy()).str(&plan.to.to_string_lossy()).flag(leave_link);
    h.num(plan.files).num(plan.bytes);
    h.finish()
}

pub struct McpServer {
    g: Global,
    allow_writes: bool,
    session: Option<Session>,
    /// Previews waiting for their confirmation (random single-use tokens, five minutes, bound
    /// to a hash of the previewed action).
    pending: Confirmations<Pending>,
}

fn rpc_ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_err(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn text_result(text: String, is_error: bool) -> Value {
    let mut v = json!({"content": [{"type": "text", "text": text}]});
    if is_error {
        v["isError"] = json!(true);
    }
    v
}

fn abs_of(p: &str) -> PathBuf {
    abs(Path::new(p))
}

impl McpServer {
    pub fn new(g: Global, allow_writes: bool) -> McpServer {
        McpServer { g, allow_writes, session: None, pending: Confirmations::new() }
    }

    /// One input line in, at most one output line out.
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(rpc_err(&Value::Null, -32700, &format!("parse error: {e}")).to_string()),
        };
        if let Value::Array(items) = msg {
            let replies: Vec<Value> = items.iter().filter_map(|m| self.handle(m)).collect();
            return if replies.is_empty() { None } else { Some(Value::Array(replies).to_string()) };
        }
        self.handle(&msg).map(|v| v.to_string())
    }

    pub fn handle(&mut self, msg: &Value) -> Option<Value> {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();
        let Some(method) = method else {
            // A response to something we never sent, or junk.
            return id.map(|id| rpc_err(&id, -32600, "invalid request: no method"));
        };
        let id = id?; // no id: a notification (initialized, cancelled, ...), never answered
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => rpc_ok(&id, self.initialize(&params)),
            "ping" => rpc_ok(&id, json!({})),
            "tools/list" => rpc_ok(&id, json!({"tools": self.tool_list()})),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                if name.is_empty() {
                    return Some(rpc_err(&id, -32602, "tools/call needs a tool name"));
                }
                match self.call_tool(name, &args) {
                    Ok(text) => rpc_ok(&id, text_result(text, false)),
                    Err(ToolFail::Unknown) => rpc_err(&id, -32602, &format!("unknown tool: {name}")),
                    Err(ToolFail::Failed(m)) => rpc_ok(&id, text_result(m, true)),
                }
            }
            other => rpc_err(&id, -32601, &format!("method not found: {other}")),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
        let version = if SUPPORTED_VERSIONS.contains(&asked) { asked } else { SUPPORTED_VERSIONS[0] };
        let mut instructions = String::from(
            "Dirscape answers file and space questions from an index, much cheaper than listing or \
             walking folders. Use search for files by name, type, size or date (query syntax: \
             `ext:rs size:>1mb modified:<7d in:<dir> !node_modules`), top for the biggest files and \
             folders, diff for what grew since a date, dupes for duplicates, cleanup_findings for \
             reclaimable build output and caches, disks, disk_health and raid_status for the \
             machine's drives (read only). Results are short tab-separated lines ending in a \
             footer that names the next offset; use limit, offset and fields to page and trim, \
             or format:\"json\" for structured output.",
        );
        if self.allow_writes {
            instructions.push_str(
                " trash_delete, relocate and move_files change files: they return a preview and a token; \
                 call again with confirm set to the token to act. Deletes go to the trash; every action can be undone \
                 with `ds undo`. To tidy a folder, call organize_suggest, adjust the moves, then pass them to move_files.",
            );
        }
        json!({
            "protocolVersion": version,
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "dirscape", "version": env!("CARGO_PKG_VERSION")},
            "instructions": instructions,
        })
    }

    #[cfg(test)]
    pub fn tool_names(&self) -> Vec<String> {
        self.tool_list().iter().filter_map(|t| t["name"].as_str().map(str::to_string)).collect()
    }

    fn tool_list(&self) -> Vec<Value> {
        let fmt_prop = json!({"type": "string", "enum": ["text", "json"], "description": "text (default, short tab-separated lines) or json"});
        let path_prop = |d: &str| json!({"type": "string", "description": d});
        let fields_prop = json!({"type": "array", "items": {"type": "string"}, "description": "columns to show, in order (default: the view's own)"});
        let offset_prop = json!({"type": "integer", "minimum": 0, "description": "skip this many rows (the footer says the next offset)"});
        let ro = json!({"readOnlyHint": true, "openWorldHint": false});
        let mut tools = vec![
            json!({
                "name": "search",
                "description": "Find files and folders by name, extension, size, date or location. Query examples: `report ext:pdf`, `size:>100mb`, `modified:<7d ext:rs in:C:\\dev`, `*.log !path:node_modules`. Returns path, size, modified per line.",
                "inputSchema": {"type": "object", "properties": {
                    "query": {"type": "string", "description": "Dirscape query"},
                    "path": path_prop("Only below this folder"),
                    "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "default 20"},
                    "offset": offset_prop,
                    "fields": fields_prop,
                    "sort": {"type": "string", "enum": ["relevance", "name", "path", "size", "allocated", "modified", "created"]},
                    "files_only": {"type": "boolean"},
                    "format": fmt_prop,
                }, "required": ["query"]},
                "annotations": ro,
            }),
            json!({
                "name": "top",
                "description": "Largest files and folders under a path (or everywhere). Size is on-disk unless logical is true.",
                "inputSchema": {"type": "object", "properties": {
                    "path": path_prop("Folder to look in"),
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "default 20"},
                    "offset": offset_prop,
                    "fields": fields_prop,
                    "kind": {"type": "string", "enum": ["both", "files", "dirs"]},
                    "logical": {"type": "boolean", "description": "rank by apparent size"},
                    "format": fmt_prop,
                }},
                "annotations": ro,
            }),
            json!({
                "name": "diff",
                "description": "Which folders grew, shrank, appeared or vanished since a point in time (from history snapshots; with none old enough, an estimate from file times, marked estimated).",
                "inputSchema": {"type": "object", "properties": {
                    "since": {"type": "string", "description": "7d, 12h, 2w, 3mo, 2025-01-31, yesterday"},
                    "until": {"type": "string"},
                    "path": path_prop("Only below this folder"),
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "default 20"},
                    "logical": {"type": "boolean"},
                    "offset": offset_prop,
                    "fields": fields_prop,
                    "format": fmt_prop,
                }, "required": ["since"]},
                "annotations": ro,
            }),
            json!({
                "name": "dupes",
                "description": "Duplicate files (same content), biggest waste first. Reads file contents, so it can take a while on big folders.",
                "inputSchema": {"type": "object", "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "Folders to look in"},
                    "min_size": {"type": "string", "description": "default 1mb"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "default 20 groups"},
                    "keep": {"type": "string", "description": "newest, oldest, shortest, or a folder path"},
                    "offset": offset_prop,
                    "format": fmt_prop,
                }},
                "annotations": ro,
            }),
            json!({
                "name": "cleanup_findings",
                "description": "Reclaimable data (build output, caches, old installers) with a safety level and what deleting costs. Report-only findings are never removable.",
                "inputSchema": {"type": "object", "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "min_size": {"type": "string", "description": "default 10mb"},
                    "max_safety": {"type": "string", "enum": ["safe", "rebuildable", "review"]},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "default 20"},
                    "offset": offset_prop,
                    "fields": fields_prop,
                    "format": fmt_prop,
                }},
                "annotations": ro,
            }),
            json!({
                "name": "live_feed_snapshot",
                "description": "What is being written right now: listens for a few seconds and returns the busiest paths (bytes, events, process when the platform can tell).",
                "inputSchema": {"type": "object", "properties": {
                    "path": path_prop("Only below this folder"),
                    "seconds": {"type": "integer", "minimum": 1, "maximum": 30, "description": "default 3"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "default 20"},
                    "format": fmt_prop,
                }},
                "annotations": ro,
            }),
            json!({
                "name": "disks",
                "description": "Physical disks and what is on them: model, size, bus, partition style, role (system, boot) and mounted volumes. Read-only; changing disks is only possible from the `ds disk` command by a person.",
                "inputSchema": {"type": "object", "properties": {
                    "id": {"type": "string", "description": "one disk (number, name or serial) for the detail view"},
                    "format": fmt_prop,
                }},
                "annotations": ro,
            }),
            json!({
                "name": "disk_health",
                "description": "SMART and health status per disk (status, temperature, wear, power-on hours, reallocated sectors). Read-only.",
                "inputSchema": {"type": "object", "properties": {
                    "id": {"type": "string", "description": "limit to one disk (number, name or serial)"},
                    "format": fmt_prop,
                }},
                "annotations": ro,
            }),
            json!({
                "name": "raid_status",
                "description": "Software RAID, mirrors and storage pools: level, state, members, rebuild progress. Read-only.",
                "inputSchema": {"type": "object", "properties": {
                    "format": fmt_prop,
                }},
                "annotations": ro,
            }),
            json!({
                "name": "organize_suggest",
                "description": "Propose moves that sort the files directly inside a folder into subfolders: by type (Images, Documents, Archives, Installers, ...), ext, year or month. Changes nothing. Returns the moves as `from<TAB>to` lines and as a JSON list you can edit and pass to move_files.",
                "inputSchema": {"type": "object", "properties": {
                    "dir": {"type": "string", "description": "folder to sort"},
                    "by": {"type": "string", "enum": ["type", "ext", "year", "month"]},
                    "into": {"type": "string", "description": "put the subfolders here instead of inside dir"},
                    "format": fmt_prop,
                }, "required": ["dir", "by"]},
                "annotations": ro,
            }),
        ];
        if self.allow_writes {
            tools.push(json!({
                "name": "move_files",
                "description": "Move or rename files and folders in one batch on the same drive (instant renames; missing folders are created). Each move gives the full new path. Call without confirm for a checked preview and a token; call again with the same moves and confirm=<token> to do it. The batch is one action: `ds undo <id>` puts everything back.",
                "inputSchema": {"type": "object", "properties": {
                    "moves": {"type": "array", "items": {"type": "object", "properties": {
                        "from": {"type": "string"},
                        "to": {"type": "string", "description": "full new path, not the folder it goes into"},
                    }, "required": ["from", "to"]}},
                    "confirm": {"type": "string", "description": "token from the preview"},
                }, "required": ["moves"]},
                "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false},
            }));
            tools.push(json!({
                "name": "trash_delete",
                "description": "Move files or folders to the trash (undoable with `ds undo`). Call without confirm to get a preview and a token; call again with the same paths and confirm=<token> to do it.",
                "inputSchema": {"type": "object", "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "confirm": {"type": "string", "description": "token from the preview"},
                }, "required": ["paths"]},
                "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false},
            }));
            tools.push(json!({
                "name": "relocate",
                "description": "Move a folder to another drive, leaving a link at the old path, verified by hash, undoable. Call without confirm for a preview and a token; call again with confirm=<token> to do it.",
                "inputSchema": {"type": "object", "properties": {
                    "from": {"type": "string"},
                    "to": {"type": "string", "description": "new full path of the folder"},
                    "leave_link": {"type": "boolean", "description": "default true"},
                    "confirm": {"type": "string"},
                }, "required": ["from", "to"]},
                "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false},
            }));
        }
        tools
    }

    fn session(&mut self, extra_paths: &[PathBuf]) -> Result<&mut Session, String> {
        if self.session.is_none() {
            let scope = Scope::new(extra_paths.to_vec()).follow();
            let s = Session::open(&self.g, scope).map_err(|e| e.message())?;
            self.session = Some(s);
        }
        Ok(self.session.as_mut().expect("just set"))
    }

    fn call_tool(&mut self, name: &str, args: &Value) -> Result<String, ToolFail> {
        let r = match name {
            "search" => self.t_search(args),
            "top" => self.t_top(args),
            "diff" => self.t_diff(args),
            "dupes" => self.t_dupes(args),
            "cleanup_findings" => self.t_cleanup(args),
            "live_feed_snapshot" => self.t_live(args),
            "disks" => self.t_disks(args),
            "disk_health" => self.t_disk_health(args),
            "raid_status" => self.t_raid(args),
            "organize_suggest" => self.t_organize_suggest(args),
            "trash_delete" if self.allow_writes => self.t_trash(args),
            "relocate" if self.allow_writes => self.t_relocate(args),
            "move_files" if self.allow_writes => self.t_move_files(args),
            "trash_delete" | "relocate" | "move_files" => {
                return Err(ToolFail::Failed(
                    "write tools are disabled: set `allow_writes = true` under [mcp] in the Dirscape config file to enable them".into(),
                ));
            }
            _ => return Err(ToolFail::Unknown),
        };
        r.map_err(ToolFail::Failed)
    }

    /// Output options from the tool arguments: `fields` (checked against the view's columns)
    /// and `offset`. The row limit is set by each tool.
    fn fmt(&self, a: &Value, base: Option<PathBuf>, logical: bool, columns: &[&str]) -> Result<Fmt, String> {
        let fields: Vec<String> = opt_str_list(a, "fields")?
            .iter()
            .flat_map(|f| f.split(',').map(|x| x.trim().to_string()).collect::<Vec<_>>())
            .filter(|f| !f.is_empty())
            .collect();
        render::check_fields(columns, &fields)?;
        let offset = opt_usize(a, "offset", 0, usize::MAX)?;
        Ok(Fmt {
            by: if logical { SizeBasis::Logical } else { SizeBasis::Allocated },
            fields,
            base,
            page: render::Page { offset, ..render::Page::default() },
        })
    }

    fn t_search(&mut self, a: &Value) -> Result<String, String> {
        let mut query = req_str(a, "query")?;
        let path = opt_str(a, "path").map(|p| abs_of(&p));
        if let Some(p) = &path {
            let t = p.to_string_lossy();
            if t.contains('"') {
                return Err("path contains a double quote; put in:... in the query instead".into());
            }
            query = format!("{query} in:\"{t}\"");
        }
        let mut req = SearchRequest::new(query.clone());
        req.limit = opt_usize(a, "limit", 20, 1000)?;
        req.offset = opt_usize(a, "offset", 0, usize::MAX)?;
        req.include_dirs = !opt_bool(a, "files_only");
        req.sort = match opt_str(a, "sort").as_deref() {
            None | Some("relevance") => SortDto::Relevance,
            Some("name") => SortDto::Name,
            Some("path") => SortDto::Path,
            Some("size") => SortDto::Size,
            Some("allocated") => SortDto::Allocated,
            Some("modified") => SortDto::Modified,
            Some("created") => SortDto::Created,
            Some(o) => return Err(format!("unknown sort '{o}'")),
        };
        let offset = req.offset;
        let json_out = wants_json(a);
        let mut f = self.fmt(a, path.clone(), false, render::NODE_FIELDS)?;
        f.page.limit = req.limit;
        let scope: Vec<PathBuf> = path.into_iter().collect();
        let s = self.session(&scope)?;
        let resp = s
            .call(|c| c.search(req.clone()))
            .map_err(|e| crate::cmd::with_query(e, &query).message())?;
        Ok(if json_out { to_json(&resp) } else { render::search_agent(&resp, offset, &f) })
    }

    fn t_top(&mut self, a: &Value) -> Result<String, String> {
        let path = opt_str(a, "path").map(|p| abs_of(&p));
        let kind = match opt_str(a, "kind").as_deref() {
            None | Some("both") => TopKind::Both,
            Some("files") => TopKind::Files,
            Some("dirs") => TopKind::Dirs,
            Some(o) => return Err(format!("unknown kind '{o}'")),
        };
        let logical = opt_bool(a, "logical");
        let limit = opt_usize(a, "limit", 20, 500)?;
        let mut f = self.fmt(a, path.clone(), logical, render::NODE_FIELDS)?;
        let req = TopRequest {
            path: path.as_ref().map(|p| abs_str(p)),
            count: render::fetch_count(f.page.offset, limit),
            by: if logical { SizeBasis::Logical } else { SizeBasis::Allocated },
            kind,
        };
        let json_out = wants_json(a);
        let scope: Vec<PathBuf> = path.into_iter().collect();
        let s = self.session(&scope)?;
        let mut resp = s.call(|c| c.top(req.clone())).map_err(|e| e.message())?;
        let more = render::page_vec(&mut resp.items, f.page.offset, limit);
        f.page = render::Page { offset: f.page.offset, limit, more, total: None };
        Ok(if json_out { to_json(&resp) } else { render::top_agent(&resp, &f) })
    }

    fn t_diff(&mut self, a: &Value) -> Result<String, String> {
        let since = when::parse_when(&req_str(a, "since")?)?;
        let until = match opt_str(a, "until") {
            Some(u) => when::parse_when(&u)?,
            None => TimePoint::Now,
        };
        let path = opt_str(a, "path").map(|p| abs_of(&p));
        let logical = opt_bool(a, "logical");
        let by = if logical { SizeBasis::Logical } else { SizeBasis::Allocated };
        let limit = opt_usize(a, "limit", 20, 500)?;
        let mut f = self.fmt(a, path.clone(), logical, render::DIFF_FIELDS)?;
        let req = DiffRequest {
            since,
            until,
            path: path.as_ref().map(|p| abs_str(p)),
            limit: render::fetch_count(f.page.offset, limit),
            by,
        };
        let json_out = wants_json(a);
        let scope: Vec<PathBuf> = path.into_iter().collect();
        let s = self.session(&scope)?;
        let mut resp = s.call(|c| c.diff(req.clone())).map_err(|e| e.message())?;
        let truncated = resp.truncated;
        let more = render::page_vec(&mut resp.entries, f.page.offset, limit) | truncated;
        f.page = render::Page { offset: f.page.offset, limit, more, total: None };
        resp.truncated = more;
        Ok(if json_out { to_json(&resp) } else { render::diff_agent(&resp, by, &f) })
    }

    fn t_dupes(&mut self, a: &Value) -> Result<String, String> {
        let paths: Vec<PathBuf> = opt_str_list(a, "paths")?.iter().map(|p| abs_of(p)).collect();
        let min_size = match opt_str(a, "min_size") {
            Some(s) => fmt::parse_size(&s)?,
            None => 1 << 20,
        };
        let limit = opt_usize(a, "limit", 20, 200)?;
        let mut f = self.fmt(a, if paths.len() == 1 { paths.first().cloned() } else { None }, false, &[])?;
        let req = DupesRequest {
            paths: paths.iter().map(|p| abs_str(p)).collect(),
            min_size,
            max_groups: render::fetch_count(f.page.offset, limit),
            keep: opt_str(a, "keep").as_deref().map(crate::cmd::parse_keep),
        };
        let json_out = wants_json(a);
        let s = self.session(&paths)?;
        let mut resp = s.call_or_local(|c| c.dupes(req.clone(), &mut |_| {})).map_err(|e| e.message())?;
        let more = render::page_vec(&mut resp.groups, f.page.offset, limit);
        f.page = render::Page { offset: f.page.offset, limit, more, total: None };
        Ok(if json_out { to_json(&resp) } else { render::dupes_agent(&resp, &f) })
    }

    fn t_cleanup(&mut self, a: &Value) -> Result<String, String> {
        let paths: Vec<PathBuf> = opt_str_list(a, "paths")?.iter().map(|p| abs_of(p)).collect();
        let min_bytes = match opt_str(a, "min_size") {
            Some(s) => fmt::parse_size(&s)?,
            None => 10 << 20,
        };
        let max_safety = match opt_str(a, "max_safety").as_deref() {
            None => None,
            Some("safe") => Some(Safety::Safe),
            Some("rebuildable") => Some(Safety::Rebuildable),
            Some("review") => Some(Safety::Review),
            Some(o) => return Err(format!("unknown max_safety '{o}'")),
        };
        let limit = opt_usize(a, "limit", 20, 200)?;
        let req = CleanupRequest {
            paths: paths.iter().map(|p| abs_str(p)).collect(),
            min_bytes,
            max_safety,
            detectors: vec![],
        };
        let json_out = wants_json(a);
        let mut f = self.fmt(a, if paths.len() == 1 { paths.first().cloned() } else { None }, false, render::CLEAN_FIELDS)?;
        let s = self.session(&paths)?;
        let mut resp = s.call(|c| c.cleanup(req.clone())).map_err(|e| e.message())?;
        let found = resp.findings.len() as u64;
        let more = render::page_vec(&mut resp.findings, f.page.offset, limit);
        f.page = render::Page { offset: f.page.offset, limit, more, total: Some(found) };
        Ok(if json_out { to_json(&resp) } else { render::clean_agent(&resp, &f) })
    }

    fn t_live(&mut self, a: &Value) -> Result<String, String> {
        let path = opt_str(a, "path").map(|p| abs_of(&p));
        let seconds = opt_usize(a, "seconds", 3, 30)?.max(1) as u64;
        let limit = opt_usize(a, "limit", 20, 200)?;
        let json_out = wants_json(a);
        let filter = LiveFilter { path_prefix: path.as_ref().map(|p| abs_str(p)), min_bytes_per_sec: 0 };
        let base = path.clone();
        let scope: Vec<PathBuf> = path.into_iter().collect();
        let s = self.session(&scope)?;
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut by_path: BTreeMap<String, Agg> = BTreeMap::new();
        let mut events = 0u64;
        let r = s.client().call(Request::LiveFeedSubscribe { filter }, &mut |ev| {
            if let Event::Write(w) = ev {
                events += 1;
                let e = by_path.entry(w.path.clone()).or_default();
                e.events += 1;
                e.bytes += w.bytes;
                e.rate = e.rate.max(w.bytes_per_sec);
                if w.process.is_some() {
                    e.process = w.process.clone();
                }
            }
            if Instant::now() >= deadline { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        });
        match r {
            Ok(_) => {}
            Err(ClientError::Server(e)) if e.code == ErrorCode::Cancelled => {}
            Err(e) => return Err(CliError::from(e).message()),
        }
        let mut rows: Vec<(String, Agg)> = by_path.into_iter().collect();
        rows.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then(b.1.events.cmp(&a.1.events)));
        let total_paths = rows.len();
        rows.truncate(limit);
        if json_out {
            let items: Vec<Value> = rows
                .iter()
                .map(|(p, a)| json!({"path": p, "events": a.events, "bytes": a.bytes, "max_bytes_per_sec": a.rate, "process": a.process}))
                .collect();
            return Ok(json!({"seconds": seconds, "events": events, "paths": total_paths, "items": items}).to_string());
        }
        let mut out = String::new();
        for (p, a) in &rows {
            out.push_str(&format!(
                "{}\t{} events\t{}\t{}\n",
                fmt::tsv(&fmt::relative_to(p, base.as_deref())),
                a.events,
                fmt::size(a.bytes, true),
                a.process.clone().unwrap_or_default()
            ));
        }
        out.push_str(&format!("{events} events across {total_paths} paths in {seconds}s\n"));
        Ok(out)
    }

    // ---- disk tools (read only) ------------------------------------------------------
    //
    // These use the read traits of dirscape-disk and nothing else. The disk changing code
    // (`DiskManager`) is not reachable from this file, and no tool name here can run it.

    fn t_disks(&mut self, a: &Value) -> Result<String, String> {
        let reader = dirscape_disk::system::reader();
        let lay = reader.layout().map_err(|e| e.to_string())?;
        let json_out = wants_json(a);
        if let Some(id) = opt_str(a, "id") {
            let disk = lay
                .disk(&id)
                .cloned()
                .ok_or_else(|| format!("no disk with id '{id}'; call disks without id to list them"))?;
            let volumes = lay.volumes_on_disk(&id).cloned().collect();
            let health = diskfmt::health_row(reader.as_ref(), &id);
            let d = diskfmt::DiskDetail { disk, volumes, health };
            return Ok(if json_out { to_json(&d) } else { diskfmt::detail_agent(&d) });
        }
        if json_out {
            return Ok(to_json(&lay));
        }
        let mut f = Fmt::default();
        f.page.total = Some(lay.disks.len() as u64);
        Ok(diskfmt::disks_agent(&lay, &f))
    }

    fn t_disk_health(&mut self, a: &Value) -> Result<String, String> {
        let reader = dirscape_disk::system::reader();
        let lay = reader.layout().map_err(|e| e.to_string())?;
        let ids: Vec<String> = match opt_str(a, "id") {
            Some(id) => {
                if lay.disk(&id).is_none() {
                    return Err(format!("no disk with id '{id}'; call disks to list them"));
                }
                vec![id]
            }
            None => lay.disks.iter().map(|d| d.id.clone()).collect(),
        };
        let rows: Vec<diskfmt::HealthRow> = ids.iter().map(|id| diskfmt::health_row(reader.as_ref(), id)).collect();
        if wants_json(a) {
            return Ok(json!({"health": rows}).to_string());
        }
        let mut f = Fmt::default();
        f.page.total = Some(rows.len() as u64);
        Ok(diskfmt::health_agent(&rows, &f))
    }

    fn t_raid(&mut self, a: &Value) -> Result<String, String> {
        let reader = dirscape_disk::system::reader();
        let sets = reader.raid_sets().map_err(|e| e.to_string())?;
        if wants_json(a) {
            return Ok(json!({"raid_sets": sets}).to_string());
        }
        let mut f = Fmt::default();
        f.page.total = Some(sets.len() as u64);
        Ok(diskfmt::raid_agent(&sets, &f))
    }

    // ---- write tools -----------------------------------------------------------------

    fn new_token(&mut self, hash: ActionHash, p: Pending) -> Result<String, String> {
        self.pending.issue(hash, p).map_err(|e| e.to_string())
    }

    fn t_trash(&mut self, a: &Value) -> Result<String, String> {
        let paths: Vec<PathBuf> = opt_str_list(a, "paths")?.iter().map(|p| abs_of(p)).collect();
        if paths.is_empty() {
            return Err("paths is empty".into());
        }
        match opt_str(a, "confirm") {
            None => {
                let pv = delete::preview_delete(&paths).map_err(|e| e.to_string())?;
                let mut out = format!(
                    "preview: {} files and {} folders, {} would move to the trash\n",
                    pv.files,
                    pv.dirs,
                    fmt::size(pv.total_bytes, true)
                );
                for p in &pv.paths {
                    out.push_str(&format!("  {p}\n"));
                }
                for w in &pv.warnings {
                    out.push_str(&format!("warning: {w}\n"));
                }
                for r in &pv.refused {
                    out.push_str(&format!("refused {}: {}\n", r.path, r.reason));
                }
                if pv.paths.is_empty() {
                    out.push_str("nothing can be deleted from this list; no token issued\n");
                    return Ok(out);
                }
                let token = self.new_token(trash_hash(&paths, &pv), Pending::Trash)?;
                out.push_str(&format!(
                    "To proceed call trash_delete again with the same paths and confirm=\"{token}\"\n"
                ));
                Ok(out)
            }
            Some(token) => {
                // The token is spent here whatever happens next. It must be the one issued for
                // exactly these paths, and they must still look as they did in the preview.
                self.pending.redeem_with(&token, |_| {
                    delete::preview_delete(&paths).map(|pv| trash_hash(&paths, &pv)).map_err(|e| e.to_string())
                })?;
                let log = crate::cmd::dir_log().map_err(|e| e.message())?;
                let o = delete::trash_paths(&paths, &log, ActionSource::Mcp).map_err(|e| e.to_string())?;
                let mut out = format!(
                    "moved {} item(s), {} to the trash; undo with: ds undo {}\n",
                    o.deleted,
                    fmt::size(o.bytes, true),
                    o.action_id
                );
                for s in &o.skipped {
                    out.push_str(&format!("skipped {}: {}\n", s.path, s.reason));
                }
                Ok(out)
            }
        }
    }

    fn t_organize_suggest(&mut self, a: &Value) -> Result<String, String> {
        let dir = abs_of(&req_str(a, "dir")?);
        let rule: torganize::SortRule = req_str(a, "by")?.parse()?;
        let into = opt_str(a, "into").map(|p| abs_of(&p));
        let moves = torganize::suggest(&dir, rule, into.as_deref()).map_err(|e| e.to_string())?;
        let plan = torganize::plan_moves(&moves);
        if wants_json(a) {
            return Ok(to_json(&plan));
        }
        let mut out = crate::cmd::tools::organize_preview(&plan, Some(&dir), true);
        let list: Vec<Value> = plan.moves.iter().map(|m| json!({"from": m.from, "to": m.to})).collect();
        out.push_str(&format!("moves for move_files: {}\n", Value::Array(list)));
        Ok(out)
    }

    fn t_move_files(&mut self, a: &Value) -> Result<String, String> {
        let raw = a.get("moves").ok_or("missing required argument 'moves' (a list of {from, to})")?;
        let moves = crate::cmd::tools::parse_moves(&raw.to_string())?;
        match opt_str(a, "confirm") {
            None => {
                let plan = torganize::plan_moves(&moves);
                let mut out = format!("preview:\n{}", crate::cmd::tools::organize_preview(&plan, None, true));
                if plan.moves.is_empty() {
                    out.push_str("nothing can be moved; no token issued\n");
                    return Ok(out);
                }
                let token = self.new_token(organize_hash(&plan), Pending::Organize)?;
                out.push_str(&format!(
                    "To proceed call move_files again with the same moves and confirm=\"{token}\"\n"
                ));
                Ok(out)
            }
            Some(token) => {
                let mut fresh = None;
                self.pending.redeem_with(&token, |_| {
                    let plan = torganize::plan_moves(&moves);
                    let h = organize_hash(&plan);
                    fresh = Some(plan);
                    Ok(h)
                })?;
                let plan = fresh.ok_or_else(|| "internal error: no plan".to_string())?;
                let log = crate::cmd::dir_log().map_err(|e| e.message())?;
                let rec = torganize::execute_plan(&plan, &log, ActionSource::Mcp).map_err(|e| e.to_string())?;
                let moved = match &rec.kind {
                    dirscape_tools::actionlog::ActionKind::Organize { moves, .. } => moves.len(),
                    _ => 0,
                };
                let mut out = String::new();
                for k in rec.skipped.iter().skip(plan.skipped.len()) {
                    out.push_str(&format!("skipped\t{}\t{}\n", k.path, k.reason));
                }
                out.push_str(&format!("moved {moved} item(s); undo with: ds undo {}\n", rec.id));
                Ok(out)
            }
        }
    }

    fn t_relocate(&mut self, a: &Value) -> Result<String, String> {
        let from = abs_of(&req_str(a, "from")?);
        let to = abs_of(&req_str(a, "to")?);
        let leave_link = a.get("leave_link").and_then(Value::as_bool).unwrap_or(true);
        let opts = trelocate::RelocateOptions { leave_link, verify_hash: true, remove_source: true };
        match opt_str(a, "confirm") {
            None => {
                let plan = trelocate::plan_relocate(&from, &to, &opts).map_err(|e| e.to_string())?;
                let mut out = format!(
                    "preview: move {} -> {}: {} files, {}, {} free at the destination\n",
                    plan.from.display(),
                    plan.to.display(),
                    plan.files,
                    fmt::size(plan.bytes, true),
                    fmt::size(plan.dest_free, true)
                );
                for w in &plan.warnings {
                    out.push_str(&format!("warning: {w}\n"));
                }
                if !plan.blockers.is_empty() {
                    for b in &plan.blockers {
                        out.push_str(&format!("blocked: {b}\n"));
                    }
                    out.push_str("cannot run; no token issued\n");
                    return Ok(out);
                }
                let token = self.new_token(relocate_hash(&plan, leave_link), Pending::Relocate)?;
                out.push_str(&format!(
                    "To proceed call relocate again with the same arguments and confirm=\"{token}\"\n"
                ));
                Ok(out)
            }
            Some(token) => {
                let mut fresh = None;
                self.pending.redeem_with(&token, |_| {
                    let plan = trelocate::plan_relocate(&from, &to, &opts).map_err(|e| e.to_string())?;
                    let h = relocate_hash(&plan, leave_link);
                    fresh = Some(plan);
                    Ok(h)
                })?;
                let plan = fresh.ok_or_else(|| "internal error: no plan".to_string())?;
                let log = crate::cmd::dir_log().map_err(|e| e.message())?;
                let o = trelocate::execute_relocate(
                    &plan,
                    &opts,
                    &log,
                    ActionSource::Mcp,
                    &CancelToken::new(),
                    &mut |_, _| {},
                )
                .map_err(|e| e.to_string())?;
                Ok(format!(
                    "copied {} files ({}), verified: {}, original {}; undo with: ds undo {}\n",
                    o.files_copied,
                    fmt::size(o.bytes_copied, true),
                    o.verified,
                    if o.source_removed { "moved to the trash" } else { "left in place" },
                    o.action_id
                ))
            }
        }
    }
}

enum ToolFail {
    Unknown,
    Failed(String),
}

#[derive(Default)]
struct Agg {
    events: u64,
    bytes: u64,
    rate: f64,
    process: Option<String>,
}

fn to_json<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
}

fn wants_json(a: &Value) -> bool {
    a.get("format").and_then(Value::as_str) == Some("json")
}

fn req_str(a: &Value, k: &str) -> Result<String, String> {
    match a.get(k) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(format!("missing required argument '{k}' (a non-empty string)")),
    }
}

fn opt_str(a: &Value, k: &str) -> Option<String> {
    a.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn opt_bool(a: &Value, k: &str) -> bool {
    a.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn opt_usize(a: &Value, k: &str, default: usize, max: usize) -> Result<usize, String> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => match v.as_u64() {
            Some(n) => Ok((n as usize).min(max)),
            None => Err(format!("argument '{k}' must be a non-negative integer")),
        },
    }
}

fn opt_str_list(a: &Value, k: &str) -> Result<Vec<String>, String> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| i.as_str().map(str::to_string).ok_or_else(|| format!("'{k}' must be a list of strings")))
            .collect(),
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        _ => Err(format!("'{k}' must be a list of strings")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(writes: bool) -> McpServer {
        McpServer::new(Global { quiet: true, no_service: true, ..Default::default() }, writes)
    }

    fn call(s: &mut McpServer, line: &str) -> Value {
        serde_json::from_str(&s.handle_line(line).expect("a reply")).unwrap()
    }

    #[test]
    fn initialize_negotiates_the_version() {
        let mut s = server(false);
        let r = call(
            &mut s,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        );
        assert_eq!(r["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(r["result"]["serverInfo"]["name"], "dirscape");
        let r = call(&mut s, r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#);
        assert_eq!(r["result"]["protocolVersion"], SUPPORTED_VERSIONS[0]);
    }

    #[test]
    fn notifications_get_no_reply_and_junk_gets_an_error() {
        let mut s = server(false);
        assert!(s.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        let r = call(&mut s, "not json");
        assert_eq!(r["error"]["code"], -32700);
        let r = call(&mut s, r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#);
        assert_eq!(r["error"]["code"], -32601);
        assert_eq!(call(&mut s, r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#)["result"], json!({}));
    }

    #[test]
    fn write_tools_exist_only_when_enabled() {
        let off = server(false).tool_names();
        assert_eq!(
            off,
            ["search", "top", "diff", "dupes", "cleanup_findings", "live_feed_snapshot", "disks", "disk_health", "raid_status", "organize_suggest"]
        );
        let on = server(true).tool_names();
        assert!(on.contains(&"trash_delete".to_string()) && on.contains(&"relocate".to_string()));
        assert!(on.contains(&"move_files".to_string()));
        // Calling a disabled write tool explains how to enable it and changes nothing.
        let mut s = server(false);
        let r = call(
            &mut s,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"trash_delete","arguments":{"paths":["/x"]}}}"#,
        );
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("allow_writes"));
    }

    /// Nothing that changes a disk is listed or callable, with writes on or off. Disk tools are
    /// read-only and say so.
    #[test]
    fn disk_tools_are_read_only_and_nothing_destructive_exists() {
        const DESTRUCTIVE: &[&str] = &[
            "disk_partition", "partition", "format", "disk_format", "label", "mount", "unmount", "letter",
            "convert", "raid_create", "raid_add", "raid_replace", "raid_scrub", "disk_confirm", "disk_change",
        ];
        for writes in [false, true] {
            let mut s = server(writes);
            let names = s.tool_names();
            for n in DESTRUCTIVE {
                assert!(!names.iter().any(|x| x == n), "{n} must not be a tool");
                let line = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":n,"arguments":{"confirm":"0000"}}})
                    .to_string();
                assert_eq!(call(&mut s, &line)["error"]["code"], -32602, "{n} must be unknown");
            }
            let r = call(&mut s, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
            for t in r["result"]["tools"].as_array().unwrap() {
                let name = t["name"].as_str().unwrap();
                if matches!(name, "disks" | "disk_health" | "raid_status") {
                    assert_eq!(t["annotations"]["readOnlyHint"], true, "{name}");
                    assert!(t["inputSchema"]["properties"].get("confirm").is_none(), "{name} takes no confirmation");
                }
            }
        }
    }

    #[test]
    fn tool_schemas_are_objects_and_bad_arguments_are_tool_errors() {
        let mut s = server(true);
        let r = call(&mut s, r#"{"jsonrpc":"2.0","id":6,"method":"tools/list"}"#);
        for t in r["result"]["tools"].as_array().unwrap() {
            assert_eq!(t["inputSchema"]["type"], "object", "{t}");
            assert!(t["description"].as_str().unwrap().len() > 20);
        }
        let r = call(&mut s, r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"search","arguments":{}}}"#);
        assert_eq!(r["result"]["isError"], true);
        let r = call(&mut s, r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"bogus","arguments":{}}}"#);
        assert_eq!(r["error"]["code"], -32602);
    }

    #[test]
    fn batches_are_answered_in_one_array() {
        let mut s = server(false);
        let out = s
            .handle_line(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":2,"method":"ping"}]"#)
            .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 2);
    }

    fn tool_text(r: &Value) -> String {
        r["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string()
    }

    fn tool_call(s: &mut McpServer, name: &str, args: Value) -> (bool, String) {
        let line = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}).to_string();
        let r = call(s, &line);
        (r["result"]["isError"] == true, tool_text(&r))
    }

    fn token_in(preview: &str) -> String {
        let at = preview.find("confirm=\"").expect("a token in the preview") + "confirm=\"".len();
        preview[at..].split('"').next().unwrap().to_string()
    }

    fn two_files() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.txt");
        let b = d.path().join("b.txt");
        std::fs::write(&a, b"aaaa").unwrap();
        std::fs::write(&b, b"bbbb").unwrap();
        (d, a, b)
    }

    #[test]
    fn write_tools_are_absent_unless_the_config_enables_them() {
        let mut s = server(false);
        let r = call(&mut s, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        let names: Vec<&str> = r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(!names.contains(&"trash_delete") && !names.contains(&"relocate"), "{names:?}");
        let (err, text) = tool_call(&mut s, "trash_delete", json!({"paths": ["/x"], "confirm": "00000000000000000000000000000000"}));
        assert!(err && text.contains("allow_writes"), "{text}");
        // and the default configuration keeps them off
        assert!(!dirscape_svc::config::Config::default().mcp.allow_writes);
    }

    #[test]
    fn preview_tokens_are_128_random_bits_and_never_repeat() {
        let (_d, a, _b) = two_files();
        let mut s = server(true);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..5 {
            let (err, text) = tool_call(&mut s, "trash_delete", json!({"paths": [a.to_string_lossy()]}));
            assert!(!err, "{text}");
            let t = token_in(&text);
            assert_eq!(t.len(), 32, "{t}");
            assert!(t.bytes().all(|b| b.is_ascii_hexdigit()), "{t}");
            assert!(seen.insert(t), "token repeated");
        }
    }

    #[test]
    fn guessed_and_old_style_tokens_do_nothing() {
        let (_d, a, _b) = two_files();
        let mut s = server(true);
        let (_, text) = tool_call(&mut s, "trash_delete", json!({"paths": [a.to_string_lossy()]}));
        let _real = token_in(&text);
        for guess in ["confirm-1", "confirm-2", "0", "00000000000000000000000000000000"] {
            let (err, msg) = tool_call(&mut s, "trash_delete", json!({"paths": [a.to_string_lossy()], "confirm": guess}));
            assert!(err, "{guess}: {msg}");
        }
        assert!(a.exists());
    }

    #[test]
    fn a_token_for_other_paths_is_refused_and_spent() {
        let (_d, a, b) = two_files();
        let mut s = server(true);
        let (_, text) = tool_call(&mut s, "trash_delete", json!({"paths": [a.to_string_lossy()]}));
        let t = token_in(&text);
        // The preview was for `a`; presenting it for `b` must not act on `b`.
        let (err, msg) = tool_call(&mut s, "trash_delete", json!({"paths": [b.to_string_lossy()], "confirm": t.clone()}));
        assert!(err && msg.contains("differs"), "{msg}");
        assert!(a.exists() && b.exists());
        // It is spent: not even the right paths work with it now.
        let (err, msg) = tool_call(&mut s, "trash_delete", json!({"paths": [a.to_string_lossy()], "confirm": t}));
        assert!(err && msg.contains("unknown"), "{msg}");
        assert!(a.exists());
    }

    #[test]
    fn a_trash_token_is_refused_when_the_files_changed_after_the_preview() {
        let (_d, a, _b) = two_files();
        let mut s = server(true);
        let (_, text) = tool_call(&mut s, "trash_delete", json!({"paths": [a.to_string_lossy()]}));
        let t = token_in(&text);
        // The user (or something else) kept working in the file after the preview was shown.
        std::fs::write(&a, b"aaaa and a lot more that nobody approved").unwrap();
        let (err, msg) = tool_call(&mut s, "trash_delete", json!({"paths": [a.to_string_lossy()], "confirm": t}));
        assert!(err && msg.contains("differs"), "{msg}");
        assert_eq!(std::fs::read(&a).unwrap(), b"aaaa and a lot more that nobody approved", "nothing was trashed");
    }

    #[test]
    fn a_trash_token_cannot_confirm_a_relocate_and_vice_versa() {
        let (d, a, _b) = two_files();
        let mut s = server(true);
        let (_, text) = tool_call(&mut s, "trash_delete", json!({"paths": [a.to_string_lossy()]}));
        let t = token_in(&text);
        let from = d.path().join("src");
        std::fs::create_dir(&from).unwrap();
        std::fs::write(from.join("f"), b"1").unwrap();
        let to = d.path().join("dst");
        let (err, msg) = tool_call(
            &mut s,
            "relocate",
            json!({"from": from.to_string_lossy(), "to": to.to_string_lossy(), "confirm": t}),
        );
        assert!(err, "{msg}");
        assert!(from.join("f").exists() && !to.exists(), "nothing moved");
    }

    #[test]
    fn an_expired_token_is_refused() {
        let (_d, a, _b) = two_files();
        let mut s = server(true);
        s.pending = Confirmations::with_ttl(Duration::from_millis(1));
        let (_, text) = tool_call(&mut s, "trash_delete", json!({"paths": [a.to_string_lossy()]}));
        let t = token_in(&text);
        std::thread::sleep(Duration::from_millis(20));
        let (err, msg) = tool_call(&mut s, "trash_delete", json!({"paths": [a.to_string_lossy()], "confirm": t}));
        assert!(err && msg.contains("expired"), "{msg}");
        assert!(a.exists());
    }
}
