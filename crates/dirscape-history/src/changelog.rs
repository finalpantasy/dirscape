//! The rolling change log: append-only segment files per volume.
//!
//! Segment file `log-<seq>-<first_at>.dslog`:
//! ```text
//! "DSHL" | version u32 | volume u32 | frame*
//! frame = payload_len u32 | hash4(payload) | max_at i64 | count u32 | payload
//! payload = flag u8 (0 raw, 1 lz4 size-prepended) | postcard Vec<ChangeRecord>
//! ```
//! Appends only ever add whole frames at the end. A reader (or the writer re-opening a segment)
//! stops at the first frame that is cut short or fails its hash, so a crash mid-append loses at
//! most that frame; the writer truncates the torn tail before appending again. Frame headers
//! carry the newest timestamp, so retention and time-window queries skip payloads.

use crate::util::{corrupt, hash4};
use crate::{ChangeRecord, Result};
use dirscape_core::Micros;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 4] = b"DSHL";
pub const LOG_VERSION: u32 = 1;
const FILE_HEADER: u64 = 12;
const FRAME_HEADER: u64 = 20;
const MAX_FRAME: u64 = 64 << 20;
/// Records per frame; bigger batches are split.
const MAX_RECORDS_PER_FRAME: usize = 4096;
const COMPRESS_OVER: usize = 256;

#[derive(Clone, Debug)]
pub(crate) struct Segment {
    pub seq: u64,
    pub first_at: Micros,
    pub path: PathBuf,
    pub size: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Frame {
    pub offset: u64,
    pub payload_len: u32,
    pub hash: [u8; 4],
    pub max_at: Micros,
    #[allow(dead_code)]
    pub count: u32,
}

impl Frame {
    fn end(&self) -> u64 {
        self.offset + FRAME_HEADER + u64::from(self.payload_len)
    }
}

pub(crate) fn segment_name(seq: u64, first_at: Micros) -> String {
    format!("log-{seq:010}-{:020}.dslog", first_at.max(0))
}

fn parse_name(name: &str) -> Option<(u64, Micros)> {
    let rest = name.strip_prefix("log-")?.strip_suffix(".dslog")?;
    let (seq, at) = rest.split_once('-')?;
    Some((seq.parse().ok()?, at.parse().ok()?))
}

/// Segments of one volume folder, oldest first.
pub(crate) fn list_segments(dir: &Path) -> Vec<Segment> {
    let mut v = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else { return v };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some((seq, first_at)) = parse_name(name) {
            // Not `DirEntry::metadata`: on Windows it can report a stale length for a file that is
            // still open for appending.
            let size = fs::metadata(e.path()).map(|m| m.len()).unwrap_or(0);
            v.push(Segment { seq, first_at, path: e.path(), size });
        }
    }
    v.sort_by_key(|s| s.seq);
    v
}

fn file_header(volume: u32) -> [u8; 12] {
    let mut h = [0u8; 12];
    h[..4].copy_from_slice(MAGIC);
    h[4..8].copy_from_slice(&LOG_VERSION.to_le_bytes());
    h[8..].copy_from_slice(&volume.to_le_bytes());
    h
}

fn check_file_header(f: &mut File) -> Result<()> {
    let mut h = [0u8; 12];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut h).map_err(|_| corrupt("segment too short"))?;
    if &h[..4] != MAGIC {
        return Err(corrupt("not a change-log segment"));
    }
    let v = u32::from_le_bytes(h[4..8].try_into().unwrap());
    if v != LOG_VERSION {
        return Err(corrupt(format!("unsupported change-log version {v}")));
    }
    Ok(())
}

