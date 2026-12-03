//! USN change journal: record parsing and translation into `FsChange`s. Pure (no I/O): the
//! live feed (`feed.rs`) supplies the bytes and a `FileStat` implementation; tests supply
//! synthetic buffers and a fake.

use crate::attrs::{self, classify};
use crate::ntfs::{rd_i64, rd_u16, rd_u32, rd_u64, sub, utf16le_to_string};
use dirscape_core::util::filetime_to_micros;
use dirscape_core::{Entry, EntryFlags, FileId, FsChange, Locator, RescanReason};
use std::collections::{HashMap, HashSet};

pub const USN_REASON_DATA_OVERWRITE: u32 = 0x0000_0001;
pub const USN_REASON_DATA_EXTEND: u32 = 0x0000_0002;
pub const USN_REASON_DATA_TRUNCATION: u32 = 0x0000_0004;
pub const USN_REASON_NAMED_DATA_OVERWRITE: u32 = 0x0000_0010;
pub const USN_REASON_NAMED_DATA_EXTEND: u32 = 0x0000_0020;
pub const USN_REASON_NAMED_DATA_TRUNCATION: u32 = 0x0000_0040;
pub const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
pub const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
#[allow(dead_code)] // reason bit reference
pub const USN_REASON_EA_CHANGE: u32 = 0x0000_0400;
#[allow(dead_code)] // reason bit reference
pub const USN_REASON_SECURITY_CHANGE: u32 = 0x0000_0800;
pub const USN_REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
#[allow(dead_code)] // reason bit reference
pub const USN_REASON_INDEXABLE_CHANGE: u32 = 0x0000_4000;
pub const USN_REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;
pub const USN_REASON_HARD_LINK_CHANGE: u32 = 0x0001_0000;
pub const USN_REASON_COMPRESSION_CHANGE: u32 = 0x0002_0000;
pub const USN_REASON_ENCRYPTION_CHANGE: u32 = 0x0004_0000;
#[allow(dead_code)] // reason bit reference
pub const USN_REASON_OBJECT_ID_CHANGE: u32 = 0x0008_0000;
pub const USN_REASON_REPARSE_POINT_CHANGE: u32 = 0x0010_0000;
pub const USN_REASON_STREAM_CHANGE: u32 = 0x0020_0000;
pub const USN_REASON_CLOSE: u32 = 0x8000_0000;

/// Reasons that change sizes.
const SIZE_BITS: u32 = USN_REASON_DATA_OVERWRITE
    | USN_REASON_DATA_EXTEND
    | USN_REASON_DATA_TRUNCATION
    | USN_REASON_NAMED_DATA_OVERWRITE
    | USN_REASON_NAMED_DATA_EXTEND
    | USN_REASON_NAMED_DATA_TRUNCATION
    | USN_REASON_STREAM_CHANGE
    | USN_REASON_COMPRESSION_CHANGE
    | USN_REASON_ENCRYPTION_CHANGE;
/// Reasons that change attributes / flags.
const ATTR_BITS: u32 = USN_REASON_BASIC_INFO_CHANGE
    | USN_REASON_REPARSE_POINT_CHANGE
    | USN_REASON_COMPRESSION_CHANGE
    | USN_REASON_ENCRYPTION_CHANGE
    | USN_REASON_HARD_LINK_CHANGE;
/// Structural reasons handled once per open/close cycle.
const ONCE_BITS: u32 = USN_REASON_FILE_CREATE
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_OLD_NAME
    | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_HARD_LINK_CHANGE;

/// One USN record (V2 or V3), normalized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsnRecord {
    pub file: FileId,
    pub parent: FileId,
    pub usn: i64,
    /// FILETIME.
    pub timestamp: i64,
    pub reason: u32,
    pub attributes: u32,
    pub name: String,
    pub lossy: bool,
}

