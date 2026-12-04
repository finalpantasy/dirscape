//! Search tests: a brute-force reference evaluator (paths from `Index::path`, names from
//! `Index::name`, a separate wildcard matcher) must agree with `search` on random trees, random
//! change sequences and random queries; plus ranking, paging, sorting, multi-volume and
//! cancellation tests.

use super::*;
use crate::change::{FsChange, Locator};
use crate::entry::{Entry, VolumeInfo};
use crate::ids::FileId;
use crate::index::IndexBuilder;
use crate::query::{TimeSpec, parse};
use std::collections::BTreeSet;
use std::path::PathBuf;

const NOW: i64 = 1_800_000_000_000_000;
const DAY: i64 = 86_400_000_000;

fn root_str(v: u32) -> String {
    if cfg!(windows) { format!("C:\\vol{v}") } else { format!("/vol{v}") }
}

fn info(v: u32, cs: bool) -> VolumeInfo {
    let mut i = VolumeInfo::simple(VolumeId(v), &format!("v{v}"), root_str(v));
    i.case_sensitive = cs;
    i
}

// ----- reference evaluator --------------------------------------------------------------------

/// Independent wildcard matcher (`*` any run, `?` one char) over chars.
fn wild(p: &[char], t: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn text_ok(t: &TextMatch, subject: &str) -> bool {
    if t.mode == MatchMode::Regex {
        thread_local! {
            static CACHE: std::cell::RefCell<std::collections::HashMap<(String, bool), regex::Regex>> =
                Default::default();
        }
        return CACHE.with(|c| {
            let mut c = c.borrow_mut();
            let re = c.entry((t.pattern.clone(), t.case_sensitive)).or_insert_with(|| {
                regex::RegexBuilder::new(&t.pattern).case_insensitive(!t.case_sensitive).build().unwrap()
            });
            re.is_match(subject)
        });
    }
    let (p, s) = if t.case_sensitive {
        (t.pattern.clone(), subject.to_string())
    } else {
        (fold_name(&t.pattern), fold_name(subject))
    };
    match t.mode {
        MatchMode::Substring => s.contains(&p),
        MatchMode::Exact => s == p,
        MatchMode::Prefix => s.starts_with(&p),
        MatchMode::Suffix => s.ends_with(&p),
        MatchMode::Glob => {
            let pc: Vec<char> = p.chars().collect();
            let sc: Vec<char> = s.chars().collect();
            wild(&pc, &sc)
        }
        MatchMode::Regex => unreachable!(),
    }
}

fn ref_match(idx: &Index, id: EntryId, e: &Expr, dupes: &[u64]) -> bool {
    let en = idx.entry(id).unwrap();
    let name = idx.name(id).unwrap();
    let dir = en.is_dir();
    match e {
        Expr::All => true,
        Expr::And(v) => v.iter().all(|x| ref_match(idx, id, x, dupes)),
        Expr::Or(v) => v.iter().any(|x| ref_match(idx, id, x, dupes)),
        Expr::Not(x) => !ref_match(idx, id, x, dupes),
        Expr::Pred(p) => match p {
            Predicate::Name(t) => text_ok(t, name),
            Predicate::Path(t) => text_ok(t, &idx.path(id).unwrap().to_string_lossy()),
            Predicate::Ext(list) => {
                let f = fold_name(name);
                f.rfind('.').is_some_and(|i| list.iter().any(|x| *x == f[i + 1..]))
            }
            Predicate::Size(r) => {
                r.contains(if dir { idx.totals(id).unwrap().logical } else { en.logical })
            }
            Predicate::Allocated(r) => {
                r.contains(if dir { idx.totals(id).unwrap().allocated } else { en.allocated })
            }
            Predicate::Modified(t) => in_time(en.modified, t.from.map(|x| x.resolve(NOW)), t.to.map(|x| x.resolve(NOW))),
            Predicate::Created(t) => in_time(en.created, t.from.map(|x| x.resolve(NOW)), t.to.map(|x| x.resolve(NOW))),
            Predicate::In(d) => {
                let Some(d) = idx.lookup(d).filter(|d| idx.entry(*d).unwrap().is_dir()) else { return false };
                let mut cur = idx.parent(id);
                while let Some(c) = cur {
                    if c == d {
                        return true;
                    }
                    cur = idx.parent(c);
                }
                false
            }
            Predicate::Parent(d) => {
                let Some(d) = idx.lookup(d).filter(|d| idx.entry(*d).unwrap().is_dir()) else { return false };
                idx.parent(id) == Some(d)
            }
            Predicate::Kind(k) => {
                let link = en.flags.intersects(EntryFlags::SYMLINK | EntryFlags::REPARSE_POINT);
                k.iter().any(|k| match k {
                    KindFilter::Dir => dir,
                    KindFilter::Link => link,
                    KindFilter::File => !dir && !link,
                })
            }
            Predicate::Attr(f) => en.flags.contains(*f),
            Predicate::Depth(r) => r.contains(u64::from(idx.depth(id).unwrap())),
            Predicate::Dupe => !dir && en.logical > 0 && dupes.contains(&en.logical),
        },
    }
}

fn ref_dupes(indexes: &[&Index]) -> Vec<u64> {
    let mut v: Vec<u64> = Vec::new();
    for idx in indexes {
        for id in idx.iter_ids() {
            let e = idx.entry(id).unwrap();
            if !e.is_dir() && idx.is_counted(id) && e.logical > 0 {
                v.push(e.logical);
            }
        }
    }
    v.sort();
    let mut out: Vec<u64> = v.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0]).collect();
    out.dedup();
    out
}

