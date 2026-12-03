//! Portable parallel directory-walk scanner: works on any OS and filesystem without privileges.
//!
//! One rayon task per directory (work stealing balances wide and deep trees). Each task lists
//! its directory, decides which children to descend, sends ONE message `(task id, children)` to
//! the scanning thread and only then spawns tasks for its subdirectories. Because a parent's
//! send happens before its children exist, the channel always delivers a directory's message
//! before its children's messages, so the scanning thread (the only owner of the
//! `IndexBuilder`) can add every child with `IndexBuilder::add` under an already known parent.
//!
//! Listing per OS:
//! * Windows: `dirscape_scan_win::Lister` (`GetFileInformationByHandleEx` with
//!   `FileIdBothDirectoryInfo`, which gives allocated size, file id and reparse tag in one call;
//!   `FindFirstFileExW` with `FIND_FIRST_EX_LARGE_FETCH` where that class is unsupported).
//! * Unix: `std::fs::read_dir` + `DirEntry::metadata` (an `fstatat` without following links).

use dirscape_core::{
    CancelToken, Entry, EntryFlags, EntryId, Error, IndexBuilder, Result, ScanContext, ScanIssue,
    ScanPhase, ScanProgress, ScanReport, Scanner, ScannerKind,
};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct WalkScanner;

impl WalkScanner {
    pub fn new() -> Self {
        WalkScanner
    }
}

const MAX_ISSUES: usize = 100;

/// One listed child.
#[derive(Clone, Debug)]
pub(crate) struct Child {
    pub name: String,
    pub entry: Entry,
    /// A real directory (not a link or junction) that may be listed next.
    pub dir: bool,
    /// Device of the child (Unix); 0 where unknown.
    pub dev: u64,
    /// The child could not be inspected (it is still listed, flagged UNREADABLE).
    pub error: Option<String>,
}

/// Per-OS directory listing. `&self` is shared by every worker thread.
pub(crate) trait DirLister: Sync {
    type Buf: Send;
    fn new_buf(&self) -> Self::Buf;
    /// The root's own entry and device.
    fn root(&self, root: &Path) -> io::Result<(Entry, u64)>;
    /// List `dir` into `out` (cleared first).
    fn list(&self, dir: &Path, buf: &mut Self::Buf, out: &mut Vec<Child>) -> io::Result<()>;
}

// ---------------------------------------------------------------------------------------------
// Windows lister
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
mod os {
    use super::*;
    use dirscape_scan_win::{ListBuf, Lister, WalkChild};

    pub(crate) struct WinLister {
        inner: Lister,
    }

    pub(crate) struct WinBuf {
        list: ListBuf,
        tmp: Vec<WalkChild>,
    }

    impl DirLister for WinLister {
        type Buf = WinBuf;
        fn new_buf(&self) -> WinBuf {
            WinBuf { list: ListBuf::new(), tmp: Vec::new() }
        }
        fn root(&self, root: &Path) -> io::Result<(Entry, u64)> {
            if !std::fs::metadata(root)?.is_dir() {
                return Err(io::Error::new(io::ErrorKind::NotADirectory, format!("not a directory: {}", root.display())));
            }
            Ok((self.inner.root_entry(root)?, 0))
        }
        fn list(&self, dir: &Path, buf: &mut WinBuf, out: &mut Vec<Child>) -> io::Result<()> {
            out.clear();
            self.inner.list(dir, &mut buf.list, &mut buf.tmp)?;
            out.extend(buf.tmp.drain(..).map(|c| {
                // Volume mount points are leaves for the lister; the walk may still cross
                // into them when `cross_filesystems` is set (dev 1 marks "other volume").
                let mount = c.entry.flags.contains(EntryFlags::MOUNT_POINT);
                Child {
                    dir: c.descend || mount,
                    dev: u64::from(mount),
                    name: c.name,
                    entry: c.entry,
                    error: None,
                }
            }));
            Ok(())
        }
    }

    pub(crate) fn lister(root: &Path) -> WinLister {
        WinLister { inner: Lister::for_root(root) }
    }
}

