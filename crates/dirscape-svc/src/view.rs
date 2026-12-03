//! Read-only views over indexes: turning entries into protocol DTOs and answering `top` and
//! `tree` questions. Pure functions over `&Index` (the caller holds the read locks), so they
//! are shared by the service, the CLI fallback and the tests.

use dirscape_core::util::fold_name;
use dirscape_core::{EntryId, Index, Totals};
use dirscape_proto::{NodeDto, SizeBasis, TopKind, TreeNode};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::{Component, Path};

pub fn path_string(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Number of components of `root` when `path` is at or below it (same case rules as the volume),
/// else `None`. Used to pick the volume with the longest matching root.
pub fn root_match_len(root: &Path, path: &Path, case_sensitive: bool) -> Option<usize> {
    let norm = |c: Component<'_>| -> String {
        let s = c.as_os_str().to_string_lossy().into_owned();
        if case_sensitive { s } else { fold_name(&s) }
    };
    let mut r = root.components().peekable();
    let mut p = path.components();
    let mut n = 0usize;
    while let Some(rc) = r.next() {
        // A trailing `.` or a bare separator after a drive prefix still counts as one component.
        let pc = p.next()?;
        if norm(rc) != norm(pc) {
            return None;
        }
        n += 1;
    }
    Some(n)
}

/// Size of `entry` (or of the directory subtree when `totals` is given) by the requested basis.
pub fn size_by(logical: u64, allocated: u64, by: SizeBasis) -> u64 {
    match by {
        SizeBasis::Logical => logical,
        SizeBasis::Allocated => allocated,
    }
}

/// `NodeDto` for one live entry. Directories carry subtree totals.
pub fn node_dto(volume: u32, index: &Index, id: EntryId, score: u32) -> Option<NodeDto> {
    let e = index.entry(id)?;
    let path = index.path(id)?;
    let path_s = path_string(&path);
    let mut name = index.name(id).unwrap_or("").to_string();
    if name.is_empty() {
        name = path_s.clone();
    }
    let mut dto = NodeDto {
        volume,
        path: path_s,
        name,
        is_dir: e.is_dir(),
        logical: e.logical,
        allocated: e.allocated,
        files: 0,
        dirs: 0,
        modified: e.modified,
        created: e.created,
        flags: e.flags.0,
        score,
    };
    if e.is_dir() {
        if let Some(t) = index.totals(id) {
            apply_totals(&mut dto, &t);
        }
    }
    Some(dto)
}

pub fn apply_totals(dto: &mut NodeDto, t: &Totals) {
    dto.logical = t.logical;
    dto.allocated = t.allocated;
    dto.files = t.files;
    dto.dirs = t.dirs;
}

/// One scope for `top`: an index and a directory in it.
pub struct Scope<'a> {
    pub volume: u32,
    pub index: &'a Index,
    pub id: EntryId,
}

struct Cand {
    key: u64,
    scope: usize,
    id: EntryId,
}

impl PartialEq for Cand {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o).is_eq()
    }
}
impl Eq for Cand {}
impl PartialOrd for Cand {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Cand {
    /// "Bigger" = ranks higher: larger key first; ties by scope then id ascending (stable).
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.key
            .cmp(&o.key)
            .then_with(|| (o.scope, o.id.0).cmp(&(self.scope, self.id.0)))
    }
}

