//! Raw `$MFT` scanner (elevated).
//!
//! 1. Open the volume (`\\?\Volume{..}`), read `NTFS_VOLUME_DATA_BUFFER`, read record 0
//!    (`$MFT` itself) and collect the data runs of its unnamed `$DATA`, following its
//!    `$ATTRIBUTE_LIST` to extension records when the MFT is heavily fragmented.
//! 2. Stream the MFT in large cluster-aligned chunks (double-buffered: the next chunk is read
//!    while rayon parses the current one record-per-task).
//! 3. Base records without an attribute list become index items immediately; records with an
//!    attribute list wait for their extension records (matched by base reference + sequence and
//!    checked against the list) and are emitted at the end.
//!
//! Sizes: logical = unnamed `$DATA` size; on-disk = allocated (or actually-allocated clusters
//! for compressed/sparse streams) + named streams; resident data counts 0 on disk (design
//! call 6); directories carry their `$I30` index allocation. Cloud placeholders get 0 on disk.

use crate::attrs::{self, classify};
use crate::items::{self, Item};
use crate::ntfs::{
    self, AttrListLocation, FileRecord, Parsed, RecordError, Run, StreamSize, ref_record, ref_seq,
};
use crate::volume::{self, AlignedBuf, Handle};
use dirscape_core::util::filetime_to_micros;
use dirscape_core::{
    ChangeCursor, Entry, EntryFlags, Error, FileId, IndexBuilder, Result, ScanContext, ScanIssue,
    ScanPhase, ScanProgress, ScanReport, Scanner, ScannerKind,
};
use rayon::prelude::*;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const ROOT_RECORD: u64 = 5;
const BADCLUS_RECORD: u64 = 8;
const FIRST_USER_RECORD: u64 = 16;
const MAX_ISSUES: usize = 100;

// -------------------------------------------------------------------------------------------
// Records -> items (pure)
// -------------------------------------------------------------------------------------------

fn stream_flags(s: &StreamSize) -> EntryFlags {
    let mut f = EntryFlags::EMPTY;
    if s.flags & ntfs::ATTR_COMPRESSED != 0 {
        f.insert(EntryFlags::COMPRESSED);
    }
    if s.flags & ntfs::ATTR_SPARSE != 0 {
        f.insert(EntryFlags::SPARSE);
    }
    if s.flags & ntfs::ATTR_ENCRYPTED != 0 {
        f.insert(EntryFlags::ENCRYPTED);
    }
    f
}

/// The `Entry` of a merged base record (without hard-link count; see `record_items`).
pub fn record_entry(r: &FileRecord) -> Entry {
    let dir = r.is_directory();
    let si = r.std_info.unwrap_or_default();
    let mut attributes = si.attributes;
    if r.reparse_tag.is_some() {
        attributes |= attrs::FILE_ATTRIBUTE_REPARSE_POINT;
    }
    let class = classify(attributes, r.reparse_tag.unwrap_or(0), dir);
    let mut e = if dir { Entry::dir() } else { Entry::file(0, 0) };
    e.flags = class.flags;
    if r.volume_mount {
        e.flags.insert(EntryFlags::MOUNT_POINT);
    }
    if r.record_no < FIRST_USER_RECORD && r.record_no != ROOT_RECORD {
        e.flags.insert(EntryFlags::SYSTEM | EntryFlags::HIDDEN);
    }
    e.created = filetime_to_micros(si.created);
    e.modified = filetime_to_micros(si.modified);
    e.file_id = FileId::new(r.file_ref(), 0);
    let named = if r.record_no == BADCLUS_RECORD { 0 } else { r.named_allocated };
    if dir {
        e.logical = 0;
        e.allocated = r.index_allocated.saturating_add(named);
    } else {
        let d = r.data.unwrap_or_default();
        e.flags.insert(stream_flags(&d));
        e.logical = d.logical;
        e.allocated = d.allocated.saturating_add(named);
    }
    if e.flags.contains(EntryFlags::CLOUD_ONLY) {
        e.allocated = 0;
    }
    e
}

/// Items for every hard link of a merged base record (none for the root, which is set with
/// `set_root_entry`, and none for records without names).
pub fn record_items(r: &FileRecord, out: &mut Vec<Item>) {
    if r.record_no == ROOT_RECORD {
        return;
    }
    let names = r.link_names();
    if names.is_empty() {
        return;
    }
    let mut e = record_entry(r);
    e.nlink = names.len() as u32;
    if !e.is_dir() && names.len() > 1 {
        e.flags.insert(EntryFlags::HARDLINKED);
    }
    for n in names {
        let mut ent = e;
        if n.lossy {
            ent.flags.insert(EntryFlags::LOSSY_NAME);
        }
        out.push(Item { parent_key: n.parent_ref, name: n.name.clone(), entry: ent });
    }
}

