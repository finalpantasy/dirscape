//! Tests for the FILE record parser and the MFT pipeline on records built byte by byte.
//! Everything here runs unelevated: the "volume" is a byte vector.

use super::*;
use crate::ntfs::{
    AT_ATTRIBUTE_LIST, AT_DATA, AT_FILE_NAME, AT_INDEX_ALLOCATION, AT_REPARSE_POINT,
    AT_STANDARD_INFORMATION, ATTR_COMPRESSED, ATTR_SPARSE, NS_DOS, NS_POSIX, NS_WIN32,
    RECORD_IN_USE, RECORD_IS_DIRECTORY, make_ref,
};
use dirscape_core::{EntryId, Index, ScanOptions, VolumeId, VolumeInfo};

// -------------------------------------------------------------------------------------------
// Byte-level builders
// -------------------------------------------------------------------------------------------

const RS: usize = 1024;
const CLUSTER: u64 = 4096;

fn align8(n: usize) -> usize {
    n.div_ceil(8) * 8
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

/// A resident attribute.
fn resident(type_code: u32, name: &str, flags: u16, id: u16, value: &[u8]) -> Vec<u8> {
    let name_b = utf16(name);
    let name_off = 0x18;
    let value_off = align8(name_off + name_b.len());
    let len = align8(value_off + value.len());
    let mut a = vec![0u8; len];
    put32(&mut a, 0, type_code);
    put32(&mut a, 4, len as u32);
    a[8] = 0;
    a[9] = (name_b.len() / 2) as u8;
    put16(&mut a, 0x0A, name_off as u16);
    put16(&mut a, 0x0C, flags);
    put16(&mut a, 0x0E, id);
    put32(&mut a, 0x10, value.len() as u32);
    put16(&mut a, 0x14, value_off as u16);
    a[name_off..name_off + name_b.len()].copy_from_slice(&name_b);
    a[value_off..value_off + value.len()].copy_from_slice(value);
    a
}

struct NonRes<'a> {
    type_code: u32,
    name: &'a str,
    flags: u16,
    lowest: u64,
    highest: u64,
    allocated: u64,
    size: u64,
    initialized: u64,
    total_allocated: Option<u64>,
    runs: &'a [u8],
}

fn non_resident(n: &NonRes<'_>) -> Vec<u8> {
    let name_b = utf16(n.name);
    let hdr = if n.total_allocated.is_some() { 0x48 } else { 0x40 };
    let name_off = hdr;
    let runs_off = align8(name_off + name_b.len());
    let len = align8(runs_off + n.runs.len() + 1);
    let mut a = vec![0u8; len];
    put32(&mut a, 0, n.type_code);
    put32(&mut a, 4, len as u32);
    a[8] = 1;
    a[9] = (name_b.len() / 2) as u8;
    put16(&mut a, 0x0A, name_off as u16);
    put16(&mut a, 0x0C, n.flags);
    put64(&mut a, 0x10, n.lowest);
    put64(&mut a, 0x18, n.highest);
    put16(&mut a, 0x20, runs_off as u16);
    put16(&mut a, 0x22, if n.flags & ATTR_COMPRESSED != 0 { 4 } else { 0 });
    put64(&mut a, 0x28, n.allocated);
    put64(&mut a, 0x30, n.size);
    put64(&mut a, 0x38, n.initialized);
    if let Some(t) = n.total_allocated {
        put64(&mut a, 0x40, t);
    }
    a[name_off..name_off + name_b.len()].copy_from_slice(&name_b);
    a[runs_off..runs_off + n.runs.len()].copy_from_slice(n.runs);
    a
}

fn std_info(created: u64, modified: u64, attributes: u32) -> Vec<u8> {
    let mut v = vec![0u8; 0x48];
    put64(&mut v, 0, created);
    put64(&mut v, 8, modified);
    put32(&mut v, 0x20, attributes);
    v
}

fn file_name(parent_ref: u64, name: &str, ns: u8) -> Vec<u8> {
    let n = utf16(name);
    let mut v = vec![0u8; 0x42 + n.len()];
    put64(&mut v, 0, parent_ref);
    v[0x40] = (n.len() / 2) as u8;
    v[0x41] = ns;
    v[0x42..].copy_from_slice(&n);
    v
}

fn attr_list_entry(type_code: u32, lowest_vcn: u64, segment_ref: u64, id: u16) -> Vec<u8> {
    let mut e = vec![0u8; 0x20];
    put32(&mut e, 0, type_code);
    put16(&mut e, 4, 0x20);
    e[6] = 0;
    e[7] = 0x1A;
    put64(&mut e, 8, lowest_vcn);
    put64(&mut e, 0x10, segment_ref);
    put16(&mut e, 0x18, id);
    e
}

