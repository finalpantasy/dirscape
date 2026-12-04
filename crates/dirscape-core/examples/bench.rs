//! Synthetic index benchmark: builds an N-entry index (default 5,000,000), then reports
//! build time, bytes per entry, save/load time, change-apply throughput and search latency
//! percentiles (p50/p99) over a fixed query mix.
//!
//! ```text
//! cargo run --release -p dirscape-core --example bench -- [entries] [scratch dir]
//! ```
//!
//! The scratch directory (default: `target/bench-scratch`) holds the saved index and is
//! removed afterwards.

use dirscape_core::{
    CancelToken, Entry, EntryFlags, EntryId, FileId, FsChange, IndexBuilder, IndexStore,
    Locator, SearchOptions, VolumeId, VolumeInfo, parse, search,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

mod synth {
    use dirscape_core::{Entry, EntryFlags, EntryId, FileId, IndexBuilder};
    include!("common/synth.rs");
}
use synth::Rng;

fn pct(v: &mut [Duration], p: f64) -> Duration {
    v.sort();
    let i = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[i.min(v.len() - 1)]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: usize = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(5_000_000);
    let scratch = args.get(2).map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/bench-scratch")
    });
    let root = if cfg!(windows) { "C:\\bench" } else { "/bench" };
    let mut r = Rng(synth::SEED);

    // ---- build ------------------------------------------------------------------------------
    let t = Instant::now();
    let mut b = IndexBuilder::new(VolumeInfo::simple(VolumeId(1), "bench", root));
    let (dirs, depth) = synth::populate(&mut b, &mut r, n);
    let build_add = t.elapsed();
    let t = Instant::now();
    let mut idx = b.finish().expect("build");
    let build_finish = t.elapsed();
    let u = idx.memory_usage();
    let slots = u.slots as f64;
    println!("entries                 {}", idx.len());
    println!(
        "directories             {} (mean depth {:.1}, max {})",
        dirs.len(),
        depth.iter().map(|&d| f64::from(d)).sum::<f64>() / depth.len() as f64,
        depth.iter().max().copied().unwrap_or(0)
    );
    println!("build: add {:.0} ms, finish {:.0} ms", ms(build_add), ms(build_finish));
    println!(
        "bytes/entry: columns {:.1}, names (blob + special folds) {:.1}, side {:.2}, total {:.1}",
        u.column_bytes_per_entry(),
        u.names as f64 / slots,
        u.side as f64 / slots,
        (u.columns + u.names + u.side) as f64 / slots
    );

    // ---- persistence ------------------------------------------------------------------------
    let _ = std::fs::remove_dir_all(&scratch);
    let path = IndexStore::index_path(&scratch, "bench");
    let store = IndexStore::acquire(&path).expect("lock");
    let t = Instant::now();
    store.save(&idx).expect("save");
    let save = t.elapsed();
    let file_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let t = Instant::now();
    let loaded = store.load().expect("load").expect("exists");
    let load = t.elapsed();
    let lu = loaded.memory_usage();
    println!(
        "save {:.0} ms ({:.0} MB file), load+verify+validate {:.0} ms (heap {:.0} MB, mapped {:.0} MB)",
        ms(save),
        file_len as f64 / 1e6,
        ms(load),
        lu.heap as f64 / 1e6,
        lu.mapped as f64 / 1e6
    );
    drop(loaded);

    // ---- incremental changes ----------------------------------------------------------------
    // Targets are distinct files with a unique file id, so no change hits an entry that an
    // earlier change deleted; parents are directories, which are never deleted here.
    let mut fid_count = std::collections::HashMap::new();
    for id in idx.iter_ids() {
        if let Some(e) = idx.entry(id) {
            *fid_count.entry(e.file_id).or_insert(0u32) += 1;
        }
    }
    let mut files: Vec<EntryId> = idx
        .iter_ids()
        .filter(|&id| {
            idx.entry(id).is_some_and(|e| !e.flags.contains(EntryFlags::DIR) && fid_count[&e.file_id] == 1)
        })
        .collect();
    for k in (1..files.len()).rev() {
        files.swap(k, r.below(k as u64 + 1) as usize);
    }
    let parents: Vec<EntryId> =
        dirs.iter().copied().filter(|&d| idx.entry(d).is_some_and(|e| e.file_id != FileId::NONE && fid_count[&e.file_id] == 1)).collect();
    let fid_of = |id: EntryId| idx.entry(id).map(|e| e.file_id).unwrap_or(FileId::NONE);
    let mut changes = Vec::new();
    for k in 0..100_000u64 {
        let target = files[(k as usize) % files.len().max(1)];
        let parent = parents[r.below(parents.len() as u64) as usize];
        changes.push(match k % 4 {
            0 => FsChange::Created {
                parent: Locator::Id(fid_of(parent)),
                name: format!("new_{k}.tmp"),
                entry: Entry::file(k, 4096),
            },
            1 => FsChange::Resized { target: Locator::Id(fid_of(target)), logical: k * 3, allocated: 8192, modified: 0 },
            2 => FsChange::Renamed {
                target: Locator::Id(fid_of(target)),
                new_parent: Locator::Id(fid_of(parent)),
                new_name: format!("renamed_{k}.txt"),
            },
            _ => FsChange::Deleted { target: Locator::Id(fid_of(target)) },
        });
    }
    if std::env::var_os("BENCH_DEBUG").is_some() {
        let mut probe = idx.clone();
        for (k, c) in changes.iter().enumerate() {
            if matches!(probe.apply(c), dirscape_core::ApplyOutcome::Unresolved) {
                println!("unresolved #{k}: {c:?}");
            }
        }
    }
    let t = Instant::now();
    let summary = idx.apply_all(&changes);
    let apply = t.elapsed();
    println!(
        "apply 100k changes (create/resize/rename/delete by file id): {:.0} ms ({:.2} us/change; {} applied, {} unresolved)",
        ms(apply),
        apply.as_secs_f64() * 1e6 / changes.len() as f64,
        summary.applied,
        summary.unresolved
    );

    // ---- search -----------------------------------------------------------------------------
    let some_dir = idx.path(dirs[dirs.len() / 3]).unwrap_or_default();
    let queries: Vec<String> = vec![
        "report".into(),
        "repo".into(),
        "invoice final".into(),
        "\"budget summary\"".into(),
        "ext:pdf".into(),
        "ext:jpg;png".into(),
        "*.rs".into(),
        "startswith:readme".into(),
        "endswith:.log".into(),
        "exact:license.md".into(),
        "regex:^img_?\\d+".into(),
        "regex:\"(draft|final).*\\.docx$\"".into(),
        "size:>1gb".into(),
        "report size:>1mb modified:<30d".into(),
        "photo !ext:jpg".into(),
        "type:dir node_modules".into(),
        "renamed_".into(),
        "straße".into(),
        "case:Résumé".into(),
        format!("in:\"{}\"", some_dir.display()),
        format!("in:\"{}\" ext:txt", some_dir.display()),
        if cfg!(windows) { "path:\"\\src\\\"".into() } else { "path:\"/src/\"".into() },
        "dupe: size:>100mb".into(),
        "zzzzqqq".into(),
        "attr:h ext:dat".into(),
    ];
    let mut opts = SearchOptions::new(1_735_000_000_000_000);
    opts.limit = 100;
    let cancel = CancelToken::new();
    let mut all = Vec::new();
    println!("{:<44} {:>10} {:>9} {:>9}", "query", "matches", "p50 ms", "max ms");
    for q in &queries {
        let parsed = parse(q).expect("query");
        let _ = search(&[&idx], &parsed, &opts, &cancel).expect("warm-up");
        let mut times = Vec::new();
        let mut total = 0;
        for _ in 0..15 {
            let t = Instant::now();
            let res = search(&[&idx], &parsed, &opts, &cancel).expect("search");
            times.push(t.elapsed());
            total = res.total_matches;
        }
        all.extend(times.iter().copied());
        let p50 = pct(&mut times, 0.5);
        let max = *times.iter().max().unwrap_or(&Duration::ZERO);
        let label: String = q.chars().take(44).collect();
        println!("{label:<44} {total:>10} {:>9.2} {:>9.2}", ms(p50), ms(max));
    }
    println!(
        "search over {} queries x 15 runs: p50 {:.2} ms, p99 {:.2} ms",
        queries.len(),
        ms(pct(&mut all.clone(), 0.5)),
        ms(pct(&mut all, 0.99))
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&scratch);
}
