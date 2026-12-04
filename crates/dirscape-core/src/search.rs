//! Search: compile a `Query` once, then scan each index in parallel.
//!
//! # How a search runs
//!
//! 1. The query becomes a predicate tree (`Node`) with regexes and `memmem` finders built once.
//!    AND children are reordered cheapest-first.
//! 2. A *driver* picks the candidates; every candidate is then checked against the whole tree,
//!    so drivers only have to be supersets:
//!    * a needle driver: the most selective literal that every match must contain (from a name
//!      term, a glob, the required literals of a regex, or `ext:` as `.ext\0`), searched over
//!      the name blob in parallel chunks: `memchr::memmem` when case-sensitive, otherwise the
//!      ASCII case-insensitive `ci::CiFinder` (a name's fold is its ASCII lowercase unless it is
//!      `F_SPECIAL`). `\0` separators turn exact/prefix/suffix into plain needles (`\0name\0`,
//!      `\0pre`, `suf\0`). Hits map back to entries through the group offsets and name
//!      lengths. Entries renamed or created since the last reorganize, and special names the
//!      blob cannot answer for (every special name for a non-ASCII needle, `F_FOLD_ASCII` ones
//!      for an ASCII needle), are checked individually against their stored fold;
//!    * a subtree driver for `in:` / `parent:` when that subtree is small;
//!    * otherwise a parallel scan over all slots.
//! 3. Each chunk keeps its best `offset + limit` hits (partial selection), then the chunks and
//!    the indexes are merged and sorted. `total_matches` is exact.
//!
//! Relevance score = `class << 24 | (0xFF_FFFF - path length)` where class is 3 for an exact
//! name match of the first plain name term, 2 for a prefix, 1 for a substring, 0 otherwise
//! (matched through the path or other terms); ties go to the name, then (volume, id).

use crate::error::{Error, Result};
use crate::ids::{EntryFlags, EntryId, VolumeId};
use crate::ci::{self, CiFinder};
use crate::index::{F_DELETED, F_DIR, F_FOLD_ASCII, F_PUBLIC, F_RELOCATED, F_SPECIAL, Index, NAME_GROUP};
use crate::query::{Expr, KindFilter, MatchMode, NumRange, Predicate, Query, TextMatch, TimeRange};
use crate::util::{CancelToken, Micros, fold_name};
use memchr::memmem;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortKey {
    /// Best match first: exact name > prefix > substring > path-only match; ties by shorter
    /// path then name. Descending order of score unless `descending` is false.
    Relevance,
    Name,
    Path,
    Size,
    Allocated,
    Modified,
    Created,
}

#[derive(Clone, Debug)]
pub struct SearchOptions {
    pub limit: usize,
    pub offset: usize,
    pub sort: SortKey,
    /// Relevance and the numeric/time keys default to descending (largest/newest/best first);
    /// Name and Path to ascending. Set this to flip the default.
    pub reverse: bool,
    /// "Now" for relative time terms (`modified:<7d`). Explicit so results are deterministic.
    pub now: Micros,
    /// Include directories in results (default true).
    pub include_dirs: bool,
}

impl SearchOptions {
    pub fn new(now: Micros) -> Self {
        SearchOptions {
            limit: 100,
            offset: 0,
            sort: SortKey::Relevance,
            reverse: false,
            now,
            include_dirs: true,
        }
    }
}

/// One matching entry. Resolve names/paths/sizes through the owning `Index` while still holding
/// the read lock it was searched under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    pub volume: VolumeId,
    pub id: EntryId,
    /// Relevance score (higher = better); 0 when sorting by something else.
    pub score: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchResults {
    /// The requested page, already sorted.
    pub hits: Vec<Hit>,
    /// Total matching entries across all searched indexes (exact; the scan is not stopped
    /// early).
    pub total_matches: u64,
    pub elapsed: Duration,
}

/// Run a query over one or more volume indexes (the caller holds their read locks).
///
/// Parallel `memmem` scan over the case-folded name blob, column filters, exact totals, and
/// `cancel` checked per chunk (`Error::Cancelled`).
pub fn search(
    indexes: &[&Index],
    query: &Query,
    options: &SearchOptions,
    cancel: &CancelToken,
) -> Result<SearchResults> {
    let t0 = Instant::now();
    let plan = Plan::new(&query.expr, options)?;
    let dupes = if plan.needs_dupe { Some(dupe_sizes(indexes, cancel)?) } else { None };
    let want = options.offset.saturating_add(options.limit);
    let mut all: Vec<Cand> = Vec::new();
    let mut total = 0u64;
    for (vi, idx) in indexes.iter().enumerate() {
        let ctx = Ctx::new(idx, vi as u32, &plan, dupes.as_deref());
        let (cands, n) = ctx.run(want, indexes, cancel)?;
        total += n;
        all.extend(cands);
        keep_best(&mut all, want, &plan, indexes);
    }
    let cmp = |a: &Cand, b: &Cand| compare(a, b, &plan, indexes);
    all.sort_unstable_by(cmp);
    let hits = all
        .into_iter()
        .skip(options.offset)
        .take(options.limit)
        .map(|c| Hit {
            volume: indexes[c.vi as usize].info().id,
            id: EntryId(c.slot),
            score: if plan.sort == SortKey::Relevance { c.num as u32 } else { 0 },
        })
        .collect();
    Ok(SearchResults { hits, total_matches: total, elapsed: t0.elapsed() })
}

// ---------------------------------------------------------------------------------------------
// Compiled query
// ---------------------------------------------------------------------------------------------

/// A compiled text predicate (name or path).
struct Text {
    mode: MatchMode,
    cs: bool,
    /// Pattern bytes (folded unless case-sensitive).
    pat: Vec<u8>,
    /// Substring finder over already-folded (or, when `cs`, original) bytes.
    finder: memmem::Finder<'static>,
    /// Substring finder over un-lowered fold sources (`Index::fold_src`).
    cif: CiFinder,
    /// Glob (anchored, over folded/original bytes) or regex (over original bytes).
    re: Option<regex::bytes::Regex>,
}

