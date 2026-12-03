//! Pure decoders for the byte streams `read(2)` returns from inotify and fanotify descriptors.
//! Native endianness (the kernel writes host structs). Malformed input never panics: decoding
//! stops at the first record that does not fit.

// ----- inotify ----------------------------------------------------------------------------------

pub(crate) const IN_MODIFY: u32 = 0x0000_0002;
pub(crate) const IN_ATTRIB: u32 = 0x0000_0004;
pub(crate) const IN_CLOSE_WRITE: u32 = 0x0000_0008;
pub(crate) const IN_MOVED_FROM: u32 = 0x0000_0040;
pub(crate) const IN_MOVED_TO: u32 = 0x0000_0080;
pub(crate) const IN_CREATE: u32 = 0x0000_0100;
pub(crate) const IN_DELETE: u32 = 0x0000_0200;
pub(crate) const IN_DELETE_SELF: u32 = 0x0000_0400;
pub(crate) const IN_MOVE_SELF: u32 = 0x0000_0800;
pub(crate) const IN_UNMOUNT: u32 = 0x0000_2000;
pub(crate) const IN_Q_OVERFLOW: u32 = 0x0000_4000;
pub(crate) const IN_IGNORED: u32 = 0x0000_8000;
pub(crate) const IN_ONLYDIR: u32 = 0x0100_0000;
pub(crate) const IN_DONT_FOLLOW: u32 = 0x0200_0000;
pub(crate) const IN_EXCL_UNLINK: u32 = 0x0400_0000;
#[allow(dead_code)] // inotify ABI value; directories are recognized by stat
pub(crate) const IN_ISDIR: u32 = 0x4000_0000;

/// Size of `struct inotify_event` without the name.
const INOTIFY_HDR: usize = 16;

/// One `struct inotify_event`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InotifyEvent {
    pub wd: i32,
    pub mask: u32,
    pub cookie: u32,
    /// Name relative to the watched directory, NUL padding stripped. Empty for events on the
    /// watched directory itself.
    pub name: Vec<u8>,
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).map(|s| u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
}
fn i32_at(b: &[u8], at: usize) -> Option<i32> {
    u32_at(b, at).map(|v| v as i32)
}
fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..at + 2).map(|s| u16::from_ne_bytes([s[0], s[1]]))
}
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at + 8).map(|s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_ne_bytes(a)
    })
}

/// What a decoder found in one `read(2)` buffer. `damaged` means some bytes could not be
/// decoded (a truncated or hostile record, a wrong metadata version): events were lost, so the
/// feed must report a rescan instead of carrying on as if nothing happened.
#[derive(Debug)]
pub(crate) struct Decoded<T> {
    pub items: Vec<T>,
    pub damaged: bool,
}

/// Decode a buffer of inotify events. Anything left over that is not a whole event sets
/// `damaged`.
pub(crate) fn decode_inotify(buf: &[u8]) -> Decoded<InotifyEvent> {
    let mut out = Vec::new();
    let mut at = 0usize;
    let mut damaged = false;
    while at + INOTIFY_HDR <= buf.len() {
        let (Some(wd), Some(mask), Some(cookie), Some(len)) =
            (i32_at(buf, at), u32_at(buf, at + 4), u32_at(buf, at + 8), u32_at(buf, at + 12))
        else {
            damaged = true;
            break;
        };
        let name_start = at + INOTIFY_HDR;
        let Some(name_end) = name_start.checked_add(len as usize) else {
            damaged = true;
            break;
        };
        let Some(raw) = buf.get(name_start..name_end) else {
            damaged = true;
            break;
        };
        let nul = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
        out.push(InotifyEvent { wd, mask, cookie, name: raw[..nul].to_vec() });
        at = name_end;
    }
    if at < buf.len() {
        damaged = true;
    }
    Decoded { items: out, damaged }
}

/// Encode one inotify event the way the kernel does (tests and fuzzing only).
#[cfg(test)]
pub(crate) fn encode_inotify(ev: &InotifyEvent) -> Vec<u8> {
    let padded = if ev.name.is_empty() { 0 } else { (ev.name.len() + 1).div_ceil(16) * 16 };
    let mut v = Vec::new();
    v.extend_from_slice(&ev.wd.to_ne_bytes());
    v.extend_from_slice(&ev.mask.to_ne_bytes());
    v.extend_from_slice(&ev.cookie.to_ne_bytes());
    v.extend_from_slice(&(padded as u32).to_ne_bytes());
    v.extend_from_slice(&ev.name);
    v.resize(v.len() + padded - ev.name.len(), 0);
    v
}

// ----- fanotify ---------------------------------------------------------------------------------

