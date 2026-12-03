//! Live USN change journal feed (`FSCTL_QUERY_USN_JOURNAL` + `FSCTL_READ_USN_JOURNAL`).
//!
//! Cursor = `[journal_id, next_usn]` (`ChangeCursor::from_u64s`). On resume, a different
//! journal id or a USN below the journal's lowest valid USN gives `FeedStart::Reset`; while
//! running, the same conditions produce `FsChange::RescanNeeded { scope: None, JournalReset }`.
//!
//! Elevated processes read with `FSCTL_READ_USN_JOURNAL` on a `GENERIC_READ` volume handle.
//! Unelevated processes (Windows 10 1709+) can still query the journal and read it with
//! `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` on a handle opened without read access; files are
//! then stat'ed by id subject to their ACLs.

use crate::dirlist::{self, stat_entry};
use crate::usn::{self, FileStat, Translator, UsnRecord};
use crate::volume::{self, Handle};
use dirscape_core::{
    CancelToken, ChangeCursor, ChangeFeed, Entry, EntryFlags, Error, FeedBatch, FeedKind, FileId,
    FsChange, Index, RescanReason, Result,
};
use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileAttributesW, GetFinalPathNameByHandleW, INVALID_FILE_ATTRIBUTES,
};
use windows_sys::Win32::System::Ioctl::{
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, FSCTL_READ_USN_JOURNAL,
    READ_USN_JOURNAL_DATA_V1, USN_JOURNAL_DATA_V0,
};

/// Journal state from `FSCTL_QUERY_USN_JOURNAL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalInfo {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
}

pub(crate) fn query_journal(h: &Handle) -> io::Result<JournalInfo> {
    let mut out = [0u8; 80];
    let n = volume::ioctl(h, FSCTL_QUERY_USN_JOURNAL, &[], &mut out)?;
    if n < std::mem::size_of::<USN_JOURNAL_DATA_V0>() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short USN_JOURNAL_DATA"));
    }
    let g = |o: usize| u64::from_le_bytes(out[o..o + 8].try_into().unwrap_or([0; 8]));
    Ok(JournalInfo {
        journal_id: g(0),
        first_usn: g(8) as i64,
        next_usn: g(16) as i64,
        lowest_valid_usn: g(24) as i64,
    })
}

/// Decide how a resume cursor relates to the live journal (pure; unit-tested).
pub fn resume_decision(cursor: Option<&ChangeCursor>, j: &JournalInfo) -> (i64, ResumeKind) {
    let Some(c) = cursor.filter(|c| !c.is_none()) else { return (j.next_usn, ResumeKind::Fresh) };
    match c.to_u64s().as_deref() {
        Some([jid, usn]) => {
            let usn = *usn as i64;
            let other_journal = *jid != j.journal_id;
            let out_of_range = usn < j.first_usn.max(j.lowest_valid_usn) || usn > j.next_usn;
            if other_journal || out_of_range {
                (j.next_usn, ResumeKind::Reset)
            } else {
                (usn, ResumeKind::Resumed)
            }
        }
        _ => (j.next_usn, ResumeKind::Reset),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeKind {
    Fresh,
    Resumed,
    Reset,
}

/// Opens files by id on the feed's volume to fill `Entry` values.
struct VolumeStat<'a> {
    hint: &'a Handle,
}

impl FileStat for VolumeStat<'_> {
    fn stat(&mut self, id: FileId) -> Option<Entry> {
        if id.hi != 0 {
            return None; // 128-bit (ReFS) ids are not used by this feed
        }
        let h = volume::open_by_id(self.hint, id, volume::FILE_READ_ATTRIBUTES).ok()?;
        let st = dirlist::stat_handle(&h).ok()?;
        let mut e = stat_entry(&st, true);
        e.file_id = id; // keep the full reference including the sequence number
        Some(e)
    }

    fn name_exists(&mut self, parent: FileId, name: &str) -> Option<bool> {
        let mut p = self.final_path(parent)?;
        p.push(name);
        let w = volume::wide(p.as_os_str());
        // SAFETY: `w` is NUL-terminated.
        let a = unsafe { GetFileAttributesW(w.as_ptr()) };
        Some(a != INVALID_FILE_ATTRIBUTES)
    }

    fn name_of(&mut self, id: FileId) -> Option<String> {
        let p = self.final_path(id)?;
        Some(p.file_name()?.to_string_lossy().into_owned())
    }
}

