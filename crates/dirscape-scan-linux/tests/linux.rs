//! Linux integration tests over temporary fixtures: the statx scanner against `std::fs`, and the
//! inotify (and, when privileged, fanotify) feeds through create/rename/delete storms, checked
//! by applying the feed to the index and comparing it with a fresh scan.
#![cfg(target_os = "linux")]

use dirscape_core::{
    ApplyOutcome, ChangeFeed, EntryFlags, FsChange, Index, IndexBuilder, ScanContext, Scanner,
    VolumeId,
};
use dirscape_scan_linux::{
    FanotifyFeed, InotifyFeed, StatxScanner, best_scanner, open_feed, probe,
};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn scan_with(root: &Path, ctx: &ScanContext) -> dirscape_core::Result<Index> {
    let p = probe(root);
    let mut b = IndexBuilder::new(p.volume_info(VolumeId(1), root));
    b.meta_mut().scan_started = dirscape_core::util::now_micros();
    let s = best_scanner(root, false).expect("scanner");
    s.scan(root, &mut b, ctx)?;
    b.finish()
}

fn scan(root: &Path) -> Index {
    scan_with(root, &ScanContext::new()).expect("scan")
}

/// What must match between an index kept current by a feed and a fresh scan:
/// (is_dir, logical, inode, flags, nlink).
type Snap = BTreeMap<PathBuf, (bool, u64, u64, u32, u32)>;

/// Link counts of OTHER names of a file are not compared: `link(2)`/`unlink(2)` change them
/// without any event naming those paths (inotify and fanotify report the new or removed name
/// only), so keeping them current needs the index to propagate `nlink` across entries sharing a
/// `FileId` (listed as an API change). The scanner test checks link counts.
fn snapshot(idx: &Index) -> Snap {
    let keep = EntryFlags::DIR.0 | EntryFlags::SYMLINK.0 | EntryFlags::HIDDEN.0;
    idx.iter_ids()
        .filter(|&id| idx.is_live(id))
        .filter_map(|id| {
            let e = idx.entry(id)?;
            let path = idx.path(id)?;
            let logical = if e.is_dir() { 0 } else { e.logical };
            Some((path, (e.is_dir(), logical, e.file_id.lo, e.flags.0 & keep, 0)))
        })
        .collect()
}

fn diff(a: &Snap, b: &Snap) -> String {
    let mut s = String::new();
    for (k, v) in a {
        match b.get(k) {
            None => s += &format!("only in feed index: {} {v:?}\n", k.display()),
            Some(w) if w != v => s += &format!("differs: {} feed={v:?} scan={w:?}\n", k.display()),
            _ => {}
        }
    }
    for (k, v) in b {
        if !a.contains_key(k) {
            s += &format!("only in fresh scan: {} {v:?}\n", k.display());
        }
    }
    s
}

fn write(p: &Path, n: usize) {
    fs::write(p, vec![b'x'; n]).unwrap();
}

fn fixture(root: &Path) {
    for i in 0..12 {
        let d = root.join(format!("d{i}"));
        fs::create_dir(&d).unwrap();
        for j in 0..8 {
            write(&d.join(format!("f{j}")), i * 100 + j);
        }
        fs::create_dir_all(d.join("sub/deeper")).unwrap();
        write(&d.join("sub/deeper/leaf"), 4097);
    }
    write(&root.join(".hidden"), 3);
}

#[test]
fn scanner_matches_std_metadata() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    fixture(root);
    fs::hard_link(root.join("d0/f1"), root.join("d1/hard")).unwrap();
    std::os::unix::fs::symlink("../d2", root.join("d0/link")).unwrap();
    let odd = std::ffi::OsStr::from_bytes(b"bad\xffname");
    write(&root.join(odd), 7);

    let idx = scan(root);
    let mut seen = 0;
    for id in idx.iter_ids().filter(|&id| idx.is_live(id)) {
        let e = idx.entry(id).unwrap();
        let path = idx.path(id).unwrap();
        if e.flags.contains(EntryFlags::LOSSY_NAME) {
            continue;
        }
        let m = fs::symlink_metadata(&path).unwrap();
        assert_eq!(e.file_id.lo, m.ino(), "{}", path.display());
        assert_eq!(e.file_id.hi, m.dev(), "{}", path.display());
        assert_eq!(e.allocated, m.blocks() * 512, "{}", path.display());
        if m.is_dir() {
            assert!(e.is_dir());
            assert_eq!(e.logical, 0);
        } else {
            assert_eq!(e.logical, m.size(), "{}", path.display());
            assert_eq!(e.nlink as u64, m.nlink());
            assert_eq!(e.flags.contains(EntryFlags::HARDLINKED), m.nlink() > 1);
        }
        assert_eq!(e.flags.contains(EntryFlags::SYMLINK), m.file_type().is_symlink());
        seen += 1;
    }
    // Every directory entry std sees (minus the lossy one) is in the index.
    let mut expect = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            if e.file_name().to_str().is_none() {
                continue;
            }
            expect += 1;
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            }
        }
    }
    assert_eq!(seen, expect + 1, "children plus the root");
    assert!(idx.lookup(&root.join("d0/link/f1")).is_none(), "symlinks are not followed");
    let hidden = idx.lookup(&root.join(".hidden")).unwrap();
    assert!(idx.entry(hidden).unwrap().flags.contains(EntryFlags::HIDDEN));
    let lossy = idx
        .iter_ids()
        .filter(|&id| idx.is_live(id))
        .any(|id| idx.entry(id).unwrap().flags.contains(EntryFlags::LOSSY_NAME));
    assert!(lossy);
}