/// What [`parse_records_checked`] could not turn into a record. Anything here means the index
/// may have missed changes, so the feed turns it into `RescanNeeded`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParseReport {
    /// False when a record header had an impossible length: the rest of the buffer was dropped.
    pub truncated: bool,
    /// One entry per skipped record (unsupported major version or a malformed body): the parent
    /// directory when the raw header still gave a readable one, so the loss can be scoped.
    pub skipped: Vec<Option<FileId>>,
}

impl ParseReport {
    pub fn is_clean(&self) -> bool {
        !self.truncated && self.skipped.is_empty()
    }
}

/// Parse the records in a buffer returned by `FSCTL_READ_USN_JOURNAL` / `FSCTL_ENUM_USN_DATA`
/// AFTER its leading 8-byte "next" value. Records of an unknown major version or with a bad
/// body are not parsed but are REPORTED in the result (never silently dropped); a record whose
/// length is impossible stops parsing and sets `truncated`. Never panics.
pub fn parse_records_checked(buf: &[u8], out: &mut Vec<UsnRecord>) -> ParseReport {
    let mut report = ParseReport::default();
    let mut pos = 0usize;
    while pos < buf.len() {
        let Some(len) = rd_u32(buf, pos) else {
            report.truncated = true;
            return report;
        };
        let len = len as usize;
        if len < 8 || !len.is_multiple_of(8) || pos + len > buf.len() {
            report.truncated = true;
            return report;
        }
        let r = &buf[pos..pos + len];
        let major = rd_u16(r, 4).unwrap_or(0);
        let parsed = match major {
            2 => parse_v2(r),
            3 => parse_v3(r),
            _ => None,
        };
        match parsed {
            Some(rec) => out.push(rec),
            None => report.skipped.push(raw_parent(r, major)),
        }
        pos += len;
    }
    report
}

/// Same as [`parse_records_checked`] for callers that only need "was the buffer walked to the
/// end" (`false` = a record length was impossible).
pub fn parse_records(buf: &[u8], out: &mut Vec<UsnRecord>) -> bool {
    !parse_records_checked(buf, out).truncated
}

/// Parent directory straight from the raw record header, when the layout allows it.
fn raw_parent(r: &[u8], major: u16) -> Option<FileId> {
    let id = match major {
        2 => FileId::new(rd_u64(r, 16)?, 0),
        3 => FileId::new(rd_u64(r, 24)?, rd_u64(r, 32)?),
        _ => return None,
    };
    (!id.is_none()).then_some(id)
}

/// The `RescanNeeded` changes a [`ParseReport`] calls for: one full rescan when the buffer was
/// cut short or a skipped record has no readable parent, otherwise one scoped rescan per
/// distinct parent directory.
pub fn lost_record_changes(report: &ParseReport) -> Vec<FsChange> {
    let unscoped = FsChange::RescanNeeded { scope: None, reason: RescanReason::Unresolvable };
    if report.truncated || report.skipped.iter().any(|p| p.is_none()) {
        return vec![unscoped];
    }
    let mut seen = HashSet::new();
    report
        .skipped
        .iter()
        .flatten()
        .filter(|p| seen.insert(**p))
        .map(|p| FsChange::RescanNeeded { scope: Some(Locator::Id(*p)), reason: RescanReason::Unresolvable })
        .collect()
}

fn name_at(r: &[u8], len_off: usize, ofs_off: usize) -> Option<(String, bool)> {
    let nlen = rd_u16(r, len_off)? as usize;
    let nofs = rd_u16(r, ofs_off)? as usize;
    let raw = sub(r, nofs, nlen)?;
    Some(utf16le_to_string(raw))
}

fn parse_v2(r: &[u8]) -> Option<UsnRecord> {
    // USN_RECORD_V2: len u32, major u16, minor u16, frn u64 @8, parent u64 @16, usn @24,
    // timestamp @32, reason u32 @40, source @44, security @48, attributes @52,
    // name length u16 @56, name offset u16 @58, name @60.
    if r.len() < 60 {
        return None;
    }
    let (name, lossy) = name_at(r, 56, 58)?;
    Some(UsnRecord {
        file: FileId::new(rd_u64(r, 8)?, 0),
        parent: FileId::new(rd_u64(r, 16)?, 0),
        usn: rd_i64(r, 24)?,
        timestamp: rd_i64(r, 32)?,
        reason: rd_u32(r, 40)?,
        attributes: rd_u32(r, 52)?,
        name,
        lossy,
    })
}

