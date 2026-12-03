//! Scanner facade: picks the best `Scanner` and `ChangeFeed` for a path and the current
//! privileges. Owner: scan-win agent (together with `dirscape-scan-win`).
//!
//! Callers (service, CLI fallback, UI fallback) use ONLY this crate, never an OS crate directly.
//! The OS crates are wired in with target-specific dependencies; each exports the same three
//! functions (`probe`, `best_scanner`, `open_feed`), selected here with `cfg(target_os)`.
//!
//! Recommended build sequence (the service does this; see docs/contracts.md "Index lifecycle"):
//! 1. `probe(root)` -> `Probe::volume_info(...)` -> `IndexBuilder::new(info)`
//! 2. `open_change_feed(root, None, policy)` BEFORE scanning, so changes made during the scan
//!    are buffered by the feed (replaying them is safe: `FsChange::Created` is an upsert)
//! 3. `choose_scanner(root, policy).scan(root, &mut builder, &ctx)`
//! 4. `builder.finish()`, `feed.attach(&index)`, store `feed.current_cursor()` captured in (2)
//!    into `index.meta_mut().cursor`, then loop `feed.next_batch(...)` -> `index.apply_all`.

pub mod walk;

pub use walk::WalkScanner;

use dirscape_core::{
    ChangeCursor, Error, IndexBuilder, OpenedFeed, Probe, Result, ScanContext, ScanIssue,
    ScanReport, Scanner, ScannerKind, VolumeId, VolumeInfo,
};
use std::path::Path;

/// What the caller allows.
#[derive(Clone, Debug)]
pub struct ScanPolicy {
    /// Allow scanners/feeds that need admin/root (raw MFT, USN, fanotify). They are still only
    /// used when the process actually has the rights; this flag can only turn them OFF.
    pub allow_privileged: bool,
    /// Force a specific scanner (benchmarks, tests). `None` = best available.
    pub force: Option<ScannerKind>,
}

impl Default for ScanPolicy {
    fn default() -> Self {
        ScanPolicy { allow_privileged: true, force: None }
    }
}

/// Probe the filesystem that contains `root`.
pub fn probe(root: &Path) -> Probe {
    #[cfg(windows)]
    {
        dirscape_scan_win::probe(root)
    }
    #[cfg(target_os = "macos")]
    {
        dirscape_scan_mac::probe(root)
    }
    #[cfg(target_os = "linux")]
    {
        dirscape_scan_linux::probe(root)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Probe::fallback(root)
    }
}

/// `VolumeInfo` for an index rooted at `root`.
pub fn volume_info(root: &Path, id: VolumeId) -> VolumeInfo {
    probe(root).volume_info(id, root)
}

/// The scanner to use for `root` under `policy`. Never fails: the walk scanner is the floor.
pub fn choose_scanner(root: &Path, policy: &ScanPolicy) -> Box<dyn Scanner> {
    if policy.force == Some(ScannerKind::Walk) {
        return Box::new(WalkScanner::new());
    }
    #[cfg(windows)]
    let best = dirscape_scan_win::best_scanner(root, policy.allow_privileged);
    #[cfg(target_os = "macos")]
    let best = dirscape_scan_mac::best_scanner(root, policy.allow_privileged);
    #[cfg(target_os = "linux")]
    let best = dirscape_scan_linux::best_scanner(root, policy.allow_privileged);
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    let best: Option<Box<dyn Scanner>> = {
        let _ = root;
        None
    };
    match best {
        // A forced scanner fails loudly; the best-available one falls back to the walk.
        Some(s) if policy.force == Some(s.kind()) => s,
        Some(s) if policy.force.is_none() => Box::new(WithWalkFallback { primary: s }),
        _ => Box::new(WalkScanner::new()),
    }
}

/// Runs the primary (privileged) scanner and, when it fails before adding anything, the walk.
/// A raw-volume scanner can fail for reasons a probe cannot see (volume locked, odd geometry,
/// security software blocking the handle); the user should still get a full index.
struct WithWalkFallback {
    primary: Box<dyn Scanner>,
}

impl Scanner for WithWalkFallback {
    fn kind(&self) -> ScannerKind {
        self.primary.kind()
    }

    fn scan(&self, root: &Path, builder: &mut IndexBuilder, ctx: &ScanContext) -> Result<ScanReport> {
        match self.primary.scan(root, builder, ctx) {
            Ok(r) => Ok(r),
            Err(Error::Cancelled) => Err(Error::Cancelled),
            Err(e) if builder.len() <= 1 => {
                let mut r = WalkScanner::new().scan(root, builder, ctx)?;
                if r.issues.len() < 100 {
                    r.issues.insert(
                        0,
                        ScanIssue {
                            path: root.to_path_buf(),
                            message: format!("{:?} scanner failed, used the directory walk: {e}", self.primary.kind()),
                        },
                    );
                }
                Ok(r)
            }
            Err(e) => Err(e),
        }
    }
}

