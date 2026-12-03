//! Small readers for `/sys`, `/proc` and `/run/udev`, with the roots injectable for tests.

use std::fs;
use std::path::{Path, PathBuf};

/// Where the kernel interfaces live. Tests point these at a fake tree.
#[derive(Debug, Clone)]
pub struct Paths {
    pub sys: PathBuf,
    pub proc: PathBuf,
    pub dev: PathBuf,
    pub udev_data: PathBuf,
    /// `/etc`, for `fstab`.
    pub etc: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            sys: "/sys".into(),
            proc: "/proc".into(),
            dev: "/dev".into(),
            udev_data: "/run/udev/data".into(),
            etc: "/etc".into(),
        }
    }
}

impl Paths {
    pub fn block(&self, name: &str) -> PathBuf {
        self.sys.join("block").join(name)
    }
    pub fn class_block(&self, name: &str) -> PathBuf {
        self.sys.join("class/block").join(name)
    }
}

pub(crate) fn read_trim(p: impl AsRef<Path>) -> Option<String> {
    let s = fs::read_to_string(p).ok()?;
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

pub(crate) fn read_u64(p: impl AsRef<Path>) -> Option<u64> {
    read_trim(p)?.parse().ok()
}

/// Names of the entries of a directory, sorted. Empty when it does not exist.
pub(crate) fn list_names(dir: impl AsRef<Path>) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// A device name that is safe to put in a path: no separators, no dots-only, no NUL.
pub(crate) fn safe_dev_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s != "."
        && s != ".."
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '!' | '+'))
}

/// Facts the udev database holds about a block device (`/run/udev/data/b<major>:<minor>`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UdevInfo {
    pub fs_type: Option<String>,
    pub fs_label: Option<String>,
    pub fs_uuid: Option<String>,
    pub part_table: Option<String>,
    pub serial: Option<String>,
    /// GPT/MBR partition type of a partition (`ID_PART_ENTRY_TYPE`), readable without root.
    pub part_type: Option<String>,
    /// GPT partition UUID (`ID_PART_ENTRY_UUID`), what `PARTUUID=` in fstab names.
    pub part_uuid: Option<String>,
    /// GPT partition name (`ID_PART_ENTRY_NAME`), what `PARTLABEL=` names.
    pub part_name: Option<String>,
}

pub(crate) fn parse_udev(text: &str) -> UdevInfo {
    let mut u = UdevInfo::default();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("E:") else {
            continue;
        };
        let Some((k, v)) = rest.split_once('=') else {
            continue;
        };
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        let slot = match k {
            "ID_FS_TYPE" => &mut u.fs_type,
            "ID_FS_LABEL" => &mut u.fs_label,
            "ID_FS_UUID" => &mut u.fs_uuid,
            "ID_PART_TABLE_TYPE" => &mut u.part_table,
            "ID_SERIAL_SHORT" => &mut u.serial,
            "ID_PART_ENTRY_TYPE" => &mut u.part_type,
            "ID_PART_ENTRY_UUID" => &mut u.part_uuid,
            "ID_PART_ENTRY_NAME" => &mut u.part_name,
            _ => continue,
        };
        *slot = Some(v.to_string());
    }
    u
}

pub(crate) fn udev_for(paths: &Paths, devno: &str) -> UdevInfo {
    fs::read_to_string(paths.udev_data.join(format!("b{devno}")))
        .map(|t| parse_udev(&t))
        .unwrap_or_default()
}

/// `/dev/disk/by-id` links of whole devices: kernel name -> link names, sorted. Partition links
/// (`...-partN`) and device-mapper / md links are left out.
pub(crate) fn by_id_links(paths: &Paths) -> std::collections::HashMap<String, Vec<String>> {
    let dir = paths.dev.join("disk/by-id");
    let mut out: std::collections::HashMap<String, Vec<String>> = Default::default();
    for name in list_names(&dir) {
        if name.contains("-part")
            || ["dm-", "md-", "lvm-", "raid-"].iter().any(|p| name.starts_with(p))
        {
            continue;
        }
        let Ok(target) = fs::read_link(dir.join(&name)) else {
            continue;
        };
        let Some(dev) = target.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        out.entry(dev.to_string()).or_default().push(name);
    }
    out
}

/// The by-id link to use as a disk's stable path: one whose name carries the serial (so the
/// path itself names the disk the user confirmed), else a `wwn-` link, else the first.
pub(crate) fn pick_by_id(links: &[String], serial: &str) -> Option<String> {
    let alnum = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let sn = alnum(serial);
    let mut sorted: Vec<&String> = links.iter().collect();
    sorted.sort();
    sorted
        .iter()
        .find(|l| sn.len() >= 4 && alnum(l).contains(&sn))
        .or_else(|| sorted.iter().find(|l| l.starts_with("wwn-")))
        .or_else(|| sorted.first())
        .map(|l| l.to_string())
}

/// FNV-1a, 64 bit. Stable across runs and platforms; used for synthetic serials.
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The synthetic serial of a loop device: `loop-` plus 16 hex digits of the FNV-1a hash of the
/// backing file path exactly as `/sys/block/loopN/loop/backing_file` reports it. Loop devices
/// have no hardware serial, and the file name alone ends in `.img`, so the hash gives the
/// confirmation tail (its last 4 characters) real entropy. Computable by anyone who knows the
/// path, which is the point: it identifies *which* file the user is about to wipe.
pub fn loop_serial(backing_file: &str) -> String {
    format!("loop-{:016x}", fnv1a64(backing_file.trim().as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udev_fields() {
        let u = parse_udev("S:disk/by-id/x\nE:ID_FS_TYPE=ext4\nE:ID_FS_LABEL=data\nE:ID_SERIAL_SHORT=ABC123\nE:ID_PART_TABLE_TYPE=gpt\n");
        assert_eq!(u.fs_type.as_deref(), Some("ext4"));
        assert_eq!(u.fs_label.as_deref(), Some("data"));
        assert_eq!(u.serial.as_deref(), Some("ABC123"));
        assert_eq!(u.part_table.as_deref(), Some("gpt"));
    }

    #[test]
    fn loop_serial_is_stable_and_distinct() {
        let a = loop_serial("/tmp/a/disk0.img");
        assert_eq!(a, loop_serial("/tmp/a/disk0.img\n"));
        assert_ne!(a, loop_serial("/tmp/a/disk1.img"));
        assert_eq!(a.len(), 5 + 16);
        // Known FNV-1a vector: "a" -> af63dc4c8601ec8c
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn dev_names() {
        assert!(safe_dev_name("sda"));
        assert!(safe_dev_name("nvme0n1p1"));
        assert!(!safe_dev_name("../etc"));
        assert!(!safe_dev_name("a/b"));
        assert!(!safe_dev_name(""));
    }
}
