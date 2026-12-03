//! Two-step deletes. `preview_delete` is read-only; `trash_paths` is the default action;
//! `permanent_delete` needs the token from the preview of the same path list.
//!
//! The token is bound to the exact (normalized) path set, expires after five minutes, works once,
//! and is keyed with a per-process secret drawn from the operating system's random generator, so it can only be obtained by calling `preview_delete` in the same
//! process that later confirms. That is deliberate: a permanent delete is always preceded by a
//! preview the caller (a person, or an agent through MCP) has seen.

use crate::actionlog::{ActionKind, ActionLog, ActionRecord};
use crate::os;
use crate::util::{self, skipped, tree_stats};
use crate::{ActionSource, Result, ToolsError};
use dirscape_core::util::now_micros;
use dirscape_proto::SkippedItem;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const TOKEN_TTL_MICROS: i64 = 5 * 60 * 1_000_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletePreview {
    pub paths: Vec<String>,
    pub files: u64,
    pub dirs: u64,
    pub total_bytes: u64,
    /// Plain-language warnings ("contains a .git folder", "is a reparse point").
    pub warnings: Vec<String>,
    /// Paths refused outright (roots, outside scope) with reason.
    pub refused: Vec<SkippedItem>,
    /// Required by `permanent_delete`; bound to exactly this `paths` list; expires.
    pub token: PermanentDeleteToken,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermanentDeleteToken(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteOutcome {
    /// Empty when nothing was deleted (nothing was logged either).
    pub action_id: String,
    /// Listed paths that were deleted (a folder counts once).
    pub deleted: u64,
    pub bytes: u64,
    pub skipped: Vec<SkippedItem>,
}

struct Plan {
    accepted: Vec<PathBuf>,
    refused: Vec<SkippedItem>,
    warnings: Vec<String>,
}

/// Lexical validation, dedupe, and removal of paths already covered by a listed ancestor.
fn plan_list(paths: &[PathBuf]) -> Plan {
    let mut refused = Vec::new();
    let mut warnings = Vec::new();
    let mut ok: Vec<PathBuf> = Vec::new();
    let mut seen = BTreeSet::new();
    for p in paths {
        if let Err(why) = util::validate_action_path(p) {
            refused.push(skipped(p, why));
            continue;
        }
        if seen.insert(util::path_key(p)) {
            ok.push(p.clone());
        }
    }
    let mut accepted: Vec<PathBuf> = Vec::new();
    for (i, p) in ok.iter().enumerate() {
        let covered = ok.iter().enumerate().any(|(j, q)| {
            i != j && util::path_starts_with(p, q, cfg!(any(windows, target_os = "macos")))
        });
        if covered {
            warnings.push(format!("{} is inside another listed path and is not listed separately", p.display()));
        } else {
            accepted.push(p.clone());
        }
    }
    accepted.sort_by_key(|p| util::path_key(p));
    Plan { accepted, refused, warnings }
}

fn secret() -> &'static [u8; 32] {
    static SECRET: OnceLock<[u8; 32]> = OnceLock::new();
    SECRET.get_or_init(|| {
        let mut out = [0u8; 32];
        // Without OS randomness there is no safe way to mint a token: stop rather than guess.
        getrandom::fill(&mut out).expect("the operating system's random generator is unavailable");
        out
    })
}

/// Tokens already used (with their expiry), so a preview's token confirms one delete only.
fn used_tokens() -> &'static std::sync::Mutex<Vec<(i64, String)>> {
    static USED: OnceLock<std::sync::Mutex<Vec<(i64, String)>>> = OnceLock::new();
    USED.get_or_init(Default::default)
}

/// Mark `token` used; `false` if it already was.
fn spend_token(token: &str, expiry: i64) -> bool {
    let mut used = used_tokens().lock().unwrap_or_else(|p| p.into_inner());
    let now = now_micros();
    used.retain(|(exp, _)| *exp >= now);
    if used.iter().any(|(_, t)| t == token) {
        return false;
    }
    used.push((expiry, token.to_string()));
    true
}

