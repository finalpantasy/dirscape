//! Directory-level snapshot tables and their on-disk format.
//!
//! A snapshot stores, per directory, the subtree totals (logical, allocated, file count) and
//! nothing else: no file names. Paths are stored relative to the volume root, `/`-separated,
//! sorted and front-coded; the whole body is then LZ4-compressed.
//!
//! File layout (all integers little-endian), format version 1:
//! ```text
//! "DSNP" | version u32 | header_len u32 | header (postcard) | hash8(header)
//!        | body_len u64 | body (lz4, size-prepended) | hash8(body)
//! ```
//! The header carries the root totals, so listing snapshots never decompresses a body. A torn or
//! corrupt file fails its hashes and is ignored by the store.

use crate::util::{abs_of, atomic_write, corrupt, hash8};
use crate::{HistoryError, Result, SnapshotInfo, SnapshotPolicy};
use dirscape_core::util::fold_name;
use dirscape_core::{EntryId, Index, Micros};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAGIC: &[u8; 4] = b"DSNP";
pub const SNAPSHOT_VERSION: u32 = 1;
const MAX_HEADER: u32 = 1 << 20;

/// One directory's subtree totals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirRow {
    /// Path relative to the volume root, `/`-separated. `""` is the root.
    pub rel: String,
    pub logical: u64,
    pub allocated: u64,
    pub files: u64,
}

/// A decoded snapshot, or the directory table of a live index built the same way.
#[derive(Clone, Debug)]
pub struct DirTable {
    pub volume_key: String,
    pub at: Micros,
    pub root_path: PathBuf,
    pub case_sensitive: bool,
    /// Exclusive upper bound on the allocated size of directories that are missing from `rows`
    /// because they were filtered out when the snapshot was taken. `0` = the table is complete.
    pub floor: u64,
    /// Sorted by `rel` (byte order).
    pub rows: Vec<DirRow>,
    lookup: OnceLock<HashMap<String, usize>>,
}

#[derive(Serialize, Deserialize)]
struct Header {
    volume_key: String,
    at: i64,
    root_path: String,
    case_sensitive: bool,
    floor: u64,
    dirs: u64,
    logical: u64,
    allocated: u64,
    files: u64,
}

#[derive(Serialize, Deserialize)]
struct WireRow {
    shared: u32,
    suffix: String,
    logical: u64,
    allocated: u64,
    files: u64,
}

#[derive(Serialize, Deserialize)]
struct Body {
    rows: Vec<WireRow>,
}

impl DirTable {
    pub fn new(
        volume_key: String,
        at: Micros,
        root_path: PathBuf,
        case_sensitive: bool,
        floor: u64,
        mut rows: Vec<DirRow>,
    ) -> DirTable {
        rows.sort_by(|a, b| a.rel.cmp(&b.rel));
        DirTable { volume_key, at, root_path, case_sensitive, floor, rows, lookup: OnceLock::new() }
    }