fn ref_search(indexes: &[&Index], q: &Query, include_dirs: bool) -> BTreeSet<(u32, u32)> {
    let dupes = ref_dupes(indexes);
    let mut out = BTreeSet::new();
    for idx in indexes {
        for id in idx.iter_ids() {
            if !include_dirs && idx.entry(id).unwrap().is_dir() {
                continue;
            }
            if ref_match(idx, id, &q.expr, &dupes) {
                out.insert((idx.info().id.0, id.0));
            }
        }
    }
    out
}

fn opts() -> SearchOptions {
    let mut o = SearchOptions::new(NOW);
    o.limit = usize::MAX;
    o
}

fn run(indexes: &[&Index], q: &str, o: &SearchOptions) -> SearchResults {
    let q = parse(q).unwrap_or_else(|e| panic!("{q}: {e}"));
    search(indexes, &q, o, &CancelToken::new()).unwrap()
}

fn assert_agrees(indexes: &[&Index], text: &str, ctx: &str) {
    let q = parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
    for include_dirs in [true, false] {
        let mut o = opts();
        o.include_dirs = include_dirs;
        let got = search(indexes, &q, &o, &CancelToken::new()).unwrap();
        let set: BTreeSet<(u32, u32)> = got.hits.iter().map(|h| (h.volume.0, h.id.0)).collect();
        let want = ref_search(indexes, &q, include_dirs);
        assert_eq!(got.total_matches as usize, want.len(), "{ctx}: total for {text:?}");
        assert_eq!(set, want, "{ctx}: hits for {text:?}");
        assert_eq!(got.hits.len(), set.len(), "{ctx}: duplicate hits for {text:?}");
    }
}

// ----- random trees and queries ----------------------------------------------------------------

use crate::index::proptests::Rng;

const WORDS: &[&str] = &[
    "report", "Report", "annual", "data", "img", "photo", "Stra\u{df}e", "\u{130}stanbul", "\u{212A}ey",
    "notes", "a", "ab", "src", "main", "target", "node_modules", "x", "\u{c9}t\u{e9}",
];
const EXTS: &[&str] = &["txt", "pdf", "PDF", "rs", "jpg", "", "tar.gz", "md"];

fn rand_name(r: &mut Rng) -> String {
    let mut s = String::new();
    for i in 0..1 + r.below(3) {
        if i > 0 {
            s.push(*r.pick(&[' ', '_', '-']));
        }
        s.push_str(r.pick(WORDS));
    }
    let e = r.pick(EXTS);
    if !e.is_empty() {
        s.push('.');
        s.push_str(e);
    }
    s
}

