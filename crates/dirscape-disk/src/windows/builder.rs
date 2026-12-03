//! Operation to command mapping: Windows Storage cmdlets run through
//! `powershell.exe -NoProfile -NonInteractive -Command <script>`.
//!
//! Every script starts by re-reading each target disk by number and refusing to continue unless
//! its serial (or unique id) and exact size are the ones the plan was built for, so a disk that
//! was renumbered between plan and run fails instead of being changed. Partition scripts also
//! check the partition's offset and size. Scripts are one line, use only single quotes and
//! produce no random text, so the same operation on the same layout gives the same command.

use super::ffi::ps_quote;
use super::inventory::disk_number;
use super::raid::{device_unique_id, split_set_id};
use crate::error::{DiskError, Result};
use crate::model::{
    Disk, FsKind, Layout, MediaKind, Partition, PartitionStyle, RaidKind, RaidLevel, Volume,
};
use crate::plan::{FormatTarget, Operation};
use crate::runner::CommandSpec;

const PRELUDE: &str = "$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'; \
                       [Console]::OutputEncoding = [Text.Encoding]::UTF8; ";

/// FAT32 volumes above this size cannot be created by the Windows format tools.
const FAT32_MAX: u64 = 32 << 30;
const MIB: u64 = 1 << 20;

fn ps(script: impl AsRef<str>) -> CommandSpec {
    CommandSpec::new(
        "powershell.exe",
        [
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            format!("{PRELUDE}{}", script.as_ref()),
        ],
    )
}

fn invalid<T>(msg: impl Into<String>) -> Result<T> {
    Err(DiskError::Invalid(msg.into()))
}

fn q(s: &str) -> Result<String> {
    ps_quote(s).ok_or_else(|| DiskError::Invalid("text contains a control character".into()))
}

fn number_of(disk: &Disk) -> Result<u32> {
    disk_number(&disk.id).ok_or_else(|| {
        DiskError::Invalid(format!("{} is not a Windows physical drive id", disk.id))
    })
}

fn find_disk<'a>(layout: &'a Layout, id: &str) -> Result<&'a Disk> {
    layout
        .disk(id)
        .ok_or_else(|| DiskError::NotFound(format!("disk {id}")))
}

/// Statement that stops the script unless disk `n` is still the planned disk.
fn disk_guard(disk: &Disk) -> Result<String> {
    let n = number_of(disk)?;
    let serial = disk.serial.trim();
    if serial.is_empty() {
        return invalid(format!("disk {} has no serial number to check against", disk.id));
    }
    Ok(format!(
        "$d{n} = Get-Disk -Number {n}; \
         if ((@(('' + $d{n}.SerialNumber).Trim().TrimEnd('.').Trim(), $d{n}.UniqueId) -notcontains {}) \
         -or $d{n}.Size -ne {}) {{ throw 'disk {n} is not the disk that was planned (serial or size differs)' }}; ",
        q(serial)?,
        disk.size_bytes
    ))
}

/// Statement that stops the script unless partition `p` of disk `n` is where the plan saw it.
fn partition_guard(disk_no: u32, p: &Partition) -> String {
    let m = p.number;
    format!(
        "$p{m} = Get-Partition -DiskNumber {disk_no} -PartitionNumber {m}; \
         if ($p{m}.Offset -ne {} -or $p{m}.Size -ne {}) {{ throw 'partition {m} on disk {disk_no} has moved or changed size' }}; ",
        p.offset_bytes, p.size_bytes
    )
}

fn guards_for(layout: &Layout, ids: &[String]) -> Result<String> {
    let mut out = String::new();
    for id in ids {
        out.push_str(&disk_guard(find_disk(layout, id)?)?);
    }
    Ok(out)
}

/// The partition (and its disk) holding `volume`.
fn partition_of_volume<'a>(layout: &'a Layout, volume: &Volume) -> Option<(&'a Disk, &'a Partition)> {
    layout.disks.iter().find_map(|d| {
        d.partitions
            .iter()
            .find(|p| p.volume_id.as_deref() == Some(volume.id.as_str()))
            .map(|p| (d, p))
    })
}

fn find_volume<'a>(layout: &'a Layout, id: &str) -> Result<&'a Volume> {
    layout
        .volume(id)
        .ok_or_else(|| DiskError::NotFound(format!("volume {id}")))
}

fn fs_name(fs: &FsKind) -> Result<&'static str> {
    match fs {
        FsKind::Ntfs => Ok("NTFS"),
        FsKind::Refs => Ok("ReFS"),
        FsKind::Exfat => Ok("exFAT"),
        FsKind::Fat32 => Ok("FAT32"),
        other => Err(DiskError::Unsupported(format!(
            "Windows cannot create {other} file systems (NTFS, ReFS, exFAT and FAT32 only)"
        ))),
    }
}

fn check_label(label: &str, fs: Option<&FsKind>) -> Result<()> {
    if label.chars().any(|c| c.is_control() || c == '"') {
        return invalid("a label cannot contain control characters or double quotes");
    }
    let (max, fat) = match fs {
        Some(FsKind::Fat32 | FsKind::Fat16) => (11, true),
        Some(FsKind::Exfat) => (15, true),
        _ => (32, false),
    };
    if label.chars().count() > max {
        return invalid(format!("a label for this file system holds at most {max} characters"));
    }
    if fat && label.chars().any(|c| "*?/\\|,;:+=[]<>".contains(c)) {
        return invalid("a FAT or exFAT label cannot contain any of * ? / \\ | , ; : + = [ ] < >");
    }
    Ok(())
}

