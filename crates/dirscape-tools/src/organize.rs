//! Organize: move and rename files and folders in batches, with a preview and one-step undo.
//!
//! The flow is the same for a person, a rule, or an AI agent:
//! 1. Get a list of moves: written by hand or an agent, or proposed by [`suggest`] from a rule
//!    (by type, extension, year or month).
//! 2. [`plan_moves`] checks every move without touching anything: the source exists, the
//!    destination is free, nothing protected is involved, no move lands inside itself or on
//!    another move's destination, and both ends are on the same volume (a move is a rename, so it
//!    is instant and cannot half-copy). Problems become skipped items, not errors.
//! 3. [`execute_plan`] re-checks each move right before doing it, renames, creates missing
//!    folders, and writes ONE action record for the batch. `ActionLog::undo` puts everything
//!    back in reverse order and removes the folders it created if they are empty again.
//!
//! Moving between drives is refused here; `relocate` does that with copy, hash check and link.

use crate::actionlog::{ActionKind, ActionLog, ActionRecord};
use crate::util::{path_key, path_starts_with, same_path, skipped, validate_action_path};
use crate::{ActionSource, Result, ToolsError};
use dirscape_proto::SkippedItem;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// One requested move (`to` is the full new path, not the folder it goes into).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Move {
    pub from: PathBuf,
    pub to: PathBuf,
}

/// A move that passed every check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedMove {
    pub from: String,
    pub to: String,
    pub is_dir: bool,
    /// Size of a file; 0 for a folder (a rename does not depend on it).
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrganizePlan {
    pub moves: Vec<PlannedMove>,
    /// Folders that will be created, parents first.
    pub new_dirs: Vec<String>,
    pub skipped: Vec<SkippedItem>,
    pub bytes: u64,
}

/// A finished move, as logged (undo walks these backwards).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveDone {
    pub from: String,
    pub to: String,
}

fn case_insensitive() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// The nearest ancestor of `p` (or `p` itself) that exists.
fn existing_ancestor(p: &Path) -> Option<&Path> {
    p.ancestors().find(|a| exists(a))
}

/// Both paths on one volume, so a rename works. Windows compares the drive or share prefix;
/// Unix compares the device of the source with that of the destination's nearest existing folder.
fn same_volume(from: &Path, to: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::Component;
        let prefix = |p: &Path| match p.components().next() {
            Some(Component::Prefix(x)) => Some(x.as_os_str().to_string_lossy().to_lowercase()),
            _ => None,
        };
        let _ = existing_ancestor;
        prefix(from) == prefix(to)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dev = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.dev()).ok();
        match (dev(from), existing_ancestor(to).and_then(dev)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }
}

/// A rename that only changes letter case (`photo.JPG` -> `photo.jpg`) on a case-folding OS.
fn case_only(from: &Path, to: &Path) -> bool {
    case_insensitive() && same_path(from, to) && from != to
}

/// Check `moves` without changing anything.
pub fn plan_moves(moves: &[Move]) -> OrganizePlan {
    let ci = case_insensitive();
    let mut plan = OrganizePlan::default();
    let mut dests: HashSet<String> = HashSet::new();
    let sources: Vec<&Path> = moves.iter().map(|m| m.from.as_path()).collect();
    let mut new_dirs: Vec<PathBuf> = Vec::new();

    for m in moves {
        let (from, to) = (m.from.as_path(), m.to.as_path());
        if let Err(why) = validate_action_path(from) {
            plan.skipped.push(skipped(from, why));
            continue;
        }
        if let Err(why) = validate_action_path(to) {
            plan.skipped.push(skipped(to, why));
            continue;
        }
        let Ok(md) = std::fs::symlink_metadata(from) else {
            plan.skipped.push(skipped(from, "does not exist"));
            continue;
        };
        if from == to {
            plan.skipped.push(skipped(from, "already has that name"));
            continue;
        }
        if exists(to) && !case_only(from, to) {
            plan.skipped.push(skipped(from, format!("{} already exists", to.display())));
            continue;
        }
        if path_starts_with(to, from, ci) && !case_only(from, to) {
            plan.skipped.push(skipped(from, "cannot move a folder into itself"));
            continue;
        }
        if sources.iter().any(|s| *s != from && path_starts_with(from, s, ci)) {
            plan.skipped.push(skipped(from, "is inside another folder in this batch; move that folder or this item, not both"));
            continue;
        }
        if sources.iter().any(|s| *s != from && same_path(s, to)) {
            plan.skipped.push(skipped(from, "lands where another item in this batch is moving from"));
            continue;
        }
        if !dests.insert(path_key(to)) {
            plan.skipped.push(skipped(from, format!("another move in this batch also goes to {}", to.display())));
            continue;
        }
        if !same_volume(from, to) {
            plan.skipped.push(skipped(from, "destination is on another drive; use relocate to move between drives"));
            continue;
        }
        if let Some(parent) = to.parent() {
            for anc in parent.ancestors() {
                if exists(anc) {
                    break;
                }
                if !new_dirs.iter().any(|d| same_path(d, anc)) {
                    new_dirs.push(anc.to_path_buf());
                }
            }
        }
        let is_dir = md.is_dir();
        let bytes = if is_dir { 0 } else { md.len() };
        plan.bytes += bytes;
        plan.moves.push(PlannedMove {
            from: from.to_string_lossy().into_owned(),
            to: to.to_string_lossy().into_owned(),
            is_dir,
            bytes,
        });
    }
    new_dirs.sort_by_key(|d| d.components().count());
    plan.new_dirs = new_dirs.iter().map(|d| d.to_string_lossy().into_owned()).collect();
    plan
}