fn rand_entry(r: &mut Rng, dir: bool, fid: u64) -> Entry {
    let size = match r.below(4) {
        0 => 0,
        1 => 1024 * r.below(4),
        2 => r.below(10_000_000),
        _ => 4096,
    };
    let mut e = if dir { Entry::dir() } else { Entry::file(size, size.div_ceil(4096) * 4096) };
    let t = match r.below(4) {
        0 => 0,
        1 => NOW - r.below(3) as i64 * DAY / 2,
        2 => NOW - r.below(60) as i64 * DAY,
        _ => NOW - r.below(4000) as i64 * DAY,
    };
    e = e.with_times(t, t - r.below(1000) as i64 * DAY);
    let mut f = EntryFlags::EMPTY;
    for b in [EntryFlags::HIDDEN, EntryFlags::SYSTEM, EntryFlags::READONLY, EntryFlags::SYMLINK] {
        if r.chance(12) {
            f.insert(b);
        }
    }
    e = e.with_flags(f);
    if r.chance(20) {
        e = e.with_file_id(FileId::new(1 + r.below(5), 0)); // hard links among a few ids
    } else if r.chance(50) {
        e = e.with_file_id(FileId::new(fid, 0));
    }
    e
}

fn rand_index(r: &mut Rng, v: u32, n: usize, cs: bool) -> Index {
    let mut b = IndexBuilder::new(info(v, cs));
    let mut dirs = vec![EntryId::ROOT];
    let mut used: std::collections::HashSet<(u32, String)> = Default::default();
    for i in 0..n {
        let parent = *r.pick(&dirs);
        let name = rand_name(r);
        let key = if cs { name.clone() } else { fold_name(&name) };
        if !used.insert((parent.0, key)) {
            continue;
        }
        let dir = r.chance(25);
        let id = b.add(parent, &name, rand_entry(r, dir, 1000 + i as u64));
        if dir {
            dirs.push(id);
        }
    }
    b.finish().unwrap()
}

fn rand_query(r: &mut Rng, idx: &Index) -> String {
    let ids: Vec<EntryId> = idx.iter_ids().collect();
    let some_dir = || {
        ids.iter().copied().filter(|&i| idx.entry(i).unwrap().is_dir()).collect::<Vec<_>>()
    };
    let dirs = some_dir();
    let term = |r: &mut Rng| -> String {
        let w = (*r.pick(WORDS)).to_string();
        let sub = |r: &mut Rng, w: &str| -> String {
            let c: Vec<char> = w.chars().collect();
            let a = r.below(c.len() as u64) as usize;
            let b = a + 1 + r.below((c.len() - a) as u64) as usize;
            c[a..b].iter().collect()
        };
        let t = match r.below(22) {
            0 | 1 => sub(r, &w),
            2 => format!("\"{}\"", sub(r, &w)),
            3 => format!("exact:\"{}\"", idx.name(*r.pick(&ids[1..])).unwrap()),
            4 => format!("startswith:{}", sub(r, &w)),
            5 => format!("endswith:{}", sub(r, &w)),
            6 => format!("*{}*.{}", sub(r, &w), r.pick(&["txt", "pdf", "r?"])),
            7 => format!("regex:\"{}\"", r.pick(&["^a", "rep.rt", "\\.(pdf|txt)$", "^[a-z]+$", "data|notes", "(?i)ANNUAL"])),
            8 => format!("case:{}", sub(r, &w)),
            9 => format!("ext:{}", r.pick(&["pdf", "txt;rs", "gz", "md,jpg"])),
            10 => format!("size:{}", r.pick(&[">1mb", "<4kb", "=0", "1kb..3kb", ">=4096", "empty"])),
            11 => format!("disk:{}", r.pick(&[">4kb", "=0", "<=8kb"])),
            12 => format!("modified:{}", r.pick(&["<7d", ">30d", "today", "yesterday", "<1y", "2d..90d"])),
            13 => format!("created:{}", r.pick(&["<30d", ">1000d"])),
            14 => {
                let d = r.pick(&dirs);
                format!("in:\"{}\"", idx.path(*d).unwrap().display())
            }
            15 => {
                let d = r.pick(&dirs);
                format!("parent:\"{}\"", idx.path(*d).unwrap().display())
            }
            16 => format!("type:{}", r.pick(&["file", "dir", "link", "file;dir"])),
            17 => format!("attr:{}", r.pick(&["h", "s", "r", "l", "hs"])),
            18 => format!("depth:{}", r.pick(&["<=1", "2", ">=3"])),
            19 => "dupe:".to_string(),
            20 => {
                let sep = if cfg!(windows) { "\\" } else { "/" };
                let d = idx.name(*r.pick(&dirs)).unwrap().to_string();
                match r.below(4) {
                    0 => format!("path:\"{sep}{}\"", sub(r, &w)),
                    1 => format!("path:\"{d}{sep}\""),
                    2 => format!("path:*{}*", sub(r, &w)),
                    _ => format!("path:regex:{}", r.pick(&["vol.\\\\[a-z]", "data", "e$"])),
                }
            }
            _ => format!("\"{}\"", sub(r, &w)),
        };
        if r.chance(15) { format!("!{t}") } else { t }
    };
    let mut parts = Vec::new();
    for _ in 0..1 + r.below(3) {
        parts.push(term(r));
    }
    let mut q = parts.join(" ");
    if r.chance(20) {
        q = format!("({q}) | {}", term(r));
    }
    q
}