fn parse_v3(r: &[u8]) -> Option<UsnRecord> {
    // USN_RECORD_V3: len, major, minor, frn [16] @8, parent [16] @24, usn @40, timestamp @48,
    // reason @56, source @60, security @64, attributes @68, name length @72, name offset @74.
    if r.len() < 76 {
        return None;
    }
    let (name, lossy) = name_at(r, 72, 74)?;
    Some(UsnRecord {
        file: FileId::new(rd_u64(r, 8)?, rd_u64(r, 16)?),
        parent: FileId::new(rd_u64(r, 24)?, rd_u64(r, 32)?),
        usn: rd_i64(r, 40)?,
        timestamp: rd_i64(r, 48)?,
        reason: rd_u32(r, 56)?,
        attributes: rd_u32(r, 68)?,
        name,
        lossy,
    })
}

/// File metadata lookups the translator needs. The live feed opens files by id; tests fake it.
pub trait FileStat {
    /// Current metadata of the file with this id, or `None` if it is gone / inaccessible.
    fn stat(&mut self, id: FileId) -> Option<Entry>;
    /// Whether `parent\name` currently exists (`None` = cannot tell).
    fn name_exists(&mut self, parent: FileId, name: &str) -> Option<bool>;
    /// The current name of the file (one of its names if it has several), `None` if gone.
    /// Used for records read with `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL`, which carry no names.
    fn name_of(&mut self, id: FileId) -> Option<String>;
}

/// Where a change applies: the named child when the record had a name, else the file id.
fn target(parent: FileId, name: &str, file: FileId) -> Locator {
    if name.is_empty() { Locator::Id(file) } else { Locator::child(Locator::Id(parent), name.to_string()) }
}

/// Turns a stream of USN records into `FsChange`s, keeping the little state that spans batches
/// (rename halves, per-file reasons already handled since the last close).
#[derive(Default)]
pub struct Translator {
    handled: HashMap<FileId, u32>,
    rename_old: HashMap<FileId, (FileId, String)>,
    dirty: Vec<FileId>,
    dirty_bits: HashMap<FileId, u32>,
    /// For indexes rooted below the volume root: directories the index contains. Events whose
    /// parents are unknown are outside the root. `None` = the index covers the whole volume.
    known_dirs: Option<HashSet<FileId>>,
}

impl Translator {
    pub fn new() -> Translator {
        Translator::default()
    }

    /// Restrict to an index that does not cover the whole volume.
    pub fn set_known_dirs(&mut self, dirs: HashSet<FileId>) {
        self.known_dirs = Some(dirs);
    }

    fn known(&self, dir: FileId) -> bool {
        self.known_dirs.as_ref().is_none_or(|s| s.contains(&dir))
    }

    fn entry_from_record(r: &UsnRecord) -> Entry {
        let dir = r.attributes & attrs::FILE_ATTRIBUTE_DIRECTORY != 0;
        let class = classify(r.attributes, 0, dir);
        let mut e = if dir { Entry::dir() } else { Entry::file(0, 0) };
        e.flags = class.flags;
        e.file_id = r.file;
        e.modified = filetime_to_micros(r.timestamp.max(0) as u64);
        e
    }

    fn created(&mut self, r: &UsnRecord, stat: &mut dyn FileStat, out: &mut Vec<FsChange>) {
        if !self.known(r.parent) || r.name.is_empty() {
            return;
        }
        let mut entry = stat.stat(r.file).unwrap_or_else(|| Self::entry_from_record(r));
        if r.lossy {
            entry.flags.insert(EntryFlags::LOSSY_NAME);
        }
        let is_dir = entry.is_dir();
        out.push(FsChange::Created {
            parent: Locator::Id(r.parent),
            name: r.name.clone(),
            entry,
        });
        if is_dir
            && let Some(k) = self.known_dirs.as_mut() {
                k.insert(r.file);
            }
    }

