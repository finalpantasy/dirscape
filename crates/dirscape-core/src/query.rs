//! Query language AST and parser signature (shared by CLI, UI, MCP, service).
//!
//! Example: `report ext:pdf size:>10mb modified:<7d in:A:\dev !node_modules dupe: path:"\target\"
//! regex:^a.*z$`
//!
//! Grammar (the `dirscape-core` owner implements `parse` to exactly this):
//!
//! * Whitespace between terms = AND. `|` = OR. AND binds tighter than OR
//!   (`a b | c d` = `(a b) | (c d)`). `!term` = NOT. `( ... )` groups.
//! * A bare word or `"quoted phrase"` = case-insensitive substring match on the NAME.
//!   A bare word containing `*` or `?` is a glob on the name.
//! * `key:value` predicates (key case-insensitive):
//!   - `name:` (like a bare word), `exact:`, `startswith:`, `endswith:`, `regex:`
//!     (Rust regex on the name), `path:` (substring of the FULL path; `regex` and glob rules
//!     the same as name when the value has `*`/`?`), `case:` (modifier: the NEXT name/path
//!     term is case-sensitive; `case:foo` = case-sensitive name substring `foo`).
//!   - `ext:pdf;jpg` (list, no dot, case-insensitive), `type:file|dir|link|file;dir`
//!   - `size:` and `allocated:` (alias `disk:`), numeric: `>10mb`, `>=1gb`, `<5kb`, `=0`,
//!     `1mb..5mb`, plain `1024`. Units b kb mb gb tb (and kib.. same), 1024-based,
//!     decimals allowed (`1.5gb`). `empty` = `=0`.
//!   - `modified:` / `created:` (alias `dm:` / `dc:`): `<7d` = within the last 7 days,
//!     `>30d` = older than 30 days, `>=2025-01-01`, `2025-01-01..2025-02-01`, `today`,
//!     `yesterday`. Units s, m (minutes), h, d, w, mo (30 d), y (365 d).
//!   - `in:<dir>` (entry is below the directory, any depth; path may be quoted),
//!     `parent:<dir>` (direct child), `depth:<=3`
//!   - `attr:` any of `h` hidden `s` system `r` readonly `c` cloud-only `l` link `x` unreadable
//!     (`!attr:h` = not hidden)
//!   - `dupe:` (no value): files that have at least one other file of the same size in the
//!     searched indexes (cheap candidate filter; hash confirmation is `dirscape-tools`).
//! * Extensions of this grammar (all additive):
//!   - A bare word containing a path separator is a substring match on the full PATH
//!     (`src\main`, or `src/main`: on Windows `/` is read as `\`). `C:\x` style words are
//!     paths, not an unknown `c:` key.
//!   - `path:regex:<re>` is a regex on the full path.
//!   - `today` / `yesterday` are UTC calendar days (`TimeSpec::DayStart`).
//!   - `type:` also accepts `folder`, `directory`, `symlink`; `ext:` also accepts `,` and a
//!     leading dot (`ext:.pdf`).
//! * Anything the parser cannot read is a `ParseError` with a character position; there is no
//!   silent fallback. An empty query parses to `Expr::All`.

