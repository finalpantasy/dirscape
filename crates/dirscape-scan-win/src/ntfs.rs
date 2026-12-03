//! Pure NTFS on-disk structure parsing: FILE records, update-sequence fixups, attributes,
//! data runs, `$STANDARD_INFORMATION`, `$FILE_NAME`, `$DATA`, `$ATTRIBUTE_LIST`,
//! `$REPARSE_POINT`.
//!
//! No I/O and no `unsafe`. Every read goes through bounds-checked helpers: malformed or hostile
//! input yields an `Err`/`None`, never a panic or an out-of-bounds read. The live reader
//! (`mft.rs`) and the synthetic-record tests both drive these functions.
//!
//! Layout references: the NTFS on-disk format as documented by Microsoft
//! (`FILE_RECORD_SEGMENT_HEADER`, `ATTRIBUTE_RECORD_HEADER`, `FILE_NAME`,
//! `STANDARD_INFORMATION`, `ATTRIBUTE_LIST_ENTRY`, `REPARSE_DATA_BUFFER`) and the long-standing
//! open-source descriptions of the same structures.

use std::fmt;

/// Fixups always protect 512-byte strides, whatever the device sector size.
pub const FIXUP_STRIDE: usize = 512;

/// Record header flags.
pub const RECORD_IN_USE: u16 = 0x0001;
pub const RECORD_IS_DIRECTORY: u16 = 0x0002;

/// Attribute type codes.
pub const AT_STANDARD_INFORMATION: u32 = 0x10;
pub const AT_ATTRIBUTE_LIST: u32 = 0x20;
pub const AT_FILE_NAME: u32 = 0x30;
pub const AT_DATA: u32 = 0x80;
#[allow(dead_code)] // on-disk format reference
pub const AT_INDEX_ROOT: u32 = 0x90;
pub const AT_INDEX_ALLOCATION: u32 = 0xA0;
pub const AT_REPARSE_POINT: u32 = 0xC0;
pub const AT_END: u32 = 0xFFFF_FFFF;

/// Attribute header flags.
pub const ATTR_COMPRESSED: u16 = 0x0001;
pub const ATTR_ENCRYPTED: u16 = 0x4000;
pub const ATTR_SPARSE: u16 = 0x8000;

/// `$FILE_NAME` namespaces.
#[allow(dead_code)] // on-disk format reference
pub const NS_POSIX: u8 = 0;
#[allow(dead_code)] // on-disk format reference
pub const NS_WIN32: u8 = 1;
pub const NS_DOS: u8 = 2;
#[allow(dead_code)] // on-disk format reference
pub const NS_WIN32_AND_DOS: u8 = 3;

/// Reparse tags we care about.
pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
pub const IO_REPARSE_TAG_LX_SYMLINK: u32 = 0xA000_001D;

/// Mask of the 48-bit record number inside a file reference.
pub const RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Record number of a file reference.
#[inline]
pub fn ref_record(r: u64) -> u64 {
    r & RECORD_MASK
}
/// Sequence number of a file reference.
#[inline]
pub fn ref_seq(r: u64) -> u16 {
    (r >> 48) as u16
}
/// Build a file reference from a record number and a sequence number.
#[inline]
pub fn make_ref(record: u64, seq: u16) -> u64 {
    (record & RECORD_MASK) | ((seq as u64) << 48)
}

/// Why a record could not be parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordError {
    /// Not a `FILE` record (and not all zero).
    BadSignature,
    /// `BAAD` signature: NTFS marked the record as bad.
    MarkedBad,
    /// Update sequence check failed (torn write or garbage).
    BadFixup,
    /// A structure extends past the end of the buffer or record.
    Truncated,
    /// A field value is impossible.
    Malformed(&'static str),
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecordError::BadSignature => f.write_str("not a FILE record"),
            RecordError::MarkedBad => f.write_str("record marked BAAD"),
            RecordError::BadFixup => f.write_str("update sequence mismatch"),
            RecordError::Truncated => f.write_str("structure truncated"),
            RecordError::Malformed(m) => write!(f, "malformed: {m}"),
        }
    }
}

impl std::error::Error for RecordError {}

// -------------------------------------------------------------------------------------------
// Bounds-checked little-endian readers
// -------------------------------------------------------------------------------------------

