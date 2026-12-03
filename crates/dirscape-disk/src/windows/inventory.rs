//! Disk, partition and volume inventory.
//!
//! Native Win32 first (works unelevated): `QueryDosDeviceW` lists `PhysicalDriveN`,
//! `IOCTL_STORAGE_QUERY_PROPERTY` gives model, serial, bus, seek penalty and sector sizes,
//! `IOCTL_DISK_GET_DRIVE_LAYOUT_EX` the partition table, and `FindFirstVolumeW` plus the
//! volume APIs the volumes. `MSFT_Disk` (one hidden PowerShell CIM query) adds the
//! `IsSystem` / `IsBoot` flags and a friendlier serial; when it is unavailable the flags come
//! from the volume that holds `%SystemRoot%`.

use std::collections::HashMap;
use std::time::Duration;

use serde::Deserialize;
use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetDiskFreeSpaceExW,
    GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    GetVolumePathNamesForVolumeNameW, QueryDosDeviceW,
};
use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetErrorMode};

use super::ffi::{
    Handle, cstr_at, from_wide, ioctl, ioctl_grow, open_device, run_powershell, u16_at, u32_at,
    u64_at, wide,
};
use crate::error::Result;
use crate::model::{
    Bus, Disk, DiskContent, FsKind, Layout, MediaKind, Partition, PartitionStyle, Volume,
};

pub(crate) const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
pub(crate) const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00A0;
pub(crate) const IOCTL_DISK_GET_DRIVE_LAYOUT_EX: u32 = 0x0007_0050;
pub(crate) const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;

const PROP_DEVICE: u32 = 0;
const PROP_ADAPTER: u32 = 1;
const PROP_ACCESS_ALIGNMENT: u32 = 6;
const PROP_SEEK_PENALTY: u32 = 7;

/// `PhysicalDrive3` for disk number 3.
pub(crate) fn disk_id(number: u32) -> String {
    format!("PhysicalDrive{number}")
}

/// Disk number from `PhysicalDrive3`.
pub(crate) fn disk_number(id: &str) -> Option<u32> {
    id.strip_prefix("PhysicalDrive")?.parse().ok()
}

/// Normalize a serial: trim blanks and the trailing `.` NVMe serials carry.
pub(crate) fn clean_serial(s: &str) -> String {
    s.trim().trim_end_matches('.').trim().to_string()
}

// ---------------------------------------------------------------- MSFT_Disk extras

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct CimDisk {
    pub number: u32,
    #[serde(default)]
    pub is_system: bool,
    #[serde(default)]
    pub is_boot: bool,
    #[serde(default)]
    pub unique_id: Option<String>,
    #[serde(default)]
    pub serial_number: Option<String>,
    #[serde(default)]
    pub friendly_name: Option<String>,
}

/// Parse PowerShell `ConvertTo-Json` output that is one object, an array, or empty.
pub(crate) fn json_list<T: for<'de> Deserialize<'de>>(text: &str) -> Vec<T> {
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Array(items)) => items
            .into_iter()
            .filter_map(|v| serde_json::from_value(v).ok())
            .collect(),
        Ok(serde_json::Value::Null) | Err(_) => Vec::new(),
        Ok(v) => serde_json::from_value(v).into_iter().collect(),
    }
}

/// `MSFT_Disk` by disk number. An error says why the query failed; the caller marks the
/// inventory degraded, because the system and boot flags then cannot be confirmed.
pub(crate) fn cim_disks() -> std::result::Result<HashMap<u32, CimDisk>, String> {
    let script = "Get-CimInstance -Namespace root/Microsoft/Windows/Storage -ClassName MSFT_Disk | \
                  Select-Object Number,IsSystem,IsBoot,UniqueId,SerialNumber,FriendlyName | \
                  ConvertTo-Json -Compress";
    let text = run_powershell(script, Duration::from_secs(120))
        .map_err(|e| format!("the MSFT_Disk query failed ({e})"))?;
    let list: Vec<CimDisk> = json_list(&text);
    if list.is_empty() {
        return Err("the MSFT_Disk query returned no disks".into());
    }
    Ok(list.into_iter().map(|d| (d.number, d)).collect())
}

