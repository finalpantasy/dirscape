//! Benchmark on a temp file and surface scan (real file and a fault-injecting source).

use std::io;
use std::time::Duration;

use dirscape_disk::bench::{self, BenchConfig};
use dirscape_disk::surface::{self, BadRange, BlockSource, ScanOptions};

#[test]
fn benchmark_on_temp_file_runs_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = BenchConfig::new(dir.path());
    cfg.file_size = 4 << 20;
    cfg.seq_block = 256 << 10;
    cfg.rand_duration = Duration::from_millis(200);
    cfg.rand_max_ops = 400;
    let mut phases = Vec::new();
    let r = bench::run(&cfg, &mut |p| {
        phases.push(p.phase);
        true
    })
    .unwrap();
    assert!(!r.cancelled);
    assert_eq!(r.file_size, 4 << 20);
    let sw = r.seq_write.unwrap();
    let sr = r.seq_read.unwrap();
    assert_eq!(sw.bytes, 4 << 20);
    assert_eq!(sr.bytes, 4 << 20);
    assert!(sw.mb_per_s > 0.0 && sr.mb_per_s > 0.0);
    let rw = r.rand_write.unwrap();
    let rr = r.rand_read.unwrap();
    assert!(rw.ops > 0 && rr.ops > 0 && rw.ops <= 400);
    assert!(phases.contains(&bench::BenchPhase::SeqWrite));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "temp file left behind");
    eprintln!("bench: {r:?}");
}

#[test]
fn benchmark_cancel_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = BenchConfig::new(dir.path());
    cfg.file_size = 2 << 20;
    let r = bench::run(&cfg, &mut |_| false).unwrap();
    assert!(r.cancelled);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn surface_scan_reads_whole_file() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("img.bin");
    let size = (3 << 20) + 123;
    std::fs::write(&p, vec![7u8; size]).unwrap();
    let mut calls = 0;
    let r = surface::scan_path(&p, &ScanOptions::default(), &mut |_| {
        calls += 1;
        true
    })
    .unwrap();
    assert_eq!(r.total_bytes, size as u64);
    assert_eq!(r.bytes_scanned, size as u64);
    assert!(r.unreadable.is_empty());
    assert!(!r.short && !r.cancelled);
    assert_eq!(calls, 4);
    // Read-only: file unchanged.
    assert_eq!(std::fs::read(&p).unwrap().len(), size);
}

struct Faulty {
    size: u64,
    bad_sectors: Vec<u64>,
    sector: u64,
}

impl BlockSource for Faulty {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.size)
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let end = (offset + buf.len() as u64).min(self.size);
        if offset >= self.size {
            return Ok(0);
        }
        let first = offset / self.sector;
        let last = (end - 1) / self.sector;
        if self.bad_sectors.iter().any(|s| (first..=last).contains(s)) {
            return Err(io::Error::other("I/O error"));
        }
        Ok((end - offset) as usize)
    }
}

#[test]
fn surface_scan_pins_down_and_merges_bad_ranges() {
    let mut src = Faulty {
        size: 64 * 1024,
        bad_sectors: vec![3, 4, 10, 15],
        sector: 4096,
    };
    let opts = ScanOptions {
        chunk: 16 * 1024,
        sector: 4096,
        size: None,
    };
    let r = surface::scan(&mut src, &opts, &mut |_| true).unwrap();
    assert_eq!(
        r.unreadable,
        vec![
            BadRange { offset: 3 * 4096, len: 2 * 4096 },
            BadRange { offset: 10 * 4096, len: 4096 },
            BadRange { offset: 15 * 4096, len: 4096 },
        ]
    );
    assert_eq!(r.unreadable_bytes, 4 * 4096);
    assert_eq!(r.bytes_scanned, 64 * 1024);
}

#[test]
fn surface_scan_cancel() {
    let mut src = Faulty {
        size: 1 << 20,
        bad_sectors: vec![],
        sector: 4096,
    };
    let opts = ScanOptions {
        chunk: 64 * 1024,
        ..ScanOptions::default()
    };
    let mut n = 0;
    let r = surface::scan(&mut src, &opts, &mut |_| {
        n += 1;
        n < 3
    })
    .unwrap();
    assert!(r.cancelled);
    assert_eq!(r.bytes_scanned, 3 * 64 * 1024);
}