#[inline]
pub(crate) fn rd_u8(b: &[u8], off: usize) -> Option<u8> {
    b.get(off).copied()
}
#[inline]
pub(crate) fn rd_u16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}
#[inline]
pub(crate) fn rd_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
#[inline]
pub(crate) fn rd_u64(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off.checked_add(8)?)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_le_bytes(a))
}
#[inline]
pub(crate) fn rd_i64(b: &[u8], off: usize) -> Option<i64> {
    rd_u64(b, off).map(|v| v as i64)
}
#[inline]
pub(crate) fn sub(b: &[u8], off: usize, len: usize) -> Option<&[u8]> {
    b.get(off..off.checked_add(len)?)
}

/// Decode UTF-16LE bytes. Returns the string and whether the conversion was lossy (unpaired
/// surrogates, which NTFS allows in names). An odd trailing byte is ignored and counts as lossy.
pub fn utf16le_to_string(bytes: &[u8]) -> (String, bool) {
    let mut lossy = !bytes.len().is_multiple_of(2);
    let units = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]]));
    let mut s = String::with_capacity(bytes.len() / 2);
    for r in char::decode_utf16(units) {
        match r {
            Ok(c) => s.push(c),
            Err(_) => {
                lossy = true;
                s.push(char::REPLACEMENT_CHARACTER);
            }
        }
    }
    (s, lossy)
}

// -------------------------------------------------------------------------------------------
// Fixups and record header
// -------------------------------------------------------------------------------------------

/// Verify and undo the multi-sector update sequence of a FILE (or INDX) record in place.
///
/// Header: `+4` update sequence array offset (u16), `+6` its size in u16 words (1 + number of
/// 512-byte strides). Word 0 is the check value; the last two bytes of every stride must equal
/// it and are replaced by words 1..n.
pub fn apply_fixups(rec: &mut [u8]) -> Result<(), RecordError> {
    let usa_ofs = rd_u16(rec, 4).ok_or(RecordError::Truncated)? as usize;
    let usa_count = rd_u16(rec, 6).ok_or(RecordError::Truncated)? as usize;
    if usa_count < 2 {
        return Err(RecordError::Malformed("update sequence array too short"));
    }
    let strides = usa_count - 1;
    if strides.checked_mul(FIXUP_STRIDE).is_none_or(|n| n > rec.len()) {
        return Err(RecordError::Truncated);
    }
    if !usa_ofs.is_multiple_of(2) || usa_ofs < 8 {
        return Err(RecordError::Malformed("update sequence array offset"));
    }
    let usa_end = usa_ofs + usa_count * 2;
    if usa_end > FIXUP_STRIDE - 2 || usa_end > rec.len() {
        // The array must sit inside the first stride, before its protected tail.
        return Err(RecordError::Malformed("update sequence array position"));
    }
    // Copy the array first: nothing below may read it after the tails were patched.
    let mut usa = [0u8; 2 * 64];
    if usa_count > 64 {
        return Err(RecordError::Malformed("update sequence array too long"));
    }
    usa[..usa_count * 2].copy_from_slice(&rec[usa_ofs..usa_end]);
    let check = [usa[0], usa[1]];
    for i in 1..usa_count {
        let pos = i * FIXUP_STRIDE - 2;
        if rec[pos..pos + 2] != check {
            return Err(RecordError::BadFixup);
        }
    }
    for i in 1..usa_count {
        let pos = i * FIXUP_STRIDE - 2;
        rec[pos] = usa[i * 2];
        rec[pos + 1] = usa[i * 2 + 1];
    }
    Ok(())
}

/// Parsed `FILE_RECORD_SEGMENT_HEADER`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordHeader {
    pub seq: u16,
    pub link_count: u16,
    pub first_attr: u16,
    pub flags: u16,
    pub bytes_in_use: u32,
    pub bytes_allocated: u32,
    /// Reference to the base record; 0 for a base record.
    pub base_ref: u64,
}


/// Signature check result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signature {
    File,
    Baad,
    /// All four bytes zero: a never-used slot.
    Empty,
    Other,
}

pub fn signature(rec: &[u8]) -> Signature {
    match rec.get(0..4) {
        Some(b"FILE") => Signature::File,
        Some(b"BAAD") => Signature::Baad,
        Some([0, 0, 0, 0]) => Signature::Empty,
        _ => Signature::Other,
    }
}