fn random_change(r: &mut Rng, idx: &Index) -> FsChange {
    let ids: Vec<EntryId> = idx.iter_ids().collect();
    let dirs: Vec<EntryId> = ids.iter().copied().filter(|&i| idx.entry(i).unwrap().is_dir()).collect();
    let target = *r.pick(&ids);
    match r.below(4) {
        0 => {
            let parent = Locator::path(idx.path(*r.pick(&dirs)).unwrap());
            let name = rand_name(r);
            let dir = r.chance(20);
            let fid = 9000 + r.below(1000);
            FsChange::Created { parent, name, entry: rand_entry(r, dir, fid) }
        }
        1 => FsChange::Deleted { target: Locator::path(idx.path(target).unwrap()) },
        2 => FsChange::Renamed {
            target: Locator::path(idx.path(target).unwrap()),
            new_parent: Locator::path(idx.path(*r.pick(&dirs)).unwrap()),
            new_name: rand_name(r),
        },
        _ => FsChange::Resized {
            target: Locator::path(idx.path(target).unwrap()),
            logical: r.below(5_000_000),
            allocated: 8192,
            modified: NOW - r.below(10) as i64 * DAY,
        },
    }
}

#[test]
fn random_queries_match_reference() {
    for seed in 1..=40u64 {
        let mut r = Rng::new(seed);
        let cs = r.chance(30);
        let n = 150 + r.below(150) as usize;
        let mut a = rand_index(&mut r, 1, n, cs);
        let b = rand_index(&mut r, 2, 100, !cs);
        for round in 0..4 {
            for _ in 0..12 {
                let q = rand_query(&mut r, &a);
                assert_agrees(&[&a, &b], &q, &format!("seed {seed} round {round}"));
            }
            // Churn: tail names, renamed main slots, moved entries, tombstones.
            for _ in 0..25 {
                let ch = random_change(&mut r, &a);
                a.apply(&ch);
            }
            if round == 2 {
                a.reorganize().unwrap();
            }
        }
    }
}

// ----- targeted tests ----------------------------------------------------------------------------

fn sample() -> Index {
    let mut b = IndexBuilder::new(info(1, false));
    let docs = b.add(EntryId::ROOT, "docs", Entry::dir().with_times(NOW - DAY, NOW - DAY));
    let deep = b.add(docs, "deep", Entry::dir());
    let deeper = b.add(deep, "report", Entry::dir()); // path-only match for files below
    b.add(EntryId::ROOT, "report", Entry::file(10, 4096).with_times(NOW - 2 * DAY, 1));
    b.add(docs, "report.pdf", Entry::file(2_000_000, 2_002_944).with_times(NOW - 10 * DAY, 1));
    b.add(deep, "annual report.pdf", Entry::file(300, 4096).with_times(NOW - 400 * DAY, 1));
    b.add(deeper, "summary.txt", Entry::file(300, 4096).with_times(NOW - DAY / 2, 1));
    b.add(docs, "Reporter.TXT", Entry::file(0, 0));
    b.finish().unwrap()
}