/// Collects parsed records, merges extension records into their bases, and emits items.
#[derive(Default)]
pub struct Assembler {
    waiting: HashMap<u64, FileRecord>,
    exts: Vec<FileRecord>,
    root: Option<FileRecord>,
    pub merged_extensions: u64,
    pub dropped_extensions: u64,
}

impl Assembler {
    pub fn new() -> Assembler {
        Assembler::default()
    }

    /// Feed one in-use record. Simple base records produce items right away.
    pub fn push(&mut self, r: FileRecord, out: &mut Vec<Item>) {
        if !r.is_base() {
            self.exts.push(r);
        } else if r.attr_list.is_some() {
            self.waiting.insert(r.record_no, r);
        } else if r.record_no == ROOT_RECORD {
            self.root = Some(r);
        } else {
            record_items(&r, out);
        }
    }

    /// The root record as soon as it was seen (it is in the first chunk on a real volume).
    pub fn root(&self) -> Option<&FileRecord> {
        self.root.as_ref().or_else(|| self.waiting.get(&ROOT_RECORD))
    }

    /// Merge extensions and emit the remaining items. Returns the merged root record.
    pub fn finish(mut self, out: &mut Vec<Item>) -> (Option<FileRecord>, u64, u64) {
        for ext in std::mem::take(&mut self.exts) {
            let base_no = ref_record(ext.base_ref);
            let ok = match self.waiting.get(&base_no) {
                Some(b) => {
                    b.seq == ref_seq(ext.base_ref)
                        && match &b.attr_list {
                            Some(Some(list)) => list.binary_search(&ext.record_no).is_ok(),
                            _ => true,
                        }
                }
                None => false,
            };
            if ok {
                if let Some(b) = self.waiting.get_mut(&base_no) {
                    b.absorb(ext);
                    self.merged_extensions += 1;
                }
            } else {
                self.dropped_extensions += 1;
            }
        }
        let mut keys: Vec<u64> = self.waiting.keys().copied().collect();
        keys.sort_unstable();
        for k in keys {
            if let Some(r) = self.waiting.remove(&k) {
                if r.record_no == ROOT_RECORD {
                    self.root = Some(r);
                } else {
                    record_items(&r, out);
                }
            }
        }
        (self.root, self.merged_extensions, self.dropped_extensions)
    }
}

/// Root directory entry from record 5.
pub fn root_entry(r: &FileRecord) -> Entry {
    let mut e = record_entry(r);
    e.flags.insert(EntryFlags::DIR);
    e.flags.remove(EntryFlags::SYSTEM | EntryFlags::HIDDEN);
    e
}

// -------------------------------------------------------------------------------------------
// MFT extents (pure given a block reader)
// -------------------------------------------------------------------------------------------

/// Geometry of the MFT stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MftLayout {
    pub runs: Vec<Run>,
    pub cluster: u64,
    pub record_size: u64,
    /// Number of record slots worth reading (initialized size / record size).
    pub records: u64,
}

impl MftLayout {
    /// Disk byte offset of an MFT byte offset, if mapped to a real (non-sparse) run.
    pub fn disk_offset(&self, mft_off: u64) -> Option<u64> {
        let vcn = mft_off.checked_div(self.cluster)?;
        let r = self.runs.iter().find(|r| vcn >= r.vcn && vcn - r.vcn < r.len)?;
        let lcn = r.lcn?;
        lcn.checked_add(vcn - r.vcn)?.checked_mul(self.cluster)?.checked_add(mft_off % self.cluster)
    }
}

/// Reads `buf.len()` bytes at a sector-aligned disk offset.
pub trait BlockRead: Sync {
    fn read_block(&self, disk_off: u64, buf: &mut [u8]) -> io::Result<()>;
}

fn read_record_at(dev: &dyn BlockRead, disk_off: u64, record_size: usize) -> io::Result<Vec<u8>> {
    const A: u64 = AlignedBuf::ALIGN as u64;
    let start = disk_off / A * A;
    let skip = (disk_off - start) as usize;
    let len = (skip + record_size).div_ceil(A as usize) * A as usize;
    let mut buf = AlignedBuf::new(len);
    dev.read_block(start, &mut buf)?;
    Ok(buf[skip..skip + record_size].to_vec())
}