/// Largest run of unallocated bytes between partitions, keeping 1 MiB at each end.
fn largest_free(disk: &Disk) -> u64 {
    let mut parts: Vec<(u64, u64)> = disk
        .partitions
        .iter()
        .map(|p| (p.offset_bytes, p.offset_bytes + p.size_bytes))
        .collect();
    parts.sort_unstable();
    let end = disk.size_bytes.saturating_sub(MIB);
    let mut cursor = MIB;
    let mut best = 0;
    for (s, e) in parts {
        best = best.max(s.saturating_sub(cursor));
        cursor = cursor.max(e);
    }
    best.max(end.saturating_sub(cursor))
}

pub(crate) fn build(op: &Operation, layout: &Layout) -> Result<Vec<CommandSpec>> {
    match op {
        Operation::CreatePartition {
            disk,
            size_bytes,
            fs,
            label,
        } => create_partition(layout, disk, *size_bytes, fs.as_ref(), label.as_deref()),
        Operation::DeletePartition { partition } => {
            let (d, p) = layout
                .find_partition(partition)
                .ok_or_else(|| DiskError::NotFound(format!("partition {partition}")))?;
            let n = number_of(d)?;
            Ok(vec![ps(format!(
                "{}{}Remove-Partition -DiskNumber {n} -PartitionNumber {} -Confirm:$false",
                disk_guard(d)?,
                partition_guard(n, p),
                p.number
            ))])
        }
        Operation::ResizePartition {
            partition,
            new_size_bytes,
        } => {
            let (d, p) = layout
                .find_partition(partition)
                .ok_or_else(|| DiskError::NotFound(format!("partition {partition}")))?;
            let n = number_of(d)?;
            let m = p.number;
            Ok(vec![ps(format!(
                "{}{}$s = Get-PartitionSupportedSize -DiskNumber {n} -PartitionNumber {m}; \
                 if ({new_size_bytes} -lt $s.SizeMin -or {new_size_bytes} -gt $s.SizeMax) {{ \
                 throw 'the new size is outside the range Windows supports for this partition' }}; \
                 Resize-Partition -DiskNumber {n} -PartitionNumber {m} -Size {new_size_bytes}",
                disk_guard(d)?,
                partition_guard(n, p),
            ))])
        }
        Operation::Format {
            target,
            fs,
            label,
            quick,
        } => format_op(layout, target, fs, label, *quick),
        Operation::SetLabel { volume, label } => {
            let v = find_volume(layout, volume)?;
            check_label(label, v.fs.as_ref())?;
            let guards = guards_for(layout, &v.backing_disks)?;
            let which = match v.drive_letter {
                Some(l) => format!("-DriveLetter {l}"),
                None => format!("-Path {}", q(&v.id)?),
            };
            Ok(vec![ps(format!(
                "{guards}Set-Volume {which} -NewFileSystemLabel {}",
                q(label)?
            ))])
        }
        Operation::Mount {
            volume,
            mount_point,
        } => mount(layout, volume, mount_point.as_deref()),
        Operation::Unmount { volume } => {
            let v = find_volume(layout, volume)?;
            let (d, p) = partition_of_volume(layout, v).ok_or_else(|| {
                DiskError::Unsupported(format!("volume {} has no partition to unmount", v.id))
            })?;
            if v.mount_points.is_empty() {
                return invalid(format!("volume {} is not mounted", v.display_name()));
            }
            let n = number_of(d)?;
            let mut s = format!("{}{}", disk_guard(d)?, partition_guard(n, p));
            for (i, m) in v.mount_points.iter().enumerate() {
                if i > 0 {
                    s.push_str("; ");
                }
                s.push_str(&format!(
                    "Remove-PartitionAccessPath -DiskNumber {n} -PartitionNumber {} -AccessPath {}",
                    p.number,
                    q(m)?
                ));
            }
            Ok(vec![ps(s)])
        }
        Operation::AssignDriveLetter { volume, letter } => {
            let v = find_volume(layout, volume)?;
            let l = letter.to_ascii_uppercase();
            if !l.is_ascii_uppercase() {
                return invalid("a drive letter is A to Z");
            }
            if v.drive_letter == Some(l) {
                return invalid(format!("{} already has drive letter {l}:", v.display_name()));
            }
            if let Some(other) = layout
                .volumes
                .iter()
                .find(|o| o.id != v.id && o.drive_letter == Some(l))
            {
                return invalid(format!("drive letter {l}: is in use by volume {}", other.id));
            }
            let (d, p) = partition_of_volume(layout, v).ok_or_else(|| {
                DiskError::Unsupported(format!("volume {} has no partition", v.id))
            })?;
            let n = number_of(d)?;
            let action = if v.drive_letter.is_some() {
                format!(
                    "Set-Partition -DiskNumber {n} -PartitionNumber {} -NewDriveLetter {l}",
                    p.number
                )
            } else {
                format!(
                    "Add-PartitionAccessPath -DiskNumber {n} -PartitionNumber {} -AccessPath '{l}:'",
                    p.number
                )
            };
            Ok(vec![ps(format!(
                "{}{}{action}",
                disk_guard(d)?,
                partition_guard(n, p)
            ))])
        }
        Operation::ConvertPartitionStyle { disk, to } => {
            let d = find_disk(layout, disk)?;
            let n = number_of(d)?;
            let style = match to {
                PartitionStyle::Gpt => "GPT",
                PartitionStyle::Mbr => "MBR",
                other => {
                    return Err(DiskError::Unsupported(format!(
                        "Windows converts between GPT and MBR only, not to {other:?}"
                    )));
                }
            };
            if d.partition_style == *to {
                return invalid(format!("disk {} already uses {style}", d.id));
            }
            Ok(vec![ps(format!(
                "{}if ($d{n}.PartitionStyle -eq 'RAW') {{ Initialize-Disk -Number {n} -PartitionStyle {style} }} \
                 else {{ Set-Disk -Number {n} -PartitionStyle {style} }}",
                disk_guard(d)?
            ))])
        }
        Operation::RaidCreate {
            kind,
            level,
            name,
            members,
        } => raid_create(layout, kind, level, name, members),
        Operation::RaidAddMember { set, disk } => raid_add(layout, set, disk),
        Operation::RaidReplaceMember {
            set,
            old_member,
            new_disk,
        } => raid_replace(layout, set, old_member, new_disk),
        Operation::RaidScrub { set } => {
            let s = storage_space(layout, set)?;
            let (_, v) = split_set_id(&s.id);
            let v = v.ok_or_else(|| {
                DiskError::Invalid(format!("pool {} has no virtual disk to repair", s.name))
            })?;
            Ok(vec![ps(format!(
                "Repair-VirtualDisk -UniqueId {} | Out-Null; \
                 Write-Output 'Repair started; follow it with Get-StorageJob.'",
                q(v)?
            ))])
        }
    }
}

