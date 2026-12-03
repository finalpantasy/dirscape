//! Recycle Bin through `IFileOperation`.
//!
//! The operation runs on its own short-lived STA thread so the caller's COM state is never
//! touched. A progress sink captures the item the shell creates in the bin (`psiNewlyCreated` of
//! `PostDeleteItem`), which is the `$R...` payload that restore moves back. When the shell does
//! not report it, the `$I` records of the bin are searched for the original path.
//!
//! Safety: the flags ask for recycling (`FOFX_RECYCLEONDELETE`) and for a warning instead of a
//! silent permanent delete (`FOF_WANTNUKEWARNING`); volumes that have no Recycle Bin (network,
//! removable, optical) are refused up front, and a delete that produced no bin entry is reported
//! as an error.

use super::formats::{self, RecycleInfo};
use super::TrashReceipt;
use crate::{Result, SysError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{E_ABORT, E_ACCESSDENIED, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::UI::Shell::{
    FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
    FOFX_RECYCLEONDELETE, FileOperation, IFileOperation, IFileOperationProgressSink,
    IFileOperationProgressSink_Impl, IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::core::{BOOL, HRESULT, PCWSTR, Ref, implement};

const ERROR_FILE_NOT_FOUND_HR: u32 = 0x8007_0002;
const ERROR_PATH_NOT_FOUND_HR: u32 = 0x8007_0003;
const DRIVE_FIXED: u32 = 3;

#[derive(Default)]
struct SinkState {
    /// Path of the `$R` item the shell created for the (single) deleted item.
    recycled: Option<PathBuf>,
    delete_hr: Option<HRESULT>,
    saw_delete: bool,
}

#[implement(IFileOperationProgressSink)]
struct Sink {
    state: Arc<Mutex<SinkState>>,
}

fn item_path(item: &IShellItem) -> Option<PathBuf> {
    // SAFETY: GetDisplayName returns a CoTaskMem string that we free right after copying it.
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = name.to_string().ok();
        CoTaskMemFree(Some(name.0 as *const _));
        s.map(PathBuf::from)
    }
}

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for Sink_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _hr: HRESULT) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreRenameItem(&self, _f: u32, _i: Ref<'_, IShellItem>, _n: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _f: u32,
        _i: Ref<'_, IShellItem>,
        _n: &PCWSTR,
        _hr: HRESULT,
        _new: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreMoveItem(
        &self,
        _f: u32,
        _i: Ref<'_, IShellItem>,
        _d: Ref<'_, IShellItem>,
        _n: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _f: u32,
        _i: Ref<'_, IShellItem>,
        _d: Ref<'_, IShellItem>,
        _n: &PCWSTR,
        _hr: HRESULT,
        _new: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreCopyItem(
        &self,
        _f: u32,
        _i: Ref<'_, IShellItem>,
        _d: Ref<'_, IShellItem>,
        _n: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _f: u32,
        _i: Ref<'_, IShellItem>,
        _d: Ref<'_, IShellItem>,
        _n: &PCWSTR,
        _hr: HRESULT,
        _new: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreDeleteItem(&self, _f: u32, _i: Ref<'_, IShellItem>) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostDeleteItem(
        &self,
        _f: u32,
        _i: Ref<'_, IShellItem>,
        hr: HRESULT,
        new: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.saw_delete = true;
        st.delete_hr = Some(hr);
        if let Some(item) = new.as_ref() {
            st.recycled = item_path(item);
        }
        Ok(())
    }
    fn PreNewItem(&self, _f: u32, _d: Ref<'_, IShellItem>, _n: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _f: u32,
        _d: Ref<'_, IShellItem>,
        _n: &PCWSTR,
        _t: &PCWSTR,
        _a: u32,
        _hr: HRESULT,
        _new: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _t: u32, _s: u32) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn hr_error(hr: HRESULT, path: &Path) -> SysError {
    let code = hr.0 as u32;
    if hr == E_ACCESSDENIED || code == 0x8007_0020 {
        // 0x80070020: sharing violation, the file is open somewhere.
        SysError::AccessDenied(format!("{}: {}", path.display(), hr.message()))
    } else if code == ERROR_FILE_NOT_FOUND_HR || code == ERROR_PATH_NOT_FOUND_HR {
        SysError::NotFound(path.to_path_buf())
    } else if hr == E_ABORT {
        SysError::Cancelled
    } else {
        SysError::Other(format!("Recycle Bin operation failed for {}: {}", path.display(), hr.message()))
    }
}

/// Volumes whose deletes are permanent are refused before the shell is involved.
fn require_recycle_bin_volume(path: &Path) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let mut comps = path.components();
    let Some(std::path::Component::Prefix(prefix)) = comps.next() else {
        return Err(SysError::Unsupported(format!("{} has no drive letter", path.display())));
    };
    use std::path::Prefix;
    let letter = match prefix.kind() {
        Prefix::Disk(l) | Prefix::VerbatimDisk(l) => l as char,
        _ => {
            return Err(SysError::Unsupported(format!(
                "{} is not on a local drive; Windows has no Recycle Bin for it",
                path.display()
            )));
        }
    };
    let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain(Some(0)).collect();
    // SAFETY: NUL-terminated root path.
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    if kind != DRIVE_FIXED {
        return Err(SysError::Unsupported(format!(
            "drive {letter}: has no Recycle Bin (removable, network or optical); not deleting permanently"
        )));
    }
    Ok(())
}

fn run_on_sta<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    std::thread::spawn(move || {
        // SAFETY: balanced with CoUninitialize below when initialization succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let initialized = hr.is_ok();
        if !initialized && hr != RPC_E_CHANGED_MODE {
            return Err(SysError::Other(format!("CoInitializeEx failed: {}", hr.message())));
        }
        let r = f();
        if initialized {
            // SAFETY: matches the successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
        r
    })
    .join()
    .unwrap_or_else(|_| Err(SysError::Other("Recycle Bin worker thread panicked".into())))
}

pub fn trash(abs: &Path) -> Result<TrashReceipt> {
    require_recycle_bin_volume(abs)?;
    let size = crate::util::tree_size(abs, 200_000).unwrap_or(0);
    let original = abs.to_path_buf();
    let path = original.clone();
    let state = Arc::new(Mutex::new(SinkState::default()));
    let sink_state = state.clone();

    run_on_sta(move || {
        let w = wide(&path);
        // SAFETY: standard COM call sequence; every interface is released when dropped, and the
        // path buffer outlives the calls that read it.
        unsafe {
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)
                .map_err(|e| SysError::Other(format!("IFileOperation unavailable: {e}")))?;
            let flags = FOF_ALLOWUNDO.0
                | FOF_NOCONFIRMATION.0
                | FOF_NOERRORUI.0
                | FOF_SILENT.0
                | FOF_WANTNUKEWARNING.0
                | FOFX_RECYCLEONDELETE.0;
            op.SetOperationFlags(windows::Win32::UI::Shell::FILEOPERATION_FLAGS(flags))
                .map_err(|e| hr_error(e.code(), &path))?;
            let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None)
                .map_err(|e| hr_error(e.code(), &path))?;
            let sink: IFileOperationProgressSink = Sink { state: sink_state }.into();
            op.DeleteItem(&item, &sink).map_err(|e| hr_error(e.code(), &path))?;
            op.PerformOperations().map_err(|e| hr_error(e.code(), &path))?;
            let aborted: BOOL = op.GetAnyOperationsAborted().map_err(|e| hr_error(e.code(), &path))?;
            if aborted.as_bool() {
                return Err(SysError::Cancelled);
            }
        }
        Ok(())
    })?;

    let (recycled, delete_hr, saw) = {
        let st = state.lock().unwrap_or_else(|e| e.into_inner());
        (st.recycled.clone(), st.delete_hr, st.saw_delete)
    };
    if let Some(hr) = delete_hr {
        if hr.is_err() {
            return Err(hr_error(hr, &original));
        }
    }
    let location = match recycled {
        Some(p) => Some(p),
        // The shell did not tell us: look the item up in the bin by its original path.
        None => find_in_recycle_bin(&original).map(|(_, r)| r),
    };
    let Some(location) = location else {
        return Err(SysError::Other(format!(
            "{} left its folder but no Recycle Bin entry was found (saw delete callback: {saw}); \
             it may have been deleted permanently",
            original.display()
        )));
    };
    let token = location
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(TrashReceipt { original, location: Some(location), token, size })
}

fn bin_dir_for(original: &Path) -> Option<PathBuf> {
    let mut comps = original.components();
    let first = comps.next()?;
    let std::path::Component::Prefix(p) = first else { return None };
    let root = format!("{}\\", p.as_os_str().to_string_lossy());
    let sid = crate::ipc::current_user_id().ok()?;
    Some(PathBuf::from(root).join("$Recycle.Bin").join(sid))
}

/// `p` with every 8.3 short component (`RUNNER~1`) expanded, as the shell records it in `$I`
/// files. `p` itself is usually gone (it was just trashed), so the nearest existing ancestor is
/// expanded and the rest appended unchanged.
fn long_form(p: &Path) -> PathBuf {
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    let w = wide(p);
    let mut buf = vec![0u16; 1024];
    // SAFETY: `w` is NUL-terminated; `buf` is writable for its length.
    let n = unsafe { GetLongPathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n > 0 && n < buf.len() {
        use std::os::windows::ffi::OsStringExt;
        return PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]));
    }
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) if parent != p => long_form(parent).join(name),
        _ => p.to_path_buf(),
    }
}