use crate::ids::EntryFlags;
use crate::util::Micros;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Query {
    /// The original text (for echoing and history).
    pub raw: String,
    pub expr: Expr,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Expr {
    /// Matches everything (empty query).
    All,
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    Pred(Predicate),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Predicate {
    /// Match against the entry name.
    Name(TextMatch),
    /// Match against the full path.
    Path(TextMatch),
    /// Lowercase extensions without the dot; matches any.
    Ext(Vec<String>),
    /// Logical size in bytes.
    Size(NumRange),
    /// Allocated (on-disk) size in bytes.
    Allocated(NumRange),
    Modified(TimeRange),
    Created(TimeRange),
    /// Anywhere below this directory.
    In(PathBuf),
    /// Direct child of this directory.
    Parent(PathBuf),
    Kind(Vec<KindFilter>),
    /// Entry has ALL of these flags (use `Expr::Not` for absence).
    Attr(EntryFlags),
    /// Depth below the index root (root = 0).
    Depth(NumRange),
    /// Has another file with the same logical size (and size > 0).
    Dupe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KindFilter {
    File,
    Dir,
    Link,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextMatch {
    pub pattern: String,
    pub mode: MatchMode,
    pub case_sensitive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MatchMode {
    Substring,
    Exact,
    Prefix,
    Suffix,
    /// `*` and `?` wildcards over the whole text.
    Glob,
    /// Rust `regex` syntax, unanchored.
    Regex,
}

/// Inclusive numeric range; `None` side = unbounded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NumRange {
    pub min: Option<u64>,
    pub max: Option<u64>,
}

impl NumRange {
    pub fn contains(&self, v: u64) -> bool {
        self.min.is_none_or(|m| v >= m) && self.max.is_none_or(|m| v <= m)
    }
}

/// A point in time, resolved at search time against `SearchOptions::now`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeSpec {
    Absolute(Micros),
    /// This long before `now`.
    Ago(Micros),
    /// Midnight (UTC) at the start of the day `days_ago` days before `now`'s day
    /// (0 = today). Used by `today` / `yesterday`.
    DayStart { days_ago: u32 },
}

impl TimeSpec {
    pub fn resolve(self, now: Micros) -> Micros {
        match self {
            TimeSpec::Absolute(t) => t,
            TimeSpec::Ago(d) => now.saturating_sub(d),
            TimeSpec::DayStart { days_ago } => {
                let today = now - now.rem_euclid(DAY);
                today.saturating_sub(i64::from(days_ago).saturating_mul(DAY))
            }
        }
    }
}

/// Inclusive time range; entries with unknown time (0) never match a bounded range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeRange {
    /// Time must be >= this.
    pub from: Option<TimeSpec>,
    /// Time must be <= this.
    pub to: Option<TimeSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error("query error at {pos}: {message}")]
pub struct ParseError {
    /// Character offset into the input.
    pub pos: usize,
    pub message: String,
}

/// Parse query text. Pure; no I/O.
pub fn parse(input: &str) -> Result<Query, ParseError> {
    let toks = lex(input)?;
    let mut p = Parser { toks, i: 0, case_next: None, end: input.chars().count() };
    let expr = if p.toks.is_empty() { Expr::All } else { p.or_expr()? };
    if let Some(t) = p.toks.get(p.i) {
        return Err(err(t.pos, "unexpected ')'"));
    }
    if let Some(pos) = p.case_next {
        return Err(err(pos, "case: must be followed by a name or path term"));
    }
    Ok(Query { raw: input.to_string(), expr })
}

const SEC: i64 = 1_000_000;
const DAY: i64 = 86_400 * SEC;

fn err(pos: usize, message: impl Into<String>) -> ParseError {
    ParseError { pos, message: message.into() }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Or,
    Not,
    Open,
    Close,
    /// One term. `text` has quotes removed; `quoted_from` is the byte offset in `text` where the
    /// first quoted part starts (`usize::MAX` = none), so `"a:b"` is not read as a key.
    Word { text: String, quoted_from: usize },
}

#[derive(Debug, Clone)]
struct Token {
    tok: Tok,
    /// Character offset of the token start.
    pos: usize,
}

fn lex(input: &str) -> Result<Vec<Token>, ParseError> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut depth = 0usize;
    // `!` and `(` are operators only where a term may start.
    let mut at_term_start = true;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            at_term_start = true;
            continue;
        }
        match c {
            '|' => {
                out.push(Token { tok: Tok::Or, pos: i });
                i += 1;
                at_term_start = true;
                continue;
            }
            '(' if at_term_start => {
                out.push(Token { tok: Tok::Open, pos: i });
                depth += 1;
                i += 1;
                continue;
            }
            ')' if depth > 0 => {
                out.push(Token { tok: Tok::Close, pos: i });
                depth -= 1;
                i += 1;
                at_term_start = true;
                continue;
            }
            ')' => return Err(err(i, "unexpected ')'")),
            '!' if at_term_start => {
                out.push(Token { tok: Tok::Not, pos: i });
                i += 1;
                continue;
            }
            _ => {}
        }
        // A word: runs to whitespace, `|`, or a `)` closing an open group. Quoted parts may hold
        // anything.
        let start = i;
        let mut text = String::new();
        let mut quoted_from = usize::MAX;
        // Parentheses opened inside the word (`foo(1)`) are literal and close inside it.
        let mut inner = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if c.is_whitespace() || c == '|' || (c == ')' && inner == 0 && depth > 0) {
                break;
            }
            if c == '(' {
                inner += 1;
            } else if c == ')' {
                inner = inner.saturating_sub(1);
            }
            if c == '"' {
                let q = i;
                i += 1;
                if quoted_from == usize::MAX {
                    quoted_from = text.len();
                }
                loop {
                    match chars.get(i) {
                        None => return Err(err(q, "unterminated quote")),
                        Some('"') => {
                            i += 1;
                            break;
                        }
                        Some(&ch) => {
                            text.push(ch);
                            i += 1;
                        }
                    }
                }
                continue;
            }
            text.push(c);
            i += 1;
        }
        out.push(Token { tok: Tok::Word { text, quoted_from }, pos: start });
        at_term_start = false;
    }
    Ok(out)
}

