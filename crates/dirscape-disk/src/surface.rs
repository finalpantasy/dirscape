//! Read-only surface scan: read every block of a device or file and report unreadable ranges.
//!
//! The source is opened read-only (no write access is ever requested), bypassing the OS cache
//! where possible so a cached block cannot hide a bad sector. The scan reads `chunk` bytes at a
//! time; when a chunk fails it re-reads that chunk one `sector` at a time to pin down the bad
//! ranges, then carries on. Adjacent bad sectors merge into one [`BadRange`].
//!
//! Raw devices need elevation (`\\.\PhysicalDriveN` on Windows, `/dev/rdiskN` on macOS,
//! `/dev/sdX` on Linux) and their size often is not in file metadata: on Windows pass
//! [`ScanOptions::size`] from the inventory (seeking to the end does not work there). Backends
//! may wrap their own handle in a [`BlockSource`].

use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::error::{DiskError, Result};
use crate::io_util::{ALIGN, AlignedBuf, open_uncached, read_at, round_up};

/// Something that can be read at offsets.
pub trait BlockSource {
    /// Total size in bytes.
    fn size(&mut self) -> io::Result<u64>;
    /// Read up to `buf.len()` bytes at `offset`.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

/// A file or device opened read-only.
pub struct FileSource {
    file: File,
    pub cache_bypassed: bool,
}

impl FileSource {
    pub fn open(path: &Path) -> io::Result<Self> {
        let (file, cache_bypassed) = open_uncached(path, false)?;
        Ok(Self {
            file,
            cache_bypassed,
        })
    }
}

impl BlockSource for FileSource {
    fn size(&mut self) -> io::Result<u64> {
        let len = self.file.metadata()?.len();
        if len > 0 {
            return Ok(len);
        }
        // Block devices report 0 in metadata on Unix; seeking to the end gives the size.
        let end = self.file.seek(SeekFrom::End(0))?;
        self.file.seek(SeekFrom::Start(0))?;
        Ok(end)
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        read_at(&self.file, buf, offset)
    }
}

#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Bytes per normal read.
    pub chunk: usize,
    /// Bytes per retry read inside a failed chunk (the bad-range resolution).
    pub sector: usize,
    /// Size override (required for Windows raw disks).
    pub size: Option<u64>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            chunk: 1 << 20,
            sector: ALIGN,
            size: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BadRange {
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScanProgress {
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub unreadable_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurfaceReport {
    pub total_bytes: u64,
    pub bytes_scanned: u64,
    pub unreadable: Vec<BadRange>,
    pub unreadable_bytes: u64,
    pub seconds: f64,
    pub cancelled: bool,
    /// The source ended before `total_bytes`.
    pub short: bool,
    pub cache_bypassed: bool,
}

/// Scan a file or device path.
pub fn scan_path(
    path: &Path,
    opts: &ScanOptions,
    progress: &mut dyn FnMut(ScanProgress) -> bool,
) -> Result<SurfaceReport> {
    let mut src = FileSource::open(path)?;
    let bypass = src.cache_bypassed;
    let mut r = scan(&mut src, opts, progress)?;
    r.cache_bypassed = bypass;
    Ok(r)
}

fn push_bad(list: &mut Vec<BadRange>, offset: u64, len: u64) {
    if let Some(last) = list.last_mut()
        && last.offset + last.len == offset
    {
        last.len += len;
        return;
    }
    list.push(BadRange { offset, len });
}

fn read_retry(src: &mut dyn BlockSource, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match src.read_at(offset, buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            r => return r,
        }
    }
}

/// Scan any [`BlockSource`]. Return `false` from `progress` to cancel.
pub fn scan(
    src: &mut dyn BlockSource,
    opts: &ScanOptions,
    progress: &mut dyn FnMut(ScanProgress) -> bool,
) -> Result<SurfaceReport> {
    if opts.chunk == 0 || opts.sector == 0 || !opts.chunk.is_multiple_of(opts.sector) {
        return Err(DiskError::Invalid(
            "chunk and sector must be non-zero and chunk a multiple of sector".into(),
        ));
    }
    let total = match opts.size {
        Some(s) => s,
        None => src.size()?,
    };
    let chunk = round_up(opts.chunk, opts.sector);
    let mut buf = AlignedBuf::new(chunk);
    let t = Instant::now();
    let mut rep = SurfaceReport {
        total_bytes: total,
        bytes_scanned: 0,
        unreadable: Vec::new(),
        unreadable_bytes: 0,
        seconds: 0.0,
        cancelled: false,
        short: false,
        cache_bypassed: false,
    };
    let mut offset = 0u64;
    while offset < total {
        let want = (total - offset).min(chunk as u64);
        // Aligned length for uncached handles; a short read at the end is fine.
        let len = round_up(want as usize, opts.sector).min(chunk);
        match read_retry(src, offset, &mut buf.as_mut_slice()[..len]) {
            Ok(0) => {
                rep.short = true;
                break;
            }
            Ok(n) => {
                let n = (n as u64).min(want);
                rep.bytes_scanned += n;
                offset += n;
            }
            Err(_) => {
                // Narrow it down sector by sector.
                let mut o = offset;
                let end = offset + want;
                while o < end {
                    let s = (end - o).min(opts.sector as u64);
                    let slen = round_up(s as usize, opts.sector);
                    match read_retry(src, o, &mut buf.as_mut_slice()[..slen]) {
                        Ok(0) => {
                            rep.short = true;
                            break;
                        }
                        Ok(_) => rep.bytes_scanned += s,
                        Err(_) => {
                            push_bad(&mut rep.unreadable, o, s);
                            rep.unreadable_bytes += s;
                            rep.bytes_scanned += s;
                        }
                    }
                    o += s;
                }
                if rep.short {
                    break;
                }
                offset = end;
            }
        }
        if !progress(ScanProgress {
            bytes_done: offset,
            total_bytes: total,
            unreadable_bytes: rep.unreadable_bytes,
        }) {
            rep.cancelled = true;
            break;
        }
    }
    rep.seconds = t.elapsed().as_secs_f64();
    Ok(rep)
}
