//! `/proc/self/mountinfo`, `/proc/swaps` and the open-file scan.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use super::sysfs::Paths;
use crate::safety::mount_contains;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// `major:minor`
    pub devno: String,
    /// Root of the mount inside its file system (`/` or a sub-directory for bind mounts and
    /// btrfs subvolumes).
    pub root: String,
    pub mount_point: String,
    pub fstype: String,
    pub source: String,
    pub read_only: bool,
    /// Super block options (`rw,hidepid=invisible`).
    pub super_opts: String,
}

/// `\040` style escapes the kernel uses for space, tab, newline and backslash.
pub(crate) fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let f: Vec<&str> = pre.split(' ').collect();
        if f.len() < 6 {
            continue;
        }
        let mut post = post.split(' ');
        let fstype = post.next().unwrap_or("").to_string();
        let source = unescape(post.next().unwrap_or(""));
        let super_opts = post.next().unwrap_or("").to_string();
        out.push(MountEntry {
            devno: f[2].to_string(),
            root: unescape(f[3]),
            mount_point: unescape(f[4]),
            fstype,
            source,
            read_only: f[5].split(',').any(|o| o == "ro"),
            super_opts,
        });
    }
    out
}

/// This process's mount table. An error means mount state is unknown for every device.
pub(crate) fn read_mountinfo(paths: &Paths) -> Result<Vec<MountEntry>, String> {
    let text = fs::read_to_string(paths.proc.join("self/mountinfo"))
        .map_err(|e| format!("{}/self/mountinfo is unreadable ({e})", paths.proc.display()))?;
    let m = parse_mountinfo(&text);
    if m.is_empty() {
        return Err(format!("{}/self/mountinfo lists no mounts", paths.proc.display()));
    }
    Ok(m)
}

/// File systems that live on a block device. A mount of one of these whose device cannot be
/// found means some disk's mount state is unknown.
pub(crate) const BLOCK_FS: &[&str] = &[
    "ext2", "ext3", "ext4", "xfs", "btrfs", "zfs", "vfat", "msdos", "exfat", "ntfs", "ntfs3",
    "fuseblk", "f2fs", "bcachefs", "jfs", "reiserfs", "hfs", "hfsplus", "udf", "iso9660",
    "nilfs2", "erofs", "squashfs",
];

/// Does this mount sit on a block device (as opposed to tmpfs, proc, overlay, 9p, ...)?
pub(crate) fn is_block_backed(m: &MountEntry) -> bool {
    if m.fstype == "autofs" {
        return false;
    }
    m.source.starts_with("/dev/") || BLOCK_FS.contains(&m.fstype.as_str())
}

/// Mounts seen in other mount namespaces (containers, sandboxed services, snaps), from every
/// `/proc/<pid>/mountinfo` that differs from ours.
#[derive(Debug, Default)]
pub(crate) struct OtherNamespaces {
    pub entries: Vec<MountEntry>,
    /// `false` when some process's mount table could not be read, or `/proc` hides other
    /// users' processes (`hidepid`): a device may be mounted where we cannot see it.
    pub complete: bool,
}