/// Search the bin of `original`'s drive for the newest `$I` record naming it. Returns the parsed
/// record and the `$R` payload path (which must exist). Short (8.3) and long spellings match.
fn find_in_recycle_bin(original: &Path) -> Option<(RecycleInfo, PathBuf)> {
    let dir = bin_dir_for(original)?;
    let want = long_form(original).to_string_lossy().to_lowercase();
    let as_given = original.to_string_lossy().to_lowercase();
    let mut best: Option<(RecycleInfo, PathBuf)> = None;
    for entry in std::fs::read_dir(&dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(r_name) = formats::recycle_payload_name(&name) else { continue };
        let Ok(raw) = std::fs::read(entry.path()) else { continue };
        let Some(info) = formats::parse_recycle_info(&raw) else { continue };
        let recorded = info.original.to_lowercase();
        if recorded != want && recorded != as_given {
            continue;
        }
        let payload = dir.join(r_name);
        if std::fs::symlink_metadata(&payload).is_err() {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| info.deleted_filetime > b.deleted_filetime) {
            best = Some((info, payload));
        }
    }
    best
}

/// `location` must look like a bin payload: `...\$Recycle.Bin\...\$R...`.
fn looks_like_bin_payload(p: &Path) -> bool {
    let name_ok = p
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase().starts_with("$r"))
        .unwrap_or(false);
    let in_bin = p.components().any(|c| c.as_os_str().eq_ignore_ascii_case("$Recycle.Bin"));
    name_ok && in_bin
}