/// Frame headers of a segment, plus the offset just past the last intact frame. With `verify`
/// payloads are read and hashed (needed before appending); without it only headers are read.
pub(crate) fn scan_frames(path: &Path, verify: bool) -> Result<(Vec<Frame>, u64)> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    check_file_header(&mut f)?;
    let mut frames = Vec::new();
    let mut off = FILE_HEADER;
    let mut hdr = [0u8; FRAME_HEADER as usize];
    loop {
        if off + FRAME_HEADER > len {
            break;
        }
        f.seek(SeekFrom::Start(off))?;
        if f.read_exact(&mut hdr).is_err() {
            break;
        }
        let payload_len = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        if u64::from(payload_len) > MAX_FRAME || off + FRAME_HEADER + u64::from(payload_len) > len {
            break;
        }
        let frame = Frame {
            offset: off,
            payload_len,
            hash: hdr[4..8].try_into().unwrap(),
            max_at: i64::from_le_bytes(hdr[8..16].try_into().unwrap()),
            count: u32::from_le_bytes(hdr[16..20].try_into().unwrap()),
        };
        if verify {
            let mut payload = vec![0u8; payload_len as usize];
            if f.read_exact(&mut payload).is_err() || hash4(&payload) != frame.hash {
                break;
            }
        }
        off = frame.end();
        frames.push(frame);
    }
    Ok((frames, off))
}

pub(crate) fn read_frame(f: &mut File, fr: &Frame) -> Result<Vec<ChangeRecord>> {
    f.seek(SeekFrom::Start(fr.offset + FRAME_HEADER))?;
    let mut payload = vec![0u8; fr.payload_len as usize];
    f.read_exact(&mut payload)?;
    if hash4(&payload) != fr.hash {
        return Err(corrupt("change-log frame hash mismatch"));
    }
    let (flag, body) = payload.split_first().ok_or_else(|| corrupt("empty frame"))?;
    let raw;
    let data: &[u8] = match flag {
        0 => body,
        1 => {
            raw = lz4_flex::decompress_size_prepended(body)
                .map_err(|e| corrupt(format!("frame lz4: {e}")))?;
            &raw
        }
        _ => return Err(corrupt("unknown frame flag")),
    };
    postcard::from_bytes(data).map_err(|e| corrupt(format!("frame records: {e}")))
}