fn make_token(accepted: &[PathBuf], expiry: i64) -> String {
    let mut h = blake3::Hasher::new_keyed(secret());
    h.update(&expiry.to_le_bytes());
    for p in accepted {
        let k = util::path_key(p);
        h.update(&(k.len() as u64).to_le_bytes());
        h.update(k.as_bytes());
    }
    format!("{expiry}.{}", h.finalize().to_hex())
}

fn token_ok(token: &PermanentDeleteToken, accepted: &[PathBuf]) -> std::result::Result<(), String> {
    let Some((exp, _)) = token.0.split_once('.') else {
        return Err("malformed confirm token".into());
    };
    let expiry: i64 = exp.parse().map_err(|_| "malformed confirm token".to_string())?;
    if now_micros() > expiry {
        return Err("confirm token expired; run the preview again".into());
    }
    if make_token(accepted, expiry) != token.0 {
        return Err("confirm token does not match this list of paths; run the preview again".into());
    }
    if !spend_token(&token.0, expiry) {
        return Err("confirm token was already used; run the preview again".into());
    }
    Ok(())
}

/// Read-only: what would be deleted, what is refused, and the token `permanent_delete` needs.
pub fn preview_delete(paths: &[PathBuf]) -> Result<DeletePreview> {
    let plan = plan_list(paths);
    let mut warnings = plan.warnings;
    let (mut files, mut dirs, mut bytes) = (0u64, 0u64, 0u64);
    for p in &plan.accepted {
        let md = match std::fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(_) => {
                warnings.push(format!("{} does not exist", p.display()));
                continue;
            }
        };
        if os::is_link_like(&md) {
            warnings.push(format!(
                "{} is a link or reparse point: only the link is removed, not what it points to",
                p.display()
            ));
            files += 1;
            continue;
        }
        let st = tree_stats(p);
        if md.is_dir() {
            dirs += 1;
        }
        files += st.files;
        dirs += st.dirs;
        bytes += st.bytes;
        if st.has_git {
            warnings.push(format!("{} contains a .git folder (repository history)", p.display()));
        }
        if st.links > 0 {
            warnings.push(format!(
                "{} contains {} link(s); links are removed, their targets are not",
                p.display(),
                st.links
            ));
        }
        if !st.errors.is_empty() {
            warnings.push(format!("{} has {} unreadable item(s)", p.display(), st.errors.len()));
        }
    }
    let expiry = now_micros() + TOKEN_TTL_MICROS;
    Ok(DeletePreview {
        paths: plan.accepted.iter().map(|p| p.display().to_string()).collect(),
        files,
        dirs,
        total_bytes: bytes,
        warnings,
        refused: plan.refused,
        token: PermanentDeleteToken(make_token(&plan.accepted, expiry)),
    })
}

#[allow(clippy::too_many_arguments)]
fn finish(
    log: &ActionLog,
    source: ActionSource,
    kind: ActionKind,
    deleted: u64,
    bytes: u64,
    mut skipped_items: Vec<SkippedItem>,
    refused: Vec<SkippedItem>,
    describe: String,
) -> Result<DeleteOutcome> {
    skipped_items.extend(refused);
    if deleted == 0 {
        return Ok(DeleteOutcome { action_id: String::new(), deleted, bytes, skipped: skipped_items });
    }
    let rec = ActionRecord {
        id: String::new(),
        at: 0,
        source,
        kind,
        bytes,
        skipped: skipped_items.clone(),
        undone_at: None,
    };
    match log.append(rec) {
        Ok(r) => Ok(DeleteOutcome { action_id: r.id, deleted, bytes, skipped: skipped_items }),
        // The action already happened; say so loudly and say what to look for.
        Err(e) => Err(ToolsError::Log(format!(
            "the files were already removed but the action log could not be written ({e}). {describe}"
        ))),
    }
}

