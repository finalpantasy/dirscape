//! Pure decoding of `getattrlistbulk(2)` / `getattrlist(2)` result buffers.
//!
//! Buffer layout (per entry): `u32` total length, then `attribute_set_t` (the attributes this
//! entry actually returned, because `ATTR_CMN_RETURNED_ATTRS` is always requested), then
//! `ATTR_CMN_ERROR` (if returned; the kernel packs it right after the returned set), then every
//! other returned attribute in ascending bit order: common, then directory or file attributes.
//! Values are 4-byte aligned only, so 8-byte values are read unaligned. Variable-length values
//! (the name) are an `attrreference_t` whose offset is relative to the reference itself.
//!
//! Nothing here touches the OS, so it is unit tested with synthetic buffers on every platform.

use dirscape_core::util::unix_to_micros;
use dirscape_core::{Entry, EntryFlags, EntryId, FileId};

// --- attrlist bits (sys/attr.h) ---
pub(crate) const ATTR_BIT_MAP_COUNT: u16 = 5;

pub(crate) const ATTR_CMN_NAME: u32 = 0x0000_0001;
pub(crate) const ATTR_CMN_DEVID: u32 = 0x0000_0002;
pub(crate) const ATTR_CMN_FSID: u32 = 0x0000_0004;
pub(crate) const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
pub(crate) const ATTR_CMN_OBJTAG: u32 = 0x0000_0010;
pub(crate) const ATTR_CMN_OBJID: u32 = 0x0000_0020;
pub(crate) const ATTR_CMN_OBJPERMANENTID: u32 = 0x0000_0040;
pub(crate) const ATTR_CMN_PAROBJID: u32 = 0x0000_0080;
pub(crate) const ATTR_CMN_SCRIPT: u32 = 0x0000_0100;
pub(crate) const ATTR_CMN_CRTIME: u32 = 0x0000_0200;
pub(crate) const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
pub(crate) const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
pub(crate) const ATTR_CMN_ACCTIME: u32 = 0x0000_1000;
pub(crate) const ATTR_CMN_BKUPTIME: u32 = 0x0000_2000;
pub(crate) const ATTR_CMN_FNDRINFO: u32 = 0x0000_4000;
pub(crate) const ATTR_CMN_OWNERID: u32 = 0x0000_8000;
pub(crate) const ATTR_CMN_GRPID: u32 = 0x0001_0000;
pub(crate) const ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
pub(crate) const ATTR_CMN_FLAGS: u32 = 0x0004_0000;
pub(crate) const ATTR_CMN_GEN_COUNT: u32 = 0x0008_0000;
pub(crate) const ATTR_CMN_DOCUMENT_ID: u32 = 0x0010_0000;
pub(crate) const ATTR_CMN_USERACCESS: u32 = 0x0020_0000;
pub(crate) const ATTR_CMN_FILEID: u32 = 0x0200_0000;
pub(crate) const ATTR_CMN_PARENTID: u32 = 0x0400_0000;
pub(crate) const ATTR_CMN_ADDEDTIME: u32 = 0x1000_0000;
pub(crate) const ATTR_CMN_ERROR: u32 = 0x2000_0000;
pub(crate) const ATTR_CMN_DATA_PROTECT_FLAGS: u32 = 0x4000_0000;
pub(crate) const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;

pub(crate) const ATTR_DIR_LINKCOUNT: u32 = 0x01;
pub(crate) const ATTR_DIR_ENTRYCOUNT: u32 = 0x02;
pub(crate) const ATTR_DIR_MOUNTSTATUS: u32 = 0x04;
pub(crate) const ATTR_DIR_ALLOCSIZE: u32 = 0x08;
pub(crate) const ATTR_DIR_IOBLOCKSIZE: u32 = 0x10;
pub(crate) const ATTR_DIR_DATALENGTH: u32 = 0x20;
pub(crate) const DIR_MNTSTATUS_MNTPOINT: u32 = 0x1;
pub(crate) const DIR_MNTSTATUS_TRIGGER: u32 = 0x2;