fn encode_frame(records: &[ChangeRecord]) -> Result<Vec<u8>> {
    let raw = postcard::to_stdvec(&records.to_vec()).map_err(|e| corrupt(format!("encode: {e}")))?;
    let mut payload = Vec::with_capacity(raw.len() + 1);
    if raw.len() > COMPRESS_OVER {
        payload.push(1);
        payload.extend_from_slice(&lz4_flex::compress_prepend_size(&raw));
    } else {
        payload.push(0);
        payload.extend_from_slice(&raw);
    }
    let max_at = records.iter().map(|r| r.at).max().unwrap_or(0);
    let mut out = Vec::with_capacity(payload.len() + FRAME_HEADER as usize);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&hash4(&payload));
    out.extend_from_slice(&max_at.to_le_bytes());
    out.extend_from_slice(&(records.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// The open (newest) segment of one volume.
pub(crate) struct ActiveSegment {
    pub path: PathBuf,
    file: File,
    pub size: u64,
}

impl ActiveSegment {
    fn create(dir: &Path, seq: u64, first_at: Micros, volume: u32) -> Result<ActiveSegment> {
        let path = dir.join(segment_name(seq, first_at));
        let mut file = dirscape_core::private::options().create_new(true).append(true).open(&path)?;
        file.write_all(&file_header(volume))?;
        Ok(ActiveSegment { path, file, size: FILE_HEADER })
    }

    /// Re-open the newest segment for appending if it is intact and has room; the torn tail (if
    /// any) is cut off first.
    fn reopen(seg: &Segment, max_bytes: u64) -> Option<ActiveSegment> {
        let (_, end) = scan_frames(&seg.path, true).ok()?;
        if end >= max_bytes {
            return None;
        }
        let file = OpenOptions::new().write(true).open(&seg.path).ok()?;
        file.set_len(end).ok()?;
        drop(file);
        let mut file = OpenOptions::new().append(true).open(&seg.path).ok()?;
        file.seek(SeekFrom::End(0)).ok()?;
        Some(ActiveSegment { path: seg.path.clone(), file, size: end })
    }
}

/// Append `records` to the volume folder `dir`, rolling to a new segment when the current one
/// would exceed `max_segment_bytes`. `active` is the caller's cached open segment.
pub(crate) fn append(
    dir: &Path,
    volume: u32,
    active: &mut Option<ActiveSegment>,
    records: &[ChangeRecord],
    max_segment_bytes: u64,
) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    dirscape_core::private::create_dir_all(dir)?;
    // The cached handle may point at a segment that pruning or someone else removed.
    if active.as_ref().is_some_and(|a| !a.path.exists()) {
        *active = None;
    }
    for chunk in records.chunks(MAX_RECORDS_PER_FRAME) {
        let frame = encode_frame(chunk)?;
        if active.is_none() {
            let segs = list_segments(dir);
            *active = segs.last().and_then(|s| ActiveSegment::reopen(s, max_segment_bytes));
            if active.is_none() {
                let seq = segs.last().map(|s| s.seq + 1).unwrap_or(1);
                let first = chunk.iter().map(|r| r.at).min().unwrap_or(0);
                *active = Some(ActiveSegment::create(dir, seq, first, volume)?);
            }
        }
        let a = active.as_mut().unwrap();
        if a.size > FILE_HEADER && a.size + frame.len() as u64 > max_segment_bytes {
            let _ = a.file.sync_data();
            let seq = parse_name(a.path.file_name().and_then(|n| n.to_str()).unwrap_or(""))
                .map(|(s, _)| s + 1)
                .unwrap_or(1);
            let first = chunk.iter().map(|r| r.at).min().unwrap_or(0);
            *active = Some(ActiveSegment::create(dir, seq, first, volume)?);
        }
        let a = active.as_mut().unwrap();
        a.file.write_all(&frame)?;
        a.size += frame.len() as u64;
    }
    Ok(())
}

/// Newest timestamp in a segment (from frame headers only); falls back to the name's first_at.
pub(crate) fn segment_max_at(seg: &Segment) -> Micros {
    match scan_frames(&seg.path, false) {
        Ok((frames, _)) => frames.iter().map(|f| f.max_at).max().unwrap_or(seg.first_at),
        Err(_) => seg.first_at,
    }
}

/// Records of one volume with `since <= at <= until`, in log order (oldest first).
pub(crate) fn read_range(dir: &Path, since: Micros, until: Micros) -> Vec<ChangeRecord> {
    let mut out = Vec::new();
    for seg in list_segments(dir) {
        let Ok((frames, _)) = scan_frames(&seg.path, false) else { continue };
        let Ok(mut f) = File::open(&seg.path) else { continue };
        for fr in frames {
            if fr.max_at < since {
                continue;
            }
            if let Ok(recs) = read_frame(&mut f, &fr) {
                out.extend(recs.into_iter().filter(|r| r.at >= since && r.at <= until));
            }
        }
    }
    out
}

/// Newest-first records with `at >= since`, at most `limit`. Stops reading older segments once a
/// whole segment is older than `since` (the log is written in time order).
pub(crate) fn read_recent(dir: &Path, since: Micros, limit: usize) -> Vec<ChangeRecord> {
    let mut out: Vec<ChangeRecord> = Vec::new();
    if limit == 0 {
        return out;
    }
    for seg in list_segments(dir).into_iter().rev() {
        let Ok((frames, _)) = scan_frames(&seg.path, false) else { continue };
        let Ok(mut f) = File::open(&seg.path) else { continue };
        let seg_max = frames.iter().map(|f| f.max_at).max();
        if seg_max.is_some_and(|m| m < since) {
            break;
        }
        for fr in frames.iter().rev() {
            if fr.max_at < since {
                continue;
            }
            if let Ok(recs) = read_frame(&mut f, fr) {
                out.extend(recs.into_iter().rev().filter(|r| r.at >= since));
            }
            if out.len() >= limit {
                break;
            }
        }
        if out.len() >= limit {
            break;
        }
    }
    out.sort_by(|a, b| b.at.cmp(&a.at));
    out.truncate(limit);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChangeKind;

    pub(crate) fn r(at: Micros, path: &str, logical: u64) -> ChangeRecord {
        ChangeRecord {
            at,
            kind: ChangeKind::Resized,
            path: path.into(),
            from_path: None,
            logical,
            allocated: logical,
            prev_logical: Some(0),
            prev_allocated: Some(0),
            is_dir: false,
        }
    }

    #[test]
    fn append_read_and_rollover() {
        let dir = tempfile::tempdir().unwrap();
        let mut active = None;
        // Tiny segments: every frame rolls over.
        for i in 0..5 {
            append(dir.path(), 1, &mut active, &[r(i * 10, "/a", i as u64)], 60).unwrap();
        }
        let segs = list_segments(dir.path());
        assert!(segs.len() >= 4, "expected rollover, got {} segments", segs.len());
        assert_eq!(segs.iter().map(|s| s.seq).collect::<Vec<_>>(), (1..=segs.len() as u64).collect::<Vec<_>>());
        let all = read_range(dir.path(), 0, i64::MAX);
        assert_eq!(all.iter().map(|x| x.at).collect::<Vec<_>>(), vec![0, 10, 20, 30, 40]);
        let recent = read_recent(dir.path(), 15, 10);
        assert_eq!(recent.iter().map(|x| x.at).collect::<Vec<_>>(), vec![40, 30, 20]);
        assert_eq!(read_recent(dir.path(), 0, 2).len(), 2);
    }

    #[test]
    fn large_batches_compress_and_split() {
        let dir = tempfile::tempdir().unwrap();
        let mut active = None;
        let recs: Vec<_> = (0..10_000).map(|i| r(i, "/some/long/repeated/path/name.bin", i as u64)).collect();
        append(dir.path(), 1, &mut active, &recs, 8 << 20).unwrap();
        let segs = list_segments(dir.path());
        assert_eq!(segs.len(), 1);
        let raw_estimate = 10_000 * 40;
        assert!((segs[0].size as usize) < raw_estimate / 2, "log should be compressed: {}", segs[0].size);
        assert_eq!(read_range(dir.path(), 0, i64::MAX).len(), 10_000);
    }

    #[test]
    fn torn_tail_is_ignored_and_truncated_on_append() {
        let dir = tempfile::tempdir().unwrap();
        let mut active = None;
        append(dir.path(), 1, &mut active, &[r(1, "/a", 1), r(2, "/b", 2)], 1 << 20).unwrap();
        append(dir.path(), 1, &mut active, &[r(3, "/c", 3)], 1 << 20).unwrap();
        drop(active);
        let seg = list_segments(dir.path()).pop().unwrap();
        // Cut the file in the middle of the last frame.
        let f = OpenOptions::new().write(true).open(&seg.path).unwrap();
        f.set_len(seg.size - 3).unwrap();
        drop(f);
        let got = read_range(dir.path(), 0, i64::MAX);
        assert_eq!(got.iter().map(|x| x.at).collect::<Vec<_>>(), vec![1, 2]);
        // A new writer cuts the tail and carries on in the same segment.
        let mut active = None;
        append(dir.path(), 1, &mut active, &[r(4, "/d", 4)], 1 << 20).unwrap();
        assert_eq!(list_segments(dir.path()).len(), 1);
        let got = read_range(dir.path(), 0, i64::MAX);
        assert_eq!(got.iter().map(|x| x.at).collect::<Vec<_>>(), vec![1, 2, 4]);
    }

    #[test]
    fn corrupt_payload_stops_reading() {
        let dir = tempfile::tempdir().unwrap();
        let mut active = None;
        append(dir.path(), 1, &mut active, &[r(1, "/a", 1)], 1 << 20).unwrap();
        append(dir.path(), 1, &mut active, &[r(2, "/b", 2)], 1 << 20).unwrap();
        drop(active);
        let seg = list_segments(dir.path()).pop().unwrap();
        let mut bytes = fs::read(&seg.path).unwrap();
        let n = bytes.len();
        bytes[n - 2] ^= 0xFF; // damage the second frame
        fs::write(&seg.path, &bytes).unwrap();
        let (frames, end) = scan_frames(&seg.path, true).unwrap();
        assert_eq!(frames.len(), 1);
        assert!(end < n as u64);
    }
}
