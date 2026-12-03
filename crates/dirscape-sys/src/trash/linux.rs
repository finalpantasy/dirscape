//! freedesktop.org Trash specification 1.0 (also used by other non-macOS Unix systems).
//!
//! * Home trash `$XDG_DATA_HOME/Trash` (default `~/.local/share/Trash`) for items on the same
//!   filesystem as it. `Path=` is absolute there.
//! * Otherwise a per-mount trash at the mount point (`topdir`): `$topdir/.Trash/$uid` when
//!   `$topdir/.Trash` is a real directory with the sticky bit, else `$topdir/.Trash-$uid`
//!   (created 0700). `Path=` is relative to `topdir`.
//! * The `.trashinfo` is created first with `O_EXCL` (it reserves the name), then the item is
//!   renamed into `files/`. A failed rename removes the info again.
//! * No cross-device copy ever happens: if no trash directory on the item's filesystem can be
//!   created, trashing fails with an error instead of copying and deleting.
//!
//! The optional `directorysizes` cache is not written; file managers rebuild it.

use super::formats;
use super::TrashReceipt;
use crate::util::{map_io, rename_noreplace};
use crate::{Result, SysError};
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Everything that varies between the real process and a test.
pub(super) struct Env {
    pub home_trash: Option<PathBuf>,
    pub uid: u32,
    /// Who must own a trash directory that already exists before we use it (the effective uid;
    /// separate from `uid` only so tests can name trash folders after other users).
    pub owner: u32,
    /// `YYYY-MM-DDThh:mm:ss` local time for `DeletionDate`.
    pub deletion_date: String,
    /// Test hook: pretend this directory is the mount point of the item.
    pub force_topdir: Option<PathBuf>,
}

impl Env {
    fn from_process() -> Env {
        let get = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let data = get("XDG_DATA_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| get("HOME").map(|h| h.join(".local/share")));
        Env {
            home_trash: data.map(|d| d.join("Trash")),
            // SAFETY: geteuid has no preconditions and cannot fail.
            uid: unsafe { libc::geteuid() },
            owner: unsafe { libc::geteuid() },
            deletion_date: local_now(),
            force_topdir: None,
        }
    }
}

fn local_now() -> String {
    // SAFETY: `time` accepts a null out-pointer; `localtime_r` writes only into `tm`.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return formats::format_deletion_date(1970, 1, 1, 0, 0, 0);
        }
        formats::format_deletion_date(
            tm.tm_year + 1900,
            (tm.tm_mon + 1) as u32,
            tm.tm_mday as u32,
            tm.tm_hour as u32,
            tm.tm_min as u32,
            tm.tm_sec as u32,
        )
    }
}

pub fn trash(abs: &Path) -> Result<TrashReceipt> {
    trash_with(&Env::from_process(), abs)
}

pub fn restore(receipt: &TrashReceipt) -> Result<PathBuf> {
    restore_with(&Env::from_process(), receipt)
}

/// A chosen trash directory and how `Path=` is written for it.
struct Target {
    dir: PathBuf,
    /// `Some(topdir)`: write `Path=` relative to it. `None`: absolute.
    relative_to: Option<PathBuf>,
}

fn create_trash_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true).mode(0o700);
    b.create(dir.join("files"))?;
    b.create(dir.join("info"))?;
    Ok(())
}

/// Create `dir` (one level, `0700`) or accept it if it already exists and is ours: a real
/// directory (not a link), owned by `owner`, and no longer open to group or others (an owned
/// one that is loose is tightened). A directory somebody else planted in a shared place such as
/// `$topdir/.Trash` is never used.
fn ensure_private_dir(dir: &Path, owner: u32) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let md = std::fs::symlink_metadata(dir)?;
    if md.file_type().is_symlink() || !md.is_dir() {
        return Err(Error::other(format!("{} is not a plain directory", dir.display())));
    }
    if md.uid() != owner {
        return Err(Error::other(format!("{} belongs to another user", dir.display())));
    }
    if md.mode() & 0o077 != 0 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// A per-user trash directory with its `files` and `info` folders, every level verified.
