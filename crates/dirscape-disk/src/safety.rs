//! Refusal rules (design feature 13). There is no bypass: no flag, no environment variable, no
//! "expert mode". Callers that need a different answer must change the disks, not the rules.
//!
//! Rules applied to every target disk of every operation:
//!
//! 1. `is_system` disk: refused.
//! 2. `is_boot` disk: refused.
//! 3. Disk backing the volume that holds a protected OS path (Windows `%SystemRoot%` and
//!    `%SystemDrive%`; macOS `/`; Linux `/`, `/boot`, `/boot/efi`): refused.
//! 4. Disk backing the volume that holds the Dirscape data directory (index, history, this log):
//!    refused.
//! 5. A protected path that no known mount point contains: everything refused (fail closed; the
//!    inventory is incomplete, so we cannot prove the target is not the OS disk).
//! 6. Protected paths are resolved (symlinks, junctions) on every check. A path that cannot be
//!    resolved (a dangling link, a permission error) refuses everything. The path as written is
//!    checked too, so a link only ever adds protection.
//!
//! Extra rules for destructive operations:
//!
//! 7. An inventory the backend marked degraded (a query failed, mount state or the boot disk is
//!    unknown): refused.
//! 8. A target disk with no serial, a placeholder serial ([`PLACEHOLDER_SERIALS`], one repeated
//!    character, no letters or digits, or the model name) or a serial another disk also reports:
//!    refused, since the typed confirmation could not tell the disks apart.
//! 9. A disk whose partition style is unknown because it could not be read (no root): refused.
//! 10. Any volume on a target disk that is mounted and in use: refused until the user unmounts it.
//! 11. Any volume the plan would destroy that is still mounted (even if idle): refused.
//! 12. Converting the partition style of a disk that has partitions: refused.
//!
//! The owning volume of a path is the volume whose mount point is the longest path prefix of it
//! (component-wise; case-insensitive for drive-letter paths and on Windows and macOS), so `/home`
//! on disk B wins over `/` on disk A for `/home/u/.local/share/dirscape`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{DiskError, Refusal};
use crate::model::{Disk, Layout, PartitionStyle, Volume, DiskContent};
use crate::plan::{Operation, Plan, Resolved};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedKind {
    Os,
    DataDir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedPath {
    pub path: PathBuf,
    pub kind: ProtectedKind,
}

/// Inputs the safety engine needs from the caller. Built only through [`SafetyContext::new`] or
/// [`SafetyContext::with_paths`], which refuse an empty OS path list and paths that cannot be
/// resolved; the fields are private so no caller can empty the list afterwards.
///
/// ```compile_fail
/// let s = dirscape_disk::SafetyContext {
///     protected: Vec::new(),
///     max_plan_age: std::time::Duration::ZERO,
/// };
/// ```
#[derive(Debug, Clone)]
pub struct SafetyContext {
    protected: Vec<ProtectedPath>,
    /// Plans older than this are refused at execute time.
    max_plan_age: Duration,
}

impl SafetyContext {
    /// Default (and longest allowed) plan lifetime.
    pub const DEFAULT_MAX_PLAN_AGE: Duration = Duration::from_secs(15 * 60);

    /// OS paths for the running platform plus the Dirscape data directory.
    pub fn new(data_dir: impl Into<PathBuf>) -> crate::error::Result<Self> {
        Self::with_paths(default_os_paths(), data_dir)
    }

    /// Explicit OS paths (tests, or a caller that knows better). The list must not be empty, and
    /// every path (and the data directory) must resolve to a real location: symlinks and
    /// junctions are followed, and a path that does not exist yet resolves through its nearest
    /// existing parent.
    pub fn with_paths(
        os_paths: Vec<PathBuf>,
        data_dir: impl Into<PathBuf>,
    ) -> crate::error::Result<Self> {
        if os_paths.is_empty() {
            return Err(DiskError::Invalid(
                "the safety engine needs at least one operating system path to protect".into(),
            ));
        }
        let data_dir = data_dir.into();
        if data_dir.as_os_str().is_empty() || os_paths.iter().any(|p| p.as_os_str().is_empty()) {
            return Err(DiskError::Invalid("a protected path is empty".into()));
        }
        let mut protected: Vec<ProtectedPath> = os_paths
            .into_iter()
            .map(|path| ProtectedPath {
                path,
                kind: ProtectedKind::Os,
            })
            .collect();
        protected.push(ProtectedPath {
            path: data_dir,
            kind: ProtectedKind::DataDir,
        });
        for p in &protected {
            canonicalize_lenient(&p.path).map_err(|e| {
                DiskError::Invalid(format!(
                    "protected path {} cannot be resolved: {e}",
                    p.path.display()
                ))
            })?;
        }
        Ok(Self {
            protected,
            max_plan_age: Self::DEFAULT_MAX_PLAN_AGE,
        })
    }

    /// A shorter plan lifetime. Longer than [`Self::DEFAULT_MAX_PLAN_AGE`] is capped.
    pub fn with_max_plan_age(mut self, age: Duration) -> Self {
        self.max_plan_age = age.min(Self::DEFAULT_MAX_PLAN_AGE);
        self
    }

    pub fn max_plan_age(&self) -> Duration {
        self.max_plan_age
    }

    /// The protected paths as given (they are resolved again on every check).
    pub fn protected(&self) -> &[ProtectedPath] {
        &self.protected
    }

    /// Apply the rules to a resolved operation.
    pub(crate) fn check(
        &self,
        op: &Operation,
        resolved: &Resolved,
        layout: &Layout,
    ) -> Result<(), Refusal> {
        let destructive = op.destructive();
        if destructive && !layout.degraded.is_empty() {
            return Err(Refusal::InventoryDegraded {
                why: layout.degraded.join("; "),
            });
        }
        for disk_id in &resolved.targets {
            let Some(disk) = layout.disk(disk_id) else {
                continue; // resolve() already rejected unknown disks
            };
            if disk.is_system {
                return Err(Refusal::SystemDisk {
                    disk: disk_id.clone(),
                });
            }
            if disk.is_boot {
                return Err(Refusal::BootDisk {
                    disk: disk_id.clone(),
                });
            }
            if destructive {
                check_identity(disk, layout)?;
                if disk.partition_style == PartitionStyle::Unknown
                    && disk.content == DiskContent::Unread
                {
                    return Err(Refusal::DiskUnreadable {
                        disk: disk_id.clone(),
                    });
                }
            }
        }

        for p in &self.protected {
            let canonical =
                canonicalize_lenient(&p.path).map_err(|e| Refusal::ProtectedPathUnresolvable {
                    path: p.path.clone(),
                    detail: e.to_string(),
                })?;
            let Some(vol) = owning_volume(layout, &canonical) else {
                return Err(Refusal::ProtectedPathUnresolved { path: canonical });
            };
            // The path as written is checked too: its volume is protected as well when it
            // differs (a symlink from one disk to another), which can only refuse more.
            let mut owners: Vec<&Volume> = vec![vol];
            if let Some(raw) = owning_volume(layout, &p.path)
                && raw.id != vol.id
            {
                owners.push(raw);
            }
            for vol in owners {
                if let Some(disk) = resolved
                    .targets
                    .iter()
                    .find(|d| vol.backing_disks.contains(d))
                {
                    return Err(match p.kind {
                        ProtectedKind::Os => Refusal::HoldsOs {
                            disk: disk.clone(),
                            path: p.path.clone(),
                        },
                        ProtectedKind::DataDir => Refusal::HoldsDataDir {
                            disk: disk.clone(),
                            path: p.path.clone(),
                        },
                    });
                }
            }
        }

        if destructive {
            for disk_id in &resolved.targets {
                if let Some(v) = layout
                    .volumes_on_disk(disk_id)
                    .find(|v| v.is_mounted() && v.in_use)
                {
                    return Err(Refusal::VolumeInUse {
                        disk: disk_id.clone(),
                        volume: v.display_name(),
                    });
                }
            }
            for loss in &resolved.losses {
                if let Some(v) = loss.volume_id.as_deref().and_then(|id| layout.volume(id))
                    && v.is_mounted()
                {
                    return Err(Refusal::VolumeMounted {
                        volume: v.id.clone(),
                        mount: v.display_name(),
                    });
                }
            }
            if let Operation::ConvertPartitionStyle { disk, .. } = op
                && layout.disk(disk).is_some_and(|d| !d.partitions.is_empty())
            {
                return Err(Refusal::DiskNotEmpty { disk: disk.clone() });
            }
        }
        Ok(())
    }
}

/// Serials that do not identify one disk: firmware and USB-bridge defaults. Compared after
/// lowercasing, collapsing whitespace and dropping a trailing `.`; see [`is_placeholder_serial`]
/// for the other rules (all one repeated character, no letters or digits, equal to the model).
pub const PLACEHOLDER_SERIALS: &[&str] = &[
    "to be filled by o.e.m.",
    "to be filled by oem",
    "to be filled by o.e.m",
    "default string",
    "default",
    "none",
    "null",
    "nil",
    "n/a",
    "na",
    "not specified",
    "not available",
    "not applicable",
    "not defined",
    "unknown",
    "undefined",
    "invalid",
    "empty",
    "system serial number",
    "serial number",
    "serialnumber",
    "serial",
    "sn",
    "s/n",
    "oem",
    "o.e.m.",
    "chassis serial number",
    "base board serial number",
    "0123456789",
    "123456789",
    "1234567890",
    "12345678",
    "1234567",
    "123456",
    "12345",
    "1234",
    "0123456789abcdef",
    "123456789abcdef",
    "abcdef",
    "abcdefgh",
    "abcd1234",
    "usb",
    "generic",
    "disk",
    "flash disk",
    "usb disk",
    "mass storage",
    "0x0",
    "0x00000000",
];

fn alnum_lower(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// True when `serial` cannot identify one disk: empty, in [`PLACEHOLDER_SERIALS`], no letter or
/// digit at all, one character repeated (`000000000000`, `FFFFFFFF`, `0000_0000_0000_0000.`), or
/// the same as the model name.
pub fn is_placeholder_serial(serial: &str, model: &str) -> bool {
    let t = serial.trim();
    if t.is_empty() {
        return true;
    }
    let norm = t
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let norm_nodot = norm.trim_end_matches('.').trim().to_string();
    let alnum = alnum_lower(t);
    if alnum.is_empty() {
        return true;
    }
    let first = alnum.chars().next().unwrap_or('0');
    if alnum.chars().all(|c| c == first) {
        return true;
    }
    if PLACEHOLDER_SERIALS
        .iter()
        .any(|p| *p == norm || *p == norm_nodot || alnum_lower(p) == alnum)
    {
        return true;
    }
    let model = alnum_lower(model);
    !model.is_empty() && model == alnum
}

/// Rule: a destructive target's serial must be a real one and unique in the inventory, or the
/// typed confirmation and the elevated identity guard cannot tell disks apart.
fn check_identity(disk: &Disk, layout: &Layout) -> Result<(), Refusal> {
    let serial = disk.serial.trim();
    if serial.is_empty() {
        return Err(Refusal::NoConfirmationToken {
            disk: disk.id.clone(),
        });
    }
    if is_placeholder_serial(serial, &disk.model) {
        return Err(Refusal::PlaceholderSerial {
            disk: disk.id.clone(),
            serial: serial.to_string(),
        });
    }
    if let Some(other) = layout
        .disks
        .iter()
        .find(|o| o.id != disk.id && o.serial.trim().eq_ignore_ascii_case(serial))
    {
        return Err(Refusal::DuplicateSerial {
            disk: disk.id.clone(),
            other: other.id.clone(),
            serial: serial.to_string(),
        });
    }
    Ok(())
}

/// Compare a plan the user saw with one rebuilt from a fresh inventory.
pub(crate) fn same_plan(shown: &Plan, fresh: &Plan) -> Result<(), Refusal> {
    let stale = |detail: String| Err(Refusal::PlanStale { detail });
    if shown.operation != fresh.operation {
        return stale("operation differs".into());
    }
    if shown.targets.len() != fresh.targets.len() {
        return stale("target disks differ".into());
    }
    for (a, b) in shown.targets.iter().zip(&fresh.targets) {
        if a != b {
            return stale(format!(
                "disk {} is now {} serial {} size {} (plan said {} serial {} size {})",
                a.id, b.model, b.serial, b.size_bytes, a.model, a.serial, a.size_bytes
            ));
        }
    }
    if shown.target_volume != fresh.target_volume {
        return stale("target volume differs".into());
    }
    let mut ka: Vec<_> = shown.losses.iter().map(|l| l.key()).collect();
    let mut kb: Vec<_> = fresh.losses.iter().map(|l| l.key()).collect();
    ka.sort();
    kb.sort();
    if ka != kb {
        return stale("the partitions or volumes that would be lost differ".into());
    }
    if shown.commands != fresh.commands {
        return stale("commands differ from the ones built for this disk".into());
    }
    if shown.confirm != fresh.confirm
        || shown.destructive != fresh.destructive
        || shown.reversible != fresh.reversible
    {
        return stale("plan flags differ".into());
    }
    Ok(())
}

fn default_os_paths() -> Vec<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let drive = std::env::var_os("SystemDrive")
            .map(|d| {
                let mut s = d.to_string_lossy().into_owned();
                s.push('\\');
                PathBuf::from(s)
            })
            .unwrap_or_else(|| PathBuf::from(r"C:\"));
        vec![root, drive]
    }
    #[cfg(target_os = "macos")]
    {
        vec![PathBuf::from("/"), PathBuf::from("/System/Volumes/Data")]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        vec![
            PathBuf::from("/"),
            PathBuf::from("/boot"),
            PathBuf::from("/boot/efi"),
        ]
    }
}

/// Resolve symlinks and junctions in `p`. A path that does not exist yet (a data directory
/// before first run) resolves through its nearest existing ancestor, with the missing tail
/// appended as written. Fails on a dangling symlink, a `..` in the missing tail, or any error
/// other than "not found" (fail closed).
pub fn canonicalize_lenient(p: &Path) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};
    match std::fs::canonicalize(p) {
        Ok(c) => return Ok(c),
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        Err(_) => {}
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        if cur.symlink_metadata().is_ok() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("{} is a dangling link", cur.display()),
            ));
        }
        let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
            return Err(Error::new(
                ErrorKind::NotFound,
                format!("{} has no existing parent", p.display()),
            ));
        };
        tail.push(name);
        if !cur.pop() || cur.as_os_str().is_empty() {
            return Err(Error::new(
                ErrorKind::NotFound,
                format!("{} has no existing parent", p.display()),
            ));
        }
        match std::fs::canonicalize(&cur) {
            Ok(mut c) => {
                for n in tail.iter().rev() {
                    c.push(n);
                }
                return Ok(c);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
}

/// File systems on these platforms compare names without regard to case.
const CASE_INSENSITIVE: bool = cfg!(any(target_os = "windows", target_os = "macos"));

/// Normalized form: forward slashes, no `\\?\` prefix, no trailing slash except at a root,
/// lowercase when it is a drive-letter path or the platform is case-insensitive.
fn normalize(p: &str) -> String {
    let mut s = p.replace('\\', "/");
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    let bytes = s.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if CASE_INSENSITIVE {
        s = s.to_lowercase();
    }
    if drive {
        s = s.to_ascii_lowercase();
        if s.len() == 2 {
            s.push('/');
        }
    }
    while s.len() > 1 && s.ends_with('/') && !(drive && s.len() == 3) {
        s.pop();
    }
    s
}

/// Length of `mount` when it contains `path` (component-wise), else `None`.
pub fn mount_contains(mount: &str, path: &str) -> Option<usize> {
    let m = normalize(mount);
    let p = normalize(path);
    if m.is_empty() {
        return None;
    }
    let hit = p == m
        || (m.ends_with('/') && p.starts_with(&m))
        || (p.starts_with(&m) && p.as_bytes().get(m.len()) == Some(&b'/'));
    hit.then_some(m.len())
}

/// The volume whose mount point is the longest prefix of `path`.
pub fn owning_volume<'a>(layout: &'a Layout, path: &Path) -> Option<&'a Volume> {
    let path = path.to_string_lossy();
    let mut best: Option<(usize, &Volume)> = None;
    for v in &layout.volumes {
        let letter = v.drive_letter.map(|l| format!("{l}:/"));
        for m in v.mount_points.iter().map(String::as_str).chain(letter.as_deref()) {
            if let Some(len) = mount_contains(m, &path)
                && best.is_none_or(|(b, _)| len > b)
            {
                best = Some((len, v));
            }
        }
    }
    best.map(|(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_matching() {
        assert!(mount_contains("/", "/home/u").is_some());
        assert!(mount_contains("/home", "/home/u").is_some());
        assert!(mount_contains("/home", "/homework").is_none());
        assert!(mount_contains("/home/", "/home").is_some());
        assert!(mount_contains("C:\\", "c:\\Windows").is_some());
        assert!(mount_contains("C:", "C:\\Windows\\System32").is_some());
        assert!(mount_contains("D:\\mnt\\x", "d:/MNT/x/y").is_some());
        assert!(mount_contains("D:\\", "C:\\Windows").is_none());
        assert!(mount_contains("\\\\?\\C:\\", "C:\\x").is_some());
        assert!(mount_contains("/Volumes/USB", "/Volumes/USB2").is_none());
    }
}