pub(crate) const ATTR_FILE_LINKCOUNT: u32 = 0x0001;
pub(crate) const ATTR_FILE_TOTALSIZE: u32 = 0x0002;
pub(crate) const ATTR_FILE_ALLOCSIZE: u32 = 0x0004;
pub(crate) const ATTR_FILE_IOBLOCKSIZE: u32 = 0x0008;
pub(crate) const ATTR_FILE_CLUMPSIZE: u32 = 0x0010;
pub(crate) const ATTR_FILE_DEVTYPE: u32 = 0x0020;
pub(crate) const ATTR_FILE_FILETYPE: u32 = 0x0040;
pub(crate) const ATTR_FILE_FORKCOUNT: u32 = 0x0080;
pub(crate) const ATTR_FILE_DATALENGTH: u32 = 0x0200;
pub(crate) const ATTR_FILE_DATAALLOCSIZE: u32 = 0x0400;
pub(crate) const ATTR_FILE_RSRCLENGTH: u32 = 0x1000;
pub(crate) const ATTR_FILE_RSRCALLOCSIZE: u32 = 0x2000;

pub(crate) const ATTR_VOL_NAME: u32 = 0x0000_2000;
pub(crate) const ATTR_VOL_INFO: u32 = 0x8000_0000;

// vtype (sys/vnode.h).
pub(crate) const VREG: u32 = 1;
pub(crate) const VDIR: u32 = 2;
pub(crate) const VLNK: u32 = 5;

// st_flags (sys/stat.h).
pub(crate) const UF_IMMUTABLE: u32 = 0x0000_0002;
pub(crate) const UF_COMPRESSED: u32 = 0x0000_0020;
pub(crate) const UF_HIDDEN: u32 = 0x0000_8000;
pub(crate) const SF_IMMUTABLE: u32 = 0x0002_0000;
pub(crate) const SF_DATALESS: u32 = 0x4000_0000;

/// What the scanner and the feed ask for (same layout for both calls).
pub(crate) const REQ_COMMON: u32 = ATTR_CMN_RETURNED_ATTRS
    | ATTR_CMN_NAME
    | ATTR_CMN_ERROR
    | ATTR_CMN_DEVID
    | ATTR_CMN_OBJTYPE
    | ATTR_CMN_CRTIME
    | ATTR_CMN_MODTIME
    | ATTR_CMN_FLAGS
    | ATTR_CMN_FILEID;
pub(crate) const REQ_DIR: u32 = ATTR_DIR_MOUNTSTATUS | ATTR_DIR_ALLOCSIZE;
pub(crate) const REQ_FILE: u32 = ATTR_FILE_LINKCOUNT | ATTR_FILE_ALLOCSIZE | ATTR_FILE_DATALENGTH;

/// Common attributes in buffer order (ERROR and RETURNED_ATTRS are handled separately) with
/// their packed sizes. `0` = variable length `attrreference_t` (8 bytes in place).
const COMMON_ORDER: &[(u32, usize)] = &[
    (ATTR_CMN_NAME, 8),
    (ATTR_CMN_DEVID, 4),
    (ATTR_CMN_FSID, 8),
    (ATTR_CMN_OBJTYPE, 4),
    (ATTR_CMN_OBJTAG, 4),
    (ATTR_CMN_OBJID, 8),
    (ATTR_CMN_OBJPERMANENTID, 8),
    (ATTR_CMN_PAROBJID, 8),
    (ATTR_CMN_SCRIPT, 4),
    (ATTR_CMN_CRTIME, 16),
    (ATTR_CMN_MODTIME, 16),
    (ATTR_CMN_CHGTIME, 16),
    (ATTR_CMN_ACCTIME, 16),
    (ATTR_CMN_BKUPTIME, 16),
    (ATTR_CMN_FNDRINFO, 32),
    (ATTR_CMN_OWNERID, 4),
    (ATTR_CMN_GRPID, 4),
    (ATTR_CMN_ACCESSMASK, 4),
    (ATTR_CMN_FLAGS, 4),
    (ATTR_CMN_GEN_COUNT, 4),
    (ATTR_CMN_DOCUMENT_ID, 4),
    (ATTR_CMN_USERACCESS, 4),
    (ATTR_CMN_FILEID, 8),
    (ATTR_CMN_PARENTID, 8),
    (ATTR_CMN_ADDEDTIME, 16),
    (ATTR_CMN_DATA_PROTECT_FLAGS, 4),
];
const COMMON_HANDLED: u32 = ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_ERROR;