/// Encode mapping pairs: `(length, Some(lcn delta) | None for sparse)`.
fn runs(pairs: &[(u64, Option<i64>)]) -> Vec<u8> {
    fn min_bytes_u(v: u64) -> usize {
        (1..=8).find(|&n| n == 8 || v >> (8 * n) == 0).unwrap_or(8)
    }
    fn min_bytes_i(v: i64) -> usize {
        (1..=8)
            .find(|&n| {
                let shift = 64 - 8 * n as u32;
                n == 8 || ((v << shift) >> shift) == v
            })
            .unwrap_or(8)
    }
    let mut out = Vec::new();
    for &(len, delta) in pairs {
        let ls = min_bytes_u(len);
        let ds = delta.map(min_bytes_i).unwrap_or(0);
        out.push((ds << 4 | ls) as u8);
        out.extend_from_slice(&len.to_le_bytes()[..ls]);
        if let Some(d) = delta {
            out.extend_from_slice(&d.to_le_bytes()[..ds]);
        }
    }
    out.push(0);
    out
}

/// A complete FILE record of `RS` bytes with fixups applied for writing to disk.
fn record(record_no: u32, seq: u16, flags: u16, base_ref: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
    let mut r = vec![0u8; RS];
    r[0..4].copy_from_slice(b"FILE");
    let usa_ofs = 0x30usize;
    let usa_count = 1 + RS / 512;
    put16(&mut r, 4, usa_ofs as u16);
    put16(&mut r, 6, usa_count as u16);
    put16(&mut r, 0x10, seq);
    put16(&mut r, 0x12, 1);
    let first = align8(usa_ofs + usa_count * 2);
    put16(&mut r, 0x14, first as u16);
    put16(&mut r, 0x16, flags);
    put32(&mut r, 0x1C, RS as u32);
    put64(&mut r, 0x20, base_ref);
    put32(&mut r, 0x2C, record_no);
    let mut pos = first;
    for a in attrs {
        assert!(pos + a.len() + 8 <= RS, "test record overflows");
        r[pos..pos + a.len()].copy_from_slice(a);
        pos += a.len();
    }
    put32(&mut r, pos, 0xFFFF_FFFF);
    pos += 8;
    put32(&mut r, 0x18, pos as u32);
    // Protect: save each stride tail into the USA and stamp the check value there.
    let check: u16 = 0x0A0B ^ seq;
    put16(&mut r, usa_ofs, check);
    for i in 1..usa_count {
        let tail = i * 512 - 2;
        let saved = u16::from_le_bytes([r[tail], r[tail + 1]]);
        put16(&mut r, usa_ofs + 2 * i, saved);
        put16(&mut r, tail, check);
    }
    r
}

fn si() -> Vec<u8> {
    resident(AT_STANDARD_INFORMATION, "", 0, 0, &std_info(132_000_000_000_000_000, 133_000_000_000_000_000, 0x20))
}

fn fname(parent: u64, name: &str, ns: u8) -> Vec<u8> {
    resident(AT_FILE_NAME, "", 0, 1, &file_name(parent, name, ns))
}

fn root_ref() -> u64 {
    make_ref(ROOT_RECORD, 5)
}

fn parsed(mut rec: Vec<u8>, no: u64) -> FileRecord {
    match ntfs::parse_record(&mut rec, no) {
        Ok(Parsed::Record(r)) => r,
        other => panic!("record {no}: {other:?}"),
    }
}

/// Deterministic pseudo-random numbers (no dependency).
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

// -------------------------------------------------------------------------------------------
// Record parser
// -------------------------------------------------------------------------------------------

#[test]
fn fixups_restore_stride_tails() {
    // A long name puts real data across the first stride tail (bytes 510..512).
    let long = "n".repeat(200);
    let rec = record(40, 3, RECORD_IN_USE, 0, &[si(), fname(root_ref(), &long, NS_WIN32)]);
    let r = parsed(rec.clone(), 40);
    assert_eq!(r.names.len(), 1);
    assert_eq!(r.names[0].name, long);
    assert_eq!(r.seq, 3);

    // A torn write: one tail does not carry the check value.
    let mut torn = rec.clone();
    torn[1022] ^= 0xFF;
    assert_eq!(ntfs::parse_record(&mut torn, 40), Err(RecordError::BadFixup));

    // Free records are reported as unused without touching fixups.
    let mut free = rec;
    put16(&mut free, 0x16, 0);
    assert_eq!(ntfs::parse_record(&mut free, 40), Ok(Parsed::Unused));
    let mut zero = vec![0u8; RS];
    assert_eq!(ntfs::parse_record(&mut zero, 41), Ok(Parsed::Unused));
    let mut baad = vec![0u8; RS];
    baad[0..4].copy_from_slice(b"BAAD");
    assert_eq!(ntfs::parse_record(&mut baad, 42), Err(RecordError::MarkedBad));
}

