//! Test helpers: build a core `Index` from a real temp directory (with real file identities, so
//! hard links share a `FileId`) or from a synthetic in-memory tree.

use crate::os;
use dirscape_core::{Entry, EntryFlags, EntryId, FileId, Index, IndexBuilder, VolumeId, VolumeInfo};
use std::path::Path;

pub(crate) fn index_of_dir(root: &Path, vol: u32) -> Index {
    let info = VolumeInfo::simple(VolumeId(vol), &format!("t{vol}"), root);
    let mut b = IndexBuilder::new(info);
    walk(&mut b, EntryId::ROOT, root);
    b.finish().unwrap()
}

fn walk(b: &mut IndexBuilder, parent: EntryId, dir: &Path) {
    let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
    names.sort_by_key(|e| e.file_name());
    for e in names {
        let md = std::fs::symlink_metadata(e.path()).unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        let times = md
            .modified()
            .map(dirscape_core::util::system_time_to_micros)
            .unwrap_or(0);
        if md.is_dir() {
            let id = b.add(parent, &name, Entry::dir().with_times(times, 0));
            walk(b, id, &e.path());
        } else if md.file_type().is_symlink() {
            b.add(
                parent,
                &name,
                Entry::file(md.len(), md.len()).with_flags(EntryFlags::SYMLINK).with_times(times, 0),
            );
        } else {
            let mut ent = Entry::file(md.len(), md.len()).with_times(times, 0);
            if let Ok((vol, idx)) = os::file_identity(&e.path(), false) {
                ent = ent.with_file_id(FileId::new(idx, vol));
            }
            b.add(parent, &name, ent);
        }
    }
}

/// Synthetic tree rooted at a made-up absolute path; no disk access. `spec` lines are
/// `dir path` or `file path size` (paths relative to the root, `/`-separated).
pub(crate) fn synthetic(root: &str, spec: &[&str]) -> Index {
    let info = VolumeInfo::simple(VolumeId(1), "syn", root);
    let mut b = IndexBuilder::new(info);
    let mut dirs: std::collections::HashMap<String, EntryId> = std::collections::HashMap::new();
    dirs.insert(String::new(), EntryId::ROOT);
    for line in spec {
        let mut it = line.split_whitespace();
        let kind = it.next().unwrap();
        let path = it.next().unwrap();
        let (parent_path, name) = match path.rsplit_once('/') {
            Some((p, n)) => (p.to_string(), n.to_string()),
            None => (String::new(), path.to_string()),
        };
        let parent = *dirs.get(&parent_path).unwrap_or_else(|| panic!("parent of {path}"));
        match kind {
            "dir" => {
                let id = b.add(parent, &name, Entry::dir());
                dirs.insert(path.to_string(), id);
            }
            "file" => {
                let size: u64 = it.next().unwrap().parse().unwrap();
                b.add(parent, &name, Entry::file(size, size));
            }
            _ => panic!("bad spec"),
        }
    }
    b.finish().unwrap()
}
