//! Non-destructive speed test on a temporary file.
//!
//! Creates one new file (never opens an existing one) in the directory the caller picks, runs
//! four phases, and deletes the file afterwards, also on error, cancel or panic:
//!
//! 1. sequential write (`seq_block`, default 1 MiB), then `fsync`;
//! 2. sequential read;
//! 3. random write of `rand_block` (default 4 KiB) at aligned random offsets, for
//!    `rand_duration` or `rand_max_ops`, then `fsync`;
//! 4. random read, same pattern.
//!
//! The file is filled with pseudo-random bytes so compressing or deduplicating controllers cannot
//! inflate the numbers. Reads and writes bypass the OS cache where the platform and file system
//! allow it (Linux `O_DIRECT`, Windows `FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH`, macOS
//! `F_NOCACHE`); [`BenchResult::cache_bypassed`] says whether that held, because cached read
//! numbers measure RAM, not the disk. Queue depth is 1.
//!
//! The caller checks free space first; this module only refuses a file larger than
//! [`BenchConfig::MAX_FILE`].

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{DiskError, Result};
use crate::io_util::{AlignedBuf, Rng, open_uncached, read_at, round_up, write_all_at};

#[derive(Debug, Clone)]
pub struct BenchConfig {
    /// Directory on the volume to test.
    pub dir: PathBuf,
    pub file_size: u64,
    pub seq_block: usize,
    pub rand_block: usize,
    pub rand_duration: Duration,
    pub rand_max_ops: u64,
}

impl BenchConfig {
    pub const MAX_FILE: u64 = 64 << 30;

    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            file_size: 1 << 30,
            seq_block: 1 << 20,
            rand_block: 4096,
            rand_duration: Duration::from_secs(5),
            rand_max_ops: 200_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchPhase {
    SeqWrite,
    SeqRead,
    RandWrite,
    RandRead,
}

/// Progress; return `false` from the callback to cancel.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BenchProgress {
    pub phase: BenchPhase,
    /// 0.0 to 1.0 within the phase.
    pub fraction: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PhaseResult {
    pub bytes: u64,
    pub ops: u64,
    pub seconds: f64,
    pub mb_per_s: f64,
    pub iops: f64,
}

impl PhaseResult {
    fn new(bytes: u64, ops: u64, d: Duration) -> Self {
        let s = d.as_secs_f64().max(1e-9);
        Self {
            bytes,
            ops,
            seconds: s,
            mb_per_s: bytes as f64 / s / 1_000_000.0,
            iops: ops as f64 / s,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchResult {
    pub file_size: u64,
    pub seq_write: Option<PhaseResult>,
    pub seq_read: Option<PhaseResult>,
    pub rand_write: Option<PhaseResult>,
    pub rand_read: Option<PhaseResult>,
    pub cache_bypassed: bool,
    pub cancelled: bool,
}

/// Deletes the temp file when dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_path(dir: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        ".dirscape-bench-{}-{nanos:x}.tmp",
        std::process::id()
    ))
}

/// Run the benchmark.
pub fn run(cfg: &BenchConfig, progress: &mut dyn FnMut(BenchProgress) -> bool) -> Result<BenchResult> {
    if cfg.seq_block == 0 || cfg.rand_block == 0 {
        return Err(DiskError::Invalid("block sizes must be non-zero".into()));
    }
    if cfg.file_size > BenchConfig::MAX_FILE {
        return Err(DiskError::Invalid("benchmark file too large".into()));
    }
    let seq_block = round_up(cfg.seq_block, crate::io_util::ALIGN);
    let rand_block = round_up(cfg.rand_block, crate::io_util::ALIGN);
    let file_size = round_up(cfg.file_size.max(seq_block as u64) as usize, seq_block) as u64;

    let path = temp_path(&cfg.dir);
    // create_new: never touch an existing file.
    OpenOptions::new().write(true).create_new(true).open(&path)?;
    let _guard = TempFile(path.clone());

    let mut res = BenchResult {
        file_size,
        seq_write: None,
        seq_read: None,
        rand_write: None,
        rand_read: None,
        cache_bypassed: true,
        cancelled: false,
    };
    let mut rng = Rng::new(0x9E37_79B9_7F4A_7C15 ^ file_size);
    let mut buf = AlignedBuf::new(seq_block);
    rng.fill(buf.as_mut_slice());

    // 1. Sequential write.
    let (f, direct) = open_uncached(&path, true)?;
    res.cache_bypassed &= direct;
    let blocks = file_size / seq_block as u64;
    let t = Instant::now();
    for i in 0..blocks {
        write_all_at(&f, buf.as_slice(), i * seq_block as u64)?;
        if i.is_multiple_of(16)
            && !progress(BenchProgress {
                phase: BenchPhase::SeqWrite,
                fraction: i as f64 / blocks as f64,
            })
        {
            res.cancelled = true;
            return Ok(res);
        }
    }
    f.sync_all()?;
    res.seq_write = Some(PhaseResult::new(file_size, blocks, t.elapsed()));
    drop(f);

    // 2. Sequential read.
    let (f, direct) = open_uncached(&path, false)?;
    res.cache_bypassed &= direct;
    let t = Instant::now();
    let mut total = 0u64;
    for i in 0..blocks {
        total += read_full(&f, buf.as_mut_slice(), i * seq_block as u64)? as u64;
        if i.is_multiple_of(16)
            && !progress(BenchProgress {
                phase: BenchPhase::SeqRead,
                fraction: i as f64 / blocks as f64,
            })
        {
            res.cancelled = true;
            return Ok(res);
        }
    }
    res.seq_read = Some(PhaseResult::new(total, blocks, t.elapsed()));
    drop(f);

    // 3 and 4. Random write, then random read.
    let slots = (file_size / rand_block as u64).max(1);
    let mut small = AlignedBuf::new(rand_block);
    rng.fill(small.as_mut_slice());
    for phase in [BenchPhase::RandWrite, BenchPhase::RandRead] {
        let write = phase == BenchPhase::RandWrite;
        let (f, direct) = open_uncached(&path, write)?;
        res.cache_bypassed &= direct;
        let t = Instant::now();
        let mut ops = 0u64;
        while ops < cfg.rand_max_ops && t.elapsed() < cfg.rand_duration {
            let off = (rng.next() % slots) * rand_block as u64;
            if write {
                write_all_at(&f, small.as_slice(), off)?;
            } else {
                read_full(&f, small.as_mut_slice(), off)?;
            }
            ops += 1;
            if ops.is_multiple_of(256)
                && !progress(BenchProgress {
                    phase,
                    fraction: (t.elapsed().as_secs_f64() / cfg.rand_duration.as_secs_f64())
                        .min(1.0),
                })
            {
                res.cancelled = true;
                return Ok(res);
            }
        }
        if write {
            f.sync_all()?;
        }
        let r = PhaseResult::new(ops * rand_block as u64, ops, t.elapsed());
        if write {
            res.rand_write = Some(r);
        } else {
            res.rand_read = Some(r);
        }
    }
    progress(BenchProgress {
        phase: BenchPhase::RandRead,
        fraction: 1.0,
    });
    Ok(res)
}

fn read_full(f: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match read_at(f, &mut buf[done..], offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}
