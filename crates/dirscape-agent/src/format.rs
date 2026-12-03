//! Token-lean output for agents.
//!
//! Compact shape (one line per row, tab-separated, no header, no decoration):
//!
//! ```text
//! target/        18G     2025-11-02
//! node_modules/  1.2G    2025-12-01
//! 41 matches; +21 more: --offset 20
//! ```
//!
//! * paths are relative to the query root (`.` for the root itself), directories end in a separator
//! * sizes are 1024-based and short: `0B`, `512B`, `1.2K`, `340M`, `18G`
//! * default limit is 20 rows; the footer always says the total and how to page
//! * `--fields` picks and orders columns; JSON is the fallback for programs

use std::fmt::Write as _;

/// Rows shown when the caller gives no limit.
pub const DEFAULT_LIMIT: usize = 20;

#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Text(String),
    /// A file path (made relative to the root).
    Path(String),
    /// A directory path (relative; gets a trailing separator).
    Dir(String),
    Bytes(u64),
    /// Signed size change: `+1.2G`, `-340M`.
    Delta(i64),
    Count(u64),
    /// Unix seconds, shown as `2025-01-31 14:05` (UTC).
    Time(i64),
    /// Unix seconds, shown as `2025-01-31` (UTC).
    Date(i64),
    Empty,
}

/// Singular/plural noun for the footer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Noun {
    pub one: &'static str,
    pub many: &'static str,
}

impl Noun {
    pub const MATCH: Noun = Noun { one: "match", many: "matches" };
    pub const ENTRY: Noun = Noun { one: "entry", many: "entries" };
    pub const FILE: Noun = Noun { one: "file", many: "files" };
    pub const GROUP: Noun = Noun { one: "group", many: "groups" };
    pub const FINDING: Noun = Noun { one: "finding", many: "findings" };
    pub const DISK: Noun = Noun { one: "disk", many: "disks" };
    pub const SET: Noun = Noun { one: "set", many: "sets" };
}

#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    pub columns: Vec<String>,
    /// Rows from `offset` on. May hold more than the limit; `render` cuts to the limit.
    pub rows: Vec<Vec<Cell>>,
    /// Total rows in the whole result. `None` = `offset + rows.len()`.
    pub total: Option<u64>,
    /// Index of `rows[0]` in the whole result.
    pub offset: usize,
    pub noun: Noun,
    /// The producer saw a row past this page, so more exist, but the total is unknown (`total`
    /// is `None`). The footer then reads `20+ entries; more: --offset 20`.
    pub more: bool,
}