fn create_verified_trash_dir(dir: &Path, owner: u32) -> std::io::Result<()> {
    ensure_private_dir(dir, owner)?;
    ensure_private_dir(&dir.join("files"), owner)?;
    ensure_private_dir(&dir.join("info"), owner)?;
    Ok(())
}

/// The mount point containing `item` (whose device is `dev`): the highest ancestor still on `dev`.
fn find_topdir(item: &Path, dev: u64) -> PathBuf {
    let mut top = item.parent().unwrap_or(item).to_path_buf();
    while let Some(p) = top.parent() {
        match std::fs::symlink_metadata(p) {
            Ok(md) if md.dev() == dev => top = p.to_path_buf(),
            _ => break,
        }
    }
    top
}

/// Trash on the item's own filesystem, per the freedesktop.org spec: `$topdir/.Trash/$uid` only
/// when `$topdir/.Trash` is a real directory (not a link) with the sticky bit and the `$uid`
/// folder under it is ours and private; otherwise `$topdir/.Trash-$uid`, which must be ours too.
fn pick_topdir_trash(topdir: &Path, uid: u32, owner: u32) -> Result<PathBuf> {
    let shared = topdir.join(".Trash");
    if let Ok(md) = std::fs::symlink_metadata(&shared) {
        if md.is_dir() && !md.file_type().is_symlink() && md.mode() & 0o1000 != 0 {
            let dir = shared.join(uid.to_string());
            if create_verified_trash_dir(&dir, owner).is_ok() {
                return Ok(dir);
            }
        }
    }
    let dir = topdir.join(format!(".Trash-{uid}"));
    create_verified_trash_dir(&dir, owner).map_err(|e| {
        SysError::Unsupported(format!(
            "cannot use a trash directory on the filesystem mounted at {}: {e}",
            topdir.display()
        ))
    })?;
    Ok(dir)
}

fn choose_target(env: &Env, orig: &Path, dev: u64) -> Result<Target> {
    if let Some(home) = &env.home_trash {
        if create_trash_dir(home).is_ok() {
            if let Ok(md) = std::fs::metadata(home) {
                if md.dev() == dev {
                    return Ok(Target { dir: home.clone(), relative_to: None });
                }
            }
        }
    }
    let topdir = env.force_topdir.clone().unwrap_or_else(|| find_topdir(orig, dev));
    let dir = pick_topdir_trash(&topdir, env.uid, env.owner)?;
    Ok(Target { dir, relative_to: Some(topdir) })
}

