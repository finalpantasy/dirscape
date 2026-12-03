//! Pure helpers for filesystem facts: statfs magic numbers, `/proc/self/mountinfo` parsing,
//! capability parsing, device numbers and name flags. No syscalls here, so it compiles and is
//! unit-tested on every OS.

use dirscape_core::{EntryFlags, FsKind};
use std::path::{Path, PathBuf};

// statfs f_type magic numbers (linux/magic.h and filesystem sources).
pub(crate) const EXT_MAGIC: u32 = 0xEF53;
pub(crate) const BTRFS_MAGIC: u32 = 0x9123_683E;
pub(crate) const XFS_MAGIC: u32 = 0x5846_5342;
pub(crate) const ZFS_MAGIC: u32 = 0x2FC1_2FC1;
pub(crate) const NFS_MAGIC: u32 = 0x6969;
pub(crate) const SMB_MAGIC: u32 = 0x517B;
pub(crate) const CIFS_MAGIC: u32 = 0xFF53_4D42;
pub(crate) const SMB2_MAGIC: u32 = 0xFE53_4D42;
pub(crate) const V9FS_MAGIC: u32 = 0x0102_1997;
pub(crate) const CEPH_MAGIC: u32 = 0x00C3_6400;
pub(crate) const FUSE_MAGIC: u32 = 0x6573_5546;
pub(crate) const MSDOS_MAGIC: u32 = 0x4D44;
pub(crate) const EXFAT_MAGIC: u32 = 0x2011_BAB0;
pub(crate) const NTFS_MAGIC: u32 = 0x5346_544E;
pub(crate) const TMPFS_MAGIC: u32 = 0x0102_1994;
pub(crate) const OVERLAY_MAGIC: u32 = 0x794C_7630;
pub(crate) const PROC_MAGIC: u32 = 0x9FA0;
pub(crate) const SYSFS_MAGIC: u32 = 0x6265_6572;
pub(crate) const AUTOFS_MAGIC: u32 = 0x0187;

/// Pseudo filesystems that never hold user data: never descended into, even when the scan is
/// allowed to cross filesystems.
const PSEUDO_MAGICS: &[u32] = &[
    PROC_MAGIC,
    SYSFS_MAGIC,
    0x1CD1,      // devpts
    0x0027_E0EB, // cgroup
    0x6367_7270, // cgroup2
    0x6462_6720, // debugfs
    0x7472_6163, // tracefs
    0x7363_6673, // securityfs
    0x6165_676C, // pstore
    0xCAFE_4A11, // bpf
    0x6265_6570, // configfs
    0x6573_5543, // fusectl
    0x1980_0202, // mqueue
    0x4249_4E4D, // binfmt_misc
    0xF97C_FF8C, // selinuxfs
    0xDE5E_81E4, // efivarfs
    0x958458F6,  // hugetlbfs
    0x6E73_6673, // nsfs
    AUTOFS_MAGIC,
];

/// Whether a filesystem with this magic is a kernel pseudo filesystem (proc, sys, devpts...).
pub(crate) fn is_pseudo_fs(magic: u32) -> bool {
    PSEUDO_MAGICS.contains(&magic)
}

/// Whether a directory with this magic at this absolute path must not be descended into:
/// pseudo filesystems anywhere, and the `/dev` devtmpfs.
pub(crate) fn skip_mounted_dir(magic: u32, abs_path: &Path) -> bool {
    is_pseudo_fs(magic) || (magic == TMPFS_MAGIC && abs_path == Path::new("/dev"))
}