fn create_partition(
    layout: &Layout,
    disk: &str,
    size: Option<u64>,
    fs: Option<&FsKind>,
    label: Option<&str>,
) -> Result<Vec<CommandSpec>> {
    let d = find_disk(layout, disk)?;
    let n = number_of(d)?;
    let free = largest_free(d);
    let actual = match size {
        Some(0) => return invalid("partition size is zero"),
        Some(s) => s,
        None => {
            if free < MIB {
                return invalid(format!("disk {} has no free space", d.id));
            }
            free
        }
    };
    let fs_label = fs.map(fs_name).transpose()?;
    if let Some(l) = label {
        if fs.is_none() && !l.is_empty() {
            return invalid("a label needs a file system to put it on");
        }
        check_label(l, fs)?;
    }
    if matches!(fs, Some(FsKind::Fat32)) && actual > FAT32_MAX {
        return invalid("Windows cannot format FAT32 volumes over 32 GiB; use exFAT or NTFS");
    }
    let mut s = disk_guard(d)?;
    if d.partition_style == PartitionStyle::Raw {
        s.push_str(&format!("Initialize-Disk -Number {n} -PartitionStyle GPT; "));
    }
    let sizing = match size {
        Some(sz) => format!("-Size {sz}"),
        None => "-UseMaximumSize".to_string(),
    };
    match fs_label {
        Some(f) => {
            let lbl = q(label.unwrap_or(""))?;
            s.push_str(&format!(
                "$np = New-Partition -DiskNumber {n} {sizing} -AssignDriveLetter; \
                 Format-Volume -Partition $np -FileSystem {f} -NewFileSystemLabel {lbl} -Confirm:$false | Out-Null"
            ));
        }
        None => s.push_str(&format!(
            "New-Partition -DiskNumber {n} {sizing} | Out-Null"
        )),
    }
    Ok(vec![ps(s)])
}

fn format_op(
    layout: &Layout,
    target: &FormatTarget,
    fs: &FsKind,
    label: &str,
    quick: bool,
) -> Result<Vec<CommandSpec>> {
    let f = fs_name(fs)?;
    check_label(label, Some(fs))?;
    let (d, p) = match target {
        FormatTarget::Partition(pid) => {
            let (d, p) = layout
                .find_partition(pid)
                .ok_or_else(|| DiskError::NotFound(format!("partition {pid}")))?;
            (d, p)
        }
        FormatTarget::Volume(vid) => {
            let v = find_volume(layout, vid)?;
            let (d, p) = partition_of_volume(layout, v).ok_or_else(|| {
                DiskError::Unsupported(format!("volume {vid} has no partition to format"))
            })?;
            (d, p)
        }
    };
    if matches!(fs, FsKind::Fat32) && p.size_bytes > FAT32_MAX {
        return invalid("Windows cannot format FAT32 volumes over 32 GiB; use exFAT or NTFS");
    }
    let n = number_of(d)?;
    let full = if quick { "" } else { " -Full" };
    Ok(vec![ps(format!(
        "{}{}Format-Volume -Partition $p{} -FileSystem {f} -NewFileSystemLabel {}{full} -Confirm:$false | Out-Null",
        disk_guard(d)?,
        partition_guard(n, p),
        p.number,
        q(label)?
    ))])
}

fn mount(layout: &Layout, volume: &str, mount_point: Option<&str>) -> Result<Vec<CommandSpec>> {
    let v = find_volume(layout, volume)?;
    let (d, p) = partition_of_volume(layout, v)
        .ok_or_else(|| DiskError::Unsupported(format!("volume {} has no partition", v.id)))?;
    let n = number_of(d)?;
    let m = p.number;
    let base = format!("{}{}", disk_guard(d)?, partition_guard(n, p));
    let script = match mount_point {
        None => format!(
            "{base}Add-PartitionAccessPath -DiskNumber {n} -PartitionNumber {m} -AssignDriveLetter"
        ),
        Some(mp) => {
            let b = mp.as_bytes();
            let letter_only = (b.len() == 2 || (b.len() == 3 && b[2] == b'\\'))
                && b[1] == b':'
                && b[0].is_ascii_alphabetic();
            if letter_only {
                let l = b[0].to_ascii_uppercase() as char;
                if layout
                    .volumes
                    .iter()
                    .any(|o| o.id != v.id && o.drive_letter == Some(l))
                {
                    return invalid(format!("drive letter {l}: is already in use"));
                }
                format!(
                    "{base}Add-PartitionAccessPath -DiskNumber {n} -PartitionNumber {m} -AccessPath '{l}:'"
                )
            } else if b.len() > 3 && b[1] == b':' && b[2] == b'\\' && b[0].is_ascii_alphabetic() {
                let folder = if mp.ends_with('\\') { mp.to_string() } else { format!("{mp}\\") };
                format!(
                    "{base}if (-not (Test-Path -LiteralPath {path} -PathType Container)) {{ \
                     throw 'the mount folder does not exist; create an empty folder on an NTFS volume first' }}; \
                     Add-PartitionAccessPath -DiskNumber {n} -PartitionNumber {m} -AccessPath {path}",
                    path = q(&folder)?
                )
            } else {
                return invalid(
                    "a mount point is a drive letter such as X: or an empty folder such as D:\\mnt\\data",
                );
            }
        }
    };
    Ok(vec![ps(script)])
}

