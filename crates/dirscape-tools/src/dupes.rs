//! Duplicate finder: size groups from the index (free), then a 64 KB head+tail BLAKE3, then the
//! full BLAKE3 only for files that still collide.
//!
//! Rules: empty files and links are never candidates; hard links (same file identity) are one
//! file, not duplicates; cloud-only placeholders are skipped so nothing is downloaded;
//! unreadable files are skipped and listed; sizes come from the index but every file is
//! re-stat'ed before it is read.

use crate::os;
use crate::util::{self, hex, partial_hash, skipped};
use crate::Result;
use dirscape_core::{CancelToken, EntryFlags, EntryId, Index};
use dirscape_proto::{
    DupeFile, DupeGroup, DupesRequest, DupesResponse, KeepRule, ProgressDto, SkippedItem,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

const MAX_SKIPPED: usize = 1000;
const MAX_THREADS: usize = 4;

struct Cand {
    vol: usize,
    path: PathBuf,
    size: u64,
    index_modified: i64,
}

struct Stat {
    modified: i64,
    ident: Option<(u64, u64)>,
}

/// Run `f` over `tasks` on a small pool; `on_result` runs on the calling thread.
fn run_pool<T: Sync, R: Send>(
    tasks: &[T],
    cancel: &CancelToken,
    f: impl Fn(&T) -> R + Sync,
    mut on_result: impl FnMut(usize, R),
) {
    if tasks.is_empty() {
        return;
    }
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, MAX_THREADS);
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel::<(usize, R)>();
    std::thread::scope(|s| {
        for _ in 0..threads.min(tasks.len()) {
            let tx = tx.clone();
            let (next, f) = (&next, &f);
            s.spawn(move || {
                loop {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= tasks.len() {
                        break;
                    }
                    if tx.send((i, f(&tasks[i]))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (i, r) in rx {
            on_result(i, r);
        }
    });
}

fn note_skip(list: &mut Vec<SkippedItem>, overflow: &mut u64, item: SkippedItem) {
    if list.len() < MAX_SKIPPED {
        list.push(item);
    } else {
        *overflow += 1;
    }
}

/// Group by size (free from the index), then 64 KB head+tail hash, then full BLAKE3.
/// Hard links (same `FileId`) are NOT duplicates. Unreadable files are skipped and listed.
/// Hashing runs on a bounded thread pool; honors `cancel` (partial results, `complete = false`).
pub fn find_duplicates(
    indexes: &[&Index],
    request: &DupesRequest,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(ProgressDto),
) -> Result<DupesResponse> {
    let mut skipped_items: Vec<SkippedItem> = Vec::new();
    let mut overflow = 0u64;
    let mut complete = true;

    // ---- Stage 0: candidates from the indexes, grouped by size. -------------------------------
    let scopes: Vec<PathBuf> = request.paths.iter().map(PathBuf::from).collect();
    let mut by_size: BTreeMap<u64, Vec<(usize, EntryId)>> = BTreeMap::new();
    let mut seen_identity: HashSet<(usize, u64, u64)> = HashSet::new();
    let min_size = request.min_size.max(1);
    let mut examined = 0u64;

    for (vi, index) in indexes.iter().enumerate() {
        let mut roots: Vec<EntryId> = Vec::new();
        if scopes.is_empty() {
            roots.push(EntryId::ROOT);
        } else {
            for s in &scopes {
                if let Some(id) = index.lookup(s) {
                    roots.push(id);
                }
            }
        }
        let mut visited: HashSet<EntryId> = HashSet::new();
        let mut stack = roots;
        while let Some(id) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            let Some(e) = index.entry(id) else { continue };
            if e.is_dir() {
                stack.extend(index.children(id));
                continue;
            }
            if e.logical < min_size
                || e.flags.intersects(EntryFlags::SYMLINK)
                || e.flags.intersects(EntryFlags::REPARSE_POINT)
                || e.flags.intersects(EntryFlags::CLOUD_ONLY)
                || e.flags.intersects(EntryFlags::MOUNT_POINT)
            {
                continue;
            }
            if e.flags.intersects(EntryFlags::UNREADABLE) || e.flags.intersects(EntryFlags::LOSSY_NAME) {
                if let Some(p) = index.path(id) {
                    let why = if e.flags.intersects(EntryFlags::UNREADABLE) {
                        "unreadable when indexed"
                    } else {
                        "name is not valid Unicode; not touched by path"
                    };
                    note_skip(&mut skipped_items, &mut overflow, skipped(&p, why));
                }
                continue;
            }
            // Hard links: one file identity is one candidate, whatever it is called.
            if !e.file_id.is_none() && !seen_identity.insert((vi, e.file_id.lo, e.file_id.hi)) {
                continue;
            }
            examined += 1;
            by_size.entry(e.logical).or_default().push((vi, id));
        }
    }
    by_size.retain(|_, v| v.len() >= 2);

    // ---- Stage 1: stat + partial hash. ------------------------------------------------------
    let mut cands: Vec<Cand> = Vec::new();
    for (size, members) in &by_size {
        for &(vi, id) in members {
            let index = indexes[vi];
            if let Some(path) = index.path(id) {
                let e = index.entry(id);
                cands.push(Cand {
                    vol: vi,
                    path,
                    size: *size,
                    index_modified: e.map(|e| e.modified).unwrap_or(0),
                });
            }
        }
    }
    drop(by_size);

    type Stage1 = std::result::Result<(blake3::Hash, bool, Stat), String>;
    let total = cands.len() as u64;
    let mut stage1: Vec<Option<Stage1>> = (0..cands.len()).map(|_| None).collect();
    let mut done = 0u64;
    progress(ProgressDto {
        stage: "dupes:partial".into(),
        done: 0,
        total: Some(total),
        message: format!("{total} files share a size with another file"),
    });
    let mut hashed = 0u64;
    run_pool(
        &cands,
        cancel,
        |c: &Cand| -> Stage1 {
            let md = std::fs::symlink_metadata(&c.path).map_err(|e| e.to_string())?;
            if os::is_link_like(&md) || !md.is_file() {
                return Err("no longer a regular file".into());
            }
            if md.len() != c.size {
                return Err("size changed since it was indexed".into());
            }
            let ident = os::file_identity(&c.path, false).ok();
            let (h, full) = partial_hash(&c.path, c.size).map_err(|e| e.to_string())?;
            let modified = md
                .modified()
                .map(dirscape_core::util::system_time_to_micros)
                .unwrap_or(c.index_modified);
            Ok((h, full, Stat { modified, ident }))
        },
        |i, r| {
            done += 1;
            hashed += 1;
            stage1[i] = Some(r);
            if done % 64 == 0 {
                progress(ProgressDto {
                    stage: "dupes:partial".into(),
                    done,
                    total: Some(total),
                    message: String::new(),
                });
            }
        },
    );
    if cancel.is_cancelled() {
        complete = false;
    }

    // Group by (size, partial hash); drop failures and real-identity duplicates (hard links the
    // index did not know about).
    struct Ok1 {
        cand: usize,
        full: bool,
        stat: Stat,
    }
    let mut groups1: HashMap<(u64, [u8; 32]), Vec<Ok1>> = HashMap::new();
    for (i, slot) in stage1.into_iter().enumerate() {
        match slot {
            None => {}
            Some(Err(why)) => {
                note_skip(&mut skipped_items, &mut overflow, skipped(&cands[i].path, why))
            }
            Some(Ok((h, full, stat))) => {
                groups1
                    .entry((cands[i].size, *h.as_bytes()))
                    .or_default()
                    .push(Ok1 { cand: i, full, stat });
            }
        }
    }
    let mut candidates2: Vec<(u64, [u8; 32], Vec<Ok1>)> = Vec::new();
    for ((size, h), mut members) in groups1 {
        // Same (volume, file) seen twice means two names for one file.
        let mut seen: HashSet<(usize, u64, u64)> = HashSet::new();
        members.retain(|m| match m.stat.ident {
            Some((a, b)) => seen.insert((cands[m.cand].vol, a, b)),
            None => true,
        });
        if members.len() >= 2 {
            candidates2.push((size, h, members));
        }
    }

    // ---- Stage 2: full hash where the partial hash was not already the whole file. ------------
    struct Task {
        group: usize,
        member: usize,
    }
    let mut tasks: Vec<Task> = Vec::new();
    for (gi, (_, _, members)) in candidates2.iter().enumerate() {
        if !members[0].full {
            for mi in 0..members.len() {
                tasks.push(Task { group: gi, member: mi });
            }
        }
    }
    let mut full_hashes: HashMap<(usize, usize), std::result::Result<blake3::Hash, String>> =
        HashMap::new();
    if !complete {
        // Cancelled before stage 2: report nothing half-verified.
    } else {
        let total2 = tasks.len() as u64;
        progress(ProgressDto {
            stage: "dupes:full".into(),
            done: 0,
            total: Some(total2),
            message: format!("{total2} files need a full hash"),
        });
        let mut done2 = 0u64;
        run_pool(
            &tasks,
            cancel,
            |t: &Task| {
                let c = &cands[candidates2[t.group].2[t.member].cand];
                util::hash_file(&c.path).map_err(|e| e.to_string())
            },
            |i, r| {
                done2 += 1;
                hashed += 1;
                full_hashes.insert((tasks[i].group, tasks[i].member), r);
                if done2 % 16 == 0 {
                    progress(ProgressDto {
                        stage: "dupes:full".into(),
                        done: done2,
                        total: Some(total2),
                        message: String::new(),
                    });
                }
            },
        );
        if cancel.is_cancelled() {
            complete = false;
        }
    }

    // ---- Assemble groups. ----------------------------------------------------------------
    let mut groups: Vec<DupeGroup> = Vec::new();
    if complete {
        for (gi, (size, partial, members)) in candidates2.iter().enumerate() {
            let full_in_stage1 = members[0].full;
            let mut by_hash: BTreeMap<[u8; 32], Vec<usize>> = BTreeMap::new();
            for (mi, m) in members.iter().enumerate() {
                let h = if full_in_stage1 {
                    *partial
                } else {
                    match full_hashes.remove(&(gi, mi)) {
                        Some(Ok(h)) => *h.as_bytes(),
                        Some(Err(why)) => {
                            note_skip(
                                &mut skipped_items,
                                &mut overflow,
                                skipped(&cands[m.cand].path, why),
                            );
                            continue;
                        }
                        None => continue,
                    }
                };
                by_hash.entry(h).or_default().push(mi);
            }
            for (h, idxs) in by_hash {
                if idxs.len() < 2 {
                    continue;
                }
                let mut files: Vec<(DupeFile, bool)> = idxs
                    .iter()
                    .map(|&mi| {
                        let m = &members[mi];
                        let c = &cands[m.cand];
                        let ci = !indexes[c.vol].info().case_sensitive;
                        (
                            DupeFile {
                                volume: indexes[c.vol].info().id.0,
                                path: c.path.display().to_string(),
                                modified: m.stat.modified,
                            },
                            ci,
                        )
                    })
                    .collect();
                files.sort_by(|a, b| a.0.path.cmp(&b.0.path));
                let suggested = request.keep.as_ref().and_then(|r| suggest_keep(r, &files));
                groups.push(DupeGroup {
                    size: *size,
                    hash: hex(&blake3::Hash::from_bytes(h)),
                    wasted_bytes: size * (files.len() as u64 - 1),
                    files: files.into_iter().map(|f| f.0).collect(),
                    suggested_keep: suggested,
                });
            }
        }
    }
    groups.sort_by(|a, b| b.wasted_bytes.cmp(&a.wasted_bytes).then(a.hash.cmp(&b.hash)));
    let total_wasted: u64 = groups.iter().map(|g| g.wasted_bytes).sum();
    if groups.len() > request.max_groups {
        groups.truncate(request.max_groups);
        complete = false;
    }
    if overflow > 0 {
        skipped_items.push(SkippedItem {
            path: String::new(),
            reason: format!("{overflow} more files were skipped (list capped at {MAX_SKIPPED})"),
        });
    }
    Ok(DupesResponse {
        groups,
        total_wasted_bytes: total_wasted,
        files_examined: examined,
        files_hashed: hashed,
        skipped: skipped_items,
        complete,
    })
}

/// Which file in a group the rule says to keep (index into `files`, which is sorted by path).
fn suggest_keep(rule: &KeepRule, files: &[(DupeFile, bool)]) -> Option<usize> {
    let tie = |a: &DupeFile, b: &DupeFile| {
        a.path.chars().count().cmp(&b.path.chars().count()).then(a.path.cmp(&b.path))
    };
    let best = |cmp: &dyn Fn(&DupeFile, &DupeFile) -> std::cmp::Ordering| {
        (0..files.len()).min_by(|&a, &b| cmp(&files[a].0, &files[b].0))
    };
    match rule {
        KeepRule::Newest => best(&|a, b| b.modified.cmp(&a.modified).then(tie(a, b))),
        KeepRule::Oldest => best(&|a, b| a.modified.cmp(&b.modified).then(tie(a, b))),
        KeepRule::ShortestPath => best(&tie),
        KeepRule::InFolder { path } => {
            let folder = PathBuf::from(path);
            (0..files.len())
                .filter(|&i| {
                    util::path_starts_with(&PathBuf::from(&files[i].0.path), &folder, files[i].1)
                })
                .min_by(|&a, &b| tie(&files[a].0, &files[b].0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::index_of_dir;
    use std::path::Path;

    fn req(min: u64) -> DupesRequest {
        DupesRequest { paths: vec![], min_size: min, max_groups: 100, keep: None }
    }

    fn write(p: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    fn find(idx: &Index, r: &DupesRequest) -> DupesResponse {
        find_duplicates(&[idx], r, &CancelToken::new(), &mut |_| {}).unwrap()
    }

    #[test]
    fn finds_duplicates_across_all_three_stages() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let big = vec![5u8; 300_000]; // > 128 KiB: needs the full hash
        let mut big_diff_middle = big.clone();
        big_diff_middle[150_000] = 6; // same head and tail, different middle
        write(&r.join("a/big1.bin"), &big);
        write(&r.join("b/big2.bin"), &big);
        write(&r.join("c/big3.bin"), &big_diff_middle);
        write(&r.join("a/small1.txt"), b"same small content");
        write(&r.join("b/small2.txt"), b"same small content");
        write(&r.join("c/small3.txt"), b"other small content!"); // different size
        write(&r.join("c/unique.bin"), &vec![1u8; 300_001]);
        let idx = index_of_dir(r, 1);
        let out = find(&idx, &req(1));
        assert!(out.complete);
        assert_eq!(out.groups.len(), 2, "{:?}", out.groups);
        let big_g = out.groups.iter().find(|g| g.size == 300_000).unwrap();
        assert_eq!(big_g.files.len(), 2, "the middle-byte difference must be caught by the full hash");
        assert_eq!(big_g.hash, blake3::hash(&big).to_hex().to_string());
        assert_eq!(big_g.wasted_bytes, 300_000);
        let small = out.groups.iter().find(|g| g.size == 18).unwrap();
        assert_eq!(small.hash, blake3::hash(b"same small content").to_hex().to_string());
        assert_eq!(out.groups[0].size, 300_000, "biggest waste first");
        assert_eq!(out.total_wasted_bytes, 300_018);
        assert!(out.files_hashed >= 5);
    }

    #[test]
    fn hard_links_are_not_duplicates() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(&r.join("orig.dat"), &vec![9u8; 4096]);
        std::fs::hard_link(r.join("orig.dat"), r.join("link.dat")).unwrap();
        let idx = index_of_dir(r, 1);
        let out = find(&idx, &req(1));
        assert!(out.groups.is_empty(), "two names for one file: {:?}", out.groups);

        // A real copy next to the hard-linked pair is still found, once, with one of the links.
        write(&r.join("copy.dat"), &vec![9u8; 4096]);
        let idx = index_of_dir(r, 1);
        let out = find(&idx, &req(1));
        assert_eq!(out.groups.len(), 1);
        assert_eq!(out.groups[0].files.len(), 2);
        assert_eq!(out.groups[0].wasted_bytes, 4096);
    }

    #[test]
    fn hard_links_unknown_to_the_index_are_caught_by_the_os_identity() {
        // An index without file ids (e.g. a scanner that could not read them) still must not
        // call two names of one file duplicates.
        use dirscape_core::{Entry, IndexBuilder, VolumeId, VolumeInfo};
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(&r.join("o.dat"), &vec![3u8; 2048]);
        std::fs::hard_link(r.join("o.dat"), r.join("l.dat")).unwrap();
        let mut b = IndexBuilder::new(VolumeInfo::simple(VolumeId(1), "t", r));
        b.add(EntryId::ROOT, "o.dat", Entry::file(2048, 2048));
        b.add(EntryId::ROOT, "l.dat", Entry::file(2048, 2048));
        let idx = b.finish().unwrap();
        let out = find(&idx, &req(1));
        assert!(out.groups.is_empty(), "{:?}", out.groups);
    }

    #[test]
    fn empty_files_and_min_size_are_ignored() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(&r.join("e1"), b"");
        write(&r.join("e2"), b"");
        write(&r.join("t1"), b"tiny");
        write(&r.join("t2"), b"tiny");
        let idx = index_of_dir(r, 1);
        assert!(find(&idx, &req(0)).groups.iter().all(|g| g.size > 0), "empty files never group");
        assert_eq!(find(&idx, &req(0)).groups.len(), 1);
        assert!(find(&idx, &req(5)).groups.is_empty(), "min_size filters");
    }

    #[test]
    fn unreadable_and_vanished_files_are_skipped_and_listed() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(&r.join("a.bin"), &vec![1u8; 1000]);
        write(&r.join("b.bin"), &vec![1u8; 1000]);
        write(&r.join("c.bin"), &vec![1u8; 1000]);
        let idx = index_of_dir(r, 1);
        std::fs::remove_file(r.join("c.bin")).unwrap(); // gone after indexing
        let out = find(&idx, &req(1));
        assert_eq!(out.groups.len(), 1);
        assert_eq!(out.groups[0].files.len(), 2);
        assert_eq!(out.skipped.len(), 1);
        assert!(out.skipped[0].path.ends_with("c.bin"));
    }

    #[test]
    fn size_changed_since_indexing_is_skipped() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(&r.join("a.bin"), &vec![1u8; 1000]);
        write(&r.join("b.bin"), &vec![1u8; 1000]);
        let idx = index_of_dir(r, 1);
        write(&r.join("b.bin"), &vec![1u8; 1500]);
        let out = find(&idx, &req(1));
        assert!(out.groups.is_empty());
        assert_eq!(out.skipped.len(), 1);
        assert!(out.skipped[0].reason.contains("size changed"));
    }

    #[test]
    fn scope_limits_the_search_and_cross_volume_groups_work() {
        let d1 = tempfile::tempdir().unwrap();
        let d2 = tempfile::tempdir().unwrap();
        write(&d1.path().join("keep/x.bin"), &vec![2u8; 700]);
        write(&d1.path().join("other/x.bin"), &vec![2u8; 700]);
        write(&d2.path().join("x.bin"), &vec![2u8; 700]);
        let (i1, i2) = (index_of_dir(d1.path(), 1), index_of_dir(d2.path(), 2));
        let both = find_duplicates(&[&i1, &i2], &req(1), &CancelToken::new(), &mut |_| {}).unwrap();
        assert_eq!(both.groups.len(), 1);
        assert_eq!(both.groups[0].files.len(), 3);
        let vols: HashSet<u32> = both.groups[0].files.iter().map(|f| f.volume).collect();
        assert_eq!(vols, HashSet::from([1, 2]));
        let scoped = DupesRequest {
            paths: vec![d1.path().join("keep").display().to_string()],
            ..req(1)
        };
        let out = find_duplicates(&[&i1, &i2], &scoped, &CancelToken::new(), &mut |_| {}).unwrap();
        assert!(out.groups.is_empty(), "only one copy inside the scope");
    }

    #[test]
    fn keep_rules_pick_the_right_copy() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let content = vec![4u8; 5000];
        write(&r.join("old/a.bin"), &content);
        write(&r.join("new/deeper/name/b.bin"), &content);
        let t_old = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400 * 30);
        let f = std::fs::File::options().write(true).open(r.join("old/a.bin")).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(t_old)).unwrap();
        drop(f);
        let idx = index_of_dir(r, 1);
        let pick = |keep: KeepRule| {
            let out = find(&idx, &DupesRequest { keep: Some(keep), ..req(1) });
            let g = &out.groups[0];
            g.files[g.suggested_keep.unwrap()].path.clone()
        };
        assert!(pick(KeepRule::Newest).ends_with("b.bin"));
        assert!(pick(KeepRule::Oldest).ends_with("a.bin"));
        assert!(pick(KeepRule::ShortestPath).ends_with("a.bin"));
        let in_new = pick(KeepRule::InFolder { path: r.join("new").display().to_string() });
        assert!(in_new.ends_with("b.bin"));
        let none = find(
            &idx,
            &DupesRequest {
                keep: Some(KeepRule::InFolder { path: r.join("nowhere").display().to_string() }),
                ..req(1)
            },
        );
        assert_eq!(none.groups[0].suggested_keep, None);
    }

    #[test]
    fn max_groups_truncates_and_marks_incomplete() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        for n in 0..3u8 {
            let body = vec![n + 1; 100 * (n as usize + 1)];
            write(&r.join(format!("x{n}.a")), &body);
            write(&r.join(format!("x{n}.b")), &body);
        }
        let idx = index_of_dir(r, 1);
        let out = find(&idx, &DupesRequest { max_groups: 2, ..req(1) });
        assert_eq!(out.groups.len(), 2);
        assert!(!out.complete);
        assert_eq!(out.total_wasted_bytes, 100 + 200 + 300);
        assert_eq!(out.groups[0].size, 300);
    }

    #[test]
    fn cancellation_returns_incomplete_without_error() {
        let d = tempfile::tempdir().unwrap();
        write(&d.path().join("a"), &vec![1u8; 500]);
        write(&d.path().join("b"), &vec![1u8; 500]);
        let idx = index_of_dir(d.path(), 1);
        let cancel = CancelToken::new();
        cancel.cancel();
        let out = find_duplicates(&[&idx], &req(1), &cancel, &mut |_| {}).unwrap();
        assert!(!out.complete);
        assert!(out.groups.is_empty());
    }

    #[test]
    fn progress_is_reported() {
        let d = tempfile::tempdir().unwrap();
        write(&d.path().join("a"), &vec![1u8; 500]);
        write(&d.path().join("b"), &vec![1u8; 500]);
        let idx = index_of_dir(d.path(), 1);
        let mut stages = Vec::new();
        find_duplicates(&[&idx], &req(1), &CancelToken::new(), &mut |p| stages.push(p.stage)).unwrap();
        assert!(stages.iter().any(|s| s == "dupes:partial"));
        assert!(stages.iter().any(|s| s == "dupes:full"));
    }
}
