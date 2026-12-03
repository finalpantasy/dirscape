//! Property tests: the struct-of-arrays index must behave exactly like the Vec-based reference
//! (`reference.rs`) for random trees and random change sequences. Deterministic seeds; a
//! failure prints the seed and step.

use super::reference::{RefBuilder, RefIndex};
use super::*;
use crate::change::RescanReason;
use crate::ids::VolumeId;
use std::collections::HashSet;

pub(crate) struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    pub fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len() as u64) as usize]
    }
}

const NAMES: &[&str] = &[
    "a",
    "A",
    "b.txt",
    "B.TXT",
    "readme.md",
    "\u{dc}n\u{ef}code.rs",
    "stra\u{df}e",
    "\u{130}stanbul",
    "\u{212A}elvin",
    "x",
    "y.bin",
    "dir",
    "Dir2",
    "node_modules",
    "photo.JPG",
];

fn root_str() -> &'static str {
    if cfg!(windows) { "C:\\vol" } else { "/vol" }
}

fn info(case_sensitive: bool) -> VolumeInfo {
    let mut i = VolumeInfo::simple(VolumeId(7), "pt", root_str());
    i.case_sensitive = case_sensitive;
    i
}

fn rand_name(r: &mut Rng) -> String {
    let base = *r.pick(NAMES);
    if r.chance(50) { format!("{base}{}", r.below(6)) } else { base.to_string() }
}

fn rand_size(r: &mut Rng) -> (u64, u64) {
    let logical = match r.below(6) {
        0 => 0,
        1 => r.below(5000),
        2 => r.below(1 << 30),
        3 => (1u64 << 32) + r.below(1 << 34), // needs the side map
        4 => u64::from(u32::MAX),
        _ => r.below(1 << 20),
    };
    let alloc = match r.below(5) {
        0 => logical.div_ceil(4096) * 4096,
        1 => logical,
        2 => r.below(1 << 40) | 1, // odd: side map
        3 => 0,
        _ => (r.below(1 << 20)) * 512,
    };
    (logical, alloc)
}

fn rand_flags(r: &mut Rng) -> EntryFlags {
    let bits = [
        EntryFlags::HIDDEN,
        EntryFlags::SYSTEM,
        EntryFlags::READONLY,
        EntryFlags::CLOUD_ONLY,
        EntryFlags::SYMLINK,
        EntryFlags::COMPRESSED,
        EntryFlags::LOSSY_NAME,
    ];
    let mut f = EntryFlags::EMPTY;
    for b in bits {
        if r.chance(15) {
            f.insert(b);
        }
    }
    f
}

fn rand_fid(r: &mut Rng, pool: &[FileId]) -> FileId {
    match r.below(5) {
        0 => FileId::NONE,
        1 | 2 if !pool.is_empty() => *r.pick(pool), // hard link to a known id
        _ => FileId::new(1 + r.below(1 << 50), if r.chance(30) { r.below(4) } else { 0 }),
    }
}

fn rand_entry(r: &mut Rng, dir: bool, pool: &[FileId]) -> Entry {
    let (l, a) = rand_size(r);
    let mut e = if dir { Entry::dir() } else { Entry::file(l, a) };
    if dir && r.chance(20) {
        e.logical = l;
        e.allocated = a;
    }
    e = e.with_flags(rand_flags(r));
    e.modified = r.below(1 << 52) as i64 - (1 << 40);
    e.created = r.below(1 << 52) as i64;
    e.file_id = rand_fid(r, pool);
    e.nlink = match r.below(4) {
        0 => 0,
        1 => 1 + r.below(3) as u32,
        2 => 300 + r.below(70000) as u32,
        _ => 1,
    };
    e
}

fn folded_key(case_sensitive: bool, name: &str) -> String {
    if case_sensitive { name.to_string() } else { fold_name(name) }
}