fn storage_space<'a>(layout: &'a Layout, set: &str) -> Result<&'a crate::model::RaidSet> {
    let s = layout
        .raid_set(set)
        .ok_or_else(|| DiskError::NotFound(format!("RAID set {set}")))?;
    if s.kind != RaidKind::StorageSpaces {
        return Err(DiskError::Unsupported(
            "only Storage Spaces sets can be changed on Windows".into(),
        ));
    }
    Ok(s)
}

fn name_ok(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.chars().count() > 100 {
        return invalid("a pool name is 1 to 100 characters");
    }
    if name.chars().any(|c| c.is_control() || "*?[]\"".contains(c)) {
        return invalid("a pool name cannot contain control characters or * ? [ ] \"");
    }
    Ok(())
}

/// Statement that empties a member disk of partitions so Windows lets it join a pool.
fn clear_if_needed(d: &Disk, n: u32) -> String {
    if d.partitions.is_empty() {
        String::new()
    } else {
        format!("Clear-Disk -Number {n} -RemoveData -RemoveOEM -Confirm:$false; ")
    }
}

fn raid_create(
    layout: &Layout,
    kind: &RaidKind,
    level: &RaidLevel,
    name: &str,
    members: &[String],
) -> Result<Vec<CommandSpec>> {
    if *kind != RaidKind::StorageSpaces {
        return Err(DiskError::Unsupported(
            "Windows builds RAID with Storage Spaces only".into(),
        ));
    }
    name_ok(name)?;
    let (resiliency, min, redundancy) = match level {
        RaidLevel::Raid0 | RaidLevel::Simple | RaidLevel::Linear => ("Simple", 1, None),
        RaidLevel::Raid1 | RaidLevel::Mirror => ("Mirror", 2, None),
        RaidLevel::Raid5 | RaidLevel::Parity => ("Parity", 3, None),
        RaidLevel::Raid6 | RaidLevel::DualParity => ("Parity", 7, Some(2)),
        other => {
            return Err(DiskError::Unsupported(format!(
                "Storage Spaces has no {other:?} layout (simple, mirror, parity, dual parity)"
            )));
        }
    };
    if members.len() < min {
        return invalid(format!(
            "a {resiliency} space{} needs at least {min} disks",
            if redundancy.is_some() { " (dual parity)" } else { "" }
        ));
    }
    let mut script = String::new();
    let mut numbers = Vec::new();
    for m in members {
        let d = find_disk(layout, m)?;
        let n = number_of(d)?;
        script.push_str(&disk_guard(d)?);
        script.push_str(&clear_if_needed(d, n));
        numbers.push(n.to_string());
    }
    let list = numbers.join(",");
    let nm = q(name)?;
    let red = redundancy
        .map(|r| format!(" -PhysicalDiskRedundancy {r}"))
        .unwrap_or_default();
    script.push_str(&format!(
        "$pd = @(Get-PhysicalDisk -CanPool $true | Where-Object {{ @({list}) -contains [int]$_.DeviceId }}); \
         if ($pd.Count -ne {}) {{ throw 'a member disk cannot be added to a pool (Windows reports CanPool false)' }}; \
         New-StoragePool -FriendlyName {nm} -StorageSubSystemFriendlyName 'Windows Storage*' -PhysicalDisks $pd | Out-Null; \
         $vd = New-VirtualDisk -StoragePoolFriendlyName {nm} -FriendlyName {nm} -ResiliencySettingName {resiliency}{red} -UseMaximumSize -ProvisioningType Fixed; \
         Initialize-Disk -VirtualDisk $vd -PartitionStyle GPT -PassThru | New-Partition -UseMaximumSize -AssignDriveLetter | \
         Format-Volume -FileSystem NTFS -NewFileSystemLabel {nm} -Confirm:$false | Out-Null",
        members.len()
    ));
    Ok(vec![ps(script)])
}

fn raid_add(layout: &Layout, set: &str, disk: &str) -> Result<Vec<CommandSpec>> {
    let s = storage_space(layout, set)?;
    let (pool, _) = split_set_id(&s.id);
    let d = find_disk(layout, disk)?;
    let n = number_of(d)?;
    Ok(vec![ps(format!(
        "{}{}$pool = Get-StoragePool -UniqueId {}; \
         $pd = @(Get-PhysicalDisk -CanPool $true | Where-Object {{ [int]$_.DeviceId -eq {n} }}); \
         if ($pd.Count -ne 1) {{ throw 'the disk cannot be added to a pool (Windows reports CanPool false)' }}; \
         Add-PhysicalDisk -StoragePool $pool -PhysicalDisks $pd",
        disk_guard(d)?,
        clear_if_needed(d, n),
        q(pool)?
    ))])
}