impl Text {
    fn new(t: &TextMatch) -> Result<Text> {
        let pat = if t.case_sensitive { t.pattern.clone() } else { fold_name(&t.pattern) };
        let re = match t.mode {
            MatchMode::Glob => Some(glob_regex(&pat)?),
            MatchMode::Regex => Some(
                regex::bytes::RegexBuilder::new(&t.pattern)
                    .case_insensitive(!t.case_sensitive)
                    .size_limit(1 << 22)
                    .build()
                    .map_err(|e| Error::other(format!("bad regex: {e}")))?,
            ),
            _ => None,
        };
        let pat = pat.into_bytes();
        Ok(Text {
            mode: t.mode,
            cs: t.case_sensitive,
            finder: memmem::Finder::new(&pat).into_owned(),
            cif: CiFinder::new(&pat),
            pat,
            re,
        })
    }

    /// `bytes` is folded unless `cs` (for Regex: the original bytes).
    fn matches_folded(&self, bytes: &[u8]) -> bool {
        match self.mode {
            MatchMode::Substring => self.finder.find(bytes).is_some(),
            MatchMode::Exact => bytes == self.pat.as_slice(),
            MatchMode::Prefix => bytes.starts_with(&self.pat),
            MatchMode::Suffix => bytes.ends_with(&self.pat),
            MatchMode::Glob | MatchMode::Regex => self.re.as_ref().is_some_and(|r| r.is_match(bytes)),
        }
    }

    /// Name match. `bytes` is the original name when `cs` (or for Regex), otherwise its fold
    /// source, whose ASCII lowercase is the fold; `buf` is scratch space.
    fn matches(&self, bytes: &[u8], buf: &mut Vec<u8>) -> bool {
        if self.cs || self.mode == MatchMode::Regex {
            return self.matches_folded(bytes);
        }
        match self.mode {
            MatchMode::Substring => self.cif.find(bytes).is_some(),
            MatchMode::Exact => ci::eq(bytes, &self.pat),
            MatchMode::Prefix => ci::starts_with(bytes, &self.pat),
            MatchMode::Suffix => ci::ends_with(bytes, &self.pat),
            MatchMode::Glob | MatchMode::Regex => {
                buf.clear();
                ci::push_lower(buf, bytes);
                self.re.as_ref().is_some_and(|r| r.is_match(buf))
            }
        }
    }
}

/// `*` / `?` glob to an anchored regex.
fn glob_regex(pat: &str) -> Result<regex::bytes::Regex> {
    let mut re = String::from("(?s)^");
    let mut lit = String::new();
    for c in pat.chars() {
        if c == '*' || c == '?' {
            re.push_str(&regex::escape(&lit));
            lit.clear();
            re.push_str(if c == '*' { ".*" } else { "." });
        } else {
            lit.push(c);
        }
    }
    re.push_str(&regex::escape(&lit));
    re.push('$');
    regex::bytes::RegexBuilder::new(&re)
        .size_limit(1 << 22)
        .build()
        .map_err(|e| Error::other(format!("bad glob: {e}")))
}

enum P {
    Name(Text),
    /// Path text; for substring matches, `usize` is the per-index path cache slot.
    Path(Text, Option<usize>),
    Ext(Vec<Vec<u8>>),
    Size(NumRange),
    Alloc(NumRange),
    Modified(Option<i64>, Option<i64>),
    Created(Option<i64>, Option<i64>),
    /// Index into the per-index resolved directories.
    In(usize),
    Parent(usize),
    Kind(Vec<KindFilter>),
    Attr(u32),
    Depth(NumRange),
    Dupe,
}

enum Node {
    All,
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    P(P),
}

/// Rough per-entry cost, for ordering AND children.
fn cost(n: &Node) -> u32 {
    match n {
        Node::All => 0,
        Node::And(v) | Node::Or(v) => v.iter().map(cost).sum(),
        Node::Not(x) => cost(x),
        Node::P(p) => match p {
            P::Attr(_) | P::Kind(_) | P::Size(_) | P::Alloc(_) => 1,
            P::Modified(..) | P::Created(..) | P::Parent(_) | P::Dupe => 2,
            P::Ext(_) => 3,
            P::Name(t) => match t.mode {
                MatchMode::Glob | MatchMode::Regex => 8,
                _ => 4,
            },
            P::Depth(_) | P::In(_) => 5,
            P::Path(_, Some(_)) => 6,
            P::Path(..) => 12,
        },
    }
}

/// Where the candidates come from.
enum Driver {
    /// Needles (union) over the folded blob (`cs = false`) or the original blob.
    Needles { needles: Vec<Vec<u8>>, cs: bool },
    /// `in:` (`deep`) or `parent:` directory, by resolved-dir index.
    Subtree { dir: usize, deep: bool },
    Scan,
}

struct Plan {
    root: Node,
    sort: SortKey,
    reverse: bool,
    include_dirs: bool,
    /// Directories named by `in:` / `parent:`, resolved per index.
    dirs: Vec<std::path::PathBuf>,
    /// Patterns of path-substring terms (folded unless case-sensitive), cached per index.
    path_subs: Vec<(Vec<u8>, bool)>,
    needles: Option<(Vec<Vec<u8>>, bool)>,
    /// Top-level `in:`/`parent:` terms: (dir index, deep).
    subtrees: Vec<(usize, bool)>,
    /// First plain name term (pattern, case-sensitive) for the relevance class.
    primary: Option<(Vec<u8>, bool, CiFinder)>,
    needs_dupe: bool,
}

