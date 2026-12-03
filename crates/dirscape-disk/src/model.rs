//! The disk model, identical on every OS.
//!
//! Identifiers are opaque strings chosen by the backend and stable for the life of one
//! inventory snapshot (for example `PhysicalDrive1` / `disk2` / `sdb` for disks, a partition's
//! device name, a volume GUID path / `disk2s1` / UUID for volumes). Cross-references go by id:
//! a [`Partition`] names its [`Volume`], a [`Volume`] names the disks backing it (several for
//! RAID, LVM, Storage Spaces or APFS containers spanning stores).

use serde::{Deserialize, Serialize};

/// Physical (or virtual) disk identifier.
pub type DiskId = String;
/// Partition identifier.
pub type PartitionId = String;
/// Volume identifier.
pub type VolumeId = String;

/// One consistent snapshot of every disk, volume and RAID set the backend can see.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub disks: Vec<Disk>,
    pub volumes: Vec<Volume>,
    pub raid_sets: Vec<RaidSet>,
    /// Why this snapshot cannot be trusted for changes (a query the safety rules depend on
    /// failed, or the backend could not tell where the OS boots from). Any entry makes the safety
    /// engine refuse every destructive operation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<String>,
}

impl Layout {
    pub fn disk(&self, id: &str) -> Option<&Disk> {
        self.disks.iter().find(|d| d.id == id)
    }
    pub fn volume(&self, id: &str) -> Option<&Volume> {
        self.volumes.iter().find(|v| v.id == id)
    }
    pub fn raid_set(&self, id: &str) -> Option<&RaidSet> {
        self.raid_sets.iter().find(|r| r.id == id)
    }
    /// Every volume backed (wholly or partly) by `disk`.
    pub fn volumes_on_disk<'a>(&'a self, disk: &'a str) -> impl Iterator<Item = &'a Volume> + 'a {
        self.volumes
            .iter()
            .filter(move |v| v.backing_disks.iter().any(|d| d == disk))
    }
    /// The disk and partition holding `partition` id.
    pub fn find_partition(&self, partition: &str) -> Option<(&Disk, &Partition)> {
        self.disks.iter().find_map(|d| {
            d.partitions
                .iter()
                .find(|p| p.id == partition)
                .map(|p| (d, p))
        })
    }
}

/// How the disk is attached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bus {
    Sata,
    Sas,
    Scsi,
    Nvme,
    Usb,
    Thunderbolt,
    Sd,
    Virtual,
    Other(String),
    Unknown,
}

/// Storage medium.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    /// Spinning disk.
    Rotational,
    /// SATA/SAS/USB flash.
    Ssd,
    /// NVMe flash.
    Nvme,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartitionStyle {
    Gpt,
    Mbr,
    /// Apple Partition Map (old Macs).
    Apm,
    /// No partition table.
    Raw,
    Unknown,
}

/// What the backend could learn about the raw contents of a disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskContent {
    /// The device itself could not be read (no privilege): tables and signatures may be missing
    /// from the inventory.
    #[default]
    Unread,
    /// The device was read; whatever was recognized is in the partitions and volumes.
    Read,
    /// The device was read and the places where partition tables, file systems and RAID/LVM/ZFS
    /// metadata live (the first and last MiB) hold only zeros: provably empty.
    Blank,
}

/// A physical or virtual disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Disk {
    pub id: DiskId,
    /// OS device path (`\\.\PhysicalDrive1`, `/dev/disk2`, `/dev/sdb`).
    pub device_path: String,
    pub model: String,
    /// Hardware serial. Backends must fill this with a stable identifier, also for virtual disks
    /// (for a loop device, the backing file path; for a VHDX, its path). Empty means the disk can
    /// never be confirmed for a destructive operation.
    pub serial: String,
    pub firmware: Option<String>,
    pub bus: Bus,
    pub media: MediaKind,
    pub size_bytes: u64,
    pub logical_sector_size: u32,
    pub physical_sector_size: u32,
    pub partition_style: PartitionStyle,
    /// Holds the OS system volume (Windows "IsSystem", macOS/Linux the disk with `/`).
    pub is_system: bool,
    /// Holds the boot loader / EFI system partition used for this boot.
    pub is_boot: bool,
    pub removable: bool,
    pub partitions: Vec<Partition>,
    /// OS-specific stable reference the elevated identity guard re-checks right before the first
    /// destructive command: on Linux the `/dev/disk/by-id/...` link of a physical disk (the
    /// commands use it as the device path) or the backing file of a loop device; on macOS the
    /// disk image path or the disk's UUID; on Windows `MSFT_Disk.UniqueId`. `None` when the OS
    /// gives none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_id: Option<String>,
    /// Whether the raw contents were read, and found empty.
    #[serde(default)]
    pub content: DiskContent,
}

