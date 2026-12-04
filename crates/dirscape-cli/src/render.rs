//! Output rendering shared by the CLI (human and `--agent` modes) and the MCP server (which
//! returns the same short text). `--json` never goes through here: it prints the protocol DTOs.
//!
//! Agent output is built by `dirscape-agent`: every list becomes a [`Table`] (named columns,
//! typed cells) and that crate does field selection, size and date formatting, relative paths and
//! the paging footer, so the CLI and MCP print the same shape.

use crate::fmt::{self, Align};
use dirscape_agent::format::{self as af, Cell, Noun, Options, Table};
use dirscape_proto::*;
use dirscape_tools::actionlog::{ActionKind, ActionRecord};
use std::path::PathBuf;

/// Which slice of a list is shown, and what the producer knows about the rest.
#[derive(Clone, Copy, Debug)]
pub struct Page {
    pub offset: usize,
    pub limit: usize,
    /// One more row existed past this page (the total is not known).
    pub more: bool,
    /// Exact length of the whole list, when the producer has it.
    pub total: Option<u64>,
}

impl Default for Page {
    fn default() -> Self {
        Page { offset: 0, limit: af::DEFAULT_LIMIT, more: false, total: None }
    }
}

/// How to show things.
#[derive(Clone, Debug, Default)]
pub struct Fmt {
    pub by: SizeBasis,
    /// `--fields` (agent mode). Empty = each view's default columns.
    pub fields: Vec<String>,
    /// Paths are shown relative to this folder when they are inside it.
    pub base: Option<PathBuf>,
    pub page: Page,
}

pub const NODE_FIELDS: &[&str] = &[
    "path", "name", "size", "logical", "allocated", "mtime", "ctime", "type", "files", "dirs",
    "score", "volume",
];
pub const DIFF_FIELDS: &[&str] = &["delta", "kind", "size", "path"];
pub const TIMELINE_FIELDS: &[&str] = &["when", "size", "files"];
pub const CLEAN_FIELDS: &[&str] = &["size", "safety", "kind", "detector", "path"];
pub const ACTION_FIELDS: &[&str] = &["id", "when", "size", "state", "what"];
pub const COMPRESS_FIELDS: &[&str] = &["saves", "ratio", "method", "path"];

/// Reject a `--fields` entry the view has no column for.
pub fn check_fields(columns: &[&str], fields: &[String]) -> Result<(), String> {
    for f in fields {
        if !columns.iter().any(|c| c.eq_ignore_ascii_case(f.trim())) {
            return Err(format!("unknown field '{f}'; choose from {}", columns.join(", ")));
        }
    }
    Ok(())
}

/// Page `items` in place: drop `offset` entries, keep `limit`, say whether more followed.
/// Callers fetch `offset + limit + 1` rows so the answer is exact.
pub fn page_vec<T>(items: &mut Vec<T>, offset: usize, limit: usize) -> bool {
    let more = items.len() > offset.saturating_add(limit);
    items.drain(..offset.min(items.len()));
    items.truncate(limit);
    more
}

/// How many rows to ask the engine for so a page and "is there more" can both be answered.
pub fn fetch_count(offset: usize, limit: usize) -> usize {
    offset.saturating_add(limit).saturating_add(1)
}

fn table_text(t: Table, defaults: &[&str], f: &Fmt) -> String {
    let fields: Vec<String> =
        if f.fields.is_empty() { defaults.iter().map(|s| s.to_string()).collect() } else { f.fields.clone() };
    let opts = Options {
        root: f.base.as_ref().map(|b| b.to_string_lossy().into_owned()),
        limit: usize::MAX,
        format: af::Format::Compact,
        fields,
    };
    af::render(&t, &opts).unwrap_or_else(|e| format!("error: {e}\n"))
}

fn rows_only(t: Table, defaults: &[&str], f: &Fmt) -> String {
    let fields: Vec<String> =
        if f.fields.is_empty() { defaults.iter().map(|s| s.to_string()).collect() } else { f.fields.clone() };
    let opts = Options {
        root: f.base.as_ref().map(|b| b.to_string_lossy().into_owned()),
        limit: usize::MAX,
        format: af::Format::Compact,
        fields,
    };
    af::render_rows(&t, &opts).unwrap_or_else(|e| format!("error: {e}\n"))
}

fn paged(mut t: Table, f: &Fmt) -> Table {
    t = t.with_offset(f.page.offset).with_more(f.page.more);
    if let Some(n) = f.page.total {
        t = t.with_total(n);
    }
    t
}