#[test]
fn scanner_options_depth_exclude_cancel() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    fixture(root);
    let mut ctx = ScanContext::new();
    ctx.options.max_depth = Some(1);
    let idx = scan_with(root, &ctx).unwrap();
    assert!(idx.lookup(&root.join("d3/f1")).is_some());
    assert!(idx.lookup(&root.join("d3/sub")).is_some());
    assert!(idx.lookup(&root.join("d3/sub/deeper")).is_none());

    let mut ctx = ScanContext::new();
    ctx.options.exclude = vec![root.join("d4")];
    let idx = scan_with(root, &ctx).unwrap();
    assert!(idx.lookup(&root.join("d4")).is_none());
    assert!(idx.lookup(&root.join("d5/f1")).is_some());

    let ctx = ScanContext::new();
    ctx.cancel.cancel();
    assert!(scan_with(root, &ctx).is_err());

    assert!(
        StatxScanner::new()
            .scan(&root.join("d0/f0"), &mut IndexBuilder::fragment(), &ScanContext::new())
            .is_err()
    );
}

#[test]
fn probe_reports_linux_scanner() {
    let t = tempfile::tempdir().unwrap();
    let p = probe(t.path());
    assert_eq!(p.best_scanner, dirscape_core::ScannerKind::LinuxStatx);
    assert!(p.total_bytes > 0);
    assert!(p.mount_root.is_absolute());
    assert!(matches!(
        p.best_feed,
        dirscape_core::FeedKind::Inotify | dirscape_core::FeedKind::Fanotify
    ));
}

#[test]
fn pseudo_filesystems_are_not_entered() {
    // Scanning "/" with a depth limit must list /proc and /sys as leaves without descending.
    let mut ctx = ScanContext::new();
    ctx.options.max_depth = Some(2);
    ctx.options.cross_filesystems = true;
    let idx = scan_with(Path::new("/"), &ctx).unwrap();
    if let Some(p) = idx.lookup(Path::new("/proc")) {
        assert_eq!(idx.child_count(p), 0, "/proc must not be entered");
    }
    if let Some(s) = idx.lookup(Path::new("/sys")) {
        assert_eq!(idx.child_count(s), 0, "/sys must not be entered");
    }
}

/// Drain the feed into the index until it has been quiet for `quiet`.
fn pump(
    feed: &mut dyn ChangeFeed,
    idx: &mut Index,
    quiet: Duration,
    limit: Duration,
) -> Vec<FsChange> {
    let cancel = dirscape_core::CancelToken::new();
    let start = Instant::now();
    let mut last = Instant::now();
    let mut rescans = Vec::new();
    while start.elapsed() < limit {
        let b = feed.next_batch(Duration::from_millis(100), &cancel).expect("batch");
        if b.changes.is_empty() {
            if last.elapsed() >= quiet {
                break;
            }
            continue;
        }
        last = Instant::now();
        for c in &b.changes {
            if std::env::var_os("DIRSCAPE_TEST_TRACE").is_some() {
                let out = idx.clone().apply(c);
                eprintln!("{c:?} -> {out:?}");
            }
            if matches!(c, FsChange::RescanNeeded { .. }) {
                rescans.push(c.clone());
            }
            let _ = idx.apply(c);
        }
    }
    rescans
}

