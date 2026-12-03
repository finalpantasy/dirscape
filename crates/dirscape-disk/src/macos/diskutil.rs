//! Parsers for the tool output the macOS backend reads. All are pure functions over text, tested
//! on fixtures on any OS.
//!
//! - `diskutil list -plist`            -> [`parse_list`]
//! - `diskutil info -plist <id>`       -> [`parse_info`]
//! - `diskutil apfs list -plist`       -> [`parse_apfs_list`]
//! - `diskutil appleRAID list -plist`  -> [`parse_applerai`]
//! - `hdiutil info -plist`             -> [`parse_hdiutil_info`]
//! - `system_profiler -json ...`       -> [`parse_serials`]

use std::collections::HashMap;

use plist::Dictionary;
use serde_json::Value;

use super::plistx::{DictExt, parse_dict, strip_dev, whole_disk_of};
use crate::error::{DiskError, Result};

// ---------------------------------------------------------------------------------------------
// diskutil list
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ListPart {
    pub id: String,
    /// GPT type name or `diskutil` content hint: `EFI`, `Apple_APFS`, `Microsoft Basic Data`.
    pub content: String,
    pub name: Option<String>,
    pub size: u64,
    pub mount_point: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ListApfsVolume {
    pub id: String,
    pub name: Option<String>,
    pub size: u64,
    pub capacity_in_use: Option<u64>,
    pub mount_point: Option<String>,
    /// Mount points of mounted snapshots (the sealed system volume is mounted as a snapshot).
    pub snapshot_mounts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ListDisk {
    pub id: String,
    /// `GUID_partition_scheme`, `FDisk_partition_scheme`, `Apple_partition_scheme`, or the
    /// content of a whole-disk volume (`Apple_HFS`, `Apple_APFS`, ...).
    pub content: String,
    pub size: u64,
    pub os_internal: bool,
    pub partitions: Vec<ListPart>,
    /// Non-empty for a synthesized APFS container disk: the physical store partitions.
    pub apfs_stores: Vec<String>,
    pub apfs_volumes: Vec<ListApfsVolume>,
    /// A whole-disk volume (no partition table) that is mounted.
    pub mount_point: Option<String>,
    pub volume_name: Option<String>,
}

fn nonempty(s: Option<&str>) -> Option<String> {
    s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

pub fn parse_list(text: &str) -> Result<Vec<ListDisk>> {
    let root = parse_dict(text)?;
    let mut out = Vec::new();
    for d in root.get_dicts("AllDisksAndPartitions") {
        let Some(id) = d.get_str("DeviceIdentifier") else { continue };
        let mut disk = ListDisk {
            id: id.to_string(),
            content: d.get_str("Content").unwrap_or("").to_string(),
            size: d.get_u64("Size").unwrap_or(0),
            os_internal: d.get_bool("OSInternal").unwrap_or(false),
            mount_point: nonempty(d.get_str("MountPoint")),
            volume_name: nonempty(d.get_str("VolumeName")),
            ..Default::default()
        };
        for p in d.get_dicts("Partitions") {
            let Some(pid) = p.get_str("DeviceIdentifier") else { continue };
            disk.partitions.push(ListPart {
                id: pid.to_string(),
                content: p.get_str("Content").unwrap_or("").to_string(),
                name: nonempty(p.get_str("VolumeName")),
                size: p.get_u64("Size").unwrap_or(0),
                mount_point: nonempty(p.get_str("MountPoint")),
            });
        }
        for s in d.get_dicts("APFSPhysicalStores") {
            if let Some(sid) = s.get_str("DeviceIdentifier") {
                disk.apfs_stores.push(sid.to_string());
            }
        }
        for v in d.get_dicts("APFSVolumes") {
            let Some(vid) = v.get_str("DeviceIdentifier") else { continue };
            disk.apfs_volumes.push(ListApfsVolume {
                id: vid.to_string(),
                name: nonempty(v.get_str("VolumeName")),
                size: v.get_u64("Size").unwrap_or(0),
                capacity_in_use: v.get_u64("CapacityInUse"),
                mount_point: nonempty(v.get_str("MountPoint")),
                snapshot_mounts: v
                    .get_dicts("MountedSnapshots")
                    .iter()
                    .filter_map(|s| nonempty(s.get_str("SnapshotMountPoint")))
                    .collect(),
            });
        }
        out.push(disk);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// diskutil info
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Info {
    pub id: String,
    pub whole_disk: bool,
    pub content: Option<String>,
    pub internal: Option<bool>,
    pub bus_protocol: Option<String>,
    pub media_name: Option<String>,
    pub io_name: Option<String>,
    pub solid_state: Option<bool>,
    pub virtual_or_physical: Option<String>,
    pub removable: bool,
    pub ejectable: bool,
    pub size: Option<u64>,
    pub block_size: Option<u32>,
    /// `Verified`, `Failing`, `About to Fail`, `Not Supported`.
    pub smart_status: Option<String>,
    pub volume_name: Option<String>,
    /// `apfs`, `hfs`, `msdos`, `exfat`, `ntfs`, ...
    pub fs_type: Option<String>,
    /// `APFS`, `Mac OS Extended`, `MS-DOS FAT32`, `ExFAT`, ...
    pub fs_name: Option<String>,
    pub mount_point: Option<String>,
    pub volume_uuid: Option<String>,
    pub disk_uuid: Option<String>,
    pub free_space: Option<u64>,
    pub parent_whole_disk: Option<String>,
    pub apfs_container: Option<String>,
    pub apfs_stores: Vec<String>,
    pub apfs_snapshot: bool,
    /// The EFI or boot helper partition of the disk this volume boots from.
    pub booter: Option<String>,
    pub writable: Option<bool>,
}

pub fn parse_info(text: &str) -> Result<Info> {
    let d = parse_dict(text)?;
    let id = d
        .get_str("DeviceIdentifier")
        .ok_or_else(|| DiskError::Invalid("diskutil info has no DeviceIdentifier".into()))?
        .to_string();
    let stores: Vec<String> = d
        .get_dicts("APFSPhysicalStores")
        .iter()
        .filter_map(|s| s.get_str("APFSPhysicalStore").or_else(|| s.get_str("DeviceIdentifier")))
        .map(str::to_string)
        .collect();
    Ok(Info {
        id,
        whole_disk: d.get_bool("WholeDisk").unwrap_or(false),
        content: nonempty(d.get_str("Content")),
        internal: d.get_bool("Internal"),
        bus_protocol: nonempty(d.get_str("BusProtocol")),
        media_name: nonempty(d.get_str("MediaName")),
        io_name: nonempty(d.get_str("IORegistryEntryName")),
        solid_state: d.get_bool("SolidState"),
        virtual_or_physical: nonempty(d.get_str("VirtualOrPhysical")),
        removable: d.get_bool("Removable").unwrap_or(false) || d.get_bool("RemovableMedia").unwrap_or(false),
        ejectable: d.get_bool("Ejectable").unwrap_or(false),
        size: d.first_u64(&["TotalSize", "Size", "IOKitSize"]),
        block_size: d.get_u64("DeviceBlockSize").and_then(|n| u32::try_from(n).ok()),
        smart_status: nonempty(d.get_str("SMARTStatus")),
        volume_name: nonempty(d.get_str("VolumeName")),
        fs_type: nonempty(d.get_str("FilesystemType")),
        fs_name: nonempty(d.get_str("FilesystemName")),
        mount_point: nonempty(d.get_str("MountPoint")),
        volume_uuid: nonempty(d.get_str("VolumeUUID")),
        disk_uuid: nonempty(d.get_str("DiskUUID")),
        free_space: d.first_u64(&["FreeSpace", "VolumeFreeSpace", "APFSContainerFree"]),
        parent_whole_disk: nonempty(d.get_str("ParentWholeDisk")),
        apfs_container: nonempty(d.get_str("APFSContainerReference")),
        apfs_stores: stores,
        apfs_snapshot: d.get_bool("APFSSnapshot").unwrap_or(false),
        booter: nonempty(d.get_str("BooterDeviceIdentifier")),
        writable: d.get_bool("Writable"),
    })
}

// ---------------------------------------------------------------------------------------------
// diskutil apfs list
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ApfsVolume {
    pub id: String,
    pub name: Option<String>,
    pub capacity_in_use: Option<u64>,
    pub roles: Vec<String>,
    pub encrypted: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ApfsContainer {
    /// The synthesized disk, `disk3`.
    pub reference: String,
    pub capacity_ceiling: u64,
    pub capacity_free: u64,
    /// Physical store partitions, `disk0s2`.
    pub stores: Vec<String>,
    pub fusion: bool,
    pub volumes: Vec<ApfsVolume>,
}

pub fn parse_apfs_list(text: &str) -> Result<Vec<ApfsContainer>> {
    let root = parse_dict(text)?;
    let mut out = Vec::new();
    for c in root.get_dicts("Containers") {
        let Some(reference) = c.get_str("ContainerReference") else { continue };
        let stores = c
            .get_dicts("PhysicalStores")
            .iter()
            .filter_map(|s| s.get_str("DeviceIdentifier"))
            .map(str::to_string)
            .collect();
        let volumes = c
            .get_dicts("Volumes")
            .iter()
            .filter_map(|v| {
                Some(ApfsVolume {
                    id: v.get_str("DeviceIdentifier")?.to_string(),
                    name: nonempty(v.get_str("Name")),
                    capacity_in_use: v.get_u64("CapacityInUse"),
                    roles: v.get_strings("Roles"),
                    encrypted: v.get_bool("Encryption").unwrap_or(false),
                })
            })
            .collect();
        out.push(ApfsContainer {
            reference: reference.to_string(),
            capacity_ceiling: c.get_u64("CapacityCeiling").unwrap_or(0),
            capacity_free: c.get_u64("CapacityFree").unwrap_or(0),
            stores,
            fusion: c.get_bool("Fusion").unwrap_or(false),
            volumes,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// diskutil appleRAID list
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AppleRaidMember {
    /// `disk2s3`, when the member is attached.
    pub device: Option<String>,
    pub uuid: Option<String>,
    /// `Online`, `Rebuilding`, `Failed`, `Missing`, ...
    pub status: String,
    pub spare: bool,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AppleRaidSet {
    pub uuid: String,
    pub name: String,
    /// The virtual disk the set exposes, `disk4`.
    pub device: Option<String>,
    /// `Mirror`, `Stripe`, `Concatenated`.
    pub level: String,
    /// `Online`, `Degraded`, `Rebuilding`, `Failed`, ...
    pub status: String,
    pub size: u64,
    /// 0..100 while a mirror rebuilds.
    pub rebuild_percent: Option<f32>,
    pub members: Vec<AppleRaidMember>,
}

fn raid_device(d: &Dictionary) -> Option<String> {
    d.first_str(&["DeviceIdentifier", "DeviceNode", "DevNode", "DevicePath", "BSD"])
        .map(|s| strip_dev(s).to_string())
}

/// `diskutil appleRAID list -plist`. When no set exists the tool prints a sentence, not a plist;
/// that parses to an empty list. The key names follow the tool's documented output; unknown
/// spellings are skipped, never guessed.
pub fn parse_applerai(text: &str) -> Vec<AppleRaidSet> {
    let Ok(root) = parse_dict(text) else { return Vec::new() };
    let mut out = Vec::new();
    for s in root.get_dicts("AppleRAIDSets") {
        let members_key = ["Members", "AppleRAIDMembers", "Slices"]
            .into_iter()
            .find(|k| s.get(k).is_some())
            .unwrap_or("Members");
        let members = s
            .get_dicts(members_key)
            .iter()
            .map(|m| AppleRaidMember {
                device: raid_device(m),
                uuid: m
                    .first_str(&["AppleRAIDMemberUUID", "MemberUUID", "UUID"])
                    .map(str::to_string),
                status: m
                    .first_str(&["MemberStatus", "Status", "AppleRAIDStatus"])
                    .unwrap_or("Unknown")
                    .to_string(),
                spare: m
                    .first_str(&["AppleRAIDMemberType", "MemberType", "Type"])
                    .is_some_and(|t| t.eq_ignore_ascii_case("spare")),
                size: m.first_u64(&["Size", "TotalSize"]),
            })
            .collect();
        out.push(AppleRaidSet {
            uuid: s
                .first_str(&["AppleRAIDSetUUID", "UUID", "UniqueID"])
                .unwrap_or("")
                .to_string(),
            name: s.first_str(&["Name", "AppleRAIDSetName"]).unwrap_or("").to_string(),
            device: raid_device(s),
            level: s
                .first_str(&["Level", "AppleRAIDLevelName", "Type", "AppleRAIDLevel"])
                .unwrap_or("")
                .to_string(),
            status: s
                .first_str(&["Status", "AppleRAIDStatus"])
                .unwrap_or("Unknown")
                .to_string(),
            size: s.first_u64(&["Size", "TotalSize"]).unwrap_or(0),
            rebuild_percent: ["Progress", "RebuildProgress", "PercentComplete"]
                .iter()
                .find_map(|k| s.get_f64(k))
                .map(|p| p as f32),
            members,
        });
    }
    out
}

// ---------------------------------------------------------------------------------------------
// hdiutil info
// ---------------------------------------------------------------------------------------------

/// Whole-disk id -> image file path, for attached disk images.
pub fn parse_hdiutil_info(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(root) = parse_dict(text) else { return out };
    for img in root.get_dicts("images") {
        let Some(path) = img.get_str("image-path") else { continue };
        for e in img.get_dicts("system-entities") {
            if let Some(dev) = e.get_str("dev-entry")
                && let Some(whole) = whole_disk_of(strip_dev(dev))
            {
                out.insert(whole, path.to_string());
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// system_profiler serials
// ---------------------------------------------------------------------------------------------

const SERIAL_KEYS: [&str; 3] = ["device_serial", "serial_num", "serial_number"];

/// Whole-disk id -> hardware serial from `system_profiler -json SPNVMeDataType SPSerialATADataType
/// SPUSBDataType ...`. NVMe and SATA entries carry both the BSD name and the serial; USB devices
/// carry the serial and list their disks under `Media`, so only that key inherits it.
pub fn parse_serials(json: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Ok(v) = serde_json::from_str::<Value>(json) {
        walk_serials(&v, None, &mut out);
    }
    out
}

fn walk_serials(v: &Value, inherited: Option<&str>, out: &mut HashMap<String, String>) {
    match v {
        Value::Array(a) => {
            for x in a {
                walk_serials(x, inherited, out);
            }
        }
        Value::Object(o) => {
            let own = SERIAL_KEYS
                .iter()
                .find_map(|k| o.get(*k).and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let serial = own.or(inherited);
            if let Some(bsd) = o.get("bsd_name").and_then(Value::as_str)
                && whole_disk_of(bsd).as_deref() == Some(bsd)
                && let Some(s) = serial
            {
                out.entry(bsd.to_string()).or_insert_with(|| s.to_string());
            }
            for (k, child) in o {
                let pass = if k == "Media" { own } else { None };
                walk_serials(child, pass, out);
            }
        }
        _ => {}
    }
}
