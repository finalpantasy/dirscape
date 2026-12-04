//! Index persistence: one memory-mapped file per volume, with an exclusive single-writer lock.
//!
//! # File format (version 3, little-endian)
//!
//! ```text
//! 0     4  b"DSIX"
//! 4     4  format version (u32)
//! 8     8  file length (u64)
//! 16    8  header checksum (u64; hash of the 4096-byte header with these 8 bytes zeroed)
//! 24    4  endian marker 0x01020304
//! 28    4  section count
//! 32  40*k section table: id u32, element size u32, offset u64, length (elements) u64,
//!          capacity (elements) u64, hash u64
//! ...      zero padding to 4096
//! 4096     sections, each 4096-aligned; bytes past `length` up to `capacity` are zero
//! ```
//!
//! Each column of the index is one section, so `IndexStore::load` maps each one directly as a
//! private copy-on-write mapping: loading costs no heap for the columns, untouched pages stay
//! file-backed, and the spare capacity lets a few appends land in the mapping. The side tables,
//! `VolumeInfo`, `IndexMeta` (including the change-feed cursor) live in a small postcard
//! section. Every section's hash (over its full capacity) is verified in parallel on load, and
//! the whole index is then validated structurally, so a damaged or hostile file gives
//! `Error::Corrupt`, never a panic.
//!
//! Writes are atomic (temp file in the same directory, fsync, rename over the old file; a
//! process that still maps the old file keeps its pages). The lock is a separate `<file>.lock`
//! held with an OS advisory lock for the lifetime of the `IndexStore`, so the index file itself
//! can be replaced while locked, and read-only peeks never need the lock.

use crate::col::Col;
use crate::entry::{IndexMeta, VolumeInfo};
use crate::error::{Error, Result};
use crate::index::{Cols, Index, Side};
use bytemuck::Pod;
use memmap2::{MmapMut, MmapOptions};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

pub const MAGIC: &[u8; 4] = b"DSIX";
/// Bump on any layout change. Other versions are rejected with `UnsupportedVersion` (the caller
/// rescans); there is no migration.
/// Version 3: one name blob (no folded copy) with a special-fold store, u8 name lengths plus a
/// name offset per 32 slots, u32 second times, u16 allocated-size codes, 32-bit file id low
/// words, link counts inside the flags, no stored child list lengths.
pub const FORMAT_VERSION: u32 = 3;
const HEADER_LEN: usize = 4096;
const PAGE: usize = 4096;
const ENDIAN_MARK: u32 = 0x0102_0304;
const ENTRY_LEN: usize = 40;
const MAX_SECTIONS: usize = (HEADER_LEN - 32) / ENTRY_LEN;
/// Files smaller than this are read into memory instead of mapped.
const MAP_THRESHOLD: u64 = 1 << 20;
/// Hash chunk size (sections are hashed per chunk, in parallel).
const HASH_CHUNK: usize = 1 << 20;

// Section ids.
const S_PARENT: u32 = 1;
const S_FLAGS: u32 = 2;
const S_LOGICAL: u32 = 4;
const S_ALLOC: u32 = 5;
const S_MODIFIED: u32 = 6;
const S_CREATED: u32 = 7;
const S_FID_LO: u32 = 8;
const S_FID_HI: u32 = 9;
const S_CHILD_LIST: u32 = 11;
const S_ID_SORTED: u32 = 12;
const S_NAMES: u32 = 13;
const S_DIR_BITS: u32 = 15;
const S_DIR_CUM: u32 = 16;
const S_D_CHILD_START: u32 = 17;
const S_D_COUNT: u32 = 19;
const S_D_LOGICAL: u32 = 20;
const S_D_ALLOC: u32 = 21;
const S_D_FILES: u32 = 22;
const S_D_DIRS: u32 = 23;
const S_NAME_LEN: u32 = 24;
const S_NAME_BASE: u32 = 25;
const S_SP_SLOT: u32 = 26;
const S_SP_OFF: u32 = 27;
const S_SP_FOLD: u32 = 28;
const S_META: u32 = 30;