// ---------------------------------------------------------------------------------------------
// Std (Unix and anything else) lister
// ---------------------------------------------------------------------------------------------

#[cfg(not(windows))]
mod os {
    use super::*;
    use dirscape_core::util::system_time_to_micros;
    use std::fs::{self, Metadata};

    pub(crate) struct StdLister;

    fn lossy_name(os: &std::ffi::OsStr) -> (String, bool) {
        match os.to_str() {
            Some(s) => (s.to_string(), false),
            None => (os.to_string_lossy().into_owned(), true),
        }
    }

    /// Entry for one object from its `lstat` metadata.
    pub(crate) fn entry_from_metadata(md: &Metadata, name: &str) -> Entry {
        let mut e = if md.is_dir() { Entry::dir() } else { Entry::file(md.len(), md.len()) };
        e.modified = md.modified().map(system_time_to_micros).unwrap_or(0);
        e.created = md.created().map(system_time_to_micros).unwrap_or(0);
        if md.file_type().is_symlink() {
            e.flags.insert(EntryFlags::SYMLINK);
        }
        if name.starts_with('.') {
            e.flags.insert(EntryFlags::HIDDEN);
        }
        platform_fill(&mut e, md);
        e
    }

    #[cfg(unix)]
    fn platform_fill(e: &mut Entry, md: &Metadata) {
        use dirscape_core::FileId;
        use dirscape_core::util::unix_to_micros;
        use std::os::unix::fs::MetadataExt;
        e.file_id = FileId::new(md.ino(), md.dev());
        e.nlink = u32::try_from(md.nlink()).unwrap_or(u32::MAX);
        if !md.is_dir() && md.nlink() > 1 {
            e.flags.insert(EntryFlags::HARDLINKED);
        }
        e.modified = unix_to_micros(md.mtime(), md.mtime_nsec().clamp(0, 999_999_999) as u32);
        e.allocated = md.blocks().saturating_mul(512);
        if md.is_dir() {
            e.logical = 0;
            e.allocated = 0;
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::macos::fs::MetadataExt as MacExt;
            const UF_HIDDEN: u32 = 0x8000;
            const SF_DATALESS: u32 = 0x4000_0000;
            let fl = MacExt::st_flags(md);
            if fl & UF_HIDDEN != 0 {
                e.flags.insert(EntryFlags::HIDDEN);
            }
            if fl & SF_DATALESS != 0 {
                e.flags.insert(EntryFlags::CLOUD_ONLY);
                e.allocated = 0;
            }
        }
    }

    #[cfg(not(unix))]
    fn platform_fill(e: &mut Entry, md: &Metadata) {
        if md.is_dir() {
            e.logical = 0;
            e.allocated = 0;
        }
    }

    #[cfg(unix)]
    fn dev_of(md: &Metadata) -> u64 {
        use std::os::unix::fs::MetadataExt;
        md.dev()
    }
    #[cfg(not(unix))]
    fn dev_of(_md: &Metadata) -> u64 {
        0
    }

    impl DirLister for StdLister {
        type Buf = ();
        fn new_buf(&self) {}
        fn root(&self, root: &Path) -> io::Result<(Entry, u64)> {
            let md = fs::metadata(root)?;
            if !md.is_dir() {
                return Err(io::Error::new(io::ErrorKind::NotADirectory, format!("not a directory: {}", root.display())));
            }
            let mut e = entry_from_metadata(&md, "");
            e.flags.insert(EntryFlags::DIR);
            e.flags.remove(EntryFlags::SYMLINK);
            Ok((e, dev_of(&md)))
        }
        fn list(&self, dir: &Path, _buf: &mut (), out: &mut Vec<Child>) -> io::Result<()> {
            out.clear();
            for item in fs::read_dir(dir)? {
                // A failing iterator step is an error for the directory as a whole only when
                // nothing at all could be read; otherwise skip the one bad entry.
                let item = match item {
                    Ok(i) => i,
                    Err(e) if out.is_empty() => return Err(e),
                    Err(_) => continue,
                };
                let (name, lossy) = lossy_name(&item.file_name());
                let child = match item.metadata() {
                    Ok(md) => {
                        let mut entry = entry_from_metadata(&md, &name);
                        if lossy {
                            entry.flags.insert(EntryFlags::LOSSY_NAME);
                        }
                        Child { dir: md.is_dir(), dev: dev_of(&md), name, entry, error: None }
                    }
                    Err(e) => {
                        let mut entry = Entry::file(0, 0);
                        entry.flags.insert(EntryFlags::UNREADABLE);
                        if lossy {
                            entry.flags.insert(EntryFlags::LOSSY_NAME);
                        }
                        Child { dir: false, dev: 0, name, entry, error: Some(e.to_string()) }
                    }
                };
                out.push(child);
            }
            Ok(())
        }
    }