const DIR_ORDER: &[(u32, usize)] = &[
    (ATTR_DIR_LINKCOUNT, 4),
    (ATTR_DIR_ENTRYCOUNT, 4),
    (ATTR_DIR_MOUNTSTATUS, 4),
    (ATTR_DIR_ALLOCSIZE, 8),
    (ATTR_DIR_IOBLOCKSIZE, 4),
    (ATTR_DIR_DATALENGTH, 8),
];

const FILE_ORDER: &[(u32, usize)] = &[
    (ATTR_FILE_LINKCOUNT, 4),
    (ATTR_FILE_TOTALSIZE, 8),
    (ATTR_FILE_ALLOCSIZE, 8),
    (ATTR_FILE_IOBLOCKSIZE, 4),
    (ATTR_FILE_CLUMPSIZE, 4),
    (ATTR_FILE_DEVTYPE, 4),
    (ATTR_FILE_FILETYPE, 4),
    (ATTR_FILE_FORKCOUNT, 4),
    (ATTR_FILE_DATALENGTH, 8),
    (ATTR_FILE_DATAALLOCSIZE, 8),
    (ATTR_FILE_RSRCLENGTH, 8),
    (ATTR_FILE_RSRCALLOCSIZE, 8),
];

/// The attributes one entry returned (`attribute_set_t`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AttrSet {
    pub common: u32,
    pub vol: u32,
    pub dir: u32,
    pub file: u32,
    pub fork: u32,
}

/// One decoded entry. Attributes the kernel did not return are `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BulkRec {
    pub returned: AttrSet,
    pub name: Vec<u8>,
    /// errno from `ATTR_CMN_ERROR` (0 = attributes valid).
    pub error: u32,
    pub devid: Option<i32>,
    pub objtype: Option<u32>,
    /// (seconds, nanoseconds).
    pub crtime: Option<(i64, i64)>,
    pub modtime: Option<(i64, i64)>,
    pub flags: Option<u32>,
    pub fileid: Option<u64>,
    pub linkcount: Option<u32>,
    pub mount_status: Option<u32>,
    pub alloc: Option<u64>,
    pub datalength: Option<u64>,
}

/// Why an entry could not be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BadRecord(pub String);

fn rd_u32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).map(|s| u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
}

fn rd_i32(b: &[u8], at: usize) -> Option<i32> {
    rd_u32(b, at).map(|v| v as i32)
}

fn rd_u64(b: &[u8], at: usize) -> Option<u64> {
    let s = b.get(at..at + 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_ne_bytes(a))
}

fn rd_i64(b: &[u8], at: usize) -> Option<i64> {
    rd_u64(b, at).map(|v| v as i64)
}

/// `attrreference_t` at `at` (offset relative to `at`, length including the NUL), bounded by
/// `entry` (the entry's own bytes).
fn rd_ref(entry: &[u8], at: usize) -> Option<Vec<u8>> {
    let off = rd_i32(entry, at)?;
    let len = rd_u32(entry, at + 4)? as usize;
    let start = (at as i64).checked_add(i64::from(off))?;
    if start < 0 {
        return None;
    }
    let start = start as usize;
    let bytes = entry.get(start..start.checked_add(len)?)?;
    let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
    Some(bytes[..end].to_vec())
}

