//! NTFS compression through `compact.exe` (Windows Overlay Filter, LZX / XPRESS).

use super::{CompressionMethod, CompressionOutcome, FsSupport, batches};
use crate::{Result, SysError};
use dirscape_core::CancelToken;
use std::ffi::OsString;
use std::fs::Metadata;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Storage::FileSystem::{
    GetCompressedFileSizeW, GetDriveTypeW, GetVolumeInformationW, GetVolumePathNameW,
};

const ATTR_SYSTEM: u32 = 0x4;
const ATTR_SPARSE: u32 = 0x200;
const ATTR_REPARSE: u32 = 0x400;
const ATTR_COMPRESSED: u32 = 0x800;
const ATTR_OFFLINE: u32 = 0x1000;
const ATTR_ENCRYPTED: u32 = 0x4000;
const ATTR_RECALL_ON_OPEN: u32 = 0x4_0000;
const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
const DRIVE_REMOTE: u32 = 4;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const INVALID_FILE_SIZE: u32 = 0xFFFF_FFFF;
const NO_ERROR: u32 = 0;
/// Command line budget per `compact.exe` call (the OS limit is 32767 characters).
const MAX_CMD_CHARS: usize = 24_000;
const MAX_FILES_PER_CALL: usize = 64;

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

pub(super) fn dir_is_boundary(md: &Metadata, _root: &Metadata) -> bool {
    md.file_attributes() & ATTR_REPARSE != 0
}

/// Reasons a file must not be touched. Cloud placeholders are skipped so that reading them for
/// the estimate can never trigger a download.
pub(super) fn ineligible_reason(_path: &Path, md: &Metadata) -> Option<&'static str> {
    let a = md.file_attributes();
    if a & ATTR_REPARSE != 0 {
        Some("reparse point")
    } else if a & (ATTR_OFFLINE | ATTR_RECALL_ON_OPEN | ATTR_RECALL_ON_DATA_ACCESS) != 0 {
        Some("cloud placeholder")
    } else if a & ATTR_ENCRYPTED != 0 {
        Some("encrypted")
    } else if a & ATTR_SYSTEM != 0 {
        Some("system file")
    } else if a & ATTR_SPARSE != 0 {
        Some("sparse file")
    } else if a & ATTR_COMPRESSED != 0 {
        Some("already NTFS-compressed")
    } else {
        None
    }
}

/// Bytes the file occupies on disk (compressed size for compressed files).
pub(super) fn on_disk_size(path: &Path, _md: &Metadata) -> Option<u64> {
    let w = wide(path);
    let mut high = 0u32;
    // SAFETY: NUL-terminated path and a valid out-pointer.
    let low = unsafe { GetCompressedFileSizeW(w.as_ptr(), &mut high) };
    if low == INVALID_FILE_SIZE && unsafe { GetLastError() } != NO_ERROR {
        return None;
    }
    Some(((high as u64) << 32) | low as u64)
}

fn compact_exe() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("windir"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("compact.exe")
}