/// Map a statfs magic to an `FsKind`.
pub(crate) fn fs_kind_from_magic(magic: u32) -> FsKind {
    match magic {
        EXT_MAGIC => FsKind::Ext4,
        BTRFS_MAGIC => FsKind::Btrfs,
        XFS_MAGIC => FsKind::Xfs,
        ZFS_MAGIC => FsKind::Zfs,
        NFS_MAGIC | SMB_MAGIC | CIFS_MAGIC | SMB2_MAGIC | V9FS_MAGIC | CEPH_MAGIC => {
            FsKind::Network
        }
        MSDOS_MAGIC => FsKind::Fat32,
        EXFAT_MAGIC => FsKind::Exfat,
        NTFS_MAGIC => FsKind::Ntfs,
        TMPFS_MAGIC => FsKind::Other("tmpfs".into()),
        OVERLAY_MAGIC => FsKind::Other("overlay".into()),
        FUSE_MAGIC => FsKind::Other("fuse".into()),
        PROC_MAGIC => FsKind::Other("proc".into()),
        SYSFS_MAGIC => FsKind::Other("sysfs".into()),
        other => FsKind::Other(format!("{other:#x}")),
    }
}

/// Map a mountinfo filesystem type name to an `FsKind` (`None` = unknown name).
pub(crate) fn fs_kind_from_name(name: &str) -> Option<FsKind> {
    Some(match name {
        "ext2" | "ext3" | "ext4" => FsKind::Ext4,
        "btrfs" => FsKind::Btrfs,
        "xfs" => FsKind::Xfs,
        "zfs" => FsKind::Zfs,
        "nfs" | "nfs4" | "cifs" | "smb3" | "smbfs" | "9p" | "ceph" | "sshfs" | "fuse.sshfs" => {
            FsKind::Network
        }
        "vfat" | "msdos" | "fat" => FsKind::Fat32,
        "exfat" => FsKind::Exfat,
        "ntfs" | "ntfs3" | "fuseblk" => FsKind::Ntfs,
        "" => return None,
        other => FsKind::Other(other.to_string()),
    })
}

/// Case sensitivity of names on a filesystem with this magic. FAT/exFAT/NTFS and WSL drvfs (9p)
/// fold case; everything else native to Linux is case-sensitive.
pub(crate) fn case_sensitive_for(magic: u32) -> bool {
    !matches!(magic, MSDOS_MAGIC | EXFAT_MAGIC | NTFS_MAGIC | V9FS_MAGIC)
}

/// glibc `makedev`: the `st_dev` value `std::fs::Metadata::dev()` reports for a statx
/// major/minor pair. Used for `FileId::hi` so every scanner and feed agrees.
pub(crate) const fn makedev(major: u32, minor: u32) -> u64 {
    let major = major as u64;
    let minor = minor as u64;
    ((major & 0xFFFF_F000) << 32)
        | ((major & 0x0000_0FFF) << 8)
        | ((minor & 0xFFFF_FF00) << 12)
        | (minor & 0x0000_00FF)
}

/// One line of `/proc/self/mountinfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MountInfo {
    pub mount_id: u32,
    pub mount_point: PathBuf,
    pub fstype: String,
    pub source: String,
}