pub(crate) fn scan_other_namespaces(paths: &Paths, own: &[MountEntry]) -> OtherNamespaces {
    let mut out = OtherNamespaces {
        entries: Vec::new(),
        complete: true,
    };
    // `hidepid=1|2|noaccess|invisible` or `subset=pid` hides processes from us.
    for m in own.iter().filter(|m| m.fstype == "proc") {
        let hides = m.super_opts.split(',').any(|o| {
            o.strip_prefix("hidepid=")
                .is_some_and(|v| !matches!(v, "0" | "off"))
                || o == "subset=pid"
        });
        if hides {
            out.complete = false;
        }
    }
    let own_ns = fs::read_link(paths.proc.join("self/ns/mnt")).ok();
    let mut seen_ns = std::collections::HashSet::new();
    let mut seen_text = std::collections::HashSet::new();
    if let Ok(t) = fs::read_to_string(paths.proc.join("self/mountinfo")) {
        seen_text.insert(super::sysfs::fnv1a64(t.as_bytes()));
    }
    let Ok(rd) = fs::read_dir(&paths.proc) else {
        out.complete = false;
        return out;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().filter(|n| n.bytes().all(|b| b.is_ascii_digit())) else {
            continue;
        };
        let base = paths.proc.join(pid);
        if let Ok(ns) = fs::read_link(base.join("ns/mnt"))
            && (own_ns.as_ref() == Some(&ns) || !seen_ns.insert(ns))
        {
            continue;
        }
        match fs::read_to_string(base.join("mountinfo")) {
            Ok(t) => {
                if seen_text.insert(super::sysfs::fnv1a64(t.as_bytes())) {
                    out.entries.extend(parse_mountinfo(&t));
                }
            }
            Err(err) => note_err(&err, &mut out.complete, &base),
        }
    }
    out
}

/// What an exclusive open of an unmounted block device says. The kernel refuses `O_EXCL` on a
/// block device that is mounted in any mount namespace or held by md, device-mapper, LVM or
/// ZFS, which `/proc/self/mountinfo` alone cannot show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exclusive {
    Free,
    Busy,
    /// Not a block device here, or no permission to open it.
    Unknown,
}

pub(crate) fn probe_exclusive(path: &std::path::Path) -> Exclusive {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    let Ok(meta) = fs::metadata(path) else {
        return Exclusive::Unknown;
    };
    if !meta.file_type().is_block_device() {
        return Exclusive::Unknown;
    }
    match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EXCL | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(_) => Exclusive::Free,
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => Exclusive::Busy,
        Err(_) => Exclusive::Unknown,
    }
}

/// One `/etc/fstab` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FstabEntry {
    /// `UUID=...`, `PARTUUID=...`, `LABEL=...`, `PARTLABEL=...` or a path.
    pub spec: String,
    pub mount_point: String,
    pub fstype: String,
}

pub(crate) fn parse_fstab(text: &str) -> Vec<FstabEntry> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let spec = unescape(f.next()?);
            let mount_point = unescape(f.next()?);
            let fstype = f.next().unwrap_or("").to_string();
            Some(FstabEntry {
                spec,
                mount_point,
                fstype,
            })
        })
        .collect()
}

/// Devices listed in `/proc/swaps`, as the paths the kernel prints.
pub(crate) fn parse_swaps(text: &str) -> Vec<String> {
    text.lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next())
        .map(unescape)
        .collect()
}

pub(crate) fn read_swaps(paths: &Paths) -> Vec<String> {
    fs::read_to_string(paths.proc.join("swaps"))
        .map(|t| parse_swaps(&t))
        .unwrap_or_default()
}

/// Every path any process has open, as its cwd, root, exe or an fd target.
#[derive(Debug, Default)]
pub(crate) struct OpenPaths {
    pub paths: HashSet<String>,
    /// `false` when some process could not be inspected (permissions): absence proves nothing.
    pub complete: bool,
}

pub(crate) fn scan_open_paths(paths: &Paths) -> OpenPaths {
    let mut out = OpenPaths {
        paths: HashSet::new(),
        complete: true,
    };
    let Ok(rd) = fs::read_dir(&paths.proc) else {
        out.complete = false;
        return out;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().filter(|n| n.bytes().all(|b| b.is_ascii_digit())) else {
            continue;
        };
        let base: PathBuf = paths.proc.join(pid);
        for link in ["cwd", "root", "exe"] {
            match fs::read_link(base.join(link)) {
                Ok(p) => {
                    out.paths.insert(p.to_string_lossy().into_owned());
                }
                Err(err) => note_err(&err, &mut out.complete, &base),
            }
        }
        match fs::read_dir(base.join("fd")) {
            Ok(fds) => {
                for fd in fds.flatten() {
                    if let Ok(p) = fs::read_link(fd.path()) {
                        out.paths.insert(p.to_string_lossy().into_owned());
                    }
                }
            }
            Err(err) => note_err(&err, &mut out.complete, &base),
        }
    }
    out
}