/// Parse the header of a fixed-up record.
pub fn parse_header(rec: &[u8]) -> Result<RecordHeader, RecordError> {
    let h = RecordHeader {
        seq: rd_u16(rec, 0x10).ok_or(RecordError::Truncated)?,
        link_count: rd_u16(rec, 0x12).ok_or(RecordError::Truncated)?,
        first_attr: rd_u16(rec, 0x14).ok_or(RecordError::Truncated)?,
        flags: rd_u16(rec, 0x16).ok_or(RecordError::Truncated)?,
        bytes_in_use: rd_u32(rec, 0x18).ok_or(RecordError::Truncated)?,
        bytes_allocated: rd_u32(rec, 0x1C).ok_or(RecordError::Truncated)?,
        base_ref: rd_u64(rec, 0x20).ok_or(RecordError::Truncated)?,
    };
    if (h.first_attr as usize) < 0x28 || !h.first_attr.is_multiple_of(8) {
        return Err(RecordError::Malformed("first attribute offset"));
    }
    if (h.bytes_in_use as usize) > rec.len() || h.bytes_in_use < h.first_attr as u32 {
        return Err(RecordError::Malformed("bytes in use"));
    }
    Ok(h)
}

// -------------------------------------------------------------------------------------------
// Attributes
// -------------------------------------------------------------------------------------------

/// Non-resident attribute header fields (`ATTRIBUTE_RECORD_HEADER.Form.Nonresident`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NonResident<'a> {
    pub lowest_vcn: u64,
    pub highest_vcn: u64,
    pub compression_unit: u16,
    /// Allocated size of the whole stream (valid in the first extent only).
    pub allocated: u64,
    /// Logical size (valid in the first extent only).
    pub data_size: u64,
    pub initialized: u64,
    /// Clusters actually allocated, in bytes, for compressed or sparse streams (first extent).
    pub total_allocated: Option<u64>,
    /// Raw mapping pairs.
    pub runs: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttrBody<'a> {
    Resident(&'a [u8]),
    NonResident(NonResident<'a>),
}

/// One attribute record inside a FILE record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attr<'a> {
    pub type_code: u32,
    pub flags: u16,
    pub id: u16,
    /// UTF-16LE name bytes (empty for the unnamed stream).
    pub name: &'a [u8],
    pub body: AttrBody<'a>,
}

impl<'a> Attr<'a> {
    pub fn is_unnamed(&self) -> bool {
        self.name.is_empty()
    }
    pub fn resident_value(&self) -> Option<&'a [u8]> {
        match self.body {
            AttrBody::Resident(v) => Some(v),
            AttrBody::NonResident(_) => None,
        }
    }
}

/// Iterates the attributes of a fixed-up record, from `first_attr` to `bytes_in_use`.
/// Yields `Err` once and stops if an attribute header is inconsistent.
pub struct AttrIter<'a> {
    rec: &'a [u8],
    pos: usize,
    end: usize,
    done: bool,
}

impl<'a> AttrIter<'a> {
    pub fn new(rec: &'a [u8], header: &RecordHeader) -> Self {
        let end = (header.bytes_in_use as usize).min(rec.len());
        AttrIter { rec, pos: header.first_attr as usize, end, done: false }
    }
}