#[test]
fn resident_and_non_resident_data() {
    let small = resident(AT_DATA, "", 0, 2, b"hello world");
    let r = parsed(record(40, 1, RECORD_IN_USE, 0, &[si(), fname(root_ref(), "a.txt", NS_WIN32), small]), 40);
    let e = record_entry(&r);
    assert_eq!((e.logical, e.allocated), (11, 0), "resident data takes no clusters");
    assert_eq!(e.created, filetime_to_micros(132_000_000_000_000_000));

    let rl = runs(&[(3, Some(1000)), (2, Some(-500))]);
    let big = non_resident(&NonRes {
        type_code: AT_DATA,
        name: "",
        flags: 0,
        lowest: 0,
        highest: 4,
        allocated: 5 * CLUSTER,
        size: 5 * CLUSTER - 100,
        initialized: 5 * CLUSTER - 100,
        total_allocated: None,
        runs: &rl,
    });
    let ads = non_resident(&NonRes {
        type_code: AT_DATA,
        name: "Zone.Identifier",
        flags: 0,
        lowest: 0,
        highest: 0,
        allocated: CLUSTER,
        size: 26,
        initialized: 26,
        total_allocated: None,
        runs: &runs(&[(1, Some(77))]),
    });
    let r = parsed(record(41, 1, RECORD_IN_USE, 0, &[si(), fname(root_ref(), "b.bin", NS_WIN32), big, ads]), 41);
    let e = record_entry(&r);
    assert_eq!(e.logical, 5 * CLUSTER - 100);
    assert_eq!(e.allocated, 5 * CLUSTER + CLUSTER, "named streams count on disk");

    // Sparse: allocated is the total actually allocated, not the stream length.
    let sparse = non_resident(&NonRes {
        type_code: AT_DATA,
        name: "",
        flags: ATTR_SPARSE,
        lowest: 0,
        highest: 99,
        allocated: 100 * CLUSTER,
        size: 100 * CLUSTER,
        initialized: 100 * CLUSTER,
        total_allocated: Some(2 * CLUSTER),
        runs: &runs(&[(1, Some(50)), (98, None), (1, Some(10))]),
    });
    let r = parsed(record(42, 1, RECORD_IN_USE, 0, &[si(), fname(root_ref(), "s.vhd", NS_WIN32), sparse]), 42);
    let e = record_entry(&r);
    assert_eq!((e.logical, e.allocated), (100 * CLUSTER, 2 * CLUSTER));
    assert!(e.flags.contains(EntryFlags::SPARSE));

    let comp = non_resident(&NonRes {
        type_code: AT_DATA,
        name: "",
        flags: ATTR_COMPRESSED,
        lowest: 0,
        highest: 15,
        allocated: 16 * CLUSTER,
        size: 60_000,
        initialized: 60_000,
        total_allocated: Some(5 * CLUSTER),
        runs: &runs(&[(5, Some(300)), (11, None)]),
    });
    let r = parsed(record(43, 1, RECORD_IN_USE, 0, &[si(), fname(root_ref(), "c.log", NS_WIN32), comp]), 43);
    let e = record_entry(&r);
    assert_eq!((e.logical, e.allocated), (60_000, 5 * CLUSTER));
    assert!(e.flags.contains(EntryFlags::COMPRESSED));
}