fn raid_replace(
    layout: &Layout,
    set: &str,
    old_member: &str,
    new_disk: &str,
) -> Result<Vec<CommandSpec>> {
    let s = storage_space(layout, set)?;
    let (pool, vdisk) = split_set_id(&s.id);
    let vdisk = vdisk.ok_or_else(|| {
        DiskError::Invalid(format!("pool {} has no virtual disk to repair", s.name))
    })?;
    let old = s
        .members
        .iter()
        .find(|m| m.device == old_member)
        .ok_or_else(|| DiskError::NotFound(format!("RAID member {old_member}")))?;
    let old_id = device_unique_id(&old.device)
        .ok_or_else(|| DiskError::Invalid(format!("cannot read the id of member {old_member}")))?;
    let d = find_disk(layout, new_disk)?;
    let n = number_of(d)?;
    Ok(vec![ps(format!(
        "{}{}$pool = Get-StoragePool -UniqueId {}; \
         $pd = @(Get-PhysicalDisk -CanPool $true | Where-Object {{ [int]$_.DeviceId -eq {n} }}); \
         if ($pd.Count -ne 1) {{ throw 'the new disk cannot be added to a pool (Windows reports CanPool false)' }}; \
         $old = Get-PhysicalDisk -UniqueId {}; \
         Add-PhysicalDisk -StoragePool $pool -PhysicalDisks $pd; \
         Set-PhysicalDisk -InputObject $old -Usage Retired; \
         Repair-VirtualDisk -UniqueId {} | Out-Null; \
         Write-Output 'Repair started. When Get-StorageJob shows it finished, remove the retired disk with Remove-PhysicalDisk.'",
        disk_guard(d)?,
        clear_if_needed(d, n),
        q(pool)?,
        q(old_id)?,
        q(vdisk)?
    ))])
}