/// Decode one entry occupying exactly `entry` (starting with its `u32` length).
pub(crate) fn parse_entry(entry: &[u8]) -> Result<BulkRec, BadRecord> {
    let bad = |m: &str| BadRecord(m.to_string());
    if entry.len() < 4 + 20 {
        return Err(bad("entry shorter than its header"));
    }
    let mut rec = BulkRec::default();
    let set = |i: usize| rd_u32(entry, 4 + 4 * i).unwrap_or(0);
    rec.returned = AttrSet { common: set(0), vol: set(1), dir: set(2), file: set(3), fork: set(4) };
    let r = rec.returned;
    let mut cur = 24usize;
    if r.common & ATTR_CMN_ERROR != 0 {
        rec.error = rd_u32(entry, cur).ok_or_else(|| bad("truncated error"))?;
        cur += 4;
    }
    let known_common = COMMON_ORDER.iter().fold(COMMON_HANDLED, |a, (b, _)| a | b);
    if r.common & !known_common != 0 {
        return Err(BadRecord(format!(
            "unknown common attributes {:#x}",
            r.common & !known_common
        )));
    }
    for &(bit, size) in COMMON_ORDER {
        if r.common & bit == 0 {
            continue;
        }
        if cur + size > entry.len() {
            return Err(bad("truncated common attributes"));
        }
        match bit {
            ATTR_CMN_NAME => {
                rec.name = rd_ref(entry, cur).ok_or_else(|| bad("bad name reference"))?
            }
            ATTR_CMN_DEVID => rec.devid = rd_i32(entry, cur),
            ATTR_CMN_OBJTYPE => rec.objtype = rd_u32(entry, cur),
            ATTR_CMN_CRTIME => rec.crtime = rd_i64(entry, cur).zip(rd_i64(entry, cur + 8)),
            ATTR_CMN_MODTIME => rec.modtime = rd_i64(entry, cur).zip(rd_i64(entry, cur + 8)),
            ATTR_CMN_FLAGS => rec.flags = rd_u32(entry, cur),
            ATTR_CMN_FILEID => rec.fileid = rd_u64(entry, cur),
            _ => {}
        }
        cur += size;
    }
    if r.dir != 0 {
        let known = DIR_ORDER.iter().fold(0, |a, (b, _)| a | b);
        if r.dir & !known != 0 {
            return Err(BadRecord(format!("unknown directory attributes {:#x}", r.dir & !known)));
        }
        for &(bit, size) in DIR_ORDER {
            if r.dir & bit == 0 {
                continue;
            }
            if cur + size > entry.len() {
                return Err(bad("truncated directory attributes"));
            }
            match bit {
                ATTR_DIR_LINKCOUNT => rec.linkcount = rd_u32(entry, cur),
                ATTR_DIR_MOUNTSTATUS => rec.mount_status = rd_u32(entry, cur),
                ATTR_DIR_ALLOCSIZE => rec.alloc = rd_u64(entry, cur),
                ATTR_DIR_DATALENGTH => rec.datalength = rd_u64(entry, cur),
                _ => {}
            }
            cur += size;
        }
    }
    if r.file != 0 {
        let known = FILE_ORDER.iter().fold(0, |a, (b, _)| a | b);
        if r.file & !known != 0 {
            return Err(BadRecord(format!("unknown file attributes {:#x}", r.file & !known)));
        }
        for &(bit, size) in FILE_ORDER {
            if r.file & bit == 0 {
                continue;
            }
            if cur + size > entry.len() {
                return Err(bad("truncated file attributes"));
            }
            match bit {
                ATTR_FILE_LINKCOUNT => rec.linkcount = rd_u32(entry, cur),
                ATTR_FILE_ALLOCSIZE => rec.alloc = rd_u64(entry, cur),
                ATTR_FILE_DATALENGTH => rec.datalength = rd_u64(entry, cur),
                _ => {}
            }
            cur += size;
        }
    }
    Ok(rec)
}

/// Decode the first `count` entries of a `getattrlistbulk` buffer (`buf` = the bytes the call
/// filled). Entries that fail to decode are returned as `Err` and skipped; a broken length
/// field ends the walk (the rest cannot be located) with a final `Err`.
pub(crate) fn parse_bulk(buf: &[u8], count: usize) -> Vec<Result<BulkRec, BadRecord>> {
    let mut out = Vec::with_capacity(count);
    let mut at = 0usize;
    for _ in 0..count {
        let Some(len) = rd_u32(buf, at) else {
            out.push(Err(BadRecord("buffer ends before entry".into())));
            break;
        };
        let len = len as usize;
        if len < 24 || at + len > buf.len() {
            out.push(Err(BadRecord(format!("bad entry length {len}"))));
            break;
        }
        out.push(parse_entry(&buf[at..at + len]));
        at += len;
    }
    out
}

