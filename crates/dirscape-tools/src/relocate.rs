//! Relocate: move a folder to another drive, verify every file by BLAKE3, send the original to
//! the OS trash, optionally leave a junction/symlink behind. Resumable, logged, undoable.
//!
//! Order of operations (every step leaves the data safe if the next one fails):
//!
//! 1. Copy into a sibling staging folder `<to>.dirscape-partial`, each file via
//!    `<name>.dirscape-tmp` and a rename, so a file under its final name inside staging is whole.
//!    Times and permissions are copied. A re-run resumes: files already there with the same size
//!    and time are re-verified (hash) and reused, strays are removed.
//! 2. Verify each file's BLAKE3 against the source (or size when `verify_hash` is off).
//! 3. Anything skipped (unreadable, changed while copying, links on Windows) stops here: the
//!    source stays, the staging folder is kept for a resume, nothing is logged.
//! 4. Rename staging to `to`. Rename the source to `<from>.dirscape-old`, create the link at
//!    `from`, trash the old folder, write the log record. A failure in these last steps rolls
//!    back to "copied only": the source is back in place and the copy at `to` is logged as a
//!    plain copy (undo trashes the copy).
//!
//! A crash between step 4's renames leaves the data in both places, never in neither.

use crate::actionlog::{ActionKind, ActionLog, ActionRecord};
use crate::os;
use crate::util::{self, hash_file, skipped, tree_stats};
use crate::{ActionSource, Result, ToolsError};
use dirscape_core::CancelToken;
use dirscape_proto::SkippedItem;
use dirscape_sys::link::LinkKind;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const STAGING_SUFFIX: &str = ".dirscape-partial";
const TMP_SUFFIX: &str = ".dirscape-tmp";
const OLD_SUFFIX: &str = ".dirscape-old";
/// Free space we insist on keeping beyond the data itself.
const SPACE_MARGIN: u64 = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelocateOptions {
    /// Leave a junction/symlink at the old location.
    pub leave_link: bool,
    /// Verify every file by BLAKE3 before the source is removed.
    pub verify_hash: bool,
    /// After verification, send the source to the OS trash (undo restores it). If false the
    /// source is left in place untouched and no link is created.
    pub remove_source: bool,
}