impl<'a> Iterator for AttrIter<'a> {
    type Item = Result<Attr<'a>, RecordError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let r = parse_attr_at(self.rec, self.pos, self.end);
        match r {
            Ok(None) => {
                self.done = true;
                None
            }
            Ok(Some((attr, len))) => {
                self.pos += len;
                Some(Ok(attr))
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

fn parse_attr_at(rec: &[u8], pos: usize, end: usize) -> Result<Option<(Attr<'_>, usize)>, RecordError> {
    let t = match rd_u32(rec, pos) {
        Some(t) if pos + 4 <= end => t,
        // Running off the used area without an end marker: treat as end (records written by
        // some tools omit the marker when the area is exactly full).
        _ => return Ok(None),
    };
    if t == AT_END {
        return Ok(None);
    }
    let len = rd_u32(rec, pos + 4).ok_or(RecordError::Truncated)? as usize;
    if len < 0x18 || !len.is_multiple_of(8) {
        return Err(RecordError::Malformed("attribute length"));
    }
    let a_end = pos.checked_add(len).ok_or(RecordError::Truncated)?;
    if a_end > end {
        return Err(RecordError::Truncated);
    }
    let a = &rec[pos..a_end];
    let non_resident = rd_u8(a, 8).ok_or(RecordError::Truncated)?;
    let name_len = rd_u8(a, 9).ok_or(RecordError::Truncated)? as usize;
    let name_off = rd_u16(a, 0x0A).ok_or(RecordError::Truncated)? as usize;
    let flags = rd_u16(a, 0x0C).ok_or(RecordError::Truncated)?;
    let id = rd_u16(a, 0x0E).ok_or(RecordError::Truncated)?;
    let name: &[u8] = if name_len == 0 {
        &[]
    } else {
        sub(a, name_off, name_len * 2).ok_or(RecordError::Truncated)?
    };
    let body = match non_resident {
        0 => {
            let vlen = rd_u32(a, 0x10).ok_or(RecordError::Truncated)? as usize;
            let voff = rd_u16(a, 0x14).ok_or(RecordError::Truncated)? as usize;
            AttrBody::Resident(sub(a, voff, vlen).ok_or(RecordError::Truncated)?)
        }
        1 => {
            if len < 0x40 {
                return Err(RecordError::Malformed("non-resident header too short"));
            }
            let lowest_vcn = rd_u64(a, 0x10).ok_or(RecordError::Truncated)?;
            let highest_vcn = rd_u64(a, 0x18).ok_or(RecordError::Truncated)?;
            let runs_off = rd_u16(a, 0x20).ok_or(RecordError::Truncated)? as usize;
            let compression_unit = rd_u16(a, 0x22).ok_or(RecordError::Truncated)?;
            let allocated = rd_u64(a, 0x28).ok_or(RecordError::Truncated)?;
            let data_size = rd_u64(a, 0x30).ok_or(RecordError::Truncated)?;
            let initialized = rd_u64(a, 0x38).ok_or(RecordError::Truncated)?;
            if runs_off < 0x40 || runs_off > len {
                return Err(RecordError::Malformed("mapping pairs offset"));
            }
            let total_allocated =
                if flags & (ATTR_COMPRESSED | ATTR_SPARSE) != 0 && runs_off >= 0x48 {
                    rd_u64(a, 0x40)
                } else {
                    None
                };
            AttrBody::NonResident(NonResident {
                lowest_vcn,
                highest_vcn,
                compression_unit,
                allocated,
                data_size,
                initialized,
                total_allocated,
                runs: &a[runs_off..],
            })
        }
        _ => return Err(RecordError::Malformed("non-resident flag")),
    };
    Ok(Some((Attr { type_code: t, flags, id, name, body }, len)))
}

// -------------------------------------------------------------------------------------------
// Data runs (mapping pairs)
// -------------------------------------------------------------------------------------------

/// One run of clusters. `lcn = None` for a sparse (unallocated) run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub vcn: u64,
    pub lcn: Option<u64>,
    pub len: u64,
}

/// Decode mapping pairs starting at `start_vcn` (the attribute's lowest VCN).
///
/// Each pair: header byte (low nibble = size of the length field, high nibble = size of the
/// signed LCN delta, 0 = sparse), length (unsigned LE), delta (signed LE, relative to the
/// previous run's LCN). A zero header byte ends the list.
pub fn decode_runs(bytes: &[u8], start_vcn: u64) -> Result<Vec<Run>, RecordError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut vcn = start_vcn;
    let mut lcn: i64 = 0;
    loop {
        let h = match bytes.get(pos) {
            Some(&h) => h,
            // Running out of bytes without a terminator: the attribute is cut short.
            None => return Err(RecordError::Truncated),
        };
        if h == 0 {
            break;
        }
        let len_size = (h & 0x0F) as usize;
        let off_size = (h >> 4) as usize;
        if len_size == 0 || len_size > 8 || off_size > 8 {
            return Err(RecordError::Malformed("mapping pair header"));
        }
        pos += 1;
        let lb = sub(bytes, pos, len_size).ok_or(RecordError::Truncated)?;
        let mut len: u64 = 0;
        for (i, &b) in lb.iter().enumerate() {
            len |= (b as u64) << (8 * i);
        }
        pos += len_size;
        if len == 0 || len > i64::MAX as u64 {
            return Err(RecordError::Malformed("run length"));
        }
        let run_lcn = if off_size == 0 {
            None
        } else {
            let ob = sub(bytes, pos, off_size).ok_or(RecordError::Truncated)?;
            let mut delta: u64 = 0;
            for (i, &b) in ob.iter().enumerate() {
                delta |= (b as u64) << (8 * i);
            }
            // Sign-extend from off_size bytes.
            let shift = 64 - 8 * off_size as u32;
            let delta = if shift == 0 { delta as i64 } else { ((delta << shift) as i64) >> shift };
            pos += off_size;
            lcn = lcn.checked_add(delta).ok_or(RecordError::Malformed("LCN overflow"))?;
            if lcn < 0 {
                return Err(RecordError::Malformed("negative LCN"));
            }
            Some(lcn as u64)
        };
        out.push(Run { vcn, lcn: run_lcn, len });
        vcn = vcn.checked_add(len).ok_or(RecordError::Malformed("VCN overflow"))?;
        if out.len() > 1 << 20 {
            return Err(RecordError::Malformed("too many runs"));
        }
    }
    Ok(out)
}

// -------------------------------------------------------------------------------------------
// Attribute values
// -------------------------------------------------------------------------------------------

/// `$STANDARD_INFORMATION` (only the fields Dirscape uses). Times are FILETIME.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StdInfo {
    pub created: u64,
    pub modified: u64,
    pub attributes: u32,
}