fn secs(micros: i64) -> i64 {
    micros.div_euclid(1_000_000)
}

fn date_cell(micros: i64) -> Cell {
    if micros == 0 { Cell::Empty } else { Cell::Date(secs(micros)) }
}

fn clamp_delta(d: i128) -> i64 {
    d.clamp(i64::MIN as i128 + 1, i64::MAX as i128) as i64
}

impl Fmt {
    pub fn node_size(&self, n: &NodeDto) -> u64 {
        match self.by {
            SizeBasis::Logical => n.logical,
            SizeBasis::Allocated => n.allocated,
        }
    }

    /// Path as shown: relative to the base when inside it, directories get a trailing slash.
    pub fn show_path(&self, n: &NodeDto) -> String {
        let mut p = fmt::relative_to(&n.path, self.base.as_deref());
        if n.is_dir && p != "." && !p.ends_with(['/', '\\']) {
            p.push(std::path::MAIN_SEPARATOR);
        }
        p
    }

    /// One node as a row with every column of [`NODE_FIELDS`], in that order.
    fn node_row(&self, n: &NodeDto) -> Vec<Cell> {
        vec![
            if n.is_dir { Cell::Dir(n.path.clone()) } else { Cell::Path(n.path.clone()) },
            Cell::Text(n.name.clone()),
            Cell::Bytes(self.node_size(n)),
            Cell::Bytes(n.logical),
            Cell::Bytes(n.allocated),
            date_cell(n.modified),
            date_cell(n.created),
            Cell::Text((if n.is_dir { "dir" } else { "file" }).to_string()),
            if n.is_dir { Cell::Count(n.files) } else { Cell::Empty },
            if n.is_dir { Cell::Count(n.dirs) } else { Cell::Empty },
            Cell::Count(n.score as u64),
            Cell::Count(n.volume as u64),
        ]
    }
}

fn node_table(nodes: &[NodeDto], f: &Fmt) -> Table {
    Table::new(NODE_FIELDS, nodes.iter().map(|n| f.node_row(n)).collect())
}

/// Agent view of a node list: one tab-separated line per node, no header, no footer.
#[cfg(test)]
pub fn nodes_agent(nodes: &[NodeDto], defaults: &[&str], f: &Fmt) -> String {
    rows_only(node_table(nodes, f), defaults, f)
}

/// `200 matches; +180 more: --offset 20` (or just `15 matches`).
pub fn footer(total: u64, offset: usize, shown: usize) -> String {
    af::footer(total, offset as u64 + shown as u64, Noun::MATCH)
}

// ---- search ------------------------------------------------------------------------------

pub fn search_agent(r: &SearchResponse, offset: usize, f: &Fmt) -> String {
    let mut f = f.clone();
    f.page.offset = offset;
    f.page.total = Some(r.total_matches);
    table_text(paged(node_table(&r.hits, &f), &f), &["path", "size", "mtime"], &f)
}

pub fn search_human(r: &SearchResponse, f: &Fmt) -> String {
    let rows: Vec<Vec<String>> = r
        .hits
        .iter()
        .map(|n| {
            vec![
                fmt::size(f.node_size(n), false),
                fmt::time(n.modified),
                f.show_path(n),
            ]
        })
        .collect();
    fmt::table(&["size", "modified", "path"], &[Align::Right, Align::Left, Align::Left], &rows)
}

// ---- top ---------------------------------------------------------------------------------

pub fn top_agent(r: &TopResponse, f: &Fmt) -> String {
    let defaults = ["path", "size", "files"];
    let mut s = String::new();
    // The folder itself first, in the same columns, on the first page only.
    if let (Some(scope), 0) = (&r.scope, f.page.offset) {
        let mut one = Table::new(NODE_FIELDS, vec![f.node_row(scope)]);
        one.rows[0][0] = Cell::Dir(scope.path.clone());
        s.push_str(&rows_only(one, &defaults, f));
    }
    let t = paged(node_table(&r.items, f), f).with_noun(Noun::ENTRY);
    s.push_str(&table_text(t, &defaults, f));
    s
}