/// Undo mountinfo's octal escapes (`\040` = space, `\011` tab, `\012` newline, `\134` backslash).
fn unescape(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 4 <= b.len() {
            let oct = &b[i + 1..i + 4];
            if oct.iter().all(|c| (b'0'..=b'7').contains(c)) {
                let v = u32::from(oct[0] - b'0') * 64
                    + u32::from(oct[1] - b'0') * 8
                    + u32::from(oct[2] - b'0');
                if v <= 0xFF {
                    out.push(v as u8);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `/proc/self/mountinfo` text. Malformed lines are skipped.
///
/// Format: `id parent major:minor root mount_point options [optional fields...] - fstype source super_options`.
pub(crate) fn parse_mountinfo(text: &str) -> Vec<MountInfo> {
    let mut out = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        if fields.len() < 7 {
            continue;
        }
        let Ok(mount_id) = fields[0].parse::<u32>() else { continue };
        let Some(sep) = fields.iter().position(|f| *f == "-") else { continue };
        if sep < 6 || sep + 1 >= fields.len() {
            continue;
        }
        let fstype = unescape(fields[sep + 1]);
        let source = fields.get(sep + 2).map(|s| unescape(s)).unwrap_or_default();
        out.push(MountInfo {
            mount_id,
            mount_point: PathBuf::from(unescape(fields[4])),
            fstype,
            source,
        });
    }
    out
}

/// The mount that contains `path` (absolute, ideally canonical): the longest mount point that
/// is a component-wise prefix. Later lines win ties (a later mount hides an earlier one).
pub(crate) fn mount_for<'a>(path: &Path, mounts: &'a [MountInfo]) -> Option<&'a MountInfo> {
    let mut best: Option<&MountInfo> = None;
    for m in mounts {
        if path.starts_with(&m.mount_point) {
            let len = m.mount_point.components().count();
            match best {
                Some(b) if b.mount_point.components().count() > len => {}
                _ => best = Some(m),
            }
        }
    }
    best
}

/// Whether the `CapEff:` line of `/proc/self/status` has capability bit `cap`.
pub(crate) fn cap_eff_has(status: &str, cap: u32) -> bool {
    status
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
        .is_some_and(|bits| cap < 64 && bits & (1u64 << cap) != 0)
}

pub(crate) const CAP_DAC_READ_SEARCH: u32 = 2;
pub(crate) const CAP_SYS_ADMIN: u32 = 21;

/// UTF-8 name plus the flags the name alone implies (`LOSSY_NAME`, `HIDDEN` for dot names).
pub(crate) fn name_info(raw: &[u8]) -> (String, EntryFlags) {
    let mut flags = EntryFlags::EMPTY;
    let name = match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => {
            flags.insert(EntryFlags::LOSSY_NAME);
            String::from_utf8_lossy(raw).into_owned()
        }
    };
    if raw.first() == Some(&b'.') {
        flags.insert(EntryFlags::HIDDEN);
    }
    (name, flags)
}

/// Join raw name bytes onto a directory path without losing non-UTF-8 bytes on Unix.
pub(crate) fn join_raw(dir: &Path, name: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        dir.join(std::ffi::OsStr::from_bytes(name))
    }
    #[cfg(not(unix))]
    {
        dir.join(String::from_utf8_lossy(name).as_ref())
    }
}