/// Move to trash and log. Per-path failures go to `skipped`. One log record per call.
pub fn trash_paths(
    paths: &[PathBuf],
    log: &ActionLog,
    source: ActionSource,
) -> Result<DeleteOutcome> {
    let plan = plan_list(paths);
    let mut receipts = Vec::new();
    let mut skipped_items = Vec::new();
    let mut bytes = 0u64;
    for p in &plan.accepted {
        let size = tree_stats(p).bytes;
        match log.ops().trash(p) {
            Ok(mut r) => {
                if r.size == 0 {
                    r.size = size;
                }
                bytes += size;
                receipts.push(r);
            }
            Err(e) => skipped_items.push(skipped(p, e.to_string())),
        }
    }
    let describe = format!(
        "Items are in the OS trash: {}",
        receipts.iter().map(|r| r.original.display().to_string()).collect::<Vec<_>>().join(", ")
    );
    let n = receipts.len() as u64;
    finish(log, source, ActionKind::Trash { receipts }, n, bytes, skipped_items, plan.refused, describe)
}

fn remove_one(p: &Path) -> std::io::Result<()> {
    let md = std::fs::symlink_metadata(p)?;
    if os::is_link_like(&md) {
        // Remove only the link itself, never what it points to.
        if md.is_dir() || is_dir_link(&md) {
            std::fs::remove_dir(p)
        } else {
            std::fs::remove_file(p)
        }
    } else if md.is_dir() {
        std::fs::remove_dir_all(p)
    } else {
        remove_file_force(p)
    }
}

fn is_dir_link(md: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        md.file_type().is_symlink_dir()
            || (md.file_type().is_symlink() && !md.file_type().is_symlink_file())
    }
    #[cfg(not(windows))]
    {
        let _ = md;
        false
    }
}

fn remove_file_force(p: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Windows refuses to delete read-only files; clear the attribute and retry once.
            if let Ok(md) = std::fs::metadata(p) {
                let perm = md.permissions();
                if perm.readonly() {
                    if std::fs::set_permissions(p, owner_writable(perm)).is_ok() {
                        return std::fs::remove_file(p);
                    }
                }
            }
            Err(e)
        }
    }
}

/// The same permissions with the read-only state cleared. Windows: drop the read-only
/// attribute. Unix: add ONLY the owner write bit (`mode | 0o200`); `set_readonly(false)` would
/// set all three write bits and leave the file world-writable.
fn owner_writable(mut perm: std::fs::Permissions) -> std::fs::Permissions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perm.set_mode(perm.mode() | 0o200);
    }
    #[cfg(not(unix))]
    {
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
    }
    perm
}