/// GPT type of the EFI system partition.
pub(crate) const ESP_GUID: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";

/// Holds an EFI system partition (GPT type GUID, or MBR type 0xEF).
pub(crate) fn has_esp(d: &Disk) -> bool {
    d.partitions.iter().any(|p| {
        p.type_id
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case(ESP_GUID) || t.eq_ignore_ascii_case("0xEF"))
    })
}

/// Protect the disk the firmware boots from, without `MSFT_Disk` or bcdedit.
///
/// `boot_disks` are the disks behind the volume Windows records as its system (boot loader)
/// partition (`HKLM\SYSTEM\Setup\SystemPartition`), when that could be resolved. Those disks are
/// boot disks. When it could not be resolved, every disk holding an EFI system partition is
/// treated as the boot disk (fail closed); another ESP disk (an installer stick) is then
/// protected too until the system partition can be read again.
pub(crate) fn apply_boot_partition(disks: &mut [Disk], boot_disks: Option<&[String]>) {
    match boot_disks {
        Some(ids) if !ids.is_empty() => {
            for d in disks.iter_mut() {
                if ids.contains(&d.id) {
                    d.is_boot = true;
                }
            }
        }
        _ => {
            for d in disks.iter_mut() {
                if has_esp(d) {
                    d.is_boot = true;
                }
            }
        }
    }
}

/// `HKLM\SYSTEM\Setup\SystemPartition`: the NT device name of the volume the firmware loaded the
/// Windows boot manager from (`\Device\HarddiskVolume1`). Readable without elevation.
fn system_partition_device() -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let key = wide(r"SYSTEM\Setup");
    let name = wide("SystemPartition");
    let mut buf = vec![0u16; 512];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: NUL-terminated key and value names; `bytes` is the buffer size in bytes.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if rc != 0 {
        return None;
    }
    let s = from_wide(&buf);
    (!s.is_empty()).then_some(s)
}