    fn flush_one(&mut self, id: FileId, stat: &mut dyn FileStat, out: &mut Vec<FsChange>) {
        let bits = self.dirty_bits.remove(&id).unwrap_or(0);
        if bits == 0 {
            return;
        }
        let Some(e) = stat.stat(id) else { return };
        if bits & SIZE_BITS != 0 {
            out.push(FsChange::Resized {
                target: Locator::Id(id),
                logical: e.logical,
                allocated: e.allocated,
                modified: e.modified,
            });
        }
        if bits & ATTR_BITS != 0 {
            out.push(FsChange::AttrsChanged {
                target: Locator::Id(id),
                flags: e.flags,
                modified: e.modified,
            });
        }
    }

    /// Translate records (in journal order) into changes. Pending size/attribute updates of
    /// files that were not closed yet are flushed at the end so a long write shows progress.
    pub fn translate(&mut self, recs: &[UsnRecord], stat: &mut dyn FileStat) -> Vec<FsChange> {
        let mut out = Vec::new();
        let mut named: Option<UsnRecord> = None;
        for r in recs {
            // Unprivileged reads strip names: look up the current name where the record
            // introduces one (create, rename target). Old names stay empty and changes then
            // target the file id.
            let r = if r.name.is_empty()
                && r.reason & (USN_REASON_FILE_CREATE | USN_REASON_RENAME_NEW_NAME) != 0
                && r.reason & USN_REASON_FILE_DELETE == 0
            {
                let mut c = r.clone();
                if let Some(n) = stat.name_of(r.file) {
                    c.name = n;
                }
                &*named.insert(c)
            } else {
                r
            };
            let prev = self.handled.get(&r.file).copied().unwrap_or(0);
            let new_once = r.reason & ONCE_BITS & !prev;
            self.handled.insert(r.file, prev | (r.reason & ONCE_BITS));

            if new_once & USN_REASON_RENAME_OLD_NAME != 0 {
                self.rename_old.insert(r.file, (r.parent, r.name.clone()));
            }
            let created_and_deleted = r.reason & USN_REASON_FILE_CREATE != 0
                && r.reason & USN_REASON_FILE_DELETE != 0;
            if new_once & USN_REASON_FILE_CREATE != 0 && !created_and_deleted {
                self.created(r, stat, &mut out);
            }
            if new_once & USN_REASON_RENAME_NEW_NAME != 0 && r.reason & USN_REASON_FILE_DELETE == 0 {
                match self.rename_old.remove(&r.file) {
                    Some((op, on)) => {
                        let (ko, kn) = (self.known(op), self.known(r.parent));
                        if ko && kn && !r.name.is_empty() {
                            out.push(FsChange::Renamed {
                                target: target(op, &on, r.file),
                                new_parent: Locator::Id(r.parent),
                                new_name: r.name.clone(),
                            });
                        } else if ko {
                            out.push(FsChange::Deleted { target: target(op, &on, r.file) });
                        } else if kn {
                            self.moved_in(r, stat, &mut out);
                        }
                    }
                    None if new_once & USN_REASON_FILE_CREATE == 0 => {
                        // Old half was not seen (cursor resumed mid-rename): upsert by stat.
                        self.moved_in(r, stat, &mut out);
                    }
                    None => {}
                }
            }
            if new_once & USN_REASON_HARD_LINK_CHANGE != 0
                && r.reason & (USN_REASON_FILE_CREATE | USN_REASON_FILE_DELETE) == 0
                && self.known(r.parent)
            {
                if r.name.is_empty() {
                    // Which link changed is unknown without names: refresh the directory.
                    out.push(FsChange::RescanNeeded {
                        scope: Some(Locator::Id(r.parent)),
                        reason: RescanReason::Unresolvable,
                    });
                } else {
                    match stat.name_exists(r.parent, &r.name) {
                        Some(true) => self.created(r, stat, &mut out),
                        Some(false) => out.push(FsChange::Deleted {
                            target: Locator::child(Locator::Id(r.parent), r.name.clone()),
                        }),
                        None => {}
                    }
                }
            }
            if new_once & USN_REASON_FILE_DELETE != 0 && !created_and_deleted {
                self.rename_old.remove(&r.file);
                self.dirty_bits.remove(&r.file);
                if self.known(r.parent) {
                    out.push(FsChange::Deleted { target: target(r.parent, &r.name, r.file) });
                }
            }
            if r.reason & USN_REASON_FILE_DELETE == 0 {
                let bits = r.reason & (SIZE_BITS | ATTR_BITS);
                if bits != 0 {
                    let e = self.dirty_bits.entry(r.file).or_insert(0);
                    if *e == 0 {
                        self.dirty.push(r.file);
                    }
                    *e |= bits;
                }
            }
            if r.reason & USN_REASON_CLOSE != 0 {
                self.flush_one(r.file, stat, &mut out);
                self.handled.remove(&r.file);
            }
        }
        // Flush what is still open.
        let pending = std::mem::take(&mut self.dirty);
        for id in pending {
            self.flush_one(id, stat, &mut out);
        }
        // Bound the per-file state for files that are never closed.
        if self.handled.len() > 200_000 {
            self.handled.clear();
        }
        if self.rename_old.len() > 50_000 {
            self.rename_old.clear();
        }
        out
    }