/// Build the same random tree in both implementations.
fn random_pair(r: &mut Rng, n: usize, case_sensitive: bool) -> (Index, RefIndex, Vec<FileId>) {
    let mut b = IndexBuilder::new(info(case_sensitive));
    let mut rb = RefBuilder::new(info(case_sensitive));
    let mut dirs = vec![EntryId::ROOT];
    let mut used: HashMap<u32, HashSet<String>> = HashMap::new();
    let mut pool: Vec<FileId> = Vec::new();
    let unique_name = |r: &mut Rng, parent: EntryId, used: &mut HashMap<u32, HashSet<String>>| {
        for _ in 0..20 {
            let nm = rand_name(r);
            if used.entry(parent.0).or_default().insert(folded_key(case_sensitive, &nm)) {
                return nm;
            }
        }
        let nm = format!("u{}", r.next());
        used.entry(parent.0).or_default().insert(folded_key(case_sensitive, &nm));
        nm
    };
    let mut root = Entry::dir().with_times(5, 6);
    if r.chance(30) {
        root.file_id = FileId::new(5, 0);
    }
    b.set_root_entry(root);
    rb.set_root_entry(root);
    for _ in 0..n {
        let parent = *r.pick(&dirs);
        let dir = r.chance(30);
        let name = unique_name(r, parent, &mut used);
        let e = rand_entry(r, dir, &pool);
        if !e.file_id.is_none() {
            pool.push(e.file_id);
        }
        if r.chance(10) {
            // a small grafted fragment
            let mut f = IndexBuilder::fragment();
            let mut rf = RefBuilder::fragment();
            let top = f.add(EntryId::NONE, &name, Entry::dir());
            let rtop = rf.add(EntryId::NONE, &name, Entry::dir());
            assert_eq!(top, rtop);
            let mut fused = HashSet::new();
            for _ in 0..r.below(4) {
                let nm = rand_name(r);
                if !fused.insert(folded_key(case_sensitive, &nm)) {
                    continue;
                }
                let e = rand_entry(r, false, &pool);
                f.add(top, &nm, e);
                rf.add(rtop, &nm, e);
            }
            let g = b.graft(parent, f);
            let rg = rb.graft(parent, rf);
            assert_eq!(g, rg);
            dirs.push(g);
            continue;
        }
        let id = b.add(parent, &name, e);
        let rid = rb.add(parent, &name, e);
        assert_eq!(id, rid);
        if dir {
            dirs.push(id);
        }
    }
    (b.finish().unwrap(), rb.finish().unwrap(), pool)
}

fn sorted_children(it: impl Iterator<Item = EntryId>) -> Vec<EntryId> {
    let mut v: Vec<_> = it.collect();
    v.sort();
    v
}

pub(crate) fn assert_same(a: &Index, r: &RefIndex, ctx: &str) {
    assert_eq!(a.len(), r.len(), "{ctx}: len");
    assert_eq!(a.slot_count(), r.slot_count(), "{ctx}: slot_count");
    assert_eq!(a.meta(), r.meta(), "{ctx}: meta");
    let all = a.all_totals();
    let rall = r.all_totals();
    assert_eq!(all, rall, "{ctx}: all_totals");
    let mut fids = HashSet::new();
    for s in 0..a.slot_count() as u32 {
        let id = EntryId(s);
        assert_eq!(a.is_live(id), r.is_live(id), "{ctx}: live {s}");
        assert_eq!(a.entry(id), r.entry(id), "{ctx}: entry {s}");
        assert_eq!(a.name(id), r.name(id), "{ctx}: name {s}");
        assert_eq!(a.parent(id), r.parent(id), "{ctx}: parent {s}");
        assert_eq!(a.is_counted(id), r.is_counted(id), "{ctx}: counted {s}");
        assert_eq!(a.totals(id), r.totals(id), "{ctx}: totals {s}");
        assert_eq!(a.child_count(id), r.child_count(id), "{ctx}: child_count {s}");
        assert_eq!(
            sorted_children(a.children(id)),
            sorted_children(r.children(id)),
            "{ctx}: children {s}"
        );
        if a.is_live(id) {
            assert_eq!(a.path(id), r.path(id), "{ctx}: path {s}");
            assert_eq!(a.depth(id), r.depth(id), "{ctx}: depth {s}");
            let p = a.path(id).unwrap();
            assert_eq!(a.lookup(&p), r.lookup(&p), "{ctx}: lookup {s}");
            let f = a.entry(id).unwrap().file_id;
            if !f.is_none() {
                fids.insert(f);
            }
        }
    }
    for f in fids {
        assert_eq!(a.links_of(f), r.links_of(f), "{ctx}: links_of {f:?}");
        assert_eq!(a.resolve(&Locator::Id(f)), r.resolve(&Locator::Id(f)), "{ctx}: resolve id");
    }
    assert_eq!(a.iter_ids().collect::<Vec<_>>(), r.iter_ids().collect::<Vec<_>>(), "{ctx}: ids");
}

