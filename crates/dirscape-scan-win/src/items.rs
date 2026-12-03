//! Flat (parent key, name, entry) items, as produced by the MFT and USN-enum scanners, and the
//! scan-option filters (exclude, max depth) that need the directory tree before adding them to
//! an `IndexBuilder` with `add_unordered`.

use dirscape_core::{Entry, IndexBuilder, ScanOptions};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// One name to add: `parent_key` is the parent directory's full file reference.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub parent_key: u64,
    pub name: String,
    pub entry: Entry,
}

/// Whether the options require the tree before adding (otherwise items can be streamed).
pub fn needs_filter(opts: &ScanOptions) -> bool {
    !opts.exclude.is_empty() || opts.max_depth.is_some()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    Unknown,
    Busy,
    Done { included: bool, depth: u32 },
}

/// Add `items` to `builder`, dropping excluded paths and everything below `max_depth`.
/// Directory leaves (links, mount points) are never descended because their children never
/// appear under them in the MFT. Returns the number of items added.
pub fn add_filtered(
    builder: &mut IndexBuilder,
    root: &Path,
    root_key: u64,
    items: Vec<Item>,
    opts: &ScanOptions,
) -> u64 {
    if !needs_filter(opts) {
        let n = items.len() as u64;
        for it in items {
            builder.add_unordered(it.parent_key, &it.name, it.entry);
        }
        return n;
    }
    let max = opts.max_depth.unwrap_or(u32::MAX);
    let check_paths = !opts.exclude.is_empty();
    // Directory key -> item index.
    let mut dir_at: HashMap<u64, usize> = HashMap::new();
    for (i, it) in items.iter().enumerate() {
        if it.entry.is_dir() && !it.entry.file_id.is_none() {
            dir_at.entry(it.entry.file_id.lo).or_insert(i);
        }
    }
    let mut st = vec![St::Unknown; items.len()];
    let mut paths: Vec<Option<PathBuf>> = if check_paths { vec![None; items.len()] } else { Vec::new() };

    // Resolve a directory's state iteratively (no recursion: trees can be deep).
    let resolve = |i: usize, st: &mut Vec<St>, paths: &mut Vec<Option<PathBuf>>| {
        let mut chain = vec![i];
        // Walk up until a resolved ancestor, the root, an unknown parent or a cycle.
        let (mut base_inc, mut base_depth, mut base_path) = (true, 0u32, Some(root.to_path_buf()));
        loop {
            let cur = *chain.last().unwrap_or(&i);
            st[cur] = St::Busy;
            let pk = items[cur].parent_key;
            if pk == root_key {
                break;
            }
            match dir_at.get(&pk).copied() {
                Some(p) => match st[p] {
                    St::Done { included, depth } => {
                        base_inc = included && depth <= max;
                        base_depth = depth;
                        base_path = if check_paths { paths[p].clone() } else { None };
                        break;
                    }
                    St::Unknown => chain.push(p),
                    St::Busy => {
                        // Cycle: let the builder put it under <orphaned>.
                        base_path = None;
                        break;
                    }
                },
                None => {
                    // Unknown parent: orphan; keep it (the builder files it under <orphaned>).
                    base_path = None;
                    break;
                }
            }
        }
        while let Some(cur) = chain.pop() {
            let depth = base_depth.saturating_add(1);
            let path = base_path.as_ref().map(|p| p.join(&items[cur].name));
            let excluded = path.as_ref().is_some_and(|p| opts.exclude.iter().any(|x| p.starts_with(x)));
            let included = base_inc && !excluded;
            st[cur] = St::Done { included, depth };
            if check_paths {
                paths[cur] = path.clone();
            }
            base_inc = included && depth <= max;
            base_depth = depth;
            base_path = path;
        }
    };

    for i in 0..items.len() {
        if items[i].entry.is_dir() && st[i] == St::Unknown {
            resolve(i, &mut st, &mut paths);
        }
    }

    let mut added = 0u64;
    for (i, it) in items.into_iter().enumerate() {
        let keep = if it.entry.is_dir() {
            matches!(st[i], St::Done { included: true, .. })
        } else {
            // A file is kept when its parent is listed and its own path is not excluded.
            let (parent_ok, parent_path) = if it.parent_key == root_key {
                (true, Some(root.to_path_buf()))
            } else {
                match dir_at.get(&it.parent_key).map(|&p| (p, st[p])) {
                    Some((p, St::Done { included, depth })) => (
                        included && depth <= max,
                        if check_paths { paths[p].clone() } else { None },
                    ),
                    _ => (true, None),
                }
            };
            parent_ok
                && !(check_paths
                    && parent_path
                        .map(|pp| pp.join(&it.name))
                        .is_some_and(|p| opts.exclude.iter().any(|x| p.starts_with(x))))
        };
        if keep {
            builder.add_unordered(it.parent_key, &it.name, it.entry);
            added += 1;
        }
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirscape_core::{EntryId, FileId, VolumeId, VolumeInfo};

    fn dir(key: u64) -> Entry {
        Entry::dir().with_file_id(FileId::new(key, 0))
    }

    #[test]
    fn exclude_and_depth() {
        let root = Path::new(r"C:\");
        let items = vec![
            Item { parent_key: 5, name: "a".into(), entry: dir(10) },
            Item { parent_key: 10, name: "b".into(), entry: dir(11) },
            Item { parent_key: 11, name: "deep.txt".into(), entry: Entry::file(1, 1) },
            Item { parent_key: 10, name: "x.txt".into(), entry: Entry::file(2, 2) },
            Item { parent_key: 5, name: "skip".into(), entry: dir(12) },
            Item { parent_key: 12, name: "y.txt".into(), entry: Entry::file(3, 3) },
            Item { parent_key: 5, name: "top.txt".into(), entry: Entry::file(4, 4) },
        ];
        let info = VolumeInfo::simple(VolumeId(1), "c", root);
        let mut b = IndexBuilder::new(info.clone());
        b.set_root_key(5);
        let opts = ScanOptions { exclude: vec![root.join("skip")], ..ScanOptions::default() };
        assert_eq!(add_filtered(&mut b, root, 5, items.clone(), &opts), 5);
        let idx = b.finish().unwrap();
        assert!(idx.lookup(&root.join("a").join("b").join("deep.txt")).is_some());
        assert!(idx.lookup(&root.join("skip")).is_none());

        // max_depth = 1: root (0) and its child directories (1) are listed; nothing deeper.
        let mut b = IndexBuilder::new(info);
        b.set_root_key(5);
        let opts = ScanOptions { max_depth: Some(1), ..ScanOptions::default() };
        add_filtered(&mut b, root, 5, items, &opts);
        let idx = b.finish().unwrap();
        assert!(idx.lookup(&root.join("a").join("x.txt")).is_some());
        assert!(idx.lookup(&root.join("a").join("b")).is_some());
        assert!(idx.lookup(&root.join("a").join("b").join("deep.txt")).is_none());
        assert_eq!(idx.child_count(EntryId::ROOT), 3);
    }
}