fn volume_info(dir: &Path) -> Result<(PathBuf, String, u32)> {
    let w = wide(dir);
    let mut root = vec![0u16; 1024];
    // SAFETY: `root` is writable for its stated length.
    if unsafe { GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let n = root.iter().position(|&c| c == 0).unwrap_or(root.len());
    root.truncate(n + 1);
    // SAFETY: NUL-terminated root.
    let drive = unsafe { GetDriveTypeW(root.as_ptr()) };
    let mut fs = vec![0u16; 64];
    // SAFETY: `fs` is writable; the other outputs are optional.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let n = fs.iter().position(|&c| c == 0).unwrap_or(fs.len());
    let name = String::from_utf16_lossy(&fs[..n]);
    let root_path = PathBuf::from(OsString::from_wide(&root[..root.len() - 1]));
    Ok((root_path, name, drive))
}

pub(super) fn detect(dir: &Path) -> Result<FsSupport> {
    let (root, fs, drive) = volume_info(dir)?;
    if drive == DRIVE_REMOTE {
        return Ok(FsSupport {
            method: None,
            supported: false,
            apply_supported: false,
            note: format!("{} is a network volume; NTFS compression cannot be applied remotely.", root.display()),
        });
    }
    if !fs.eq_ignore_ascii_case("NTFS") {
        return Ok(FsSupport {
            method: None,
            supported: false,
            apply_supported: false,
            note: format!("Transparent compression needs NTFS; {} is {fs}.", root.display()),
        });
    }
    let have_tool = compact_exe().is_file();
    Ok(FsSupport {
        method: Some(CompressionMethod::NtfsLzx),
        supported: true,
        apply_supported: have_tool,
        note: if have_tool {
            "NTFS LZX via compact.exe; best for files that are read often and rarely changed.".into()
        } else {
            "compact.exe was not found in System32, so compression cannot be applied.".into()
        },
    })
}

fn exe_arg(method: CompressionMethod) -> Result<&'static str> {
    match method {
        CompressionMethod::NtfsLzx => Ok("/exe:lzx"),
        CompressionMethod::NtfsXpress8k => Ok("/exe:xpress8k"),
        other => Err(SysError::Unsupported(format!("{other:?} is not an NTFS method"))),
    }
}

/// Run `compact.exe <flags> <files>`; returns true if it exited with 0.
fn run_compact(flags: &[&str], files: &[(PathBuf, u64)]) -> Result<bool> {
    let out = Command::new(compact_exe())
        .args(flags)
        .args(files.iter().map(|(p, _)| p))
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| SysError::Other(format!("cannot run compact.exe: {e}")))?;
    Ok(out.success())
}