/// Volume name from a `getattrlist(ATTR_VOL_INFO | ATTR_VOL_NAME)` buffer:
/// `u32` length then one `attrreference_t`.
pub(crate) fn parse_volume_name(buf: &[u8]) -> Option<String> {
    let len = (rd_u32(buf, 0)? as usize).min(buf.len());
    let name = rd_ref(&buf[..len], 4)?;
    Some(String::from_utf8_lossy(&name).into_owned())
}

/// Converted record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Converted {
    pub name: String,
    pub entry: Entry,
    /// A real directory (not a symlink to one).
    pub is_dir: bool,
    /// `ATTR_CMN_DEVID` (0 if not returned).
    pub dev: u64,
    /// The directory is a mount point (or an automount trigger).
    pub mount_point: bool,
    /// The directory is an automount trigger (never entered: that would mount it).
    pub trigger: bool,
}

fn micros(t: Option<(i64, i64)>) -> i64 {
    match t {
        Some((s, ns)) => unix_to_micros(s, ns.clamp(0, 999_999_999) as u32),
        None => 0,
    }
}

/// Name bytes -> display name and name-derived flags (`LOSSY_NAME` for invalid UTF-8,
/// `HIDDEN` for dot names).
pub(crate) fn name_info(raw: &[u8]) -> (String, EntryFlags) {
    let mut flags = EntryFlags::EMPTY;
    let name = match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => {
            flags.insert(EntryFlags::LOSSY_NAME);
            String::from_utf8_lossy(raw).into_owned()
        }
    };
    if raw.first() == Some(&b'.') {
        flags.insert(EntryFlags::HIDDEN);
    }
    (name, flags)
}

/// The same rules as the portable walk: allocated = allocation size (dirs too), logical 0 for
/// directories, `FileId(fileid, dev)`, `HARDLINKED` for files with more than one link, dataless
/// (`SF_DATALESS`) files are `CLOUD_ONLY` with allocated 0.
pub(crate) fn convert(rec: &BulkRec) -> Converted {
    let (name, nflags) = name_info(&rec.name);
    let objtype = rec.objtype.unwrap_or(0);
    let is_dir = objtype == VDIR;
    let st = rec.flags.unwrap_or(0);
    let mut flags = nflags;
    let mut logical = rec.datalength.unwrap_or(0);
    let mut allocated = rec.alloc.unwrap_or(0);
    if is_dir {
        flags.insert(EntryFlags::DIR);
        logical = 0;
    }
    if objtype == VLNK {
        flags.insert(EntryFlags::SYMLINK);
    }
    if st & UF_HIDDEN != 0 {
        flags.insert(EntryFlags::HIDDEN);
    }
    if st & UF_COMPRESSED != 0 {
        flags.insert(EntryFlags::COMPRESSED);
    }
    if st & (UF_IMMUTABLE | SF_IMMUTABLE) != 0 {
        flags.insert(EntryFlags::READONLY);
    }
    if st & SF_DATALESS != 0 {
        flags.insert(EntryFlags::CLOUD_ONLY);
        allocated = 0;
    }
    let nlink = rec.linkcount.unwrap_or(if is_dir { 0 } else { 1 });
    if !is_dir && nlink > 1 {
        flags.insert(EntryFlags::HARDLINKED);
    }
    let ms = rec.mount_status.unwrap_or(0);
    let mount_point = is_dir && ms & (DIR_MNTSTATUS_MNTPOINT | DIR_MNTSTATUS_TRIGGER) != 0;
    let trigger = is_dir && ms & DIR_MNTSTATUS_TRIGGER != 0;
    let dev = rec.devid.map(|d| d as u32 as u64).unwrap_or(0);
    if rec.error != 0 {
        flags.insert(EntryFlags::UNREADABLE);
    }
    let entry = Entry {
        parent: EntryId::NONE,
        flags,
        logical,
        allocated,
        modified: micros(rec.modtime),
        created: micros(rec.crtime),
        file_id: FileId { lo: rec.fileid.unwrap_or(0), hi: dev },
        nlink,
    };
    Converted { name, entry, is_dir, dev, mount_point, trigger }
}