    pub(crate) fn lister(_root: &Path) -> StdLister {
        StdLister
    }
}

// ---------------------------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------------------------

struct Job {
    id: usize,
    path: PathBuf,
    depth: u32,
    dev: u64,
}

struct Listed {
    child: Child,
    /// Task id when this child directory will be listed.
    task: Option<usize>,
}

struct Msg {
    task: usize,
    path: PathBuf,
    result: io::Result<Vec<Listed>>,
}

struct Shared<'a, L: DirLister> {
    lister: &'a L,
    cancel: CancelToken,
    next_id: AtomicUsize,
    exclude: &'a [PathBuf],
    max_depth: Option<u32>,
    cross: bool,
    /// Windows reports mount points by flag, Unix by device number.
    dev_by_flag: bool,
}

fn run_dir<'s, L: DirLister>(s: &rayon::Scope<'s>, sh: &'s Shared<'s, L>, tx: mpsc::Sender<Msg>, job: Job) {
    if sh.cancel.is_cancelled() {
        return;
    }
    thread_local! {
        static SCRATCH: std::cell::RefCell<Vec<Child>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let mut buf = sh.lister.new_buf();
    let mut raw = SCRATCH.with(|c| std::mem::take(&mut *c.borrow_mut()));
    let listed = sh.lister.list(&job.path, &mut buf, &mut raw);
    let mut subdirs = Vec::new();
    let result = listed.map(|()| {
        let mut out = Vec::with_capacity(raw.len());
        for mut c in raw.drain(..) {
            let path = job.path.join(&c.name);
            if !sh.exclude.is_empty() && sh.exclude.iter().any(|x| path.starts_with(x)) {
                continue;
            }
            let mut descend = c.dir;
            if descend {
                let other_fs = if sh.dev_by_flag { c.dev != 0 } else { c.dev != job.dev };
                if other_fs {
                    c.entry.flags.insert(EntryFlags::MOUNT_POINT);
                    descend = sh.cross;
                }
            }
            if descend && sh.max_depth.is_some_and(|m| job.depth + 1 > m) {
                descend = false;
            }
            let task = descend.then(|| sh.next_id.fetch_add(1, Ordering::Relaxed));
            if let Some(id) = task {
                let dev = if sh.dev_by_flag { 0 } else { c.dev };
                subdirs.push(Job { id, path, depth: job.depth + 1, dev });
            }
            out.push(Listed { child: c, task });
        }
        out
    });
    SCRATCH.with(|c| *c.borrow_mut() = raw);
    let ok = result.is_ok();
    // The parent's message must be sent BEFORE any child task exists (ordering guarantee).
    if tx.send(Msg { task: job.id, path: job.path, result }).is_err() || !ok {
        return;
    }
    for sub in subdirs {
        let tx = tx.clone();
        s.spawn(move |s| run_dir(s, sh, tx, sub));
    }
}

/// Walk `root` with `lister` into `builder`.
pub(crate) fn walk_with<L: DirLister>(
    lister: &L,
    dev_by_flag: bool,
    root: &Path,
    builder: &mut IndexBuilder,
    ctx: &ScanContext,
) -> Result<ScanReport> {
    let started = Instant::now();
    ctx.cancel.check()?;
    let (root_entry, root_dev) = lister.root(root).map_err(|e| {
        if e.kind() == io::ErrorKind::NotADirectory { Error::other(e.to_string()) } else { Error::Io(e) }
    })?;
    builder.set_root_entry(root_entry);

    let threads = ctx
        .options
        .threads
        .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8))
        .max(1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("dirscape-walk-{i}"))
        .build()
        .map_err(|e| Error::other(format!("walk thread pool: {e}")))?;

    let sh = Shared {
        lister,
        cancel: ctx.cancel.clone(),
        next_id: AtomicUsize::new(1),
        exclude: &ctx.options.exclude,
        max_depth: ctx.options.max_depth,
        cross: ctx.options.cross_filesystems,
        dev_by_flag,
    };

    let mut count: u64 = 1;
    let mut bytes: u64 = 0;
    let mut skipped: u64 = 0;
    let mut issues: Vec<ScanIssue> = Vec::new();
    let mut note = |skipped: &mut u64, path: &Path, msg: String| {
        *skipped += 1;
        if issues.len() < MAX_ISSUES {
            issues.push(ScanIssue { path: path.to_path_buf(), message: msg });
        }
    };
    // Task id -> the directory's EntryId (task 0 is the root).
    let mut ids: Vec<EntryId> = vec![EntryId::ROOT];
    let mut last_report = Instant::now();

    let (tx, rx) = mpsc::channel::<Msg>();
    pool.in_place_scope(|s| {
        // The root (depth 0) is always listed.
        let job = Job { id: 0, path: root.to_path_buf(), depth: 0, dev: root_dev };
        let shr = &sh;
        s.spawn(move |s| run_dir(s, shr, tx, job));
        loop {
            let msg = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(m) => m,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if ctx.cancel.is_cancelled() {
                        // Tasks see the flag and stop; keep draining until they are gone.
                        continue;
                    }
                    if last_report.elapsed() >= Duration::from_millis(100) {
                        last_report = Instant::now();
                        ctx.progress.report(&ScanProgress {
                            phase: ScanPhase::Enumerating,
                            entries: count,
                            bytes,
                            errors: skipped,
                            current: None,
                        });
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            if ctx.cancel.is_cancelled() {
                continue;
            }
            let Some(&parent) = ids.get(msg.task) else {
                // Cannot happen (parents are always delivered first); never panic on it.
                note(&mut skipped, &msg.path, "internal: directory delivered before its parent".into());
                continue;
            };
            match msg.result {
                Ok(children) => {
                    for l in children {
                        if let Some(err) = &l.child.error {
                            note(&mut skipped, &msg.path.join(&l.child.name), err.clone());
                        }
                        bytes = bytes.saturating_add(l.child.entry.logical);
                        let id = builder.add(parent, &l.child.name, l.child.entry);
                        count += 1;
                        if let Some(t) = l.task {
                            if ids.len() <= t {
                                ids.resize(t + 1, EntryId::ROOT);
                            }
                            ids[t] = id;
                        }
                    }
                }
                Err(e) => note(&mut skipped, &msg.path, e.to_string()),
            }
            if last_report.elapsed() >= Duration::from_millis(100) {
                last_report = Instant::now();
                ctx.progress.report(&ScanProgress {
                    phase: ScanPhase::Enumerating,
                    entries: count,
                    bytes,
                    errors: skipped,
                    current: Some(msg.path),
                });
            }
        }
    });
    ctx.cancel.check()?;

    ctx.progress.report(&ScanProgress {
        phase: ScanPhase::Finishing,
        entries: count,
        bytes,
        errors: skipped,
        current: None,
    });
    Ok(ScanReport {
        scanner: ScannerKind::Walk,
        entries: count,
        elapsed: started.elapsed(),
        skipped,
        issues,
        start_cursor: None,
    })
}