fn names(idx: &Index, r: &SearchResults) -> Vec<String> {
    r.hits.iter().map(|h| idx.name(h.id).unwrap().to_string()).collect()
}

#[test]
fn ranking_exact_prefix_substring_then_path() {
    let idx = sample();
    let r = run(&[&idx], "report", &opts());
    let n = names(&idx, &r);
    // Exact names first (the shorter path wins), then prefix, then substring.
    assert_eq!(n, vec!["report", "report", "report.pdf", "Reporter.TXT", "annual report.pdf"]);
    assert!(r.hits.windows(2).all(|w| w[0].score >= w[1].score));
    assert_eq!(r.hits[0].score >> 24, 3);
    assert_eq!(r.hits[2].score >> 24, 2);
    assert_eq!(r.hits[4].score >> 24, 1);
    // A path-only match ranks below every name match.
    let sep = if cfg!(windows) { "\\" } else { "/" };
    let r = run(&[&idx], &format!("report | path:\"report{sep}\""), &opts());
    let n = names(&idx, &r);
    assert_eq!(n.last().unwrap(), "summary.txt");
    assert_eq!(r.hits.last().unwrap().score >> 24, 0);
}

#[test]
fn paging_is_a_window_of_the_full_order() {
    let idx = sample();
    let full = run(&[&idx], "", &opts());
    assert_eq!(full.total_matches, idx.len() as u64);
    for off in 0..idx.len() {
        for lim in 0..4 {
            let mut o = opts();
            o.offset = off;
            o.limit = lim;
            let page = run(&[&idx], "", &o);
            assert_eq!(page.total_matches, full.total_matches);
            let want: Vec<Hit> = full.hits.iter().skip(off).take(lim).copied().collect();
            assert_eq!(page.hits, want, "offset {off} limit {lim}");
        }
    }
}

#[test]
fn sort_keys_and_reverse() {
    let idx = sample();
    let mut o = opts();
    o.sort = SortKey::Size;
    o.include_dirs = false;
    let r = run(&[&idx], "", &o);
    let sizes: Vec<u64> = r.hits.iter().map(|h| idx.entry(h.id).unwrap().logical).collect();
    assert_eq!(sizes, vec![2_000_000, 300, 300, 10, 0]);
    assert!(r.hits.iter().all(|h| h.score == 0));
    o.reverse = true;
    let r = run(&[&idx], "", &o);
    let sizes: Vec<u64> = r.hits.iter().map(|h| idx.entry(h.id).unwrap().logical).collect();
    assert_eq!(sizes, vec![0, 10, 300, 300, 2_000_000]);

    let mut o = opts();
    o.sort = SortKey::Name;
    let r = run(&[&idx], "report", &o);
    assert_eq!(names(&idx, &r), vec!["annual report.pdf", "report", "report", "report.pdf", "Reporter.TXT"]);

    o.sort = SortKey::Path;
    let r = run(&[&idx], "ext:pdf", &o);
    let paths: Vec<PathBuf> = r.hits.iter().map(|h| idx.path(h.id).unwrap()).collect();
    let mut sorted = paths.clone();
    sorted.sort_by_key(|p| fold_name(&p.to_string_lossy()));
    assert_eq!(paths, sorted);

    o.sort = SortKey::Modified;
    o.include_dirs = false;
    let r = run(&[&idx], "", &o);
    let times: Vec<i64> = r.hits.iter().map(|h| idx.entry(h.id).unwrap().modified).collect();
    assert!(times.windows(2).all(|w| w[0] >= w[1]), "{times:?}");
}

#[test]
fn directory_size_uses_subtree_totals() {
    let idx = sample();
    let mut o = opts();
    o.sort = SortKey::Size;
    let r = run(&[&idx], "type:dir size:>1mb", &o);
    let n = names(&idx, &r);
    assert_eq!(n, vec!["", "docs"], "root and docs hold the 2 MB file");
}