/// (id, element size) of every section a version-3 file must contain. The metadata section is
/// last (`META`).
const SECTIONS: [(u32, u32); 25] = [
    (S_PARENT, 4),
    (S_FLAGS, 4),
    (S_NAME_LEN, 1),
    (S_NAME_BASE, 4),
    (S_LOGICAL, 4),
    (S_ALLOC, 2),
    (S_MODIFIED, 4),
    (S_CREATED, 4),
    (S_FID_LO, 4),
    (S_FID_HI, 2),
    (S_CHILD_LIST, 4),
    (S_ID_SORTED, 4),
    (S_NAMES, 1),
    (S_SP_SLOT, 4),
    (S_SP_OFF, 4),
    (S_SP_FOLD, 1),
    (S_DIR_BITS, 8),
    (S_DIR_CUM, 4),
    (S_D_CHILD_START, 4),
    (S_D_COUNT, 4),
    (S_D_LOGICAL, 8),
    (S_D_ALLOC, 8),
    (S_D_FILES, 4),
    (S_D_DIRS, 4),
    (S_META, 1),
];
const META: usize = SECTIONS.len() - 1;

#[derive(Serialize, Deserialize)]
struct MetaSection {
    info: VolumeInfo,
    meta: IndexMeta,
    live: u64,
    big_logical: Vec<(u32, u64)>,
    big_alloc: Vec<(u32, u64)>,
    big_nlink: Vec<(u32, u32)>,
    big_hi: Vec<(u32, (u64, u32))>,
    big_modified: Vec<(u32, i64)>,
    big_created: Vec<(u32, i64)>,
    hi_table: Vec<(u64, u32)>,
    long_names: Vec<(u32, u32)>,
}

// ---------------------------------------------------------------------------------------------
// Hashing
// ---------------------------------------------------------------------------------------------

const K1: u64 = 0x9E37_79B9_7F4A_7C15;
const K2: u64 = 0xC2B2_AE3D_27D4_EB4F;

#[inline]
fn mix(x: u64) -> u64 {
    let x = (x ^ (x >> 31)).wrapping_mul(K2);
    x ^ (x >> 29)
}

/// Fast non-cryptographic hash of one chunk (4 independent multiply-xor lanes).
fn chunk_hash(data: &[u8], seed: u64) -> u64 {
    let mut lanes = [seed ^ K1, seed ^ K2, seed.rotate_left(17) ^ K1, seed.rotate_left(41) ^ K2];
    let mut blocks = data.chunks_exact(32);
    for b in &mut blocks {
        for (i, lane) in lanes.iter_mut().enumerate() {
            let w = u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
            *lane = (*lane ^ w).wrapping_mul(K1).rotate_left(29);
        }
    }
    let mut h = data.len() as u64;
    for lane in lanes {
        h = mix(h ^ lane);
    }
    for (i, &b) in blocks.remainder().iter().enumerate() {
        h = mix(h ^ (u64::from(b) << ((i % 8) * 8)) ^ i as u64);
    }
    h
}

/// Hash of `data` followed by zeros up to `total` bytes (parallel over chunks).
fn section_hash(data: &[u8], total: usize) -> u64 {
    let chunks = total.div_ceil(HASH_CHUNK);
    let parts: Vec<u64> = (0..chunks)
        .into_par_iter()
        .map(|i| {
            let a = i * HASH_CHUNK;
            let b = (a + HASH_CHUNK).min(total);
            let seed = i as u64;
            if b <= data.len() {
                chunk_hash(&data[a..b], seed)
            } else {
                let mut buf = vec![0u8; b - a];
                if a < data.len() {
                    buf[..data.len() - a].copy_from_slice(&data[a..]);
                }
                chunk_hash(&buf, seed)
            }
        })
        .collect();
    parts.into_iter().fold(total as u64 ^ K2, |h, p| mix(h ^ p).wrapping_add(K1))
}

// ---------------------------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------------------------

struct Section<'a> {
    id: u32,
    elem: u32,
    bytes: &'a [u8],
    offset: u64,
    cap_bytes: u64,
    hash: u64,
}

fn bytes_of<T: Pod>(v: &[T]) -> &[u8] {
    bytemuck::cast_slice(v)
}

fn round_page(n: u64) -> u64 {
    n.div_ceil(PAGE as u64).max(1) * PAGE as u64
}