fn run(
    files: &[(PathBuf, u64)],
    flags: &[&str],
    compressing: bool,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<CompressionOutcome> {
    let mut outcome = CompressionOutcome::default();
    let mut processed = 0u64;
    let fixed: usize = flags.iter().map(|f| f.len() + 1).sum::<usize>() + 64;
    for batch in batches(files, fixed, MAX_CMD_CHARS, MAX_FILES_PER_CALL) {
        if cancel.is_cancelled() {
            break;
        }
        // Decide per file what is worth attempting, remembering its on-disk size now.
        let mut attempt: Vec<(PathBuf, u64)> = Vec::new();
        let mut before: Vec<u64> = Vec::new();
        for (p, size) in batch {
            let Some(b) = std::fs::metadata(p).ok().and_then(|m| on_disk_size(p, &m)) else {
                outcome.skip(p, "cannot read its size");
                processed += 1;
                continue;
            };
            let looks_compressed = (b as f64) < 0.85 * *size as f64;
            if compressing && looks_compressed {
                outcome.skip(p, "already compressed");
                processed += 1;
            } else if !compressing && !looks_compressed {
                // Nothing to undo for this file; it is not counted at all.
                processed += 1;
            } else {
                attempt.push((p.clone(), *size));
                before.push(b);
            }
        }
        if !attempt.is_empty() {
            let ok = run_compact(flags, &attempt)?;
            for ((p, size), b) in attempt.iter().zip(before) {
                processed += 1;
                let after = std::fs::metadata(p).ok().and_then(|m| on_disk_size(p, &m));
                match after {
                    Some(a) if (compressing && a < b) || (!compressing && a > b) => {
                        outcome.files_done += 1;
                        outcome.bytes_before += b;
                        outcome.bytes_after += a;
                    }
                    Some(_) => {
                        outcome.skip(
                            p,
                            if ok { "no saving, or the file is in use" } else { "compact.exe could not process it (in use or access denied)" },
                        );
                    }
                    None => outcome.skip(p, "disappeared while compressing"),
                }
                let _ = size;
            }
        }
        progress(processed);
    }
    Ok(outcome)
}

pub(super) fn apply(
    _dir: &Path,
    files: &[(PathBuf, u64)],
    method: CompressionMethod,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<CompressionOutcome> {
    let exe = exe_arg(method)?;
    run(files, &["/c", "/i", "/a", "/q", exe], true, cancel, progress)
}

pub(super) fn remove(
    _dir: &Path,
    files: &[(PathBuf, u64)],
    method: CompressionMethod,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<CompressionOutcome> {
    // `/u /exe` undoes WOF compression only; the user's own LZNT1 compression is left alone.
    exe_arg(method)?;
    run(files, &["/u", "/i", "/a", "/q", "/exe"], false, cancel, progress)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{noise_bytes, text_bytes};
    use super::super::*;

    fn on_ntfs(dir: &Path) -> bool {
        matches!(imp::detect(dir), Ok(s) if s.supported && s.apply_supported)
    }

    #[test]
    fn detect_reports_ntfs_or_a_reason() {
        let d = tempfile::tempdir().unwrap();
        let s = imp::detect(d.path()).unwrap();
        assert!(!s.note.is_empty());
        if s.supported {
            assert_eq!(s.method, Some(CompressionMethod::NtfsLzx));
        } else {
            assert_eq!(s.method, None);
            assert!(!s.apply_supported);
        }
    }

    #[test]
    fn apply_and_remove_round_trip_on_ntfs() {
        let d = tempfile::tempdir().unwrap();
        if !on_ntfs(d.path()) {
            eprintln!("skipped: temp dir is not NTFS");
            return;
        }
        let compressible = text_bytes(400_000);
        let noise = noise_bytes(200_000, 9);
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(d.path().join("a.txt"), &compressible).unwrap();
        std::fs::write(d.path().join("sub/b.log"), &compressible).unwrap();
        std::fs::write(d.path().join("rand.bin"), &noise).unwrap();
        std::fs::write(d.path().join("tiny.txt"), b"tiny").unwrap();
        std::fs::write(d.path().join("pic.jpg"), &compressible).unwrap();

        let disk = |n: &str| {
            let p = d.path().join(n);
            imp::on_disk_size(&p, &std::fs::metadata(&p).unwrap()).unwrap()
        };
        let before_a = disk("a.txt");
        assert!(before_a >= 400_000);

        let advice = advise(d.path(), &AdviseOptions::default(), &CancelToken::new()).unwrap();
        assert!(advice.supported && advice.apply_supported, "{advice:?}");
        assert_eq!(advice.method, Some(CompressionMethod::NtfsLzx));
        assert!(advice.sampled_files >= 3);
        assert!(advice.estimated_saved_bytes > 400_000, "{advice:?}");
        assert!(!advice.already_compressed);

        let mut last = 0;
        let out = apply(d.path(), CompressionMethod::NtfsLzx, &CancelToken::new(), &mut |n| last = n).unwrap();
        assert_eq!(out.files_done, 2, "{out:?}");
        assert!(out.bytes_before > out.bytes_after + 600_000, "{out:?}");
        assert!(last >= 3);
        assert!(disk("a.txt") < before_a / 4, "a.txt still {} bytes on disk", disk("a.txt"));
        // Content intact, excluded files untouched.
        assert_eq!(std::fs::read(d.path().join("a.txt")).unwrap(), compressible);
        assert_eq!(std::fs::read(d.path().join("sub/b.log")).unwrap(), compressible);
        assert!(disk("pic.jpg") >= 400_000, "jpg must not be compressed");
        assert!(disk("tiny.txt") <= 4096);

        // Second apply: everything compressible is already done.
        let again = apply(d.path(), CompressionMethod::NtfsLzx, &CancelToken::new(), &mut |_| {}).unwrap();
        assert_eq!(again.files_done, 0, "{again:?}");
        let adv2 = advise(d.path(), &AdviseOptions::default(), &CancelToken::new()).unwrap();
        assert!(adv2.already_compressed, "{adv2:?}");

        let back = remove(d.path(), CompressionMethod::NtfsLzx, &CancelToken::new(), &mut |_| {}).unwrap();
        assert_eq!(back.files_done, 2, "{back:?}");
        assert!(disk("a.txt") >= 400_000);
        assert_eq!(std::fs::read(d.path().join("a.txt")).unwrap(), compressible);
    }

    #[test]
    fn cancelled_apply_returns_partial_outcome() {
        let d = tempfile::tempdir().unwrap();
        if !on_ntfs(d.path()) {
            return;
        }
        std::fs::write(d.path().join("a.txt"), text_bytes(100_000)).unwrap();
        let c = CancelToken::new();
        let out = apply(d.path(), CompressionMethod::NtfsLzx, &c, &mut |_| c.cancel()).unwrap();
        // The cancel fired after the first (only) batch: that batch is reported.
        assert_eq!(out.files_done + out.files_skipped, 1);
    }

    /// Not run by default. Copies up to `DIRSCAPE_CALIBRATE_MB` (default 120) MiB of the folders
    /// listed in `DIRSCAPE_CALIBRATE_DIRS` (`;` separated) into a temp dir one by one, compares
    /// `advise`'s estimate with what `compact /exe:lzx` really saved, and prints the ratio.
    /// Used to pick the scale constants in `method_ratio`.
    ///
    /// `cargo test -p dirscape-sys calibrate_against_compact -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn calibrate_against_compact() {
        let Some(dirs) = std::env::var_os("DIRSCAPE_CALIBRATE_DIRS") else {
            eprintln!("set DIRSCAPE_CALIBRATE_DIRS to try this");
            return;
        };
        let limit: u64 = std::env::var("DIRSCAPE_CALIBRATE_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(120) << 20;
        let tree_disk = |root: &Path| {
            let (mut logical, mut disk) = (0u64, 0u64);
            walk_files(root, &CancelToken::new(), &mut |p, md| {
                logical += md.len();
                disk += imp::on_disk_size(p, md).unwrap_or(md.len());
            })
            .unwrap();
            (logical, disk)
        };
        for src in std::env::split_paths(&dirs) {
            let d = tempfile::tempdir().unwrap();
            if !on_ntfs(d.path()) {
                eprintln!("temp dir is not NTFS");
                return;
            }
            let mut copied = 0u64;
            walk_files(&src, &CancelToken::new(), &mut |p, md| {
                if copied >= limit || md.len() < (16 << 10) || md.len() > (64 << 20) || is_incompressible_ext(p) {
                    return;
                }
                let rel = p.strip_prefix(&src).unwrap();
                let to = d.path().join(rel);
                std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                if std::fs::copy(p, &to).is_ok() {
                    copied += md.len();
                }
            })
            .unwrap();
            let (logical, before) = tree_disk(d.path());
            let t = std::time::Instant::now();
            let all = AdviseOptions { max_sample_files: usize::MAX >> 1, max_sample_bytes: u64::MAX, ..Default::default() };
            let full = advise(d.path(), &all, &CancelToken::new()).unwrap();
            let sampled = advise(d.path(), &AdviseOptions::default(), &CancelToken::new()).unwrap();
            let advise_ms = t.elapsed().as_millis();
            let out = apply(d.path(), CompressionMethod::NtfsLzx, &CancelToken::new(), &mut |_| {}).unwrap();
            let (_, after) = tree_disk(d.path());
            let real = before.saturating_sub(after);
            eprintln!(
                "{}: {:.0} MiB logical, {:.0} MiB on disk; real saving {:.1} MiB ({:.1}%); estimate all files {:.1} MiB, default sample {:.1} MiB (ratio {:.2}); files done {}; advise {} ms",
                src.display(),
                logical as f64 / 1048576.0,
                before as f64 / 1048576.0,
                real as f64 / 1048576.0,
                100.0 * real as f64 / before.max(1) as f64,
                full.estimated_saved_bytes as f64 / 1048576.0,
                sampled.estimated_saved_bytes as f64 / 1048576.0,
                full.ratio,
                out.files_done,
                advise_ms,
            );
        }
    }
}