pub fn parse_std_info(v: &[u8]) -> Option<StdInfo> {
    if v.len() < 0x24 {
        return None;
    }
    Some(StdInfo {
        created: rd_u64(v, 0x00)?,
        modified: rd_u64(v, 0x08)?,
        attributes: rd_u32(v, 0x20)?,
    })
}

/// `$FILE_NAME`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileName {
    pub parent_ref: u64,
    pub namespace: u8,
    pub name: String,
    pub lossy: bool,
    /// Duplicated (often stale) attribute flags.
    pub flags: u32,
}

pub fn parse_file_name(v: &[u8]) -> Option<FileName> {
    let name_len = rd_u8(v, 0x40)? as usize;
    let namespace = rd_u8(v, 0x41)?;
    let raw = sub(v, 0x42, name_len * 2)?;
    if name_len == 0 || namespace > 3 {
        return None;
    }
    let (name, lossy) = utf16le_to_string(raw);
    Some(FileName { parent_ref: rd_u64(v, 0)?, namespace, name, lossy, flags: rd_u32(v, 0x38)? })
}

/// One `ATTRIBUTE_LIST_ENTRY`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttrListEntry {
    pub type_code: u32,
    pub lowest_vcn: u64,
    /// Reference of the record that holds the attribute (record | seq << 48).
    pub segment_ref: u64,
    pub id: u16,
    pub named: bool,
}

/// Parse the value of an `$ATTRIBUTE_LIST`. Stops at the first inconsistent entry and
/// returns what was read before it, plus whether the list was intact.
pub fn parse_attribute_list(v: &[u8]) -> (Vec<AttrListEntry>, bool) {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < v.len() {
        let (Some(t), Some(len)) = (rd_u32(v, pos), rd_u16(v, pos + 4)) else {
            return (out, false);
        };
        let len = len as usize;
        if len < 0x1A || pos + len > v.len() {
            return (out, false);
        }
        let e = &v[pos..pos + len];
        let name_len = rd_u8(e, 6).unwrap_or(0) as usize;
        let name_off = rd_u8(e, 7).unwrap_or(0) as usize;
        if name_len > 0 && sub(e, name_off, name_len * 2).is_none() {
            return (out, false);
        }
        let (Some(vcn), Some(seg), Some(id)) = (rd_u64(e, 8), rd_u64(e, 0x10), rd_u16(e, 0x18))
        else {
            return (out, false);
        };
        out.push(AttrListEntry {
            type_code: t,
            lowest_vcn: vcn,
            segment_ref: seg,
            id,
            named: name_len > 0,
        });
        pos += len;
        if out.len() > 1 << 16 {
            return (out, false);
        }
    }
    (out, true)
}

/// Reparse tag and, for mount points, whether the target is a volume (`\??\Volume{...}`) rather
/// than a directory junction.
pub fn parse_reparse(v: &[u8]) -> Option<(u32, bool)> {
    let tag = rd_u32(v, 0)?;
    if tag != IO_REPARSE_TAG_MOUNT_POINT {
        return Some((tag, false));
    }
    // MountPointReparseBuffer: SubstituteNameOffset, SubstituteNameLength, PrintNameOffset,
    // PrintNameLength (u16 each), then PathBuffer. Offsets are relative to PathBuffer (+16).
    let so = rd_u16(v, 8)? as usize;
    let sl = rd_u16(v, 10)? as usize;
    let Some(raw) = sub(v, 16 + so, sl) else { return Some((tag, false)) };
    let (s, _) = utf16le_to_string(raw);
    let vol = s.len() >= 11 && s[..11].eq_ignore_ascii_case("\\??\\Volume{");
    Some((tag, vol))
}