pub(crate) const FAN_MODIFY: u64 = 0x0000_0002;
pub(crate) const FAN_ATTRIB: u64 = 0x0000_0004;
pub(crate) const FAN_CLOSE_WRITE: u64 = 0x0000_0008;
pub(crate) const FAN_MOVED_FROM: u64 = 0x0000_0040;
pub(crate) const FAN_MOVED_TO: u64 = 0x0000_0080;
pub(crate) const FAN_CREATE: u64 = 0x0000_0100;
pub(crate) const FAN_DELETE: u64 = 0x0000_0200;
pub(crate) const FAN_DELETE_SELF: u64 = 0x0000_0400;
pub(crate) const FAN_MOVE_SELF: u64 = 0x0000_0800;
pub(crate) const FAN_Q_OVERFLOW: u64 = 0x0000_4000;
pub(crate) const FAN_RENAME: u64 = 0x1000_0000;
pub(crate) const FAN_ONDIR: u64 = 0x4000_0000;

pub(crate) const FAN_EVENT_INFO_TYPE_FID: u8 = 1;
pub(crate) const FAN_EVENT_INFO_TYPE_DFID_NAME: u8 = 2;
pub(crate) const FAN_EVENT_INFO_TYPE_DFID: u8 = 3;
pub(crate) const FAN_EVENT_INFO_TYPE_OLD_DFID_NAME: u8 = 10;
pub(crate) const FAN_EVENT_INFO_TYPE_NEW_DFID_NAME: u8 = 12;

/// `struct fanotify_event_metadata` size (event_len, vers, reserved, metadata_len, mask, fd, pid).
const FAN_META: usize = 24;
pub(crate) const FANOTIFY_METADATA_VERSION: u8 = 3;

/// A kernel file handle: `handle_type` plus opaque bytes, and the filesystem id it belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileHandle {
    pub fsid: [i32; 2],
    pub handle_type: i32,
    pub bytes: Vec<u8>,
}

/// One fid info record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FidRecord {
    pub info_type: u8,
    pub handle: FileHandle,
    /// Entry name for the `*_DFID_NAME` record types (empty otherwise). `.` means the
    /// directory itself.
    pub name: Vec<u8>,
}

/// One fanotify event with its fid records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FanEvent {
    pub mask: u64,
    pub pid: i32,
    pub records: Vec<FidRecord>,
}

impl FanEvent {
    pub(crate) fn record(&self, info_type: u8) -> Option<&FidRecord> {
        self.records.iter().find(|r| r.info_type == info_type)
    }
}

fn decode_fid_record(rec: &[u8]) -> Option<FidRecord> {
    // header (4) + fsid (8) + handle_bytes (4) + handle_type (4) + f_handle[handle_bytes] [+ name]
    let info_type = *rec.first()?;
    let fsid = [i32_at(rec, 4)?, i32_at(rec, 8)?];
    let hbytes = u32_at(rec, 12)? as usize;
    let handle_type = i32_at(rec, 16)?;
    let hstart = 20usize;
    let hend = hstart.checked_add(hbytes)?;
    let bytes = rec.get(hstart..hend)?.to_vec();
    let mut name = Vec::new();
    if matches!(
        info_type,
        FAN_EVENT_INFO_TYPE_DFID_NAME
            | FAN_EVENT_INFO_TYPE_OLD_DFID_NAME
            | FAN_EVENT_INFO_TYPE_NEW_DFID_NAME
    ) {
        let tail = rec.get(hend..)?;
        let nul = tail.iter().position(|&c| c == 0).unwrap_or(tail.len());
        name = tail[..nul].to_vec();
    }
    Some(FidRecord { info_type, handle: FileHandle { fsid, handle_type, bytes }, name })
}