    fn moved_in(&mut self, r: &UsnRecord, stat: &mut dyn FileStat, out: &mut Vec<FsChange>) {
        let before = out.len();
        self.created(r, stat, out);
        let dir = matches!(out.get(before), Some(FsChange::Created { entry, .. }) if entry.is_dir());
        if dir {
            // A directory arrived from outside the index: its contents are unknown.
            out.push(FsChange::RescanNeeded {
                scope: Some(target(r.parent, &r.name, r.file)),
                reason: RescanReason::Unresolvable,
            });
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Build a USN_RECORD_V2.
    pub(crate) fn v2(frn: u64, parent: u64, usn: i64, reason: u32, attrs: u32, name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let len = (60 + units.len() * 2).div_ceil(8) * 8;
        let mut b = vec![0u8; len];
        b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        b[4..6].copy_from_slice(&2u16.to_le_bytes());
        b[8..16].copy_from_slice(&frn.to_le_bytes());
        b[16..24].copy_from_slice(&parent.to_le_bytes());
        b[24..32].copy_from_slice(&usn.to_le_bytes());
        b[32..40].copy_from_slice(&132_223_104_000_000_000i64.to_le_bytes());
        b[40..44].copy_from_slice(&reason.to_le_bytes());
        b[52..56].copy_from_slice(&attrs.to_le_bytes());
        b[56..58].copy_from_slice(&((units.len() * 2) as u16).to_le_bytes());
        b[58..60].copy_from_slice(&60u16.to_le_bytes());
        for (i, u) in units.iter().enumerate() {
            b[60 + 2 * i..62 + 2 * i].copy_from_slice(&u.to_le_bytes());
        }
        b
    }

    fn v3(frn: u64, parent: u64, reason: u32, name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let len = (76 + units.len() * 2).div_ceil(8) * 8;
        let mut b = vec![0u8; len];
        b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        b[4..6].copy_from_slice(&3u16.to_le_bytes());
        b[8..16].copy_from_slice(&frn.to_le_bytes());
        b[24..32].copy_from_slice(&parent.to_le_bytes());
        b[56..60].copy_from_slice(&reason.to_le_bytes());
        b[72..74].copy_from_slice(&((units.len() * 2) as u16).to_le_bytes());
        b[74..76].copy_from_slice(&76u16.to_le_bytes());
        for (i, u) in units.iter().enumerate() {
            b[76 + 2 * i..78 + 2 * i].copy_from_slice(&u.to_le_bytes());
        }
        b
    }

    #[derive(Default)]
    struct Fake {
        files: HashMap<FileId, Entry>,
        names: HashSet<(FileId, String)>,
        /// Current names for nameless (unprivileged) records.
        current: HashMap<FileId, String>,
        stats: usize,
    }
    impl FileStat for Fake {
        fn stat(&mut self, id: FileId) -> Option<Entry> {
            self.stats += 1;
            self.files.get(&id).copied()
        }
        fn name_exists(&mut self, parent: FileId, name: &str) -> Option<bool> {
            Some(self.names.contains(&(parent, name.to_string())))
        }
        fn name_of(&mut self, id: FileId) -> Option<String> {
            self.current.get(&id).cloned()
        }
    }

    fn id(n: u64) -> FileId {
        FileId::new(n, 0)
    }

    #[test]
    fn parses_v2_and_v3_and_rejects_garbage() {
        let mut buf = v2(100, 5, 1, USN_REASON_FILE_CREATE, 0x20, "a.txt");
        buf.extend(v3(101, 5, USN_REASON_FILE_DELETE | USN_REASON_CLOSE, "b"));
        let mut out = Vec::new();
        assert!(parse_records(&buf, &mut out));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].name, "a.txt");
        assert_eq!(out[0].file, id(100));
        assert_eq!(out[1].file, id(101));
        assert_eq!(out[1].reason, USN_REASON_FILE_DELETE | USN_REASON_CLOSE);

        // Every truncation and every single-byte corruption must be handled without panic.
        for cut in 0..buf.len() {
            let mut o = Vec::new();
            let _ = parse_records(&buf[..cut], &mut o);
        }
        for i in 0..buf.len() {
            for v in [0u8, 0xFF, 0x7F, 0x08] {
                let mut b = buf.clone();
                b[i] = v;
                let mut o = Vec::new();
                let _ = parse_records(&b, &mut o);
            }
        }
        // Name offset pointing outside the record: record dropped, no panic.
        let mut bad = v2(1, 5, 1, 0, 0, "zz");
        bad[58..60].copy_from_slice(&0xFFF0u16.to_le_bytes());
        let mut o = Vec::new();
        assert!(parse_records(&bad, &mut o));
        assert!(o.is_empty());
    }