// -------------------------------------------------------------------------------------------
// Whole-record digest
// -------------------------------------------------------------------------------------------

/// Sizes of a stream's first extent (or of a resident value).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamSize {
    pub logical: u64,
    /// On-disk bytes: 0 for resident data, the clusters actually allocated for
    /// compressed/sparse streams, otherwise the allocated size.
    pub allocated: u64,
    pub flags: u16,
}

fn stream_size(a: &Attr<'_>) -> Option<StreamSize> {
    match a.body {
        AttrBody::Resident(v) => Some(StreamSize { logical: v.len() as u64, allocated: 0, flags: a.flags }),
        AttrBody::NonResident(nr) => {
            if nr.lowest_vcn != 0 {
                return None; // sizes are only valid in the first extent
            }
            Some(StreamSize {
                logical: nr.data_size,
                allocated: nr.total_allocated.unwrap_or(nr.allocated),
                flags: a.flags,
            })
        }
    }
}

/// Everything Dirscape needs from one FILE record, ready to be merged with its extension
/// records (if any) and turned into index entries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileRecord {
    /// Record number (from its position in `$MFT`, which is authoritative).
    pub record_no: u64,
    pub seq: u16,
    pub flags: u16,
    /// Base record reference; 0 for a base record.
    pub base_ref: u64,
    pub std_info: Option<StdInfo>,
    pub names: Vec<FileName>,
    /// Unnamed `$DATA` (first extent).
    pub data: Option<StreamSize>,
    /// Sum of on-disk bytes of named `$DATA` streams (first extents).
    pub named_allocated: u64,
    /// On-disk bytes of directory indexes (`$INDEX_ALLOCATION`).
    pub index_allocated: u64,
    pub reparse_tag: Option<u32>,
    pub volume_mount: bool,
    /// `Some` when the record has an `$ATTRIBUTE_LIST`: the record numbers it references
    /// (resident lists only; `Some(None)` when the list is non-resident and was not read).
    pub attr_list: Option<Option<Vec<u64>>>,
}

impl FileRecord {
    pub fn file_ref(&self) -> u64 {
        make_ref(self.record_no, self.seq)
    }
    pub fn is_directory(&self) -> bool {
        self.flags & RECORD_IS_DIRECTORY != 0
    }
    pub fn is_base(&self) -> bool {
        self.base_ref == 0
    }

    /// Fold an extension record's attributes into this base record.
    pub fn absorb(&mut self, ext: FileRecord) {
        self.names.extend(ext.names);
        if self.data.is_none() {
            self.data = ext.data;
        }
        if self.std_info.is_none() {
            self.std_info = ext.std_info;
        }
        if self.reparse_tag.is_none() {
            self.reparse_tag = ext.reparse_tag;
            self.volume_mount |= ext.volume_mount;
        }
        self.named_allocated = self.named_allocated.saturating_add(ext.named_allocated);
        self.index_allocated = self.index_allocated.saturating_add(ext.index_allocated);
    }

    /// The names to index: all hard links, preferring Win32/POSIX names over DOS 8.3 aliases.
    /// A DOS name is kept only when its link has no other name. Duplicates are dropped.
    pub fn link_names(&self) -> Vec<&FileName> {
        let mut out: Vec<&FileName> = Vec::with_capacity(self.names.len());
        for n in &self.names {
            if n.namespace == NS_DOS {
                let has_long = self
                    .names
                    .iter()
                    .any(|m| m.namespace != NS_DOS && m.parent_ref == n.parent_ref);
                if has_long {
                    continue;
                }
            }
            if out.iter().any(|m| m.parent_ref == n.parent_ref && m.name == n.name) {
                continue;
            }
            out.push(n);
        }
        out
    }
}

/// Outcome of parsing one record slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    /// Free slot (never used, or not in use).
    Unused,
    Record(FileRecord),
}