fn bad(e: RecordError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("$MFT record 0: {e}"))
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Largest non-resident `$ATTRIBUTE_LIST` of `$MFT` we accept (real ones are a few KiB).
const MAX_ATTR_LIST: u64 = 4 * 1024 * 1024;

/// Locate every run of `$MFT`'s unnamed `$DATA` starting from record 0 (`rec0`, raw, fixups
/// not yet applied), which lives at `mft_start_lcn`.
pub fn mft_layout(
    dev: &dyn BlockRead,
    mut rec0: Vec<u8>,
    cluster: u64,
    record_size: u64,
    mft_start_lcn: u64,
) -> io::Result<MftLayout> {
    if cluster == 0 || record_size == 0 || record_size > 64 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad NTFS geometry"));
    }
    ntfs::apply_fixups(&mut rec0).map_err(bad)?;
    let mut runs: Vec<Run> = Vec::new();
    let mut sizes: Option<(u64, u64)> = None;
    for (_, rs, first) in ntfs::data_extents(&rec0).map_err(bad)? {
        runs.extend(rs);
        if let Some(nr) = first {
            sizes = Some((nr.data_size, nr.initialized));
        }
    }
    // A fragmented $MFT keeps further $DATA extents in extension records listed in its
    // $ATTRIBUTE_LIST.
    let list_bytes: Option<Vec<u8>> = match ntfs::attribute_list_location(&rec0).map_err(bad)? {
        None => None,
        Some(AttrListLocation::Resident(v)) => Some(v.to_vec()),
        Some(AttrListLocation::NonResident { runs: lr, size }) => {
            let mut bytes = Vec::new();
            for r in &lr {
                let Some(lcn) = r.lcn else { continue };
                let len = r
                    .len
                    .checked_mul(cluster)
                    .filter(|&l| l + bytes.len() as u64 <= MAX_ATTR_LIST)
                    .ok_or_else(|| invalid("$MFT attribute list too large"))?;
                let at = lcn.checked_mul(cluster).ok_or_else(|| invalid("$MFT attribute list LCN"))?;
                let mut buf = AlignedBuf::new(len as usize);
                dev.read_block(at, &mut buf)?;
                bytes.extend_from_slice(&buf);
            }
            bytes.truncate(size.min(bytes.len() as u64) as usize);
            Some(bytes)
        }
    };
    if let Some(lb) = list_bytes {
        let (entries, _) = ntfs::parse_attribute_list(&lb);
        let mut wanted: Vec<_> = entries
            .iter()
            .filter(|e| e.type_code == ntfs::AT_DATA && !e.named && ref_record(e.segment_ref) != 0)
            .collect();
        wanted.sort_by_key(|e| e.lowest_vcn);
        let mut seen = std::collections::HashSet::new();
        for e in wanted {
            let recno = ref_record(e.segment_ref);
            if !seen.insert(recno) {
                continue;
            }
            let layout = MftLayout { runs: runs.clone(), cluster, record_size, records: 0 };
            let off = recno
                .checked_mul(record_size)
                .and_then(|o| layout.disk_offset(o))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "MFT extension record not mapped"))?;
            let mut rec = read_record_at(dev, off, record_size as usize)?;
            ntfs::apply_fixups(&mut rec).map_err(bad)?;
            for (_, rs, first) in ntfs::data_extents(&rec).map_err(bad)? {
                runs.extend(rs);
                if sizes.is_none()
                    && let Some(nr) = first {
                        sizes = Some((nr.data_size, nr.initialized));
                    }
            }
        }
    }
    runs.sort_by_key(|r| r.vcn);
    runs.dedup_by_key(|r| r.vcn);
    let mut expect = 0u64;
    for r in &runs {
        if r.vcn != expect {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "gap in $MFT runs"));
        }
        expect = r.vcn.checked_add(r.len).ok_or_else(|| invalid("$MFT run overflow"))?;
        if let Some(lcn) = r.lcn
            && lcn.checked_add(r.len).and_then(|e| e.checked_mul(cluster)).is_none() {
                return Err(invalid("$MFT run beyond addressable range"));
            }
    }
    let (data_size, initialized) =
        sizes.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "$MFT has no $DATA"))?;
    let usable = data_size.min(initialized).min(expect.saturating_mul(cluster));
    if runs.first().and_then(|r| r.lcn) != Some(mft_start_lcn) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "$MFT first run does not match boot data"));
    }
    Ok(MftLayout { runs, cluster, record_size, records: usable / record_size })
}