fn rand_locator(r: &mut Rng, idx: &RefIndex, target: EntryId) -> Locator {
    let p = idx.path(target).unwrap();
    match r.below(4) {
        0 if target != EntryId::ROOT => {
            let parent = idx.parent(target).unwrap();
            Locator::child(Locator::path(idx.path(parent).unwrap()), idx.name(target).unwrap())
        }
        1 => {
            let f = idx.entry(target).unwrap().file_id;
            if f.is_none() { Locator::path(p) } else { Locator::Id(f) }
        }
        2 => {
            // Case-mangled path (resolves only on case-insensitive volumes).
            let s = p.to_string_lossy().to_uppercase();
            Locator::path(PathBuf::from(s))
        }
        _ => Locator::path(p),
    }
}

fn rand_change(r: &mut Rng, idx: &RefIndex, pool: &mut Vec<FileId>) -> FsChange {
    let live: Vec<EntryId> = idx.iter_ids().collect();
    let dirs: Vec<EntryId> =
        live.iter().copied().filter(|&i| idx.entry(i).unwrap().is_dir()).collect();
    let target = *r.pick(&live);
    match r.below(10) {
        0..=2 => {
            let parent = *r.pick(&dirs);
            let name = if r.chance(30) {
                // Collide with an existing child: upsert (or type change).
                idx.children(parent)
                    .next()
                    .and_then(|c| idx.name(c).map(str::to_string))
                    .unwrap_or_else(|| rand_name(r))
            } else {
                rand_name(r)
            };
            let is_dir = r.chance(30);
            let e = rand_entry(r, is_dir, pool);
            if !e.file_id.is_none() {
                pool.push(e.file_id);
            }
            FsChange::Created { parent: rand_locator(r, idx, parent), name, entry: e }
        }
        3 | 4 => FsChange::Deleted { target: rand_locator(r, idx, target) },
        5 | 6 => {
            let np = *r.pick(&dirs);
            let new_name = if r.chance(25) {
                idx.children(np)
                    .next()
                    .and_then(|c| idx.name(c).map(str::to_string))
                    .unwrap_or_else(|| rand_name(r))
            } else {
                rand_name(r)
            };
            FsChange::Renamed {
                target: rand_locator(r, idx, target),
                new_parent: rand_locator(r, idx, np),
                new_name,
            }
        }
        7 => {
            let (l, a) = rand_size(r);
            FsChange::Resized {
                target: rand_locator(r, idx, target),
                logical: l,
                allocated: a,
                modified: if r.chance(50) { 0 } else { r.below(1 << 40) as i64 },
            }
        }
        8 => FsChange::AttrsChanged {
            target: rand_locator(r, idx, target),
            flags: rand_flags(r) | if r.chance(20) { EntryFlags::DIR } else { EntryFlags::EMPTY },
            modified: if r.chance(50) { 0 } else { 77 },
        },
        _ => {
            if r.chance(50) {
                FsChange::Deleted {
                    target: Locator::path(PathBuf::from(root_str()).join("no/such/thing")),
                }
            } else {
                FsChange::RescanNeeded {
                    scope: r.chance(50).then(|| rand_locator(r, idx, target)),
                    reason: RescanReason::Overflow,
                }
            }
        }
    }
}