#[test]
fn directories_reparse_points_and_names() {
    let idx = non_resident(&NonRes {
        type_code: AT_INDEX_ALLOCATION,
        name: "$I30",
        flags: 0,
        lowest: 0,
        highest: 1,
        allocated: 2 * CLUSTER,
        size: 2 * CLUSTER,
        initialized: 2 * CLUSTER,
        total_allocated: None,
        runs: &runs(&[(2, Some(900))]),
    });
    // Directory with a long name and its DOS alias: only the long name is indexed.
    let r = parsed(
        record(
            50,
            2,
            RECORD_IN_USE | RECORD_IS_DIRECTORY,
            0,
            &[si(), fname(root_ref(), "PROGRA~1", NS_DOS), fname(root_ref(), "Program Files", NS_WIN32), idx],
        ),
        50,
    );
    let mut items = Vec::new();
    record_items(&r, &mut items);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "Program Files");
    assert!(items[0].entry.is_dir());
    assert_eq!(items[0].entry.allocated, 2 * CLUSTER, "directory index counts on disk");
    assert_eq!(items[0].entry.file_id, FileId::new(make_ref(50, 2), 0));

    // Hard links in two directories, plus a POSIX name: every link is indexed.
    let r = parsed(
        record(
            51,
            1,
            RECORD_IN_USE,
            0,
            &[
                si(),
                fname(make_ref(50, 2), "tool.exe", NS_WIN32),
                fname(root_ref(), "tool-link.exe", NS_POSIX),
                resident(AT_DATA, "", 0, 3, b"MZ"),
            ],
        ),
        51,
    );
    let mut items = Vec::new();
    record_items(&r, &mut items);
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i.entry.nlink == 2 && i.entry.flags.contains(EntryFlags::HARDLINKED)));
    assert_eq!(items[0].entry.file_id, items[1].entry.file_id);

    // A DOS-only name (no long name for that parent) is kept.
    let r = parsed(record(52, 1, RECORD_IN_USE, 0, &[si(), fname(root_ref(), "OLD~1.TXT", NS_DOS)]), 52);
    let mut items = Vec::new();
    record_items(&r, &mut items);
    assert_eq!(items.len(), 1);

    // Junction to a volume: a leaf flagged MOUNT_POINT.
    let target = utf16("\\??\\Volume{01234567-89ab-cdef-0123-456789abcdef}\\");
    let mut rp = vec![0u8; 16 + target.len() + 4];
    put32(&mut rp, 0, ntfs::IO_REPARSE_TAG_MOUNT_POINT);
    let data_len = (rp.len() - 8) as u16;
    put16(&mut rp, 4, data_len);
    put16(&mut rp, 8, 0);
    put16(&mut rp, 10, target.len() as u16);
    put16(&mut rp, 12, target.len() as u16 + 2);
    put16(&mut rp, 14, 0);
    rp[16..16 + target.len()].copy_from_slice(&target);
    let r = parsed(
        record(
            53,
            1,
            RECORD_IN_USE | RECORD_IS_DIRECTORY,
            0,
            &[si(), fname(root_ref(), "mnt", NS_WIN32), resident(AT_REPARSE_POINT, "", 0, 4, &rp)],
        ),
        53,
    );
    let e = record_entry(&r);
    assert!(e.flags.contains(EntryFlags::MOUNT_POINT));
    assert!(e.flags.intersects(EntryFlags::REPARSE_POINT | EntryFlags::SYMLINK));
}

#[test]
fn attribute_list_extensions_are_merged_and_checked() {
    let base_no = 60u64;
    let ext_no = 61u64;
    let base_ref = make_ref(base_no, 7);
    let list: Vec<u8> = [
        attr_list_entry(AT_STANDARD_INFORMATION, 0, base_ref, 0),
        attr_list_entry(AT_FILE_NAME, 0, base_ref, 1),
        attr_list_entry(AT_DATA, 0, make_ref(ext_no, 1), 0),
    ]
    .concat();
    let base = parsed(
        record(
            base_no as u32,
            7,
            RECORD_IN_USE,
            0,
            &[si(), resident(AT_ATTRIBUTE_LIST, "", 0, 5, &list), fname(root_ref(), "frag.db", NS_WIN32)],
        ),
        base_no,
    );
    assert_eq!(base.attr_list, Some(Some(vec![ext_no])));
    let data = non_resident(&NonRes {
        type_code: AT_DATA,
        name: "",
        flags: 0,
        lowest: 0,
        highest: 9,
        allocated: 10 * CLUSTER,
        size: 39_000,
        initialized: 39_000,
        total_allocated: None,
        runs: &runs(&[(10, Some(4000))]),
    });
    let ext = parsed(record(ext_no as u32, 1, RECORD_IN_USE, base_ref, &[data]), ext_no);
    assert!(!ext.is_base());

    // Extension arrives first, root and base later: order must not matter.
    let mut asm = Assembler::new();
    let mut out = Vec::new();
    asm.push(ext.clone(), &mut out);
    asm.push(base.clone(), &mut out);
    assert!(out.is_empty(), "records with an attribute list wait for their extensions");
    // A stale extension (old sequence number) and one not in the list are dropped.
    let mut stale = ext.clone();
    stale.base_ref = make_ref(base_no, 6);
    stale.record_no = 62;
    asm.push(stale, &mut out);
    let mut stranger = ext.clone();
    stranger.record_no = 63;
    asm.push(stranger, &mut out);
    let (_, merged, dropped) = asm.finish(&mut out);
    assert_eq!((merged, dropped), (1, 2));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].name, "frag.db");
    assert_eq!(out[0].entry.logical, 39_000);
    assert_eq!(out[0].entry.allocated, 10 * CLUSTER);
}