struct Parser {
    toks: Vec<Token>,
    i: usize,
    /// Position of a pending `case:` modifier.
    case_next: Option<usize>,
    end: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.i).map(|t| &t.tok)
    }
    fn pos(&self) -> usize {
        self.toks.get(self.i).map(|t| t.pos).unwrap_or(self.end)
    }

    fn or_expr(&mut self) -> Result<Expr, ParseError> {
        let mut alts = vec![self.and_expr()?];
        while self.peek() == Some(&Tok::Or) {
            self.i += 1;
            alts.push(self.and_expr()?);
        }
        Ok(if alts.len() == 1 { alts.pop().unwrap_or(Expr::All) } else { Expr::Or(alts) })
    }

    fn and_expr(&mut self) -> Result<Expr, ParseError> {
        let mut terms = Vec::new();
        while let Some(t) = self.peek() {
            if matches!(t, Tok::Or | Tok::Close) {
                break;
            }
            if let Some(e) = self.unary()? {
                terms.push(e);
            }
        }
        if let (true, Some(p)) = (terms.is_empty(), self.case_next) {
            return Err(err(p, "case: must be followed by a name or path term"));
        }
        match terms.len() {
            0 => Err(err(self.pos(), "expected a search term")),
            1 => Ok(terms.pop().unwrap_or(Expr::All)),
            _ => Ok(Expr::And(terms)),
        }
    }

    /// One unary term; `None` for a bare `case:` modifier (it applies to the next term).
    fn unary(&mut self) -> Result<Option<Expr>, ParseError> {
        let Some(tok) = self.toks.get(self.i).cloned() else {
            return Err(err(self.end, "expected a search term"));
        };
        self.i += 1;
        match tok.tok {
            Tok::Not => {
                let pos = self.pos();
                match self.peek() {
                    None | Some(Tok::Or) | Some(Tok::Close) => {
                        Err(err(pos, "'!' must be followed by a term"))
                    }
                    _ => match self.unary()? {
                        Some(e) => Ok(Some(Expr::Not(Box::new(e)))),
                        None => Err(err(pos, "'!' cannot negate a bare case: modifier")),
                    },
                }
            }
            Tok::Open => {
                if self.peek() == Some(&Tok::Close) {
                    return Err(err(tok.pos, "empty group"));
                }
                let e = self.or_expr()?;
                if self.peek() != Some(&Tok::Close) {
                    return Err(err(tok.pos, "unclosed '('"));
                }
                self.i += 1;
                Ok(Some(e))
            }
            Tok::Close | Tok::Or => Err(err(tok.pos, "expected a search term")),
            Tok::Word { text, quoted_from } => self.word(&text, quoted_from, tok.pos),
        }
    }

    fn take_case(&mut self) -> bool {
        self.case_next.take().is_some()
    }

    fn text(&mut self, pattern: String, mode: MatchMode) -> TextMatch {
        TextMatch { pattern, mode, case_sensitive: self.take_case() }
    }

    fn word(&mut self, text: &str, quoted_from: usize, pos: usize) -> Result<Option<Expr>, ParseError> {
        // `key:` only when the key is plain letters before any quote.
        if let Some(colon) = text.find(':') {
            let key = &text[..colon];
            let value_pos = pos + key.chars().count() + 1;
            let is_key = colon > 0
                && colon <= quoted_from
                && key.chars().all(|c| c.is_ascii_alphabetic());
            let drive_like = key.len() == 1 && {
                let rest = &text[colon + 1..];
                rest.is_empty() || rest.starts_with('\\') || rest.starts_with('/')
            };
            if is_key && !drive_like {
                let value = &text[colon + 1..];
                return self.keyed(&key.to_ascii_lowercase(), value, pos, value_pos);
            }
        }
        if text.is_empty() {
            return Err(err(pos, "empty phrase"));
        }
        Ok(Some(Expr::Pred(self.bare(text))))
    }

    /// A bare word or phrase: glob if it has wildcards, path if it has a separator, else name.
    fn bare(&mut self, text: &str) -> Predicate {
        let wild = text.contains(['*', '?']);
        let mode = if wild { MatchMode::Glob } else { MatchMode::Substring };
        if has_separator(text) {
            let t = self.text(normalize_seps(text), mode);
            Predicate::Path(t)
        } else {
            Predicate::Name(self.text(text.to_string(), mode))
        }
    }

    fn keyed(
        &mut self,
        key: &str,
        value: &str,
        pos: usize,
        vpos: usize,
    ) -> Result<Option<Expr>, ParseError> {
        let need = |v: &str| -> Result<(), ParseError> {
            if v.is_empty() { Err(err(vpos, format!("{key}: needs a value"))) } else { Ok(()) }
        };
        let pred = match key {
            "case" => {
                if value.is_empty() {
                    if self.case_next.is_some() {
                        return Err(err(pos, "case: given twice"));
                    }
                    self.case_next = Some(pos);
                    return Ok(None);
                }
                self.case_next = Some(pos);
                Predicate::Name(self.text(value.to_string(), wild_mode(value)))
            }
            "name" => {
                need(value)?;
                Predicate::Name(self.text(value.to_string(), wild_mode(value)))
            }
            "exact" => {
                need(value)?;
                Predicate::Name(self.text(value.to_string(), MatchMode::Exact))
            }
            "startswith" => {
                need(value)?;
                Predicate::Name(self.text(value.to_string(), MatchMode::Prefix))
            }
            "endswith" => {
                need(value)?;
                Predicate::Name(self.text(value.to_string(), MatchMode::Suffix))
            }
            "regex" => {
                need(value)?;
                check_regex(value, vpos)?;
                Predicate::Name(self.text(value.to_string(), MatchMode::Regex))
            }
            "path" => {
                need(value)?;
                if let Some(re) = value.strip_prefix("regex:") {
                    need(re)?;
                    check_regex(re, vpos + 6)?;
                    Predicate::Path(self.text(re.to_string(), MatchMode::Regex))
                } else {
                    Predicate::Path(self.text(normalize_seps(value), wild_mode(value)))
                }
            }
            "ext" => {
                need(value)?;
                let mut exts = Vec::new();
                for part in value.split([';', ',']) {
                    let e = part.trim().trim_start_matches('.');
                    if e.is_empty() {
                        return Err(err(vpos, "ext: has an empty extension"));
                    }
                    exts.push(crate::util::fold_name(e));
                }
                Predicate::Ext(exts)
            }
            "type" => {
                need(value)?;
                let mut kinds = Vec::new();
                for part in value.split([';', ',']) {
                    kinds.push(match part.to_ascii_lowercase().as_str() {
                        "file" | "f" => KindFilter::File,
                        "dir" | "folder" | "directory" | "d" => KindFilter::Dir,
                        "link" | "symlink" | "l" => KindFilter::Link,
                        _ => return Err(err(vpos, format!("unknown type '{part}'"))),
                    });
                }
                Predicate::Kind(kinds)
            }
            "size" => Predicate::Size(parse_num(value, vpos, true)?),
            "allocated" | "disk" => Predicate::Allocated(parse_num(value, vpos, true)?),
            "depth" => Predicate::Depth(parse_num(value, vpos, false)?),
            "modified" | "dm" => Predicate::Modified(parse_time(value, vpos)?),
            "created" | "dc" => Predicate::Created(parse_time(value, vpos)?),
            "in" => {
                need(value)?;
                Predicate::In(PathBuf::from(normalize_seps(value)))
            }
            "parent" => {
                need(value)?;
                Predicate::Parent(PathBuf::from(normalize_seps(value)))
            }
            "attr" => {
                need(value)?;
                let mut f = EntryFlags::EMPTY;
                for (k, c) in value.chars().enumerate() {
                    f.insert(match c.to_ascii_lowercase() {
                        'h' => EntryFlags::HIDDEN,
                        's' => EntryFlags::SYSTEM,
                        'r' => EntryFlags::READONLY,
                        'c' => EntryFlags::CLOUD_ONLY,
                        'l' => EntryFlags::SYMLINK,
                        'x' => EntryFlags::UNREADABLE,
                        _ => return Err(err(vpos + k, format!("unknown attribute '{c}'"))),
                    });
                }
                Predicate::Attr(f)
            }
            "dupe" => {
                if !value.is_empty() {
                    return Err(err(vpos, "dupe: takes no value"));
                }
                Predicate::Dupe
            }
            _ => return Err(err(pos, format!("unknown key '{key}:'"))),
        };
        Ok(Some(Expr::Pred(pred)))
    }
}