/// Open the best live change feed for `root`, resuming from `resume` when the feed supports it.
/// `Ok(None)` = no live feed available (the index is refreshed by rescans).
pub fn open_change_feed(
    root: &Path,
    resume: Option<&ChangeCursor>,
    policy: &ScanPolicy,
) -> Result<Option<OpenedFeed>> {
    #[cfg(windows)]
    {
        dirscape_scan_win::open_feed(root, resume, policy.allow_privileged)
    }
    #[cfg(target_os = "macos")]
    {
        dirscape_scan_mac::open_feed(root, resume, policy.allow_privileged)
    }
    #[cfg(target_os = "linux")]
    {
        dirscape_scan_linux::open_feed(root, resume, policy.allow_privileged)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = (root, resume, policy);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_to_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let s = choose_scanner(tmp.path(), &ScanPolicy { allow_privileged: false, force: None });
        // Unprivileged: never a scanner that needs admin/root (OS crates may still offer an
        // unprivileged fast path such as statx or getattrlistbulk).
        assert!(
            !matches!(s.kind(), ScannerKind::WindowsMft | ScannerKind::WindowsUsnEnum),
            "{:?}",
            s.kind()
        );
        #[cfg(windows)]
        assert_eq!(s.kind(), ScannerKind::Walk);
        let forced = choose_scanner(tmp.path(), &ScanPolicy { allow_privileged: true, force: Some(ScannerKind::Walk) });
        assert_eq!(forced.kind(), ScannerKind::Walk);
        let mut b = IndexBuilder::new(volume_info(tmp.path(), VolumeId(1)));
        s.scan(tmp.path(), &mut b, &ScanContext::new()).unwrap();
        let info = volume_info(tmp.path(), VolumeId(1));
        assert_eq!(info.root_path, tmp.path());
        assert!(!info.key.is_empty());
    }

    struct Failing;
    impl Scanner for Failing {
        fn kind(&self) -> ScannerKind {
            ScannerKind::WindowsMft
        }
        fn scan(&self, _: &Path, _: &mut IndexBuilder, _: &ScanContext) -> Result<ScanReport> {
            Err(Error::other("volume locked"))
        }
    }

    #[test]
    fn failing_primary_falls_back_to_walk() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"abc").unwrap();
        let s = WithWalkFallback { primary: Box::new(Failing) };
        assert_eq!(s.kind(), ScannerKind::WindowsMft);
        let mut b = IndexBuilder::new(volume_info(tmp.path(), VolumeId(1)));
        let r = s.scan(tmp.path(), &mut b, &ScanContext::new()).unwrap();
        assert_eq!(r.scanner, ScannerKind::Walk);
        assert_eq!(r.entries, 2);
        assert!(r.issues[0].message.contains("volume locked"));
        let ctx = ScanContext::new();
        ctx.cancel.cancel();
        let mut b = IndexBuilder::new(volume_info(tmp.path(), VolumeId(1)));
        assert!(matches!(s.scan(tmp.path(), &mut b, &ctx), Err(Error::Cancelled)));
    }

    #[test]
    fn probe_and_feed_never_need_privileges() {
        let tmp = tempfile::tempdir().unwrap();
        let p = probe(tmp.path());
        assert!(!p.volume_key.is_empty());
        let policy = ScanPolicy { allow_privileged: false, force: None };
        // Either a feed or none, never an error, without admin/root.
        let _ = open_change_feed(tmp.path(), None, &policy).unwrap();
    }

    /// The documented build sequence end to end, unelevated: open the feed, walk, attach, then
    /// make changes on disk and see them arrive and apply. On Windows this exercises
    /// `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` on the temp volume.
    #[cfg(windows)]
    #[test]
    fn live_usn_feed_sees_changes_unelevated() {
        use dirscape_core::{FeedStart, FsChange};
        use std::time::{Duration, Instant};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("sub")).unwrap();
        let policy = ScanPolicy { allow_privileged: false, force: None };
        let Some(mut opened) = open_change_feed(root, None, &policy).unwrap() else {
            eprintln!("no USN feed on this volume; skipped");
            return;
        };
        assert_eq!(opened.start, FeedStart::Fresh);
        let mut b = IndexBuilder::new(volume_info(root, VolumeId(1)));
        choose_scanner(root, &policy).scan(root, &mut b, &ScanContext::new()).unwrap();
        let mut idx = b.finish().unwrap();
        opened.feed.attach(&idx).unwrap();
        let cursor0 = opened.feed.current_cursor();

        std::fs::write(root.join("sub").join("new.txt"), vec![9u8; 12_345]).unwrap();
        std::fs::rename(root.join("sub").join("new.txt"), root.join("moved.txt")).unwrap();
        let cancel = dirscape_core::CancelToken::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            let batch = opened.feed.next_batch(Duration::from_millis(300), &cancel).unwrap();
            idx.apply_all(&batch.changes);
            seen.extend(batch.changes);
            if let Some(id) = idx.lookup(&root.join("moved.txt"))
                && idx.entry(id).is_some_and(|e| e.logical == 12_345) {
                    break;
                }
        }
        let moved = idx.lookup(&root.join("moved.txt"));
        assert!(moved.is_some(), "changes seen: {seen:#?}");
        assert_eq!(idx.entry(moved.unwrap()).unwrap().logical, 12_345, "changes seen: {seen:#?}");
        assert!(idx.lookup(&root.join("sub").join("new.txt")).is_none());
        assert!(seen.iter().any(|c| matches!(c, FsChange::Created { .. })));
        assert_ne!(opened.feed.current_cursor(), cursor0, "cursor advances");

        // Resuming from the saved cursor is accepted.
        let again = open_change_feed(root, Some(&opened.feed.current_cursor()), &policy).unwrap().unwrap();
        assert_eq!(again.start, FeedStart::Resumed);
        // A cursor from another journal forces a rescan.
        let bogus = ChangeCursor::from_u64s(&[1, 2]);
        let reset = open_change_feed(root, Some(&bogus), &policy).unwrap().unwrap();
        assert!(matches!(reset.start, FeedStart::Reset(_)));
    }
}