fn run_case(seed: u64, n: usize, steps: usize) {
    let mut r = Rng::new(seed);
    let cs = r.chance(40);
    let (mut a, mut rf, mut pool) = random_pair(&mut r, n, cs);
    assert_same(&a, &rf, &format!("seed {seed} build"));
    for step in 0..steps {
        let ch = rand_change(&mut r, &rf, &mut pool);
        let oa = a.apply(&ch);
        let orf = rf.apply(&ch);
        let ctx = format!("seed {seed} step {step} change {ch:?}");
        assert_eq!(oa, orf, "{ctx}: outcome");
        if r.chance(8) {
            a.reorganize().unwrap();
        }
        if r.chance(4) {
            let m1 = a.compact();
            let m2 = rf.compact();
            assert_eq!(m1, m2, "{ctx}: compact remap");
        }
        if r.chance(5) {
            let bytes = crate::store::encode(&a).unwrap();
            a = crate::store::decode(&bytes).unwrap();
        }
        assert_same(&a, &rf, &ctx);
    }
}

#[test]
fn random_trees_and_changes_match_reference() {
    for seed in 1..=120u64 {
        run_case(seed, 10 + (seed as usize % 7) * 12, 60);
    }
}

#[test]
fn bigger_random_case() {
    run_case(0xD15C, 600, 300);
}

#[test]
fn hi_table_overflow_and_big_values_round_trip() {
    let mut b = IndexBuilder::new(info(true));
    let d = b.add(EntryId::ROOT, "d", Entry::dir());
    let mut ids = Vec::new();
    for i in 0..(u16::MAX as u64 + 10) {
        let e = Entry::file(u64::MAX - i, (1 << 45) + 3).with_file_id(FileId::new(i + 1, i * 7 + 1));
        ids.push(b.add(d, &format!("f{i}"), e.with_nlink(1_000_000)));
    }
    let idx = b.finish().unwrap();
    for (i, id) in ids.iter().enumerate() {
        let e = idx.entry(*id).unwrap();
        let i = i as u64;
        assert_eq!(e.file_id, FileId::new(i + 1, i * 7 + 1));
        assert_eq!(e.logical, u64::MAX - i);
        assert_eq!(e.allocated, (1 << 45) + 3);
        assert_eq!(e.nlink, 1_000_000);
    }
    let back = crate::store::decode(&crate::store::encode(&idx).unwrap()).unwrap();
    assert_eq!(back.entry(ids[65540]), idx.entry(ids[65540]));
    assert_eq!(back.totals(EntryId::ROOT), idx.totals(EntryId::ROOT));
}

#[test]
fn bytes_per_entry_under_64() {
    let mut r = Rng::new(3);
    let mut b = IndexBuilder::new(info(false));
    let mut dirs = vec![EntryId::ROOT];
    for i in 0..200_000u64 {
        let p = *r.pick(&dirs);
        if r.chance(12) {
            dirs.push(b.add(p, &format!("dir{i}"), Entry::dir().with_file_id(FileId::new(i + 1, 0))));
        } else {
            let sz = r.below(1 << 24);
            b.add(
                p,
                &format!("file{i}.dat"),
                Entry::file(sz, sz.div_ceil(4096) * 4096).with_file_id(FileId::new(i + 1, 0)),
            );
        }
    }
    let idx = b.finish().unwrap();
    let u = idx.memory_usage();
    let per = u.column_bytes_per_entry();
    assert!(per < 64.0, "{per} bytes/entry: {u:?}");
}
