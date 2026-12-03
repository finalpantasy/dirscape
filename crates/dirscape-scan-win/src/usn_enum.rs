//! `FSCTL_ENUM_USN_DATA` scanner: the fallback when the raw `$MFT` read fails on an elevated
//! NTFS volume.
//!
//! The enumeration returns every file's id, parent id and attributes from the MFT without
//! paths, but no sizes or times. So it is used to get the complete directory list at once;
//! every directory is then opened BY ID and listed with `FileIdBothDirectoryInfo` (sizes,
//! times, ids, every hard-link name) in parallel, with no path building and no parent-before-
//! child ordering. Items go to the builder with `add_unordered` keyed by directory id.

use crate::attrs;
use crate::dirlist::{self, ListBuf};
use crate::items::{self, Item};
use crate::usn::{self, UsnRecord};
use crate::volume::{self, Handle};
use dirscape_core::{
    Error, FileId, IndexBuilder, Result, ScanContext, ScanIssue, ScanPhase, ScanProgress, ScanReport,
    Scanner, ScannerKind,
};
use rayon::prelude::*;
use std::io;
use std::path::Path;
use std::time::Instant;

use windows_sys::Win32::Foundation::ERROR_HANDLE_EOF;
use windows_sys::Win32::System::Ioctl::{FSCTL_ENUM_USN_DATA, MFT_ENUM_DATA_V0};

/// Enumerate all MFT entries through the USN API. Needs a volume handle opened for read.
pub(crate) fn enumerate(vol: &Handle, cancel: &dirscape_core::CancelToken) -> Result<Vec<UsnRecord>> {
    let mut out = Vec::new();
    let mut buf = vec![0u64; 1024 * 1024 / 8];
    let mut input = MFT_ENUM_DATA_V0 { StartFileReferenceNumber: 0, LowUsn: 0, HighUsn: i64::MAX };
    loop {
        cancel.check()?;
        // SAFETY: u64 storage reinterpreted as bytes (alignment 8, same allocation).
        let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len() * 8) };
        match volume::ioctl(vol, FSCTL_ENUM_USN_DATA, volume::pod_bytes(&input), bytes) {
            Ok(n) if n >= 8 => {
                let next = u64::from_le_bytes(bytes[0..8].try_into().unwrap_or([0; 8]));
                usn::parse_records(&bytes[8..n], &mut out);
                if next <= input.StartFileReferenceNumber && n == 8 {
                    break;
                }
                input.StartFileReferenceNumber = next;
            }
            Ok(_) => break,
            Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) => break,
            Err(e) => return Err(Error::Io(e)),
        }
    }
    Ok(out)
}

/// Scanner wrapper (elevated, NTFS volume root).
#[derive(Clone, Debug, Default)]
pub struct UsnEnumScanner;

impl UsnEnumScanner {
    pub fn new() -> Self {
        UsnEnumScanner
    }
}

impl Scanner for UsnEnumScanner {
    fn kind(&self) -> ScannerKind {
        ScannerKind::WindowsUsnEnum
    }
    fn scan(&self, root: &Path, builder: &mut IndexBuilder, ctx: &ScanContext) -> Result<ScanReport> {
        let mount = crate::mft::is_volume_root(root)
            .ok_or_else(|| Error::Unsupported(format!("{} is not a volume root", root.display())))?;
        let device = volume::volume_device(&mount)
            .ok_or_else(|| Error::Unsupported(format!("no volume device for {}", mount.display())))?;
        let vol = volume::open_volume_read(&device)?;
        let mut rep = scan_with(&vol, root, builder, ctx)?;
        rep.start_cursor = crate::feed::query_journal(&vol)
            .ok()
            .map(|j| dirscape_core::ChangeCursor::from_u64s(&[j.journal_id, j.next_usn as u64]));
        Ok(rep)
    }
}

/// The scan proper, on an already open volume handle. Adds nothing to `builder` on error.
pub(crate) fn scan_with(vol: &Handle, root: &Path, builder: &mut IndexBuilder, ctx: &ScanContext) -> Result<ScanReport> {
    let started = Instant::now();
    let root_h = volume::open_dir(root)?;
    let root_st = dirlist::stat_handle(&root_h)?;
    let root_id = FileId::new(root_st.file_id, 0);
    let recs = enumerate(vol, &ctx.cancel)?;
    ctx.progress.report(&ScanProgress {
        phase: ScanPhase::Enumerating,
        entries: recs.len() as u64,
        bytes: 0,
        errors: 0,
        current: None,
    });
    let mut dirs: Vec<FileId> = recs
        .iter()
        .filter(|r| r.attributes & attrs::FILE_ATTRIBUTE_DIRECTORY != 0)
        .map(|r| r.file)
        .collect();
    dirs.push(root_id);
    dirs.sort_unstable();
    dirs.dedup();
    drop(recs);

    let threads = ctx.options.threads.unwrap_or_else(|| {
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8)
    });
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .build()
        .map_err(|e| Error::other(e.to_string()))?;
    let cancel = &ctx.cancel;
    let listed: Vec<std::result::Result<Vec<Item>, (FileId, io::Error)>> = pool.install(|| {
        dirs.par_iter()
            .map_init(ListBuf::new, |buf, &d| {
                if cancel.is_cancelled() {
                    return Ok(Vec::new());
                }
                let access = volume::FILE_LIST_DIRECTORY | volume::FILE_READ_ATTRIBUTES | volume::SYNCHRONIZE;
                let h = volume::open_by_id(vol, d, access).map_err(|e| (d, e))?;
                let mut raw = Vec::new();
                dirlist::list_handle(&h, buf, &mut raw).map_err(|e| (d, e))?;
                Ok(raw
                    .iter()
                    .map(|it| {
                        let (entry, _leaf) = dirlist::item_entry(it, true, 4096);
                        Item { parent_key: d.lo, name: it.name.clone(), entry }
                    })
                    .collect())
            })
            .collect()
    });
    ctx.cancel.check()?;
    let mut all = Vec::new();
    let mut skipped = 0u64;
    let mut issues = Vec::new();
    for r in listed {
        match r {
            Ok(v) => all.extend(v),
            Err((d, e)) => {
                skipped += 1;
                if issues.len() < 100 {
                    issues.push(ScanIssue { path: root.to_path_buf(), message: format!("directory id {:#x}: {e}", d.lo) });
                }
            }
        }
    }
    // Directories reached through links are listed but never attached under the link (their
    // own parent is their real location), so nothing extra is needed for leaves.
    let mut root_entry = dirlist::stat_entry(&root_st, true);
    root_entry.flags.insert(dirscape_core::EntryFlags::DIR);
    builder.set_root_entry(root_entry);
    builder.set_root_key(root_id.lo);
    let added = items::add_filtered(builder, root, root_id.lo, all, &ctx.options);
    ctx.progress.report(&ScanProgress {
        phase: ScanPhase::Finishing,
        entries: added + 1,
        bytes: 0,
        errors: skipped,
        current: None,
    });
    Ok(ScanReport {
        scanner: ScannerKind::WindowsUsnEnum,
        entries: added + 1,
        elapsed: started.elapsed(),
        skipped,
        issues,
        start_cursor: None,
    })
}