pub fn restore(receipt: &TrashReceipt) -> Result<PathBuf> {
    let location = match &receipt.location {
        Some(l) if std::fs::symlink_metadata(l).is_ok() => l.clone(),
        _ => find_in_recycle_bin(&receipt.original)
            .map(|(_, r)| r)
            .ok_or_else(|| SysError::NotFound(receipt.location.clone().unwrap_or_else(|| receipt.original.clone())))?,
    };
    if !looks_like_bin_payload(&location) {
        return Err(SysError::Other(format!(
            "{} is not a Recycle Bin item; refusing to move it",
            location.display()
        )));
    }
    super::move_back(&location, &receipt.original)?;
    // Drop the now stale `$I` record so the bin does not list a ghost. Best effort.
    if let (Some(dir), Some(name)) = (location.parent(), location.file_name()) {
        if let Some(i_name) = formats::recycle_info_name(&name.to_string_lossy()) {
            let _ = std::fs::remove_file(dir.join(i_name));
        }
    }
    Ok(receipt.original.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_shape_check() {
        assert!(looks_like_bin_payload(Path::new(r"C:\$Recycle.Bin\S-1-5-21-1\$RABC123.txt")));
        assert!(!looks_like_bin_payload(Path::new(r"C:\Users\x\$RABC123.txt")));
        assert!(!looks_like_bin_payload(Path::new(r"C:\$Recycle.Bin\S-1\notes.txt")));
    }

    #[test]
    fn trash_and_restore_a_file_and_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, b"hello recycle").unwrap();
        let receipt = crate::trash::trash(&file).unwrap();
        assert!(!file.exists());
        assert_eq!(receipt.original, file);
        assert_eq!(receipt.size, 13);
        let loc = receipt.location.clone().expect("location");
        assert!(looks_like_bin_payload(&loc), "{}", loc.display());
        assert!(loc.exists());
        // Restore puts the exact content back and cleans the bin.
        let back = crate::trash::restore(&receipt).unwrap();
        assert_eq!(back, file);
        assert_eq!(std::fs::read(&file).unwrap(), b"hello recycle");
        assert!(!loc.exists());
        let info = loc.parent().unwrap().join(formats::recycle_info_name(&receipt.token).unwrap());
        assert!(!info.exists(), "stale $I record left behind");

        // A directory tree.
        let tree = dir.path().join("tree");
        std::fs::create_dir_all(tree.join("a/b")).unwrap();
        std::fs::write(tree.join("a/b/f.bin"), [1u8; 100]).unwrap();
        std::fs::write(tree.join("top.txt"), [2u8; 50]).unwrap();
        let r2 = crate::trash::trash(&tree).unwrap();
        assert!(!tree.exists());
        assert_eq!(r2.size, 150);
        crate::trash::restore(&r2).unwrap();
        assert_eq!(std::fs::read(tree.join("a/b/f.bin")).unwrap(), vec![1u8; 100]);
    }

    #[test]
    fn restore_conflict_and_recreated_parent() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let file = sub.join("x.txt");
        std::fs::write(&file, b"one").unwrap();
        let receipt = crate::trash::trash(&file).unwrap();
        // Something took the name: restore refuses and leaves the bin item alone.
        std::fs::write(&file, b"two").unwrap();
        assert!(matches!(crate::trash::restore(&receipt), Err(SysError::Conflict(_))));
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        assert!(receipt.location.as_ref().unwrap().exists());
        std::fs::remove_file(&file).unwrap();
        // Parent folder gone too: restore recreates it.
        std::fs::remove_dir(&sub).unwrap();
        crate::trash::restore(&receipt).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"one");
    }

    #[test]
    fn receipt_without_location_is_found_by_original_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lost-location.txt");
        std::fs::write(&file, b"findme").unwrap();
        let mut receipt = crate::trash::trash(&file).unwrap();
        receipt.location = None;
        crate::trash::restore(&receipt).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"findme");
    }

    /// CI runners put temp folders under an 8.3 name (`C:\Users\RUNNER~1\...`) while the bin
    /// records the long name. Trashing through a short path must still restore by path.
    #[test]
    fn receipt_with_a_short_8dot3_path_is_found_by_original_path() {
        use std::os::windows::ffi::OsStringExt;
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
        // The system drive usually keeps 8.3 names on; A: and other data drives often do not.
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let dir = tempfile::tempdir_in(base).unwrap();
        let long = dir.path().join("a long folder name");
        std::fs::create_dir(&long).unwrap();
        let w = wide(&long);
        let mut buf = vec![0u16; 1024];
        // SAFETY: NUL-terminated input, writable buffer of the stated length.
        let n = unsafe { GetShortPathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
        let short = PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]));
        if n == 0 || short == long {
            eprintln!("8.3 names are off on this volume; skipping");
            return;
        }
        let file = short.join("short-path.txt");
        std::fs::write(&file, b"short").unwrap();
        let mut receipt = crate::trash::trash(&file).unwrap();
        receipt.location = None;
        crate::trash::restore(&receipt).unwrap();
        assert_eq!(std::fs::read(long.join("short-path.txt")).unwrap(), b"short");
        assert_eq!(long_form(&file), long.join("short-path.txt"));
    }

    #[test]
    fn missing_and_root_paths_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            crate::trash::trash(&dir.path().join("nope")),
            Err(SysError::NotFound(_))
        ));
        assert!(matches!(crate::trash::trash(Path::new(r"C:\")), Err(SysError::Unsupported(_))));
    }

    #[test]
    fn tampered_receipt_cannot_move_arbitrary_files() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"keep").unwrap();
        let receipt = TrashReceipt {
            original: dir.path().join("elsewhere.txt"),
            location: Some(victim.clone()),
            token: "x".into(),
            size: 0,
        };
        assert!(crate::trash::restore(&receipt).is_err());
        assert!(victim.exists());
    }
}