    /// Build the table of `index` as it is now, applying the snapshot filters of `policy`
    /// (`min_dir_bytes` on allocated bytes, `max_dirs` largest kept). The root is always kept.
    /// Kept directories are ancestor-closed: a kept directory's parent is kept too.
    pub fn from_index(index: &Index, at: Micros, policy: &SnapshotPolicy) -> DirTable {
        let totals = index.all_totals();
        let mut rows: Vec<DirRow> = Vec::new();
        let mut stack: Vec<(EntryId, String)> = vec![(EntryId::ROOT, String::new())];
        while let Some((id, rel)) = stack.pop() {
            let t = totals[id.idx()];
            for c in index.children(id) {
                if index.entry(c).is_some_and(|e| e.is_dir()) {
                    let name = index.name(c).unwrap_or("");
                    let child_rel =
                        if rel.is_empty() { name.to_string() } else { format!("{rel}/{name}") };
                    stack.push((c, child_rel));
                }
            }
            rows.push(DirRow { rel, logical: t.logical, allocated: t.allocated, files: t.files });
        }
        let info = index.info();
        let mut floor = policy.min_dir_bytes;
        rows.retain(|r| r.rel.is_empty() || r.allocated >= policy.min_dir_bytes);
        if rows.len() > policy.max_dirs.max(1) {
            let depth = |r: &DirRow| if r.rel.is_empty() { 0 } else { r.rel.matches('/').count() + 1 };
            // Largest first; shallower first on ties so ancestors outrank descendants.
            rows.sort_by(|a, b| {
                b.allocated
                    .cmp(&a.allocated)
                    .then(depth(a).cmp(&depth(b)))
                    .then(a.rel.cmp(&b.rel))
            });
            let keep = policy.max_dirs.max(1);
            let max_dropped = rows[keep..].iter().map(|r| r.allocated).max().unwrap_or(0);
            rows.truncate(keep);
            if !rows.iter().any(|r| r.rel.is_empty()) {
                // Cannot happen (root is the largest and shallowest) but never lose it.
                let t = totals[EntryId::ROOT.idx()];
                rows.pop();
                rows.push(DirRow {
                    rel: String::new(),
                    logical: t.logical,
                    allocated: t.allocated,
                    files: t.files,
                });
            }
            floor = floor.max(max_dropped.saturating_add(1));
        }
        DirTable::new(
            info.key.clone(),
            at,
            info.root_path.clone(),
            info.case_sensitive,
            floor,
            rows,
        )
    }

    fn key_of(&self, rel: &str) -> String {
        if self.case_sensitive { rel.to_string() } else { fold_name(rel) }
    }

    fn map(&self) -> &HashMap<String, usize> {
        self.lookup.get_or_init(|| {
            self.rows.iter().enumerate().map(|(i, r)| (self.key_of(&r.rel), i)).collect()
        })
    }

    /// The row for a relative path (case rules of the volume).
    pub fn get(&self, rel: &str) -> Option<&DirRow> {
        self.map().get(&self.key_of(rel)).map(|&i| &self.rows[i])
    }

    pub fn root(&self) -> Option<&DirRow> {
        self.get("")
    }

    /// Absolute path string of a row.
    pub fn abs_path(&self, rel: &str) -> String {
        abs_of(&self.root_path, rel)
    }

    pub fn info(&self) -> SnapshotInfo {
        let root = self.root();
        SnapshotInfo {
            volume_key: self.volume_key.clone(),
            at: self.at,
            dirs: self.rows.len() as u64,
            allocated: root.map(|r| r.allocated).unwrap_or(0),
        }
    }

    // ---- encoding ---------------------------------------------------------------------------