#[test]
fn data_runs_decode() {
    let b = [0x21, 0x18, 0x34, 0x56, 0x00];
    assert_eq!(ntfs::decode_runs(&b, 0).unwrap(), vec![Run { vcn: 0, lcn: Some(0x5634), len: 0x18 }]);
    let enc = runs(&[(4, Some(100)), (6, None), (2, Some(-60)), (1, Some(0x1_0000_0000))]);
    let d = ntfs::decode_runs(&enc, 10).unwrap();
    assert_eq!(
        d,
        vec![
            Run { vcn: 10, lcn: Some(100), len: 4 },
            Run { vcn: 14, lcn: None, len: 6 },
            Run { vcn: 20, lcn: Some(40), len: 2 },
            Run { vcn: 22, lcn: Some(40 + 0x1_0000_0000), len: 1 },
        ]
    );
    // Negative absolute LCN, zero length, oversize fields, missing terminator.
    assert!(ntfs::decode_runs(&runs(&[(1, Some(-5))]), 0).is_err());
    assert!(ntfs::decode_runs(&[0x11, 0x00, 0x05, 0x00], 0).is_err());
    assert!(ntfs::decode_runs(&[0x19, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0], 0).is_err());
    assert!(ntfs::decode_runs(&[0x11, 0x01], 0).is_err());
    assert!(ntfs::decode_runs(&[], 0).is_err());
    // VCN overflow.
    let mut ov = vec![0x08];
    ov.extend_from_slice(&(i64::MAX as u64).to_le_bytes());
    ov.push(0x08);
    ov.extend_from_slice(&(i64::MAX as u64).to_le_bytes());
    ov.push(0);
    assert!(ntfs::decode_runs(&ov, u64::MAX - 5).is_err());
}

// -------------------------------------------------------------------------------------------
// Fuzz-style robustness: malformed input must never panic or read out of bounds
// -------------------------------------------------------------------------------------------

fn sample_records() -> Vec<Vec<u8>> {
    let list: Vec<u8> = [attr_list_entry(AT_DATA, 0, make_ref(61, 1), 0)].concat();
    vec![
        record(40, 1, RECORD_IN_USE, 0, &[si(), fname(root_ref(), "a.txt", NS_WIN32), resident(AT_DATA, "", 0, 2, b"abc")]),
        record(
            41,
            1,
            RECORD_IN_USE,
            0,
            &[
                si(),
                fname(root_ref(), "B~1", NS_DOS),
                fname(root_ref(), "big file.bin", NS_WIN32),
                non_resident(&NonRes {
                    type_code: AT_DATA,
                    name: "",
                    flags: ATTR_SPARSE,
                    lowest: 0,
                    highest: 9,
                    allocated: 10 * CLUSTER,
                    size: 10 * CLUSTER,
                    initialized: 10 * CLUSTER,
                    total_allocated: Some(CLUSTER),
                    runs: &runs(&[(1, Some(9)), (9, None)]),
                }),
            ],
        ),
        record(60, 2, RECORD_IN_USE, 0, &[si(), resident(AT_ATTRIBUTE_LIST, "", 0, 5, &list), fname(root_ref(), "f", NS_WIN32)]),
    ]
}

#[test]
fn fuzz_every_byte_of_records() {
    for (k, rec) in sample_records().into_iter().enumerate() {
        // Every byte set to edge values.
        for pos in 0..rec.len() {
            for v in [0x00u8, 0xFF, 0x7F, 0x80, rec[pos] ^ 0x01] {
                let mut r = rec.clone();
                r[pos] = v;
                let _ = ntfs::parse_record(&mut r, 40 + k as u64);
                let _ = ntfs::data_extents(&r);
                let _ = ntfs::attribute_list_location(&r);
            }
        }
        // Every truncation.
        for cut in 0..rec.len() {
            let mut r = rec[..cut].to_vec();
            let _ = ntfs::parse_record(&mut r, 1);
        }
    }
}

#[test]
fn fuzz_random_corruption_and_values() {
    let recs = sample_records();
    let mut rng = Lcg(0x5eed);
    for i in 0..20_000 {
        let mut r = recs[i % recs.len()].clone();
        let n = 1 + rng.next() % 8;
        for _ in 0..n {
            let p = (rng.next() as usize) % r.len();
            r[p] = rng.next() as u8;
        }
        if let Ok(Parsed::Record(fr)) = ntfs::parse_record(&mut r, 99) {
            let mut items = Vec::new();
            record_items(&fr, &mut items);
            let _ = record_entry(&fr);
        }
    }
    // Value parsers on random byte strings of every short length.
    for len in 0..160 {
        for _ in 0..50 {
            let v: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            let _ = ntfs::parse_attribute_list(&v);
            let _ = ntfs::decode_runs(&v, rng.next());
            let _ = ntfs::parse_file_name(&v);
            let _ = ntfs::parse_std_info(&v);
            let _ = ntfs::parse_reparse(&v);
            let _ = ntfs::utf16le_to_string(&v);
        }
    }
}