pub fn top_human(r: &TopResponse, f: &Fmt) -> String {
    let total = r.scope.as_ref().map(|s| f.node_size(s)).unwrap_or(0);
    let mut out = String::new();
    if let Some(scope) = &r.scope {
        out.push_str(&format!(
            "{}: {} in {} files, {} folders ({})\n\n",
            scope.path,
            fmt::size(f.node_size(scope), false),
            scope.files,
            scope.dirs,
            match f.by {
                SizeBasis::Allocated => "on disk",
                SizeBasis::Logical => "apparent size",
            }
        ));
    }
    let rows: Vec<Vec<String>> = r
        .items
        .iter()
        .map(|n| {
            let sz = f.node_size(n);
            vec![
                fmt::size(sz, false),
                if total > 0 { format!("{:.1}%", sz as f64 * 100.0 / total as f64) } else { String::new() },
                if n.is_dir { n.files.to_string() } else { String::new() },
                f.show_path(n),
            ]
        })
        .collect();
    out.push_str(&fmt::table(
        &["size", "share", "files", "path"],
        &[Align::Right, Align::Right, Align::Right, Align::Left],
        &rows,
    ));
    out
}

// ---- tree --------------------------------------------------------------------------------

pub fn tree_agent(r: &TreeResponse, f: &Fmt) -> String {
    let mut out = String::new();
    fn walk(n: &TreeNode, depth: usize, f: &Fmt, out: &mut String) {
        let name = if depth == 0 { fmt::tsv(&n.node.path) } else { fmt::tsv(&n.node.name) };
        out.push_str(&format!(
            "{}{}{}\t{}\n",
            "  ".repeat(depth),
            name,
            if n.node.is_dir && depth > 0 { std::path::MAIN_SEPARATOR.to_string() } else { String::new() },
            fmt::size(f.node_size(&n.node), true)
        ));
        for c in &n.children {
            walk(c, depth + 1, f, out);
        }
        if n.omitted_children > 0 {
            out.push_str(&format!(
                "{}+{} smaller\t{}\n",
                "  ".repeat(depth + 1),
                n.omitted_children,
                fmt::size(n.omitted_bytes, true)
            ));
        }
    }
    walk(&r.root, 0, f, &mut out);
    out
}

pub fn tree_human(r: &TreeResponse, f: &Fmt) -> String {
    let total = f.node_size(&r.root.node).max(1);
    let mut lines: Vec<(String, String, String)> = Vec::new(); // size, share, label
    fn walk(
        n: &TreeNode,
        prefix: &str,
        last: bool,
        depth: usize,
        total: u64,
        f: &Fmt,
        lines: &mut Vec<(String, String, String)>,
    ) {
        let sz = f.node_size(&n.node);
        let share = format!("{:.1}%", sz as f64 * 100.0 / total as f64);
        let label = if depth == 0 {
            n.node.path.clone()
        } else {
            let branch = if last { "`-- " } else { "|-- " };
            let mut name = n.node.name.clone();
            if n.node.is_dir {
                name.push(std::path::MAIN_SEPARATOR);
            }
            format!("{prefix}{branch}{name}")
        };
        lines.push((fmt::size(sz, false), share, label));
        let child_prefix = if depth == 0 {
            String::new()
        } else {
            format!("{prefix}{}", if last { "    " } else { "|   " })
        };
        let has_omitted = n.omitted_children > 0;
        for (i, c) in n.children.iter().enumerate() {
            let is_last = i + 1 == n.children.len() && !has_omitted;
            walk(c, &child_prefix, is_last, depth + 1, total, f, lines);
        }
        if has_omitted {
            lines.push((
                fmt::size(n.omitted_bytes, false),
                format!("{:.1}%", n.omitted_bytes as f64 * 100.0 / total as f64),
                format!("{child_prefix}`-- ... {} smaller items", n.omitted_children),
            ));
        }
    }
    walk(&r.root, "", true, 0, total, f, &mut lines);
    let rows: Vec<Vec<String>> = lines.into_iter().map(|(a, b, c)| vec![a, b, c]).collect();
    fmt::table(&["size", "share", "path"], &[Align::Right, Align::Right, Align::Left], &rows)
}

// ---- diff / timeline ---------------------------------------------------------------------

fn kind_word(k: DiffKind) -> &'static str {
    match k {
        DiffKind::Added => "added",
        DiffKind::Removed => "removed",
        DiffKind::Grew => "grew",
        DiffKind::Shrank => "shrank",
    }
}

/// Printed under a diff that came from modification times instead of snapshots.
const ESTIMATE_NOTE: &str =
    "estimated from file times (no snapshot that old yet): files created or modified since then; deleted files are not counted
";