/// The `count` biggest items across `scopes`.
///
/// * `TopKind::Both` (default): the immediate children of each scope, directories by subtree
///   total, files by their own size. This is the "where is my space going" listing.
/// * `TopKind::Dirs`: the immediate child directories only.
/// * `TopKind::Files`: the biggest individual files at ANY depth below each scope
///   (hard links counted once).
pub fn top_items(scopes: &[Scope<'_>], count: usize, by: SizeBasis, kind: TopKind) -> Vec<NodeDto> {
    if count == 0 {
        return Vec::new();
    }
    let mut heap: BinaryHeap<Reverse<Cand>> = BinaryHeap::with_capacity(count + 1);
    let mut offer = |c: Cand| {
        if heap.len() < count {
            heap.push(Reverse(c));
        } else if let Some(Reverse(min)) = heap.peek() {
            if c > *min {
                heap.pop();
                heap.push(Reverse(c));
            }
        }
    };
    for (si, scope) in scopes.iter().enumerate() {
        let idx = scope.index;
        match kind {
            TopKind::Files => {
                let mut stack = vec![scope.id];
                while let Some(cur) = stack.pop() {
                    for c in idx.children(cur) {
                        let Some(e) = idx.entry(c) else { continue };
                        if e.is_dir() {
                            stack.push(c);
                        } else if idx.is_counted(c) {
                            offer(Cand { key: size_by(e.logical, e.allocated, by), scope: si, id: c });
                        }
                    }
                }
            }
            TopKind::Dirs | TopKind::Both => {
                for c in idx.children(scope.id) {
                    let Some(e) = idx.entry(c) else { continue };
                    if e.is_dir() {
                        let t = idx.totals(c).unwrap_or_default();
                        offer(Cand { key: size_by(t.logical, t.allocated, by), scope: si, id: c });
                    } else if kind == TopKind::Both && idx.is_counted(c) {
                        offer(Cand { key: size_by(e.logical, e.allocated, by), scope: si, id: c });
                    }
                }
            }
        }
    }
    let mut kept: Vec<Cand> = heap.into_iter().map(|Reverse(c)| c).collect();
    kept.sort_by(|a, b| b.cmp(a));
    kept.into_iter()
        .filter_map(|c| {
            let s = &scopes[c.scope];
            node_dto(s.volume, s.index, c.id, 0)
        })
        .collect()
}

/// A trimmed directory tree below `id`.
pub fn build_tree(
    volume: u32,
    index: &Index,
    id: EntryId,
    depth: u32,
    max_children: usize,
    by: SizeBasis,
    min_bytes: u64,
) -> Option<TreeNode> {
    let node = node_dto(volume, index, id, 0)?;
    let mut out = TreeNode { node, ..Default::default() };
    if depth == 0 || !index.entry(id).is_some_and(|e| e.is_dir()) {
        return Some(out);
    }
    struct Child {
        id: EntryId,
        size: u64,
        name: String,
    }
    let mut kids: Vec<Child> = Vec::new();
    for c in index.children(id) {
        let Some(e) = index.entry(c) else { continue };
        let size = if e.is_dir() {
            let t = index.totals(c).unwrap_or_default();
            size_by(t.logical, t.allocated, by)
        } else if index.is_counted(c) {
            size_by(e.logical, e.allocated, by)
        } else {
            0
        };
        kids.push(Child { id: c, size, name: index.name(c).unwrap_or("").to_string() });
    }
    kids.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
    for k in kids {
        if out.children.len() < max_children && k.size >= min_bytes {
            if let Some(child) = build_tree(volume, index, k.id, depth - 1, max_children, by, min_bytes) {
                out.children.push(child);
                continue;
            }
        }
        out.omitted_children += 1;
        out.omitted_bytes += k.size;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirscape_core::{Entry, IndexBuilder, VolumeId, VolumeInfo};

    fn sample() -> Index {
        let mut info = VolumeInfo::simple(VolumeId(1), "t", if cfg!(windows) { r"C:\r" } else { "/r" });
        info.case_sensitive = true;
        let mut b = IndexBuilder::new(info);
        let root = EntryId::ROOT;
        let a = b.add(root, "a", Entry::dir());
        let bdir = b.add(root, "b", Entry::dir());
        b.add(a, "big.bin", Entry::file(1000, 1024));
        b.add(a, "small.txt", Entry::file(10, 4096));
        b.add(bdir, "mid.bin", Entry::file(500, 512));
        b.add(root, "top.txt", Entry::file(200, 4096));
        b.finish().unwrap()
    }

    fn names(v: &[NodeDto]) -> Vec<&str> {
        v.iter().map(|n| n.name.as_str()).collect()
    }

    #[test]
    fn top_children_and_files() {
        let idx = sample();
        let scopes = [Scope { volume: 1, index: &idx, id: EntryId::ROOT }];
        let both = top_items(&scopes, 10, SizeBasis::Allocated, TopKind::Both);
        // a = 1024+4096 = 5120, top.txt = 4096, b = 512
        assert_eq!(names(&both), vec!["a", "top.txt", "b"]);
        assert_eq!(both[0].files, 2);
        let dirs = top_items(&scopes, 10, SizeBasis::Logical, TopKind::Dirs);
        assert_eq!(names(&dirs), vec!["a", "b"]);
        let files = top_items(&scopes, 2, SizeBasis::Logical, TopKind::Files);
        assert_eq!(names(&files), vec!["big.bin", "mid.bin"]);
        assert!(top_items(&scopes, 0, SizeBasis::Logical, TopKind::Both).is_empty());
    }

    #[test]
    fn tree_trims_and_counts_omitted() {
        let idx = sample();
        let t = build_tree(1, &idx, EntryId::ROOT, 2, 2, SizeBasis::Allocated, 0).unwrap();
        assert_eq!(t.children.len(), 2);
        assert_eq!(t.omitted_children, 1);
        assert_eq!(t.omitted_bytes, 512);
        assert_eq!(t.children[0].node.name, "a");
        assert_eq!(t.children[0].children.len(), 2);
        let flat = build_tree(1, &idx, EntryId::ROOT, 0, 2, SizeBasis::Allocated, 0).unwrap();
        assert!(flat.children.is_empty());
        let min = build_tree(1, &idx, EntryId::ROOT, 1, 10, SizeBasis::Allocated, 1000).unwrap();
        assert_eq!(min.children.len(), 2);
        assert_eq!(min.omitted_children, 1);
    }

    #[test]
    fn root_matching() {
        let r = Path::new(if cfg!(windows) { r"C:\Data" } else { "/data" });
        let inside = Path::new(if cfg!(windows) { r"c:\data\x\y" } else { "/data/x/y" });
        let outside = Path::new(if cfg!(windows) { r"C:\Other" } else { "/other" });
        if cfg!(windows) {
            assert_eq!(root_match_len(r, inside, false), Some(3));
        } else {
            assert_eq!(root_match_len(r, inside, true), Some(2));
            assert_eq!(root_match_len(r, Path::new("/DATA/x"), true), None);
        }
        assert_eq!(root_match_len(r, outside, false), None);
    }
}