/// TRIM a volume (`Optimize-Volume -ReTrim`). The core has no operation for this because it
/// changes no data; call it through the same elevation and logging as other commands.
pub(crate) fn retrim(layout: &Layout, volume: &str) -> Result<CommandSpec> {
    let v = find_volume(layout, volume)?;
    for id in &v.backing_disks {
        if find_disk(layout, id)?.media == MediaKind::Rotational {
            return invalid(format!("{} is on a hard disk; TRIM is for SSDs", v.display_name()));
        }
    }
    let which = match v.drive_letter {
        Some(l) => format!("-DriveLetter {l}"),
        None => format!("-Path {}", q(&v.id)?),
    };
    Ok(ps(format!("Optimize-Volume {which} -ReTrim")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        Bus, DiskContent, MemberState, RaidMember, RaidSet, Volume,
    };

    fn disk(n: u32, serial: &str, size: u64, style: PartitionStyle, parts: Vec<Partition>) -> Disk {
        Disk {
            id: format!("PhysicalDrive{n}"),
            device_path: format!(r"\\.\PhysicalDrive{n}"),
            model: "Test".into(),
            serial: serial.into(),
            firmware: None,
            bus: Bus::Sata,
            media: MediaKind::Ssd,
            size_bytes: size,
            logical_sector_size: 512,
            physical_sector_size: 4096,
            partition_style: style,
            is_system: false,
            is_boot: false,
            removable: false,
            partitions: parts,
            stable_id: None,
            content: DiskContent::Read,
        }
    }

    fn part(disk: u32, number: u32, offset: u64, size: u64, vol: Option<&str>) -> Partition {
        Partition {
            id: format!("PhysicalDrive{disk}:Partition{number}"),
            number,
            device_path: None,
            offset_bytes: offset,
            size_bytes: size,
            type_id: None,
            type_name: None,
            name: None,
            volume_id: vol.map(Into::into),
        }
    }

    const VOL_D: &str = r"\\?\Volume{d-d}\";
    const VOL_E: &str = r"\\?\Volume{e-e}\";

    fn vol(id: &str, letter: Option<char>, label: &str, disk: u32, fs: FsKind) -> Volume {
        Volume {
            id: id.into(),
            device_path: None,
            fs: Some(fs),
            label: label.into(),
            mount_points: letter.map(|l| vec![format!("{l}:\\")]).unwrap_or_default(),
            drive_letter: letter,
            size_bytes: 100 << 30,
            free_bytes: Some(50 << 30),
            in_use: false,
            backing_disks: vec![format!("PhysicalDrive{disk}")],
        }
    }

    const GIB: u64 = 1 << 30;

    fn layout() -> Layout {
        Layout {
            disks: vec![
                disk(
                    3,
                    "SER3",
                    1000 * GIB,
                    PartitionStyle::Gpt,
                    vec![
                        part(3, 1, MIB, 100 * GIB, Some(VOL_D)),
                        part(3, 2, 101 * GIB, 100 * GIB, Some(VOL_E)),
                    ],
                ),
                disk(4, "SER4", 500 * GIB, PartitionStyle::Raw, vec![]),
                disk(5, "O'Brien", 500 * GIB, PartitionStyle::Gpt, vec![]),
            ],
            volumes: vec![
                vol(VOL_D, Some('D'), "Data", 3, FsKind::Ntfs),
                vol(VOL_E, None, "Old", 3, FsKind::Ntfs),
            ],
            degraded: vec![],
            raid_sets: vec![RaidSet {
                id: "{p-1}/{v-1}".into(),
                name: "Tank".into(),
                kind: RaidKind::StorageSpaces,
                level: RaidLevel::Mirror,
                size_bytes: 1,
                members: vec![RaidMember {
                    disk_id: Some("PhysicalDrive9".into()),
                    device: "Disk A [id-a]".into(),
                    state: MemberState::Faulty,
                    size_bytes: Some(1),
                }],
                degraded: true,
                rebuild_progress: None,
                scrub_progress: None,
                volume_ids: vec![],
            }],
        }
    }

    /// The script text after the fixed prelude.
    fn script(c: &[CommandSpec]) -> String {
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].program, "powershell.exe");
        assert_eq!(&c[0].args[..3], ["-NoProfile", "-NonInteractive", "-Command"]);
        assert!(c[0].stdin.is_none());
        c[0].args[3].strip_prefix(PRELUDE).expect("prelude").to_string()
    }

    fn guard3() -> String {
        "$d3 = Get-Disk -Number 3; if ((@(('' + $d3.SerialNumber).Trim().TrimEnd('.').Trim(), $d3.UniqueId) \
         -notcontains 'SER3') -or $d3.Size -ne 1073741824000) { throw 'disk 3 is not the disk that was planned \
         (serial or size differs)' }; "
            .to_string()
    }

    fn pguard(n: u32, off: u64, size: u64) -> String {
        format!(
            "$p{n} = Get-Partition -DiskNumber 3 -PartitionNumber {n}; if ($p{n}.Offset -ne {off} -or \
             $p{n}.Size -ne {size}) {{ throw 'partition {n} on disk 3 has moved or changed size' }}; "
        )
    }

    #[test]
    fn prelude_is_fixed() {
        assert!(PRELUDE.contains("ErrorActionPreference = 'Stop'"));
        assert!(!PRELUDE.contains('"'));
    }

    #[test]
    fn snapshot_create_partition() {
        let l = layout();
        // Raw disk, NTFS, fixed size: initialize, create, format.
        let s = script(
            &build(
                &Operation::CreatePartition {
                    disk: "PhysicalDrive4".into(),
                    size_bytes: Some(100 * GIB),
                    fs: Some(FsKind::Ntfs),
                    label: Some("Fresh".into()),
                },
                &l,
            )
            .unwrap(),
        );
        assert_eq!(
            s,
            "$d4 = Get-Disk -Number 4; if ((@(('' + $d4.SerialNumber).Trim().TrimEnd('.').Trim(), $d4.UniqueId) \
             -notcontains 'SER4') -or $d4.Size -ne 536870912000) { throw 'disk 4 is not the disk that was planned \
             (serial or size differs)' }; Initialize-Disk -Number 4 -PartitionStyle GPT; \
             $np = New-Partition -DiskNumber 4 -Size 107374182400 -AssignDriveLetter; \
             Format-Volume -Partition $np -FileSystem NTFS -NewFileSystemLabel 'Fresh' -Confirm:$false | Out-Null"
        );
        // Empty GPT disk, maximum size, no file system.
        let s = script(
            &build(
                &Operation::CreatePartition {
                    disk: "PhysicalDrive5".into(),
                    size_bytes: None,
                    fs: None,
                    label: None,
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.ends_with("New-Partition -DiskNumber 5 -UseMaximumSize | Out-Null"), "{s}");
        assert!(s.contains("-notcontains 'O''Brien'"), "serial quote doubled: {s}");
    }

    #[test]
    fn snapshot_delete_resize_format_label() {
        let l = layout();
        let s = script(
            &build(
                &Operation::DeletePartition {
                    partition: "PhysicalDrive3:Partition2".into(),
                },
                &l,
            )
            .unwrap(),
        );
        assert_eq!(
            s,
            format!(
                "{}{}Remove-Partition -DiskNumber 3 -PartitionNumber 2 -Confirm:$false",
                guard3(),
                pguard(2, 101 * GIB, 100 * GIB)
            )
        );
        let s = script(
            &build(
                &Operation::ResizePartition {
                    partition: "PhysicalDrive3:Partition1".into(),
                    new_size_bytes: 90 * GIB,
                },
                &l,
            )
            .unwrap(),
        );
        assert_eq!(
            s,
            format!(
                "{}{}$s = Get-PartitionSupportedSize -DiskNumber 3 -PartitionNumber 1; \
                 if (96636764160 -lt $s.SizeMin -or 96636764160 -gt $s.SizeMax) {{ throw 'the new size is outside \
                 the range Windows supports for this partition' }}; \
                 Resize-Partition -DiskNumber 3 -PartitionNumber 1 -Size 96636764160",
                guard3(),
                pguard(1, MIB, 100 * GIB)
            )
        );
        let s = script(
            &build(
                &Operation::Format {
                    target: FormatTarget::Volume(VOL_D.into()),
                    fs: FsKind::Exfat,
                    label: "Scratch".into(),
                    quick: false,
                },
                &l,
            )
            .unwrap(),
        );
        assert_eq!(
            s,
            format!(
                "{}{}Format-Volume -Partition $p1 -FileSystem exFAT -NewFileSystemLabel 'Scratch' -Full -Confirm:$false | Out-Null",
                guard3(),
                pguard(1, MIB, 100 * GIB)
            )
        );
        let s = script(
            &build(
                &Operation::Format {
                    target: FormatTarget::Partition("PhysicalDrive3:Partition2".into()),
                    fs: FsKind::Refs,
                    label: "".into(),
                    quick: true,
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.ends_with("Format-Volume -Partition $p2 -FileSystem ReFS -NewFileSystemLabel '' -Confirm:$false | Out-Null"), "{s}");
        let s = script(
            &build(
                &Operation::SetLabel {
                    volume: VOL_D.into(),
                    label: "Photos 'A'".into(),
                },
                &l,
            )
            .unwrap(),
        );
        assert_eq!(s, format!("{}Set-Volume -DriveLetter D -NewFileSystemLabel 'Photos ''A'''", guard3()));
        let s = script(
            &build(
                &Operation::SetLabel {
                    volume: VOL_E.into(),
                    label: "New".into(),
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.ends_with(r"Set-Volume -Path '\\?\Volume{e-e}\' -NewFileSystemLabel 'New'"), "{s}");
    }

    #[test]
    fn snapshot_mount_unmount_letter_convert() {
        let l = layout();
        let s = script(
            &build(
                &Operation::Mount {
                    volume: VOL_E.into(),
                    mount_point: None,
                },
                &l,
            )
            .unwrap(),
        );
        assert_eq!(
            s,
            format!(
                "{}{}Add-PartitionAccessPath -DiskNumber 3 -PartitionNumber 2 -AssignDriveLetter",
                guard3(),
                pguard(2, 101 * GIB, 100 * GIB)
            )
        );
        let s = script(
            &build(
                &Operation::Mount {
                    volume: VOL_E.into(),
                    mount_point: Some("x:\\".into()),
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.ends_with("Add-PartitionAccessPath -DiskNumber 3 -PartitionNumber 2 -AccessPath 'X:'"), "{s}");
        let s = script(
            &build(
                &Operation::Mount {
                    volume: VOL_E.into(),
                    mount_point: Some(r"D:\mnt\old".into()),
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.contains(r"Test-Path -LiteralPath 'D:\mnt\old\' -PathType Container"), "{s}");
        assert!(s.ends_with(r"-AccessPath 'D:\mnt\old\'"), "{s}");
        let s = script(&build(&Operation::Unmount { volume: VOL_D.into() }, &l).unwrap());
        assert_eq!(
            s,
            format!(
                "{}{}Remove-PartitionAccessPath -DiskNumber 3 -PartitionNumber 1 -AccessPath 'D:\\'",
                guard3(),
                pguard(1, MIB, 100 * GIB)
            )
        );
        let s = script(
            &build(
                &Operation::AssignDriveLetter {
                    volume: VOL_D.into(),
                    letter: 'q',
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.ends_with("Set-Partition -DiskNumber 3 -PartitionNumber 1 -NewDriveLetter Q"), "{s}");
        let s = script(
            &build(
                &Operation::AssignDriveLetter {
                    volume: VOL_E.into(),
                    letter: 'M',
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.ends_with("Add-PartitionAccessPath -DiskNumber 3 -PartitionNumber 2 -AccessPath 'M:'"), "{s}");
        let s = script(
            &build(
                &Operation::ConvertPartitionStyle {
                    disk: "PhysicalDrive5".into(),
                    to: PartitionStyle::Mbr,
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.ends_with(
            "if ($d5.PartitionStyle -eq 'RAW') { Initialize-Disk -Number 5 -PartitionStyle MBR } \
             else { Set-Disk -Number 5 -PartitionStyle MBR }"
        ), "{s}");
    }

    #[test]
    fn snapshot_raid() {
        let l = layout();
        let s = script(
            &build(
                &Operation::RaidCreate {
                    kind: RaidKind::StorageSpaces,
                    level: RaidLevel::Raid1,
                    name: "Vault".into(),
                    members: vec!["PhysicalDrive4".into(), "PhysicalDrive5".into()],
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.contains("$pd = @(Get-PhysicalDisk -CanPool $true | Where-Object { @(4,5) -contains [int]$_.DeviceId }); if ($pd.Count -ne 2)"), "{s}");
        assert!(s.contains("New-StoragePool -FriendlyName 'Vault' -StorageSubSystemFriendlyName 'Windows Storage*' -PhysicalDisks $pd | Out-Null;"), "{s}");
        assert!(s.contains("-ResiliencySettingName Mirror -UseMaximumSize -ProvisioningType Fixed;"), "{s}");
        assert!(!s.contains("Clear-Disk"), "empty disks are not cleared: {s}");
        // A member with partitions is wiped first, and it is in the plan text.
        let s = script(
            &build(
                &Operation::RaidAddMember {
                    set: "{p-1}/{v-1}".into(),
                    disk: "PhysicalDrive3".into(),
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.contains("Clear-Disk -Number 3 -RemoveData -RemoveOEM -Confirm:$false; $pool = Get-StoragePool -UniqueId '{p-1}';"), "{s}");
        assert!(s.ends_with("Add-PhysicalDisk -StoragePool $pool -PhysicalDisks $pd"), "{s}");
        let s = script(
            &build(
                &Operation::RaidReplaceMember {
                    set: "{p-1}/{v-1}".into(),
                    old_member: "Disk A [id-a]".into(),
                    new_disk: "PhysicalDrive4".into(),
                },
                &l,
            )
            .unwrap(),
        );
        assert!(s.contains("$old = Get-PhysicalDisk -UniqueId 'id-a'; Add-PhysicalDisk -StoragePool $pool -PhysicalDisks $pd; Set-PhysicalDisk -InputObject $old -Usage Retired; Repair-VirtualDisk -UniqueId '{v-1}' | Out-Null;"), "{s}");
        let s = script(&build(&Operation::RaidScrub { set: "{p-1}/{v-1}".into() }, &l).unwrap());
        assert!(s.starts_with("Repair-VirtualDisk -UniqueId '{v-1}' | Out-Null;"), "{s}");
    }

    #[test]
    fn retrim_command() {
        let l = layout();
        let c = retrim(&l, VOL_D).unwrap();
        assert_eq!(c.args[3].strip_prefix(PRELUDE).unwrap(), "Optimize-Volume -DriveLetter D -ReTrim");
        let mut hdd = layout();
        hdd.disks[0].media = MediaKind::Rotational;
        assert!(matches!(retrim(&hdd, VOL_D), Err(DiskError::Invalid(_))));
    }

    #[test]
    fn determinism() {
        let l = layout();
        let op = Operation::DeletePartition {
            partition: "PhysicalDrive3:Partition1".into(),
        };
        assert_eq!(build(&op, &l).unwrap(), build(&op, &l).unwrap());
    }

    #[test]
    fn rejects_bad_requests() {
        let l = layout();
        let bad = |op: Operation| build(&op, &l).unwrap_err();
        // Control characters and double quotes in labels.
        assert!(matches!(
            bad(Operation::SetLabel { volume: VOL_D.into(), label: "a\nb".into() }),
            DiskError::Invalid(_)
        ));
        assert!(matches!(
            bad(Operation::SetLabel { volume: VOL_D.into(), label: "a\"b".into() }),
            DiskError::Invalid(_)
        ));
        // Label too long for exFAT, FAT characters.
        assert!(matches!(
            bad(Operation::Format {
                target: FormatTarget::Volume(VOL_D.into()),
                fs: FsKind::Exfat,
                label: "0123456789abcdef".into(),
                quick: true
            }),
            DiskError::Invalid(_)
        ));
        assert!(matches!(
            bad(Operation::Format {
                target: FormatTarget::Volume(VOL_D.into()),
                fs: FsKind::Fat32,
                label: "A:B".into(),
                quick: true
            }),
            DiskError::Invalid(_)
        ));
        // FAT32 over 32 GiB, and file systems Windows cannot make.
        assert!(matches!(
            bad(Operation::Format {
                target: FormatTarget::Volume(VOL_D.into()),
                fs: FsKind::Fat32,
                label: "X".into(),
                quick: true
            }),
            DiskError::Invalid(_)
        ));
        assert!(matches!(
            bad(Operation::Format {
                target: FormatTarget::Volume(VOL_D.into()),
                fs: FsKind::Ext4,
                label: "X".into(),
                quick: true
            }),
            DiskError::Unsupported(_)
        ));
        // Letter already used; MBR conversion to the style it already has; mount point shape.
        assert!(matches!(
            bad(Operation::AssignDriveLetter { volume: VOL_E.into(), letter: 'D' }),
            DiskError::Invalid(_)
        ));
        assert!(matches!(
            bad(Operation::ConvertPartitionStyle { disk: "PhysicalDrive3".into(), to: PartitionStyle::Gpt }),
            DiskError::Invalid(_)
        ));
        assert!(matches!(
            bad(Operation::ConvertPartitionStyle { disk: "PhysicalDrive3".into(), to: PartitionStyle::Apm }),
            DiskError::Unsupported(_)
        ));
        assert!(matches!(
            bad(Operation::Mount { volume: VOL_E.into(), mount_point: Some("/mnt".into()) }),
            DiskError::Invalid(_)
        ));
        // Unmounted volume cannot be unmounted.
        assert!(matches!(
            bad(Operation::Unmount { volume: VOL_E.into() }),
            DiskError::Invalid(_)
        ));
        // RAID: wrong kind, too few members, bad names.
        assert!(matches!(
            bad(Operation::RaidCreate { kind: RaidKind::Mdadm, level: RaidLevel::Raid1, name: "x".into(), members: vec!["PhysicalDrive4".into()] }),
            DiskError::Unsupported(_)
        ));
        assert!(matches!(
            bad(Operation::RaidCreate { kind: RaidKind::StorageSpaces, level: RaidLevel::Raid1, name: "x".into(), members: vec!["PhysicalDrive4".into()] }),
            DiskError::Invalid(_)
        ));
        assert!(matches!(
            bad(Operation::RaidCreate { kind: RaidKind::StorageSpaces, level: RaidLevel::Simple, name: "a*".into(), members: vec!["PhysicalDrive4".into()] }),
            DiskError::Invalid(_)
        ));
        // A disk with no serial cannot be guarded.
        let mut noserial = layout();
        noserial.disks[1].serial = " ".into();
        assert!(matches!(
            build(&Operation::ConvertPartitionStyle { disk: "PhysicalDrive4".into(), to: PartitionStyle::Gpt }, &noserial),
            Err(DiskError::Invalid(_))
        ));
        // Largest free space.
        assert_eq!(largest_free(&l.disks[1]), 500 * GIB - 2 * MIB);
        assert_eq!(largest_free(&l.disks[0]), 1000 * GIB - MIB - 201 * GIB);
        let _ = Bus::Sata;
    }

    /// Finding: identity must be re-checked inside the elevated run, immediately before the
    /// first change. Every write script opens with the disk's number + serial (or UniqueId) +
    /// size check, before any cmdlet that changes a disk.
    #[test]
    fn every_write_starts_with_an_identity_guard() {
        let l = layout();
        let ops = [
            (4, Operation::CreatePartition { disk: "PhysicalDrive4".into(), size_bytes: None, fs: None, label: None }),
            (3, Operation::DeletePartition { partition: "PhysicalDrive3:Partition2".into() }),
            (3, Operation::ResizePartition { partition: "PhysicalDrive3:Partition2".into(), new_size_bytes: 50 * GIB }),
            (3, Operation::Format { target: FormatTarget::Volume(VOL_E.into()), fs: FsKind::Exfat, label: "X".into(), quick: true }),
            (3, Operation::SetLabel { volume: VOL_D.into(), label: "New".into() }),
            (5, Operation::ConvertPartitionStyle { disk: "PhysicalDrive5".into(), to: PartitionStyle::Mbr }),
        ];
        for (n, op) in ops {
            let s = script(&build(&op, &l).unwrap_or_else(|e| panic!("{op:?}: {e}")));
            let guard = format!("$d{n} = Get-Disk -Number {n}; if ((@(('' + $d{n}.SerialNumber)");
            assert!(s.starts_with(&guard), "{op:?} does not open with the identity guard:
{s}");
            assert!(s.contains("throw 'disk "), "{s}");
        }
        let _ = DiskContent::Read;
    }
}