pub fn diff_agent(r: &DiffResponse, by: SizeBasis, f: &Fmt) -> String {
    let rows: Vec<Vec<Cell>> = r
        .entries
        .iter()
        .map(|e| {
            let after = match by {
                SizeBasis::Logical => e.after_logical,
                SizeBasis::Allocated => e.after_allocated,
            };
            vec![
                Cell::Delta(clamp_delta(e.delta(by))),
                Cell::Text(kind_word(e.kind).to_string()),
                Cell::Bytes(after),
                Cell::Path(e.path.clone()),
            ]
        })
        .collect();
    let net = match by {
        SizeBasis::Logical => r.net_logical,
        SizeBasis::Allocated => r.net_allocated,
    };
    let t = paged(Table::new(DIFF_FIELDS, rows), f).with_noun(Noun::ENTRY);
    let defaults = DIFF_FIELDS;
    let body = rows_only(t.clone(), defaults, f);
    let mut text = body;
    text.push_str(&format!("net {} since {}\n", af::human_delta(net), af::format_iso(secs(r.from.at))));
    if r.estimated {
        text.push_str(ESTIMATE_NOTE);
    }
    // The footer is the last line, as everywhere else.
    let all = table_text(t, defaults, f);
    if let Some(last) = all.lines().last() {
        text.push_str(last);
        text.push('\n');
    }
    text
}

pub fn diff_human(r: &DiffResponse, by: SizeBasis, f: &Fmt) -> String {
    let rows: Vec<Vec<String>> = r
        .entries
        .iter()
        .map(|e| {
            let after = match by {
                SizeBasis::Logical => e.after_logical,
                SizeBasis::Allocated => e.after_allocated,
            };
            vec![
                fmt::signed_size(e.delta(by), false),
                kind_word(e.kind).to_string(),
                fmt::size(after, false),
                fmt::relative_to(&e.path, f.base.as_deref()),
            ]
        })
        .collect();
    let net = match by {
        SizeBasis::Logical => r.net_logical,
        SizeBasis::Allocated => r.net_allocated,
    };
    let mut out = format!(
        "changes from {} to {}\n\n",
        fmt::time(r.from.at),
        if r.to.id == "live" { "now".to_string() } else { fmt::time(r.to.at) }
    );
    out.push_str(&fmt::table(
        &["change", "what", "now", "path"],
        &[Align::Right, Align::Left, Align::Right, Align::Left],
        &rows,
    ));
    out.push_str(&format!("\nnet change: {}\n", fmt::signed_size(net as i128, false)));
    if r.estimated {
        out.push_str(ESTIMATE_NOTE);
    }
    if r.truncated {
        out.push_str("more changed folders exist than shown; raise -n to see them\n");
    }
    out
}

pub fn timeline_agent(r: &TimelineResponse, by: SizeBasis, f: &Fmt) -> String {
    let rows: Vec<Vec<Cell>> = r
        .points
        .iter()
        .map(|p| {
            let sz = match by {
                SizeBasis::Logical => p.logical,
                SizeBasis::Allocated => p.allocated,
            };
            vec![Cell::Time(secs(p.at)), Cell::Bytes(sz), Cell::Count(p.files)]
        })
        .collect();
    let t = paged(Table::new(TIMELINE_FIELDS, rows), f).with_noun(Noun::ENTRY);
    table_text(t, TIMELINE_FIELDS, f)
}

pub fn timeline_human(r: &TimelineResponse, by: SizeBasis) -> String {
    let size_of = |p: &TimelinePoint| match by {
        SizeBasis::Logical => p.logical,
        SizeBasis::Allocated => p.allocated,
    };
    let max = r.points.iter().map(size_of).max().unwrap_or(0).max(1);
    let rows: Vec<Vec<String>> = r
        .points
        .iter()
        .map(|p| {
            let w = (size_of(p) as f64 / max as f64 * 30.0).round() as usize;
            vec![fmt::time(p.at), fmt::size(size_of(p), false), p.files.to_string(), "#".repeat(w)]
        })
        .collect();
    format!(
        "{}\n\n{}",
        r.path,
        fmt::table(
            &["when", "size", "files", ""],
            &[Align::Left, Align::Right, Align::Right, Align::Left],
            &rows
        )
    )
}

// ---- dupes -------------------------------------------------------------------------------

