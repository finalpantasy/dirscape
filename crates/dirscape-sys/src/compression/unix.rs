//! macOS (APFS/HFS+ decmpfs through `ditto`) and Linux (btrfs through `btrfs-progs`).
//!
//! The orchestration is generic over a [`Runner`], so the safety rules around the swap run in unit
//! tests on every Unix with a fake tool instead of needing a Mac or a btrfs volume.

use super::{CompressionMethod, CompressionOutcome, FsSupport, batches};
use crate::{Result, SysError};
use dirscape_core::CancelToken;
use std::ffi::OsString;
use std::fs::Metadata;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub(super) fn dir_is_boundary(md: &Metadata, root: &Metadata) -> bool {
    md.dev() != root.dev()
}

#[cfg(target_os = "macos")]
pub(super) fn ineligible_reason(_path: &Path, md: &Metadata) -> Option<&'static str> {
    use std::os::macos::fs::MetadataExt as _;
    const UF_COMPRESSED: u32 = 0x20;
    const SF_RESTRICTED: u32 = 0x0008_0000;
    const SF_DATALESS: u32 = 0x4000_0000;
    let flags = md.st_flags();
    if flags & SF_DATALESS != 0 {
        Some("iCloud placeholder (not downloaded)")
    } else if flags & SF_RESTRICTED != 0 {
        Some("protected by the system")
    } else if flags & UF_COMPRESSED != 0 {
        Some("already compressed")
    } else if md.nlink() > 1 {
        Some("hard linked")
    } else {
        None
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn ineligible_reason(_path: &Path, _md: &Metadata) -> Option<&'static str> {
    None
}

/// Bytes allocated on disk (a compressed file reports its compressed size).
pub(super) fn on_disk_size(_path: &Path, md: &Metadata) -> Option<u64> {
    Some(md.blocks() * 512)
}

// ---------------------------------------------------------------------------------------------
// Filesystem detection
// ---------------------------------------------------------------------------------------------

fn find_in_path(name: &str, extra: &[&str]) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(extra.iter().map(PathBuf::from));
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

fn find_btrfs() -> Option<PathBuf> {
    find_in_path("btrfs", &["/usr/bin", "/usr/sbin", "/bin", "/sbin"])
}

fn find_ditto() -> Option<PathBuf> {
    let p = PathBuf::from("/usr/bin/ditto");
    p.is_file().then_some(p)
}

#[cfg(target_os = "linux")]
fn fs_name(dir: &Path) -> std::io::Result<(String, bool)> {
    use std::ffi::CString;
    let c = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: zeroed statfs is a valid out-parameter; `c` is NUL-terminated.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let magic = (st.f_type as u64) & 0xFFFF_FFFF;
    Ok(linux_fs_name(magic))
}

/// `(display name, is btrfs)` for a `statfs` magic number. Pure.
#[cfg(any(target_os = "linux", test))]
pub(super) fn linux_fs_name(magic: u64) -> (String, bool) {
    let name = match magic {
        0x9123_683E => return ("btrfs".into(), true),
        0xEF53 => "ext2/3/4",
        0x5846_5342 => "xfs",
        0x0102_1994 => "tmpfs",
        0x2FC1_2FC1 => "zfs",
        0xF2F5_2010 => "f2fs",
        0x794C_7630 => "overlayfs",
        0x6969 => "nfs",
        0x0102_1997 => "9p",
        0x6573_5546 => "fuse",
        0x5346_544E => "ntfs",
        0x4D44 => "fat",
        other => return (format!("filesystem 0x{other:x}"), false),
    };
    (name.into(), false)
}

#[cfg(target_os = "macos")]
fn fs_name(dir: &Path) -> std::io::Result<(String, bool)> {
    use std::ffi::CString;
    let c = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: zeroed statfs is a valid out-parameter; `c` is NUL-terminated.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let raw: Vec<u8> = st.f_fstypename.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    let name = String::from_utf8_lossy(&raw).into_owned();
    let decmpfs = name == "apfs" || name == "hfs";
    Ok((name, decmpfs))
}