/// Permanently delete (not undoable). `token` must come from `preview_delete(paths)` for
/// the same list, in this process, within ten minutes.
pub fn permanent_delete(
    paths: &[PathBuf],
    token: &PermanentDeleteToken,
    log: &ActionLog,
    source: ActionSource,
) -> Result<DeleteOutcome> {
    let plan = plan_list(paths);
    token_ok(token, &plan.accepted).map_err(ToolsError::Refused)?;
    let mut done = Vec::new();
    let mut skipped_items = Vec::new();
    let mut bytes = 0u64;
    for p in &plan.accepted {
        let size = tree_stats(p).bytes;
        match remove_one(p) {
            Ok(()) => {
                bytes += size;
                done.push(p.display().to_string());
            }
            Err(e) => skipped_items.push(skipped(p, e.to_string())),
        }
    }
    let describe = format!("Deleted for good: {}", done.join(", "));
    let n = done.len() as u64;
    finish(
        log,
        source,
        ActionKind::PermanentDelete { paths: done },
        n,
        bytes,
        skipped_items,
        plan.refused,
        describe,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::fake::FakeSys;
    use std::sync::Arc;

    fn setup() -> (tempfile::TempDir, ActionLog, Arc<FakeSys>) {
        let d = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeSys::new(&d.path().join("fake-trash")));
        let log = ActionLog::open_with(&d.path().join("log"), fake.clone()).unwrap();
        std::fs::create_dir_all(d.path().join("work")).unwrap();
        (d, log, fake)
    }

    #[test]
    fn trash_then_undo_round_trip() {
        let (d, log, _) = setup();
        let dir = d.path().join("work").join("proj");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), "aaaa").unwrap();
        std::fs::write(dir.join("sub").join("b.txt"), "bb").unwrap();
        let f = d.path().join("work").join("loose.txt");
        std::fs::write(&f, "x").unwrap();

        let out = trash_paths(&[dir.clone(), f.clone()], &log, ActionSource::Cli).unwrap();
        assert_eq!(out.deleted, 2);
        assert_eq!(out.bytes, 7);
        assert!(out.skipped.is_empty());
        assert!(!dir.exists() && !f.exists());
        let rec = log.get(&out.action_id).unwrap().unwrap();
        assert!(matches!(rec.kind, ActionKind::Trash { ref receipts } if receipts.len() == 2));

        let u = log.undo(&out.action_id, &dirscape_core::CancelToken::new()).unwrap();
        assert_eq!(u.restored, 2);
        assert_eq!(std::fs::read_to_string(dir.join("sub").join("b.txt")).unwrap(), "bb");
        assert!(f.exists());
    }

    #[test]
    fn missing_path_is_skipped_and_nothing_logged_when_nothing_deleted() {
        let (d, log, _) = setup();
        let ghost = d.path().join("work").join("ghost.txt");
        let out = trash_paths(&[ghost], &log, ActionSource::Cli).unwrap();
        assert_eq!(out.deleted, 0);
        assert_eq!(out.skipped.len(), 1);
        assert!(out.action_id.is_empty());
        assert!(log.list(10).unwrap().is_empty());
    }

    #[test]
    fn roots_and_relative_paths_are_refused_not_trashed() {
        let (_d, log, fake) = setup();
        let root = if cfg!(windows) { PathBuf::from("C:\\") } else { PathBuf::from("/") };
        let out =
            trash_paths(&[root, PathBuf::from("rel/x")], &log, ActionSource::Mcp).unwrap();
        assert_eq!(out.deleted, 0);
        assert_eq!(out.skipped.len(), 2);
        assert_eq!(fake.calls_matching("trash"), 0, "refused paths never reach the OS");
    }

    #[test]
    fn permanent_delete_needs_matching_token() {
        let (d, log, _) = setup();
        let a = d.path().join("work").join("a.txt");
        let b = d.path().join("work").join("b.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();

        let prev = preview_delete(&[a.clone()]).unwrap();
        assert_eq!(prev.files, 1);
        assert_eq!(prev.total_bytes, 1);

        // Wrong list for this token.
        let err = permanent_delete(&[a.clone(), b.clone()], &prev.token, &log, ActionSource::Cli);
        assert!(matches!(err, Err(ToolsError::Refused(_))));
        // Garbage token.
        let err = permanent_delete(
            &[a.clone()],
            &PermanentDeleteToken("1.deadbeef".into()),
            &log,
            ActionSource::Cli,
        );
        assert!(matches!(err, Err(ToolsError::Refused(_))));
        assert!(a.exists() && b.exists(), "nothing deleted on refusal");

        // Right token, order-insensitive list.
        let prev2 = preview_delete(&[b.clone(), a.clone()]).unwrap();
        let out =
            permanent_delete(&[a.clone(), b.clone()], &prev2.token, &log, ActionSource::Cli)
                .unwrap();
        assert_eq!(out.deleted, 2);
        assert!(!a.exists() && !b.exists());
        let rec = log.get(&out.action_id).unwrap().unwrap();
        assert!(matches!(rec.kind, ActionKind::PermanentDelete { .. }));
        assert!(matches!(
            log.undo(&out.action_id, &dirscape_core::CancelToken::new()),
            Err(ToolsError::Refused(_))
        ));
    }

    #[test]
    fn a_permanent_delete_token_works_once() {
        let (d, log, _) = setup();
        let a = d.path().join("work").join("a.txt");
        std::fs::write(&a, "a").unwrap();
        let prev = preview_delete(&[a.clone()]).unwrap();
        let first = permanent_delete(&[a.clone()], &prev.token, &log, ActionSource::Cli).unwrap();
        assert_eq!(first.deleted, 1);
        // Same path set again, same token: refused even though the file is back.
        std::fs::write(&a, "a").unwrap();
        let again = permanent_delete(&[a.clone()], &prev.token, &log, ActionSource::Cli);
        assert!(matches!(again, Err(ToolsError::Refused(m)) if m.contains("already used")));
        assert!(a.exists());
    }

    #[test]
    fn expired_token_is_refused() {
        let (d, log, _) = setup();
        let a = d.path().join("work").join("a.txt");
        std::fs::write(&a, "a").unwrap();
        let plan = plan_list(&[a.clone()]);
        let token = PermanentDeleteToken(make_token(&plan.accepted, now_micros() - 1));
        let err = permanent_delete(&[a.clone()], &token, &log, ActionSource::Cli);
        assert!(matches!(err, Err(ToolsError::Refused(m)) if m.contains("expired")));
        assert!(a.exists());
    }

    #[test]
    fn preview_warns_about_git_and_refuses_roots() {
        let (d, _log, _) = setup();
        let repo = d.path().join("work").join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join("f"), "1234").unwrap();
        let root = if cfg!(windows) { PathBuf::from("C:\\") } else { PathBuf::from("/") };
        let p = preview_delete(&[repo.clone(), root]).unwrap();
        assert!(p.warnings.iter().any(|w| w.contains(".git")));
        assert_eq!(p.refused.len(), 1);
        assert_eq!(p.paths, vec![repo.display().to_string()]);
        assert_eq!(p.total_bytes, 4);
    }

    #[test]
    fn nested_listed_paths_collapse_into_the_ancestor() {
        let (d, log, fake) = setup();
        let dir = d.path().join("work").join("outer");
        std::fs::create_dir_all(&dir).unwrap();
        let inner = dir.join("in.txt");
        std::fs::write(&inner, "z").unwrap();
        let out = trash_paths(&[inner, dir.clone()], &log, ActionSource::Cli).unwrap();
        assert_eq!(out.deleted, 1);
        assert_eq!(fake.calls_matching("trash"), 1);
        assert!(out.skipped.is_empty());
    }

    #[test]
    fn permanent_delete_of_a_link_leaves_the_target() {
        let (d, log, _) = setup();
        let target = d.path().join("work").join("real");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep.txt"), "keep").unwrap();
        let link = d.path().join("work").join("lnk");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(&target, &link).is_err() {
            return; // symlinks need Developer Mode or admin here; covered on unix
        }
        let prev = preview_delete(&[link.clone()]).unwrap();
        assert!(prev.warnings.iter().any(|w| w.contains("link")));
        let out =
            permanent_delete(&[link.clone()], &prev.token, &log, ActionSource::Cli).unwrap();
        assert_eq!(out.deleted, 1);
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert_eq!(std::fs::read_to_string(target.join("keep.txt")).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn clearing_read_only_adds_only_the_owner_write_bit() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("ro.txt");
        std::fs::write(&f, "x").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o440)).unwrap();
        let perm = owner_writable(std::fs::metadata(&f).unwrap().permissions());
        assert_eq!(perm.mode() & 0o777, 0o640, "must not become group/world writable");
        assert_eq!(perm.mode() & 0o022, 0);
    }
}