impl Default for RelocateOptions {
    fn default() -> Self {
        RelocateOptions { leave_link: true, verify_hash: true, remove_source: true }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelocatePlan {
    pub from: PathBuf,
    pub to: PathBuf,
    pub files: u64,
    pub bytes: u64,
    /// Free bytes on the destination volume.
    pub dest_free: u64,
    pub link: Option<LinkKind>,
    /// Reasons it cannot run (not enough space, source in use, same volume...). Empty = ok.
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelocateOutcome {
    /// Empty when nothing was finished (and nothing logged).
    pub action_id: String,
    pub files_copied: u64,
    pub bytes_copied: u64,
    pub verified: bool,
    pub source_removed: bool,
    pub skipped: Vec<SkippedItem>,
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut n = path.file_name().unwrap_or_default().to_os_string();
    n.push(suffix);
    path.with_file_name(n)
}

fn ci() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

fn fold(s: &std::ffi::OsStr) -> String {
    let s = s.to_string_lossy();
    if ci() { s.to_lowercase() } else { s.into_owned() }
}

/// Read-only: size the move and check space and blockers. `to` is the new full path of the
/// folder (its parent must exist).
pub fn plan_relocate(
    from: &Path,
    to: &Path,
    options: &RelocateOptions,
) -> Result<RelocatePlan> {
    let mut blockers = Vec::new();
    let mut warnings = Vec::new();
    for (label, p) in [("source", from), ("destination", to)] {
        if let Err(why) = util::validate_action_path(p) {
            blockers.push(format!("{label} {}: {why}", p.display()));
        }
    }
    let mut source_ok = false;
    match std::fs::symlink_metadata(from) {
        Err(_) => blockers.push(format!("source {} does not exist", from.display())),
        Ok(md) if os::is_link_like(&md) => blockers
            .push("source is a link; relocate the folder it points to instead".to_string()),
        Ok(md) if !md.is_dir() => blockers.push("source is not a folder".to_string()),
        Ok(_) => source_ok = true,
    }
    if std::fs::symlink_metadata(to).is_ok() {
        blockers.push(format!("destination {} already exists", to.display()));
    }
    let parent = to.parent().map(Path::to_path_buf);
    let parent_ok = parent.as_deref().is_some_and(|p| p.is_dir());
    if !parent_ok {
        blockers.push("destination's parent folder does not exist".to_string());
    }
    if util::path_starts_with(to, from, ci()) {
        blockers.push("destination is inside the source".to_string());
    }
    if util::path_starts_with(from, to, ci()) {
        blockers.push("source is inside the destination".to_string());
    }
    let staging = sibling(to, STAGING_SUFFIX);
    let resuming = std::fs::symlink_metadata(&staging).is_ok();
    if resuming {
        warnings.push(format!(
            "a partial copy from an earlier run at {} will be resumed",
            staging.display()
        ));
    }

    let (mut files, mut bytes) = (0, 0);
    if source_ok {
        let st = tree_stats(from);
        files = st.files;
        bytes = st.bytes;
        if st.links > 0 {
            warnings.push(if cfg!(unix) {
                format!("{} symlink(s) will be recreated as symlinks, not followed", st.links)
            } else {
                format!(
                    "{} link or reparse point(s) cannot be copied; the source will be kept",
                    st.links
                )
            });
        }
        if !st.errors.is_empty() {
            warnings.push(format!(
                "{} item(s) are unreadable; they will be skipped and the source kept",
                st.errors.len()
            ));
        }
    }

    let mut dest_free = 0;
    if parent_ok {
        let p = parent.as_deref().unwrap_or(to);
        match os::free_space(p) {
            Ok(free) => {
                dest_free = free;
                let already = if resuming { tree_stats(&staging).bytes } else { 0 };
                let need = bytes.saturating_sub(already).saturating_add(SPACE_MARGIN);
                if need > free {
                    blockers.push(format!(
                        "not enough space on the destination: need {need} bytes, {free} free"
                    ));
                }
            }
            Err(e) => warnings.push(format!("could not read free space on the destination: {e}")),
        }
        if source_ok {
            if let (Ok(a), Ok(b)) = (os::file_identity(from, true), os::file_identity(p, true)) {
                if a.0 == b.0 {
                    warnings.push(
                        "source and destination are on the same volume; no space will be freed"
                            .to_string(),
                    );
                }
            }
        }
    }

    let link = (options.leave_link && options.remove_source)
        .then(dirscape_sys::link::default_link_kind);
    if link.is_some() && cfg!(windows) && to.to_string_lossy().starts_with("\\\\") {
        warnings.push("a junction cannot point at a network share; link creation will fail".into());
    }
    if !options.verify_hash {
        warnings.push("hash verification is off: copies are checked by size only".into());
    }
    Ok(RelocatePlan {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        files,
        bytes,
        dest_free,
        link,
        blockers,
        warnings,
    })
}

/// What one entry of the source looked like when it was copied. The swap compares the source
/// against this again, so a file that changed after its copy was verified is never trashed.
#[derive(Debug)]
enum Seen {
    Dir,
    File { len: u64, mtime: Option<SystemTime>, hash: Option<blake3::Hash> },
    Link(Option<PathBuf>),
    Other,
}

/// Entries keyed by path relative to the source root (the root itself is the empty path).
type Manifest = BTreeMap<PathBuf, Seen>;

enum Recheck {
    Cancelled,
    /// The tree no longer matches, or could not be read; the text says where.
    Changed(String),
}

fn same_seen(a: &Seen, b: &Seen) -> bool {
    match (a, b) {
        (Seen::Dir, Seen::Dir) | (Seen::Other, Seen::Other) => true,
        (Seen::Link(x), Seen::Link(y)) => x == y,
        (
            Seen::File { len: l1, mtime: m1, hash: h1 },
            Seen::File { len: l2, mtime: m2, hash: h2 },
        ) => {
            // A hash is compared when both sides have one (a stat-only look has none).
            l1 == l2 && m1 == m2 && (h1.is_none() || h2.is_none() || h1 == h2)
        }
        _ => false,
    }
}

/// Walk `root` and describe every entry. With `hash`, each file is read and BLAKE3-hashed.
fn scan_tree(root: &Path, hash: bool, cancel: &CancelToken) -> std::result::Result<Manifest, Recheck> {
    let bad = |p: &Path, e: std::io::Error| Recheck::Changed(format!("{}: {e}", p.display()));
    let mut out = Manifest::new();
    out.insert(PathBuf::new(), Seen::Dir);
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = std::fs::read_dir(&dir).map_err(|e| bad(&dir, e))?;
        for entry in rd {
            if cancel.is_cancelled() {
                return Err(Recheck::Cancelled);
            }
            let entry = entry.map_err(|e| bad(&dir, e))?;
            let p = entry.path();
            let md = std::fs::symlink_metadata(&p).map_err(|e| bad(&p, e))?;
            let rel = p.strip_prefix(root).unwrap_or(&p).to_path_buf();
            let seen = if os::is_link_like(&md) {
                Seen::Link(std::fs::read_link(&p).ok())
            } else if md.is_dir() {
                stack.push(p.clone());
                Seen::Dir
            } else if md.is_file() {
                let h = if hash { Some(hash_file(&p).map_err(|e| bad(&p, e))?) } else { None };
                Seen::File { len: md.len(), mtime: md.modified().ok(), hash: h }
            } else {
                Seen::Other
            };
            out.insert(rel, seen);
        }
    }
    Ok(out)
}

/// The first way `now` differs from what was copied, if any.
fn first_difference(copied: &Manifest, now: &Manifest) -> Option<String> {
    for (k, v) in copied {
        match now.get(k) {
            None => return Some(format!("{} is gone", k.display())),
            Some(n) if !same_seen(v, n) => return Some(format!("{} changed", k.display())),
            Some(_) => {}
        }
    }
    now.keys().find(|k| !copied.contains_key(*k)).map(|k| format!("{} is new", k.display()))
}

#[cfg(test)]
thread_local! {
    /// Test seam: runs between the pre-swap check and the rename-aside.
    static SWAP_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn swap_hook() {
    SWAP_HOOK.with(|h| {
        if let Some(f) = &*h.borrow() {
            f()
        }
    });
}

#[cfg(not(test))]
fn swap_hook() {}

struct Copier<'a> {
    verify: bool,
    root: PathBuf,
    manifest: Manifest,
    cancel: &'a CancelToken,
    progress: &'a mut dyn FnMut(u64, u64),
    files: u64,
    bytes: u64,
    skipped: Vec<SkippedItem>,
}

fn remove_any(p: &Path) {
    if let Ok(md) = std::fs::symlink_metadata(p) {
        if md.is_dir() && !os::is_link_like(&md) {
            let _ = std::fs::remove_dir_all(p);
        } else if std::fs::remove_file(p).is_err() {
            let _ = std::fs::remove_dir(p);
        }
    }
}

fn same_mtime(a: &Metadata, b: &Metadata) -> bool {
    match (a.modified(), b.modified()) {
        (Ok(x), Ok(y)) => {
            let d = x.duration_since(y).or_else(|e| Ok::<_, ()>(e.duration())).unwrap_or_default();
            d.as_secs() <= 2 // FAT stores 2-second times
        }
        _ => false,
    }
}

impl Copier<'_> {
    fn skip(&mut self, path: &Path, why: impl Into<String>) {
        self.skipped.push(skipped(path, why));
    }

    fn note(&mut self, p: &Path, seen: Seen) {
        let rel = p.strip_prefix(&self.root).unwrap_or(p).to_path_buf();
        self.manifest.insert(rel, seen);
    }

    fn count(&mut self, len: u64) {
        self.files += 1;
        self.bytes += len;
        (self.progress)(self.files, self.bytes);
    }

    fn copy_dir(&mut self, src: &Path, dst: &Path, md: &Metadata) -> Result<()> {
        if let Err(e) = std::fs::create_dir_all(dst) {
            self.skip(src, format!("cannot create {}: {e}", dst.display()));
            return Ok(());
        }
        self.note(src, Seen::Dir);
        let rd = match std::fs::read_dir(src) {
            Ok(r) => r,
            Err(e) => {
                self.skip(src, e.to_string());
                return Ok(());
            }
        };
        let mut names: HashSet<String> = HashSet::new();
        let mut clean = true;
        for entry in rd {
            if self.cancel.is_cancelled() {
                return Err(ToolsError::Cancelled);
            }
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    self.skip(src, e.to_string());
                    clean = false;
                    continue;
                }
            };
            let name = entry.file_name();
            names.insert(fold(&name));
            let (sp, dp) = (entry.path(), dst.join(&name));
            let emd = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    self.skip(&sp, e.to_string());
                    clean = false;
                    continue;
                }
            };
            if os::is_link_like(&emd) {
                self.copy_link(&sp, &dp);
            } else if emd.is_dir() {
                self.copy_dir(&sp, &dp, &emd)?;
            } else if emd.is_file() {
                self.copy_file(&sp, &dp, &emd);
            } else {
                self.skip(&sp, "special file (socket, device or pipe) not copied");
            }
        }
        if clean {
            // Strays from an earlier, interrupted run (temp files, deleted sources).
            if let Ok(rd) = std::fs::read_dir(dst) {
                for e in rd.flatten() {
                    if !names.contains(&fold(&e.file_name())) {
                        remove_any(&e.path());
                    }
                }
            }
        }
        // Directory times last: adding children changed them.
        if let Err(e) = os::copy_times(md, dst) {
            self.skip(src, format!("could not copy folder times: {e}"));
        }
        #[cfg(unix)]
        {
            let _ = std::fs::set_permissions(dst, md.permissions());
        }
        Ok(())
    }

    #[cfg(unix)]
    fn copy_link(&mut self, src: &Path, dst: &Path) {
        let target = match std::fs::read_link(src) {
            Ok(t) => t,
            Err(e) => return self.skip(src, e.to_string()),
        };
        remove_any(dst);
        match std::os::unix::fs::symlink(&target, dst) {
            Ok(()) => self.note(src, Seen::Link(Some(target))),
            Err(e) => self.skip(src, format!("cannot recreate symlink: {e}")),
        }
    }

    #[cfg(not(unix))]
    fn copy_link(&mut self, src: &Path, _dst: &Path) {
        self.skip(src, "link or reparse point not copied (never followed)");
    }

    fn copy_file(&mut self, src: &Path, dst: &Path, md: &Metadata) {
        // Resume: a finished file from an earlier run.
        if let Ok(dmd) = std::fs::symlink_metadata(dst) {
            if dmd.is_file() && dmd.len() == md.len() && same_mtime(md, &dmd) {
                let reuse: Option<Option<blake3::Hash>> = if self.verify {
                    match (hash_file(src), hash_file(dst)) {
                        (Ok(a), Ok(b)) if a == b => Some(Some(a)),
                        _ => None,
                    }
                } else {
                    Some(None)
                };
                if let Some(hash) = reuse {
                    self.note(src, Seen::File { len: md.len(), mtime: md.modified().ok(), hash });
                    self.count(md.len());
                    return;
                }
            }
        }
        let tmp = sibling(dst, TMP_SUFFIX);
        remove_any(&tmp);
        if let Err(e) = std::fs::copy(src, &tmp) {
            remove_any(&tmp);
            return self.skip(src, e.to_string());
        }
        let stable = std::fs::symlink_metadata(src)
            .map(|m2| m2.len() == md.len() && same_mtime(md, &m2))
            .unwrap_or(false);
        if !stable {
            remove_any(&tmp);
            return self.skip(src, "changed while it was being copied");
        }
        if let Err(e) = os::copy_times(md, &tmp) {
            remove_any(&tmp);
            return self.skip(src, format!("could not preserve timestamps: {e}"));
        }
        let mut src_hash = None;
        if self.verify {
            match (hash_file(src), hash_file(&tmp)) {
                (Ok(a), Ok(b)) if a == b => src_hash = Some(a),
                (Ok(_), Ok(_)) => {
                    remove_any(&tmp);
                    return self.skip(src, "verification failed: the copy differs from the source");
                }
                (Err(e), _) | (_, Err(e)) => {
                    remove_any(&tmp);
                    return self.skip(src, format!("could not verify: {e}"));
                }
            }
        } else if std::fs::metadata(&tmp).map(|m| m.len()).ok() != Some(md.len()) {
            remove_any(&tmp);
            return self.skip(src, "copy has the wrong size");
        }
        remove_any(dst);
        if let Err(e) = std::fs::rename(&tmp, dst) {
            remove_any(&tmp);
            return self.skip(src, format!("could not move the copy into place: {e}"));
        }
        self.note(src, Seen::File { len: md.len(), mtime: md.modified().ok(), hash: src_hash });
        self.count(md.len());
    }
}