#[test]
fn time_terms_use_now_from_options() {
    let idx = sample();
    let r = run(&[&idx], "modified:<7d type:file", &opts());
    assert_eq!(names(&idx, &r).len(), 2);
    let mut o = opts();
    o.now = NOW + 30 * DAY;
    let r = run(&[&idx], "modified:<7d type:file", &o);
    assert_eq!(r.total_matches, 0);
    let r = run(&[&idx], "modified:>365d", &opts());
    assert_eq!(names(&idx, &r), vec!["annual report.pdf"]);
    let t = TimeSpec::DayStart { days_ago: 0 }.resolve(NOW);
    assert!(t <= NOW && NOW - t < DAY);
}

#[test]
fn multi_volume_merge_and_dupes() {
    let a = sample();
    let mut b = IndexBuilder::new(info(2, true));
    b.add(EntryId::ROOT, "report", Entry::file(300, 4096));
    b.add(EntryId::ROOT, "unique.bin", Entry::file(123_456, 126_976));
    let b = b.finish().unwrap();
    let r = run(&[&a, &b], "exact:report", &opts());
    let vols: Vec<u32> = r.hits.iter().map(|h| h.volume.0).collect();
    assert_eq!(r.total_matches, 3);
    assert_eq!(vols, vec![1, 2, 1], "shorter paths first; volume breaks no tie here");
    // 300 bytes exists twice in volume 1 and once in volume 2.
    let r = run(&[&a, &b], "dupe:", &opts());
    assert_eq!(r.total_matches, 3);
    assert_agrees(&[&a, &b], "dupe: | size:0", "multi");
}

#[test]
fn hard_links_are_not_their_own_dupes() {
    let mut b = IndexBuilder::new(info(1, false));
    b.add(EntryId::ROOT, "one", Entry::file(777, 4096).with_file_id(FileId::new(5, 0)));
    b.add(EntryId::ROOT, "two", Entry::file(777, 4096).with_file_id(FileId::new(5, 0)));
    let idx = b.finish().unwrap();
    assert_eq!(run(&[&idx], "dupe:", &opts()).total_matches, 0);
}

#[test]
fn cancelled_search_returns_cancelled() {
    let idx = sample();
    let q = parse("report").unwrap();
    let c = CancelToken::new();
    c.cancel();
    assert!(matches!(search(&[&idx], &q, &opts(), &c), Err(Error::Cancelled)));
}

#[test]
fn renamed_and_created_entries_are_found_before_reorganize() {
    let mut idx = sample();
    let root = PathBuf::from(root_str(1));
    idx.apply(&FsChange::Renamed {
        target: Locator::path(root.join("docs").join("report.pdf")),
        new_parent: Locator::path(root.clone()),
        new_name: "Zebra.PDF".into(),
    });
    idx.apply(&FsChange::Created {
        parent: Locator::path(root.clone()),
        name: "zebra2.pdf".into(),
        entry: Entry::file(1, 4096),
    });
    let r = run(&[&idx], "zebra", &opts());
    assert_eq!(names(&idx, &r), vec!["Zebra.PDF", "zebra2.pdf"]);
    assert_eq!(run(&[&idx], "exact:report.pdf", &opts()).total_matches, 0);
    assert_eq!(run(&[&idx], "ext:pdf", &opts()).total_matches, 3);
    assert_agrees(&[&idx], "startswith:z", "after apply");
}