fn wild_mode(v: &str) -> MatchMode {
    if v.contains(['*', '?']) { MatchMode::Glob } else { MatchMode::Substring }
}

fn has_separator(s: &str) -> bool {
    s.contains('/') || (cfg!(windows) && s.contains('\\'))
}

/// Platform separators: on Windows `/` becomes `\`.
fn normalize_seps(s: &str) -> String {
    if cfg!(windows) { s.replace('/', "\\") } else { s.to_string() }
}

fn check_regex(re: &str, pos: usize) -> Result<(), ParseError> {
    regex::bytes::RegexBuilder::new(re)
        .size_limit(1 << 22)
        .build()
        .map(|_| ())
        .map_err(|e| err(pos, format!("bad regex: {e}")))
}

/// Split `v` at a leading comparison operator.
fn split_op(v: &str) -> (&str, &str) {
    for op in [">=", "<=", ">", "<", "="] {
        if let Some(rest) = v.strip_prefix(op) {
            return (op, rest);
        }
    }
    ("", v)
}

/// A non-negative decimal number with an optional unit suffix (bytes, 1024-based).
fn parse_amount(s: &str, pos: usize, units: bool) -> Result<u64, ParseError> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = (&s[..split], s[split..].to_ascii_lowercase());
    if num.is_empty() || num.chars().filter(|&c| c == '.').count() > 1 || num == "." {
        return Err(err(pos, format!("expected a number, found '{s}'")));
    }
    let mult: u64 = match unit.as_str() {
        "" | "b" => 1,
        _ if !units => return Err(err(pos, format!("unexpected unit '{unit}'"))),
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return Err(err(pos + split, format!("unknown unit '{unit}'"))),
    };
    let too_big = || err(pos, "number too large");
    if let Some((whole, frac)) = num.split_once('.') {
        let whole: u64 = if whole.is_empty() { 0 } else { whole.parse().map_err(|_| too_big())? };
        let base = whole.checked_mul(mult).ok_or_else(too_big)?;
        // Fraction: exact for up to 9 digits, then truncated.
        let digits: String = frac.chars().take(9).collect();
        let scale = 10u128.pow(digits.len() as u32);
        let f: u128 = if digits.is_empty() { 0 } else { digits.parse().map_err(|_| too_big())? };
        let extra = (f * u128::from(mult) / scale) as u64;
        base.checked_add(extra).ok_or_else(too_big)
    } else {
        let n: u64 = num.parse().map_err(|_| too_big())?;
        n.checked_mul(mult).ok_or_else(too_big)
    }
}

