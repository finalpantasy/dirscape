//! The seam between this crate and `dirscape-sys`.
//!
//! Every OS-specific side effect (trash, links, compression) goes through [`SysOps`]. Production
//! code uses [`RealSysOps`]; tests use an in-process fake so the logic is verified without
//! touching the real Recycle Bin or needing any privilege.

use crate::Result;
use dirscape_core::CancelToken;
use dirscape_sys::compression::{
    AdviseOptions, CompressionAdvice, CompressionMethod, CompressionOutcome,
};
use dirscape_sys::link::LinkKind;
use dirscape_sys::trash::TrashReceipt;
use std::path::{Path, PathBuf};

pub trait SysOps: Send + Sync {
    fn trash(&self, path: &Path) -> Result<TrashReceipt>;
    fn restore(&self, receipt: &TrashReceipt) -> Result<PathBuf>;
    fn create_dir_link(&self, link: &Path, target: &Path) -> Result<LinkKind>;
    fn read_dir_link(&self, path: &Path) -> Result<Option<(LinkKind, PathBuf)>>;
    fn remove_dir_link(&self, path: &Path) -> Result<()>;
    fn compression_advise(
        &self,
        dir: &Path,
        options: &AdviseOptions,
        cancel: &CancelToken,
    ) -> Result<CompressionAdvice>;
    fn compression_apply(
        &self,
        dir: &Path,
        method: CompressionMethod,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(u64),
    ) -> Result<CompressionOutcome>;
    fn compression_remove(
        &self,
        dir: &Path,
        method: CompressionMethod,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(u64),
    ) -> Result<CompressionOutcome>;
}

/// Delegates to `dirscape_sys`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealSysOps;

