//! Shared fixtures for unit tests.

use dirscape_core::{Entry, EntryId, Index, IndexBuilder, VolumeId, VolumeInfo};

pub fn root_path() -> &'static str {
    if cfg!(windows) { r"C:\t" } else { "/t" }
}

/// `/t` with a/big (5 MiB, 2 files), a/small (4 KiB), ünï (5 MiB).
pub fn sample_index() -> Index {
    let mut info = VolumeInfo::simple(VolumeId(1), "t", root_path());
    info.case_sensitive = true;
    let mut b = IndexBuilder::new(info);
    let root = EntryId::ROOT;
    let a = b.add(root, "a", Entry::dir());
    let big = b.add(a, "big", Entry::dir());
    b.add(big, "f1.bin", Entry::file(3 << 20, 3 << 20));
    b.add(big, "f2.bin", Entry::file(2 << 20, 2 << 20));
    let small = b.add(a, "small", Entry::dir());
    b.add(small, "tiny", Entry::file(10, 4096));
    let u = b.add(root, "ünï", Entry::dir());
    b.add(u, "x", Entry::file(5 << 20, 5 << 20));
    b.finish().unwrap()
}

/// Empty-ish volume `key` with one directory `d` holding a file of `bytes`.
pub fn tiny_index(key: &str, root: &str, bytes: u64) -> Index {
    let mut info = VolumeInfo::simple(VolumeId(7), key, root);
    info.case_sensitive = true;
    let mut b = IndexBuilder::new(info);
    let d = b.add(EntryId::ROOT, "d", Entry::dir());
    b.add(d, "f", Entry::file(bytes, bytes));
    b.finish().unwrap()
}