/// Do the moves in `plan` (each re-checked first) and log the batch as one undoable action.
/// Returns the record; moves that could not be done are in its `skipped`.
pub fn execute_plan(plan: &OrganizePlan, log: &ActionLog, source: ActionSource) -> Result<ActionRecord> {
    if plan.moves.is_empty() {
        return Err(ToolsError::Refused("nothing to move".into()));
    }
    let mut done: Vec<MoveDone> = Vec::new();
    let mut created: Vec<String> = Vec::new();
    let mut skips = plan.skipped.clone();
    let mut bytes = 0u64;
    for m in &plan.moves {
        let (from, to) = (Path::new(&m.from), Path::new(&m.to));
        // The disk may have changed since the preview.
        if !exists(from) {
            skips.push(skipped(from, "no longer exists"));
            continue;
        }
        if exists(to) && !case_only(from, to) {
            skips.push(skipped(from, format!("{} appeared since the preview", to.display())));
            continue;
        }
        if let Some(parent) = to.parent() {
            let missing: Vec<PathBuf> =
                parent.ancestors().take_while(|a| !exists(a)).map(Path::to_path_buf).collect();
            if let Err(e) = std::fs::create_dir_all(parent) {
                skips.push(skipped(from, format!("cannot create {}: {e}", parent.display())));
                continue;
            }
            for d in missing.into_iter().rev() {
                created.push(d.to_string_lossy().into_owned());
            }
        }
        match std::fs::rename(from, to) {
            Ok(()) => {
                bytes += m.bytes;
                done.push(MoveDone { from: m.from.clone(), to: m.to.clone() });
            }
            Err(e) => skips.push(skipped(from, e.to_string())),
        }
    }
    if done.is_empty() {
        // Folders made for moves that then failed are not worth keeping.
        remove_empty_dirs(&created);
        let why = skips.first().map(|s| format!("{}: {}", s.path, s.reason)).unwrap_or_default();
        return Err(ToolsError::Refused(format!("no move succeeded ({why})")));
    }
    log.append(ActionRecord {
        id: String::new(),
        at: 0,
        source,
        kind: ActionKind::Organize { moves: done, created_dirs: created },
        bytes,
        skipped: skips,
        undone_at: None,
    })
}

/// Remove folders that are empty, deepest first; anything still holding files stays.
pub(crate) fn remove_empty_dirs(dirs: &[String]) {
    let mut v: Vec<&String> = dirs.iter().collect();
    v.sort_by_key(|d| std::cmp::Reverse(Path::new(d.as_str()).components().count()));
    for d in v {
        let _ = std::fs::remove_dir(d);
    }
}

/// Undo one logged move: put `to` back at `from`.
pub(crate) fn undo_one(m: &MoveDone) -> std::result::Result<(), String> {
    let (from, to) = (Path::new(&m.from), Path::new(&m.to));
    if !exists(to) {
        return Err("is no longer where it was moved to".into());
    }
    if exists(from) && !case_only(from, to) {
        return Err("something new now has the original name".into());
    }
    if let Some(parent) = from.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::rename(to, from).map_err(|e| e.to_string())
}

// ---- rules ---------------------------------------------------------------------------------