impl Disk {
    /// The last `n` characters of the serial, ignoring surrounding whitespace.
    pub fn serial_tail(&self, n: usize) -> Option<String> {
        let s = self.serial.trim();
        if s.is_empty() {
            return None;
        }
        let chars: Vec<char> = s.chars().collect();
        let start = chars.len().saturating_sub(n);
        Some(chars[start..].iter().collect())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Partition {
    pub id: PartitionId,
    /// 1-based index in the partition table.
    pub number: u32,
    pub device_path: Option<String>,
    pub offset_bytes: u64,
    pub size_bytes: u64,
    /// GPT type GUID or MBR type byte, as text.
    pub type_id: Option<String>,
    /// Human type ("EFI System", "Microsoft basic data", "Linux filesystem").
    pub type_name: Option<String>,
    /// GPT partition name.
    pub name: Option<String>,
    /// Volume living on this partition, if any.
    pub volume_id: Option<VolumeId>,
}

/// File system kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsKind {
    Ntfs,
    Refs,
    Exfat,
    Fat32,
    Fat16,
    Apfs,
    HfsPlus,
    Ext2,
    Ext3,
    Ext4,
    Xfs,
    Btrfs,
    Zfs,
    Swap,
    LvmPv,
    MdMember,
    Other(String),
}

impl std::fmt::Display for FsKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            FsKind::Ntfs => "NTFS",
            FsKind::Refs => "ReFS",
            FsKind::Exfat => "exFAT",
            FsKind::Fat32 => "FAT32",
            FsKind::Fat16 => "FAT16",
            FsKind::Apfs => "APFS",
            FsKind::HfsPlus => "HFS+",
            FsKind::Ext2 => "ext2",
            FsKind::Ext3 => "ext3",
            FsKind::Ext4 => "ext4",
            FsKind::Xfs => "xfs",
            FsKind::Btrfs => "btrfs",
            FsKind::Zfs => "zfs",
            FsKind::Swap => "swap",
            FsKind::LvmPv => "LVM PV",
            FsKind::MdMember => "md member",
            FsKind::Other(s) => s,
        };
        f.write_str(s)
    }
}

/// A file system or other volume-level thing (swap, LVM PV, RAID member).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Volume {
    pub id: VolumeId,
    pub device_path: Option<String>,
    pub fs: Option<FsKind>,
    /// Empty when unlabeled.
    pub label: String,
    /// Every mount point (`C:\`, `D:\mnt\x`, `/`, `/Volumes/USB`). Empty when not mounted.
    pub mount_points: Vec<String>,
    pub drive_letter: Option<char>,
    pub size_bytes: u64,
    pub free_bytes: Option<u64>,
    /// Open files, active swap, active RAID/LVM member, page file, hibernation file, and so on.
    /// Backends set this conservatively: when unsure, `true`.
    pub in_use: bool,
    /// Disks that hold this volume's data.
    pub backing_disks: Vec<DiskId>,
}

impl Volume {
    pub fn is_mounted(&self) -> bool {
        !self.mount_points.is_empty() || self.drive_letter.is_some()
    }
    /// Used bytes when free space is known.
    pub fn used_bytes(&self) -> Option<u64> {
        self.free_bytes.map(|f| self.size_bytes.saturating_sub(f))
    }
    /// The best short name for humans: drive letter, first mount point, label, or id.
    pub fn display_name(&self) -> String {
        if let Some(l) = self.drive_letter {
            return format!("{l}:");
        }
        if let Some(m) = self.mount_points.first() {
            return m.clone();
        }
        if !self.label.is_empty() {
            return self.label.clone();
        }
        self.id.clone()
    }
}