pub fn dupes_agent(r: &DupesResponse, f: &Fmt) -> String {
    let mut out = String::new();
    let rel = |p: &str| af::relativize(p, f.base.as_ref().map(|b| b.to_string_lossy().into_owned()).as_deref());
    for g in &r.groups {
        out.push_str(&format!(
            "{} wasted\t{} x{}\n",
            af::human_size(g.wasted_bytes),
            af::human_size(g.size),
            g.files.len()
        ));
        for (i, file) in g.files.iter().enumerate() {
            let mark = if g.suggested_keep == Some(i) { "keep " } else { "" };
            out.push_str(&format!("\t{}{}\n", mark, fmt::tsv(&rel(&file.path))));
        }
    }
    let end = f.page.offset as u64 + r.groups.len() as u64;
    let footer = if f.page.more {
        af::footer_open(end, Noun::GROUP)
    } else {
        af::footer(f.page.total.unwrap_or(end), end, Noun::GROUP)
    };
    out.push_str(&format!("{footer}; {} wasted\n", af::human_size(r.total_wasted_bytes)));
    out
}

pub fn dupes_human(r: &DupesResponse, f: &Fmt) -> String {
    let mut out = String::new();
    for g in &r.groups {
        out.push_str(&format!(
            "{} each, {} copies, {} wasted\n",
            fmt::size(g.size, false),
            g.files.len(),
            fmt::size(g.wasted_bytes, false)
        ));
        for (i, file) in g.files.iter().enumerate() {
            let mark = if g.suggested_keep == Some(i) { "keep" } else { "    " };
            out.push_str(&format!(
                "  {mark}  {}  {}\n",
                fmt::time(file.modified),
                fmt::relative_to(&file.path, f.base.as_deref())
            ));
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "{} duplicate groups, {} wasted ({} files looked at, {} hashed)\n",
        r.groups.len(),
        fmt::size(r.total_wasted_bytes, false),
        r.files_examined,
        r.files_hashed
    ));
    if !r.complete {
        out.push_str("results are incomplete (cut off by -n or cancelled)\n");
    }
    if !r.skipped.is_empty() {
        out.push_str(&format!("{} files could not be read and were skipped\n", r.skipped.len()));
    }
    out
}

// ---- cleanup -----------------------------------------------------------------------------

pub fn safety_word(s: Safety) -> &'static str {
    match s {
        Safety::Safe => "safe",
        Safety::Rebuildable => "rebuildable",
        Safety::Review => "review",
    }
}

pub fn clean_agent(r: &CleanupResponse, f: &Fmt) -> String {
    let rows: Vec<Vec<Cell>> = r
        .findings
        .iter()
        .map(|c| {
            vec![
                Cell::Bytes(c.allocated),
                Cell::Text(safety_word(c.safety).to_string()),
                Cell::Text((if c.report_only { "report-only" } else { "removable" }).to_string()),
                Cell::Text(c.detector.clone()),
                Cell::Path(c.path.clone()),
            ]
        })
        .collect();
    let t = paged(Table::new(CLEAN_FIELDS, rows), f).with_noun(Noun::FINDING);
    let mut text = rows_only(t.clone(), CLEAN_FIELDS, f);
    text.push_str(&format!("{} reclaimable\n", af::human_size(r.total_allocated)));
    if let Some(last) = table_text(t, CLEAN_FIELDS, f).lines().last() {
        text.push_str(last);
        text.push('\n');
    }
    text
}

pub fn clean_human(r: &CleanupResponse, f: &Fmt) -> String {
    let rows: Vec<Vec<String>> = r
        .findings
        .iter()
        .map(|c| {
            vec![
                fmt::size(c.allocated, false),
                if c.report_only { "report only".to_string() } else { safety_word(c.safety).to_string() },
                c.title.clone(),
                c.cost.clone(),
                fmt::relative_to(&c.path, f.base.as_deref()),
            ]
        })
        .collect();
    let mut out = fmt::table(
        &["size", "safety", "what", "deleting costs", "path"],
        &[Align::Right, Align::Left, Align::Left, Align::Left, Align::Left],
        &rows,
    );
    out.push_str(&format!(
        "\n{} finding{}, {} on disk\n",
        r.findings.len(),
        if r.findings.len() == 1 { "" } else { "s" },
        fmt::size(r.total_allocated, false)
    ));
    out
}

// ---- watch -------------------------------------------------------------------------------