/// How [`suggest`] sorts a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortRule {
    /// Images, Videos, Audio, Documents, Archives, Installers, Code. Unknown types stay put.
    Type,
    /// One folder per extension (`pdf`, `jpg`). Files without one stay put.
    Ext,
    /// By modified year (`2025`).
    Year,
    /// By modified month (`2025/2025-03`).
    Month,
}

impl std::str::FromStr for SortRule {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "type" | "kind" => Ok(SortRule::Type),
            "ext" | "extension" => Ok(SortRule::Ext),
            "year" => Ok(SortRule::Year),
            "month" => Ok(SortRule::Month),
            _ => Err(format!("unknown rule {s:?}: use type, ext, year or month")),
        }
    }
}

const GROUPS: &[(&str, &[&str])] = &[
    ("Images", &["jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "bmp", "tif", "tiff", "svg", "ico", "raw", "cr2", "cr3", "nef", "arw", "dng", "psd", "avif"]),
    ("Videos", &["mp4", "mov", "mkv", "avi", "webm", "m4v", "wmv", "flv", "mpg", "mpeg", "3gp"]),
    ("Audio", &["mp3", "wav", "flac", "aac", "ogg", "m4a", "wma", "opus", "aiff", "mid", "midi"]),
    ("Documents", &["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf", "odt", "ods", "odp", "csv", "epub", "pages", "numbers", "key"]),
    ("Archives", &["zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso", "cab"]),
    ("Installers", &["exe", "msi", "msix", "msixbundle", "appx", "dmg", "pkg", "deb", "rpm", "appimage", "apk"]),
    ("Code", &["rs", "py", "js", "ts", "tsx", "jsx", "json", "toml", "yaml", "yml", "html", "css", "c", "cpp", "h", "hpp", "cs", "java", "go", "sh", "ps1", "bat", "sql", "ipynb"]),
];

/// The folder a file goes to under `rule`, or `None` to leave it where it is.
pub fn bucket(rule: SortRule, name: &str, modified_secs: i64) -> Option<String> {
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
    match rule {
        SortRule::Type => {
            let ext = ext?;
            GROUPS.iter().find(|(_, exts)| exts.contains(&ext.as_str())).map(|(g, _)| (*g).to_string())
        }
        SortRule::Ext => ext.filter(|e| !e.is_empty()),
        SortRule::Year | SortRule::Month => {
            if modified_secs <= 0 {
                return None;
            }
            let (y, m, _) = civil_from_days(modified_secs.div_euclid(86_400));
            Some(if rule == SortRule::Year {
                format!("{y}")
            } else {
                format!("{y}{}{y}-{m:02}", std::path::MAIN_SEPARATOR)
            })
        }
    }
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian (UTC dates).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Moves that sort the files directly inside `dir` by `rule` into subfolders of `into`
/// (default: `dir` itself). Folders, hidden files and files the rule has no bucket for stay.
/// Nothing is changed; pass the result (edited or not) to [`plan_moves`].
pub fn suggest(dir: &Path, rule: SortRule, into: Option<&Path>) -> Result<Vec<Move>> {
    let base = into.unwrap_or(dir);
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let Ok(md) = e.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || is_hidden(&md) {
            continue;
        }
        let secs = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        let Some(folder) = bucket(rule, &name, secs) else { continue };
        let to = base.join(folder).join(&name);
        if same_path(&to, &e.path()) {
            continue;
        }
        out.push(Move { from: e.path(), to });
    }
    out.sort_by(|a, b| a.from.cmp(&b.from));
    Ok(out)
}

#[cfg(windows)]
fn is_hidden(md: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    md.file_attributes() & (HIDDEN | SYSTEM) != 0
}

#[cfg(not(windows))]
fn is_hidden(_md: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirscape_core::CancelToken;
    use std::fs;

    fn tree() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        fs::write(d.join("photo.JPG"), b"img").unwrap();
        fs::write(d.join("report.pdf"), b"pdf!").unwrap();
        fs::write(d.join("setup.exe"), b"exe").unwrap();
        fs::write(d.join("notes"), b"no extension").unwrap();
        fs::write(d.join(".hidden.png"), b"x").unwrap();
        fs::create_dir(d.join("Images")).unwrap();
        fs::write(d.join("Images").join("old.png"), b"x").unwrap();
        t
    }

    fn listing(root: &Path) -> Vec<String> {
        let mut v = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                if p.is_dir() {
                    v.push(format!("{rel}/"));
                    stack.push(p);
                } else {
                    v.push(format!("{rel}={}", fs::read(&p).unwrap().len()));
                }
            }
        }
        v.sort();
        v
    }

    #[test]
    fn suggest_by_type_skips_unknown_hidden_and_folders() {
        let t = tree();
        let moves = suggest(t.path(), SortRule::Type, None).unwrap();
        let rel: Vec<String> = moves
            .iter()
            .map(|m| m.to.strip_prefix(t.path()).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(rel, vec!["Images/photo.JPG", "Documents/report.pdf", "Installers/setup.exe"]);
    }

    #[test]
    fn apply_then_undo_restores_the_exact_tree() {
        let t = tree();
        let before = listing(t.path());
        let log = ActionLog::open(&t.path().join("..").join(format!(
            "{}-log",
            t.path().file_name().unwrap().to_string_lossy()
        )))
        .unwrap();
        let plan = plan_moves(&suggest(t.path(), SortRule::Type, None).unwrap());
        assert_eq!(plan.moves.len(), 3, "{plan:?}");
        assert_eq!(plan.new_dirs.len(), 2, "Documents and Installers are new: {plan:?}");
        let rec = execute_plan(&plan, &log, ActionSource::Cli).unwrap();
        assert!(t.path().join("Images").join("photo.JPG").is_file());
        assert!(t.path().join("Documents").join("report.pdf").is_file());
        assert!(!t.path().join("setup.exe").exists());
        let out = log.undo(&rec.id, &CancelToken::new()).unwrap();
        assert_eq!(out.restored, 3, "{out:?}");
        assert!(out.skipped.is_empty(), "{out:?}");
        assert_eq!(listing(t.path()), before, "created folders are gone, files are back");
        assert!(log.undo(&rec.id, &CancelToken::new()).is_err(), "only once");
        let _ = fs::remove_dir_all(log.dir());
    }

    #[test]
    fn conflicts_and_bad_moves_are_skipped_not_done() {
        let t = tree();
        let d = t.path();
        fs::create_dir(d.join("a")).unwrap();
        let moves = vec![
            Move { from: d.join("missing.txt"), to: d.join("x.txt") },
            Move { from: d.join("report.pdf"), to: d.join("Images").join("old.png") }, // taken
            Move { from: d.join("a"), to: d.join("a").join("b") },                      // into itself
            Move { from: d.join("setup.exe"), to: d.join("dup.bin") },
            Move { from: d.join("notes"), to: d.join("dup.bin") },                      // same dest
            Move { from: PathBuf::from("relative.txt"), to: d.join("r.txt") },
        ];
        let plan = plan_moves(&moves);
        assert_eq!(plan.moves.len(), 1, "{plan:?}");
        assert!(plan.moves[0].from.ends_with("setup.exe"));
        assert_eq!(plan.skipped.len(), 5, "{:?}", plan.skipped);
        // Nothing moved by planning.
        assert!(d.join("setup.exe").exists() && !d.join("dup.bin").exists());
    }

    #[test]
    fn a_destination_taken_after_the_preview_is_skipped_at_apply_time() {
        let t = tree();
        let d = t.path();
        let log = ActionLog::open(&d.join("log")).unwrap();
        let plan = plan_moves(&[
            Move { from: d.join("report.pdf"), to: d.join("r.pdf") },
            Move { from: d.join("setup.exe"), to: d.join("s.exe") },
        ]);
        fs::write(d.join("s.exe"), b"someone else").unwrap();
        let rec = execute_plan(&plan, &log, ActionSource::Mcp).unwrap();
        assert!(d.join("r.pdf").exists());
        assert_eq!(fs::read(d.join("s.exe")).unwrap(), b"someone else");
        assert!(d.join("setup.exe").exists());
        assert_eq!(rec.skipped.len(), 1, "{:?}", rec.skipped);
    }

    #[test]
    fn year_and_month_buckets() {
        // 2025-03-15 12:00 UTC
        let t = 1_742_040_000;
        assert_eq!(bucket(SortRule::Year, "a.txt", t).as_deref(), Some("2025"));
        let m = bucket(SortRule::Month, "a.txt", t).unwrap();
        assert_eq!(m.replace('\\', "/"), "2025/2025-03");
        assert_eq!(bucket(SortRule::Ext, "A.PDF", t).as_deref(), Some("pdf"));
        assert_eq!(bucket(SortRule::Type, "noext", t), None);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }
}