#[test]
fn unicode_folding_and_case_sensitive_terms() {
    let mut b = IndexBuilder::new(info(1, false));
    b.add(EntryId::ROOT, "\u{130}stanbul.txt", Entry::file(1, 1)); // fold changes length
    b.add(EntryId::ROOT, "\u{c9}T\u{c9}.md", Entry::file(1, 1));
    b.add(EntryId::ROOT, "Readme", Entry::file(1, 1));
    b.add(EntryId::ROOT, "README", Entry::file(1, 1));
    let idx = b.finish().unwrap();
    assert_eq!(run(&[&idx], "\u{e9}t\u{e9}", &opts()).total_matches, 1);
    assert_eq!(run(&[&idx], "stanbul", &opts()).total_matches, 1);
    assert_eq!(run(&[&idx], "\u{130}stanbul", &opts()).total_matches, 1);
    assert_eq!(run(&[&idx], "readme", &opts()).total_matches, 2);
    assert_eq!(run(&[&idx], "case:README", &opts()).total_matches, 1);
    assert_eq!(run(&[&idx], "case:Read", &opts()).total_matches, 1);
    for q in ["\u{130}stanbul", "stanbul", "ext:txt", "regex:^i", "*.MD", "case:\u{130}st"] {
        assert_agrees(&[&idx], q, "unicode");
    }
}

#[test]
fn unknown_in_directory_matches_nothing() {
    let idx = sample();
    assert_eq!(run(&[&idx], "in:\"/no/such/dir\"", &opts()).total_matches, 0);
    assert_eq!(run(&[&idx], "!in:\"/no/such/dir\" type:file", &opts()).total_matches, 5);
}

// ----- case-insensitive matcher vs. fold-then-search ------------------------------------------

/// Pieces that stress folding: Turkish dotted/dotless i, German sharp s, Greek sigma (final
/// sigma depends on context), combining marks, emoji (with ZWJ and variation selectors),
/// letter-like symbols that fold to ASCII (KELVIN SIGN) or out of their block (OHM, ANGSTROM),
/// a titlecase digraph, and plain ASCII that collides with them.
const FOLD_PIECES: &[&str] = &[
    "k", "K", "i", "I", "s", "S", "ss", "SS", "is", "IS", "kelvin", "a", "x", ".", "_", "1",
    "\u{130}", "\u{131}", "\u{df}", "\u{1E9E}", "\u{3A3}", "\u{3C3}", "\u{3C2}",
    "\u{39F}\u{394}\u{39F}\u{3A3}", "\u{3AC}", "e\u{301}", "\u{301}", "\u{307}", "a\u{30A}",
    "\u{212A}", "\u{212B}", "\u{C5}", "\u{2126}", "\u{1FBC}", "\u{1C5}", "\u{FB03}", "\u{1F600}",
    "\u{1F44D}\u{1F3FD}", "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}", "\u{C9}", ".TXT", ".txt", ".\u{3A3}",
];

fn fold_piece_name(r: &mut Rng) -> String {
    let mut s = String::new();
    for _ in 0..1 + r.below(5) {
        s.push_str(r.pick(FOLD_PIECES));
    }
    s
}

/// A char-boundary substring of `s` (never empty), with a random case change.
fn fold_pattern(r: &mut Rng, s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let a = r.below(c.len() as u64) as usize;
    let b = a + 1 + r.below((c.len() - a) as u64) as usize;
    let p: String = c[a..b].iter().collect();
    match r.below(3) {
        0 => p.to_uppercase(),
        1 => p.to_lowercase(),
        _ => p,
    }
}

/// The fold source of a name as the index stores it (see `Index::fold_src`).
fn fold_src_of(name: &str) -> Vec<u8> {
    match crate::index::special_of(name) {
        Some((f, _)) => f.into_string().into_bytes(),
        None => name.as_bytes().to_vec(),
    }
}

#[test]
fn ci_matcher_matches_fold_then_search() {
    let mut r = Rng::new(77);
    for _ in 0..40_000 {
        let name = fold_piece_name(&mut r);
        let pat = if r.chance(60) {
            fold_pattern(&mut r, &name)
        } else {
            let other = fold_piece_name(&mut r);
            fold_pattern(&mut r, &other)
        };
        let (fname, fpat) = (fold_name(&name), fold_name(&pat));
        let src = fold_src_of(&name);
        let p = fpat.as_bytes();
        let ctx = format!("{name:?} / {pat:?}");
        assert_eq!(crate::ci::eq(&src, p), fname == fpat, "eq {ctx}");
        assert_eq!(crate::ci::starts_with(&src, p), fname.starts_with(&fpat), "prefix {ctx}");
        assert_eq!(crate::ci::ends_with(&src, p), fname.ends_with(&fpat), "suffix {ctx}");
        assert_eq!(crate::ci::CiFinder::new(p).find(&src), fname.find(&fpat), "find {ctx}");
        let mut low = Vec::new();
        crate::ci::push_lower(&mut low, &src);
        assert_eq!(low, fname.as_bytes(), "lowered source {ctx}");
        let other = fold_piece_name(&mut r);
        assert_eq!(
            crate::ci::cmp(&src, &fold_src_of(&other)),
            fname.as_bytes().cmp(fold_name(&other).as_bytes()),
            "cmp {ctx} vs {other:?}"
        );
    }
}