    fn recs(bufs: &[Vec<u8>]) -> Vec<UsnRecord> {
        let mut all = Vec::new();
        for b in bufs {
            all.extend_from_slice(b);
        }
        let mut out = Vec::new();
        assert!(parse_records(&all, &mut out));
        out
    }

    #[test]
    fn create_write_close_rename_delete() {
        let mut fake = Fake::default();
        fake.files.insert(id(100), Entry::file(5000, 8192).with_file_id(id(100)));
        let mut t = Translator::new();
        let r = recs(&[
            v2(100, 5, 1, USN_REASON_FILE_CREATE, 0x20, "a.txt"),
            v2(100, 5, 2, USN_REASON_FILE_CREATE | USN_REASON_DATA_EXTEND, 0x20, "a.txt"),
            v2(100, 5, 3, USN_REASON_FILE_CREATE | USN_REASON_DATA_EXTEND | USN_REASON_CLOSE, 0x20, "a.txt"),
        ]);
        let ch = t.translate(&r, &mut fake);
        assert_eq!(ch.len(), 2, "{ch:?}");
        assert!(matches!(&ch[0], FsChange::Created { name, entry, .. } if name == "a.txt" && entry.logical == 5000));
        assert!(matches!(&ch[1], FsChange::Resized { logical: 5000, allocated: 8192, .. }));

        // Rename split across two batches.
        let r1 = recs(&[v2(100, 5, 4, USN_REASON_RENAME_OLD_NAME, 0x20, "a.txt")]);
        assert!(t.translate(&r1, &mut fake).is_empty());
        let r2 = recs(&[
            v2(100, 7, 5, USN_REASON_RENAME_NEW_NAME, 0x20, "b.txt"),
            v2(100, 7, 6, USN_REASON_RENAME_NEW_NAME | USN_REASON_CLOSE, 0x20, "b.txt"),
        ]);
        let ch = t.translate(&r2, &mut fake);
        assert_eq!(ch.len(), 1, "{ch:?}");
        match &ch[0] {
            FsChange::Renamed { target, new_parent, new_name } => {
                assert_eq!(target, &Locator::child(Locator::Id(id(5)), "a.txt"));
                assert_eq!(new_parent, &Locator::Id(id(7)));
                assert_eq!(new_name, "b.txt");
            }
            other => panic!("{other:?}"),
        }

        let r3 = recs(&[v2(100, 7, 7, USN_REASON_FILE_DELETE | USN_REASON_CLOSE, 0x20, "b.txt")]);
        let ch = t.translate(&r3, &mut fake);
        assert_eq!(ch, vec![FsChange::Deleted { target: Locator::child(Locator::Id(id(7)), "b.txt") }]);
    }