fn trash_with(env: &Env, abs: &Path) -> Result<TrashReceipt> {
    let name = abs
        .file_name()
        .ok_or_else(|| SysError::Unsupported(format!("{} has no file name", abs.display())))?
        .to_os_string();
    // Resolve links in the parent so `Path=` names the real location of the item.
    let parent = abs.parent().ok_or_else(|| SysError::Other("no parent directory".into()))?;
    let parent = std::fs::canonicalize(parent).map_err(|e| map_io(e, parent))?;
    let orig = parent.join(&name);
    let md = std::fs::symlink_metadata(&orig).map_err(|e| map_io(e, &orig))?;

    // Never trash the trash, and never a mount point (its contents live on another device).
    for c in orig.components() {
        let s = c.as_os_str().as_bytes();
        if s.starts_with(b".Trash-") || s == b".Trash" {
            return Err(SysError::Unsupported(format!("{} is inside a trash directory", orig.display())));
        }
    }
    if let Some(home) = &env.home_trash {
        if orig.starts_with(home) {
            return Err(SysError::Unsupported(format!("{} is inside the trash", orig.display())));
        }
    }
    let parent_dev = std::fs::metadata(&parent).map_err(|e| map_io(e, &parent))?.dev();
    if md.dev() != parent_dev {
        return Err(SysError::Unsupported(format!(
            "{} is a mount point; unmount it or trash its contents",
            orig.display()
        )));
    }
    let size = crate::util::tree_size(&orig, 200_000).unwrap_or(0);

    let target = choose_target(env, &orig, md.dev())?;
    let path_for_info: Vec<u8> = match &target.relative_to {
        None => orig.as_os_str().as_bytes().to_vec(),
        Some(top) => orig
            .strip_prefix(top)
            .map_err(|_| SysError::Other(format!("{} is not under {}", orig.display(), top.display())))?
            .as_os_str()
            .as_bytes()
            .to_vec(),
    };
    let info_text = formats::trashinfo_text(&path_for_info, &env.deletion_date);

    let mut reserved: Option<(Vec<u8>, PathBuf, PathBuf)> = None;
    for n in 1..=10_000u32 {
        let cand = formats::candidate_name(name.as_bytes(), n);
        let dest = target.dir.join("files").join(OsStr::from_bytes(&cand));
        if std::fs::symlink_metadata(&dest).is_ok() {
            continue;
        }
        let mut info_name = cand.clone();
        info_name.extend_from_slice(b".trashinfo");
        let info = target.dir.join("info").join(OsStr::from_bytes(&info_name));
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(info_text.as_bytes()) {
                    let _ = std::fs::remove_file(&info);
                    return Err(map_io(e, &info));
                }
                reserved = Some((cand, info, dest));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(map_io(e, &info)),
        }
    }
    let Some((cand, info, dest)) = reserved else {
        return Err(SysError::Other(format!("no free trash name for {}", orig.display())));
    };
    if let Err(e) = rename_noreplace(&orig, &dest) {
        let _ = std::fs::remove_file(&info);
        return Err(match e {
            SysError::Io(io) => map_io(io, &orig),
            other => other,
        });
    }
    Ok(TrashReceipt {
        original: orig,
        location: Some(dest),
        token: String::from_utf8_lossy(&cand).into_owned(),
        size,
    })
}

/// `files/<name>` -> `info/<name>.trashinfo` next to it.
fn info_path_of(location: &Path) -> Option<PathBuf> {
    let files = location.parent()?;
    if files.file_name()? != OsStr::new("files") {
        return None;
    }
    let mut n = location.file_name()?.as_bytes().to_vec();
    n.extend_from_slice(b".trashinfo");
    Some(files.parent()?.join("info").join(OsStr::from_bytes(&n)))
}

/// Locate a trashed item from its token when the receipt has no location.
fn find_by_token(env: &Env, receipt: &TrashReceipt) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = env.home_trash.iter().cloned().collect();
    if let Ok(md) = std::fs::symlink_metadata(&receipt.original).or_else(|_| {
        receipt.original.parent().map(std::fs::symlink_metadata).unwrap_or_else(|| {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        })
    }) {
        let top = env.force_topdir.clone().unwrap_or_else(|| find_topdir(&receipt.original, md.dev()));
        dirs.push(top.join(format!(".Trash-{}", env.uid)));
        dirs.push(top.join(".Trash").join(env.uid.to_string()));
    }
    dirs.into_iter()
        .map(|d| d.join("files").join(&receipt.token))
        .find(|p| std::fs::symlink_metadata(p).is_ok())
}