/// Parse one record slot in place (fixups are applied to `rec`). `record_no` is the slot index.
pub fn parse_record(rec: &mut [u8], record_no: u64) -> Result<Parsed, RecordError> {
    match signature(rec) {
        Signature::File => {}
        Signature::Empty => return Ok(Parsed::Unused),
        Signature::Baad => return Err(RecordError::MarkedBad),
        Signature::Other => return Err(RecordError::BadSignature),
    }
    // Check the in-use flag before the fixups: free records may be torn or stale.
    let flags = rd_u16(rec, 0x16).ok_or(RecordError::Truncated)?;
    if flags & RECORD_IN_USE == 0 {
        return Ok(Parsed::Unused);
    }
    apply_fixups(rec)?;
    let h = parse_header(rec)?;
    let mut r = FileRecord {
        record_no,
        seq: h.seq,
        flags: h.flags,
        base_ref: h.base_ref,
        ..FileRecord::default()
    };
    for a in AttrIter::new(rec, &h) {
        let a = a?;
        match a.type_code {
            AT_STANDARD_INFORMATION => {
                if let Some(v) = a.resident_value() {
                    r.std_info = parse_std_info(v);
                }
            }
            AT_FILE_NAME => {
                if let Some(fname) = a.resident_value().and_then(parse_file_name) {
                    r.names.push(fname);
                }
            }
            AT_DATA => {
                if let Some(s) = stream_size(&a) {
                    if a.is_unnamed() {
                        if r.data.is_none() {
                            r.data = Some(s);
                        }
                    } else {
                        r.named_allocated = r.named_allocated.saturating_add(s.allocated);
                    }
                }
            }
            AT_INDEX_ALLOCATION => {
                if let Some(s) = stream_size(&a) {
                    r.index_allocated = r.index_allocated.saturating_add(s.allocated);
                }
            }
            AT_REPARSE_POINT => {
                if let Some(v) = a.resident_value() {
                    if let Some((tag, vol)) = parse_reparse(v) {
                        r.reparse_tag = Some(tag);
                        r.volume_mount = vol;
                    }
                } else {
                    // Non-resident reparse data is legal but rare; the tag stays unknown.
                    r.reparse_tag.get_or_insert(0);
                }
            }
            AT_ATTRIBUTE_LIST => {
                r.attr_list = Some(a.resident_value().map(|v| {
                    let (entries, _) = parse_attribute_list(v);
                    let mut recs: Vec<u64> = entries
                        .iter()
                        .map(|e| ref_record(e.segment_ref))
                        .filter(|&n| n != record_no)
                        .collect();
                    recs.sort_unstable();
                    recs.dedup();
                    recs
                }));
            }
            _ => {}
        }
    }
    Ok(Parsed::Record(r))
}

/// One `$DATA` extent: `(lowest_vcn, runs, first-extent sizes if this is the first extent)`.
pub type DataExtent<'a> = (u64, Vec<Run>, Option<NonResident<'a>>);

/// The unnamed `$DATA` extents of one record (for reading `$MFT` itself).
pub fn data_extents(rec: &[u8]) -> Result<Vec<DataExtent<'_>>, RecordError> {
    let h = parse_header(rec)?;
    let mut out = Vec::new();
    for a in AttrIter::new(rec, &h) {
        let a = a?;
        if a.type_code != AT_DATA || !a.is_unnamed() {
            continue;
        }
        if let AttrBody::NonResident(nr) = a.body {
            let runs = decode_runs(nr.runs, nr.lowest_vcn)?;
            out.push((nr.lowest_vcn, runs, (nr.lowest_vcn == 0).then_some(nr)));
        }
    }
    Ok(out)
}

/// The `$ATTRIBUTE_LIST` of a fixed-up record: resident value bytes, or the runs and size of a
/// non-resident list.
pub enum AttrListLocation<'a> {
    Resident(&'a [u8]),
    NonResident { runs: Vec<Run>, size: u64 },
}

pub fn attribute_list_location(rec: &[u8]) -> Result<Option<AttrListLocation<'_>>, RecordError> {
    let h = parse_header(rec)?;
    for a in AttrIter::new(rec, &h) {
        let a = a?;
        if a.type_code != AT_ATTRIBUTE_LIST {
            continue;
        }
        return Ok(Some(match a.body {
            AttrBody::Resident(v) => AttrListLocation::Resident(v),
            AttrBody::NonResident(nr) => AttrListLocation::NonResident {
                runs: decode_runs(nr.runs, nr.lowest_vcn)?,
                size: nr.data_size,
            },
        }));
    }
    Ok(None)
}