pub(super) fn detect(dir: &Path) -> Result<FsSupport> {
    let (name, capable) = fs_name(dir).map_err(|e| crate::util::map_io(e, dir))?;
    #[cfg(target_os = "macos")]
    {
        if !capable {
            return Ok(FsSupport {
                method: None,
                supported: false,
                apply_supported: false,
                note: format!("Transparent compression needs APFS or HFS+; this volume is {name}."),
            });
        }
        let have = find_ditto().is_some();
        Ok(FsSupport {
            method: Some(CompressionMethod::ApfsDecmpfs),
            supported: true,
            apply_supported: have,
            note: if have {
                "APFS transparent compression via ditto. Each file is copied and swapped, so open files are skipped and file identity (inode) changes.".into()
            } else {
                "/usr/bin/ditto was not found, so compression cannot be applied.".into()
            },
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        if !capable {
            return Ok(FsSupport {
                method: None,
                supported: false,
                apply_supported: false,
                note: format!("Transparent compression is only handled on btrfs; this is {name} (report only)."),
            });
        }
        let have = find_btrfs().is_some();
        Ok(FsSupport {
            method: Some(CompressionMethod::BtrfsZstd),
            supported: true,
            apply_supported: have,
            note: if have {
                "btrfs zstd. Recompressing un-shares reflinked or snapshotted data, so space can grow for those files.".into()
            } else {
                "btrfs-progs (`btrfs`) was not found on PATH, so compression cannot be applied.".into()
            },
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Running tools
// ---------------------------------------------------------------------------------------------

pub(super) struct RunResult {
    pub ok: bool,
    /// First line of stderr, trimmed and capped.
    pub detail: String,
}

pub(super) trait Runner {
    fn run(&self, program: &Path, args: &[OsString]) -> std::io::Result<RunResult>;
}

pub(super) struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, program: &Path, args: &[OsString]) -> std::io::Result<RunResult> {
        let out = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()?;
        let text = String::from_utf8_lossy(&out.stderr);
        let detail: String = text.lines().next().unwrap_or("").trim().chars().take(200).collect();
        Ok(RunResult { ok: out.status.success(), detail })
    }
}

fn tool_error(program: &Path, e: &std::io::Error) -> SysError {
    SysError::Other(format!("cannot run {}: {e}", program.display()))
}

// ---------------------------------------------------------------------------------------------
// macOS: copy with ditto, verify, swap
// ---------------------------------------------------------------------------------------------

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// `ditto` arguments for one file. Pure; unit-tested.
pub(super) fn ditto_args(compress: bool, src: &Path, tmp: &Path) -> Vec<OsString> {
    let flag = if compress { "--hfsCompression" } else { "--nopreserveHFSCompression" };
    vec![flag.into(), src.as_os_str().to_os_string(), tmp.as_os_str().to_os_string()]
}

fn temp_sibling(src: &Path) -> Option<PathBuf> {
    let name = src.file_name()?;
    let mut t = OsString::from(".");
    t.push(name);
    t.push(format!(".ds-tmp-{}", std::process::id()));
    if t.as_bytes().len() > 250 {
        return None;
    }
    Some(src.with_file_name(t))
}

/// Compress (or decompress) each file by copying it with `ditto` into a hidden sibling and
/// swapping it into place. A file is only replaced when the copy is complete, really changed the
/// on-disk size in the wanted direction, and the original did not change in the meantime.
pub(super) fn swap_files(
    files: &[(PathBuf, u64)],
    runner: &dyn Runner,
    tool: &Path,
    compress: bool,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> CompressionOutcome {
    let mut out = CompressionOutcome::default();
    for (n, (src, _)) in files.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        swap_one(src, runner, tool, compress, &mut out);
        progress(n as u64 + 1);
    }
    out
}

fn swap_one(src: &Path, runner: &dyn Runner, tool: &Path, compress: bool, out: &mut CompressionOutcome) {
    let Ok(md) = std::fs::symlink_metadata(src) else {
        return out.skip(src, "disappeared");
    };
    if !md.file_type().is_file() {
        return out.skip(src, "not a regular file");
    }
    if md.nlink() > 1 {
        return out.skip(src, "hard linked; a swap would break the link");
    }
    if md.uid() != euid() {
        return out.skip(src, "owned by another user");
    }
    let Some(tmp) = temp_sibling(src) else {
        return out.skip(src, "name too long");
    };
    let _ = std::fs::remove_file(&tmp);
    let discard = |why: String, out: &mut CompressionOutcome| {
        let _ = std::fs::remove_file(&tmp);
        out.skip(src, why);
    };

    match runner.run(tool, &ditto_args(compress, src, &tmp)) {
        Err(e) => return discard(format!("cannot run {}: {e}", tool.display()), out),
        Ok(r) if !r.ok => return discard(format!("copy failed: {}", r.detail), out),
        Ok(_) => {}
    }
    let Ok(tmd) = std::fs::symlink_metadata(&tmp) else {
        return discard("copy was not created".into(), out);
    };
    if tmd.len() != md.len() {
        return discard("copy has a different size".into(), out);
    }
    let (src_disk, tmp_disk) = (md.blocks() * 512, tmd.blocks() * 512);
    let useful = if compress { tmp_disk + 4096 <= src_disk } else { tmp_disk >= src_disk + 4096 };
    if !useful {
        return discard(
            if compress { "no saving".into() } else { "already uncompressed".into() },
            out,
        );
    }
    // The original must be exactly what we copied: same size, mtime and inode.
    match std::fs::symlink_metadata(src) {
        Ok(now) if now.len() == md.len() && now.mtime() == md.mtime() && now.mtime_nsec() == md.mtime_nsec() && now.ino() == md.ino() => {}
        _ => return discard("changed while it was being copied".into(), out),
    }
    let restore_meta = || -> std::io::Result<()> {
        std::fs::set_permissions(&tmp, md.permissions())?;
        let f = std::fs::OpenOptions::new().write(true).open(&tmp)?;
        f.set_modified(md.modified()?)?;
        Ok(())
    };
    if let Err(e) = restore_meta() {
        return discard(format!("cannot copy attributes: {e}"), out);
    }
    if let Err(e) = std::fs::rename(&tmp, src) {
        return discard(format!("cannot replace the file: {e}"), out);
    }
    out.files_done += 1;
    out.bytes_before += src_disk;
    out.bytes_after += tmp_disk;
}

// ---------------------------------------------------------------------------------------------
// Linux: btrfs
// ---------------------------------------------------------------------------------------------

/// `btrfs property set <dir> compression <algo>` arguments. Empty algorithm clears it. Pure.
pub(super) fn btrfs_property_args(dir: &Path, algo: &str) -> Vec<OsString> {
    vec!["property".into(), "set".into(), dir.as_os_str().to_os_string(), "compression".into(), algo.into()]
}

/// `btrfs filesystem defragment` arguments for a batch. `-f` flushes each file so that block
/// counts are accurate right away; `-czstd` recompresses. Pure.
pub(super) fn btrfs_defrag_args(compress: bool, files: &[(PathBuf, u64)]) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec!["filesystem".into(), "defragment".into(), "-f".into()];
    if compress {
        a.push("-czstd".into());
    }
    a.push("--".into());
    a.extend(files.iter().map(|(p, _)| p.as_os_str().to_os_string()));
    a
}

pub(super) fn btrfs_run(
    dir: &Path,
    files: &[(PathBuf, u64)],
    runner: &dyn Runner,
    tool: &Path,
    compress: bool,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<CompressionOutcome> {
    let mut out = CompressionOutcome::default();
    // New files under `dir` inherit the property. Failure only means they will not.
    let _ = runner.run(tool, &btrfs_property_args(dir, if compress { "zstd" } else { "" }));
    let mut processed = 0u64;
    for batch in batches(files, 64, 100_000, 64) {
        if cancel.is_cancelled() {
            break;
        }
        let before: Vec<Option<u64>> = batch
            .iter()
            .map(|(p, _)| std::fs::symlink_metadata(p).ok().map(|m| m.blocks() * 512))
            .collect();
        let res = runner
            .run(tool, &btrfs_defrag_args(compress, batch))
            .map_err(|e| tool_error(tool, &e))?;
        for ((p, _), b) in batch.iter().zip(before) {
            processed += 1;
            let after = std::fs::symlink_metadata(p).ok().map(|m| m.blocks() * 512);
            match (b, after) {
                (Some(b), Some(a)) if (compress && a < b) || (!compress && a > b) => {
                    out.files_done += 1;
                    out.bytes_before += b;
                    out.bytes_after += a;
                }
                (Some(_), Some(_)) => out.skip(
                    p,
                    if res.ok { "no change".to_string() } else { format!("btrfs: {}", res.detail) },
                ),
                _ => out.skip(p, "disappeared"),
            }
        }
        progress(processed);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------------------------

fn run_method(
    dir: &Path,
    files: &[(PathBuf, u64)],
    method: CompressionMethod,
    compress: bool,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<CompressionOutcome> {
    match method {
        CompressionMethod::ApfsDecmpfs => {
            let ditto = find_ditto().ok_or_else(|| SysError::Unsupported("ditto not found".into()))?;
            Ok(swap_files(files, &SystemRunner, &ditto, compress, cancel, progress))
        }
        CompressionMethod::BtrfsZstd => {
            let btrfs = find_btrfs().ok_or_else(|| SysError::Unsupported("btrfs not found".into()))?;
            btrfs_run(dir, files, &SystemRunner, &btrfs, compress, cancel, progress)
        }
        other => Err(SysError::Unsupported(format!("{other:?} does not exist on this OS"))),
    }
}

pub(super) fn apply(
    dir: &Path,
    files: &[(PathBuf, u64)],
    method: CompressionMethod,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<CompressionOutcome> {
    run_method(dir, files, method, true, cancel, progress)
}

pub(super) fn remove(
    dir: &Path,
    files: &[(PathBuf, u64)],
    method: CompressionMethod,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<CompressionOutcome> {
    run_method(dir, files, method, false, cancel, progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn linux_magic_names() {
        assert_eq!(linux_fs_name(0x9123_683E), ("btrfs".into(), true));
        assert_eq!(linux_fs_name(0xEF53), ("ext2/3/4".into(), false));
        assert!(!linux_fs_name(0x1234_5678).1);
    }

    #[test]
    fn command_lines() {
        let a = ditto_args(true, Path::new("/d/a"), Path::new("/d/.a.tmp"));
        assert_eq!(a, ["--hfsCompression", "/d/a", "/d/.a.tmp"].map(OsString::from));
        let a = ditto_args(false, Path::new("/d/a"), Path::new("/d/.a.tmp"));
        assert_eq!(a[0], OsString::from("--nopreserveHFSCompression"));
        let p = btrfs_property_args(Path::new("/m/x"), "zstd");
        assert_eq!(p, ["property", "set", "/m/x", "compression", "zstd"].map(OsString::from));
        let files = vec![(PathBuf::from("/m/x/-weird"), 1u64), (PathBuf::from("/m/x/b"), 1)];
        let d = btrfs_defrag_args(true, &files);
        assert_eq!(
            d,
            ["filesystem", "defragment", "-f", "-czstd", "--", "/m/x/-weird", "/m/x/b"].map(OsString::from)
        );
        assert!(!btrfs_defrag_args(false, &files).contains(&OsString::from("-czstd")));
    }

    /// Fake `ditto`: the "compressed" copy is a sparse file of the same length (zero blocks).
    struct Fake {
        calls: RefCell<Vec<Vec<OsString>>>,
        mode: Mode,
        touch_source: Option<PathBuf>,
    }
    #[derive(Clone, Copy)]
    enum Mode {
        Shrink,
        SameSize,
        Fail,
        WrongLen,
    }
    impl Runner for Fake {
        fn run(&self, _p: &Path, args: &[OsString]) -> std::io::Result<RunResult> {
            self.calls.borrow_mut().push(args.to_vec());
            let src = PathBuf::from(&args[1]);
            let tmp = PathBuf::from(&args[2]);
            match self.mode {
                Mode::Fail => return Ok(RunResult { ok: false, detail: "boom".into() }),
                Mode::SameSize => {
                    std::fs::copy(&src, &tmp)?;
                }
                Mode::Shrink => {
                    let f = std::fs::File::create(&tmp)?;
                    f.set_len(std::fs::metadata(&src)?.len())?;
                }
                Mode::WrongLen => {
                    std::fs::write(&tmp, b"x")?;
                }
            }
            if let Some(p) = &self.touch_source {
                // Simulate a writer appending while we copy.
                let mut data = std::fs::read(p)?;
                data.push(1);
                std::fs::write(p, data)?;
            }
            Ok(RunResult { ok: true, detail: String::new() })
        }
    }
    fn fake(mode: Mode) -> Fake {
        Fake { calls: RefCell::new(vec![]), mode, touch_source: None }
    }

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("data.bin");
        std::fs::write(&f, vec![5u8; 200_000]).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        (d, f)
    }

    fn run_one(f: &Path, r: &Fake, compress: bool) -> CompressionOutcome {
        swap_files(&[(f.to_path_buf(), 200_000)], r, Path::new("ditto"), compress, &CancelToken::new(), &mut |_| {})
    }

    fn leftovers(d: &Path) -> Vec<String> {
        std::fs::read_dir(d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("ds-tmp"))
            .collect()
    }

    #[test]
    fn swap_happy_path_keeps_mode_mtime_and_cleans_up() {
        let (d, f) = setup();
        let before = std::fs::metadata(&f).unwrap();
        let out = run_one(&f, &fake(Mode::Shrink), true);
        assert_eq!(out.files_done, 1, "{out:?}");
        assert!(out.bytes_after + 4096 <= out.bytes_before);
        let after = std::fs::metadata(&f).unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
        assert_eq!(after.mtime(), before.mtime());
        assert!(leftovers(d.path()).is_empty());
    }

    #[test]
    fn swap_refuses_when_copy_is_not_better_or_not_complete() {
        for (mode, why) in [
            (Mode::SameSize, "no saving"),
            (Mode::WrongLen, "different size"),
            (Mode::Fail, "copy failed: boom"),
        ] {
            let (d, f) = setup();
            let out = run_one(&f, &fake(mode), true);
            assert_eq!(out.files_done, 0);
            assert!(out.skipped[0].1.contains(why), "{:?}", out.skipped);
            assert_eq!(std::fs::read(&f).unwrap(), vec![5u8; 200_000], "original must stay intact");
            assert!(leftovers(d.path()).is_empty());
        }
    }

    #[test]
    fn swap_aborts_if_the_original_changed_meanwhile() {
        let (d, f) = setup();
        let mut r = fake(Mode::Shrink);
        r.touch_source = Some(f.clone());
        let out = run_one(&f, &r, true);
        assert_eq!(out.files_done, 0);
        assert!(out.skipped[0].1.contains("changed"), "{:?}", out.skipped);
        // The writer's data survived.
        assert_eq!(std::fs::metadata(&f).unwrap().len(), 200_001);
        assert!(leftovers(d.path()).is_empty());
    }

    #[test]
    fn swap_skips_hard_links_and_non_files_and_decompress_direction() {
        let (d, f) = setup();
        std::fs::hard_link(&f, d.path().join("alias")).unwrap();
        let r = fake(Mode::Shrink);
        let out = run_one(&f, &r, true);
        assert_eq!(out.files_skipped, 1);
        assert!(r.calls.borrow().is_empty(), "no tool call for a hard-linked file");
        let out = swap_files(&[(d.path().join("gone"), 1)], &r, Path::new("d"), true, &CancelToken::new(), &mut |_| {});
        assert_eq!(out.files_skipped, 1);
        // Decompress direction requires the copy to be larger on disk; the fake's sparse copy is not.
        let (_d2, f2) = setup();
        let out = run_one(&f2, &fake(Mode::Shrink), false);
        assert_eq!(out.files_done, 0);
        assert!(out.skipped[0].1.contains("already uncompressed"));
        // Flags in the call.
        let r = fake(Mode::SameSize);
        let _ = run_one(&f2, &r, false);
        assert_eq!(r.calls.borrow()[0][0], OsString::from("--nopreserveHFSCompression"));
    }

    #[test]
    fn swap_reports_progress_and_honors_cancel() {
        let d = tempfile::tempdir().unwrap();
        let files: Vec<(PathBuf, u64)> = (0..4)
            .map(|i| {
                let p = d.path().join(format!("f{i}"));
                std::fs::write(&p, vec![1u8; 50_000]).unwrap();
                (p, 50_000)
            })
            .collect();
        let c = CancelToken::new();
        let mut seen = vec![];
        let out = swap_files(&files, &fake(Mode::Shrink), Path::new("d"), true, &c, &mut |n| {
            seen.push(n);
            if n == 2 {
                c.cancel();
            }
        });
        assert_eq!(seen, vec![1, 2]);
        assert_eq!(out.files_done, 2);
    }

    /// Fake btrfs: "defragment -czstd" turns each file sparse (zero blocks).
    struct FakeBtrfs {
        calls: RefCell<Vec<Vec<OsString>>>,
    }
    impl Runner for FakeBtrfs {
        fn run(&self, _p: &Path, args: &[OsString]) -> std::io::Result<RunResult> {
            self.calls.borrow_mut().push(args.to_vec());
            if args[0] == "filesystem" && args.contains(&OsString::from("-czstd")) {
                for a in args.iter().skip_while(|a| *a != "--").skip(1) {
                    let len = std::fs::metadata(a)?.len();
                    let f = std::fs::File::create(a)?;
                    f.set_len(len)?;
                }
            }
            Ok(RunResult { ok: true, detail: String::new() })
        }
    }

    #[test]
    fn btrfs_flow_sets_property_then_defragments_in_batches() {
        let d = tempfile::tempdir().unwrap();
        let files: Vec<(PathBuf, u64)> = (0..3)
            .map(|i| {
                let p = d.path().join(format!("f{i}"));
                std::fs::write(&p, vec![9u8; 80_000]).unwrap();
                (p, 80_000)
            })
            .collect();
        let r = FakeBtrfs { calls: RefCell::new(vec![]) };
        let mut last = 0;
        let out = btrfs_run(d.path(), &files, &r, Path::new("btrfs"), true, &CancelToken::new(), &mut |n| last = n).unwrap();
        assert_eq!(out.files_done, 3, "{out:?}");
        assert_eq!(last, 3);
        let calls = r.calls.borrow();
        assert_eq!(calls[0][0], OsString::from("property"));
        assert_eq!(calls[0][4], OsString::from("zstd"));
        assert_eq!(calls[1][0], OsString::from("filesystem"));
        // Decompress: property cleared, plain defragment, nothing "improves" in the fake.
        drop(calls);
        let r2 = FakeBtrfs { calls: RefCell::new(vec![]) };
        let out = btrfs_run(d.path(), &files, &r2, Path::new("btrfs"), false, &CancelToken::new(), &mut |_| {}).unwrap();
        assert_eq!(out.files_done, 0);
        assert_eq!(r2.calls.borrow()[0][4], OsString::from(""));
    }

    #[test]
    fn plain_filesystem_is_report_only() {
        let d = tempfile::tempdir().unwrap();
        let s = detect(d.path()).unwrap();
        // The test machine's temp dir is not btrfs (and on a Mac it may be APFS).
        if !s.supported {
            assert_eq!(s.method, None);
            assert!(!s.apply_supported);
            assert!(s.note.contains("report only") || s.note.contains("needs APFS"));
        }
    }
}