fn restore_with(env: &Env, receipt: &TrashReceipt) -> Result<PathBuf> {
    let location = match &receipt.location {
        Some(l) => l.clone(),
        None => find_by_token(env, receipt).ok_or_else(|| SysError::NotFound(receipt.original.clone()))?,
    };
    if std::fs::symlink_metadata(&location).is_err() {
        return Err(SysError::NotFound(location));
    }
    // The location must be a trash item whose info record names this original path.
    let info = info_path_of(&location).ok_or_else(|| {
        SysError::Other(format!("{} is not inside a trash `files` directory", location.display()))
    })?;
    let text = std::fs::read_to_string(&info).map_err(|e| map_io(e, &info))?;
    let (recorded, _) = formats::parse_trashinfo(&text)
        .ok_or_else(|| SysError::Other(format!("{} is not a valid .trashinfo", info.display())))?;
    let recorded = PathBuf::from(std::ffi::OsString::from_vec(recorded));
    let original = receipt.original.as_path();
    let matches = if recorded.is_absolute() { recorded == original } else { original.ends_with(&recorded) };
    if !matches {
        return Err(SysError::Other(format!(
            "{} records {}, not {}; refusing to restore",
            info.display(),
            recorded.display(),
            original.display()
        )));
    }
    super::move_back(&location, original)?;
    let _ = std::fs::remove_file(&info);
    Ok(original.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const DATE: &str = "2026-12-03T09:08:07";

    fn me() -> u32 {
        unsafe { libc::geteuid() }
    }

    struct Fx {
        _root: tempfile::TempDir,
        data: PathBuf,
        home_trash: PathBuf,
    }

    fn fx() -> Fx {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let home_trash = root.path().join("home/Trash");
        Fx { data, home_trash, _root: root }
    }

    fn env_for(f: &Fx) -> Env {
        Env {
            home_trash: Some(f.home_trash.clone()),
            uid: 4242,
            owner: me(),
            deletion_date: DATE.into(),
            force_topdir: None,
        }
    }

    #[test]
    fn home_trash_round_trip_writes_spec_files() {
        let f = fx();
        let env = env_for(&f);
        let file = f.data.join("my doc (1).txt");
        std::fs::write(&file, b"payload").unwrap();
        let r = trash_with(&env, &file).unwrap();
        assert!(!file.exists());
        let real_file = std::fs::canonicalize(&f.data).unwrap().join("my doc (1).txt");
        assert_eq!(r.original, real_file);
        assert_eq!(r.size, 7);
        assert_eq!(r.token, "my doc (1).txt");
        let loc = r.location.clone().unwrap();
        assert_eq!(loc, f.home_trash.join("files/my doc (1).txt"));
        assert_eq!(std::fs::read(&loc).unwrap(), b"payload");
        let info = std::fs::read_to_string(f.home_trash.join("info/my doc (1).txt.trashinfo")).unwrap();
        assert_eq!(
            info,
            format!(
                "[Trash Info]\nPath={}\nDeletionDate={DATE}\n",
                formats::encode_trash_path(real_file.as_os_str().as_bytes())
            )
        );
        // Modes: directories 0700, info 0600.
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&f.home_trash.join("files")), 0o700);
        assert_eq!(mode(&f.home_trash.join("info/my doc (1).txt.trashinfo")), 0o600);

        let back = restore_with(&env, &r).unwrap();
        assert_eq!(back, real_file);
        assert_eq!(std::fs::read(&file).unwrap(), b"payload");
        assert!(!loc.exists());
        assert!(!f.home_trash.join("info/my doc (1).txt.trashinfo").exists());
    }

    #[test]
    fn same_name_gets_a_new_trash_name() {
        let f = fx();
        let env = env_for(&f);
        std::fs::create_dir(f.data.join("a")).unwrap();
        std::fs::create_dir(f.data.join("b")).unwrap();
        std::fs::write(f.data.join("a/x"), b"1").unwrap();
        std::fs::write(f.data.join("b/x"), b"2").unwrap();
        let r1 = trash_with(&env, &f.data.join("a/x")).unwrap();
        let r2 = trash_with(&env, &f.data.join("b/x")).unwrap();
        assert_eq!((r1.token.as_str(), r2.token.as_str()), ("x", "x.2"));
        restore_with(&env, &r2).unwrap();
        restore_with(&env, &r1).unwrap();
        assert_eq!(std::fs::read(f.data.join("a/x")).unwrap(), b"1");
        assert_eq!(std::fs::read(f.data.join("b/x")).unwrap(), b"2");
    }

    #[test]
    fn directories_and_dangling_symlinks() {
        let f = fx();
        let env = env_for(&f);
        let tree = f.data.join("tree");
        std::fs::create_dir_all(tree.join("in/deep")).unwrap();
        std::fs::write(tree.join("in/deep/f"), [7u8; 33]).unwrap();
        let r = trash_with(&env, &tree).unwrap();
        assert_eq!(r.size, 33);
        assert!(!tree.exists());
        restore_with(&env, &r).unwrap();
        assert_eq!(std::fs::read(tree.join("in/deep/f")).unwrap(), vec![7u8; 33]);

        // A symlink is trashed as a link; its target is never followed.
        let target = f.data.join("precious");
        std::fs::write(&target, b"keep").unwrap();
        let link = f.data.join("lnk");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let r = trash_with(&env, &link).unwrap();
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        let loc = r.location.clone().unwrap();
        assert!(std::fs::symlink_metadata(&loc).unwrap().file_type().is_symlink());
        restore_with(&env, &r).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    }

    #[test]
    fn other_device_uses_a_topdir_trash_with_relative_paths() {
        // /dev/shm is a different mount than the temp dir on Linux; skip where that is not so.
        let Ok(shm) = tempfile::Builder::new().prefix("dstrash").tempdir_in("/dev/shm") else { return };
        let f = fx();
        let dev = |p: &Path| std::fs::metadata(p).unwrap().dev();
        if dev(shm.path()) == dev(&f.data) {
            return;
        }
        let topdir = std::fs::canonicalize(&f.data).unwrap();
        let env = Env {
            home_trash: Some(shm.path().join("Trash")),
            uid: 4242,
            owner: me(),
            deletion_date: DATE.into(),
            force_topdir: Some(topdir.clone()),
        };
        std::fs::create_dir_all(f.data.join("sub")).unwrap();
        let file = f.data.join("sub/y.txt");
        std::fs::write(&file, b"y").unwrap();
        let r = trash_with(&env, &file).unwrap();
        let loc = r.location.clone().unwrap();
        assert_eq!(loc, topdir.join(".Trash-4242/files/y.txt"));
        let info = std::fs::read_to_string(topdir.join(".Trash-4242/info/y.txt.trashinfo")).unwrap();
        assert!(info.contains("Path=sub/y.txt\n"), "{info}");
        restore_with(&env, &r).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"y");
    }

    #[test]
    fn shared_dot_trash_needs_sticky_bit_and_no_symlink() {
        let Ok(shm) = tempfile::Builder::new().prefix("dstrash").tempdir_in("/dev/shm") else { return };
        let f = fx();
        if std::fs::metadata(shm.path()).unwrap().dev() == std::fs::metadata(&f.data).unwrap().dev() {
            return;
        }
        let top = std::fs::canonicalize(&f.data).unwrap();
        let mk = |uid| Env {
            home_trash: Some(shm.path().join("Trash")),
            uid,
            owner: me(),
            deletion_date: DATE.into(),
            force_topdir: Some(top.clone()),
        };
        // Sticky .Trash: used, as .Trash/<uid>.
        std::fs::create_dir(top.join(".Trash")).unwrap();
        std::fs::set_permissions(top.join(".Trash"), std::fs::Permissions::from_mode(0o1777)).unwrap();
        std::fs::write(f.data.join("a"), b"a").unwrap();
        let r = trash_with(&mk(7), &f.data.join("a")).unwrap();
        assert_eq!(r.location.unwrap(), top.join(".Trash/7/files/a"));
        // Not sticky: falls back to .Trash-<uid>.
        std::fs::set_permissions(top.join(".Trash"), std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::write(f.data.join("b"), b"b").unwrap();
        let r = trash_with(&mk(8), &f.data.join("b")).unwrap();
        assert_eq!(r.location.unwrap(), top.join(".Trash-8/files/b"));
        // Symlinked .Trash: also refused.
        std::fs::remove_dir_all(top.join(".Trash")).unwrap();
        std::os::unix::fs::symlink(shm.path(), top.join(".Trash")).unwrap();
        std::fs::write(f.data.join("c"), b"c").unwrap();
        let r = trash_with(&mk(9), &f.data.join("c")).unwrap();
        assert_eq!(r.location.unwrap(), top.join(".Trash-9/files/c"));
    }

    #[test]
    fn restore_conflict_missing_parent_and_find_by_token() {
        let f = fx();
        let env = env_for(&f);
        std::fs::create_dir(f.data.join("p")).unwrap();
        let file = f.data.join("p/z");
        std::fs::write(&file, b"one").unwrap();
        let r = trash_with(&env, &file).unwrap();
        std::fs::write(&file, b"two").unwrap();
        assert!(matches!(restore_with(&env, &r), Err(SysError::Conflict(_))));
        assert!(matches!(crate::trash::restore(&r), Err(SysError::Conflict(_))));
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        std::fs::remove_file(&file).unwrap();
        std::fs::remove_dir(f.data.join("p")).unwrap();
        // Receipt without a location is found through the token in the home trash.
        let mut lost = r.clone();
        lost.location = None;
        restore_with(&env, &lost).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"one");
    }

    #[test]
    fn tampered_receipts_are_refused() {
        let f = fx();
        let env = env_for(&f);
        let victim = f.data.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        // Not in a trash `files` dir at all.
        let bad = TrashReceipt {
            original: f.data.join("elsewhere"),
            location: Some(victim.clone()),
            token: "victim".into(),
            size: 0,
        };
        assert!(restore_with(&env, &bad).is_err());
        assert!(victim.exists());
        // In `files/` with an info record that names a different path.
        let file = f.data.join("real");
        std::fs::write(&file, b"r").unwrap();
        let r = trash_with(&env, &file).unwrap();
        let wrong = TrashReceipt { original: f.data.join("somewhere/else"), ..r.clone() };
        assert!(restore_with(&env, &wrong).is_err());
        assert!(r.location.unwrap().exists());
    }

    #[test]
    fn refuses_trash_dirs_and_missing_items() {
        let f = fx();
        let env = env_for(&f);
        assert!(matches!(
            trash_with(&env, &f.data.join("missing")),
            Err(SysError::NotFound(_))
        ));
        std::fs::write(f.data.join("t"), b"t").unwrap();
        let r = trash_with(&env, &f.data.join("t")).unwrap();
        // Trashing something that is already in the trash is refused.
        assert!(matches!(trash_with(&env, &r.location.unwrap()), Err(SysError::Unsupported(_))));
        // The public API refuses roots.
        assert!(matches!(super::super::trash(Path::new("/")), Err(SysError::Unsupported(_))));
    }

    #[test]
    fn real_environment_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("e2e.txt");
        std::fs::write(&file, b"end to end").unwrap();
        let r = super::super::trash(&file).unwrap();
        assert!(!file.exists());
        let loc = r.location.clone().unwrap();
        assert!(loc.ends_with("files/e2e.txt") || loc.to_string_lossy().contains("files/e2e.txt"));
        super::super::restore(&r).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"end to end");
    }

    /// A data dir on a different device from `/dev/shm` (so the home trash is not usable and the
    /// per-mount trash is chosen) with a sticky `.Trash`. `None` when the host has no such setup.
    fn shared_setup() -> Option<(tempfile::TempDir, Fx, PathBuf)> {
        let shm = tempfile::Builder::new().prefix("dstrash").tempdir_in("/dev/shm").ok()?;
        let f = fx();
        if std::fs::metadata(shm.path()).unwrap().dev() == std::fs::metadata(&f.data).unwrap().dev() {
            return None;
        }
        let top = std::fs::canonicalize(&f.data).unwrap();
        std::fs::create_dir(top.join(".Trash")).unwrap();
        std::fs::set_permissions(top.join(".Trash"), std::fs::Permissions::from_mode(0o1777)).unwrap();
        Some((shm, f, top))
    }

    fn env_on(shm: &tempfile::TempDir, top: &Path, uid: u32, owner: u32) -> Env {
        Env {
            home_trash: Some(shm.path().join("Trash")),
            uid,
            owner,
            deletion_date: DATE.into(),
            force_topdir: Some(top.to_path_buf()),
        }
    }

    #[test]
    fn a_planted_symlink_in_the_shared_trash_is_never_followed() {
        let Some((shm, f, top)) = shared_setup() else { return };
        // Another user pre-creates `.Trash/<our uid>` as a link into a place they control.
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), top.join(".Trash/31")).unwrap();
        std::fs::write(f.data.join("a"), b"a").unwrap();
        let r = trash_with(&env_on(&shm, &top, 31, me()), &f.data.join("a")).unwrap();
        assert_eq!(r.location.unwrap(), top.join(".Trash-31/files/a"), "fell back to .Trash-$uid");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0, "nothing went through the link");
    }

    #[test]
    fn a_shared_trash_folder_owned_by_someone_else_is_not_used() {
        let Some((shm, f, top)) = shared_setup() else { return };
        // `.Trash/32` exists and belongs to a user other than the one we pretend to be.
        std::fs::create_dir(top.join(".Trash/32")).unwrap();
        std::fs::write(f.data.join("a"), b"a").unwrap();
        let r = trash_with(&env_on(&shm, &top, 32, me() + 1), &f.data.join("a")).unwrap();
        assert_eq!(r.location.unwrap(), top.join(".Trash-32/files/a"));
        assert!(!top.join(".Trash/32/files").exists(), "nothing written into the foreign folder");
    }

    #[test]
    fn our_own_loose_trash_folder_is_tightened_and_used() {
        let Some((shm, f, top)) = shared_setup() else { return };
        std::fs::create_dir(top.join(".Trash/33")).unwrap();
        std::fs::set_permissions(top.join(".Trash/33"), std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::write(f.data.join("a"), b"a").unwrap();
        let r = trash_with(&env_on(&shm, &top, 33, me()), &f.data.join("a")).unwrap();
        assert_eq!(r.location.unwrap(), top.join(".Trash/33/files/a"));
        let mode = std::fs::metadata(top.join(".Trash/33")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn a_planted_per_user_trash_link_is_refused_not_followed() {
        let Some((shm, f, top)) = shared_setup() else { return };
        // No usable shared `.Trash` (not sticky) and `.Trash-<uid>` is a link someone planted.
        std::fs::set_permissions(top.join(".Trash"), std::fs::Permissions::from_mode(0o777)).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), top.join(".Trash-34")).unwrap();
        std::fs::write(f.data.join("a"), b"a").unwrap();
        let err = trash_with(&env_on(&shm, &top, 34, me()), &f.data.join("a")).unwrap_err();
        assert!(matches!(err, SysError::Unsupported(_)), "{err:?}");
        assert!(f.data.join("a").exists(), "the item was left alone");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_per_user_trash_folder_owned_by_someone_else_is_refused() {
        let Some((shm, f, top)) = shared_setup() else { return };
        std::fs::set_permissions(top.join(".Trash"), std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::create_dir(top.join(".Trash-35")).unwrap();
        std::fs::write(f.data.join("a"), b"a").unwrap();
        let err = trash_with(&env_on(&shm, &top, 35, me() + 1), &f.data.join("a")).unwrap_err();
        assert!(matches!(err, SysError::Unsupported(_)), "{err:?}");
        assert!(f.data.join("a").exists());
    }
}