impl VolumeStat<'_> {
    /// Current full path of a file id (one of its names for hard-linked files).
    fn final_path(&self, id: FileId) -> Option<PathBuf> {
        if id.hi != 0 {
            return None;
        }
        let h = volume::open_by_id(self.hint, id, volume::FILE_READ_ATTRIBUTES).ok()?;
        let mut buf = vec![0u16; 32_768];
        // SAFETY: `buf` is writable for its length; `h` is a valid handle.
        let n = unsafe { GetFinalPathNameByHandleW(h.raw(), buf.as_mut_ptr(), buf.len() as u32, 0) };
        if n == 0 || n as usize >= buf.len() {
            return None;
        }
        Some(PathBuf::from(OsString::from_wide(&buf[..n as usize])))
    }
}

fn u64_bytes(buf: &mut [u64]) -> &mut [u8] {
    // SAFETY: u64 storage reinterpreted as bytes (alignment 8, 8x length, same allocation).
    unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len() * 8) }
}

fn read_journal(
    vol: &Handle,
    privileged: bool,
    journal_id: u64,
    start: i64,
    out: &mut [u8],
) -> io::Result<(i64, usize)> {
    let input = READ_USN_JOURNAL_DATA_V1 {
        StartUsn: start,
        ReasonMask: 0xFFFF_FFFF,
        ReturnOnlyOnClose: 0,
        Timeout: 0,
        BytesToWaitFor: 0,
        UsnJournalID: journal_id,
        MinMajorVersion: 2,
        MaxMajorVersion: 3,
    };
    let code = if privileged { FSCTL_READ_USN_JOURNAL } else { FSCTL_READ_UNPRIVILEGED_USN_JOURNAL };
    let n = volume::ioctl(vol, code, volume::pod_bytes(&input), out)?;
    if n < 8 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short USN read"));
    }
    let next = i64::from_le_bytes(out[0..8].try_into().unwrap_or([0; 8]));
    Ok((next, n))
}

/// The live feed.
pub struct UsnFeed {
    vol: Handle,
    privileged: bool,
    journal_id: u64,
    next_usn: i64,
    translator: Translator,
    buf: Vec<u64>,
    /// When the index root is below the volume root (set in `attach`).
    subtree: bool,
}