/// Decode a buffer of fanotify events (FID reporting groups). Records of unknown types are
/// skipped (that is normal); anything malformed, a wrong metadata version, or trailing bytes
/// that are not a whole event sets `damaged`.
pub(crate) fn decode_fanotify(buf: &[u8]) -> Decoded<FanEvent> {
    let mut out = Vec::new();
    let mut at = 0usize;
    let mut damaged = false;
    while at + FAN_META <= buf.len() {
        let (Some(event_len), Some(meta_len), Some(mask), Some(pid)) =
            (u32_at(buf, at), u16_at(buf, at + 6), u64_at(buf, at + 8), i32_at(buf, at + 20))
        else {
            damaged = true;
            break;
        };
        let vers = buf[at + 4];
        let event_len = event_len as usize;
        let meta_len = meta_len as usize;
        if vers != FANOTIFY_METADATA_VERSION || event_len < FAN_META || meta_len < FAN_META {
            damaged = true;
            break;
        }
        let Some(ev) = buf.get(at..at + event_len) else {
            damaged = true;
            break;
        };
        let mut records = Vec::new();
        let mut r = meta_len;
        while r + 4 <= ev.len() {
            let Some(len) = u16_at(ev, r + 2) else {
                damaged = true;
                break;
            };
            let len = len as usize;
            if len < 4 || r + len > ev.len() {
                damaged = true;
                break;
            }
            let rec = &ev[r..r + len];
            if matches!(
                rec[0],
                FAN_EVENT_INFO_TYPE_FID
                    | FAN_EVENT_INFO_TYPE_DFID
                    | FAN_EVENT_INFO_TYPE_DFID_NAME
                    | FAN_EVENT_INFO_TYPE_OLD_DFID_NAME
                    | FAN_EVENT_INFO_TYPE_NEW_DFID_NAME
            ) {
                match decode_fid_record(rec) {
                    Some(fr) => records.push(fr),
                    None => damaged = true,
                }
            }
            r += len;
        }
        if r < ev.len() {
            damaged = true; // bytes after the last whole record
        }
        out.push(FanEvent { mask, pid, records });
        at += event_len;
    }
    if at < buf.len() {
        damaged = true;
    }
    Decoded { items: out, damaged }
}