pub fn write_line(w: &WriteEventDto, agent: bool, base: Option<&std::path::Path>) -> String {
    let kind = match w.kind {
        WriteKind::Created => "create",
        WriteKind::Written => "write",
        WriteKind::Deleted => "delete",
        WriteKind::Renamed => "rename",
    };
    let path = fmt::relative_to(&w.path, base);
    let rate = if w.bytes_per_sec > 0.0 {
        format!("{}/s", fmt::size(w.bytes_per_sec as u64, agent))
    } else if w.bytes > 0 {
        fmt::size(w.bytes, agent)
    } else {
        String::new()
    };
    let who = match (&w.process, w.pid) {
        (Some(p), Some(pid)) => format!("{p} ({pid})"),
        (Some(p), None) => p.clone(),
        (None, Some(pid)) => format!("pid {pid}"),
        (None, None) => String::new(),
    };
    if agent {
        format!("{}\t{kind}\t{rate}\t{}\t{}", fmt::time_iso(w.at), fmt::tsv(&path), fmt::tsv(&who))
    } else {
        let hms = fmt::time(w.at);
        let hms = hms.split(' ').nth(1).unwrap_or("").to_string();
        format!("{hms}  {kind:<6}  {rate:>10}  {path}{}", if who.is_empty() { String::new() } else { format!("  [{who}]") })
    }
}

// ---- status ------------------------------------------------------------------------------

pub fn status_human(s: &StatusResponse, mode: &str) -> String {
    let mut out = format!(
        "{mode}; dirscape {} (protocol {}), pid {}, up {}, using {}{}\n\n",
        s.version,
        s.proto,
        s.pid,
        fmt_secs(s.uptime_secs),
        if s.memory_bytes > 0 { fmt::size(s.memory_bytes, false) } else { "unknown memory".into() },
        if s.elevated { ", elevated" } else { "" }
    );
    let rows: Vec<Vec<String>> = s
        .volumes
        .iter()
        .map(|v| {
            vec![
                v.root.clone(),
                state_word(&v.state),
                v.entries.to_string(),
                fmt::size(v.allocated, false),
                format!("{}/{}", v.scanner, v.feed),
                fmt::time(v.last_scan_at),
            ]
        })
        .collect();
    out.push_str(&fmt::table(
        &["volume", "state", "entries", "on disk", "scanner/feed", "scanned"],
        &[Align::Left, Align::Left, Align::Right, Align::Right, Align::Left, Align::Left],
        &rows,
    ));
    for j in &s.jobs {
        out.push_str(&format!("\njob {}: {} {} ({} done)", j.id, j.kind, j.message, j.done));
    }
    out
}

pub fn status_agent(s: &StatusResponse, mode: &str) -> String {
    let mut out = format!("{mode}\tv{}\tpid {}\tup {}\n", s.version, s.pid, fmt_secs(s.uptime_secs));
    for v in &s.volumes {
        out.push_str(&format!(
            "{}\t{}\t{} entries\t{}\n",
            fmt::tsv(&v.root),
            state_word(&v.state),
            v.entries,
            fmt::size(v.allocated, true)
        ));
    }
    out
}

pub fn state_word(s: &VolumeState) -> String {
    match s {
        VolumeState::Scanning { entries, .. } => format!("scanning ({entries})"),
        VolumeState::Live => "live".into(),
        VolumeState::Static => "static".into(),
        VolumeState::CatchingUp => "catching up".into(),
        VolumeState::Error { message } => format!("error: {message}"),
    }
}

fn fmt_secs(s: u64) -> String {
    if s < 120 {
        format!("{s}s")
    } else if s < 7200 {
        format!("{}m", s / 60)
    } else if s < 172_800 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86_400)
    }
}

// ---- action log --------------------------------------------------------------------------

pub fn action_summary(r: &ActionRecord) -> String {
    match &r.kind {
        ActionKind::Trash { receipts } => format!("trash {} item(s)", receipts.len()),
        ActionKind::PermanentDelete { paths } => format!("permanent delete {} item(s)", paths.len()),
        ActionKind::Relocate { from, to, .. } => format!("relocate {from} -> {to}"),
        ActionKind::Compress { dir, .. } => format!("compress {dir}"),
        ActionKind::Organize { moves, .. } => match moves.as_slice() {
            [one] => format!("move {} -> {}", one.from, one.to),
            many => format!("organize: moved {} item(s)", many.len()),
        },
    }
}