    pub fn encode(&self) -> Result<Vec<u8>> {
        let root = self.root().cloned().unwrap_or(DirRow {
            rel: String::new(),
            logical: 0,
            allocated: 0,
            files: 0,
        });
        let header = Header {
            volume_key: self.volume_key.clone(),
            at: self.at,
            root_path: self.root_path.to_string_lossy().into_owned(),
            case_sensitive: self.case_sensitive,
            floor: self.floor,
            dirs: self.rows.len() as u64,
            logical: root.logical,
            allocated: root.allocated,
            files: root.files,
        };
        let hdr = postcard::to_stdvec(&header).map_err(|e| corrupt(format!("encode header: {e}")))?;

        let mut wire = Vec::with_capacity(self.rows.len());
        let mut prev: &str = "";
        for r in &self.rows {
            let mut n = common_prefix(prev, &r.rel);
            while !r.rel.is_char_boundary(n) {
                n -= 1;
            }
            wire.push(WireRow {
                shared: n as u32,
                suffix: r.rel[n..].to_string(),
                logical: r.logical,
                allocated: r.allocated,
                files: r.files,
            });
            prev = &r.rel;
        }
        let body = postcard::to_stdvec(&Body { rows: wire })
            .map_err(|e| corrupt(format!("encode body: {e}")))?;
        let packed = lz4_flex::compress_prepend_size(&body);

        let mut out = Vec::with_capacity(32 + hdr.len() + packed.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        out.extend_from_slice(&(hdr.len() as u32).to_le_bytes());
        out.extend_from_slice(&hdr);
        out.extend_from_slice(&hash8(&hdr));
        out.extend_from_slice(&(packed.len() as u64).to_le_bytes());
        out.extend_from_slice(&packed);
        out.extend_from_slice(&hash8(&packed));
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<DirTable> {
        let (header, rest) = parse_header(bytes)?;
        if rest.len() < 8 {
            return Err(corrupt("snapshot truncated before body"));
        }
        let body_len = u64::from_le_bytes(rest[..8].try_into().unwrap()) as usize;
        let rest = &rest[8..];
        if rest.len() < body_len.saturating_add(8) {
            return Err(corrupt("snapshot truncated in body"));
        }
        let packed = &rest[..body_len];
        if hash8(packed) != rest[body_len..body_len + 8] {
            return Err(corrupt("snapshot body hash mismatch"));
        }
        let raw = lz4_flex::decompress_size_prepended(packed)
            .map_err(|e| corrupt(format!("snapshot body lz4: {e}")))?;
        let body: Body =
            postcard::from_bytes(&raw).map_err(|e| corrupt(format!("snapshot body: {e}")))?;
        let mut rows = Vec::with_capacity(body.rows.len());
        let mut prev = String::new();
        for w in body.rows {
            let n = w.shared as usize;
            if n > prev.len() || !prev.is_char_boundary(n) {
                return Err(corrupt("bad front coding"));
            }
            let mut rel = String::with_capacity(n + w.suffix.len());
            rel.push_str(&prev[..n]);
            rel.push_str(&w.suffix);
            rows.push(DirRow { rel: rel.clone(), logical: w.logical, allocated: w.allocated, files: w.files });
            prev = rel;
        }
        Ok(DirTable {
            volume_key: header.volume_key,
            at: header.at,
            root_path: PathBuf::from(header.root_path),
            case_sensitive: header.case_sensitive,
            floor: header.floor,
            rows,
            lookup: OnceLock::new(),
        })
    }

    /// Write atomically to `path`.
    pub fn save(&self, path: &Path) -> Result<()> {
        atomic_write(path, &self.encode()?)
    }

    pub fn load(path: &Path) -> Result<DirTable> {
        let bytes = std::fs::read(path)?;
        DirTable::decode(&bytes)
    }
}

fn common_prefix(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

fn parse_header(bytes: &[u8]) -> Result<(Header, &[u8])> {
    if bytes.len() < 12 || &bytes[..4] != MAGIC {
        return Err(corrupt("not a snapshot file"));
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if version != SNAPSHOT_VERSION {
        return Err(corrupt(format!("unsupported snapshot version {version}")));
    }
    let hlen = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if hlen > MAX_HEADER {
        return Err(corrupt("snapshot header too large"));
    }
    let hlen = hlen as usize;
    if bytes.len() < 12 + hlen + 8 {
        return Err(corrupt("snapshot truncated in header"));
    }
    let hdr = &bytes[12..12 + hlen];
    if hash8(hdr) != bytes[12 + hlen..12 + hlen + 8] {
        return Err(corrupt("snapshot header hash mismatch"));
    }
    let header: Header =
        postcard::from_bytes(hdr).map_err(|e| corrupt(format!("snapshot header: {e}")))?;
    Ok((header, &bytes[12 + hlen + 8..]))
}

/// What the header of a snapshot file says (no body decompression).
#[derive(Clone, Debug)]
pub struct SnapHeader {
    pub info: SnapshotInfo,
    pub root_path: PathBuf,
    pub case_sensitive: bool,
    pub floor: u64,
    pub logical: u64,
    pub allocated: u64,
    pub files: u64,
}

/// Read only the header of a snapshot file (cheap; the body is not touched).
pub fn read_header(path: &Path) -> Result<SnapHeader> {
    let mut f = std::fs::File::open(path)?;
    let mut fixed = [0u8; 12];
    f.read_exact(&mut fixed).map_err(|_| corrupt("snapshot too short"))?;
    let hlen = u32::from_le_bytes(fixed[8..12].try_into().unwrap());
    if &fixed[..4] != MAGIC || hlen > MAX_HEADER {
        return Err(corrupt("not a snapshot file"));
    }
    let mut buf = fixed.to_vec();
    buf.resize(12 + hlen as usize + 8 + 8, 0);
    f.read_exact(&mut buf[12..]).map_err(|_| HistoryError::Corrupt("snapshot header truncated".into()))?;
    let (h, rest) = parse_header(&buf)?;
    // Cheap truncation check: the declared body must account for the rest of the file.
    let body_len = u64::from_le_bytes(rest[..8].try_into().unwrap());
    let expected = (buf.len() as u64).saturating_add(body_len).saturating_add(8);
    if f.metadata()?.len() != expected {
        return Err(corrupt("snapshot length does not match its header"));
    }
    Ok(SnapHeader {
        info: SnapshotInfo { volume_key: h.volume_key, at: h.at, dirs: h.dirs, allocated: h.allocated },
        root_path: PathBuf::from(h.root_path),
        case_sensitive: h.case_sensitive,
        floor: h.floor,
        logical: h.logical,
        allocated: h.allocated,
        files: h.files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::sample_index;

    #[test]
    fn round_trip() {
        let idx = sample_index();
        let policy = SnapshotPolicy { min_dir_bytes: 0, ..SnapshotPolicy::default() };
        let t = DirTable::from_index(&idx, 123, &policy);
        let bytes = t.encode().unwrap();
        let back = DirTable::decode(&bytes).unwrap();
        assert_eq!(back.rows, t.rows);
        assert_eq!(back.at, 123);
        assert_eq!(back.volume_key, "t");
        assert_eq!(back.root().unwrap().allocated, (10 << 20) + 4096);
    }

    #[test]
    fn totals_and_filter() {
        let idx = sample_index();
        let full = DirTable::from_index(
            &idx,
            1,
            &SnapshotPolicy { min_dir_bytes: 0, ..SnapshotPolicy::default() },
        );
        assert_eq!(full.rows.len(), 5);
        let root = full.root().unwrap();
        assert_eq!(root.allocated, (10 << 20) + 4096);
        assert_eq!(root.files, 4);
        assert_eq!(full.get("a/big").unwrap().files, 2);
        // Default floor is 1 MiB: `a/small` is dropped, ancestors kept.
        let t = DirTable::from_index(&idx, 1, &SnapshotPolicy::default());
        assert!(t.get("a/small").is_none());
        assert!(t.get("a/big").is_some() && t.get("a").is_some());
        assert_eq!(t.floor, 1 << 20);
    }

    #[test]
    fn max_dirs_keeps_largest_and_ancestors() {
        let idx = sample_index();
        let policy = SnapshotPolicy { min_dir_bytes: 0, max_dirs: 3, ..SnapshotPolicy::default() };
        let t = DirTable::from_index(&idx, 1, &policy);
        assert_eq!(t.rows.len(), 3);
        for r in &t.rows {
            if let Some((parent, _)) = r.rel.rsplit_once('/') {
                assert!(t.get(parent).is_some(), "ancestor of {} missing", r.rel);
            }
        }
        assert!(t.floor > 4096 - 1, "floor must exceed the largest dropped directory");
        assert!(t.get("").is_some());
    }

    #[test]
    fn corruption_is_detected() {
        let idx = sample_index();
        let t = DirTable::from_index(&idx, 1, &SnapshotPolicy::default());
        let mut bytes = t.encode().unwrap();
        // Truncated.
        assert!(DirTable::decode(&bytes[..bytes.len() - 3]).is_err());
        // Flipped body byte.
        let n = bytes.len();
        bytes[n - 12] ^= 0xFF;
        assert!(DirTable::decode(&bytes).is_err());
        assert!(DirTable::decode(b"garbage").is_err());
    }

    #[test]
    fn case_insensitive_lookup() {
        let rows = vec![
            DirRow { rel: String::new(), logical: 1, allocated: 1, files: 0 },
            DirRow { rel: "Users/Bob".into(), logical: 2, allocated: 2, files: 1 },
        ];
        let t = DirTable::new("k".into(), 0, PathBuf::from("C:\\"), false, 0, rows);
        assert!(t.get("users/bob").is_some());
    }
}