/// Rewrite `path` from the kernel's canonical spelling of the root to the spelling the index
/// uses (`/tmp/x` indexed as `/tmp`, reported as `/private/tmp/x` or via a symlinked prefix).
/// Returns `None` when `path` is outside the root.
pub(crate) fn map_to_root(path: &Path, real_root: &Path, index_root: &Path) -> Option<PathBuf> {
    if let Ok(rest) = path.strip_prefix(index_root) {
        return Some(if rest.as_os_str().is_empty() {
            index_root.to_path_buf()
        } else {
            index_root.join(rest)
        });
    }
    let rest = path.strip_prefix(real_root).ok()?;
    Some(if rest.as_os_str().is_empty() { index_root.to_path_buf() } else { index_root.join(rest) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makedev_matches_glibc() {
        assert_eq!(makedev(8, 1), 0x801);
        assert_eq!(makedev(259, 3), (259 << 8) | 3);
    }

    fn makedev_ref(major: u64, minor: u64) -> u64 {
        let mut dev = (major & 0x0000_0fff) << 8;
        dev |= (major & 0xffff_f000) << 32;
        dev |= minor & 0x0000_00ff;
        dev |= (minor & 0xffff_ff00) << 12;
        dev
    }

    #[test]
    fn makedev_matches_reference_formula() {
        for (ma, mi) in [(0u32, 0u32), (8, 1), (259, 7), (0x1_2345, 0x6_7890), (u32::MAX, u32::MAX)]
        {
            assert_eq!(makedev(ma, mi), makedev_ref(ma as u64, mi as u64), "{ma}:{mi}");
        }
    }

    #[test]
    fn mountinfo_parse_and_lookup() {
        let text = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
23 22 0:5 / /proc rw,nosuid - proc proc rw
24 22 0:20 / /sys rw - sysfs sysfs rw
40 22 8:17 / /mnt/my\\040disk rw shared:5 master:2 - btrfs /dev/sdb1 rw,space_cache
garbage line
41 22 0:50 / /home rw - tmpfs tmpfs rw
";
        let m = parse_mountinfo(text);
        assert_eq!(m.len(), 5);
        assert_eq!(m[3].mount_point, PathBuf::from("/mnt/my disk"));
        assert_eq!(m[3].fstype, "btrfs");
        assert_eq!(m[3].source, "/dev/sdb1");
        assert_eq!(mount_for(Path::new("/mnt/my disk/x/y"), &m).unwrap().mount_id, 40);
        assert_eq!(mount_for(Path::new("/mnt/other"), &m).unwrap().mount_id, 22);
        assert_eq!(mount_for(Path::new("/proc/1"), &m).unwrap().fstype, "proc");
        // Component-wise: /homework is not under /home.
        assert_eq!(mount_for(Path::new("/homework"), &m).unwrap().mount_id, 22);
        assert_eq!(mount_for(Path::new("/home/u"), &m).unwrap().mount_id, 41);
    }

    #[test]
    fn caps() {
        let s = "Name:\tx\nCapInh:\t0000000000000000\nCapEff:\t000001ffffffffff\n";
        assert!(cap_eff_has(s, CAP_SYS_ADMIN));
        assert!(cap_eff_has(s, CAP_DAC_READ_SEARCH));
        let s = "CapEff:\t0000000000000000\n";
        assert!(!cap_eff_has(s, CAP_SYS_ADMIN));
        assert!(!cap_eff_has("nothing", CAP_SYS_ADMIN));
        let s = "CapEff:\t0000000000200000\n";
        assert!(cap_eff_has(s, CAP_SYS_ADMIN));
        assert!(!cap_eff_has(s, CAP_DAC_READ_SEARCH));
    }

    #[test]
    fn magic_tables() {
        assert_eq!(fs_kind_from_magic(EXT_MAGIC), FsKind::Ext4);
        assert_eq!(fs_kind_from_magic(V9FS_MAGIC), FsKind::Network);
        assert!(is_pseudo_fs(PROC_MAGIC) && is_pseudo_fs(SYSFS_MAGIC) && is_pseudo_fs(0x1CD1));
        assert!(!is_pseudo_fs(EXT_MAGIC) && !is_pseudo_fs(TMPFS_MAGIC));
        assert!(skip_mounted_dir(TMPFS_MAGIC, Path::new("/dev")));
        assert!(!skip_mounted_dir(TMPFS_MAGIC, Path::new("/tmp")));
        assert!(case_sensitive_for(EXT_MAGIC) && !case_sensitive_for(MSDOS_MAGIC));
        assert_eq!(fs_kind_from_name("ext3"), Some(FsKind::Ext4));
        assert_eq!(fs_kind_from_name("tmpfs"), Some(FsKind::Other("tmpfs".into())));
    }

    #[test]
    fn names() {
        assert_eq!(name_info(b"a.txt"), ("a.txt".into(), EntryFlags::EMPTY));
        assert_eq!(name_info(b".git"), (".git".into(), EntryFlags::HIDDEN));
        let (n, f) = name_info(b"bad\xff");
        assert!(f.contains(EntryFlags::LOSSY_NAME));
        assert!(n.starts_with("bad"));
    }

    #[test]
    fn root_mapping() {
        let real = Path::new("/private/tmp/r");
        let idx = Path::new("/tmp/r");
        assert_eq!(
            map_to_root(Path::new("/private/tmp/r/a/b"), real, idx),
            Some(PathBuf::from("/tmp/r/a/b"))
        );
        assert_eq!(map_to_root(Path::new("/tmp/r/a"), real, idx), Some(PathBuf::from("/tmp/r/a")));
        assert_eq!(
            map_to_root(Path::new("/private/tmp/r"), real, idx),
            Some(PathBuf::from("/tmp/r"))
        );
        assert_eq!(map_to_root(Path::new("/elsewhere"), real, idx), None);
    }
}