    #[test]
    fn temp_file_created_and_deleted_in_one_record_is_ignored() {
        let mut fake = Fake::default();
        let mut t = Translator::new();
        let r = recs(&[v2(
            200,
            5,
            1,
            USN_REASON_FILE_CREATE | USN_REASON_DATA_EXTEND | USN_REASON_FILE_DELETE | USN_REASON_CLOSE,
            0x20,
            "~tmp",
        )]);
        assert!(t.translate(&r, &mut fake).is_empty());
    }

    #[test]
    fn create_without_stat_uses_record_and_directory_flag() {
        let mut fake = Fake::default();
        let mut t = Translator::new();
        let r = recs(&[v2(300, 5, 1, USN_REASON_FILE_CREATE, 0x10, "newdir")]);
        let ch = t.translate(&r, &mut fake);
        match &ch[0] {
            FsChange::Created { entry, .. } => {
                assert!(entry.is_dir());
                assert_eq!(entry.file_id, id(300));
                assert!(entry.modified > 0);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn open_write_is_flushed_once_per_batch() {
        let mut fake = Fake::default();
        fake.files.insert(id(400), Entry::file(10, 4096));
        let mut t = Translator::new();
        let r = recs(&[
            v2(400, 5, 1, USN_REASON_DATA_EXTEND, 0x20, "log"),
            v2(400, 5, 2, USN_REASON_DATA_EXTEND | USN_REASON_DATA_OVERWRITE, 0x20, "log"),
        ]);
        let ch = t.translate(&r, &mut fake);
        assert_eq!(ch.len(), 1);
        assert_eq!(fake.stats, 1);
        // Same file keeps growing in the next batch; reported again on close.
        fake.files.insert(id(400), Entry::file(20, 4096));
        let r = recs(&[v2(400, 5, 3, USN_REASON_DATA_EXTEND | USN_REASON_CLOSE, 0x20, "log")]);
        let ch = t.translate(&r, &mut fake);
        assert!(matches!(ch.as_slice(), [FsChange::Resized { logical: 20, .. }]));
    }

    #[test]
    fn subtree_root_moves_in_and_out() {
        let mut fake = Fake::default();
        fake.files.insert(id(500), Entry::dir().with_file_id(id(500)));
        fake.files.insert(id(501), Entry::file(1, 1).with_file_id(id(501)));
        let mut t = Translator::new();
        t.set_known_dirs([id(10)].into_iter().collect()); // the index root dir
        // Directory moved in from outside (old parent 99 unknown).
        let r = recs(&[
            v2(500, 99, 1, USN_REASON_RENAME_OLD_NAME, 0x10, "d"),
            v2(500, 10, 2, USN_REASON_RENAME_NEW_NAME | USN_REASON_CLOSE, 0x10, "d"),
        ]);
        let ch = t.translate(&r, &mut fake);
        assert!(matches!(&ch[0], FsChange::Created { name, .. } if name == "d"));
        assert!(matches!(&ch[1], FsChange::RescanNeeded { scope: Some(_), .. }));
        // File moved out to an unknown directory.
        let r = recs(&[
            v2(501, 10, 3, USN_REASON_RENAME_OLD_NAME, 0x20, "f"),
            v2(501, 98, 4, USN_REASON_RENAME_NEW_NAME | USN_REASON_CLOSE, 0x20, "f"),
        ]);
        let ch = t.translate(&r, &mut fake);
        assert_eq!(ch, vec![FsChange::Deleted { target: Locator::child(Locator::Id(id(10)), "f") }]);
        // Events entirely outside are dropped.
        let r = recs(&[v2(502, 98, 5, USN_REASON_FILE_CREATE | USN_REASON_CLOSE, 0x20, "x")]);
        assert!(t.translate(&r, &mut fake).is_empty());
        // The moved-in directory is now known.
        let r = recs(&[v2(503, 500, 6, USN_REASON_FILE_CREATE, 0x20, "inner")]);
        assert_eq!(t.translate(&r, &mut fake).len(), 1);
    }

    /// `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` returns records without names.
    #[test]
    fn nameless_unprivileged_records() {
        let mut fake = Fake::default();
        fake.files.insert(id(700), Entry::file(12, 4096).with_file_id(id(700)));
        fake.current.insert(id(700), "new.txt".to_string());
        let mut t = Translator::new();
        let r = recs(&[v2(700, 20, 1, USN_REASON_FILE_CREATE, 0x20, "")]);
        let ch = t.translate(&r, &mut fake);
        assert!(matches!(&ch[0], FsChange::Created { name, .. } if name == "new.txt"), "{ch:?}");
        // Rename: the old name is unknown, so the move targets the file id.
        fake.current.insert(id(700), "moved.txt".to_string());
        let r = recs(&[
            v2(700, 20, 2, USN_REASON_RENAME_OLD_NAME, 0x20, ""),
            v2(700, 21, 3, USN_REASON_RENAME_NEW_NAME, 0x20, ""),
        ]);
        let ch = t.translate(&r, &mut fake);
        assert_eq!(
            ch,
            vec![FsChange::Renamed {
                target: Locator::Id(id(700)),
                new_parent: Locator::Id(id(21)),
                new_name: "moved.txt".into()
            }]
        );
        // Delete by id.
        fake.current.clear();
        let r = recs(&[v2(700, 21, 4, USN_REASON_FILE_DELETE | USN_REASON_CLOSE, 0x20, "")]);
        assert_eq!(t.translate(&r, &mut fake), vec![FsChange::Deleted { target: Locator::Id(id(700)) }]);
        // A create whose file is already gone again (no name to be found) is skipped.
        let r = recs(&[v2(701, 20, 5, USN_REASON_FILE_CREATE, 0x20, "")]);
        assert!(t.translate(&r, &mut fake).is_empty());
        // Hard-link change without a name: rescan the directory.
        let r = recs(&[v2(702, 20, 6, USN_REASON_HARD_LINK_CHANGE | USN_REASON_CLOSE, 0x20, "")]);
        assert!(matches!(
            t.translate(&r, &mut fake).as_slice(),
            [FsChange::RescanNeeded { scope: Some(Locator::Id(d)), .. }] if *d == id(20)
        ));
    }

    #[test]
    fn hard_link_added_and_removed() {
        let mut fake = Fake::default();
        fake.files.insert(id(600), Entry::file(7, 4096).with_file_id(id(600)).with_nlink(2));
        fake.names.insert((id(5), "link".to_string()));
        let mut t = Translator::new();
        let r = recs(&[v2(600, 5, 1, USN_REASON_HARD_LINK_CHANGE | USN_REASON_CLOSE, 0x20, "link")]);
        let ch = t.translate(&r, &mut fake);
        assert!(matches!(&ch[0], FsChange::Created { name, .. } if name == "link"));
        fake.names.clear();
        let r = recs(&[v2(600, 5, 2, USN_REASON_HARD_LINK_CHANGE | USN_REASON_CLOSE, 0x20, "link")]);
        let ch = t.translate(&r, &mut fake);
        assert!(matches!(&ch[0], FsChange::Deleted { .. }));
    }
}