impl Scanner for WalkScanner {
    fn kind(&self) -> ScannerKind {
        ScannerKind::Walk
    }

    fn scan(&self, root: &Path, builder: &mut IndexBuilder, ctx: &ScanContext) -> Result<ScanReport> {
        let lister = os::lister(root);
        walk_with(&lister, cfg!(windows), root, builder, ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirscape_core::{Probe, ScanOptions, VolumeId};
    use std::fs;

    fn scan(root: &Path, opts: ScanOptions) -> (dirscape_core::Index, ScanReport) {
        let info = Probe::fallback(root).volume_info(VolumeId(1), root);
        let mut b = IndexBuilder::new(info);
        let mut ctx = ScanContext::new();
        ctx.options = opts;
        let report = WalkScanner::new().scan(root, &mut b, &ctx).unwrap();
        (b.finish().unwrap(), report)
    }

    #[test]
    fn walks_a_temp_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/one.txt"), vec![0u8; 1000]).unwrap();
        fs::write(root.join("a/b/two.bin"), vec![0u8; 5000]).unwrap();
        fs::write(root.join("top.txt"), b"hello").unwrap();

        let (idx, report) = scan(root, ScanOptions::default());
        assert_eq!(report.skipped, 0);
        assert_eq!(report.entries, 6, "root + a + b + 3 files");
        let t = idx.totals(EntryId::ROOT).unwrap();
        assert_eq!(t.logical, 1000 + 5000 + 5);
        assert_eq!(t.files, 3);
        assert_eq!(t.dirs, 2);
        let two = idx.lookup(&root.join("a").join("b").join("two.bin")).unwrap();
        assert_eq!(idx.entry(two).unwrap().logical, 5000);
        assert!(idx.entry(two).unwrap().allocated >= 5000);
    }

    #[test]
    fn cancel_is_honored() {
        let tmp = tempfile::tempdir().unwrap();
        let info = Probe::fallback(tmp.path()).volume_info(VolumeId(1), tmp.path());
        let mut b = IndexBuilder::new(info);
        let ctx = ScanContext::new();
        ctx.cancel.cancel();
        let err = WalkScanner::new().scan(tmp.path(), &mut b, &ctx).unwrap_err();
        assert!(matches!(err, Error::Cancelled));
    }

    #[test]
    fn wide_and_deep_tree_matches_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // 20 wide directories with 15 files each, plus one chain 60 deep.
        for d in 0..20 {
            let dir = root.join(format!("w{d:02}"));
            fs::create_dir(&dir).unwrap();
            for f in 0..15 {
                fs::write(dir.join(format!("f{f}.dat")), vec![1u8; d * 10 + f]).unwrap();
            }
        }
        let mut deep = root.join("deep");
        for i in 0..60 {
            deep = deep.join(format!("d{i}"));
        }
        // Windows paths beyond MAX_PATH are fine: the lister uses \\?\ paths.
        fs::create_dir_all(&deep).unwrap_or_else(|_| fs::create_dir_all(root.join("deep")).unwrap());
        let made_deep = deep.exists();
        let (idx, report) = scan(root, ScanOptions { threads: Some(4), ..ScanOptions::default() });
        assert_eq!(report.skipped, 0);
        let t = idx.totals(EntryId::ROOT).unwrap();
        assert_eq!(t.files, 300);
        let expected: u64 = (0..20u64).map(|d| (0..15u64).map(|f| d * 10 + f).sum::<u64>()).sum();
        assert_eq!(t.logical, expected);
        if made_deep {
            assert_eq!(t.dirs, 20 + 1 + 60);
            assert!(idx.lookup(&deep).is_some());
        }
    }