pub fn actions_human(list: &[ActionRecord]) -> String {
    if list.is_empty() {
        return "no actions logged yet\n".to_string();
    }
    let rows: Vec<Vec<String>> = list
        .iter()
        .map(|r| {
            vec![
                r.id.clone(),
                fmt::time(r.at),
                fmt::size(r.bytes, false),
                if r.undone_at.is_some() { "undone".into() } else { String::new() },
                action_summary(r),
            ]
        })
        .collect();
    fmt::table(
        &["id", "when", "size", "state", "what"],
        &[Align::Left, Align::Left, Align::Right, Align::Left, Align::Left],
        &rows,
    )
}

pub fn compress_agent(items: &[crate::schema::CompressAdviceItem], f: &Fmt) -> String {
    let rows: Vec<Vec<Cell>> = items
        .iter()
        .map(|i| {
            vec![
                Cell::Bytes(i.estimated_saved_bytes),
                Cell::Text(format!("{:.0}%", (1.0 - i.ratio as f64) * 100.0)),
                Cell::Text(i.method.map(|m| format!("{m:?}")).unwrap_or_default()),
                Cell::Dir(i.path.clone()),
            ]
        })
        .collect();
    table_text(paged(Table::new(COMPRESS_FIELDS, rows), f).with_noun(Noun::ENTRY), COMPRESS_FIELDS, f)
}