/// Serialize `index` into `w`. Normalizes the layout first when `apply` left churn behind.
fn write_index<W: Write>(index: &Index, w: &mut W) -> Result<()> {
    if cfg!(target_endian = "big") {
        return Err(Error::Unsupported("index files on big-endian targets".into()));
    }
    let norm = if index.is_normalized() { None } else { Some(index.normalized_parts()?) };
    let c: &Cols = &index.c;
    let s: &Side = &index.s;
    fn live<V: Copy + Ord>(index: &Index, m: &HashMap<u32, V>) -> Vec<(u32, V)> {
        let mut v: Vec<(u32, V)> = index.live_side(m).into_iter().collect();
        v.sort_unstable();
        v
    }
    let long_src = norm.as_ref().map(|n| &n.long_names).unwrap_or(&s.long_names);
    let mut long_names: Vec<(u32, u32)> = long_src.iter().map(|(k, v)| (*k, *v)).collect();
    long_names.sort_unstable();
    let meta_bytes = postcard::to_allocvec(&MetaSection {
        info: index.info.clone(),
        meta: index.meta.clone(),
        live: index.live as u64,
        big_logical: live(index, &s.big_logical),
        big_alloc: live(index, &s.big_alloc),
        big_nlink: live(index, &s.big_nlink),
        big_hi: live(index, &s.big_hi),
        big_modified: live(index, &s.big_modified),
        big_created: live(index, &s.big_created),
        hi_table: s.hi_table.clone(),
        long_names,
    })
    .map_err(|e| Error::other(format!("serialize index metadata: {e}")))?;

    let (flags, names, name_len, name_base, sp_slot, sp_off, sp_fold, child_list, start, count, ids) =
        match &norm {
            Some(n) => (
                bytes_of(&n.flags),
                &n.names[..],
                &n.name_len[..],
                bytes_of(&n.name_base),
                bytes_of(&n.sp.slot),
                bytes_of(&n.sp.off),
                &n.sp.fold[..],
                bytes_of(&n.child_list),
                bytes_of(&n.child_start),
                bytes_of(&n.child_count),
                bytes_of(&n.id_sorted),
            ),
            None => (
                bytes_of(c.flags.as_slice()),
                c.names.as_slice(),
                c.name_len.as_slice(),
                bytes_of(c.name_base.as_slice()),
                bytes_of(c.sp_slot.as_slice()),
                bytes_of(c.sp_off.as_slice()),
                c.sp_fold.as_slice(),
                bytes_of(c.child_list.as_slice()),
                bytes_of(c.d_child_start.as_slice()),
                bytes_of(c.d_count.as_slice()),
                bytes_of(c.id_sorted.as_slice()),
            ),
        };
    let data: [(u32, &[u8]); SECTIONS.len()] = [
        (S_PARENT, bytes_of(c.parent.as_slice())),
        (S_FLAGS, flags),
        (S_NAME_LEN, name_len),
        (S_NAME_BASE, name_base),
        (S_LOGICAL, bytes_of(c.logical.as_slice())),
        (S_ALLOC, bytes_of(c.alloc.as_slice())),
        (S_MODIFIED, bytes_of(c.modified.as_slice())),
        (S_CREATED, bytes_of(c.created.as_slice())),
        (S_FID_LO, bytes_of(c.fid_lo.as_slice())),
        (S_FID_HI, bytes_of(c.fid_hi.as_slice())),
        (S_CHILD_LIST, child_list),
        (S_ID_SORTED, ids),
        (S_NAMES, names),
        (S_SP_SLOT, sp_slot),
        (S_SP_OFF, sp_off),
        (S_SP_FOLD, sp_fold),
        (S_DIR_BITS, bytes_of(c.dir_bits.as_slice())),
        (S_DIR_CUM, bytes_of(c.dir_cum.as_slice())),
        (S_D_CHILD_START, start),
        (S_D_COUNT, count),
        (S_D_LOGICAL, bytes_of(c.d_logical.as_slice())),
        (S_D_ALLOC, bytes_of(c.d_alloc.as_slice())),
        (S_D_FILES, bytes_of(c.d_files.as_slice())),
        (S_D_DIRS, bytes_of(c.d_dirs.as_slice())),
        (S_META, &meta_bytes),
    ];
    let mut sections: Vec<Section> = Vec::with_capacity(data.len());
    let mut off = HEADER_LEN as u64;
    for ((id, bytes), (sid, elem)) in data.into_iter().zip(SECTIONS) {
        debug_assert_eq!(id, sid);
        let len = bytes.len() as u64;
        // Spare capacity: ~3% plus the rest of the last page (appends after a load stay mapped).
        let cap_bytes = if id == S_META { round_page(len) } else { round_page(len + len / 32) };
        sections.push(Section { id, elem, bytes, offset: off, cap_bytes, hash: 0 });
        off += cap_bytes;
    }
    let total = off;
    sections
        .par_iter_mut()
        .for_each(|s| s.hash = section_hash(s.bytes, s.cap_bytes as usize));

    let mut header = vec![0u8; HEADER_LEN];
    header[0..4].copy_from_slice(MAGIC);
    header[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header[8..16].copy_from_slice(&total.to_le_bytes());
    header[24..28].copy_from_slice(&ENDIAN_MARK.to_le_bytes());
    header[28..32].copy_from_slice(&(sections.len() as u32).to_le_bytes());
    for (i, s) in sections.iter().enumerate() {
        let e = &mut header[32 + i * ENTRY_LEN..32 + (i + 1) * ENTRY_LEN];
        let elem = u64::from(s.elem);
        e[0..4].copy_from_slice(&s.id.to_le_bytes());
        e[4..8].copy_from_slice(&s.elem.to_le_bytes());
        e[8..16].copy_from_slice(&s.offset.to_le_bytes());
        e[16..24].copy_from_slice(&(s.bytes.len() as u64 / elem).to_le_bytes());
        e[24..32].copy_from_slice(&(s.cap_bytes / elem).to_le_bytes());
        e[32..40].copy_from_slice(&s.hash.to_le_bytes());
    }
    let hh = chunk_hash(&header, 0x4453_4958);
    header[16..24].copy_from_slice(&hh.to_le_bytes());
    w.write_all(&header)?;
    let zeros = vec![0u8; 1 << 16];
    for s in &sections {
        w.write_all(s.bytes)?;
        let mut pad = s.cap_bytes as usize - s.bytes.len();
        while pad > 0 {
            let k = pad.min(zeros.len());
            w.write_all(&zeros[..k])?;
            pad -= k;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn encode(index: &Index) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    write_index(index, &mut out)?;
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
struct Entry {
    id: u32,
    elem: u32,
    offset: u64,
    len: u64,
    cap: u64,
    hash: u64,
}

fn rd_u32(b: &[u8], at: usize) -> u32 {
    let mut a = [0u8; 4];
    a.copy_from_slice(&b[at..at + 4]);
    u32::from_le_bytes(a)
}
fn rd_u64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

fn corrupt(m: impl Into<String>) -> Error {
    Error::Corrupt(m.into())
}

/// Check the header (`head` = the first `HEADER_LEN` bytes, `file_len` = actual length) and
/// return the section table in `SECTIONS` order.
fn parse_header(head: &[u8], file_len: u64) -> Result<Vec<Entry>> {
    if head.len() < 8 || &head[..4] != MAGIC {
        return Err(corrupt("bad magic"));
    }
    let version = rd_u32(head, 4);
    if version != FORMAT_VERSION {
        return Err(Error::UnsupportedVersion { found: version, supported: FORMAT_VERSION });
    }
    if cfg!(target_endian = "big") {
        return Err(Error::Unsupported("index files on big-endian targets".into()));
    }
    if head.len() < HEADER_LEN {
        return Err(corrupt("truncated header"));
    }
    let mut h = head[..HEADER_LEN].to_vec();
    let sum = rd_u64(&h, 16);
    h[16..24].fill(0);
    if chunk_hash(&h, 0x4453_4958) != sum {
        return Err(corrupt("header checksum mismatch"));
    }
    if rd_u32(&h, 24) != ENDIAN_MARK {
        return Err(corrupt("endian marker"));
    }
    if rd_u64(&h, 8) != file_len {
        return Err(corrupt("file length mismatch (truncated or extended)"));
    }
    let count = rd_u32(&h, 28) as usize;
    if count > MAX_SECTIONS {
        return Err(corrupt("section count"));
    }
    let mut by_id: HashMap<u32, Entry> = HashMap::new();
    for i in 0..count {
        let at = 32 + i * ENTRY_LEN;
        let e = Entry {
            id: rd_u32(&h, at),
            elem: rd_u32(&h, at + 4),
            offset: rd_u64(&h, at + 8),
            len: rd_u64(&h, at + 16),
            cap: rd_u64(&h, at + 24),
            hash: rd_u64(&h, at + 32),
        };
        if by_id.insert(e.id, e).is_some() {
            return Err(corrupt("duplicate section"));
        }
    }
    let mut out = Vec::with_capacity(SECTIONS.len());
    for (id, elem) in SECTIONS {
        let e = *by_id.get(&id).ok_or_else(|| corrupt(format!("missing section {id}")))?;
        if e.elem != elem || e.len > e.cap || e.offset % PAGE as u64 != 0 || e.offset < HEADER_LEN as u64
        {
            return Err(corrupt(format!("section {id} descriptor")));
        }
        let bytes = e.cap.checked_mul(u64::from(elem)).ok_or_else(|| corrupt("section size"))?;
        let end = e.offset.checked_add(bytes).ok_or_else(|| corrupt("section size"))?;
        if bytes == 0 || bytes % PAGE as u64 != 0 || end > file_len {
            return Err(corrupt(format!("section {id} out of bounds")));
        }
        out.push(e);
    }
    let mut spans: Vec<(u64, u64)> =
        out.iter().map(|e| (e.offset, e.offset + e.cap * u64::from(e.elem))).collect();
    spans.sort_unstable();
    for w in spans.windows(2) {
        if w[0].1 > w[1].0 {
            return Err(corrupt("overlapping sections"));
        }
    }
    Ok(out)
}

fn verify_hashes<'a, F>(table: &[Entry], bytes_of: F) -> Result<()>
where
    F: Fn(&Entry) -> &'a [u8] + Sync,
{
    let bad = table.par_iter().find_any(|e| {
        let b = bytes_of(e);
        section_hash(b, b.len()) != e.hash
    });
    match bad {
        Some(e) => Err(corrupt(format!("section {} checksum mismatch", e.id))),
        None => Ok(()),
    }
}

fn parse_meta(bytes: &[u8]) -> Result<MetaSection> {
    postcard::from_bytes(bytes).map_err(|e| corrupt(format!("metadata: {e}")))
}

/// Something that can produce section `i` (index into `SECTIONS`) as a column.
trait ColSource {
    fn col<T: Pod>(&self, i: usize) -> Result<Col<T>>;
}

fn load_cols<S: ColSource>(src: &S) -> Result<Cols> {
    // Positions follow `SECTIONS`.
    Ok(Cols {
        parent: src.col(0)?,
        flags: src.col(1)?,
        name_len: src.col(2)?,
        name_base: src.col(3)?,
        logical: src.col(4)?,
        alloc: src.col(5)?,
        modified: src.col(6)?,
        created: src.col(7)?,
        fid_lo: src.col(8)?,
        fid_hi: src.col(9)?,
        child_list: src.col(10)?,
        id_sorted: src.col(11)?,
        names: src.col(12)?,
        sp_slot: src.col(13)?,
        sp_off: src.col(14)?,
        sp_fold: src.col(15)?,
        dir_bits: src.col(16)?,
        dir_cum: src.col(17)?,
        d_child_start: src.col(18)?,
        d_count: src.col(19)?,
        d_logical: src.col(20)?,
        d_alloc: src.col(21)?,
        d_files: src.col(22)?,
        d_dirs: src.col(23)?,
    })
}

/// Assemble and validate an index from loaded columns and the metadata section.
fn finish(c: Cols, m: MetaSection) -> Result<Index> {
    let mut side = Side::new();
    side.hi_table = if m.hi_table.is_empty() { vec![(0, 0)] } else { m.hi_table };
    if side.hi_table.len() > usize::from(u16::MAX) {
        return Err(corrupt("file id table too large"));
    }
    side.hi_lookup.clear();
    for (i, &h) in side.hi_table.iter().enumerate() {
        side.hi_lookup.entry(h).or_insert(i as u16);
    }
    side.big_logical = m.big_logical.into_iter().collect();
    side.big_alloc = m.big_alloc.into_iter().collect();
    side.big_nlink = m.big_nlink.into_iter().collect();
    side.big_hi = m.big_hi.into_iter().collect();
    side.big_modified = m.big_modified.into_iter().collect();
    side.big_created = m.big_created.into_iter().collect();
    side.long_names = m.long_names.into_iter().collect();
    side.main_slots = u32::try_from(c.parent.len()).map_err(|_| corrupt("slot count"))?;
    side.main_end = u32::try_from(c.names.len()).map_err(|_| corrupt("name blob size"))?;
    let live = usize::try_from(m.live).map_err(|_| corrupt("live count"))?;
    let idx = Index { info: m.info, meta: m.meta, c, s: side, live };
    idx.validate()?;
    Ok(idx)
}

/// Sections of an in-memory file, copied to heap columns.
struct HeapSource<'a> {
    bytes: &'a [u8],
    table: &'a [Entry],
}

impl<'a> HeapSource<'a> {
    fn span(&self, e: &Entry) -> &'a [u8] {
        let a = e.offset as usize;
        &self.bytes[a..a + (e.cap * u64::from(e.elem)) as usize]
    }
}

impl ColSource for HeapSource<'_> {
    fn col<T: Pod>(&self, i: usize) -> Result<Col<T>> {
        let e = &self.table[i];
        let used = e.len as usize * size_of::<T>();
        let mut v = vec![T::zeroed(); e.len as usize];
        bytemuck::cast_slice_mut::<T, u8>(&mut v).copy_from_slice(&self.span(e)[..used]);
        Ok(Col::Heap(v))
    }
}

/// Decode a whole index file held in memory (columns copied to the heap).
pub(crate) fn decode(bytes: &[u8]) -> Result<Index> {
    let table = parse_header(bytes, bytes.len() as u64)?;
    let src = HeapSource { bytes, table: &table };
    verify_hashes(&table, |e| src.span(e))?;
    let me = &table[META];
    let meta = parse_meta(&src.span(me)[..me.len as usize])?;
    finish(load_cols(&src)?, meta)
}

/// Sections of a file on disk, each mapped privately (copy-on-write).
struct MapSource<'a> {
    file: &'a File,
    table: &'a [Entry],
}