    #[test]
    fn exclude_and_max_depth() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("keep/inner")).unwrap();
        fs::create_dir_all(root.join("skip/inner")).unwrap();
        fs::write(root.join("keep/inner/x.txt"), b"xx").unwrap();
        fs::write(root.join("keep/y.txt"), b"y").unwrap();
        fs::write(root.join("skip/z.txt"), b"zzz").unwrap();

        let (idx, _) = scan(root, ScanOptions { exclude: vec![root.join("skip")], ..ScanOptions::default() });
        assert!(idx.lookup(&root.join("skip")).is_none());
        assert!(idx.lookup(&root.join("keep").join("inner").join("x.txt")).is_some());

        // max_depth 1: the root (0) and its child directories (1) are listed, nothing deeper.
        let (idx, _) = scan(root, ScanOptions { max_depth: Some(1), ..ScanOptions::default() });
        assert!(idx.lookup(&root.join("keep").join("y.txt")).is_some());
        assert!(idx.lookup(&root.join("keep").join("inner")).is_some());
        assert!(idx.lookup(&root.join("keep").join("inner").join("x.txt")).is_none());

        // max_depth 0: only the root's own children.
        let (idx, _) = scan(root, ScanOptions { max_depth: Some(0), ..ScanOptions::default() });
        assert_eq!(idx.child_count(EntryId::ROOT), 2);
        assert!(idx.lookup(&root.join("keep").join("y.txt")).is_none());
    }

    #[test]
    fn not_a_directory_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("file.txt");
        fs::write(&f, b"1").unwrap();
        let info = Probe::fallback(&f).volume_info(VolumeId(1), &f);
        let mut b = IndexBuilder::new(info);
        assert!(WalkScanner::new().scan(&f, &mut b, &ScanContext::new()).is_err());
        let missing = tmp.path().join("nope");
        let mut b = IndexBuilder::new(Probe::fallback(&missing).volume_info(VolumeId(1), &missing));
        assert!(WalkScanner::new().scan(&missing, &mut b, &ScanContext::new()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_leaves_and_hard_links_share_an_id() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("real")).unwrap();
        fs::write(root.join("real/data.bin"), vec![7u8; 10_000]).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        fs::hard_link(root.join("real/data.bin"), root.join("hard.bin")).unwrap();
        fs::write(root.join(".hidden"), b"h").unwrap();

        let (idx, report) = scan(root, ScanOptions::default());
        assert_eq!(report.skipped, 0);
        let link = idx.lookup(&root.join("link")).unwrap();
        let le = idx.entry(link).unwrap();
        assert!(le.flags.contains(EntryFlags::SYMLINK));
        assert!(!le.is_dir());
        assert!(idx.lookup(&root.join("link").join("data.bin")).is_none());
        let a = idx.entry(idx.lookup(&root.join("real/data.bin")).unwrap()).unwrap();
        let b = idx.entry(idx.lookup(&root.join("hard.bin")).unwrap()).unwrap();
        assert_eq!(a.file_id, b.file_id);
        assert!(a.flags.contains(EntryFlags::HARDLINKED));
        assert_eq!(a.nlink, 2);
        let h = idx.entry(idx.lookup(&root.join(".hidden")).unwrap()).unwrap();
        assert!(h.flags.contains(EntryFlags::HIDDEN));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_is_reported_not_fatal() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("locked")).unwrap();
        fs::write(root.join("locked/secret"), b"s").unwrap();
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let (idx, report) = scan(root, ScanOptions::default());
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(idx.lookup(&root.join("locked")).is_some());
        // Root can read anything; only check the error path when it actually failed.
        if report.skipped > 0 {
            assert!(report.issues.iter().any(|i| i.path.ends_with("locked")));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_junction_is_a_leaf_and_ids_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("real")).unwrap();
        fs::write(root.join("real/data.bin"), vec![7u8; 10_000]).unwrap();
        fs::hard_link(root.join("real/data.bin"), root.join("hard.bin")).unwrap();
        // Junctions need no privilege (unlike symlinks): mklink /J.
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(root.join("junc"))
            .arg(root.join("real"))
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        let (idx, report) = scan(root, ScanOptions::default());
        assert_eq!(report.skipped, 0);
        let a = idx.entry(idx.lookup(&root.join("real").join("data.bin")).unwrap()).unwrap();
        let b = idx.entry(idx.lookup(&root.join("hard.bin")).unwrap()).unwrap();
        assert!(a.allocated >= 10_000);
        if !a.file_id.is_none() {
            assert_eq!(a.file_id, b.file_id, "hard links share the NTFS file id");
        }
        if made {
            let j = idx.entry(idx.lookup(&root.join("junc")).unwrap()).unwrap();
            assert!(j.flags.intersects(EntryFlags::SYMLINK | EntryFlags::REPARSE_POINT));
            assert!(idx.lookup(&root.join("junc").join("data.bin")).is_none());
        }
    }
}