/// `statfs.f_fstypename` -> `FsKind`.
pub(crate) fn fs_kind_from_typename(name: &str) -> dirscape_core::FsKind {
    use dirscape_core::FsKind;
    match name {
        "apfs" => FsKind::Apfs,
        "hfs" => FsKind::HfsPlus,
        "msdos" => FsKind::Fat32,
        "exfat" => FsKind::Exfat,
        "ntfs" => FsKind::Ntfs,
        "smbfs" | "nfs" | "afpfs" | "webdav" | "cifs" | "ftp" => FsKind::Network,
        "zfs" => FsKind::Zfs,
        other => FsKind::Other(other.to_string()),
    }
}

/// Test helper: build one entry the way the kernel packs it.
#[cfg(test)]
pub(crate) mod enc {
    use super::*;

    #[derive(Clone, Debug, Default)]
    pub(crate) struct Spec {
        pub name: Vec<u8>,
        pub error: Option<u32>,
        pub devid: Option<i32>,
        pub objtype: Option<u32>,
        pub crtime: Option<(i64, i64)>,
        pub modtime: Option<(i64, i64)>,
        pub flags: Option<u32>,
        pub fileid: Option<u64>,
        /// Directory attributes: (mount status, alloc).
        pub dir: Option<(u32, u64)>,
        /// File attributes: (linkcount, alloc, datalength).
        pub file: Option<(u32, u64, u64)>,
        /// Extra unknown common bits to set in the returned set (for error tests).
        pub junk_common: u32,
    }