impl Plan {
    fn new(expr: &Expr, o: &SearchOptions) -> Result<Plan> {
        let mut plan = Plan {
            root: Node::All,
            sort: o.sort,
            reverse: o.reverse,
            include_dirs: o.include_dirs,
            dirs: Vec::new(),
            path_subs: Vec::new(),
            needles: None,
            subtrees: Vec::new(),
            primary: None,
            needs_dupe: false,
        };
        plan.root = plan.compile(expr, o.now)?;
        // Drivers and the relevance pattern come from the top-level positive terms only.
        let top: Vec<&Expr> = match expr {
            Expr::And(v) => v.iter().collect(),
            e => vec![e],
        };
        let mut best: Option<(usize, Vec<Vec<u8>>, bool)> = None;
        let mut dir_i = 0usize;
        for e in &top {
            let Expr::Pred(p) = e else {
                dir_i += count_dirs(e);
                continue;
            };
            match p {
                Predicate::In(_) | Predicate::Parent(_) => {
                    plan.subtrees.push((dir_i, matches!(p, Predicate::In(_))));
                    dir_i += 1;
                    continue;
                }
                Predicate::Name(t)
                    if plan.primary.is_none()
                        && matches!(
                            t.mode,
                            MatchMode::Substring | MatchMode::Exact | MatchMode::Prefix | MatchMode::Suffix
                        )
                    => {
                        let pat = if t.case_sensitive { t.pattern.clone() } else { fold_name(&t.pattern) };
                        let cif = CiFinder::new(pat.as_bytes());
                        plan.primary = Some((pat.into_bytes(), t.case_sensitive, cif));
                    }
                _ => {}
            }
            if let Some((needles, cs)) = needles_for(p) {
                let score = needles.iter().map(|n| n.iter().filter(|&&b| b != 0).count()).min().unwrap_or(0);
                if score > 0 && best.as_ref().is_none_or(|b| score > b.0) {
                    best = Some((score, needles, cs));
                }
            }
        }
        plan.needles = best.map(|b| (b.1, b.2));
        Ok(plan)
    }

    fn compile(&mut self, e: &Expr, now: Micros) -> Result<Node> {
        Ok(match e {
            Expr::All => Node::All,
            Expr::And(v) => {
                let mut kids = v.iter().map(|x| self.compile(x, now)).collect::<Result<Vec<_>>>()?;
                kids.sort_by_key(cost);
                Node::And(kids)
            }
            Expr::Or(v) => Node::Or(v.iter().map(|x| self.compile(x, now)).collect::<Result<_>>()?),
            Expr::Not(x) => Node::Not(Box::new(self.compile(x, now)?)),
            Expr::Pred(p) => Node::P(match p {
                Predicate::Name(t) => P::Name(Text::new(t)?),
                Predicate::Path(t) => {
                    let text = Text::new(t)?;
                    let cache = (t.mode == MatchMode::Substring).then(|| {
                        self.path_subs.push((text.pat.clone(), text.cs));
                        self.path_subs.len() - 1
                    });
                    P::Path(text, cache)
                }
                Predicate::Ext(v) => P::Ext(v.iter().map(|x| fold_name(x).into_bytes()).collect()),
                Predicate::Size(r) => P::Size(*r),
                Predicate::Allocated(r) => P::Alloc(*r),
                Predicate::Modified(t) => {
                    let (a, b) = resolve_time(t, now);
                    P::Modified(a, b)
                }
                Predicate::Created(t) => {
                    let (a, b) = resolve_time(t, now);
                    P::Created(a, b)
                }
                Predicate::In(d) => {
                    self.dirs.push(d.clone());
                    P::In(self.dirs.len() - 1)
                }
                Predicate::Parent(d) => {
                    self.dirs.push(d.clone());
                    P::Parent(self.dirs.len() - 1)
                }
                Predicate::Kind(k) => P::Kind(k.clone()),
                Predicate::Attr(f) => P::Attr(f.0 & F_PUBLIC),
                Predicate::Depth(r) => P::Depth(*r),
                Predicate::Dupe => {
                    self.needs_dupe = true;
                    P::Dupe
                }
            }),
        })
    }
}

/// Number of `in:`/`parent:` terms inside `e` (compile order), to keep indexes in step.
fn count_dirs(e: &Expr) -> usize {
    match e {
        Expr::All => 0,
        Expr::And(v) | Expr::Or(v) => v.iter().map(count_dirs).sum(),
        Expr::Not(x) => count_dirs(x),
        Expr::Pred(Predicate::In(_) | Predicate::Parent(_)) => 1,
        Expr::Pred(_) => 0,
    }
}

fn resolve_time(t: &TimeRange, now: Micros) -> (Option<i64>, Option<i64>) {
    (t.from.map(|x| x.resolve(now)), t.to.map(|x| x.resolve(now)))
}

/// Literals that every entry matching `p` must contain in its (folded unless `cs`) name
/// record, with `\0` marking record boundaries. `None` when there is no usable literal.
fn needles_for(p: &Predicate) -> Option<(Vec<Vec<u8>>, bool)> {
    let wrap = |pre: bool, lit: &[u8], post: bool| {
        let mut v = Vec::with_capacity(lit.len() + 2);
        if pre {
            v.push(0);
        }
        v.extend_from_slice(lit);
        if post {
            v.push(0);
        }
        v
    };
    let out = match p {
        Predicate::Name(t) => {
            let cs = t.case_sensitive;
            let pat = if cs { t.pattern.clone() } else { fold_name(&t.pattern) };
            let b = pat.as_bytes();
            let needles = match t.mode {
                MatchMode::Substring => vec![b.to_vec()],
                MatchMode::Exact => vec![wrap(true, b, true)],
                MatchMode::Prefix => vec![wrap(true, b, false)],
                MatchMode::Suffix => vec![wrap(false, b, true)],
                MatchMode::Glob => {
                    let parts: Vec<&str> = pat.split(['*', '?']).collect();
                    let last = parts.len() - 1;
                    let (i, lit) = parts.iter().enumerate().max_by_key(|(_, s)| s.len())?;
                    vec![wrap(i == 0, lit.as_bytes(), i == last)]
                }
                MatchMode::Regex => regex_literals(&t.pattern, cs)?,
            };
            (needles, cs)
        }
        Predicate::Ext(v) => (v.iter().map(|e| wrap(false, format!(".{}", fold_name(e)).as_bytes(), true)).collect(), false),
        _ => return None,
    };
    // A literal with an inner NUL, or an empty one, cannot drive the scan.
    let ok = out.0.iter().all(|n| {
        let inner = n.strip_prefix(&[0]).unwrap_or(n);
        let inner = inner.strip_suffix(&[0]).unwrap_or(inner);
        !inner.is_empty() && !inner.contains(&0)
    });
    ok.then_some(out)
}