/// NT device name (`\Device\HarddiskVolume3`) of a volume GUID path.
fn nt_device_of(guid_path: &str) -> Option<String> {
    let name = guid_path
        .trim_start_matches(r"\\?\")
        .trim_end_matches('\\');
    let w = wide(name);
    let mut buf = vec![0u16; 1024];
    // SAFETY: NUL-terminated name; buffer length in UTF-16 units.
    let n = unsafe { QueryDosDeviceW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    (n > 0).then(|| from_wide(&buf))
}

// ---------------------------------------------------------------- pure parsers

pub(crate) struct DeviceDescriptor {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub serial: String,
    pub bus_type: u32,
    pub removable: bool,
}

pub(crate) fn parse_device_descriptor(b: &[u8]) -> DeviceDescriptor {
    DeviceDescriptor {
        removable: b.get(10).copied().unwrap_or(0) != 0,
        vendor: cstr_at(b, u32_at(b, 12) as usize),
        product: cstr_at(b, u32_at(b, 16) as usize),
        revision: cstr_at(b, u32_at(b, 20) as usize),
        serial: cstr_at(b, u32_at(b, 24) as usize),
        bus_type: u32_at(b, 28),
    }
}

pub(crate) fn bus_from_type(t: u32) -> Bus {
    match t {
        1 => Bus::Scsi,
        2 => Bus::Other("atapi".into()),
        3 | 0xB => Bus::Sata,
        7 => Bus::Usb,
        8 => Bus::Other("raid".into()),
        9 => Bus::Other("iscsi".into()),
        0xA => Bus::Sas,
        0xC | 0xD => Bus::Sd,
        0xE | 0xF => Bus::Virtual,
        0x10 => Bus::Other("storage-spaces".into()),
        0x11 => Bus::Nvme,
        0x12 => Bus::Other("scm".into()),
        0x13 => Bus::Other("ufs".into()),
        0 => Bus::Unknown,
        n => Bus::Other(format!("bus-{n}")),
    }
}

pub(crate) fn guid_string(b: &[u8]) -> String {
    if b.len() < 16 {
        return String::new();
    }
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

fn gpt_type_name(guid: &str) -> Option<&'static str> {
    Some(match guid {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => "EFI System",
        "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => "Microsoft reserved",
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => "Microsoft basic data",
        "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" => "Windows recovery",
        "E75CAF8F-F680-4CEE-AFA3-B001E56EFC2D" => "Storage Spaces",
        "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3" => "LDM metadata",
        "AF9B60A0-1431-4F62-BC68-3311714A69AD" => "LDM data",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => "Linux filesystem",
        "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" => "Linux swap",
        "48465300-0000-11AA-AA11-00306543ECAC" => "Apple HFS+",
        "7C3457EF-0000-11AA-AA11-00306543ECAC" => "Apple APFS",
        _ => return None,
    })
}

fn mbr_type_name(t: u8) -> &'static str {
    match t {
        0x01 => "FAT12",
        0x04 | 0x06 | 0x0E => "FAT16",
        0x07 => "NTFS/exFAT",
        0x0B | 0x0C => "FAT32",
        0x27 => "Windows recovery",
        0x82 => "Linux swap",
        0x83 => "Linux",
        0xEE => "GPT protective",
        0xEF => "EFI System",
        _ => "MBR partition",
    }
}

pub(crate) struct ParsedLayout {
    pub style: PartitionStyle,
    pub partitions: Vec<Partition>,
}

/// Parse `DRIVE_LAYOUT_INFORMATION_EX`. Entries with partition number 0 (unused slots and MBR
/// extended containers) are skipped.
pub(crate) fn parse_drive_layout(disk: u32, b: &[u8]) -> ParsedLayout {
    const HEADER: usize = 48;
    const ENTRY: usize = 144;
    let style = match u32_at(b, 0) {
        0 => PartitionStyle::Mbr,
        1 => PartitionStyle::Gpt,
        2 => PartitionStyle::Raw,
        _ => PartitionStyle::Unknown,
    };
    let count = u32_at(b, 4) as usize;
    let mut partitions = Vec::new();
    for i in 0..count {
        let o = HEADER + i * ENTRY;
        let Some(e) = b.get(o..o + ENTRY) else { break };
        let number = u32_at(e, 24);
        let length = u64_at(e, 16);
        if number == 0 || length == 0 {
            continue;
        }
        let (type_id, type_name, name) = match u32_at(e, 0) {
            1 => {
                let guid = guid_string(&e[32..48]);
                let units: Vec<u16> = (0..36).map(|k| u16_at(e, 72 + 2 * k)).collect();
                let name = from_wide(&units);
                let tn = gpt_type_name(&guid).map(str::to_string);
                (Some(guid), tn, (!name.is_empty()).then_some(name))
            }
            0 => {
                let t = e[32];
                (
                    Some(format!("0x{t:02X}")),
                    Some(mbr_type_name(t).to_string()),
                    None,
                )
            }
            _ => (None, None, None),
        };
        partitions.push(Partition {
            id: format!("{}:Partition{number}", disk_id(disk)),
            number,
            device_path: Some(format!(r"\Device\Harddisk{disk}\Partition{number}")),
            offset_bytes: u64_at(e, 8),
            size_bytes: length,
            type_id,
            type_name,
            name,
            volume_id: None,
        });
    }
    partitions.sort_by_key(|p| p.offset_bytes);
    ParsedLayout { style, partitions }
}

/// `(disk number, starting offset, length)` for each extent of a volume.
pub(crate) fn parse_volume_extents(b: &[u8]) -> Vec<(u32, u64, u64)> {
    let n = u32_at(b, 0) as usize;
    (0..n)
        .filter_map(|i| {
            let o = 8 + i * 24;
            b.get(o..o + 24)?;
            Some((u32_at(b, o), u64_at(b, o + 8), u64_at(b, o + 16)))
        })
        .collect()
}

pub(crate) fn fs_kind(name: &str) -> Option<FsKind> {
    let n = name.trim();
    if n.is_empty() {
        return None;
    }
    Some(match n.to_ascii_uppercase().as_str() {
        "NTFS" => FsKind::Ntfs,
        "REFS" => FsKind::Refs,
        "EXFAT" => FsKind::Exfat,
        "FAT32" => FsKind::Fat32,
        "FAT" => FsKind::Fat16,
        _ => FsKind::Other(n.to_string()),
    })
}

// ---------------------------------------------------------------- live queries

fn query_property(h: &Handle, id: u32) -> std::io::Result<Vec<u8>> {
    let mut q = [0u8; 12];
    q[0..4].copy_from_slice(&id.to_le_bytes());
    ioctl_grow(h, IOCTL_STORAGE_QUERY_PROPERTY, &q, 4096, 1 << 20)
}

/// Disk numbers present, from the `PhysicalDriveN` DOS device names.
pub(crate) fn physical_drive_numbers() -> Vec<u32> {
    let mut size = 1 << 16;
    let buf = loop {
        let mut buf = vec![0u16; size];
        // SAFETY: buffer length is passed in UTF-16 units; null name lists every device.
        let n = unsafe { QueryDosDeviceW(std::ptr::null(), buf.as_mut_ptr(), size as u32) };
        if n > 0 {
            buf.truncate(n as usize);
            break buf;
        }
        if size >= 1 << 22 {
            return Vec::new();
        }
        size *= 4;
    };
    let mut out: Vec<u32> = buf
        .split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .filter_map(|s| {
            String::from_utf16_lossy(s)
                .strip_prefix("PhysicalDrive")
                .and_then(|n| n.parse().ok())
        })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn read_disk(number: u32, cim: Option<&CimDisk>) -> Disk {
    let path = format!(r"\\.\PhysicalDrive{number}");
    let mut disk = Disk {
        id: disk_id(number),
        device_path: path.clone(),
        model: cim.and_then(|c| c.friendly_name.clone()).unwrap_or_default(),
        serial: String::new(),
        firmware: None,
        bus: Bus::Unknown,
        media: MediaKind::Unknown,
        size_bytes: 0,
        logical_sector_size: 512,
        physical_sector_size: 512,
        partition_style: PartitionStyle::Unknown,
        is_system: false,
        is_boot: false,
        removable: false,
        partitions: Vec::new(),
        stable_id: cim.and_then(|c| c.unique_id.clone()).filter(|u| !u.trim().is_empty()),
        content: DiskContent::Unread,
    };
    let native_serial = match open_device(&path, 0) {
        Ok(h) => fill_from_handle(&h, &mut disk),
        Err(_) => String::new(),
    };
    // Prefer Windows' own decoded serial (USB bridges report hex); fall back to the IOCTL one,
    // then to the unique id, so a virtual disk without a serial can still be confirmed.
    let cim_serial = cim
        .and_then(|c| c.serial_number.as_deref())
        .map(clean_serial)
        .unwrap_or_default();
    disk.serial = [
        cim_serial,
        clean_serial(&native_serial),
        cim.and_then(|c| c.unique_id.clone()).unwrap_or_default(),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    if let Some(c) = cim {
        // MSFT naming: IsBoot = holds the Windows boot volume, IsSystem = holds the boot loader.
        disk.is_system = c.is_boot || c.is_system;
        disk.is_boot = c.is_system || c.is_boot;
    }
    disk
}

/// Fill a disk from an open handle. Returns the raw IOCTL serial.
fn fill_from_handle(h: &Handle, disk: &mut Disk) -> String {
    let number = disk_number(&disk.id).unwrap_or(0);
    let mut serial = String::new();
    if let Ok(b) = query_property(h, PROP_DEVICE) {
        let d = parse_device_descriptor(&b);
        let vendor = d.vendor.trim();
        let model = if matches!(vendor.to_ascii_uppercase().as_str(), "" | "ATA" | "NVME") {
            d.product.clone()
        } else {
            format!("{vendor} {}", d.product)
        };
        if disk.model.is_empty() {
            disk.model = model.trim().to_string();
        }
        disk.firmware = (!d.revision.is_empty()).then_some(d.revision);
        disk.bus = bus_from_type(d.bus_type);
        disk.removable = d.removable;
        serial = d.serial;
    }
    if disk.bus == Bus::Unknown
        && let Ok(b) = query_property(h, PROP_ADAPTER)
    {
        disk.bus = bus_from_type(b.get(24).copied().unwrap_or(0) as u32);
    }
    if let Ok(b) = query_property(h, PROP_ACCESS_ALIGNMENT) {
        let (l, p) = (u32_at(&b, 16), u32_at(&b, 20));
        if l > 0 {
            disk.logical_sector_size = l;
        }
        if p > 0 {
            disk.physical_sector_size = p;
        }
    }
    let penalty = query_property(h, PROP_SEEK_PENALTY)
        .ok()
        .filter(|b| b.len() > 8)
        .map(|b| b[8] != 0);
    disk.media = match (&disk.bus, penalty) {
        (Bus::Nvme, _) => MediaKind::Nvme,
        (Bus::Virtual, _) => MediaKind::Unknown,
        (_, Some(true)) => MediaKind::Rotational,
        (_, Some(false)) => MediaKind::Ssd,
        _ => MediaKind::Unknown,
    };
    let mut geo = [0u8; 64];
    if ioctl(h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut geo).is_ok() {
        disk.size_bytes = u64_at(&geo, 24);
        let bps = u32_at(&geo, 20);
        if bps > 0 {
            disk.logical_sector_size = bps;
        }
    }
    if let Ok(b) = ioctl_grow(h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], 1 << 16, 1 << 22) {
        let parsed = parse_drive_layout(number, &b);
        disk.partition_style = parsed.style;
        disk.partitions = parsed.partitions;
        disk.content = DiskContent::Read;
    }
    serial
}

struct VolumeScan {
    volume: Volume,
    /// `\Device\HarddiskVolumeN`.
    nt_device: Option<String>,
    /// `(disk number, starting offset, length)`.
    extents: Vec<(u32, u64, u64)>,
}

fn volume_mount_points(name: &[u16]) -> Vec<String> {
    let mut size = 512u32;
    loop {
        let mut buf = vec![0u16; size as usize];
        let mut needed = 0u32;
        // SAFETY: `name` is NUL-terminated; buffer length is in UTF-16 units.
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(name.as_ptr(), buf.as_mut_ptr(), size, &mut needed)
        };
        if ok != 0 {
            return buf
                .split(|&c| c == 0)
                .filter(|s| !s.is_empty())
                .map(String::from_utf16_lossy)
                .collect();
        }
        if needed > size {
            size = needed;
        } else {
            return Vec::new();
        }
    }
}

/// Bus of one disk, for callers that need nothing else.
pub(crate) fn bus_of(number: u32) -> Bus {
    read_disk(number, None).bus
}

fn scan_volumes() -> Vec<VolumeScan> {
    let mut out = Vec::new();
    let mut name = vec![0u16; 260];
    // SAFETY: buffer and length agree; handle is closed below.
    let find: HANDLE = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if find == INVALID_HANDLE_VALUE || find.is_null() {
        return out;
    }
    loop {
        let guid_path = from_wide(&name); // `\\?\Volume{...}\`
        out.push(scan_volume(&guid_path));
        // SAFETY: `find` is a live volume search handle.
        if unsafe { FindNextVolumeW(find, name.as_mut_ptr(), name.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: closes the search handle opened above.
    unsafe { FindVolumeClose(find) };
    out
}

fn scan_volume(guid_path: &str) -> VolumeScan {
    let w = wide(guid_path);
    let mount_points = volume_mount_points(&w);
    let drive_letter = mount_points.iter().find_map(|m| {
        let b = m.as_bytes();
        (b.len() == 3 && b[1] == b':' && b[2] == b'\\' && b[0].is_ascii_alphabetic())
            .then(|| b[0].to_ascii_uppercase() as char)
    });

    let mut label = vec![0u16; 262];
    let mut fs = vec![0u16; 64];
    // SAFETY: NUL-terminated root, buffers sized as declared, optional out-params null.
    let info_ok = unsafe {
        GetVolumeInformationW(
            w.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    } != 0;
    let (mut total, mut free) = (0u64, 0u64);
    let mut avail = 0u64;
    // SAFETY: NUL-terminated root and three valid out pointers.
    let space_ok =
        unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } != 0;

    let extents = open_device(guid_path.trim_end_matches('\\'), 0)
        .ok()
        .and_then(|h| {
            ioctl_grow(&h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], 256, 1 << 20).ok()
        })
        .map(|b| parse_volume_extents(&b))
        .unwrap_or_default();
    let mut backing: Vec<String> = extents.iter().map(|e| disk_id(e.0)).collect();
    backing.sort();
    backing.dedup();

    let extent_total: u64 = extents.iter().map(|e| e.2).sum();
    let mounted = !mount_points.is_empty();
    // Open files, the page file and the hibernation file cannot be seen without elevation, so
    // a mounted volume counts as in use. An unmounted volume has no path to hold files.
    let in_use = mounted;
    VolumeScan {
        volume: Volume {
            id: guid_path.to_string(),
            device_path: Some(guid_path.trim_end_matches('\\').to_string()),
            fs: if info_ok { fs_kind(&from_wide(&fs)) } else { None },
            label: if info_ok { from_wide(&label) } else { String::new() },
            mount_points,
            drive_letter,
            size_bytes: if space_ok { total } else { extent_total },
            free_bytes: space_ok.then_some(free),
            in_use,
            backing_disks: backing,
        },
        nt_device: nt_device_of(guid_path),
        extents,
    }
}

/// The volume GUID path holding `%SystemRoot%`.
fn os_volume_id() -> Option<String> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let w = wide(&root);
    let mut mount = vec![0u16; 1024];
    // SAFETY: NUL-terminated path, buffer length in UTF-16 units.
    if unsafe { GetVolumePathNameW(w.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) } == 0 {
        return None;
    }
    let mut name = vec![0u16; 260];
    // SAFETY: `mount` is NUL-terminated by the previous call.
    if unsafe {
        GetVolumeNameForVolumeMountPointW(mount.as_ptr(), name.as_mut_ptr(), name.len() as u32)
    } == 0
    {
        return None;
    }
    Some(from_wide(&name))
}

/// One consistent snapshot. `use_cim` adds the MSFT_Disk flags (about 1.5 s).
pub(crate) fn scan_layout(use_cim: bool) -> Result<Layout> {
    // SAFETY: sets the process error mode so empty card readers do not raise a dialog.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS) };
    let mut degraded = Vec::new();
    let cim = if use_cim {
        match cim_disks() {
            Ok(m) => Some(m),
            Err(e) => {
                degraded.push(format!("{e}; the system and boot disks cannot be confirmed"));
                None
            }
        }
    } else {
        None
    };
    let numbers = physical_drive_numbers();
    if let Some(c) = &cim {
        for n in numbers.iter().filter(|n| !c.contains_key(n)) {
            degraded.push(format!("MSFT_Disk does not list disk {n}"));
        }
    }
    let mut disks: Vec<Disk> = numbers
        .into_iter()
        .map(|n| read_disk(n, cim.as_ref().and_then(|m| m.get(&n))))
        .collect();
    let scans = scan_volumes();

    // Link partitions to volumes by (disk, starting offset).
    for scan in &scans {
        for &(dn, off, _) in &scan.extents {
            if let Some(d) = disks.iter_mut().find(|d| d.id == disk_id(dn))
                && let Some(p) = d.partitions.iter_mut().find(|p| p.offset_bytes == off)
            {
                p.volume_id = Some(scan.volume.id.clone());
            }
        }
    }

    // The disk behind the Windows volume is always system and boot, MSFT flags or not.
    if let Some(os_id) = os_volume_id()
        && let Some(scan) = scans.iter().find(|s| s.volume.id.eq_ignore_ascii_case(&os_id))
    {
        for d in &mut disks {
            if scan.volume.backing_disks.contains(&d.id) {
                d.is_system = true;
                d.is_boot = true;
            }
        }
    }
    // The disk the firmware booted from, found from the system partition Windows recorded.
    let boot_disks: Option<Vec<String>> = system_partition_device().and_then(|dev| {
        scans
            .iter()
            .find(|s| s.nt_device.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(&dev)))
            .map(|s| s.volume.backing_disks.clone())
    });
    apply_boot_partition(&mut disks, boot_disks.as_deref());
    let mut volumes: Vec<Volume> = scans.into_iter().map(|s| s.volume).collect();
    volumes.sort_by(|a, b| {
        a.drive_letter
            .is_none()
            .cmp(&b.drive_letter.is_none())
            .then(a.drive_letter.cmp(&b.drive_letter))
            .then(a.id.cmp(&b.id))
    });
    Ok(Layout {
        disks,
        volumes,
        raid_sets: Vec::new(),
        degraded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put32(b: &mut [u8], o: usize, v: u32) {
        b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(b: &mut [u8], o: usize, v: u64) {
        b[o..o + 8].copy_from_slice(&v.to_le_bytes());
    }

    #[test]
    fn serial_cleanup() {
        assert_eq!(clean_serial("            ZA20VEG8"), "ZA20VEG8");
        assert_eq!(clean_serial("E823_8FA6_D2AA."), "E823_8FA6_D2AA");
        assert_eq!(clean_serial("00000000NT17GY3E    "), "00000000NT17GY3E");
    }

    #[test]
    fn drive_numbers_round_trip() {
        assert_eq!(disk_number(&disk_id(7)), Some(7));
        assert_eq!(disk_number("sda"), None);
    }

    #[test]
    fn gpt_layout_parses() {
        let mut b = vec![0u8; 48 + 144 * 3];
        put32(&mut b, 0, 1); // GPT
        put32(&mut b, 4, 3);
        // entry 0: EFI system, number 1
        let efi = [
            0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
            0xC9, 0x3B,
        ];
        let e = 48;
        put32(&mut b, e, 1);
        put64(&mut b, e + 8, 1 << 20);
        put64(&mut b, e + 16, 100 << 20);
        put32(&mut b, e + 24, 1);
        b[e + 32..e + 48].copy_from_slice(&efi);
        for (i, c) in "EFI".encode_utf16().enumerate() {
            b[e + 72 + 2 * i..e + 74 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        // entry 1: unused slot (number 0) is skipped
        // entry 2: second partition at a lower offset sorts first
        let e2 = 48 + 288;
        put32(&mut b, e2, 1);
        put64(&mut b, e2 + 8, 1 << 10);
        put64(&mut b, e2 + 16, 4096);
        put32(&mut b, e2 + 24, 2);
        let p = parse_drive_layout(3, &b);
        assert_eq!(p.style, PartitionStyle::Gpt);
        assert_eq!(p.partitions.len(), 2);
        assert_eq!(p.partitions[0].number, 2);
        let esp = &p.partitions[1];
        assert_eq!(esp.id, "PhysicalDrive3:Partition1");
        assert_eq!(esp.type_name.as_deref(), Some("EFI System"));
        assert_eq!(esp.type_id.as_deref(), Some("C12A7328-F81F-11D2-BA4B-00A0C93EC93B"));
        assert_eq!(esp.name.as_deref(), Some("EFI"));
        assert_eq!(esp.size_bytes, 100 << 20);
    }

    #[test]
    fn volume_extents_parse() {
        let mut b = vec![0u8; 8 + 48];
        put32(&mut b, 0, 2);
        put32(&mut b, 8, 4);
        put64(&mut b, 16, 1 << 20);
        put64(&mut b, 24, 1 << 30);
        put32(&mut b, 32, 5);
        put64(&mut b, 40, 2 << 20);
        put64(&mut b, 48, 1 << 29);
        assert_eq!(
            parse_volume_extents(&b),
            vec![(4, 1 << 20, 1 << 30), (5, 2 << 20, 1 << 29)]
        );
    }

    #[test]
    fn device_descriptor_strings() {
        let mut b = vec![0u8; 128];
        b[10] = 1;
        put32(&mut b, 12, 40);
        put32(&mut b, 16, 50);
        put32(&mut b, 20, 70);
        put32(&mut b, 24, 80);
        put32(&mut b, 28, 0x11);
        b[40..44].copy_from_slice(b"ATA\0");
        b[50..56].copy_from_slice(b"WD SN\0");
        b[70..74].copy_from_slice(b"1.0\0");
        b[80..84].copy_from_slice(b"S1.\0");
        let d = parse_device_descriptor(&b);
        assert_eq!((d.vendor.as_str(), d.product.as_str()), ("ATA", "WD SN"));
        assert_eq!(d.revision, "1.0");
        assert_eq!(d.serial, "S1.");
        assert!(d.removable);
        assert_eq!(bus_from_type(d.bus_type), Bus::Nvme);
    }

    #[test]
    fn json_list_accepts_object_array_and_empty() {
        let one: Vec<CimDisk> = json_list(r#"{"Number":3,"IsSystem":true}"#);
        assert_eq!(one.len(), 1);
        assert!(one[0].is_system);
        let many: Vec<CimDisk> = json_list(r#"[{"Number":1},{"Number":2}]"#);
        assert_eq!(many.len(), 2);
        assert!(json_list::<CimDisk>("").is_empty());
    }

    #[test]
    fn fs_names() {
        assert_eq!(fs_kind("NTFS"), Some(FsKind::Ntfs));
        assert_eq!(fs_kind("exFAT"), Some(FsKind::Exfat));
        assert_eq!(fs_kind("FAT"), Some(FsKind::Fat16));
        assert_eq!(fs_kind(""), None);
        assert_eq!(fs_kind("UDF"), Some(FsKind::Other("UDF".into())));
    }

    fn esp_disk(n: u32, part_type: Option<&str>) -> Disk {
        Disk {
            id: disk_id(n),
            device_path: format!(r"\\.\PhysicalDrive{n}"),
            model: "M".into(),
            serial: format!("SER{n}"),
            firmware: None,
            bus: crate::model::Bus::Nvme,
            media: crate::model::MediaKind::Ssd,
            size_bytes: 1 << 40,
            logical_sector_size: 512,
            physical_sector_size: 512,
            partition_style: PartitionStyle::Gpt,
            is_system: false,
            is_boot: false,
            removable: false,
            partitions: part_type
                .map(|t| crate::model::Partition {
                    id: format!("{}:Partition1", disk_id(n)),
                    number: 1,
                    device_path: None,
                    offset_bytes: 1 << 20,
                    size_bytes: 100 << 20,
                    type_id: Some(t.into()),
                    type_name: None,
                    name: None,
                    volume_id: None,
                })
                .into_iter()
                .collect(),
            stable_id: None,
            content: crate::model::DiskContent::Read,
        }
    }

    /// Finding: with CIM down and no bcdedit, the disk the firmware boots from must still be
    /// protected. The recorded system partition names it; failing that, every ESP disk is boot.
    #[test]
    fn esp_disks_are_boot_without_cim_or_bcdedit() {
        let fresh = || {
            vec![
                esp_disk(0, None),
                esp_disk(1, Some("c12a7328-f81f-11d2-ba4b-00a0c93ec93b")),
                esp_disk(2, Some("0xEF")),
                esp_disk(3, Some("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7")),
            ]
        };
        let boot = |d: &[Disk]| d.iter().filter(|d| d.is_boot).map(|d| d.id.clone()).collect::<Vec<_>>();
        let mut d = fresh();
        apply_boot_partition(&mut d, None);
        assert_eq!(boot(&d), [disk_id(1), disk_id(2)]);
        let mut d = fresh();
        apply_boot_partition(&mut d, Some(&[]));
        assert_eq!(boot(&d), [disk_id(1), disk_id(2)]);
        let mut d = fresh();
        apply_boot_partition(&mut d, Some(&[disk_id(1)]));
        assert_eq!(boot(&d), [disk_id(1)]);
        assert!(ESP_GUID.eq_ignore_ascii_case("c12a7328-f81f-11d2-ba4b-00a0c93ec93b"));
    }
}