impl SysOps for RealSysOps {
    fn trash(&self, path: &Path) -> Result<TrashReceipt> {
        Ok(dirscape_sys::trash::trash(path)?)
    }
    fn restore(&self, receipt: &TrashReceipt) -> Result<PathBuf> {
        Ok(dirscape_sys::trash::restore(receipt)?)
    }
    fn create_dir_link(&self, link: &Path, target: &Path) -> Result<LinkKind> {
        Ok(dirscape_sys::link::create_dir_link(link, target)?)
    }
    fn read_dir_link(&self, path: &Path) -> Result<Option<(LinkKind, PathBuf)>> {
        Ok(dirscape_sys::link::read_dir_link(path)?)
    }
    fn remove_dir_link(&self, path: &Path) -> Result<()> {
        Ok(dirscape_sys::link::remove_dir_link(path)?)
    }
    fn compression_advise(
        &self,
        dir: &Path,
        options: &AdviseOptions,
        cancel: &CancelToken,
    ) -> Result<CompressionAdvice> {
        Ok(dirscape_sys::compression::advise(dir, options, cancel)?)
    }
    fn compression_apply(
        &self,
        dir: &Path,
        method: CompressionMethod,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(u64),
    ) -> Result<CompressionOutcome> {
        Ok(dirscape_sys::compression::apply(dir, method, cancel, progress)?)
    }
    fn compression_remove(
        &self,
        dir: &Path,
        method: CompressionMethod,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(u64),
    ) -> Result<CompressionOutcome> {
        Ok(dirscape_sys::compression::remove(dir, method, cancel, progress)?)
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! In-process stand-in for the OS seams: a private "trash" directory, a link table (the
    //! link location is an empty marker directory), and canned compression results.

    use super::*;
    use crate::ToolsError;
    use dirscape_sys::SysError;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(crate) struct FakeSys {
        trash_dir: PathBuf,
        seq: AtomicU64,
        links: Mutex<HashMap<PathBuf, PathBuf>>,
        pub calls: Mutex<Vec<String>>,
        pub advice: Mutex<Option<CompressionAdvice>>,
        pub fail_link: Mutex<bool>,
    }

    impl FakeSys {
        pub(crate) fn new(trash_dir: &Path) -> FakeSys {
            std::fs::create_dir_all(trash_dir).unwrap();
            FakeSys {
                trash_dir: trash_dir.to_path_buf(),
                seq: AtomicU64::new(1),
                links: Mutex::new(HashMap::new()),
                calls: Mutex::new(Vec::new()),
                advice: Mutex::new(None),
                fail_link: Mutex::new(false),
            }
        }
        fn note(&self, s: String) {
            self.calls.lock().unwrap().push(s);
        }
        pub(crate) fn calls_matching(&self, prefix: &str) -> usize {
            self.calls.lock().unwrap().iter().filter(|c| c.starts_with(prefix)).count()
        }
    }

    impl SysOps for FakeSys {
        fn trash(&self, path: &Path) -> Result<TrashReceipt> {
            self.note(format!("trash {}", path.display()));
            if std::fs::symlink_metadata(path).is_err() {
                return Err(SysError::NotFound(path.to_path_buf()).into());
            }
            let n = self.seq.fetch_add(1, Ordering::SeqCst);
            let slot = self.trash_dir.join(n.to_string());
            std::fs::create_dir_all(&slot)?;
            let dest = slot.join(path.file_name().unwrap());
            std::fs::rename(path, &dest)?;
            Ok(TrashReceipt {
                original: path.to_path_buf(),
                location: Some(dest),
                token: n.to_string(),
                size: 0,
            })
        }
        fn restore(&self, r: &TrashReceipt) -> Result<PathBuf> {
            self.note(format!("restore {}", r.original.display()));
            if std::fs::symlink_metadata(&r.original).is_ok() {
                return Err(SysError::Conflict(r.original.clone()).into());
            }
            let loc = r.location.clone().ok_or_else(|| ToolsError::Other("no location".into()))?;
            if std::fs::symlink_metadata(&loc).is_err() {
                return Err(SysError::NotFound(loc).into());
            }
            std::fs::rename(&loc, &r.original)?;
            Ok(r.original.clone())
        }
        fn create_dir_link(&self, link: &Path, target: &Path) -> Result<LinkKind> {
            self.note(format!("link {} -> {}", link.display(), target.display()));
            if *self.fail_link.lock().unwrap() {
                return Err(SysError::Other("link refused by test".into()).into());
            }
            if std::fs::symlink_metadata(link).is_ok() {
                return Err(SysError::Conflict(link.to_path_buf()).into());
            }
            std::fs::create_dir(link)?;
            self.links.lock().unwrap().insert(link.to_path_buf(), target.to_path_buf());
            Ok(dirscape_sys::link::default_link_kind())
        }
        fn read_dir_link(&self, path: &Path) -> Result<Option<(LinkKind, PathBuf)>> {
            Ok(self
                .links
                .lock()
                .unwrap()
                .get(path)
                .map(|t| (dirscape_sys::link::default_link_kind(), t.clone())))
        }
        fn remove_dir_link(&self, path: &Path) -> Result<()> {
            self.note(format!("unlink {}", path.display()));
            if self.links.lock().unwrap().remove(path).is_none() {
                return Err(SysError::Unsupported("not a link".into()).into());
            }
            std::fs::remove_dir(path)?;
            Ok(())
        }
        fn compression_advise(
            &self,
            dir: &Path,
            _o: &AdviseOptions,
            _c: &CancelToken,
        ) -> Result<CompressionAdvice> {
            self.note(format!("advise {}", dir.display()));
            let canned = self.advice.lock().unwrap().clone();
            Ok(canned.unwrap_or(CompressionAdvice {
                method: Some(CompressionMethod::NtfsLzx),
                supported: true,
                apply_supported: true,
                note: String::new(),
                sampled_files: 1,
                sampled_bytes: 1,
                ratio: 0.5,
                estimated_saved_bytes: 100,
                already_compressed: false,
            }))
        }
        fn compression_apply(
            &self,
            dir: &Path,
            method: CompressionMethod,
            _c: &CancelToken,
            progress: &mut dyn FnMut(u64),
        ) -> Result<CompressionOutcome> {
            self.note(format!("compress {} {:?}", dir.display(), method));
            progress(1);
            Ok(CompressionOutcome {
                files_done: 1,
                files_skipped: 0,
                bytes_before: 1000,
                bytes_after: 400,
                skipped: Vec::new(),
            })
        }
        fn compression_remove(
            &self,
            dir: &Path,
            method: CompressionMethod,
            _c: &CancelToken,
            progress: &mut dyn FnMut(u64),
        ) -> Result<CompressionOutcome> {
            self.note(format!("decompress {} {:?}", dir.display(), method));
            progress(1);
            Ok(CompressionOutcome {
                files_done: 1,
                files_skipped: 0,
                bytes_before: 400,
                bytes_after: 1000,
                skipped: Vec::new(),
            })
        }
    }
}
