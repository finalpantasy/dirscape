//! `StatxScanner`: parallel `getdents64` (rustix `RawDir`) + `statx` walk.

use crate::fsinfo::{join_raw, name_info, skip_mounted_dir};
use crate::parwalk::{self, ChildRec, DirOut, DirSource, DirTask, SubDir};
use crate::statconv::unreadable_entry;
use crate::sys::{fstatfs_magic, statx_at, statx_path};
use dirscape_core::{
    EntryFlags, Error, IndexBuilder, Result, ScanContext, ScanReport, Scanner, ScannerKind,
};
use rustix::fd::AsFd;
use rustix::fs::{CWD, Mode, OFlags, RawDir};
use std::cell::RefCell;
use std::mem::MaybeUninit;
use std::path::Path;
use std::time::Instant;

/// Task flag: this directory is the root of a mount we crossed into; check for pseudo fs.
const CROSSED_MOUNT: u32 = 1;

thread_local! {
    static DIRBUF: RefCell<Vec<MaybeUninit<u8>>> = RefCell::new(vec![MaybeUninit::uninit(); 64 * 1024]);
}

/// `getdents64` + `statx` scanner. Needs no privileges. Hard links share
/// `FileId(inode, st_dev)`; allocated size is `st_blocks * 512`; mount points are leaves
/// unless `cross_filesystems`, and pseudo filesystems (`/proc`, `/sys`, `/dev`, cgroup, ...)
/// are never descended into.
#[derive(Clone, Debug, Default)]
pub struct StatxScanner;

impl StatxScanner {
    pub fn new() -> Self {
        StatxScanner
    }
}

struct StatxSource {
    cross: bool,
}

impl DirSource for StatxSource {
    fn read(&self, task: &DirTask, out: &mut DirOut) {
        let fd = match rustix::fs::openat(
            CWD,
            &task.path,
            OFlags::RDONLY
                | OFlags::DIRECTORY
                | OFlags::CLOEXEC
                | OFlags::NOFOLLOW
                | OFlags::NOCTTY,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(e) => {
                out.note(&task.path, std::io::Error::from(e));
                return;
            }
        };
        if task.flags & CROSSED_MOUNT != 0
            && let Ok(magic) = fstatfs_magic(fd.as_fd())
            && skip_mounted_dir(magic, &task.path)
        {
            return;
        }
        DIRBUF.with(|buf| {
            let mut buf = buf.borrow_mut();
            let mut dir = RawDir::new(fd.as_fd(), &mut buf[..]);
            while let Some(item) = dir.next() {
                let ent = match item {
                    Ok(e) => e,
                    Err(e) => {
                        out.note(&task.path, std::io::Error::from(e));
                        break;
                    }
                };
                let raw = ent.file_name().to_bytes();
                if raw == b"." || raw == b".." {
                    continue;
                }
                let (name, nflags) = name_info(raw);
                let info = match statx_at(fd.as_fd(), ent.file_name()) {
                    Ok(i) => i,
                    Err(e) => {
                        let mut entry = unreadable_entry();
                        entry.flags.insert(nflags);
                        out.note(&join_raw(&task.path, raw), e);
                        out.children.push(ChildRec { name, entry, descend: None });
                        continue;
                    }
                };
                let mut entry = info.entry;
                entry.flags.insert(nflags);
                let mut descend = None;
                if info.is_dir {
                    let is_mount = info.mount_root.unwrap_or(info.dev != task.dev);
                    // Automount points are never entered (that would mount them).
                    if info.automount || (is_mount && !self.cross) {
                        entry.flags.insert(EntryFlags::MOUNT_POINT);
                    } else {
                        descend = Some(SubDir {
                            path: join_raw(&task.path, raw),
                            dev: info.dev,
                            flags: if is_mount { CROSSED_MOUNT } else { 0 },
                        });
                    }
                }
                out.children.push(ChildRec { name, entry, descend });
            }
        });
    }
}

impl Scanner for StatxScanner {
    fn kind(&self) -> ScannerKind {
        ScannerKind::LinuxStatx
    }

    fn scan(
        &self,
        root: &Path,
        builder: &mut IndexBuilder,
        ctx: &ScanContext,
    ) -> Result<ScanReport> {
        let started = Instant::now();
        ctx.cancel.check()?;
        // The root itself may be a symlink to a directory: follow it once.
        let info = statx_path(root, true)?;
        if !info.is_dir {
            return Err(Error::other(format!("not a directory: {}", root.display())));
        }
        let mut root_entry = info.entry;
        root_entry.flags.insert(EntryFlags::DIR);
        builder.set_root_entry(root_entry);
        let source = StatxSource { cross: ctx.options.cross_filesystems };
        parwalk::run(source, root, info.dev, 0, builder, ctx, ScannerKind::LinuxStatx, started)
    }
}

/// One child from `list_dir`: (raw name, entry, is a real directory, device).
pub(crate) type Listed = (Vec<u8>, dirscape_core::Entry, bool, u64);

/// Read one directory's children with the scanner's conversion rules (used by the feeds to
/// list new directories). Returns (raw name, entry, is_real_dir, dev) per child.
pub(crate) fn list_dir(path: &Path) -> std::io::Result<Vec<Listed>> {
    let fd = rustix::fs::openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let mut out = Vec::new();
    let mut buf = vec![MaybeUninit::<u8>::uninit(); 32 * 1024];
    let mut dir = RawDir::new(fd.as_fd(), &mut buf[..]);
    while let Some(item) = dir.next() {
        let ent = item.map_err(std::io::Error::from)?;
        let raw = ent.file_name().to_bytes();
        if raw == b"." || raw == b".." {
            continue;
        }
        let (_, nflags) = name_info(raw);
        let (mut entry, is_dir, dev) = match statx_at(fd.as_fd(), ent.file_name()) {
            Ok(i) => (i.entry, i.is_dir && !i.automount, i.dev),
            Err(_) => (unreadable_entry(), false, 0),
        };
        entry.flags.insert(nflags);
        out.push((raw.to_vec(), entry, is_dir, dev));
    }
    Ok(out)
}