/// Fill `buf` with MFT bytes `[mft_off, mft_off + buf.len())`. Sparse holes read as zero.
pub fn read_mft_range(dev: &dyn BlockRead, layout: &MftLayout, mft_off: u64, buf: &mut [u8]) -> io::Result<()> {
    let end = mft_off.checked_add(buf.len() as u64).ok_or_else(|| invalid("MFT range overflow"))?;
    // Bytes not covered by any run read as zero (empty slots).
    buf.fill(0);
    let c = layout.cluster;
    for r in &layout.runs {
        let (Some(rs), Some(re)) = (r.vcn.checked_mul(c), r.vcn.checked_add(r.len).and_then(|v| v.checked_mul(c)))
        else {
            return Err(invalid("MFT run overflow"));
        };
        let s = rs.max(mft_off);
        let e = re.min(end);
        if s >= e {
            continue;
        }
        let dst = &mut buf[(s - mft_off) as usize..(e - mft_off) as usize];
        if let Some(lcn) = r.lcn {
            let at = lcn
                .checked_mul(c)
                .and_then(|d| d.checked_add(s - rs))
                .ok_or_else(|| invalid("MFT run LCN overflow"))?;
            dev.read_block(at, dst)?;
        }
    }
    Ok(())
}

// -------------------------------------------------------------------------------------------
// The scanner
// -------------------------------------------------------------------------------------------

struct VolumeReader<'a>(&'a Handle);

impl BlockRead for VolumeReader<'_> {
    fn read_block(&self, disk_off: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let n = volume::read_at(self.0, disk_off + done as u64, &mut buf[done..])?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "volume read past end"));
            }
            done += n;
        }
        Ok(())
    }
}

/// Raw `$MFT` scanner. Needs an elevated process and an NTFS volume root. If the raw read
/// fails before anything was added, it falls back to `FSCTL_ENUM_USN_DATA`
/// (`crate::usn_enum`).
#[derive(Clone, Debug, Default)]
pub struct MftScanner;

impl MftScanner {
    pub fn new() -> Self {
        MftScanner
    }
}

/// Chunk size for streaming the MFT (a multiple of every cluster and record size).
const CHUNK: u64 = 16 * 1024 * 1024;

pub(crate) struct NtfsGeometry {
    pub cluster: u64,
    pub record_size: u64,
    pub mft_start_lcn: u64,
}

pub(crate) fn ntfs_geometry(vol: &Handle) -> io::Result<NtfsGeometry> {
    use windows_sys::Win32::System::Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER};
    let mut out = vec![0u8; 256];
    let n = volume::ioctl(vol, FSCTL_GET_NTFS_VOLUME_DATA, &[], &mut out)?;
    if n < std::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short NTFS_VOLUME_DATA_BUFFER"));
    }
    let u32_at = |o: usize| u32::from_le_bytes(out[o..o + 4].try_into().unwrap_or([0; 4]));
    let u64_at = |o: usize| u64::from_le_bytes(out[o..o + 8].try_into().unwrap_or([0; 8]));
    // Offsets of NTFS_VOLUME_DATA_BUFFER: BytesPerCluster @44, BytesPerFileRecordSegment @48,
    // MftStartLcn @64.
    Ok(NtfsGeometry { cluster: u32_at(44) as u64, record_size: u32_at(48) as u64, mft_start_lcn: u64_at(64) })
}

/// Whether `root` is the root of its volume (the MFT covers the whole volume).
pub(crate) fn is_volume_root(root: &Path) -> Option<PathBuf> {
    let mount = volume::volume_path_name(root)?;
    let a = std::path::absolute(root).ok()?;
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches('\\').to_ascii_lowercase();
    (norm(&a) == norm(&mount)).then_some(mount)
}

impl Scanner for MftScanner {
    fn kind(&self) -> ScannerKind {
        ScannerKind::WindowsMft
    }