#[test]
fn only_kelvin_and_dotted_capital_i_fold_to_ascii() {
    // `F_FOLD_ASCII` covers exactly these; every other non-ASCII character lowercases to
    // non-ASCII, and no character lowercases to an ASCII capital (so a fold is already
    // ASCII-lowercase, and lowering its source again changes nothing).
    let mut to_ascii = Vec::new();
    for c in (0..=0x10FFFFu32).filter_map(char::from_u32) {
        let low: String = c.to_lowercase().collect();
        assert!(!low.bytes().any(|b| b.is_ascii_uppercase()), "{c:?} lowercases to an ASCII capital");
        if !c.is_ascii() && low.bytes().any(|b| b.is_ascii()) {
            to_ascii.push(c);
        }
    }
    assert_eq!(to_ascii, ['\u{130}', '\u{212A}']);
}

#[test]
fn unicode_names_match_fold_reference() {
    for seed in 1..=30u64 {
        let mut r = Rng::new(seed);
        let mut b = IndexBuilder::new(info(1, false));
        let mut dirs = vec![EntryId::ROOT];
        let mut used: std::collections::HashSet<(u32, String)> = Default::default();
        for i in 0..250u64 {
            let parent = *r.pick(&dirs);
            let name = fold_piece_name(&mut r);
            if !used.insert((parent.0, fold_name(&name))) {
                continue;
            }
            let dir = r.chance(20);
            let id = b.add(parent, &name, rand_entry(&mut r, dir, 1000 + i));
            if dir {
                dirs.push(id);
            }
        }
        let mut a = b.finish().unwrap();
        for round in 0..4 {
            let ids: Vec<EntryId> = a.iter_ids().skip(1).collect();
            for _ in 0..25 {
                let src = if r.chance(70) {
                    a.name(*r.pick(&ids)).unwrap().to_string()
                } else {
                    fold_piece_name(&mut r)
                };
                let p = fold_pattern(&mut r, &src);
                let q = match r.below(8) {
                    0 | 1 => format!("\"{p}\""),
                    2 => format!("exact:\"{p}\""),
                    3 => format!("startswith:\"{p}\""),
                    4 => format!("endswith:\"{p}\""),
                    5 => format!("*{p}*"),
                    6 => format!("case:\"{p}\""),
                    _ => format!("ext:{}", r.pick(&["txt", "\u{3c3}", "TXT", "\u{3a3}"])),
                };
                assert_agrees(&[&a], &q, &format!("seed {seed} round {round}"));
            }
            // Churn: renames and creates put names in the tail and in the fold overrides.
            for _ in 0..30 {
                let target = *r.pick(&ids);
                let ch = if r.chance(50) {
                    let Some(parent) = a.path(*r.pick(&dirs)) else { continue };
                    FsChange::Created {
                        parent: Locator::path(parent),
                        name: fold_piece_name(&mut r),
                        entry: rand_entry(&mut r, false, 5000),
                    }
                } else {
                    let Some(path) = a.path(target) else { continue };
                    let Some(parent) = path.parent().map(|p| p.to_path_buf()) else { continue };
                    FsChange::Renamed {
                        target: Locator::path(path),
                        new_parent: Locator::path(parent),
                        new_name: fold_piece_name(&mut r),
                    }
                };
                a.apply(&ch);
            }
            if round == 1 {
                a.reorganize().unwrap();
            }
        }
    }
}