fn note_err(err: &std::io::Error, complete: &mut bool, base: &std::path::Path) {
    // A process that exited while we looked is not a gap; one we may not look at is.
    if err.kind() == std::io::ErrorKind::PermissionDenied && base.exists() {
        *complete = false;
    }
}

impl OpenPaths {
    /// `Some(true)` when something has a path under `mount_point` open, `Some(false)` when the
    /// scan was complete and found nothing, `None` when we cannot tell.
    pub(crate) fn uses_mount(&self, mount_point: &str) -> Option<bool> {
        let hit = self
            .paths
            .iter()
            .any(|p| mount_contains(mount_point, p).is_some());
        if hit {
            Some(true)
        } else if self.complete {
            Some(false)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MI: &str = "\
85 69 8:48 / / rw,relatime - ext4 /dev/sdd rw,discard,errors=remount-ro,data=ordered
87 86 8:48 / /mnt/wslg/distro ro,relatime shared:3 - ext4 /dev/sdd rw
91 85 259:2 /@home /home rw,relatime shared:2 - btrfs /dev/nvme0n1p2 rw,subvol=/@home
92 85 8:17 / /mnt/my\\040disk rw - vfat /dev/sdb1 rw
115 85 0:2 /init /init ro - rootfs rootfs rw
";

    #[test]
    fn parses_mountinfo() {
        let m = parse_mountinfo(MI);
        assert_eq!(m.len(), 5);
        assert_eq!(m[0].super_opts, "rw,discard,errors=remount-ro,data=ordered");
        assert_eq!(m[0].devno, "8:48");
        assert_eq!(m[0].mount_point, "/");
        assert_eq!(m[0].fstype, "ext4");
        assert_eq!(m[0].source, "/dev/sdd");
        assert!(!m[0].read_only);
        assert!(m[1].read_only);
        assert_eq!(m[2].root, "/@home");
        assert_eq!(m[2].devno, "259:2");
        assert_eq!(m[3].mount_point, "/mnt/my disk");
    }

    #[test]
    fn fstab_entries() {
        let f = parse_fstab(
            "# comment\nUUID=abcd / ext4 defaults 0 1\n\nPARTUUID=1234-5 /boot/efi vfat umask=0077 0 2\n/dev/sdb1 /mnt/my\\040x ext4 noauto 0 0\n",
        );
        assert_eq!(f.len(), 3);
        assert_eq!(f[1].spec, "PARTUUID=1234-5");
        assert_eq!(f[1].mount_point, "/boot/efi");
        assert_eq!(f[2].mount_point, "/mnt/my x");
    }

    #[test]
    fn block_backed_mounts() {
        let m = parse_mountinfo(MI);
        assert!(is_block_backed(&m[0]));
        assert!(is_block_backed(&m[2]), "btrfs on an anonymous devno is still a disk");
        assert!(!is_block_backed(&m[4]));
    }

    #[test]
    fn swaps() {
        let s = "Filename\tType\tSize\tUsed\tPriority\n/dev/sdc partition 33554432 0 -2\n";
        assert_eq!(parse_swaps(s), vec!["/dev/sdc".to_string()]);
    }

    #[test]
    fn open_paths_logic() {
        let mut o = OpenPaths {
            paths: ["/mnt/x/a.txt".to_string()].into_iter().collect(),
            complete: true,
        };
        assert_eq!(o.uses_mount("/mnt/x"), Some(true));
        assert_eq!(o.uses_mount("/mnt/y"), Some(false));
        o.complete = false;
        assert_eq!(o.uses_mount("/mnt/y"), None);
    }
}