/// Required literals of a regex (every match contains one of them), for the needle driver.
fn regex_literals(pattern: &str, cs: bool) -> Option<Vec<Vec<u8>>> {
    use regex_syntax::hir::literal::{ExtractKind, Extractor};
    let hir = regex_syntax::ParserBuilder::new().build().parse(pattern).ok()?;
    for kind in [ExtractKind::Prefix, ExtractKind::Suffix] {
        let seq = Extractor::new().kind(kind).extract(&hir);
        let Some(lits) = seq.literals() else { continue };
        if lits.is_empty() || lits.len() > 16 || lits.iter().any(|l| l.as_bytes().is_empty()) {
            continue;
        }
        let mut out = Vec::with_capacity(lits.len());
        for l in lits {
            let b = l.as_bytes();
            if cs {
                out.push(b.to_vec());
            } else {
                // Case-insensitive: only ASCII literals without letters whose simple case fold
                // has a non-ASCII partner (k: KELVIN SIGN, s: LONG S) fold safely to lowercase.
                if !b.is_ascii() || b.iter().any(|c| matches!(c.to_ascii_lowercase(), b'k' | b's')) {
                    return None;
                }
                out.push(b.to_ascii_lowercase());
            }
        }
        return Some(out);
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Per-index execution
// ---------------------------------------------------------------------------------------------

/// Per-directory facts for one path-substring pattern: does `path(dir) + sep` contain it, and
/// the last `pattern.len() - 1` bytes of `path(dir) + sep`.
struct PathCache {
    contains: Vec<bool>,
    /// (offset, length) of each directory's tail in `tails`, by rank.
    spans: Vec<(u32, u32)>,
    tails: Vec<u8>,
    root_path: Vec<u8>,
}

struct Ctx<'a> {
    idx: &'a Index,
    vi: u32,
    plan: &'a Plan,
    /// Resolved `in:`/`parent:` directories (`None` = not in this index).
    dirs: Vec<Option<u32>>,
    caches: Vec<PathCache>,
    dupes: Option<&'a [u64]>,
    sep: u8,
    /// Root path (original and folded) with a trailing separator.
    root_prefix: [Vec<u8>; 2],
    /// Root path (original and folded) as `Index::path(ROOT)` prints it.
    root_plain: [Vec<u8>; 2],
}

#[derive(Default)]
struct Scratch {
    buf: Vec<u8>,
    anc: Vec<u32>,
    /// Memo: directory slot -> length of its path below the root (Relevance scoring).
    plen: HashMap<u32, u32>,
    chain: Vec<u32>,
    /// `full_path` memo: the last path built (`pbuf`), for case mode `pcs`, with its ancestors
    /// root-side first (`pchain`) and the length of `pbuf` after each of them (`pends`).
    pbuf: Vec<u8>,
    pchain: Vec<u32>,
    pends: Vec<usize>,
    pcs: Option<bool>,
}

/// One match with its precomputed sort value.
struct Cand {
    vi: u32,
    slot: u32,
    /// Score, size, or time (by sort key).
    num: i128,
    /// Folded full path (Path sort only).
    text: Option<Box<[u8]>>,
}

fn sep_byte() -> u8 {
    if cfg!(windows) { b'\\' } else { b'/' }
}

impl<'a> Ctx<'a> {
    fn new(
        idx: &'a Index,
        vi: u32,
        plan: &'a Plan,
        dupes: Option<&'a [u64]>,
    ) -> Ctx<'a> {
        let sep = sep_byte();
        let root = idx.info().root_path.to_string_lossy().into_owned();
        let mut prefix = root.clone().into_bytes();
        if prefix.last() != Some(&sep) && prefix.last() != Some(&b'/') {
            prefix.push(sep);
        }
        let folded_prefix = fold_name(&String::from_utf8_lossy(&prefix)).into_bytes();
        let root_plain = [root.clone().into_bytes(), fold_name(&root).into_bytes()];
        let dirs = plan
            .dirs
            .iter()
            .map(|p| idx.lookup(p).filter(|d| idx.dir_slot(d.0)).map(|d| d.0))
            .collect();
        let mut ctx = Ctx {
            idx,
            vi,
            plan,
            dirs,
            caches: Vec::new(),
            dupes,
            sep,
            root_prefix: [prefix, folded_prefix],
            root_plain,
        };
        ctx.caches = plan.path_subs.iter().map(|(p, cs)| ctx.build_cache(p, *cs)).collect();
        ctx
    }

    fn root_bytes(&self, cs: bool) -> &[u8] {
        &self.root_prefix[usize::from(!cs)]
    }

    /// The original name when `cs`, otherwise its fold source (see `Text::matches`).
    fn name_for(&self, s: u32, cs: bool) -> &[u8] {
        if cs { self.idx.name_bytes(s) } else { self.idx.fold_src(s) }
    }

    /// Append the name (folded unless `cs`) to `out`.
    fn push_name(&self, s: u32, cs: bool, out: &mut Vec<u8>) {
        if cs {
            out.extend_from_slice(self.idx.name_bytes(s));
        } else {
            ci::push_lower(out, self.idx.fold_src(s));
        }
    }

    fn build_cache(&self, pat: &[u8], cs: bool) -> PathCache {
        let idx = self.idx;
        let k = pat.len().saturating_sub(1);
        let nd = idx.c.d_count.len();
        let mut contains = vec![false; nd];
        let mut tails: Vec<u8> = Vec::new();
        let mut spans: Vec<(u32, u32)> = vec![(0, 0); nd];
        let finder = memmem::Finder::new(pat);
        let rootp = self.root_bytes(cs).to_vec();
        let r0 = idx.rank(0);
        contains[r0] = finder.find(&rootp).is_some();
        let t0 = &rootp[rootp.len().saturating_sub(k)..];
        spans[r0] = (0, t0.len() as u32);
        tails.extend_from_slice(t0);
        // Visit directory slots straight from the directory bitset (no walk over files);
        // each one's unvisited ancestors are filled first, top-down.
        let mut done = vec![false; nd];
        done[r0] = true;
        let mut chain: Vec<u32> = Vec::new();
        let mut buf = Vec::new();
        let bits = idx.c.dir_bits.as_slice();
        for (w, &word) in bits.iter().enumerate() {
            let mut m = word;
            while m != 0 {
                let d = (w as u32) * 64 + m.trailing_zeros();
                m &= m - 1;
                if d as usize >= idx.slot_count() || done[idx.rank(d)] || idx.fl(d) & F_DELETED != 0 {
                    continue;
                }
                chain.clear();
                let mut cur = d;
                while cur != u32::MAX && idx.dir_slot(cur) && !done[idx.rank(cur)] && chain.len() <= nd {
                    chain.push(cur);
                    cur = idx.parent_slot(cur);
                }
                // `cur` is a finished directory (or, for a broken chain, nothing).
                let mut prev = (cur != u32::MAX && idx.dir_slot(cur)).then(|| idx.rank(cur));
                for &c in chain.iter().rev() {
                    let rc = idx.rank(c);
                    buf.clear();
                    let parent_contains = match prev {
                        Some(rp) => {
                            let (a, l) = spans[rp];
                            buf.extend_from_slice(&tails[a as usize..(a + l) as usize]);
                            contains[rp]
                        }
                        None => false,
                    };
                    self.push_name(c, cs, &mut buf);
                    buf.push(self.sep);
                    contains[rc] = parent_contains || finder.find(&buf).is_some();
                    let t = &buf[buf.len().saturating_sub(k)..];
                    spans[rc] = (tails.len() as u32, t.len() as u32);
                    tails.extend_from_slice(t);
                    done[rc] = true;
                    prev = Some(rc);
                }
            }
        }
        PathCache { contains, spans, tails, root_path: self.root_plain[usize::from(!cs)].clone() }
    }

    /// Full path bytes of `s` into `out` (folded unless `cs`).
    fn full_path(&self, s: u32, cs: bool, sc: &mut Scratch) {
        sc.anc.clear();
        let mut cur = s;
        while cur != 0 && sc.anc.len() <= self.idx.slot_count() {
            sc.anc.push(cur);
            cur = self.idx.parent_slot(cur);
            if cur == u32::MAX {
                break;
            }
        }
        sc.buf.clear();
        let root = self.root_bytes(cs);
        if sc.anc.is_empty() {
            // The root itself: its path without the added separator.
            sc.buf.extend_from_slice(&self.root_plain[usize::from(!cs)]);
            return;
        }
        // Reuse the ancestors shared with the previous path (neighboring slots usually share
        // most of them), then append the rest.
        let k = sc.anc.len();
        let mut j = 0;
        if sc.pcs == Some(cs) {
            let m = k.min(sc.pchain.len());
            while j < m && sc.pchain[j] == sc.anc[k - 1 - j] {
                j += 1;
            }
        } else {
            sc.pchain.clear();
            sc.pends.clear();
            sc.pcs = Some(cs);
        }
        sc.pchain.truncate(j);
        sc.pends.truncate(j);
        if j == 0 {
            sc.pbuf.clear();
            sc.pbuf.extend_from_slice(root);
        } else {
            sc.pbuf.truncate(sc.pends[j - 1]);
        }
        for i in j..k {
            let a = sc.anc[k - 1 - i];
            if i > 0 {
                sc.pbuf.push(self.sep);
            }
            self.push_name(a, cs, &mut sc.pbuf);
            sc.pchain.push(a);
            sc.pends.push(sc.pbuf.len());
        }
        sc.buf.extend_from_slice(&sc.pbuf);
    }

    /// Length of `Index::path(s)` in bytes, using the per-scratch directory memo so deep
    /// trees cost one walk per directory, not one per match.
    fn path_len(&self, s: u32, sc: &mut Scratch) -> usize {
        let root = self.root_plain[0].len();
        if s == 0 || s == u32::MAX {
            return root;
        }
        let own = self.idx.name_len_of(s) + 1;
        own + self.dir_plen(self.idx.parent_slot(s), sc) + root
    }

    /// Sum of `name + 1` over `d` and its ancestors below the root.
    fn dir_plen(&self, d: u32, sc: &mut Scratch) -> usize {
        sc.chain.clear();
        let mut cur = d;
        let mut base = 0usize;
        while cur != 0 && cur != u32::MAX && sc.chain.len() <= self.idx.slot_count() {
            if let Some(&v) = sc.plen.get(&cur) {
                base = v as usize;
                break;
            }
            sc.chain.push(cur);
            cur = self.idx.parent_slot(cur);
        }
        let mut acc = base;
        for i in (0..sc.chain.len()).rev() {
            let c = sc.chain[i];
            acc += self.idx.name_len_of(c) + 1;
            sc.plen.insert(c, acc.min(u32::MAX as usize) as u32);
        }
        acc
    }

    fn eval(&self, n: &Node, s: u32, sc: &mut Scratch) -> bool {
        match n {
            Node::All => true,
            Node::And(v) => v.iter().all(|x| self.eval(x, s, sc)),
            Node::Or(v) => v.iter().any(|x| self.eval(x, s, sc)),
            Node::Not(x) => !self.eval(x, s, sc),
            Node::P(p) => self.pred(p, s, sc),
        }
    }

    fn pred(&self, p: &P, s: u32, sc: &mut Scratch) -> bool {
        let idx = self.idx;
        let fl = idx.fl(s);
        let dir = fl & F_DIR != 0;
        match p {
            P::Name(t) => {
                let b = if t.mode == MatchMode::Regex { idx.name_bytes(s) } else { self.name_for(s, t.cs) };
                t.matches(b, &mut sc.buf)
            }
            P::Path(t, Some(k)) => {
                let cache = &self.caches[*k];
                if s == 0 {
                    return t.finder.find(&cache.root_path).is_some();
                }
                let rp = idx.rank(idx.parent_slot(s));
                if cache.contains[rp] {
                    return true;
                }
                let (a, l) = cache.spans[rp];
                sc.buf.clear();
                sc.buf.extend_from_slice(&cache.tails[a as usize..(a + l) as usize]);
                self.push_name(s, t.cs, &mut sc.buf);
                t.finder.find(&sc.buf).is_some()
            }
            P::Path(t, None) => {
                // Regex runs on original bytes with its own case handling.
                let cs = t.cs || t.mode == MatchMode::Regex;
                self.full_path(s, cs, sc);
                t.matches_folded(&sc.buf)
            }
            P::Ext(list) => {
                let name = idx.fold_src(s);
                match memchr::memrchr(b'.', name) {
                    Some(i) => {
                        let ext = &name[i + 1..];
                        list.iter().any(|e| ci::eq(ext, e))
                    }
                    None => false,
                }
            }
            P::Size(r) => r.contains(if dir { idx.totals_of(s).logical } else { idx.logical_of(s) }),
            P::Alloc(r) => r.contains(if dir { idx.totals_of(s).allocated } else { idx.alloc_of(s) }),
            P::Modified(a, b) => in_time(idx.modified_of(s), *a, *b),
            P::Created(a, b) => in_time(idx.created_of(s), *a, *b),
            P::In(k) => match self.dirs[*k] {
                Some(d) => {
                    let mut cur = s;
                    let mut steps = 0usize;
                    while cur != 0 && steps <= idx.slot_count() {
                        cur = idx.parent_slot(cur);
                        if cur == d {
                            return true;
                        }
                        if cur == u32::MAX {
                            break;
                        }
                        steps += 1;
                    }
                    false
                }
                None => false,
            },
            P::Parent(k) => self.dirs[*k].is_some_and(|d| s != 0 && idx.parent_slot(s) == d),
            P::Kind(kinds) => {
                let link = fl & (EntryFlags::SYMLINK.0 | EntryFlags::REPARSE_POINT.0) != 0;
                kinds.iter().any(|k| match k {
                    KindFilter::Dir => dir,
                    KindFilter::Link => link,
                    KindFilter::File => !dir && !link,
                })
            }
            P::Attr(f) => fl & f == *f,
            P::Depth(r) => idx.depth(EntryId(s)).is_some_and(|d| r.contains(u64::from(d))),
            P::Dupe => {
                let l = idx.logical_of(s);
                !dir && l > 0 && self.dupes.is_some_and(|d| d.binary_search(&l).is_ok())
            }
        }
    }

    /// Relevance class of a matching entry (see module docs).
    fn class(&self, s: u32) -> u32 {
        let Some((pat, cs, cif)) = &self.plan.primary else { return 0 };
        let name = self.name_for(s, *cs);
        let (eq, pre, sub) = if *cs {
            (name == pat.as_slice(), name.starts_with(pat), memmem::find(name, pat).is_some())
        } else {
            (ci::eq(name, pat), ci::starts_with(name, pat), cif.find(name).is_some())
        };
        if eq {
            3
        } else if pre {
            2
        } else if sub {
            1
        } else {
            0
        }
    }

    fn make_cand(&self, s: u32, sc: &mut Scratch) -> Cand {
        let idx = self.idx;
        let dir = idx.dir_slot(s);
        let mut text = None;
        let num: i128 = match self.plan.sort {
            SortKey::Relevance => {
                let pl = self.path_len(s, sc).min(0xFF_FFFF) as u32;
                i128::from(self.class(s) << 24 | (0xFF_FFFF - pl))
            }
            SortKey::Size => {
                i128::from(if dir { idx.totals_of(s).logical } else { idx.logical_of(s) })
            }
            SortKey::Allocated => {
                i128::from(if dir { idx.totals_of(s).allocated } else { idx.alloc_of(s) })
            }
            SortKey::Modified => i128::from(idx.modified_of(s)),
            SortKey::Created => i128::from(idx.created_of(s)),
            SortKey::Path => {
                self.full_path(s, false, sc);
                text = Some(sc.buf.clone().into_boxed_slice());
                0
            }
            SortKey::Name => 0,
        };
        Cand { vi: self.vi, slot: s, num, text }
    }

    /// Check one slot; record it when it matches.
    #[inline]
    fn consider(&self, s: u32, sc: &mut Scratch, out: &mut Chunk) {
        let fl = self.idx.fl(s);
        if fl & F_DELETED != 0 || (!self.plan.include_dirs && fl & F_DIR != 0) {
            return;
        }
        if self.eval(&self.plan.root, s, sc) {
            out.count += 1;
            out.cands.push(self.make_cand(s, sc));
        }
    }

    fn driver(&self) -> Driver {
        let n = self.idx.slot_count();
        let small = |dir: usize, deep: bool| -> Option<usize> {
            let d = self.dirs[dir]?;
            let size = if deep {
                let t = self.idx.totals_of(d);
                (t.files + t.dirs) as usize
            } else {
                self.idx.child_count(EntryId(d))
            };
            Some(size)
        };
        // An unresolved `in:` matches nothing: the subtree driver yields no candidates.
        let sub = self
            .plan
            .subtrees
            .iter()
            .map(|&(d, deep)| (d, deep, small(d, deep).unwrap_or(0)))
            .min_by_key(|x| x.2);
        if let Some((dir, deep, size)) = sub
            && (size <= n / 16 || self.plan.needles.is_none()) {
                return Driver::Subtree { dir, deep };
            }
        match &self.plan.needles {
            Some((needles, cs)) => Driver::Needles { needles: needles.clone(), cs: *cs },
            None => Driver::Scan,
        }
    }

    fn run(&self, want: usize, all: &[&Index], cancel: &CancelToken) -> Result<(Vec<Cand>, u64)> {
        let idx = self.idx;
        let n = idx.slot_count() as u32;
        const SLOTS: u32 = 1 << 14;
        let finish = |chunks: Vec<Chunk>| -> Result<(Vec<Cand>, u64)> {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let mut total = 0u64;
            let mut cands = Vec::new();
            for mut c in chunks {
                total += c.count;
                cands.append(&mut c.cands);
                keep_best(&mut cands, want, self.plan, all);
            }
            Ok((cands, total))
        };
        let keep = |c: &mut Chunk| {
            if c.cands.len() > want.saturating_mul(2).saturating_add(1024) {
                keep_best(&mut c.cands, want, self.plan, all);
            }
        };
        match self.driver() {
            Driver::Scan => {
                let chunks: Vec<Chunk> = (0..n.div_ceil(SLOTS))
                    .into_par_iter()
                    .map(|k| {
                        let mut out = Chunk::default();
                        if cancel.is_cancelled() {
                            return out;
                        }
                        let mut sc = Scratch::default();
                        for s in k * SLOTS..((k + 1) * SLOTS).min(n) {
                            self.consider(s, &mut sc, &mut out);
                            keep(&mut out);
                        }
                        out
                    })
                    .collect();
                finish(chunks)
            }
            Driver::Subtree { dir, deep } => {
                let Some(d) = self.dirs[dir] else { return finish(Vec::new()) };
                let mut list: Vec<u32> = Vec::new();
                let mut stack = vec![d];
                while let Some(x) = stack.pop() {
                    for c in idx.children(EntryId(x)) {
                        list.push(c.0);
                        if deep && idx.dir_slot(c.0) {
                            stack.push(c.0);
                        }
                    }
                    if list.len() > n as usize {
                        break; // corrupt tree guard
                    }
                }
                let chunks: Vec<Chunk> = list
                    .par_chunks(SLOTS as usize)
                    .map(|part| {
                        let mut out = Chunk::default();
                        if cancel.is_cancelled() {
                            return out;
                        }
                        let mut sc = Scratch::default();
                        for &s in part {
                            self.consider(s, &mut sc, &mut out);
                            keep(&mut out);
                        }
                        out
                    })
                    .collect();
                finish(chunks)
            }
            Driver::Needles { needles, cs } => {
                // One blob for both cases: case-insensitive needles are folded, and the
                // `CiFinder`s ignore ASCII case, which is exact for every name whose fold is its
                // ASCII lowercase. Special names are exact too for an ASCII needle (their ASCII
                // runs and separators match their fold's) unless the fold turns a non-ASCII
                // character into ASCII (`F_FOLD_ASCII`); the rest are checked individually.
                let blob = idx.c.names.as_slice();
                let lens = idx.c.name_len.as_slice();
                let bases = idx.c.name_base.as_slice();
                let main = (idx.s.main_slots as usize).min(lens.len()).min(bases.len() * NAME_GROUP);
                let main_end = (idx.s.main_end as usize).min(blob.len());
                let finders: Vec<memmem::Finder> = needles.iter().map(memmem::Finder::new).collect();
                let cifs: Vec<CiFinder> = if cs { Vec::new() } else { needles.iter().map(|x| CiFinder::new(x)).collect() };
                let find = |i: usize, hay: &[u8]| if cs { finders[i].find(hay) } else { cifs[i].find(hay) };
                let nonascii = !cs && needles.iter().any(|x| !x.is_ascii());
                let unseen = |fl: u32| {
                    fl & F_RELOCATED != 0
                        || (!cs && fl & F_SPECIAL != 0 && (nonascii || fl & F_FOLD_ASCII != 0))
                };
                let lead: Vec<usize> = needles.iter().map(|x| usize::from(x.first() == Some(&0))).collect();
                // One name checked as its own `\0name\0` record without building it: a needle
                // has `\0` only at its ends (`needles_for`), so it is a substring, prefix,
                // suffix or exact test. `src` is the original name when `cs`, otherwise its fold
                // source.
                let shapes: Vec<(bool, bool, &[u8])> = needles
                    .iter()
                    .map(|x| {
                        let pre = x.first() == Some(&0);
                        let inner = x.strip_prefix(&[0]).unwrap_or(x);
                        let post = inner.last() == Some(&0);
                        (pre, post, inner.strip_suffix(&[0]).unwrap_or(inner))
                    })
                    .collect();
                let rec_hit = |src: &[u8]| {
                    shapes.iter().enumerate().any(|(i, &(pre, post, inner))| match (pre, post, cs) {
                        (false, false, _) => find(i, src).is_some(),
                        (true, false, true) => src.starts_with(inner),
                        (false, true, true) => src.ends_with(inner),
                        (true, true, true) => src == inner,
                        (true, false, false) => ci::starts_with(src, inner),
                        (false, true, false) => ci::ends_with(src, inner),
                        (true, true, false) => ci::eq(src, inner),
                    })
                };
                // Offset of the first name byte of main slot `s` (a multiple of `NAME_GROUP`).
                let base_of = |s: usize| bases[s / NAME_GROUP] as usize;
                let nchunks = main.div_ceil(SLOTS as usize);
                let mut chunks: Vec<Chunk> = (0..nchunks)
                    .into_par_iter()
                    .map(|k| {
                        let mut out = Chunk::default();
                        if cancel.is_cancelled() {
                            return out;
                        }
                        let a = k * SLOTS as usize;
                        let b = ((k + 1) * SLOTS as usize).min(main);
                        let start = base_of(a).saturating_sub(1);
                        let end = if b < main { base_of(b) } else { main_end };
                        let Some(hay) = blob.get(start..end.max(start)) else { return out };
                        let (ga, gb) = (a / NAME_GROUP, b.div_ceil(NAME_GROUP));
                        let mut hits: Vec<u32> = Vec::new();
                        for (fi, &l) in lead.iter().enumerate() {
                            // After a hit, resume at the next record's leading ` `: matches
                            // may share separators (` a a `), and one hit per entry is enough.
                            let mut pos = 0usize;
                            while let Some(p) = find(fi, &hay[pos..]) {
                                let at = pos + p;
                                let q = start + at + l;
                                // The group holding `q`, then the slot within it.
                                let g = bases[ga..gb].partition_point(|&o| o as usize <= q);
                                let next = if g == 0 {
                                    at + 1
                                } else {
                                    let g = ga + g - 1;
                                    let mut s = g * NAME_GROUP;
                                    let mut off = bases[g] as usize;
                                    let last = ((g + 1) * NAME_GROUP).min(b);
                                    loop {
                                        let len = idx.long_len(s, lens[s]);
                                        if q <= off + len || s + 1 >= last {
                                            break;
                                        }
                                        off += len + 1;
                                        s += 1;
                                    }
                                    hits.push(s as u32);
                                    if s + 1 < b {
                                        (off + idx.long_len(s, lens[s])).saturating_sub(start)
                                    } else {
                                        hay.len()
                                    }
                                };
                                pos = next.max(at + 1);
                                if pos >= hay.len() {
                                    break;
                                }
                            }
                        }
                        if lead.len() > 1 {
                            hits.sort_unstable();
                            hits.dedup();
                        }
                        let mut sc = Scratch::default();
                        for s in hits {
                            let fl = idx.fl(s);
                            if unseen(fl) {
                                continue; // checked individually below
                            }
                            self.consider(s, &mut sc, &mut out);
                            keep(&mut out);
                        }
                        out
                    })
                    .collect();
                // Entries whose current name is outside the scanned main region.
                let mut extra: Vec<u32> = (main as u32..n).collect();
                extra.extend(idx.s.renamed.keys().copied().filter(|&s| (s as usize) < main));
                if !cs {
                    let sp = idx.s.special.keys().copied();
                    extra.extend(sp.filter(|&s| (s as usize) < main && unseen(idx.fl(s))));
                }
                extra.sort_unstable();
                extra.dedup();
                // Same prefilter as the blob scan, run on each name as its own `\0name\0`
                // record, then the full check; parallel because churn can leave many slots here.
                let rest: Vec<Chunk> = extra
                    .par_chunks(SLOTS as usize)
                    .map(|part| {
                        let mut out = Chunk::default();
                        if cancel.is_cancelled() {
                            return out;
                        }
                        let mut sc = Scratch::default();
                        for &s in part {
                            let fl = idx.fl(s);
                            // A main slot needs its own check only if the blob scan could not
                            // answer for its current name (see `unseen`).
                            if (s as usize) < main && !unseen(fl) {
                                continue;
                            }
                            if fl & F_DELETED != 0 {
                                continue;
                            }
                            if !rec_hit(if cs { idx.name_bytes(s) } else { idx.fold_src(s) }) {
                                continue;
                            }
                            self.consider(s, &mut sc, &mut out);
                            keep(&mut out);
                        }
                        out
                    })
                    .collect();
                chunks.extend(rest);
                if !cs {
                    // Special names of the main region the blob scan cannot answer for, checked
                    // against their stored fold (already lowercase) straight from the store.
                    // Slots renamed since the last reorganize are covered above.
                    let slots = idx.c.sp_slot.as_slice();
                    let offs = idx.c.sp_off.as_slice();
                    let folds = idx.c.sp_fold.as_slice();
                    let sp: Vec<Chunk> = slots
                        .par_chunks(SLOTS as usize)
                        .enumerate()
                        .map(|(k, part)| {
                            let mut out = Chunk::default();
                            if cancel.is_cancelled() {
                                return out;
                            }
                            let mut sc = Scratch::default();
                            for (j, &s) in part.iter().enumerate() {
                                let fl = idx.fl(s);
                                if (s as usize) >= main
                                    || fl & (F_DELETED | F_RELOCATED) != 0
                                    || !unseen(fl)
                                    || (!idx.s.special.is_empty() && idx.s.special.contains_key(&s))
                                {
                                    continue;
                                }
                                let i = k * SLOTS as usize + j;
                                let (Some(&a), Some(&b)) = (offs.get(i), offs.get(i + 1)) else { continue };
                                let Some(fold) = folds.get(a as usize..b as usize) else { continue };
                                if !rec_hit(fold) {
                                    continue;
                                }
                                self.consider(s, &mut sc, &mut out);
                                keep(&mut out);
                            }
                            out
                        })
                        .collect();
                    chunks.extend(sp);
                }
                finish(chunks)
            }
        }
    }
}