/// Encode a fanotify event the way the kernel does (tests only).
#[cfg(test)]
pub(crate) fn encode_fanotify(ev: &FanEvent) -> Vec<u8> {
    let mut recs = Vec::new();
    for r in &ev.records {
        let mut body = Vec::new();
        body.extend_from_slice(&r.handle.fsid[0].to_ne_bytes());
        body.extend_from_slice(&r.handle.fsid[1].to_ne_bytes());
        body.extend_from_slice(&(r.handle.bytes.len() as u32).to_ne_bytes());
        body.extend_from_slice(&r.handle.handle_type.to_ne_bytes());
        body.extend_from_slice(&r.handle.bytes);
        if !r.name.is_empty() {
            body.extend_from_slice(&r.name);
            body.push(0);
        }
        let len = (4 + body.len()).div_ceil(4) * 4;
        recs.push(r.info_type);
        recs.push(0);
        recs.extend_from_slice(&(len as u16).to_ne_bytes());
        recs.extend_from_slice(&body);
        recs.resize(recs.len() + len - 4 - body.len(), 0);
    }
    let total = FAN_META + recs.len();
    let mut v = Vec::new();
    v.extend_from_slice(&(total as u32).to_ne_bytes());
    v.push(FANOTIFY_METADATA_VERSION);
    v.push(0);
    v.extend_from_slice(&(FAN_META as u16).to_ne_bytes());
    v.extend_from_slice(&ev.mask.to_ne_bytes());
    v.extend_from_slice(&(-1i32).to_ne_bytes());
    v.extend_from_slice(&ev.pid.to_ne_bytes());
    v.extend_from_slice(&recs);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inotify_round_trip() {
        let evs = vec![
            InotifyEvent { wd: 1, mask: IN_CREATE, cookie: 0, name: b"a.txt".to_vec() },
            InotifyEvent {
                wd: 2,
                mask: IN_MOVED_FROM | IN_ISDIR,
                cookie: 7,
                name: b"dir".to_vec(),
            },
            InotifyEvent { wd: 1, mask: IN_DELETE_SELF, cookie: 0, name: vec![] },
            InotifyEvent { wd: -1, mask: IN_Q_OVERFLOW, cookie: 0, name: vec![] },
            InotifyEvent { wd: 3, mask: IN_CREATE, cookie: 0, name: b"exactly15bytes!".to_vec() },
        ];
        let mut buf = Vec::new();
        for e in &evs {
            buf.extend(encode_inotify(e));
        }
        let whole = decode_inotify(&buf);
        assert!(!whole.damaged);
        assert_eq!(whole.items, evs);
        // Truncated buffers decode the complete prefix and never panic.
        for cut in 0..buf.len() {
            let d = decode_inotify(&buf[..cut]);
            let got = d.items;
            assert!(got.len() <= evs.len());
            assert_eq!(&evs[..got.len()], &got[..]);
        }
    }

    #[test]
    fn inotify_hostile_len() {
        let mut v = Vec::new();
        v.extend_from_slice(&1i32.to_ne_bytes());
        v.extend_from_slice(&IN_CREATE.to_ne_bytes());
        v.extend_from_slice(&0u32.to_ne_bytes());
        v.extend_from_slice(&u32::MAX.to_ne_bytes());
        v.extend_from_slice(b"abc");
        let d = decode_inotify(&v);
        assert!(d.items.is_empty());
        assert!(d.damaged, "a hostile length must be reported, not ignored");
    }

    fn handle(b: &[u8]) -> FileHandle {
        FileHandle { fsid: [11, 22], handle_type: 1, bytes: b.to_vec() }
    }

    #[test]
    fn fanotify_round_trip() {
        let evs = vec![
            FanEvent {
                mask: FAN_CREATE,
                pid: 1234,
                records: vec![FidRecord {
                    info_type: FAN_EVENT_INFO_TYPE_DFID_NAME,
                    handle: handle(&[1, 2, 3, 4, 5, 6, 7, 8]),
                    name: b"new.txt".to_vec(),
                }],
            },
            FanEvent {
                mask: FAN_RENAME | FAN_ONDIR,
                pid: 99,
                records: vec![
                    FidRecord {
                        info_type: FAN_EVENT_INFO_TYPE_OLD_DFID_NAME,
                        handle: handle(&[9; 12]),
                        name: b"old".to_vec(),
                    },
                    FidRecord {
                        info_type: FAN_EVENT_INFO_TYPE_NEW_DFID_NAME,
                        handle: handle(&[10; 12]),
                        name: b"new".to_vec(),
                    },
                ],
            },
            FanEvent { mask: FAN_Q_OVERFLOW, pid: 0, records: vec![] },
        ];
        let mut buf = Vec::new();
        for e in &evs {
            buf.extend(encode_fanotify(e));
        }
        let whole = decode_fanotify(&buf);
        assert!(!whole.damaged);
        let got = whole.items;
        assert_eq!(got, evs);
        assert_eq!(got[1].record(FAN_EVENT_INFO_TYPE_NEW_DFID_NAME).unwrap().name, b"new");
        for cut in 0..buf.len() {
            let d = decode_fanotify(&buf[..cut]);
            let got = d.items;
            assert_eq!(&evs[..got.len()], &got[..]);
        }
    }

    #[test]
    fn fanotify_bad_version_stops() {
        let mut b = encode_fanotify(&FanEvent { mask: FAN_CREATE, pid: 1, records: vec![] });
        b[4] = 2;
        let d = decode_fanotify(&b);
        assert!(d.items.is_empty());
        assert!(d.damaged, "an unknown metadata version means lost events");
    }

    #[test]
    fn a_cut_buffer_is_damaged_unless_it_ends_on_an_event_boundary() {
        let a = encode_inotify(&InotifyEvent { wd: 1, mask: IN_CREATE, cookie: 0, name: b"a".to_vec() });
        let b = encode_inotify(&InotifyEvent { wd: 1, mask: IN_CREATE, cookie: 0, name: b"b".to_vec() });
        let mut buf = a.clone();
        buf.extend(&b);
        for cut in 0..=buf.len() {
            let d = decode_inotify(&buf[..cut]);
            let on_boundary = cut == 0 || cut == a.len() || cut == buf.len();
            assert_eq!(d.damaged, !on_boundary, "inotify cut at {cut}");
        }
        let fa = encode_fanotify(&FanEvent { mask: FAN_CREATE, pid: 1, records: vec![] });
        let mut fbuf = fa.clone();
        fbuf.extend(encode_fanotify(&FanEvent { mask: FAN_DELETE, pid: 1, records: vec![] }));
        for cut in 0..=fbuf.len() {
            let d = decode_fanotify(&fbuf[..cut]);
            let on_boundary = cut == 0 || cut == fa.len() || cut == fbuf.len();
            assert_eq!(d.damaged, !on_boundary, "fanotify cut at {cut}");
        }
    }

    #[test]
    fn a_damaged_fid_record_inside_an_event_is_reported() {
        let mut ev = encode_fanotify(&FanEvent {
            mask: FAN_CREATE,
            pid: 1,
            records: vec![FidRecord {
                info_type: FAN_EVENT_INFO_TYPE_DFID_NAME,
                handle: handle(&[1; 12]),
                name: b"x".to_vec(),
            }],
        });
        // Claim a handle longer than the record holds.
        let rec = FAN_META;
        ev[rec + 12..rec + 16].copy_from_slice(&200u32.to_ne_bytes());
        let d = decode_fanotify(&ev);
        assert!(d.damaged);
        // An unknown record type, by contrast, is skipped without complaint.
        let mut unknown = encode_fanotify(&FanEvent {
            mask: FAN_CREATE,
            pid: 1,
            records: vec![FidRecord {
                info_type: FAN_EVENT_INFO_TYPE_FID,
                handle: handle(&[1; 12]),
                name: vec![],
            }],
        });
        unknown[FAN_META] = 77;
        let d = decode_fanotify(&unknown);
        assert!(!d.damaged);
        assert!(d.items[0].records.is_empty());
    }
}