    pub(crate) fn encode(s: &Spec) -> Vec<u8> {
        let mut common = ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_NAME | s.junk_common;
        let mut body: Vec<u8> = Vec::new();
        if let Some(e) = s.error {
            common |= ATTR_CMN_ERROR;
            body.extend_from_slice(&e.to_ne_bytes());
        }
        let name_ref_at = body.len();
        body.extend_from_slice(&[0u8; 8]);
        if let Some(d) = s.devid {
            common |= ATTR_CMN_DEVID;
            body.extend_from_slice(&d.to_ne_bytes());
        }
        if let Some(t) = s.objtype {
            common |= ATTR_CMN_OBJTYPE;
            body.extend_from_slice(&t.to_ne_bytes());
        }
        for (bit, t) in [(ATTR_CMN_CRTIME, s.crtime), (ATTR_CMN_MODTIME, s.modtime)] {
            if let Some((a, b)) = t {
                common |= bit;
                body.extend_from_slice(&a.to_ne_bytes());
                body.extend_from_slice(&b.to_ne_bytes());
            }
        }
        if let Some(f) = s.flags {
            common |= ATTR_CMN_FLAGS;
            body.extend_from_slice(&f.to_ne_bytes());
        }
        if let Some(id) = s.fileid {
            common |= ATTR_CMN_FILEID;
            body.extend_from_slice(&id.to_ne_bytes());
        }
        let mut dir = 0;
        if let Some((ms, alloc)) = s.dir {
            dir = ATTR_DIR_MOUNTSTATUS | ATTR_DIR_ALLOCSIZE;
            body.extend_from_slice(&ms.to_ne_bytes());
            body.extend_from_slice(&alloc.to_ne_bytes());
        }
        let mut file = 0;
        if let Some((lc, alloc, len)) = s.file {
            file = ATTR_FILE_LINKCOUNT | ATTR_FILE_ALLOCSIZE | ATTR_FILE_DATALENGTH;
            body.extend_from_slice(&lc.to_ne_bytes());
            body.extend_from_slice(&alloc.to_ne_bytes());
            body.extend_from_slice(&len.to_ne_bytes());
        }
        // Name data after the fixed part, NUL-terminated, padded to 4 bytes.
        let header = 4 + 20;
        let name_data_at = body.len();
        body.extend_from_slice(&s.name);
        body.push(0);
        while !body.len().is_multiple_of(4) {
            body.push(0);
        }
        let ref_abs = header + name_ref_at;
        let data_abs = header + name_data_at;
        let off = (data_abs - ref_abs) as i32;
        body[name_ref_at..name_ref_at + 4].copy_from_slice(&off.to_ne_bytes());
        body[name_ref_at + 4..name_ref_at + 8]
            .copy_from_slice(&((s.name.len() + 1) as u32).to_ne_bytes());
        let mut out = Vec::new();
        out.extend_from_slice(&((header + body.len()) as u32).to_ne_bytes());
        for v in [common, 0, dir, file, 0] {
            out.extend_from_slice(&v.to_ne_bytes());
        }
        out.extend_from_slice(&body);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::enc::{Spec, encode};
    use super::*;

    fn file_spec(name: &str) -> Spec {
        Spec {
            name: name.as_bytes().to_vec(),
            error: Some(0),
            devid: Some(16_777_230),
            objtype: Some(VREG),
            crtime: Some((1_600_000_000, 5_000)),
            modtime: Some((1_700_000_000, 123_456_789)),
            flags: Some(0),
            fileid: Some(0x1234_5678_9abc),
            file: Some((1, 8192, 5000)),
            ..Spec::default()
        }
    }

    #[test]
    fn file_round_trip() {
        let buf = encode(&file_spec("hello.txt"));
        let recs = parse_bulk(&buf, 1);
        let rec = recs[0].clone().unwrap();
        assert_eq!(rec.name, b"hello.txt");
        assert_eq!(rec.objtype, Some(VREG));
        assert_eq!(rec.fileid, Some(0x1234_5678_9abc));
        assert_eq!(rec.datalength, Some(5000));
        assert_eq!(rec.alloc, Some(8192));
        assert_eq!(rec.linkcount, Some(1));
        let c = convert(&rec);
        assert_eq!(c.name, "hello.txt");
        assert!(!c.is_dir);
        assert_eq!(c.entry.logical, 5000);
        assert_eq!(c.entry.allocated, 8192);
        assert_eq!(c.entry.modified, unix_to_micros(1_700_000_000, 123_456_789));
        assert_eq!(c.entry.created, unix_to_micros(1_600_000_000, 5_000));
        assert_eq!(c.entry.file_id, FileId { lo: 0x1234_5678_9abc, hi: 16_777_230 });
        assert_eq!(c.entry.nlink, 1);
        assert_eq!(c.entry.flags, EntryFlags::EMPTY);
    }

    #[test]
    fn many_entries_unaligned_u64() {
        let mut buf = Vec::new();
        let names = ["a", "bb", "ccc", "dddd", "ééé", ".hidden"];
        for n in names {
            buf.extend(encode(&file_spec(n)));
        }
        let recs = parse_bulk(&buf, names.len());
        assert_eq!(recs.len(), names.len());
        for (r, n) in recs.iter().zip(names) {
            let r = r.as_ref().unwrap();
            assert_eq!(r.name, n.as_bytes());
            assert_eq!(r.datalength, Some(5000));
        }
        assert!(convert(recs[5].as_ref().unwrap()).entry.flags.contains(EntryFlags::HIDDEN));
    }

    #[test]
    fn directory_and_mount_point() {
        let s = Spec {
            name: b"Volumes".to_vec(),
            objtype: Some(VDIR),
            devid: Some(5),
            fileid: Some(77),
            dir: Some((DIR_MNTSTATUS_MNTPOINT, 4096)),
            ..Spec::default()
        };
        let rec = parse_bulk(&encode(&s), 1)[0].clone().unwrap();
        let c = convert(&rec);
        assert!(c.is_dir && c.mount_point);
        assert!(c.entry.flags.contains(EntryFlags::DIR));
        assert_eq!(c.entry.logical, 0);
        assert_eq!(c.entry.allocated, 4096);
        assert_eq!(c.dev, 5);
        let s2 = Spec { dir: Some((0, 0)), ..s };
        assert!(!convert(&parse_bulk(&encode(&s2), 1)[0].clone().unwrap()).mount_point);
        let s3 = Spec { dir: Some((DIR_MNTSTATUS_TRIGGER, 0)), ..s2 };
        let c3 = convert(&parse_bulk(&encode(&s3), 1)[0].clone().unwrap());
        assert!(c3.mount_point && c3.trigger);
    }

    #[test]
    fn fs_names() {
        use dirscape_core::FsKind;
        assert_eq!(fs_kind_from_typename("apfs"), FsKind::Apfs);
        assert_eq!(fs_kind_from_typename("hfs"), FsKind::HfsPlus);
        assert_eq!(fs_kind_from_typename("smbfs"), FsKind::Network);
        assert_eq!(fs_kind_from_typename("devfs"), FsKind::Other("devfs".into()));
    }

    #[test]
    fn flags_dataless_hidden_compressed_hardlink_symlink() {
        let mut s = file_spec("cloud.pdf");
        s.flags = Some(SF_DATALESS | UF_HIDDEN | UF_COMPRESSED | UF_IMMUTABLE);
        s.file = Some((3, 65536, 1_000_000));
        let c = convert(&parse_bulk(&encode(&s), 1)[0].clone().unwrap());
        let f = c.entry.flags;
        assert!(f.contains(EntryFlags::CLOUD_ONLY | EntryFlags::HIDDEN | EntryFlags::COMPRESSED));
        assert!(f.contains(EntryFlags::READONLY | EntryFlags::HARDLINKED));
        assert_eq!(c.entry.allocated, 0, "dataless files take no space");
        assert_eq!(c.entry.logical, 1_000_000);
        let mut l = file_spec("link");
        l.objtype = Some(VLNK);
        let c = convert(&parse_bulk(&encode(&l), 1)[0].clone().unwrap());
        assert!(c.entry.flags.contains(EntryFlags::SYMLINK) && !c.is_dir);
    }

    #[test]
    fn error_entry_and_missing_attrs() {
        let s = Spec { name: b"locked".to_vec(), error: Some(13), ..Spec::default() };
        let rec = parse_bulk(&encode(&s), 1)[0].clone().unwrap();
        assert_eq!(rec.error, 13);
        assert_eq!(rec.objtype, None);
        let c = convert(&rec);
        assert!(c.entry.flags.contains(EntryFlags::UNREADABLE));
        assert_eq!(c.entry.modified, 0);
    }

    #[test]
    fn invalid_utf8_name_is_lossy() {
        let mut s = file_spec("x");
        s.name = vec![b'a', 0xFF, b'b'];
        let c = convert(&parse_bulk(&encode(&s), 1)[0].clone().unwrap());
        assert!(c.entry.flags.contains(EntryFlags::LOSSY_NAME));
        assert_eq!(c.name, "a\u{FFFD}b");
    }

    #[test]
    fn malformed_buffers_never_panic() {
        let good = encode(&file_spec("file"));
        // Truncated anywhere.
        for cut in 0..good.len() {
            let _ = parse_bulk(&good[..cut], 3);
        }
        // Bad length field.
        let mut b = good.clone();
        b[..4].copy_from_slice(&3u32.to_ne_bytes());
        assert!(parse_bulk(&b, 1)[0].is_err());
        let mut b = good.clone();
        b[..4].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert!(parse_bulk(&b, 1)[0].is_err());
        // Name reference pointing outside the entry.
        let mut b = good.clone();
        let name_at = 24 + 4; // after the error field
        b[name_at..name_at + 4].copy_from_slice(&(-1000i32).to_ne_bytes());
        assert!(parse_bulk(&b, 1)[0].is_err());
        // Unknown attribute bits.
        let mut s = file_spec("q");
        s.junk_common = 0x0800_0000; // FULLPATH: not supported by this parser
        assert!(parse_bulk(&encode(&s), 1)[0].is_err());
        // Random bytes.
        let mut seed = 0x9E37_79B9u32;
        for _ in 0..200 {
            let mut junk = vec![0u8; 256];
            for x in junk.iter_mut() {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *x = seed as u8;
            }
            let _ = parse_bulk(&junk, 8);
        }
        // Count larger than what the buffer holds.
        let r = parse_bulk(&good, 4);
        assert!(r[0].is_ok() && r[1].is_err() && r.len() == 2);
    }

    #[test]
    fn volume_name() {
        let mut b = Vec::new();
        b.extend_from_slice(&20u32.to_ne_bytes());
        b.extend_from_slice(&8i32.to_ne_bytes());
        b.extend_from_slice(&8u32.to_ne_bytes());
        b.extend_from_slice(b"Macinto\0");
        assert_eq!(parse_volume_name(&b).as_deref(), Some("Macinto"));
        assert_eq!(parse_volume_name(&b[..6]), None);
    }
}