#[derive(Default)]
struct Chunk {
    count: u64,
    cands: Vec<Cand>,
}

fn in_time(t: i64, from: Option<i64>, to: Option<i64>) -> bool {
    if t == 0 && (from.is_some() || to.is_some()) {
        return false;
    }
    from.is_none_or(|f| t >= f) && to.is_none_or(|x| t <= x)
}

/// Best-first order: the sort key (with its default direction, flipped by `reverse`), then
/// the folded name, the original name, volume, id.
fn compare(a: &Cand, b: &Cand, plan: &Plan, idx: &[&Index]) -> Ordering {
    let primary = match plan.sort {
        SortKey::Relevance
        | SortKey::Size
        | SortKey::Allocated
        | SortKey::Modified
        | SortKey::Created => b.num.cmp(&a.num),
        SortKey::Path => a.text.cmp(&b.text),
        SortKey::Name => Ordering::Equal,
    };
    let primary = if plan.reverse { primary.reverse() } else { primary };
    let (ia, ib) = (idx[a.vi as usize], idx[b.vi as usize]);
    let name = || {
        let n = ci::cmp(ia.fold_src(a.slot), ib.fold_src(b.slot));
        let n = n.then_with(|| ia.name_bytes(a.slot).cmp(ib.name_bytes(b.slot)));
        if plan.sort == SortKey::Name && plan.reverse { n.reverse() } else { n }
    };
    primary
        .then_with(name)
        .then_with(|| ia.info().id.cmp(&ib.info().id))
        .then_with(|| a.vi.cmp(&b.vi))
        .then_with(|| a.slot.cmp(&b.slot))
}