fn unique_old_name(from: &Path) -> PathBuf {
    let first = sibling(from, OLD_SUFFIX);
    if std::fs::symlink_metadata(&first).is_err() {
        return first;
    }
    (2..)
        .map(|n| sibling(from, &format!("{OLD_SUFFIX}{n}")))
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .expect("an unused name exists")
}

/// Copy, verify, link, remove source (in that order; any failure leaves the source intact),
/// log. If any file was skipped the source is NOT removed.
pub fn execute_relocate(
    plan: &RelocatePlan,
    options: &RelocateOptions,
    log: &ActionLog,
    source: ActionSource,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<RelocateOutcome> {
    // The plan may be stale: re-check everything before touching anything.
    let fresh = plan_relocate(&plan.from, &plan.to, options)?;
    if !fresh.blockers.is_empty() {
        return Err(ToolsError::Refused(fresh.blockers.join("; ")));
    }
    let (from, to) = (plan.from.as_path(), plan.to.as_path());
    let staging = sibling(to, STAGING_SUFFIX);
    let src_md = std::fs::symlink_metadata(from)?;

    let mut c = Copier {
        verify: options.verify_hash,
        root: from.to_path_buf(),
        manifest: Manifest::new(),
        cancel,
        progress,
        files: 0,
        bytes: 0,
        skipped: vec![],
    };
    c.copy_dir(from, &staging, &src_md)?;
    let (files, bytes, mut skipped_items, manifest) = (c.files, c.bytes, c.skipped, c.manifest);
    let verified = options.verify_hash;

    if !skipped_items.is_empty() {
        skipped_items.push(skipped(
            &staging,
            "partial copy kept so the next run can resume; the source was not touched",
        ));
        return Ok(RelocateOutcome {
            action_id: String::new(),
            files_copied: files,
            bytes_copied: bytes,
            verified: false,
            source_removed: false,
            skipped: skipped_items,
        });
    }

    // The copy only counts if the source is still what was copied. A quick look (names, sizes,
    // times) first; the authoritative hash comparison runs on the source once it is moved aside.
    let kept = |why: String| RelocateOutcome {
        action_id: String::new(),
        files_copied: files,
        bytes_copied: bytes,
        verified: false,
        source_removed: false,
        skipped: vec![
            skipped(from, why),
            skipped(&staging, "partial copy kept so the next run can resume; the source was not touched"),
        ],
    };
    match scan_tree(from, false, cancel) {
        Ok(now) => {
            if let Some(what) = first_difference(&manifest, &now) {
                return Ok(kept(format!("the source changed after it was copied ({what}); nothing was removed")));
            }
        }
        Err(Recheck::Cancelled) => return Err(ToolsError::Cancelled),
        Err(Recheck::Changed(what)) => {
            return Ok(kept(format!("the source could not be re-checked before the swap ({what}); nothing was removed")));
        }
    }

    std::fs::rename(&staging, to)?;

    // Records what actually happened; used for the success path and every degraded path.
    let record = |link: Option<LinkKind>, receipt, skipped_items: Vec<SkippedItem>| {
        log.append(ActionRecord {
            id: String::new(),
            at: 0,
            source,
            kind: ActionKind::Relocate {
                from: from.display().to_string(),
                to: to.display().to_string(),
                link,
                verified_by_hash: verified,
                source_receipt: receipt,
            },
            bytes,
            skipped: skipped_items,
            undone_at: None,
        })
    };
    let log_failed = |e: ToolsError, what: &str| {
        ToolsError::Log(format!(
            "{what} but the action log could not be written ({e}); data is at {}",
            to.display()
        ))
    };
    // Falls back to "copied only": the source stays where it was.
    let copied_only = |why: String| -> Result<RelocateOutcome> {
        let sk = vec![skipped(from, why)];
        let rec = record(None, None, sk.clone()).map_err(|e| log_failed(e, "The folder was copied"))?;
        Ok(RelocateOutcome {
            action_id: rec.id,
            files_copied: files,
            bytes_copied: bytes,
            verified,
            source_removed: false,
            skipped: sk,
        })
    };

    if !options.remove_source {
        let rec = record(None, None, vec![]).map_err(|e| log_failed(e, "The folder was copied"))?;
        return Ok(RelocateOutcome {
            action_id: rec.id,
            files_copied: files,
            bytes_copied: bytes,
            verified,
            source_removed: false,
            skipped: vec![],
        });
    }

    let ops = log.ops();
    let old = unique_old_name(from);
    swap_hook();
    if let Err(e) = std::fs::rename(from, &old) {
        return copied_only(format!(
            "could not move the source aside ({e}); it may be in use. The copy was kept and the source left in place"
        ));
    }
    // Nothing can open the source by its old name any more: compare it, byte for byte (hash),
    // with what was copied. Anything written between the last check and the rename shows up here.
    let changed = match scan_tree(&old, options.verify_hash, &CancelToken::new()) {
        Ok(now) => first_difference(&manifest, &now),
        Err(Recheck::Changed(what)) => Some(what),
        Err(Recheck::Cancelled) => None,
    };
    if let Some(what) = changed {
        let back = std::fs::rename(&old, from);
        let kept_copy = std::fs::rename(to, &staging);
        let mut why = format!("the source changed during the swap ({what}); nothing was removed");
        match back {
            Ok(()) => why.push_str(", the source was put back"),
            Err(b) => why.push_str(&format!(", and it could not be put back ({b}); it is at {}", old.display())),
        }
        let mut out = kept(why);
        if let Err(k) = kept_copy {
            out.skipped.push(skipped(to, format!("the copy could not be set aside for a resume: {k}")));
        }
        return Ok(out);
    }
    let mut link_kind = None;
    if options.leave_link {
        match ops.create_dir_link(from, to) {
            Ok(k) => link_kind = Some(k),
            Err(e) => {
                let back = std::fs::rename(&old, from);
                return copied_only(match back {
                    Ok(()) => format!("could not create the link ({e}); the source was put back"),
                    Err(b) => format!(
                        "could not create the link ({e}) and could not put the source back ({b}); it is at {}",
                        old.display()
                    ),
                });
            }
        }
    }
    match ops.trash(&old) {
        Ok(receipt) => {
            let rec = record(link_kind, Some(receipt), vec![])
                .map_err(|e| log_failed(e, "The folder was relocated"))?;
            Ok(RelocateOutcome {
                action_id: rec.id,
                files_copied: files,
                bytes_copied: bytes,
                verified,
                source_removed: true,
                skipped: vec![],
            })
        }
        Err(e) => {
            if link_kind.is_some() && ops.remove_dir_link(from).is_err() {
                return copied_only(format!(
                    "could not trash the old folder ({e}) and could not remove the link; the old folder is at {}",
                    old.display()
                ));
            }
            let back = std::fs::rename(&old, from);
            copied_only(match back {
                Ok(()) => format!("could not trash the old folder ({e}); the source was put back"),
                Err(b) => format!(
                    "could not trash the old folder ({e}) and could not put it back ({b}); it is at {}",
                    old.display()
                ),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::SysOps;
    use crate::ops::fake::FakeSys;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    struct Env {
        dir: tempfile::TempDir,
        log: ActionLog,
        fake: Arc<FakeSys>,
    }

    impl Env {
        fn new() -> Env {
            let dir = tempfile::tempdir().unwrap();
            let fake = Arc::new(FakeSys::new(&dir.path().join("fake-trash")));
            let log = ActionLog::open_with(&dir.path().join("log"), fake.clone()).unwrap();
            std::fs::create_dir_all(dir.path().join("src")).unwrap();
            std::fs::create_dir_all(dir.path().join("dst")).unwrap();
            Env { dir, log, fake }
        }
        fn from(&self) -> PathBuf {
            self.dir.path().join("src").join("proj")
        }
        fn to(&self) -> PathBuf {
            self.dir.path().join("dst").join("proj")
        }
    }

    fn old_time() -> SystemTime {
        SystemTime::now() - Duration::from_secs(86_400 * 400)
    }

    fn set_mtime(p: &Path, t: SystemTime) {
        let md = std::fs::metadata(p).unwrap();
        let _ = md;
        let f = if p.is_dir() {
            os_open_dir(p)
        } else {
            std::fs::File::options().write(true).open(p).unwrap()
        };
        f.set_times(std::fs::FileTimes::new().set_modified(t)).unwrap();
    }

    #[cfg(unix)]
    fn os_open_dir(p: &Path) -> std::fs::File {
        std::fs::File::open(p).unwrap()
    }
    #[cfg(windows)]
    fn os_open_dir(p: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .access_mode(0x100)
            .custom_flags(0x0200_0000)
            .open(p)
            .unwrap()
    }

    fn make_tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        let mut put = |rel: &str, body: Vec<u8>| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, &body).unwrap();
            set_mtime(&p, old_time());
            files.push((PathBuf::from(rel), body));
        };
        put("a.txt", b"alpha".to_vec());
        put("sub/b.bin", (0..200_000u32).flat_map(|n| n.to_le_bytes()).collect());
        put("sub/deeper/c.txt", b"gamma".to_vec());
        put("unicode-\u{00e9}\u{4e2d}.txt", b"u".to_vec());
        put("zero.dat", Vec::new());
        std::fs::create_dir_all(root.join("emptydir")).unwrap();
        files
    }

    fn assert_tree_equal(root: &Path, files: &[(PathBuf, Vec<u8>)], check_times: bool) {
        for (rel, body) in files {
            let p = root.join(rel);
            assert_eq!(&std::fs::read(&p).unwrap(), body, "{}", rel.display());
            if check_times {
                let m = std::fs::metadata(&p).unwrap().modified().unwrap();
                let want = old_time();
                let diff = m.duration_since(want).unwrap_or_else(|e| e.duration());
                assert!(diff < Duration::from_secs(3 * 86_400), "mtime preserved for {}", rel.display());
            }
        }
        assert!(root.join("emptydir").is_dir());
    }

    fn run(env: &Env, opts: &RelocateOptions) -> RelocateOutcome {
        let plan = plan_relocate(&env.from(), &env.to(), opts).unwrap();
        assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
        execute_relocate(&plan, opts, &env.log, ActionSource::Cli, &CancelToken::new(), &mut |_, _| {})
            .unwrap()
    }

    #[test]
    fn plan_reports_size_link_and_blockers() {
        let env = Env::new();
        let files = make_tree(&env.from());
        let total: u64 = files.iter().map(|(_, b)| b.len() as u64).sum();
        let plan = plan_relocate(&env.from(), &env.to(), &RelocateOptions::default()).unwrap();
        assert_eq!(plan.files, 5);
        assert_eq!(plan.bytes, total);
        assert!(plan.blockers.is_empty());
        assert!(plan.dest_free > total);
        assert_eq!(plan.link, Some(dirscape_sys::link::default_link_kind()));

        let no_link = plan_relocate(
            &env.from(),
            &env.to(),
            &RelocateOptions { leave_link: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(no_link.link, None);

        // Blockers: missing source, existing destination, destination inside source.
        let missing = plan_relocate(&env.dir.path().join("nope"), &env.to(), &Default::default()).unwrap();
        assert!(missing.blockers.iter().any(|b| b.contains("does not exist")));
        std::fs::create_dir_all(env.to()).unwrap();
        let exists = plan_relocate(&env.from(), &env.to(), &Default::default()).unwrap();
        assert!(exists.blockers.iter().any(|b| b.contains("already exists")));
        let inside = plan_relocate(&env.from(), &env.from().join("child"), &Default::default()).unwrap();
        assert!(inside.blockers.iter().any(|b| b.contains("inside the source")));
        let no_parent =
            plan_relocate(&env.from(), &env.dir.path().join("no/such/parent/x"), &Default::default()).unwrap();
        assert!(no_parent.blockers.iter().any(|b| b.contains("parent")));
    }

    #[test]
    fn round_trip_with_link_then_undo() {
        let env = Env::new();
        let files = make_tree(&env.from());
        let out = run(&env, &RelocateOptions::default());
        assert!(out.source_removed && out.verified);
        assert_eq!(out.files_copied, 5);
        assert!(out.skipped.is_empty());

        // Destination is complete, with times preserved; staging is gone.
        assert_tree_equal(&env.to(), &files, true);
        assert!(!sibling(&env.to(), STAGING_SUFFIX).exists());
        // Source path is now a link to the destination; original is in the (fake) trash.
        let link = env.fake.read_dir_link(&env.from()).unwrap().expect("link at old path");
        assert_eq!(link.1, env.to());
        assert_eq!(env.fake.calls_matching("trash"), 1);
        assert!(!sibling(&env.from(), OLD_SUFFIX).exists());

        let rec = env.log.get(&out.action_id).unwrap().unwrap();
        match &rec.kind {
            ActionKind::Relocate { link, verified_by_hash, source_receipt, .. } => {
                assert!(link.is_some() && *verified_by_hash && source_receipt.is_some());
            }
            k => panic!("wrong kind {k:?}"),
        }

        // Undo: link gone, original back byte for byte with times, relocated copy trashed.
        let u = env.log.undo(&out.action_id, &CancelToken::new()).unwrap();
        assert!(u.skipped.is_empty(), "{:?}", u.skipped);
        assert!(env.fake.read_dir_link(&env.from()).unwrap().is_none());
        assert_tree_equal(&env.from(), &files, true);
        assert!(!env.to().exists(), "the copy went to the trash");
        assert!(env.log.get(&out.action_id).unwrap().unwrap().undone_at.is_some());
    }

    #[test]
    fn no_link_variant_and_copy_only_variant() {
        let env = Env::new();
        let files = make_tree(&env.from());
        let out = run(&env, &RelocateOptions { leave_link: false, ..Default::default() });
        assert!(out.source_removed);
        assert!(!env.from().exists(), "no link, source gone");
        assert_tree_equal(&env.to(), &files, false);
        env.log.undo(&out.action_id, &CancelToken::new()).unwrap();
        assert_tree_equal(&env.from(), &files, false);
        assert!(!env.to().exists());

        // Copy only: source untouched.
        let out = run(&env, &RelocateOptions { remove_source: false, ..Default::default() });
        assert!(!out.source_removed);
        assert_tree_equal(&env.from(), &files, false);
        assert_tree_equal(&env.to(), &files, false);
        assert_eq!(env.fake.calls_matching("link"), 0);
        env.log.undo(&out.action_id, &CancelToken::new()).unwrap();
        assert!(env.from().exists() && !env.to().exists());
    }

    #[test]
    fn link_failure_puts_the_source_back_and_logs_a_plain_copy() {
        let env = Env::new();
        let files = make_tree(&env.from());
        *env.fake.fail_link.lock().unwrap() = true;
        let out = run(&env, &RelocateOptions::default());
        assert!(!out.source_removed);
        assert_eq!(out.skipped.len(), 1);
        assert!(out.skipped[0].reason.contains("link"));
        assert_tree_equal(&env.from(), &files, false);
        assert_tree_equal(&env.to(), &files, false);
        assert_eq!(env.fake.calls_matching("trash"), 0, "the source was never trashed");
        assert!(!sibling(&env.from(), OLD_SUFFIX).exists());
        let rec = env.log.get(&out.action_id).unwrap().unwrap();
        assert!(matches!(rec.kind, ActionKind::Relocate { link: None, source_receipt: None, .. }));
    }

    #[test]
    fn resume_reuses_good_files_fixes_bad_ones_and_removes_strays() {
        let env = Env::new();
        let files = make_tree(&env.from());
        // Simulate an interrupted earlier run.
        let staging = sibling(&env.to(), STAGING_SUFFIX);
        std::fs::create_dir_all(staging.join("sub")).unwrap();
        std::fs::copy(env.from().join("a.txt"), staging.join("a.txt")).unwrap(); // good size, new mtime
        set_mtime(&staging.join("a.txt"), old_time());
        // Same size and time but wrong content: must be caught by the hash and recopied.
        std::fs::write(staging.join("sub").join("b.bin"), vec![0u8; 800_000]).unwrap();
        set_mtime(&staging.join("sub").join("b.bin"), old_time());
        std::fs::write(staging.join("stray.txt"), "left over").unwrap();
        std::fs::write(staging.join("c.txt.dirscape-tmp"), "half a file").unwrap();

        let plan = plan_relocate(&env.from(), &env.to(), &Default::default()).unwrap();
        assert!(plan.warnings.iter().any(|w| w.contains("resumed")));
        let out = execute_relocate(&plan, &Default::default(), &env.log, ActionSource::Cli, &CancelToken::new(), &mut |_, _| {}).unwrap();
        assert!(out.source_removed);
        assert_tree_equal(&env.to(), &files, false);
        assert!(!env.to().join("stray.txt").exists());
        assert!(!env.to().join("c.txt.dirscape-tmp").exists());
    }

    #[test]
    fn cancel_leaves_source_intact_and_logs_nothing() {
        let env = Env::new();
        let files = make_tree(&env.from());
        let plan = plan_relocate(&env.from(), &env.to(), &Default::default()).unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        let r = execute_relocate(&plan, &Default::default(), &env.log, ActionSource::Cli, &cancel, &mut |_, _| {});
        assert!(matches!(r, Err(ToolsError::Cancelled)));
        assert_tree_equal(&env.from(), &files, false);
        assert!(!env.to().exists(), "nothing promoted");
        assert!(env.log.list(10).unwrap().is_empty());
        assert_eq!(env.fake.calls_matching("trash"), 0);
    }

    #[test]
    fn unreadable_file_blocks_source_removal_and_keeps_staging() {
        let env = Env::new();
        make_tree(&env.from());
        let locked = env.from().join("locked.bin");
        std::fs::write(&locked, "secret").unwrap();
        // Make exactly one file unreadable without privileges.
        #[cfg(unix)]
        let _guard = {
            use std::os::unix::fs::PermissionsExt;
            // SAFETY: geteuid has no preconditions.
            if unsafe { libc::geteuid() } == 0 {
                return; // root can read anything; the property cannot be shown
            }
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        };
        #[cfg(windows)]
        let _guard = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().read(true).share_mode(0).open(&locked).unwrap()
        };
        let plan = plan_relocate(&env.from(), &env.to(), &Default::default()).unwrap();
        let out = execute_relocate(&plan, &Default::default(), &env.log, ActionSource::Cli, &CancelToken::new(), &mut |_, _| {}).unwrap();
        assert!(!out.source_removed);
        assert!(out.action_id.is_empty());
        assert!(out.skipped.iter().any(|s| s.path.ends_with("locked.bin")));
        assert!(env.from().join("a.txt").exists(), "source untouched");
        assert!(!env.to().exists(), "incomplete copy is not promoted");
        assert!(sibling(&env.to(), STAGING_SUFFIX).exists(), "kept for resume");
        assert_eq!(env.fake.calls_matching("trash"), 0);
        assert!(env.log.list(10).unwrap().is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    #[test]
    fn stale_plan_is_rechecked() {
        let env = Env::new();
        make_tree(&env.from());
        let plan = plan_relocate(&env.from(), &env.to(), &Default::default()).unwrap();
        std::fs::create_dir_all(env.to()).unwrap(); // destination appears after planning
        let r = execute_relocate(&plan, &Default::default(), &env.log, ActionSource::Cli, &CancelToken::new(), &mut |_, _| {});
        assert!(matches!(r, Err(ToolsError::Refused(_))));
        assert!(env.from().join("a.txt").exists());
    }

    #[test]
    fn undo_refuses_to_touch_a_path_that_is_no_longer_the_link() {
        let env = Env::new();
        make_tree(&env.from());
        let out = run(&env, &RelocateOptions::default());
        // The user replaced the link with a real folder.
        env.fake.remove_dir_link(&env.from()).unwrap();
        std::fs::create_dir_all(env.from()).unwrap();
        std::fs::write(env.from().join("mine.txt"), "mine").unwrap();
        let u = env.log.undo(&out.action_id, &CancelToken::new()).unwrap();
        assert_eq!(u.skipped.len(), 1);
        assert_eq!(std::fs::read_to_string(env.from().join("mine.txt")).unwrap(), "mine");
        assert!(env.to().exists(), "relocated data untouched");
        assert!(env.log.get(&out.action_id).unwrap().unwrap().undone_at.is_none());
    }

    #[test]
    fn progress_reports_files_and_bytes() {
        let env = Env::new();
        let files = make_tree(&env.from());
        let total: u64 = files.iter().map(|(_, b)| b.len() as u64).sum();
        let plan = plan_relocate(&env.from(), &env.to(), &Default::default()).unwrap();
        let mut last = (0, 0);
        execute_relocate(&plan, &Default::default(), &env.log, ActionSource::Cli, &CancelToken::new(), &mut |f, b| last = (f, b)).unwrap();
        assert_eq!(last, (5, total));
    }

    fn append_to(p: &Path, extra: &[u8]) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(p).unwrap();
        f.write_all(extra).unwrap();
    }

    #[test]
    fn a_source_edited_after_its_copy_was_verified_is_never_trashed() {
        let env = Env::new();
        make_tree(&env.from());
        let plan = plan_relocate(&env.from(), &env.to(), &Default::default()).unwrap();
        let edited = env.from().join("a.txt");
        // The last file has just been copied and verified; now the user saves a.txt again.
        let out = execute_relocate(&plan, &Default::default(), &env.log, ActionSource::Cli, &CancelToken::new(), &mut |f, _| {
            if f == 5 {
                append_to(&edited, b" and then some");
            }
        })
        .unwrap();
        assert!(!out.source_removed, "{out:?}");
        assert!(out.skipped.iter().any(|s| s.reason.contains("changed")), "{:?}", out.skipped);
        assert_eq!(std::fs::read(&edited).unwrap(), b"alpha and then some", "the newest bytes are still in the source");
        assert_eq!(env.fake.calls_matching("trash"), 0);
        assert_eq!(env.fake.calls_matching("link"), 0);
        assert!(!env.to().exists(), "no stale copy is presented as the result");
        assert!(sibling(&env.to(), STAGING_SUFFIX).exists(), "kept for a resume");
        assert!(env.log.list(10).unwrap().is_empty(), "nothing is logged for an aborted swap");

        // A re-run picks the new bytes up and finishes.
        let out = run(&env, &RelocateOptions::default());
        assert!(out.source_removed, "{out:?}");
        assert_eq!(std::fs::read(env.to().join("a.txt")).unwrap(), b"alpha and then some");
    }

    #[test]
    fn a_same_size_same_time_rewrite_during_the_swap_is_caught_by_the_hash_and_undone() {
        let env = Env::new();
        make_tree(&env.from());
        let plan = plan_relocate(&env.from(), &env.to(), &Default::default()).unwrap();
        let victim = env.from().join("a.txt");
        let v2 = victim.clone();
        // After the pre-swap look, before the rename-aside: rewrite the file with other bytes of
        // the same length and put its time back, so only a hash can tell.
        SWAP_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                std::fs::write(&v2, b"ALPHA").unwrap();
                set_mtime(&v2, old_time());
            }))
        });
        let mtime_before = std::fs::metadata(&victim).unwrap().modified().unwrap();
        let out = execute_relocate(&plan, &Default::default(), &env.log, ActionSource::Cli, &CancelToken::new(), &mut |_, _| {}).unwrap();
        SWAP_HOOK.with(|h| *h.borrow_mut() = None);
        let _ = mtime_before;
        assert!(!out.source_removed, "{out:?}");
        assert!(out.skipped.iter().any(|s| s.reason.contains("during the swap")), "{:?}", out.skipped);
        assert_eq!(std::fs::read(&victim).unwrap(), b"ALPHA", "the source was put back with its newest bytes");
        assert!(!sibling(&env.from(), OLD_SUFFIX).exists());
        assert_eq!(env.fake.calls_matching("trash"), 0);
        assert_eq!(env.fake.calls_matching("link"), 0);
        assert!(!env.to().exists());
        assert!(sibling(&env.to(), STAGING_SUFFIX).exists());
        assert!(env.log.list(10).unwrap().is_empty());
    }

    #[test]
    fn manifest_comparison_sees_new_missing_and_rewritten_entries() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("t");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a"), b"one").unwrap();
        std::fs::write(root.join("sub/b"), b"two").unwrap();
        let cancel = CancelToken::new();
        let base = scan_tree(&root, true, &cancel).ok().unwrap();
        assert!(first_difference(&base, &scan_tree(&root, true, &cancel).ok().unwrap()).is_none());
        std::fs::write(root.join("sub/new"), b"x").unwrap();
        assert!(first_difference(&base, &scan_tree(&root, false, &cancel).ok().unwrap()).unwrap().contains("new"));
        std::fs::remove_file(root.join("sub/new")).unwrap();
        std::fs::remove_file(root.join("a")).unwrap();
        assert!(first_difference(&base, &scan_tree(&root, false, &cancel).ok().unwrap()).unwrap().contains("gone"));
        // same length, same time, other bytes: invisible to a stat-only look, caught by the hash
        std::fs::write(root.join("a"), b"one").unwrap();
        let t = std::fs::metadata(root.join("a")).unwrap().modified().unwrap();
        let again = scan_tree(&root, true, &cancel).ok().unwrap();
        std::fs::write(root.join("a"), b"ONE").unwrap();
        set_mtime(&root.join("a"), t);
        assert!(first_difference(&again, &scan_tree(&root, false, &cancel).ok().unwrap()).is_none());
        assert!(first_difference(&again, &scan_tree(&root, true, &cancel).ok().unwrap()).unwrap().contains("changed"));
    }
}