impl Table {
    pub fn new(columns: &[&str], rows: Vec<Vec<Cell>>) -> Table {
        Table {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows,
            total: None,
            offset: 0,
            noun: Noun::MATCH,
            more: false,
        }
    }
    pub fn with_total(mut self, total: u64) -> Table {
        self.total = Some(total);
        self
    }
    pub fn with_offset(mut self, offset: usize) -> Table {
        self.offset = offset;
        self
    }
    pub fn with_noun(mut self, noun: Noun) -> Table {
        self.noun = noun;
        self
    }
    /// More rows exist past this page; the total is not known.
    pub fn with_more(mut self, more: bool) -> Table {
        self.more = more;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Format {
    #[default]
    Compact,
    Json,
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Paths are shown relative to this. `None` = as given.
    pub root: Option<String>,
    pub limit: usize,
    pub format: Format,
    /// Column names to show, in order. Empty = all columns of the table.
    pub fields: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Options { root: None, limit: DEFAULT_LIMIT, format: Format::Compact, fields: Vec::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormatError {
    UnknownField { name: String, available: Vec<String> },
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FormatError::UnknownField { name, available } => {
                write!(f, "unknown field '{name}'; available: {}", available.join(","))
            }
        }
    }
}

impl std::error::Error for FormatError {}

/// Render a table: field selection, then limit, then compact text or JSON.
pub fn render(table: &Table, opts: &Options) -> Result<String, FormatError> {
    let idx = column_indexes(&table.columns, &opts.fields)?;
    let shown = table.rows.len().min(opts.limit);
    let end = table.offset as u64 + shown as u64;
    let total = table.total.unwrap_or(table.offset as u64 + table.rows.len() as u64);
    // Rows beyond the limit, or a producer that saw one more, mean the list goes on.
    let open_ended = table.total.is_none() && (table.more || table.rows.len() > shown);
    match opts.format {
        Format::Compact => {
            let mut out = rows_text(table, &idx, shown, opts);
            if open_ended && table.rows.len() == shown {
                out.push_str(&footer_open(end, table.noun));
            } else {
                out.push_str(&footer(total, end, table.noun));
            }
            out.push('\n');
            Ok(out)
        }
        Format::Json => {
            let mut rows = Vec::with_capacity(shown);
            for row in &table.rows[..shown] {
                let cells: Vec<serde_json::Value> = idx
                    .iter()
                    .map(|&i| cell_json(row.get(i).unwrap_or(&Cell::Empty), opts.root.as_deref()))
                    .collect();
                rows.push(serde_json::Value::Array(cells));
            }
            let cols: Vec<&str> = idx.iter().map(|&i| table.columns[i].as_str()).collect();
            let unknown = open_ended && table.rows.len() == shown;
            let more = unknown || total > end;
            let v = serde_json::json!({
                "columns": cols,
                "rows": rows,
                "total": if unknown { serde_json::Value::Null } else { serde_json::json!(total) },
                "offset": table.offset,
                "more": more,
                "next_offset": if more { serde_json::json!(end) } else { serde_json::Value::Null },
            });
            let mut s = v.to_string();
            s.push('\n');
            Ok(s)
        }
    }
}

/// The data lines only (no footer), for callers that print their own summary line.
pub fn render_rows(table: &Table, opts: &Options) -> Result<String, FormatError> {
    let idx = column_indexes(&table.columns, &opts.fields)?;
    let shown = table.rows.len().min(opts.limit);
    Ok(rows_text(table, &idx, shown, opts))
}

fn rows_text(table: &Table, idx: &[usize], shown: usize, opts: &Options) -> String {
    let mut out = String::new();
    for row in &table.rows[..shown] {
        let mut first = true;
        for &i in idx {
            if !first {
                out.push('\t');
            }
            first = false;
            out.push_str(&cell_text(row.get(i).unwrap_or(&Cell::Empty), opts.root.as_deref()));
        }
        out.push('\n');
    }
    out
}

/// `20+ entries; more: --offset 20`: the list goes on but nobody counted it.
pub fn footer_open(end: u64, noun: Noun) -> String {
    format!("{end}+ {}; more: --offset {end}", noun.many)
}

/// `41 matches; +21 more: --offset 20`, or just `15 matches`.
pub fn footer(total: u64, end: u64, noun: Noun) -> String {
    let n = if total == 1 { noun.one } else { noun.many };
    if total > end { format!("{total} {n}; +{} more: --offset {end}", total - end) } else { format!("{total} {n}") }
}

fn column_indexes(columns: &[String], fields: &[String]) -> Result<Vec<usize>, FormatError> {
    if fields.is_empty() {
        return Ok((0..columns.len()).collect());
    }
    fields
        .iter()
        .map(|f| {
            let f = f.trim();
            columns.iter().position(|c| c.eq_ignore_ascii_case(f)).ok_or_else(|| FormatError::UnknownField {
                name: f.to_string(),
                available: columns.to_vec(),
            })
        })
        .collect()
}

fn cell_text(c: &Cell, root: Option<&str>) -> String {
    match c {
        Cell::Text(s) => tsv_safe(s),
        Cell::Path(p) => tsv_safe(&relativize(p, root)),
        Cell::Dir(p) => tsv_safe(&with_trailing_sep(&relativize(p, root), p)),
        Cell::Bytes(b) => human_size(*b),
        Cell::Delta(d) => human_delta(*d),
        Cell::Count(n) => n.to_string(),
        Cell::Time(t) => format_time(*t),
        Cell::Date(t) => format_date(*t),
        Cell::Empty => String::new(),
    }
}

fn cell_json(c: &Cell, root: Option<&str>) -> serde_json::Value {
    use serde_json::Value;
    match c {
        Cell::Text(s) => Value::from(s.as_str()),
        Cell::Path(p) => Value::from(relativize(p, root)),
        Cell::Dir(p) => Value::from(with_trailing_sep(&relativize(p, root), p)),
        Cell::Bytes(b) => Value::from(*b),
        Cell::Delta(d) => Value::from(*d),
        Cell::Count(n) => Value::from(*n),
        Cell::Time(t) => Value::from(format_iso(*t)),
        Cell::Date(t) => Value::from(format_date(*t)),
        Cell::Empty => Value::Null,
    }
}

fn tsv_safe(s: &str) -> String {
    if s.contains(['\t', '\n', '\r']) { s.replace(['\t', '\n', '\r'], " ") } else { s.to_string() }
}

/// Add a trailing separator in the style of `original` (backslash if it uses only backslashes).
fn with_trailing_sep(rel: &str, original: &str) -> String {
    if rel == "." || rel.ends_with('/') || rel.ends_with('\\') {
        rel.to_string()
    } else {
        let sep = if original.contains('\\') && !original.contains('/') { '\\' } else { '/' };
        format!("{rel}{sep}")
    }
}

fn looks_windows(p: &str) -> bool {
    let b = p.as_bytes();
    p.contains('\\') || (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic())
}

/// Make `path` relative to `root` (string logic, so it behaves the same on every OS). The root
/// itself becomes `.`. A path outside the root is returned unchanged. Windows-style roots compare
/// case-insensitively and accept either separator.
pub fn relativize(path: &str, root: Option<&str>) -> String {
    let Some(root) = root else { return path.to_string() };
    let win = looks_windows(root) || looks_windows(path);
    let norm = |s: &str| -> String {
        if win { s.replace('\\', "/").to_ascii_lowercase() } else { s.to_string() }
    };
    let root_trim = root.trim_end_matches(['/', '\\']);
    let (p, r) = (norm(path), norm(root_trim));
    if p.trim_end_matches('/') == r {
        return ".".to_string();
    }
    let prefix = format!("{r}/");
    if p.starts_with(&prefix) {
        // Same byte length because lowercasing ASCII and swapping separators keeps offsets.
        return path[prefix.len()..].to_string();
    }
    path.to_string()
}

/// `1536` -> `1.5K`, `18 GiB` -> `18G`. 1024-based; one decimal below 10; no `.0`.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "K", "M", "G", "T", "P"];
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    // Rounding can reach 1024 (1023.97K): promote once.
    let rounded = if v < 10.0 { (v * 10.0).round() / 10.0 } else { v.round() };
    if rounded >= 1024.0 && u < UNITS.len() - 1 {
        v = rounded / 1024.0;
        u += 1;
    }
    if v < 10.0 {
        let t = (v * 10.0).round() / 10.0;
        if (t - t.round()).abs() < 1e-9 { format!("{}{}", t.round() as u64, UNITS[u]) } else { format!("{t:.1}{}", UNITS[u]) }
    } else {
        format!("{}{}", v.round() as u64, UNITS[u])
    }
}

pub fn human_delta(d: i64) -> String {
    if d == 0 {
        return "0B".to_string();
    }
    let s = human_size(d.unsigned_abs());
    if d < 0 { format!("-{s}") } else { format!("+{s}") }
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian (Hinnant).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn format_date(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn format_time(secs: i64) -> String {
    let rem = secs.rem_euclid(86_400);
    format!("{} {:02}:{:02}", format_date(secs), rem / 3600, rem % 3600 / 60)
}

pub fn format_iso(secs: i64) -> String {
    let rem = secs.rem_euclid(86_400);
    let mut s = format_date(secs);
    let _ = write!(s, "T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        let cases: &[(u64, &str)] = &[
            (0, "0B"),
            (1, "1B"),
            (512, "512B"),
            (1023, "1023B"),
            (1024, "1K"),
            (1536, "1.5K"),
            (10 * 1024, "10K"),
            (12_345, "12K"),
            (1_048_576, "1M"),
            (1_288_490_189, "1.2G"),
            (340 * 1024 * 1024, "340M"),
            (18 * 1024u64.pow(3), "18G"),
            (1024u64.pow(4), "1T"),
            // 1023.97K rounds up into the next unit instead of printing 1024K
            (1_048_500, "1M"),
            (10_485_700, "10M"),
        ];
        for (b, want) in cases {
            assert_eq!(human_size(*b), *want, "{b}");
        }
    }

    #[test]
    fn deltas() {
        assert_eq!(human_delta(0), "0B");
        assert_eq!(human_delta(1_288_490_189), "+1.2G");
        assert_eq!(human_delta(-356_515_840), "-340M");
        assert_eq!(human_delta(i64::MIN).chars().next(), Some('-'));
    }

    #[test]
    fn dates() {
        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(format_time(1_700_000_000), "2023-11-14 22:13");
        assert_eq!(format_iso(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(format_date(951_782_400), "2000-02-29");
        assert_eq!(format_date(-86_400), "1969-12-31");
    }

    #[test]
    fn relative_paths() {
        assert_eq!(relativize("/home/u/proj/src/a.rs", Some("/home/u/proj")), "src/a.rs");
        assert_eq!(relativize("/home/u/proj", Some("/home/u/proj/")), ".");
        assert_eq!(relativize("/home/u/proj2/a", Some("/home/u/proj")), "/home/u/proj2/a");
        assert_eq!(relativize("/a/b", Some("/")), "a/b");
        assert_eq!(relativize(r"C:\Dev\App\src\a.rs", Some(r"c:\dev\app")), r"src\a.rs");
        assert_eq!(relativize(r"C:\Dev\App\src\a.rs", Some("C:/Dev/App/")), r"src\a.rs");
        assert_eq!(relativize(r"D:\x", Some(r"C:\dev")), r"D:\x");
        assert_eq!(relativize("/a/b", None), "/a/b");
    }

    fn sample() -> Table {
        let rows = vec![
            vec![Cell::Dir("/r/target".into()), Cell::Bytes(19_327_352_832), Cell::Date(1_700_000_000)],
            vec![Cell::Dir("/r/node_modules".into()), Cell::Bytes(1_288_490_189), Cell::Date(1_700_086_400)],
            vec![Cell::Path("/r/big.iso".into()), Cell::Bytes(5 * 1024 * 1024 * 1024), Cell::Date(0)],
        ];
        Table::new(&["path", "size", "mtime"], rows)
    }

    #[test]
    fn compact_exact() {
        let opts = Options { root: Some("/r".into()), ..Default::default() };
        let s = render(&sample(), &opts).unwrap();
        assert_eq!(
            s,
            "target/\t18G\t2023-11-14\nnode_modules/\t1.2G\t2023-11-15\nbig.iso\t5G\t1970-01-01\n3 matches\n"
        );
    }

    #[test]
    fn windows_dirs_get_backslash() {
        let t = Table::new(&["path"], vec![vec![Cell::Dir(r"C:\r\target".into())]]);
        let opts = Options { root: Some(r"C:\r".into()), ..Default::default() };
        assert_eq!(render(&t, &opts).unwrap(), "target\\\n1 match\n");
    }

    #[test]
    fn limit_and_paging_footer() {
        let rows: Vec<Vec<Cell>> = (0..30).map(|i| vec![Cell::Text(format!("f{i}"))]).collect();
        let t = Table::new(&["name"], rows);
        let s = render(&t, &Options::default()).unwrap();
        assert_eq!(s.lines().count(), 21);
        assert_eq!(s.lines().last().unwrap(), "30 matches; +10 more: --offset 20");
        assert_eq!(s.lines().next().unwrap(), "f0");
    }

    #[test]
    fn total_larger_than_page_and_offset() {
        let rows: Vec<Vec<Cell>> = (20..40).map(|i| vec![Cell::Count(i)]).collect();
        let t = Table::new(&["n"], rows).with_total(200).with_offset(20);
        let s = render(&t, &Options::default()).unwrap();
        assert_eq!(s.lines().last().unwrap(), "200 matches; +160 more: --offset 40");
        let t = Table::new(&["n"], vec![vec![Cell::Count(1)]]).with_total(50).with_offset(49);
        assert_eq!(render(&t, &Options::default()).unwrap(), "1\n50 matches\n");
    }

    #[test]
    fn custom_limit_and_empty() {
        let opts = Options { limit: 2, ..Default::default() };
        let s = render(&sample(), &opts).unwrap();
        assert!(s.ends_with("3 matches; +1 more: --offset 2\n"));
        let t = Table::new(&["path"], vec![]);
        assert_eq!(render(&t, &Options::default()).unwrap(), "0 matches\n");
        let t = Table::new(&["path"], vec![vec![Cell::Text("x".into())]]).with_noun(Noun::FILE);
        assert_eq!(render(&t, &Options::default()).unwrap(), "x\n1 file\n");
    }

    #[test]
    fn fields_select_and_order() {
        let opts = Options { root: Some("/r".into()), fields: vec!["SIZE".into(), "path".into()], ..Default::default() };
        let s = render(&sample(), &opts).unwrap();
        assert_eq!(s.lines().next().unwrap(), "18G\ttarget/");
        let opts = Options { fields: vec!["bogus".into()], ..Default::default() };
        let e = render(&sample(), &opts).unwrap_err();
        assert_eq!(e.to_string(), "unknown field 'bogus'; available: path,size,mtime");
    }

    #[test]
    fn unknown_total_with_more_rows_uses_the_open_footer() {
        let rows: Vec<Vec<Cell>> = (0..20).map(|i| vec![Cell::Count(i)]).collect();
        let t = Table::new(&["n"], rows).with_noun(Noun::ENTRY).with_more(true);
        let s = render(&t, &Options::default()).unwrap();
        assert_eq!(s.lines().last().unwrap(), "20+ entries; more: --offset 20");
        let t = t.with_offset(20);
        let s = render(&t, &Options::default()).unwrap();
        assert_eq!(s.lines().last().unwrap(), "40+ entries; more: --offset 40");
        let v: serde_json::Value =
            serde_json::from_str(&render(&t, &Options { format: Format::Json, ..Default::default() }).unwrap()).unwrap();
        assert!(v["total"].is_null());
        assert_eq!(v["more"], true);
        assert_eq!(v["next_offset"], 40);
        // Without the flag the count is exact.
        let t = Table::new(&["n"], vec![vec![Cell::Count(1)], vec![Cell::Count(2)]]).with_noun(Noun::ENTRY);
        assert_eq!(render(&t, &Options::default()).unwrap().lines().last().unwrap(), "2 entries");
    }

    #[test]
    fn rows_without_footer() {
        let s = render_rows(&sample(), &Options { limit: 2, root: Some("/r".into()), ..Default::default() }).unwrap();
        assert_eq!(s.lines().count(), 2);
        assert!(!s.contains("matches"));
    }

    #[test]
    fn tabs_in_names_cannot_break_columns() {
        let t = Table::new(&["name"], vec![vec![Cell::Text("a\tb\nc".into())]]);
        assert_eq!(render(&t, &Options::default()).unwrap(), "a b c\n1 match\n");
    }

    #[test]
    fn json_fallback() {
        let opts = Options { root: Some("/r".into()), format: Format::Json, limit: 2, ..Default::default() };
        let s = render(&sample(), &opts).unwrap();
        // Compared as values: key order depends on whether another crate in the build turns on
        // serde_json's `preserve_order`, so the text of the object is not stable across builds.
        assert!(s.ends_with('\n'));
        let got: serde_json::Value = serde_json::from_str(&s).unwrap();
        let want = serde_json::json!({
            "columns": ["path", "size", "mtime"],
            "more": true,
            "next_offset": 2,
            "offset": 0,
            "rows": [["target/", 19327352832u64, "2023-11-14"], ["node_modules/", 1288490189u64, "2023-11-15"]],
            "total": 3
        });
        assert_eq!(got, want);
        let opts = Options { format: Format::Json, fields: vec!["size".into()], ..Default::default() };
        let v: serde_json::Value = serde_json::from_str(&render(&sample(), &opts).unwrap()).unwrap();
        assert_eq!(v["more"], false);
        assert!(v["next_offset"].is_null());
        assert_eq!(v["columns"], serde_json::json!(["size"]));
    }

    #[test]
    fn delta_and_time_cells() {
        let t = Table::new(
            &["delta", "when"],
            vec![vec![Cell::Delta(-356_515_840), Cell::Time(1_700_000_000)], vec![Cell::Delta(0), Cell::Empty]],
        );
        assert_eq!(render(&t, &Options::default()).unwrap(), "-340M\t2023-11-14 22:13\n0B\t\n2 matches\n");
    }
}