    fn scan(&self, root: &Path, builder: &mut IndexBuilder, ctx: &ScanContext) -> Result<ScanReport> {
        let started = Instant::now();
        let mount = is_volume_root(root)
            .ok_or_else(|| Error::Unsupported(format!("{} is not a volume root", root.display())))?;
        let device = volume::volume_device(&mount)
            .ok_or_else(|| Error::Unsupported(format!("no volume device for {}", mount.display())))?;
        let vol = volume::open_volume_read(&device)?;
        let cursor = crate::feed::query_journal(&vol)
            .ok()
            .map(|j| ChangeCursor::from_u64s(&[j.journal_id, j.next_usn as u64]));
        match scan_mft(&vol, root, builder, ctx, started) {
            Ok(mut rep) => {
                rep.start_cursor = cursor;
                Ok(rep)
            }
            Err(MftFail::Cancelled) => Err(Error::Cancelled),
            Err(MftFail::After(e)) => Err(Error::Io(e)),
            Err(MftFail::BeforeAdd(e)) => {
                // Nothing added yet: try the USN enumeration fallback.
                let mut rep = crate::usn_enum::scan_with(&vol, root, builder, ctx).map_err(|e2| {
                    Error::other(format!("raw MFT read failed ({e}); USN enumeration failed ({e2})"))
                })?;
                rep.start_cursor = cursor;
                Ok(rep)
            }
        }
    }
}

#[derive(Debug)]
enum MftFail {
    Cancelled,
    /// Nothing was added to the builder: another scanner may still run.
    BeforeAdd(io::Error),
    /// Failed after adding items.
    After(io::Error),
}

fn scan_mft(
    vol: &Handle,
    root: &Path,
    builder: &mut IndexBuilder,
    ctx: &ScanContext,
    started: Instant,
) -> std::result::Result<ScanReport, MftFail> {
    let fail = MftFail::BeforeAdd;
    let g = ntfs_geometry(vol).map_err(fail)?;
    let dev = VolumeReader(vol);
    if g.cluster == 0 || g.record_size == 0 || g.record_size > 64 * 1024 {
        return Err(fail(invalid("bad NTFS geometry")));
    }
    let mft_at = g.mft_start_lcn.checked_mul(g.cluster).ok_or_else(|| fail(invalid("MFT start LCN")))?;
    let rec0 = read_record_at(&dev, mft_at, g.record_size as usize).map_err(fail)?;
    let layout = mft_layout(&dev, rec0, g.cluster, g.record_size, g.mft_start_lcn).map_err(fail)?;
    ingest(&dev, &layout, CHUNK, root, builder, ctx, started)
}