impl UsnFeed {
    /// Open the journal of the volume `device` (NUL-terminated device path) mounted at
    /// `mount_root`. Returns the feed and how the cursor was used; `Ok(None)` when the journal
    /// is inactive.
    ///
    /// Unprivileged access goes through a handle to the volume's ROOT DIRECTORY: on a volume
    /// handle, `FSCTL_QUERY_USN_JOURNAL` fails with `ERROR_INVALID_FUNCTION` for a standard
    /// user, while on a directory handle both the query and
    /// `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` succeed (measured on Windows 11, unelevated).
    pub(crate) fn open(
        device: &[u16],
        mount_root: &std::path::Path,
        resume: Option<&ChangeCursor>,
        allow_privileged: bool,
        subtree: bool,
    ) -> io::Result<Option<(UsnFeed, ResumeKind)>> {
        let (vol, privileged) = match allow_privileged.then(|| volume::open_volume_read(device)) {
            Some(Ok(h)) => (h, true),
            _ => (volume::open_dir(mount_root)?, false),
        };
        let j = match query_journal(&vol) {
            Ok(j) => j,
            Err(e)
                if matches!(
                    e.raw_os_error().map(|c| c as u32),
                    Some(ERROR_JOURNAL_NOT_ACTIVE) | Some(ERROR_JOURNAL_DELETE_IN_PROGRESS)
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let (start, kind) = resume_decision(resume, &j);
        let mut feed = UsnFeed {
            vol,
            privileged,
            journal_id: j.journal_id,
            next_usn: start,
            translator: Translator::new(),
            buf: vec![0u64; 128 * 1024 / 8],
            subtree,
        };
        // Probe one read so an unusable handle fails here (open_feed), not in the loop.
        feed.read_raw()?;
        feed.next_usn = start;
        Ok(Some((feed, kind)))
    }

    /// One read at `next_usn` into `self.buf`. Returns (next usn, bytes used).
    fn read_raw(&mut self) -> io::Result<(i64, usize)> {
        read_journal(&self.vol, self.privileged, self.journal_id, self.next_usn, u64_bytes(&mut self.buf))
    }

    fn reset(&mut self, changes: &mut Vec<FsChange>) -> Result<()> {
        let j = query_journal(&self.vol)?;
        self.journal_id = j.journal_id;
        self.next_usn = j.next_usn;
        self.translator = Translator::new();
        changes.push(FsChange::RescanNeeded { scope: None, reason: RescanReason::JournalReset });
        Ok(())
    }
}

/// Parse one journal read into `records`. Anything the parser had to skip or could not walk
/// (unsupported record version, malformed body, impossible length) is logged and turned into
/// `RescanNeeded` in `changes`: a record we cannot read is an event we lost.
fn scan_buffer(bytes: &[u8], records: &mut Vec<UsnRecord>, changes: &mut Vec<FsChange>) {
    let report = usn::parse_records_checked(bytes, records);
    if report.is_clean() {
        return;
    }
    let lost = usn::lost_record_changes(&report);
    eprintln!(
        "dirscape-scan-win: USN journal read had {} unreadable record(s){}; asking for {} rescan(s)",
        report.skipped.len(),
        if report.truncated { " and a damaged record length" } else { "" },
        lost.len()
    );
    changes.extend(lost);
}

impl ChangeFeed for UsnFeed {
    fn kind(&self) -> FeedKind {
        FeedKind::Usn
    }

    fn current_cursor(&self) -> ChangeCursor {
        ChangeCursor::from_u64s(&[self.journal_id, self.next_usn as u64])
    }

    fn attach(&mut self, index: &Index) -> Result<()> {
        if self.subtree {
            let mut dirs = HashSet::new();
            for id in index.iter_ids() {
                if let Some(e) = index.entry(id)
                    && e.is_dir() && !e.file_id.is_none() && !e.flags.intersects(EntryFlags::SYMLINK | EntryFlags::REPARSE_POINT) {
                        dirs.insert(e.file_id);
                    }
            }
            self.translator.set_known_dirs(dirs);
        }
        Ok(())
    }

    fn next_batch(&mut self, timeout: Duration, cancel: &CancelToken) -> Result<FeedBatch> {
        let deadline = Instant::now() + timeout;
        let mut changes = Vec::new();
        let mut records: Vec<UsnRecord> = Vec::new();
        loop {
            cancel.check()?;
            match self.read_raw() {
                Ok((next, n)) => {
                    let bytes = &u64_bytes(&mut self.buf)[8..n];
                    scan_buffer(bytes, &mut records, &mut changes);
                    let progressed = next != self.next_usn;
                    self.next_usn = next;
                    if progressed && records.len() < 50_000 {
                        continue; // drain what is available now
                    }
                }
                Err(e) => {
                    let code = e.raw_os_error().map(|c| c as u32);
                    if matches!(
                        code,
                        Some(ERROR_JOURNAL_ENTRY_DELETED)
                            | Some(ERROR_JOURNAL_NOT_ACTIVE)
                            | Some(ERROR_JOURNAL_DELETE_IN_PROGRESS)
                    ) || code == Some(87)
                    {
                        // Wrapped, deleted or recreated: everything before is lost.
                        let vol_alive = query_journal(&self.vol).is_ok();
                        if !vol_alive {
                            return Err(Error::Io(e));
                        }
                        records.clear();
                        self.reset(&mut changes)?;
                        break;
                    }
                    return Err(Error::Io(e));
                }
            }
            if !records.is_empty() || Instant::now() >= deadline {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
        if !records.is_empty() {
            let mut stat = VolumeStat { hint: &self.vol };
            changes.extend(self.translator.translate(&records, &mut stat));
        }
        Ok(FeedBatch { changes, cursor: self.current_cursor(), writes: Vec::new() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_rules() {
        let j = JournalInfo { journal_id: 9, first_usn: 1000, next_usn: 5000, lowest_valid_usn: 0 };
        assert_eq!(resume_decision(None, &j), (5000, ResumeKind::Fresh));
        assert_eq!(resume_decision(Some(&ChangeCursor::NONE), &j), (5000, ResumeKind::Fresh));
        let ok = ChangeCursor::from_u64s(&[9, 2000]);
        assert_eq!(resume_decision(Some(&ok), &j), (2000, ResumeKind::Resumed));
        let other_journal = ChangeCursor::from_u64s(&[8, 2000]);
        assert_eq!(resume_decision(Some(&other_journal), &j), (5000, ResumeKind::Reset));
        let wrapped = ChangeCursor::from_u64s(&[9, 10]);
        assert_eq!(resume_decision(Some(&wrapped), &j), (5000, ResumeKind::Reset));
        let future = ChangeCursor::from_u64s(&[9, 9000]);
        assert_eq!(resume_decision(Some(&future), &j), (5000, ResumeKind::Reset));
        let garbage = ChangeCursor(vec![1, 2, 3]);
        assert_eq!(resume_decision(Some(&garbage), &j), (5000, ResumeKind::Reset));
    }

    fn id(n: u64) -> FileId {
        FileId::new(n, 0)
    }

    #[test]
    fn a_record_the_parser_cannot_read_becomes_a_scoped_rescan() {
        let mut buf = usn::tests::v2(100, 5, 1, usn::USN_REASON_FILE_CREATE, 0x20, "ok.txt");
        // Second record: name offset points outside the record, so it cannot be parsed.
        let mut bad = usn::tests::v2(101, 7, 2, usn::USN_REASON_FILE_CREATE, 0x20, "zz");
        bad[58..60].copy_from_slice(&0xFFF0u16.to_le_bytes());
        buf.extend(bad);
        let (mut records, mut changes) = (Vec::new(), Vec::new());
        scan_buffer(&buf, &mut records, &mut changes);
        assert_eq!(records.len(), 1, "the good record is still parsed");
        assert_eq!(
            changes,
            vec![FsChange::RescanNeeded {
                scope: Some(dirscape_core::Locator::Id(id(7))),
                reason: RescanReason::Unresolvable
            }]
        );
    }

    #[test]
    fn an_unsupported_version_or_damaged_length_forces_a_full_rescan() {
        let full = FsChange::RescanNeeded { scope: None, reason: RescanReason::Unresolvable };
        // Major version 4 (range tracking) is not something we decode.
        let mut v4 = usn::tests::v2(1, 5, 1, 0, 0, "a");
        v4[4..6].copy_from_slice(&4u16.to_le_bytes());
        let (mut records, mut changes) = (Vec::new(), Vec::new());
        scan_buffer(&v4, &mut records, &mut changes);
        assert_eq!(changes, vec![full.clone()]);

        // A record length that is not a multiple of 8 stops the walk.
        let mut buf = usn::tests::v2(2, 5, 1, 0, 0, "b");
        buf[0..4].copy_from_slice(&13u32.to_le_bytes());
        let (mut records, mut changes) = (Vec::new(), Vec::new());
        scan_buffer(&buf, &mut records, &mut changes);
        assert_eq!(changes, vec![full]);

        // A clean buffer emits nothing.
        let ok = usn::tests::v2(3, 5, 1, usn::USN_REASON_FILE_CREATE, 0x20, "c");
        let (mut records, mut changes) = (Vec::new(), Vec::new());
        scan_buffer(&ok, &mut records, &mut changes);
        assert!(changes.is_empty());
        assert_eq!(records.len(), 1);
    }
}