pub fn actions_agent(list: &[ActionRecord], f: &Fmt) -> String {
    let rows: Vec<Vec<Cell>> = list
        .iter()
        .map(|r| {
            vec![
                Cell::Text(r.id.clone()),
                Cell::Time(secs(r.at)),
                Cell::Bytes(r.bytes),
                Cell::Text(if r.undone_at.is_some() { "undone".into() } else { String::new() }),
                Cell::Text(action_summary(r)),
            ]
        })
        .collect();
    table_text(paged(Table::new(ACTION_FIELDS, rows), f).with_noun(Noun::ENTRY), ACTION_FIELDS, f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(path: &str, name: &str, dir: bool, logical: u64, allocated: u64) -> NodeDto {
        NodeDto {
            volume: 1,
            path: path.into(),
            name: name.into(),
            is_dir: dir,
            logical,
            allocated,
            files: if dir { 3 } else { 0 },
            modified: 1_577_836_800_000_000,
            ..Default::default()
        }
    }

    #[test]
    fn footer_pages() {
        assert_eq!(footer(200, 0, 20), "200 matches; +180 more: --offset 20");
        assert_eq!(footer(15, 0, 15), "15 matches");
        assert_eq!(footer(1, 0, 1), "1 match");
        assert_eq!(footer(50, 40, 10), "50 matches");
    }

    #[test]
    fn agent_lines_are_relative_and_tab_separated() {
        let base = if cfg!(windows) { r"C:\work" } else { "/work" };
        let p = if cfg!(windows) { r"C:\work\src\a.rs" } else { "/work/src/a.rs" };
        let f = Fmt { base: Some(PathBuf::from(base)), ..Default::default() };
        let r = SearchResponse { hits: vec![node(p, "a.rs", false, 2048, 4096)], total_matches: 1, elapsed_us: 5 };
        let s = search_agent(&r, 0, &f);
        let line = s.lines().next().unwrap();
        let cells: Vec<&str> = line.split('\t').collect();
        assert_eq!(cells[0], if cfg!(windows) { r"src\a.rs" } else { "src/a.rs" });
        assert_eq!(cells[1], "4K");
        assert_eq!(cells[2], "2020-01-01");
        assert_eq!(s.lines().last().unwrap(), "1 match");
    }

    #[test]
    fn fields_pick_columns_and_basis() {
        let f = Fmt {
            by: SizeBasis::Logical,
            fields: vec!["name".into(), "size".into(), "type".into()],
            ..Default::default()
        };
        let s = nodes_agent(&[node("/x/d", "d", true, 1024, 8192)], &["path"], &f);
        assert_eq!(s, "d\t1K\tdir\n");
        assert!(check_fields(NODE_FIELDS, &["path".into(), "size".into()]).is_ok());
        let e = check_fields(NODE_FIELDS, &["bogus".into()]).unwrap_err();
        assert!(e.contains("unknown field 'bogus'") && e.contains("path"), "{e}");
    }

    #[test]
    fn paging_helpers() {
        let mut v: Vec<u32> = (0..8).collect();
        assert!(page_vec(&mut v, 2, 3));
        assert_eq!(v, [2, 3, 4]);
        let mut v: Vec<u32> = (0..5).collect();
        assert!(!page_vec(&mut v, 2, 3));
        assert_eq!(v, [2, 3, 4]);
        let mut v: Vec<u32> = (0..2).collect();
        assert!(!page_vec(&mut v, 5, 3));
        assert!(v.is_empty());
        assert_eq!(fetch_count(20, 20), 41);
    }

    #[test]
    fn top_agent_pages_with_an_open_footer() {
        let nodes: Vec<NodeDto> = (0..3).map(|i| node(&format!("/r/f{i}"), &format!("f{i}"), false, 10, 4096)).collect();
        let r = TopResponse { scope: None, items: nodes, elapsed_us: 0 };
        let mut f = Fmt { base: Some(PathBuf::from(if cfg!(windows) { r"C:\r" } else { "/r" })), ..Default::default() };
        f.page = Page { offset: 3, limit: 3, more: true, total: None };
        let s = top_agent(&r, &f);
        assert_eq!(s.lines().last().unwrap(), "6+ entries; more: --offset 6");
        assert_eq!(s.lines().count(), 4);
        f.page.more = false;
        assert_eq!(top_agent(&r, &f).lines().last().unwrap(), "6 entries");
    }

    #[test]
    fn dupes_and_clean_footers_come_last() {
        let g = DupeGroup {
            hash: "h".into(),
            size: 2048,
            wasted_bytes: 2048,
            files: vec![
                DupeFile { volume: 1, path: "/r/a".into(), modified: 0 },
                DupeFile { volume: 1, path: "/r/b".into(), modified: 0 },
            ],
            suggested_keep: Some(0),
        };
        let r = DupesResponse { groups: vec![g], total_wasted_bytes: 2048, files_examined: 2, files_hashed: 2, skipped: vec![], complete: true };
        let mut f = Fmt { base: Some(PathBuf::from("/r")), ..Default::default() };
        let s = dupes_agent(&r, &f);
        assert!(s.starts_with("2K wasted\t2K x2\n\tkeep a\n\tb\n"), "{s}");
        assert_eq!(s.lines().last().unwrap(), "1 group; 2K wasted");
        f.page.more = true;
        assert!(dupes_agent(&r, &f).lines().last().unwrap().starts_with("1+ groups; more: --offset 1"));

        let c = CleanupResponse {
            findings: vec![CleanupFinding {
                detector: "rust-target".into(),
                title: "t".into(),
                volume: 1,
                path: "/r/p/target".into(),
                logical: 1,
                allocated: 3 << 20,
                files: 1,
                safety: Safety::Rebuildable,
                cost: "x".into(),
                report_only: false,
                last_modified: 0,
            }],
            total_allocated: 3 << 20,
        };
        let mut f = Fmt { base: Some(PathBuf::from("/r")), ..Default::default() };
        f.page.total = Some(1);
        let s = clean_agent(&c, &f);
        assert_eq!(s, "3M\trebuildable\tremovable\trust-target\tp/target\n3M reclaimable\n1 finding\n");
    }

    #[test]
    fn dir_paths_get_a_trailing_separator() {
        let f = Fmt::default();
        let n = node(if cfg!(windows) { r"C:\x" } else { "/x" }, "x", true, 0, 0);
        assert!(f.show_path(&n).ends_with(std::path::MAIN_SEPARATOR));
    }

    #[test]
    fn tree_human_has_ascii_branches() {
        let leaf = |n: &str, sz: u64| TreeNode { node: node(&format!("/r/{n}"), n, false, sz, sz), ..Default::default() };
        let root = TreeNode {
            node: node("/r", "r", true, 300, 300),
            children: vec![leaf("a", 200), leaf("b", 80)],
            omitted_children: 2,
            omitted_bytes: 20,
        };
        let s = tree_human(&TreeResponse { root, elapsed_us: 0 }, &Fmt::default());
        assert!(s.contains("|-- a"), "{s}");
        assert!(s.contains("`-- ... 2 smaller items"), "{s}");
        assert!(s.is_ascii());
    }

    #[test]
    fn write_lines() {
        let w = WriteEventDto {
            at: 1_577_836_800_000_000,
            kind: WriteKind::Written,
            path: "/a/b".into(),
            bytes: 0,
            bytes_per_sec: 2048.0,
            pid: Some(7),
            process: Some("cc".into()),
        };
        assert!(write_line(&w, false, None).contains("write"));
        assert!(write_line(&w, true, None).starts_with("2020-01-01T00:00:00Z\twrite\t2K/s\t/a/b\tcc (7)"));
    }
}