/// `>10mb`, `>=1gb`, `<5kb`, `=0`, `1mb..5mb`, `1024`, `empty`.
fn parse_num(v: &str, pos: usize, units: bool) -> Result<NumRange, ParseError> {
    if v.is_empty() {
        return Err(err(pos, "expected a number or range"));
    }
    if units && v.eq_ignore_ascii_case("empty") {
        return Ok(NumRange { min: Some(0), max: Some(0) });
    }
    if let Some((a, b)) = v.split_once("..") {
        let min = if a.is_empty() { None } else { Some(parse_amount(a, pos, units)?) };
        let max = if b.is_empty() { None } else { Some(parse_amount(b, pos + a.len() + 2, units)?) };
        if min.is_none() && max.is_none() {
            return Err(err(pos, "range needs at least one end"));
        }
        return Ok(NumRange { min, max });
    }
    let (op, rest) = split_op(v);
    let n = parse_amount(rest, pos + op.len(), units)?;
    Ok(match op {
        ">" => NumRange { min: Some(n.saturating_add(1)), max: None },
        ">=" => NumRange { min: Some(n), max: None },
        // `<0` matches nothing: an empty range.
        "<" => match n.checked_sub(1) {
            Some(m) => NumRange { min: None, max: Some(m) },
            None => NumRange { min: Some(1), max: Some(0) },
        },
        "<=" => NumRange { min: None, max: Some(n) },
        _ => NumRange { min: Some(n), max: Some(n) },
    })
}