impl MapSource<'_> {
    fn map(&self, e: &Entry) -> Result<MmapMut> {
        let len = (e.cap * u64::from(e.elem)) as usize;
        // SAFETY: memmap2's mapping call is unsafe because another process could change the
        // file underneath the mapping. Index files are never modified in place: writers
        // replace them with an atomic rename (the mapping keeps the old inode/file object), and
        // the mapping is private copy-on-write, so our own writes never reach the file. The
        // offset and length were bounds-checked against the file length by `parse_header`.
        let map = unsafe { MmapOptions::new().offset(e.offset).len(len).map_copy(self.file)? };
        Ok(map)
    }
}

impl ColSource for MapSource<'_> {
    fn col<T: Pod>(&self, i: usize) -> Result<Col<T>> {
        let e = &self.table[i];
        Col::from_map(self.map(e)?, e.len as usize).map_err(corrupt)
    }
}

fn read_index(path: &Path, map_threshold: u64) -> Result<Option<Index>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let file_len = file.metadata()?.len();
    if file_len < map_threshold.max(HEADER_LEN as u64) {
        let bytes = fs::read(path)?;
        return decode(&bytes).map(Some);
    }
    let mut head = vec![0u8; HEADER_LEN];
    {
        use std::io::Read;
        let mut r = &file;
        r.read_exact(&mut head)?;
    }
    let table = parse_header(&head, file_len)?;
    let src = MapSource { file: &file, table: &table };
    let cols = load_cols(&src)?;
    let me = &table[META];
    let meta_map = src.map(me)?;
    // Verify every section against its hash (the mapped columns include their slack).
    let maps: [&[u8]; SECTIONS.len()] = [
        col_bytes(&cols.parent),
        col_bytes(&cols.flags),
        col_bytes(&cols.name_len),
        col_bytes(&cols.name_base),
        col_bytes(&cols.logical),
        col_bytes(&cols.alloc),
        col_bytes(&cols.modified),
        col_bytes(&cols.created),
        col_bytes(&cols.fid_lo),
        col_bytes(&cols.fid_hi),
        col_bytes(&cols.child_list),
        col_bytes(&cols.id_sorted),
        col_bytes(&cols.names),
        col_bytes(&cols.sp_slot),
        col_bytes(&cols.sp_off),
        col_bytes(&cols.sp_fold),
        col_bytes(&cols.dir_bits),
        col_bytes(&cols.dir_cum),
        col_bytes(&cols.d_child_start),
        col_bytes(&cols.d_count),
        col_bytes(&cols.d_logical),
        col_bytes(&cols.d_alloc),
        col_bytes(&cols.d_files),
        col_bytes(&cols.d_dirs),
        &meta_map[..],
    ];
    verify_hashes(&table, |e| {
        let i = SECTIONS.iter().position(|s| s.0 == e.id).unwrap_or(0);
        maps[i]
    })?;
    let meta = parse_meta(&meta_map[..me.len as usize])?;
    finish(cols, meta).map(Some)
}