fn storm(root: &Path, outside: &Path) {
    // Creates, nested creates, appends.
    for i in 0..30 {
        write(&root.join(format!("d0/new{i}")), i * 3);
    }
    fs::create_dir_all(root.join("fresh/a/b/c")).unwrap();
    for i in 0..10 {
        write(&root.join(format!("fresh/a/b/c/x{i}")), i);
    }
    let mut f = fs::OpenOptions::new().append(true).open(root.join("d5/f5")).unwrap();
    std::io::Write::write_all(&mut f, &[b'y'; 5000]).unwrap();
    drop(f);
    // Renames: directory, file across directories, replace an existing file, rename a fresh
    // directory right after filling it.
    fs::rename(root.join("d0"), root.join("d0_renamed")).unwrap();
    fs::rename(root.join("d1/f1"), root.join("d2/f1moved")).unwrap();
    fs::rename(root.join("d6/f1"), root.join("d6/f2")).unwrap();
    fs::rename(root.join("fresh/a"), root.join("fresh/a2")).unwrap();
    // Deletes.
    fs::remove_dir_all(root.join("d3")).unwrap();
    fs::remove_file(root.join("d4/f0")).unwrap();
    // Create-then-delete.
    write(&root.join("d7/tmp"), 10);
    fs::remove_file(root.join("d7/tmp")).unwrap();
    // Moved in from outside / out to outside.
    fs::create_dir_all(outside.join("tree/a/b")).unwrap();
    write(&outside.join("tree/a/b/z"), 77);
    write(&outside.join("tree/top"), 1);
    fs::rename(outside.join("tree"), root.join("tree_in")).unwrap();
    fs::rename(root.join("d8"), outside.join("d8_out")).unwrap();
    // Links.
    fs::hard_link(root.join("d9/f1"), root.join("d9/hard")).unwrap();
    std::os::unix::fs::symlink("../d10", root.join("d9/sl")).unwrap();
    // Many quick changes in one directory.
    for i in 0..200 {
        let p = root.join(format!("d11/churn{}", i % 20));
        write(&p, i);
        if i % 3 == 0 {
            let _ = fs::remove_file(&p);
        }
    }
}

fn run_storm(open: impl FnOnce(&Path) -> Option<Box<dyn ChangeFeed>>) {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("root");
    let outside = t.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    fixture(&root);
    let Some(mut feed) = open(&root) else {
        eprintln!("feed unavailable here; skipped");
        return;
    };
    let mut idx = scan(&root);
    // Changed between the scan and attach: must be picked up by attach.
    write(&root.join("d2/during_scan"), 12);
    feed.attach(&idx).expect("attach");
    let rescans =
        pump(feed.as_mut(), &mut idx, Duration::from_millis(300), Duration::from_secs(10));
    assert!(rescans.is_empty(), "{rescans:?}");
    storm(&root, &outside);
    let rescans =
        pump(feed.as_mut(), &mut idx, Duration::from_millis(1500), Duration::from_secs(60));
    assert!(rescans.is_empty(), "unexpected rescans: {rescans:?}");
    let fresh = scan(&root);
    let (a, b) = (snapshot(&idx), snapshot(&fresh));
    assert!(a == b, "feed index differs from a fresh scan:\n{}", diff(&a, &b));
}

#[test]
fn inotify_storm_matches_fresh_scan() {
    run_storm(|root| Some(Box::new(InotifyFeed::open(root).expect("inotify"))));
}

#[test]
fn fanotify_storm_matches_fresh_scan() {
    run_storm(|root| match FanotifyFeed::open(root) {
        Ok(f) => Some(Box::new(f)),
        Err(e) => {
            eprintln!("fanotify not available ({e})");
            None
        }
    });
}

#[test]
fn open_feed_is_fresh_and_resume_is_ignored() {
    let t = tempfile::tempdir().unwrap();
    let cursor = dirscape_core::ChangeCursor::from_u64s(&[42]);
    let opened = open_feed(t.path(), Some(&cursor), false).unwrap().expect("feed");
    assert_eq!(opened.start, dirscape_core::FeedStart::Fresh);
    assert_eq!(opened.feed.kind(), dirscape_core::FeedKind::Inotify);
    assert!(open_feed(&t.path().join("missing"), None, false).unwrap().is_none());
}

#[test]
fn root_deleted_asks_for_rescan() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("r");
    fs::create_dir(&root).unwrap();
    write(&root.join("a"), 1);
    let mut feed = InotifyFeed::open(&root).unwrap();
    let mut idx = scan(&root);
    feed.attach(&idx).unwrap();
    fs::remove_dir_all(&root).unwrap();
    let rescans = pump(&mut feed, &mut idx, Duration::from_millis(500), Duration::from_secs(10));
    assert!(
        rescans.iter().any(|c| matches!(c, FsChange::RescanNeeded { scope: None, .. })),
        "{rescans:?}"
    );
}

#[test]
fn apply_outcomes_are_resolvable_for_simple_changes() {
    // A single create must resolve against the scanned index (paths use the index spelling).
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    fs::create_dir(root.join("a")).unwrap();
    let mut feed = InotifyFeed::open(root).unwrap();
    let mut idx = scan(root);
    feed.attach(&idx).unwrap();
    write(&root.join("a/new"), 5);
    let cancel = dirscape_core::CancelToken::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut done = false;
    while Instant::now() < deadline && !done {
        for c in feed.next_batch(Duration::from_millis(200), &cancel).unwrap().changes {
            let out = idx.apply(&c);
            assert!(matches!(out, ApplyOutcome::Done(_)), "{c:?} -> {out:?}");
            done = true;
        }
    }
    assert!(done);
    assert!(idx.lookup(&root.join("a/new")).is_some());
}