/// Keep only the best `want` candidates (unordered).
fn keep_best(c: &mut Vec<Cand>, want: usize, plan: &Plan, idx: &[&Index]) {
    if c.len() <= want {
        return;
    }
    if want == 0 {
        c.clear();
        return;
    }
    c.select_nth_unstable_by(want - 1, |a, b| compare(a, b, plan, idx));
    c.truncate(want);
}

/// Sorted distinct logical sizes shared by at least two counted files (size > 0) across all
/// indexes.
fn dupe_sizes(indexes: &[&Index], cancel: &CancelToken) -> Result<Vec<u64>> {
    let mut sizes: Vec<u64> = Vec::new();
    for idx in indexes {
        let n = idx.slot_count() as u32;
        let part: Vec<u64> = (0..n)
            .into_par_iter()
            .filter_map(|s| {
                let fl = idx.fl(s);
                if fl & (F_DELETED | F_DIR) != 0 || !idx.counted_slot(s) {
                    return None;
                }
                let l = idx.logical_of(s);
                (l > 0).then_some(l)
            })
            .collect();
        sizes.extend(part);
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
    }
    sizes.par_sort_unstable();
    let mut out = Vec::new();
    let mut i = 0;
    while i < sizes.len() {
        let mut j = i + 1;
        while j < sizes.len() && sizes[j] == sizes[i] {
            j += 1;
        }
        if j - i >= 2 {
            out.push(sizes[i]);
        }
        i = j;
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