/// Overall health verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Unknown,
    Good,
    Warning,
    Failing,
}

/// One raw SMART attribute (ATA) or NVMe log field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawAttribute {
    /// ATA attribute id; 0 for NVMe log fields.
    pub id: u16,
    pub name: String,
    pub value: Option<u16>,
    pub worst: Option<u16>,
    pub threshold: Option<u16>,
    pub raw: u64,
}

/// SMART / NVMe health snapshot for one disk.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct HealthReport {
    pub disk_id: DiskId,
    pub collected_unix_ms: u64,
    /// Where it came from: `nvme-log`, `ata-smart`, `smartctl`, `iokit`, `wmi`.
    pub source: String,
    pub temperature_c: Option<f32>,
    /// Percent of rated endurance used (NVMe "percentage used"; ATA wear-leveling inverse).
    pub wear_percent: Option<u8>,
    pub power_on_hours: Option<u64>,
    pub reallocated_sectors: Option<u64>,
    pub pending_sectors: Option<u64>,
    pub media_errors: Option<u64>,
    /// The drive's own failure prediction (SMART threshold exceeded, NVMe critical warning).
    pub predicted_failure: Option<bool>,
    pub raw_attributes: Vec<RawAttribute>,
}

impl HealthReport {
    /// Temperature at or above this is a warning.
    pub const HOT_C: f32 = 70.0;
    /// Wear at or above this is a warning.
    pub const WORN_PERCENT: u8 = 90;

    /// Verdict from the fields, the same rules on every OS.
    pub fn status(&self) -> HealthStatus {
        if self.predicted_failure == Some(true) {
            return HealthStatus::Failing;
        }
        let warn = self.reallocated_sectors.unwrap_or(0) > 0
            || self.pending_sectors.unwrap_or(0) > 0
            || self.media_errors.unwrap_or(0) > 0
            || self.wear_percent.is_some_and(|w| w >= Self::WORN_PERCENT)
            || self.temperature_c.is_some_and(|t| t >= Self::HOT_C);
        if warn {
            return HealthStatus::Warning;
        }
        let any_data = self.predicted_failure.is_some()
            || self.wear_percent.is_some()
            || self.reallocated_sectors.is_some()
            || self.media_errors.is_some();
        if any_data {
            HealthStatus::Good
        } else {
            HealthStatus::Unknown
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RaidKind {
    StorageSpaces,
    AppleRaid,
    ApfsContainer,
    Mdadm,
    Lvm,
    Btrfs,
    Zfs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RaidLevel {
    Raid0,
    Raid1,
    Raid4,
    Raid5,
    Raid6,
    Raid10,
    Linear,
    /// Storage Spaces resiliency names.
    Simple,
    Mirror,
    Parity,
    DualParity,
    /// Container / pool with no redundancy semantics of its own (APFS container, LVM VG).
    Pool,
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberState {
    Active,
    Spare,
    Rebuilding,
    Faulty,
    Missing,
    Removed,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RaidMember {
    /// Disk id when the member is a whole disk or a partition of a known disk.
    pub disk_id: Option<DiskId>,
    /// Device or partition path as the RAID layer names it.
    pub device: String,
    pub state: MemberState,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RaidSet {
    pub id: String,
    pub name: String,
    pub kind: RaidKind,
    pub level: RaidLevel,
    pub size_bytes: u64,
    pub members: Vec<RaidMember>,
    pub degraded: bool,
    /// 0.0 to 100.0 while rebuilding or resyncing.
    pub rebuild_progress: Option<f32>,
    /// Scrub / check progress, 0.0 to 100.0.
    pub scrub_progress: Option<f32>,
    /// Volumes this set exposes.
    pub volume_ids: Vec<VolumeId>,
}

impl RaidSet {
    /// Degraded by flag or by any member not active or spare.
    pub fn needs_attention(&self) -> bool {
        self.degraded
            || self
                .members
                .iter()
                .any(|m| !matches!(m.state, MemberState::Active | MemberState::Spare))
    }
}

/// Bytes as a short human string (binary units, one decimal).
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", UNITS[i])
}