/// Stream every record of `layout` from `dev` into `builder` (chunked, double-buffered,
/// parsed in parallel). Split from `scan_mft` so tests can run it on an in-memory volume.
fn ingest(
    dev: &dyn BlockRead,
    layout: &MftLayout,
    chunk_bytes: u64,
    root: &Path,
    builder: &mut IndexBuilder,
    ctx: &ScanContext,
    started: Instant,
) -> std::result::Result<ScanReport, MftFail> {
    let threads = ctx.options.threads.unwrap_or_else(|| {
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8)
    });
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(|i| format!("dirscape-mft-{i}"))
        .build()
        .map_err(|e| MftFail::BeforeAdd(io::Error::other(e.to_string())))?;

    let rs = layout.record_size as usize;
    let total_bytes = layout.records * layout.record_size;
    let chunk = chunk_bytes.max(layout.cluster).div_ceil(layout.record_size) * layout.record_size;
    let chunk = chunk.div_ceil(layout.cluster) * layout.cluster;
    let nchunks = total_bytes.div_ceil(chunk);

    let stream = !items::needs_filter(&ctx.options);
    let mut asm = Assembler::new();
    let mut held: Vec<Item> = Vec::new();
    let mut skipped = 0u64;
    let mut issues: Vec<ScanIssue> = Vec::new();
    let mut note = |skipped: &mut u64, msg: String| {
        *skipped += 1;
        if issues.len() < MAX_ISSUES {
            issues.push(ScanIssue { path: root.to_path_buf(), message: msg });
        }
    };
    let mut added = 0u64;
    let mut root_set = false;
    let mut last_report = Instant::now();

    let read_chunk = |k: u64, buf: &mut AlignedBuf| -> io::Result<usize> {
        let off = k * chunk;
        let len = (total_bytes - off).min(chunk);
        let len_aligned = len.div_ceil(layout.cluster) * layout.cluster;
        if buf.len() < len_aligned as usize {
            *buf = AlignedBuf::new(chunk as usize);
        }
        let r = read_mft_range(dev, layout, off, &mut buf[..len_aligned as usize]);
        r.map(|_| len as usize)
    };

    let mut cur = AlignedBuf::new(chunk as usize);
    let mut spare = AlignedBuf::new(chunk as usize);
    let mut cur_len = match read_chunk(0, &mut cur) {
        Ok(n) => Ok(n),
        Err(e) => return Err(MftFail::BeforeAdd(e)),
    };

    pool.install(|| -> std::result::Result<(), MftFail> {
        for k in 0..nchunks {
            if ctx.cancel.is_cancelled() {
                return Err(MftFail::Cancelled);
            }
            let first_rec = k * chunk / layout.record_size;
            let has_next = k + 1 < nchunks;
            let (parsed, next_len) = rayon::join(
                || match &cur_len {
                    Ok(n) => {
                        let n = *n;
                        cur[..n]
                            .par_chunks_mut(rs)
                            .enumerate()
                            .filter(|(_, r)| r.len() == rs)
                            .map(|(i, r)| (first_rec + i as u64, ntfs::parse_record(r, first_rec + i as u64)))
                            .filter(|(_, p)| !matches!(p, Ok(Parsed::Unused)))
                            .collect::<Vec<_>>()
                    }
                    Err(_) => Vec::new(),
                },
                || if has_next { Some(read_chunk(k + 1, &mut spare)) } else { None },
            );
            if let Err(e) = &cur_len {
                let n = ((total_bytes - k * chunk).min(chunk) / layout.record_size).max(1);
                skipped += n - 1;
                note(&mut skipped, format!("read error in $MFT records {first_rec}..{}: {e}", first_rec + n));
            }
            let mut out: Vec<Item> = Vec::new();
            for (recno, p) in parsed {
                match p {
                    Ok(Parsed::Record(r)) => asm.push(r, &mut out),
                    Ok(Parsed::Unused) => {}
                    Err(e) => note(&mut skipped, format!("$MFT record {recno}: {e}")),
                }
            }
            if !root_set {
                match asm.root() {
                    Some(r) if r.is_base() && r.attr_list.is_none() => {
                        builder.set_root_entry(root_entry(r));
                        builder.set_root_key(r.file_ref());
                        root_set = true;
                    }
                    Some(_) => {} // root with an attribute list: set at the end
                    None if k == 0 => {
                        return Err(MftFail::BeforeAdd(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "root directory record 5 not found",
                        )));
                    }
                    None => {}
                }
            }
            if stream {
                added += out.len() as u64;
                for it in out {
                    builder.add_unordered(it.parent_key, &it.name, it.entry);
                }
            } else {
                held.extend(out);
            }
            if has_next {
                std::mem::swap(&mut cur, &mut spare);
                cur_len = next_len.unwrap_or(Ok(0));
            }
            if last_report.elapsed().as_millis() >= 100 {
                last_report = Instant::now();
                ctx.progress.report(&ScanProgress {
                    phase: ScanPhase::Enumerating,
                    entries: added + held.len() as u64,
                    bytes: (k + 1) * chunk,
                    errors: skipped,
                    current: None,
                });
            }
        }
        Ok(())
    })?;

    ctx.progress.report(&ScanProgress {
        phase: ScanPhase::Resolving,
        entries: added + held.len() as u64,
        bytes: total_bytes,
        errors: skipped,
        current: None,
    });
    let mut out = Vec::new();
    let (root_rec, _merged, dropped) = asm.finish(&mut out);
    skipped += dropped;
    let Some(root_rec) = root_rec else {
        let e = io::Error::new(io::ErrorKind::InvalidData, "no root record");
        // Items already streamed into the builder: a fallback would duplicate them.
        return Err(if added == 0 { MftFail::BeforeAdd(e) } else { MftFail::After(e) });
    };
    if !root_set {
        builder.set_root_entry(root_entry(&root_rec));
        builder.set_root_key(root_rec.file_ref());
    }
    if stream {
        added += out.len() as u64;
        for it in out {
            builder.add_unordered(it.parent_key, &it.name, it.entry);
        }
    } else {
        held.extend(out);
        added += items::add_filtered(builder, root, root_rec.file_ref(), held, &ctx.options);
    }
    ctx.progress.report(&ScanProgress {
        phase: ScanPhase::Finishing,
        entries: added + 1,
        bytes: total_bytes,
        errors: skipped,
        current: None,
    });
    Ok(ScanReport {
        scanner: ScannerKind::WindowsMft,
        entries: added + 1,
        elapsed: started.elapsed(),
        skipped,
        issues,
        start_cursor: None,
    })
}

#[cfg(test)]
#[path = "mft_tests.rs"]
mod tests;