/// The full mapped capacity of a mapped column (what its section hash covers).
fn col_bytes<T: Pod>(c: &Col<T>) -> &[u8] {
    c.raw_capacity_bytes()
}

/// Holds the exclusive writer lock for one index file.
#[derive(Debug)]
pub struct IndexStore {
    path: PathBuf,
    _lock: File,
}

impl IndexStore {
    /// Conventional index file name: `<dir>/<volume key>.dsidx`.
    pub fn index_path(dir: &Path, volume_key: &str) -> PathBuf {
        dir.join(format!("{volume_key}.dsidx"))
    }

    /// Take the exclusive writer lock for `path` (creating its directory and lock file).
    /// Returns `Error::Locked` immediately (never blocks) when another writer holds it.
    pub fn acquire(path: &Path) -> Result<IndexStore> {
        if let Some(dir) = path.parent() {
            crate::private::create_dir_all(dir)?;
        }
        let mut lock_name = path.as_os_str().to_owned();
        lock_name.push(".lock");
        let lock_path = PathBuf::from(lock_name);
        let file = crate::private::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        match file.try_lock() {
            Ok(()) => Ok(IndexStore { path: path.to_path_buf(), _lock: file }),
            Err(TryLockError::WouldBlock) => Err(Error::Locked(path.to_path_buf())),
            Err(TryLockError::Error(e)) => Err(Error::Io(e)),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load the index (memory-mapped, copy-on-write), or `None` if the file does not exist yet.
    pub fn load(&self) -> Result<Option<Index>> {
        Self::peek(&self.path)
    }

    /// Read an index file WITHOUT taking the lock (safe: saves are atomic renames). Used by
    /// read-only tools when no service is running. `None` if the file does not exist.
    pub fn peek(path: &Path) -> Result<Option<Index>> {
        read_index(path, MAP_THRESHOLD)
    }

    /// Atomically replace the index file with `index`.
    pub fn save(&self, index: &Index) -> Result<()> {
        let mut tmp_name = self.path.as_os_str().to_owned();
        tmp_name.push(".tmp");
        let tmp = PathBuf::from(tmp_name);
        {
            let f = crate::private::create_file(&tmp)?;
            let mut w = BufWriter::with_capacity(1 << 20, f);
            write_index(index, &mut w)?;
            let f = w.into_inner().map_err(|e| Error::Io(e.into_error()))?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn load_mapped_for_test(path: &Path) -> Result<Option<Index>> {
    read_index(path, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change::ChangeCursor;
    use crate::entry::Entry;
    use crate::ids::{EntryId, FileId, VolumeId};
    use crate::index::IndexBuilder;

    fn sample() -> Index {
        let mut b = IndexBuilder::new(VolumeInfo::simple(VolumeId(3), "t3", std::env::temp_dir()));
        let d = b.add(EntryId::ROOT, "dir", Entry::dir());
        b.add(d, "f.txt", Entry::file(10, 4096).with_file_id(FileId::new(9, 9)).with_times(5, 6));
        b.meta_mut().cursor = ChangeCursor::from_u64s(&[7, 8]);
        b.finish().unwrap()
    }

    #[test]
    fn round_trip_and_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = IndexStore::index_path(dir.path(), "t3");
        let store = IndexStore::acquire(&path).unwrap();
        assert!(store.load().unwrap().is_none());
        let idx = sample();
        store.save(&idx).unwrap();
        let back = store.load().unwrap().unwrap();
        assert_eq!(back.len(), idx.len());
        assert_eq!(back.meta().cursor.to_u64s(), Some(vec![7, 8]));
        assert_eq!(back.totals(EntryId::ROOT), idx.totals(EntryId::ROOT));
        assert_eq!(back.info(), idx.info());
        // Second writer is refused; a read-only peek still works.
        assert!(matches!(IndexStore::acquire(&path), Err(Error::Locked(_))));
        assert!(IndexStore::peek(&path).unwrap().is_some());
        drop(store);
        IndexStore::acquire(&path).expect("lock released on drop");
    }

    #[cfg(unix)]
    #[test]
    fn index_dir_and_files_are_owner_only_whatever_the_umask() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("svc/index");
        let path = IndexStore::index_path(&dir, "t3");
        let store = IndexStore::acquire(&path).unwrap();
        store.save(&sample()).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700, "index dir");
        assert_eq!(mode(&t.path().join("svc")), 0o700, "parent created by us");
        assert_eq!(mode(&path), 0o600, "index file");
        assert_eq!(mode(&dir.join("t3.dsidx.lock")), 0o600, "lock file");
    }

    #[test]
    fn detects_corruption_and_version() {
        let idx = sample();
        let mut bytes = encode(&idx).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        assert!(matches!(decode(&bytes), Err(Error::Corrupt(_))));
        let mut bytes = encode(&idx).unwrap();
        bytes[4] = 99;
        assert!(matches!(decode(&bytes), Err(Error::UnsupportedVersion { found: 99, .. })));
        // A file from the previous layout (version 2) is rejected, not misread.
        bytes[4] = 2;
        assert!(matches!(decode(&bytes), Err(Error::UnsupportedVersion { found: 2, supported: 3 })));
        assert!(matches!(decode(b"nope"), Err(Error::Corrupt(_))));
        let bytes = encode(&idx).unwrap();
        assert!(matches!(decode(&bytes[..bytes.len() - 3]), Err(Error::Corrupt(_))));
    }

    fn bigger() -> Index {
        let mut b = IndexBuilder::new(VolumeInfo::simple(VolumeId(4), "t4", std::env::temp_dir()));
        let mut dirs = vec![EntryId::ROOT];
        for i in 0..3000u64 {
            let p = dirs[(i as usize * 7) % dirs.len()];
            if i % 9 == 0 {
                dirs.push(b.add(p, &format!("D\u{e9}r{i}"), Entry::dir()));
            } else {
                let e = Entry::file(i * 1000, (i * 1000).div_ceil(4096) * 4096)
                    .with_file_id(FileId::new(i % 2500 + 1, 0));
                b.add(p, &format!("file {i}.txt"), e);
            }
        }
        b.meta_mut().cursor = ChangeCursor::from_u64s(&[42]);
        b.finish().unwrap()
    }

    #[test]
    fn mapped_load_matches_and_survives_mutation_and_resave() {
        use crate::change::{FsChange, Locator};
        let dir = tempfile::tempdir().unwrap();
        let path = IndexStore::index_path(dir.path(), "t4");
        let store = IndexStore::acquire(&path).unwrap();
        let idx = bigger();
        store.save(&idx).unwrap();
        let mut m = load_mapped_for_test(&path).unwrap().unwrap();
        assert!(m.c.parent.is_mapped() && m.c.names.is_mapped());
        assert!(m.memory_usage().mapped > 0);
        assert_eq!(m.all_totals(), idx.all_totals());
        for id in idx.iter_ids() {
            assert_eq!(m.entry(id), idx.entry(id));
            assert_eq!(m.path(id), idx.path(id));
        }
        // Mutate the mapped (copy-on-write) index, then save over the file it maps.
        let root = idx.info().root_path.clone();
        let mut reference = idx.clone();
        let changes = vec![
            FsChange::Created {
                parent: Locator::path(root.clone()),
                name: "new.bin".into(),
                entry: Entry::file(5, 4096),
            },
            FsChange::Deleted { target: Locator::Id(FileId::new(17, 0)) },
            FsChange::Renamed {
                target: Locator::Id(FileId::new(20, 0)),
                new_parent: Locator::path(root.clone()),
                new_name: "moved.txt".into(),
            },
        ];
        for ch in &changes {
            assert_eq!(m.apply(ch), reference.apply(ch));
        }
        store.save(&m).unwrap();
        let m2 = load_mapped_for_test(&path).unwrap().unwrap();
        assert_eq!(m2.all_totals(), reference.all_totals());
        assert_eq!(m2.lookup(&root.join("moved.txt")), reference.lookup(&root.join("moved.txt")));
        // The first mapping still reads the old file's pages after the rename.
        assert_eq!(m.all_totals(), reference.all_totals());
        // On-disk bytes are untouched by in-memory writes (private mapping).
        assert_eq!(decode(&fs::read(&path).unwrap()).unwrap().all_totals(), reference.all_totals());
    }

    #[test]
    fn every_single_byte_flip_is_rejected_or_harmless() {
        // A flip anywhere must give an error (never a panic). Checked on a sample of offsets.
        let bytes = encode(&bigger()).unwrap();
        let mut i = 0usize;
        while i < bytes.len() {
            let mut b = bytes.clone();
            b[i] ^= 0x5A;
            assert!(decode(&b).is_err(), "flip at {i} accepted");
            i += 997;
        }
    }
}