// -------------------------------------------------------------------------------------------
// MFT layout and the full pipeline on an in-memory volume
// -------------------------------------------------------------------------------------------

struct MemDisk(Vec<u8>);

impl BlockRead for MemDisk {
    fn read_block(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let s = usize::try_from(off).map_err(|_| io::Error::other("offset"))?;
        let e = s.checked_add(buf.len()).ok_or_else(|| io::Error::other("range"))?;
        let src = self.0.get(s..e).ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "past end"))?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

/// Build a volume whose `$MFT` (records `0..n`) is split over two fragments:
/// MFT clusters 0..a at LCN `lcn1`, the rest at LCN `lcn2`.
fn volume_with(records: &[(u64, Vec<u8>)], n: u64) -> (MemDisk, u64) {
    let per_cluster = CLUSTER / RS as u64;
    let clusters = n.div_ceil(per_cluster);
    let a = clusters / 2;
    let (lcn1, lcn2) = (16u64, 64u64);
    let mut disk = vec![0u8; ((lcn2 + clusters + 4) * CLUSTER) as usize];
    let place = |rec_no: u64| -> u64 {
        let vcn = rec_no / per_cluster;
        let lcn = if vcn < a { lcn1 + vcn } else { lcn2 + (vcn - a) };
        lcn * CLUSTER + (rec_no % per_cluster) * RS as u64
    };
    let pairs = if a == 0 {
        vec![(clusters, Some(lcn2 as i64))]
    } else {
        vec![(a, Some(lcn1 as i64)), (clusters - a, Some(lcn2 as i64 - lcn1 as i64))]
    };
    let rl = runs(&pairs);
    let mft_data = non_resident(&NonRes {
        type_code: AT_DATA,
        name: "",
        flags: 0,
        lowest: 0,
        highest: clusters - 1,
        allocated: clusters * CLUSTER,
        size: n * RS as u64,
        initialized: n * RS as u64,
        total_allocated: None,
        runs: &rl,
    });
    let rec0 = record(0, 1, RECORD_IN_USE, 0, &[si(), fname(root_ref(), "$MFT", NS_WIN32), mft_data]);
    let mut all = vec![(0u64, rec0)];
    all.extend(records.iter().cloned());
    for (no, r) in all {
        let at = place(no) as usize;
        disk[at..at + RS].copy_from_slice(&r);
    }
    let start = if a == 0 { lcn2 } else { lcn1 };
    (MemDisk(disk), start)
}

fn tree_records() -> (Vec<(u64, Vec<u8>)>, u64) {
    let dir = RECORD_IN_USE | RECORD_IS_DIRECTORY;
    let mut recs = vec![
        (ROOT_RECORD, record(5, 5, dir, 0, &[si(), fname(root_ref(), ".", NS_WIN32)])),
        (16, record(16, 1, dir, 0, &[si(), fname(root_ref(), "Users", NS_WIN32)])),
        (17, record(17, 1, dir, 0, &[si(), fname(make_ref(16, 1), "Public", NS_WIN32)])),
        (
            18,
            record(
                18,
                1,
                RECORD_IN_USE,
                0,
                &[si(), fname(make_ref(17, 1), "notes.txt", NS_WIN32), resident(AT_DATA, "", 0, 2, &[b'x'; 300])],
            ),
        ),
        (
            19,
            record(
                19,
                1,
                RECORD_IN_USE,
                0,
                &[
                    si(),
                    fname(make_ref(16, 1), "BIG~1.ISO", NS_DOS),
                    fname(make_ref(16, 1), "big.iso", NS_WIN32),
                    fname(root_ref(), "big-link.iso", NS_WIN32),
                    non_resident(&NonRes {
                        type_code: AT_DATA,
                        name: "",
                        flags: 0,
                        lowest: 0,
                        highest: 99,
                        allocated: 100 * CLUSTER,
                        size: 100 * CLUSTER - 1,
                        initialized: 100 * CLUSTER - 1,
                        total_allocated: None,
                        runs: &runs(&[(100, Some(5000))]),
                    }),
                ],
            ),
        ),
    ];
    // A file whose $DATA lives in an extension record.
    let base_ref = make_ref(20, 3);
    let list = [attr_list_entry(AT_FILE_NAME, 0, base_ref, 1), attr_list_entry(AT_DATA, 0, make_ref(70, 1), 0)].concat();
    recs.push((
        20,
        record(20, 3, RECORD_IN_USE, 0, &[si(), resident(AT_ATTRIBUTE_LIST, "", 0, 5, &list), fname(root_ref(), "frag.vhdx", NS_WIN32)]),
    ));
    recs.push((
        70,
        record(
            70,
            1,
            RECORD_IN_USE,
            base_ref,
            &[non_resident(&NonRes {
                type_code: AT_DATA,
                name: "",
                flags: 0,
                lowest: 0,
                highest: 1,
                allocated: 2 * CLUSTER,
                size: 5000,
                initialized: 5000,
                total_allocated: None,
                runs: &runs(&[(2, Some(7000))]),
            })],
        ),
    ));
    // Many plain files to span several chunks.
    for i in 0..60u64 {
        let no = 100 + i;
        recs.push((
            no,
            record(
                no as u32,
                1,
                RECORD_IN_USE,
                0,
                &[si(), fname(make_ref(17, 1), &format!("f{i:02}.dat"), NS_WIN32), resident(AT_DATA, "", 0, 2, &vec![1u8; i as usize])],
            ),
        ));
    }
    (recs, 176)
}