/// A relative duration like `7d`, `1.5h`, `2mo`.
fn parse_duration(s: &str) -> Option<i64> {
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (num, unit) = (&s[..split], s[split..].to_ascii_lowercase());
    if num.is_empty() {
        return None;
    }
    let n: f64 = num.parse().ok()?;
    let unit_s: f64 = match unit.as_str() {
        "s" | "sec" | "secs" => 1.0,
        "m" | "min" | "mins" => 60.0,
        "h" | "hr" | "hrs" => 3600.0,
        "d" | "day" | "days" => 86_400.0,
        "w" | "wk" | "week" | "weeks" => 7.0 * 86_400.0,
        "mo" | "month" | "months" => 30.0 * 86_400.0,
        "y" | "yr" | "year" | "years" => 365.0 * 86_400.0,
        _ => return None,
    };
    let us = n * unit_s * 1e6;
    (us.is_finite() && (0.0..9.0e18).contains(&us)).then_some(us as i64)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYY-MM-DD` or `YYYY-MM-DD[T ]HH:MM[:SS]` (UTC). Returns (start, length of the period).
fn parse_date(s: &str) -> Option<(i64, i64)> {
    let (date, time) = match s.find(['T', 't']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let mut it = date.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() || !(1..=9999).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let dim = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if d == 0 || d > dim[(m - 1) as usize] {
        return None;
    }
    let day = days_from_civil(y, m, d) * DAY;
    let Some(t) = time else { return Some((day, DAY)) };
    let parts: Vec<&str> = t.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let h: i64 = parts[0].parse().ok()?;
    let mi: i64 = parts[1].parse().ok()?;
    let sec: i64 = if parts.len() == 3 { parts[2].parse().ok()? } else { 0 };
    if !(0..24).contains(&h) || !(0..60).contains(&mi) || !(0..60).contains(&sec) {
        return None;
    }
    let unit = if parts.len() == 3 { SEC } else { 60 * SEC };
    Some((day + (h * 3600 + mi * 60 + sec) * SEC, unit))
}

/// One end of a time comparison.
enum TimeVal {
    /// Relative age.
    Age(i64),
    /// Absolute period: [start, start + len).
    Period(i64, i64),
    /// A calendar day relative to now (0 = today).
    Day(u32),
}

fn parse_time_val(s: &str, pos: usize) -> Result<TimeVal, ParseError> {
    let l = s.to_ascii_lowercase();
    if l == "today" {
        return Ok(TimeVal::Day(0));
    }
    if l == "yesterday" {
        return Ok(TimeVal::Day(1));
    }
    if let Some(d) = parse_duration(&l) {
        return Ok(TimeVal::Age(d));
    }
    if let Some((start, len)) = parse_date(s) {
        return Ok(TimeVal::Period(start, len));
    }
    Err(err(pos, format!("expected a time like 7d, 2025-01-01, today; found '{s}'")))
}

/// `<7d`, `>30d`, `>=2025-01-01`, `2025-01-01..2025-02-01`, `today`, `yesterday`.
fn parse_time(v: &str, pos: usize) -> Result<TimeRange, ParseError> {
    use TimeSpec::*;
    if v.is_empty() {
        return Err(err(pos, "expected a time or range"));
    }
    if let Some((a, b)) = v.split_once("..") {
        let from = if a.is_empty() { None } else { Some(parse_time_val(a, pos)?) };
        let to = if b.is_empty() { None } else { Some(parse_time_val(b, pos + a.len() + 2)?) };
        // For ages, the larger age is the earlier bound.
        let (from, to) = match (&from, &to) {
            (Some(TimeVal::Age(x)), Some(TimeVal::Age(y))) if x < y => (to, from),
            _ => (from, to),
        };
        let lo = from.map(|t| match t {
            TimeVal::Age(d) => Ago(d),
            TimeVal::Period(s, _) => Absolute(s),
            TimeVal::Day(n) => DayStart { days_ago: n },
        });
        let hi = to.map(|t| match t {
            TimeVal::Age(d) => Ago(d),
            TimeVal::Period(s, l) => Absolute(s + l - 1),
            TimeVal::Day(0) => Ago(0),
            TimeVal::Day(n) => DayStart { days_ago: n - 1 },
        });
        if lo.is_none() && hi.is_none() {
            return Err(err(pos, "range needs at least one end"));
        }
        return Ok(TimeRange { from: lo, to: hi });
    }
    let (op, rest) = split_op(v);
    let t = parse_time_val(rest, pos + op.len())?;
    Ok(match (op, t) {
        // Ages: `<7d` = newer than 7 days ago; `>7d` = older.
        ("<" | "<=" | "=" | "", TimeVal::Age(d)) => TimeRange { from: Some(Ago(d)), to: None },
        (_, TimeVal::Age(d)) => TimeRange { from: None, to: Some(Ago(d)) },
        // Calendar days.
        ("" | "=" | ">=", TimeVal::Day(n)) => TimeRange {
            from: Some(DayStart { days_ago: n }),
            to: if n == 0 || op == ">=" { None } else { Some(DayStart { days_ago: n - 1 }) },
        },
        (">", TimeVal::Day(0)) => TimeRange { from: Some(Ago(0)), to: None },
        (">", TimeVal::Day(n)) => TimeRange { from: Some(DayStart { days_ago: n - 1 }), to: None },
        ("<", TimeVal::Day(n)) => TimeRange { from: None, to: Some(DayStart { days_ago: n }) },
        (_, TimeVal::Day(0)) => TimeRange { from: None, to: None },
        (_, TimeVal::Day(n)) => TimeRange { from: None, to: Some(DayStart { days_ago: n - 1 }) },
        // Absolute periods.
        ("" | "=", TimeVal::Period(s, l)) => {
            TimeRange { from: Some(Absolute(s)), to: Some(Absolute(s + l - 1)) }
        }
        (">=", TimeVal::Period(s, _)) => TimeRange { from: Some(Absolute(s)), to: None },
        (">", TimeVal::Period(s, l)) => TimeRange { from: Some(Absolute(s + l)), to: None },
        ("<", TimeVal::Period(s, _)) => TimeRange { from: None, to: Some(Absolute(s - 1)) },
        (_, TimeVal::Period(s, l)) => TimeRange { from: None, to: Some(Absolute(s + l - 1)) },
    })
}

#[cfg(test)]
mod tests;