fn info() -> VolumeInfo {
    VolumeInfo::simple(VolumeId(1), "c", Path::new(r"C:\"))
}

fn ingest_tree(opts: ScanOptions, chunk: u64) -> (Index, ScanReport) {
    let (recs, n) = tree_records();
    let (disk, start) = volume_with(&recs, n);
    let rec0 = read_record_at(&disk, start * CLUSTER, RS).unwrap();
    let layout = mft_layout(&disk, rec0, CLUSTER, RS as u64, start).unwrap();
    assert_eq!(layout.records, n);
    let mut b = IndexBuilder::new(info());
    let mut ctx = ScanContext::new();
    ctx.options = opts;
    let rep = ingest(&disk, &layout, chunk, Path::new(r"C:\"), &mut b, &ctx, Instant::now()).unwrap();
    (b.finish().unwrap(), rep)
}

#[test]
fn layout_follows_fragmented_runs() {
    let (recs, n) = tree_records();
    let (disk, start) = volume_with(&recs, n);
    let rec0 = read_record_at(&disk, start * CLUSTER, RS).unwrap();
    let layout = mft_layout(&disk, rec0.clone(), CLUSTER, RS as u64, start).unwrap();
    assert_eq!(layout.runs.len(), 2);
    // Record 19 read through the layout is byte-identical to what was placed.
    let mut buf = vec![0u8; RS];
    read_mft_range(&disk, &layout, 19 * RS as u64, &mut buf).unwrap();
    assert_eq!(buf, recs.iter().find(|(no, _)| *no == 19).unwrap().1);
    // The boot sector's MFT LCN must match the first run.
    assert!(mft_layout(&disk, rec0.clone(), CLUSTER, RS as u64, start + 1).is_err());
    assert!(mft_layout(&disk, rec0.clone(), 0, RS as u64, start).is_err());
    // Corrupt record 0 anywhere: an error or a layout, never a panic.
    let mut rng = Lcg(7);
    for _ in 0..3000 {
        let mut r = rec0.clone();
        for _ in 0..1 + rng.next() % 4 {
            let p = (rng.next() as usize) % r.len();
            r[p] = rng.next() as u8;
        }
        if let Ok(l) = mft_layout(&disk, r, CLUSTER, RS as u64, start) {
            let mut b = vec![0u8; RS];
            let _ = read_mft_range(&disk, &l, (rng.next() % 200) * RS as u64, &mut b);
            let _ = l.disk_offset(rng.next());
        }
    }
}

#[test]
fn records_to_index_end_to_end() {
    // Chunks of 8 KiB: many chunks, double buffering and cross-chunk extension records.
    for chunk in [8 * 1024u64, 1 << 20] {
        let (idx, rep) = ingest_tree(ScanOptions::default(), chunk);
        assert_eq!(rep.scanner, ScannerKind::WindowsMft);
        assert_eq!(rep.skipped, 0, "{:?}", rep.issues);
        let root = Path::new(r"C:\");
        let notes = idx.lookup(&root.join(r"Users\Public\notes.txt")).expect("notes.txt");
        assert_eq!(idx.entry(notes).unwrap().logical, 300);
        let big = idx.entry(idx.lookup(&root.join(r"Users\big.iso")).unwrap()).unwrap();
        assert_eq!((big.logical, big.allocated), (100 * CLUSTER - 1, 100 * CLUSTER));
        assert!(idx.lookup(&root.join(r"Users\BIG~1.ISO")).is_none(), "DOS alias not indexed");
        let link = idx.entry(idx.lookup(&root.join("big-link.iso")).unwrap()).unwrap();
        assert_eq!(link.file_id, big.file_id);
        let frag = idx.entry(idx.lookup(&root.join("frag.vhdx")).unwrap()).unwrap();
        assert_eq!((frag.logical, frag.allocated), (5000, 2 * CLUSTER));
        assert_eq!(idx.child_count(idx.lookup(&root.join(r"Users\Public")).unwrap()), 61);
        // System files (record 0 = $MFT) sit under the root, hidden.
        let mft = idx.entry(idx.lookup(&root.join("$MFT")).unwrap()).unwrap();
        assert!(mft.flags.contains(EntryFlags::SYSTEM));
        let t = idx.totals(EntryId::ROOT).unwrap();
        assert_eq!(t.dirs, 2);
    }
}

#[test]
fn filters_apply_to_mft_items() {
    let root = Path::new(r"C:\");
    let opts = ScanOptions { exclude: vec![root.join(r"Users\Public")], ..ScanOptions::default() };
    let (idx, _) = ingest_tree(opts, 8 * 1024);
    assert!(idx.lookup(&root.join(r"Users\Public")).is_none());
    assert!(idx.lookup(&root.join(r"Users\big.iso")).is_some());
    let (idx, _) = ingest_tree(ScanOptions { max_depth: Some(0), ..ScanOptions::default() }, 8 * 1024);
    assert!(idx.lookup(&root.join("Users")).is_some());
    assert!(idx.lookup(&root.join(r"Users\big.iso")).is_none());
}

#[test]
fn corrupt_volume_never_panics() {
    let (recs, n) = tree_records();
    let (disk, start) = volume_with(&recs, n);
    let rec0 = read_record_at(&disk, start * CLUSTER, RS).unwrap();
    let layout = mft_layout(&disk, rec0, CLUSTER, RS as u64, start).unwrap();
    let mut rng = Lcg(42);
    for round in 0..40 {
        let mut d = disk.0.clone();
        // Corrupt bytes inside the MFT areas.
        for _ in 0..200 {
            let rec = rng.next() % n;
            let at = layout.disk_offset(rec * RS as u64).unwrap() as usize + (rng.next() as usize % RS);
            d[at] = rng.next() as u8;
        }
        let disk2 = MemDisk(d);
        let mut b = IndexBuilder::new(info());
        let ctx = ScanContext::new();
        if let Ok(rep) = ingest(&disk2, &layout, 8 * 1024, Path::new(r"C:\"), &mut b, &ctx, Instant::now()) {
            let _ = b.finish();
            let _ = rep;
        }
        let _ = round;
    }
    // A layout pointing past the end of the disk: read errors are reported, not fatal panics.
    let mut far = layout.clone();
    far.runs[1].lcn = Some(1 << 30);
    let mut b = IndexBuilder::new(info());
    let rep = ingest(&disk, &far, 8 * 1024, Path::new(r"C:\"), &mut b, &ScanContext::new(), Instant::now());
    if let Ok(rep) = rep {
        assert!(rep.skipped > 0);
    }
}

#[test]
fn cancel_stops_ingest() {
    let (recs, n) = tree_records();
    let (disk, start) = volume_with(&recs, n);
    let rec0 = read_record_at(&disk, start * CLUSTER, RS).unwrap();
    let layout = mft_layout(&disk, rec0, CLUSTER, RS as u64, start).unwrap();
    let mut b = IndexBuilder::new(info());
    let ctx = ScanContext::new();
    ctx.cancel.cancel();
    let r = ingest(&disk, &layout, 8 * 1024, Path::new(r"C:\"), &mut b, &ctx, Instant::now());
    assert!(matches!(r, Err(MftFail::Cancelled)));
}

/// Scans the real system volume. Needs an elevated prompt:
/// `cargo test -p dirscape-scan-win -- --ignored --nocapture real_volume`.
#[test]
#[ignore]
fn real_volume_mft_scan() {
    if !volume::is_elevated() {
        eprintln!("real_volume_mft_scan: not elevated, skipped");
        return;
    }
    let root = std::env::var_os("DIRSCAPE_TEST_VOLUME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\"));
    let info = VolumeInfo::simple(VolumeId(1), "c", &root);
    let mut b = IndexBuilder::new(info);
    let t = Instant::now();
    let rep = MftScanner::new().scan(&root, &mut b, &ScanContext::new()).expect("MFT scan");
    let scanned = t.elapsed();
    let idx = b.finish().expect("finish");
    let tot = idx.totals(EntryId::ROOT).unwrap();
    eprintln!(
        "{}: {} entries ({} files, {} dirs, {} bytes) via {:?} in {:?} (+{:?} finish), {} skipped",
        root.display(),
        rep.entries,
        tot.files,
        tot.dirs,
        tot.logical,
        rep.scanner,
        scanned,
        t.elapsed() - scanned,
        rep.skipped
    );
    assert!(rep.entries > 1000);
}
