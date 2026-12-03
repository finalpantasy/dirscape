//! Linux command builder: turns an [`Operation`] into `sfdisk`, `mkfs.*`, `mount`, `mdadm`,
//! `lvm`, `btrfs` and `zpool` invocations.
//!
//! Rules this module follows so plans stay honest:
//!
//! - Commands are a pure function of the operation and the layout (no clock, no randomness), so
//!   the safety engine can rebuild them at execute time and compare.
//! - Every device argument is an absolute path taken from the layout, never user text. User text
//!   (labels, names, mount points) is validated and never starts with `-`.
//! - Where a command can be made to refuse instead of overwrite, it is: `mkfs.ext4` without `-F`
//!   on a freshly created partition, `mdadm --create` only after `wipefs` of the members the plan
//!   listed.
//! - Destructive operations on a disk or partition that is still held by something the core
//!   cannot see as "mounted" (an md array, an LVM PV, active swap) are refused here.
//! - Every operation that writes starts with an identity guard per target disk ([`GUARD_SCRIPT`]),
//!   run through the same elevation as the commands after it and immediately before them: it
//!   checks that the kernel name still belongs to the planned disk (same size, and the
//!   `/dev/disk/by-id` link the plan named, or a loop device's backing file) and stops the run
//!   otherwise. A disk swapped while the password prompt was up is never written.
//! - Physical disks are addressed by their `/dev/disk/by-id/...` path (and `...-partN` for
//!   existing partitions), which names the hardware, not the slot the kernel gave it this boot.

use crate::error::{DiskError, Result};
use crate::model::{
    Bus, Disk, FsKind, Layout, PartitionStyle, RaidKind, RaidLevel, RaidSet, Volume,
};
use crate::plan::{FormatTarget, Operation};
use crate::runner::CommandSpec;
use crate::traits::CommandBuilder;

const MIB: u64 = 1024 * 1024;
/// Linux "Microsoft basic data" GPT type, used for FAT, exFAT and NTFS.
const GPT_BASIC_DATA: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
/// Where `Mount` puts a volume when the caller gives no mount point.
pub const DEFAULT_MOUNT_ROOT: &str = "/mnt/dirscape";

/// The elevated identity guard, run as `sh -c GUARD_SCRIPT dirscape-guard <dev> <size bytes>
/// <by-id|loop> <expected>`. Arguments are positional, never spliced into the script.
pub const GUARD_SCRIPT: &str = r#"set -u
fail() { echo "dirscape: $1 is not the disk that was planned ($2); nothing was changed" >&2; exit 97; }
dev=$1 size=$2 kind=$3 want=$4
n=${dev##*/}
b=/sys/class/block/$n
[ -r "$b/size" ] || fail "$dev" "it is gone"
s=$(cat "$b/size") || fail "$dev" "its size cannot be read"
[ "$((s * 512))" = "$size" ] || fail "$dev" "its size differs"
case $kind in
by-id) [ -e "$want" ] && [ "$(readlink -f -- "$want")" = "$(readlink -f -- "$dev")" ] || fail "$dev" "$want points elsewhere" ;;
loop) [ "$(cat "$b/loop/backing_file" 2>/dev/null)" = "$want" ] || fail "$dev" "its backing file differs" ;;
*) fail "$dev" "it has no stable identity" ;;
esac
"#;

/// The `/dev/disk/by-id/...` path of a physical disk, when the inventory found one.
fn by_id(d: &Disk) -> Option<&str> {
    d.stable_id.as_deref().filter(|s| s.contains("/disk/by-id/"))
}

/// The path commands use for a whole disk: its by-id link when it has one.
fn disk_dev(d: &Disk) -> String {
    by_id(d).map_or_else(|| d.device_path.clone(), str::to_string)
}

/// The path commands use for an existing partition: `<by-id>-partN` on a disk with a by-id
/// link, else the kernel node.
fn part_dev(d: &Disk, p: &crate::model::Partition) -> String {
    match by_id(d) {
        Some(b) => format!("{b}-part{}", p.number),
        None => p
            .device_path
            .clone()
            .unwrap_or_else(|| partition_node(&d.device_path, p.number)),
    }
}

/// The path commands use for a volume: its partition's stable path, or the volume's own node
/// (md arrays, device-mapper, whole-disk file systems).
fn vol_dev(layout: &Layout, v: &Volume) -> Result<String> {
    if let Some((d, p)) = layout.disks.iter().find_map(|d| {
        d.partitions
            .iter()
            .find(|p| p.volume_id.as_deref() == Some(v.id.as_str()))
            .map(|p| (d, p))
    }) {
        return Ok(part_dev(d, p));
    }
    if let Some(d) = layout.disk(&v.id) {
        return Ok(disk_dev(d));
    }
    dev_of_volume(v).map(str::to_string)
}

/// The identity guard for one disk.
pub fn identity_guard(d: &Disk) -> Result<CommandSpec> {
    let (kind, want) = match (&d.bus, by_id(d), d.stable_id.as_deref()) {
        (_, Some(b), _) => ("by-id", b.to_string()),
        (Bus::Virtual, None, Some(file)) if d.id.starts_with("loop") => ("loop", file.to_string()),
        _ => {
            return invalid(format!(
                "disk {} has no /dev/disk/by-id link, so it cannot be re-identified when the commands run",
                d.id
            ));
        }
    };
    if !d.device_path.starts_with("/dev/") || d.device_path.contains("..") {
        return invalid(format!("disk {} has an unexpected device path", d.id));
    }
    Ok(cmd(
        "sh",
        [
            "-c".to_string(),
            GUARD_SCRIPT.to_string(),
            "dirscape-guard".to_string(),
            d.device_path.clone(),
            d.size_bytes.to_string(),
            kind.to_string(),
            want,
        ],
    ))
}

/// Operations that write to a disk get a guard per target disk in front of their commands.
fn needs_guard(op: &Operation) -> bool {
    op.destructive() || matches!(op, Operation::SetLabel { .. })
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxCommandBuilder;

fn invalid<T>(msg: impl Into<String>) -> Result<T> {
    Err(DiskError::Invalid(msg.into()))
}

fn unsupported<T>(msg: impl Into<String>) -> Result<T> {
    Err(DiskError::Unsupported(msg.into()))
}

fn cmd<I, S>(program: &str, args: I) -> CommandSpec
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    CommandSpec::new(program, args)
}

/// `/dev/loop0` + 1 -> `/dev/loop0p1`; `/dev/sdb` + 1 -> `/dev/sdb1`.
pub fn partition_node(disk_dev: &str, number: u32) -> String {
    if disk_dev.chars().last().is_some_and(|c| c.is_ascii_digit()) {
        format!("{disk_dev}p{number}")
    } else {
        format!("{disk_dev}{number}")
    }
}

/// `fstrim` for a mounted file system (not an [`Operation`]; call it through the same runner).
pub fn fstrim_command(mount_point: &str) -> Result<CommandSpec> {
    check_abs_path(mount_point)?;
    Ok(cmd("fstrim", ["-v", mount_point]))
}

fn check_abs_path(p: &str) -> Result<()> {
    if !p.starts_with('/') {
        return invalid(format!("path {p:?} must be absolute"));
    }
    if p.chars().any(|c| c.is_control()) || p.split('/').any(|s| s == "..") {
        return invalid(format!("path {p:?} contains control characters or .."));
    }
    Ok(())
}

fn check_label(label: &str, max_bytes: usize, what: &str) -> Result<()> {
    if label.len() > max_bytes {
        return invalid(format!("{what} label {label:?} is longer than {max_bytes} bytes"));
    }
    if label.starts_with('-') || label.chars().any(|c| c.is_control()) {
        return invalid(format!("label {label:?} may not start with '-' or contain control characters"));
    }
    Ok(())
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 32
        || name.starts_with('-')
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return invalid(format!(
            "name {name:?} must be 1 to 32 letters, digits, '_' or '-' and not start with '-'"
        ));
    }
    Ok(())
}

fn disk<'a>(layout: &'a Layout, id: &str) -> Result<&'a Disk> {
    layout.disk(id).ok_or_else(|| DiskError::NotFound(format!("disk {id}")))
}

fn volume<'a>(layout: &'a Layout, id: &str) -> Result<&'a Volume> {
    layout.volume(id).ok_or_else(|| DiskError::NotFound(format!("volume {id}")))
}

fn dev_of_volume(v: &Volume) -> Result<&str> {
    v.device_path
        .as_deref()
        .ok_or_else(|| DiskError::Invalid(format!("volume {} has no device path", v.id)))
}

/// Refuse when a volume is held by an active md array, LVM, swap or open files.
fn ensure_idle(v: &Volume) -> Result<()> {
    if v.in_use && !v.is_mounted() {
        return invalid(format!(
            "volume {} is in use (member of an active RAID or LVM set, active swap, or held by another device); stop it first",
            v.display_name()
        ));
    }
    Ok(())
}

fn ensure_disk_idle(layout: &Layout, d: &Disk) -> Result<()> {
    for v in layout.volumes_on_disk(&d.id) {
        ensure_idle(v)?;
    }
    Ok(())
}

impl CommandBuilder for LinuxCommandBuilder {
    fn build(&self, op: &Operation, layout: &Layout) -> Result<Vec<CommandSpec>> {
        let commands = build_commands(op, layout)?;
        if !needs_guard(op) {
            return Ok(commands);
        }
        let targets = crate::plan::resolve(op, layout)?.targets;
        let mut out = Vec::with_capacity(targets.len() + commands.len());
        for id in &targets {
            out.push(identity_guard(disk(layout, id)?)?);
        }
        out.extend(commands);
        Ok(out)
    }
}

fn build_commands(op: &Operation, layout: &Layout) -> Result<Vec<CommandSpec>> {
    {
        match op {
            Operation::CreatePartition {
                disk: id,
                size_bytes,
                fs,
                label,
            } => create_partition(layout, id, *size_bytes, fs.as_ref(), label.as_deref()),
            Operation::DeletePartition { partition } => delete_partition(layout, partition),
            Operation::ResizePartition {
                partition,
                new_size_bytes,
            } => resize_partition(layout, partition, *new_size_bytes),
            Operation::Format {
                target,
                fs,
                label,
                quick: _,
            } => format(layout, target, fs, label),
            Operation::SetLabel { volume: id, label } => set_label(layout, id, label),
            Operation::Mount {
                volume: id,
                mount_point,
            } => mount(layout, id, mount_point.as_deref()),
            Operation::Unmount { volume: id } => unmount(layout, id),
            Operation::AssignDriveLetter { .. } => unsupported("drive letters do not exist on Linux"),
            Operation::ConvertPartitionStyle { disk: id, to } => convert_style(layout, id, *to),
            Operation::RaidCreate {
                kind,
                level,
                name,
                members,
            } => raid_create(layout, kind, level, name, members),
            Operation::RaidAddMember { set, disk: id } => raid_add(layout, set, id),
            Operation::RaidReplaceMember {
                set,
                old_member,
                new_disk,
            } => raid_replace(layout, set, old_member, new_disk),
            Operation::RaidScrub { set } => raid_scrub(layout, set),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Partitions
// ---------------------------------------------------------------------------------------------

fn gpt_type_for(fs: Option<&FsKind>) -> &'static str {
    match fs {
        Some(FsKind::Swap) => "S",
        Some(FsKind::Fat32 | FsKind::Fat16 | FsKind::Exfat | FsKind::Ntfs) => GPT_BASIC_DATA,
        _ => "L",
    }
}

fn mbr_type_for(fs: Option<&FsKind>) -> &'static str {
    match fs {
        Some(FsKind::Swap) => "82",
        Some(FsKind::Fat32) => "0c",
        Some(FsKind::Fat16) => "0e",
        Some(FsKind::Exfat | FsKind::Ntfs) => "07",
        _ => "83",
    }
}

/// Largest run of free bytes between 1 MiB aligned partitions.
fn largest_gap(d: &Disk) -> u64 {
    let lss = u64::from(d.logical_sector_size.max(512));
    let tail = if d.partition_style == PartitionStyle::Gpt || d.partition_style == PartitionStyle::Raw {
        34 * lss + MIB
    } else {
        0
    };
    let end = d.size_bytes.saturating_sub(tail);
    let mut parts: Vec<(u64, u64)> = d
        .partitions
        .iter()
        .map(|p| (p.offset_bytes, p.offset_bytes + p.size_bytes))
        .collect();
    parts.sort();
    let mut cursor = MIB;
    let mut best = 0;
    for (s, e) in parts {
        if s > cursor {
            best = best.max(s - cursor);
        }
        cursor = cursor.max(e.div_ceil(MIB) * MIB);
    }
    if end > cursor {
        best = best.max(end - cursor);
    }
    best
}

fn create_partition(
    layout: &Layout,
    id: &str,
    size: Option<u64>,
    fs: Option<&FsKind>,
    label: Option<&str>,
) -> Result<Vec<CommandSpec>> {
    let d = disk(layout, id)?;
    ensure_disk_idle(layout, d)?;
    let lss = u64::from(d.logical_sector_size.max(512));
    if let Some(l) = label
        && fs.is_none()
        && !l.is_empty()
    {
        return invalid("a label needs a file system to put it on");
    }
    let gap = match d.partition_style {
        PartitionStyle::Gpt | PartitionStyle::Mbr => largest_gap(d),
        PartitionStyle::Raw => {
            if layout.volumes_on_disk(&d.id).next().is_some() {
                return invalid("the disk holds a file system without a partition table; format or wipe it first");
            }
            largest_gap(d)
        }
        PartitionStyle::Apm | PartitionStyle::Unknown => {
            return invalid(
                "the partition table of this disk cannot be read (run as root) or is not GPT or MBR",
            );
        }
    };
    if let Some(s) = size {
        if s < MIB {
            return invalid("a partition must be at least 1 MiB");
        }
        if s > gap {
            return invalid(format!(
                "the largest free space on {} is {} bytes, less than the {s} requested",
                d.id, gap
            ));
        }
    } else if gap < MIB {
        return invalid(format!("disk {} has no free space", d.id));
    }
    let sectors = size.map(|s| s / lss);

    let new_table = d.partition_style == PartitionStyle::Raw;
    let used: Vec<u32> = d.partitions.iter().map(|p| p.number).collect();
    let number = (1u32..).find(|n| !used.contains(n)).unwrap_or(1);
    if d.partition_style == PartitionStyle::Mbr && used.len() >= 4 {
        return invalid("an MBR disk holds at most 4 primary partitions");
    }
    let ptype = if new_table || d.partition_style == PartitionStyle::Gpt {
        gpt_type_for(fs)
    } else {
        mbr_type_for(fs)
    };
    let mut line = String::new();
    if let Some(n) = sectors {
        line.push_str(&format!("size={n}, "));
    }
    line.push_str(&format!("type={ptype}\n"));

    let mut out = Vec::new();
    let dev = disk_dev(d);
    if new_table {
        out.push(
            cmd("sfdisk", ["--wipe", "always", "--wipe-partitions", "always", &dev])
                .with_stdin(format!("label: gpt\n{line}")),
        );
    } else {
        out.push(cmd("sfdisk", ["--append", "--wipe-partitions", "always", &dev]).with_stdin(line));
    }
    if let Some(fs) = fs {
        // The new partition gets the lowest unused number (sfdisk behaviour, checked in the
        // loop-device tests). No force flag: mkfs.ext4/xfs/btrfs refuse a partition that
        // already holds a file system, which is the guard if that prediction were ever wrong.
        let node = partition_node(&d.device_path, if new_table { 1 } else { number });
        out.push(mkfs(fs, &node, label.unwrap_or(""), false)?);
    }
    Ok(out)
}

fn delete_partition(layout: &Layout, partition: &str) -> Result<Vec<CommandSpec>> {
    let (d, p) = layout
        .find_partition(partition)
        .ok_or_else(|| DiskError::NotFound(format!("partition {partition}")))?;
    if let Some(v) = p.volume_id.as_deref().and_then(|id| layout.volume(id)) {
        ensure_idle(v)?;
    }
    let node = part_dev(d, p);
    Ok(vec![
        cmd("wipefs", ["--all", &node]),
        cmd("sfdisk", ["--delete", &disk_dev(d), &p.number.to_string()]),
    ])
}

fn resize_partition(layout: &Layout, partition: &str, new_size: u64) -> Result<Vec<CommandSpec>> {
    let (d, p) = layout
        .find_partition(partition)
        .ok_or_else(|| DiskError::NotFound(format!("partition {partition}")))?;
    if !matches!(d.partition_style, PartitionStyle::Gpt | PartitionStyle::Mbr) {
        return invalid("the partition table of this disk cannot be read (run as root)");
    }
    let lss = u64::from(d.logical_sector_size.max(512));
    let new = new_size & !4095;
    if new < MIB {
        return invalid("a partition must be at least 1 MiB");
    }
    if new == p.size_bytes {
        return invalid("the partition already has that size");
    }
    let vol = p.volume_id.as_deref().and_then(|id| layout.volume(id));
    if let Some(v) = vol {
        ensure_idle(v)?;
    }
    let node = part_dev(d, p);
    let grow = new > p.size_bytes;
    if grow {
        let next = d
            .partitions
            .iter()
            .filter(|o| o.offset_bytes > p.offset_bytes)
            .map(|o| o.offset_bytes)
            .min()
            .unwrap_or_else(|| {
                let tail = if d.partition_style == PartitionStyle::Gpt { 34 * lss } else { 0 };
                d.size_bytes.saturating_sub(tail)
            });
        if p.offset_bytes + new > next {
            return invalid(format!(
                "growing to {new} bytes would overlap the next partition or the end of the disk ({} bytes available)",
                next.saturating_sub(p.offset_bytes)
            ));
        }
    }
    let table = cmd("sfdisk", ["-N", &p.number.to_string(), &disk_dev(d)])
        .with_stdin(format!(", {}\n", new / lss));
    let fs = vol.and_then(|v| v.fs.clone());
    let mut out = Vec::new();
    match fs {
        None if vol.is_none() && grow => out.push(table),
        None => return invalid("the partition holds data of unknown type; it will not be shrunk"),
        Some(FsKind::Ext2 | FsKind::Ext3 | FsKind::Ext4) => {
            if grow {
                out.push(table);
                out.push(cmd("e2fsck", ["-f", "-p", &node]));
                out.push(cmd("resize2fs", [node.as_str()]));
            } else {
                out.push(cmd("e2fsck", ["-f", "-p", &node]));
                out.push(cmd("resize2fs", [node.clone(), format!("{}K", new / 1024)]));
                out.push(table);
            }
        }
        Some(other) => {
            return unsupported(format!("resizing {other} is not supported on Linux yet (ext2/3/4 only)"));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// File systems
// ---------------------------------------------------------------------------------------------

/// `mkfs` for `fs`. `force` adds the flag that overrides an existing signature.
fn mkfs(fs: &FsKind, dev: &str, label: &str, force: bool) -> Result<CommandSpec> {
    let mut args: Vec<String> = Vec::new();
    let prog = match fs {
        FsKind::Ext2 | FsKind::Ext3 | FsKind::Ext4 => {
            check_label(label, 16, "ext")?;
            if force {
                args.push("-F".into());
            }
            args.push("-q".into());
            if !label.is_empty() {
                args.extend(["-L".into(), label.into()]);
            }
            match fs {
                FsKind::Ext2 => "mkfs.ext2",
                FsKind::Ext3 => "mkfs.ext3",
                _ => "mkfs.ext4",
            }
        }
        FsKind::Xfs => {
            check_label(label, 12, "xfs")?;
            if force {
                args.push("-f".into());
            }
            if !label.is_empty() {
                args.extend(["-L".into(), label.into()]);
            }
            "mkfs.xfs"
        }
        FsKind::Btrfs => {
            check_label(label, 255, "btrfs")?;
            if force {
                args.push("-f".into());
            }
            if !label.is_empty() {
                args.extend(["-L".into(), label.into()]);
            }
            "mkfs.btrfs"
        }
        FsKind::Fat32 | FsKind::Fat16 => {
            check_label(label, 11, "FAT")?;
            if label.chars().any(|c| "*?.,;:/\\|+=<>[]\"".contains(c)) {
                return invalid(format!("FAT label {label:?} contains a character FAT does not allow"));
            }
            args.extend(["-F".into(), if *fs == FsKind::Fat32 { "32" } else { "16" }.into()]);
            if !label.is_empty() {
                args.extend(["-n".into(), label.to_ascii_uppercase()]);
            }
            "mkfs.vfat"
        }
        FsKind::Exfat => {
            check_label(label, 15, "exFAT")?;
            if !label.is_empty() {
                args.extend(["-L".into(), label.into()]);
            }
            "mkfs.exfat"
        }
        FsKind::Ntfs => {
            check_label(label, 128, "NTFS")?;
            args.push("-Q".into());
            if force {
                args.push("-F".into());
            }
            if !label.is_empty() {
                args.extend(["-L".into(), label.into()]);
            }
            "mkfs.ntfs"
        }
        FsKind::Swap => {
            check_label(label, 15, "swap")?;
            if force {
                args.push("-f".into());
            }
            if !label.is_empty() {
                args.extend(["-L".into(), label.into()]);
            }
            "mkswap"
        }
        other => return unsupported(format!("cannot create a {other} file system on Linux")),
    };
    args.push(dev.to_string());
    Ok(CommandSpec::new(prog, args))
}

fn format(layout: &Layout, target: &FormatTarget, fs: &FsKind, label: &str) -> Result<Vec<CommandSpec>> {
    let dev = match target {
        FormatTarget::Volume(id) => {
            let v = volume(layout, id)?;
            ensure_idle(v)?;
            vol_dev(layout, v)?
        }
        FormatTarget::Partition(id) => {
            let (d, p) = layout
                .find_partition(id)
                .ok_or_else(|| DiskError::NotFound(format!("partition {id}")))?;
            if let Some(v) = p.volume_id.as_deref().and_then(|v| layout.volume(v)) {
                ensure_idle(v)?;
            }
            part_dev(d, p)
        }
    };
    Ok(vec![
        cmd("wipefs", ["--all", &dev]),
        mkfs(fs, &dev, label, true)?,
    ])
}

fn set_label(layout: &Layout, id: &str, label: &str) -> Result<Vec<CommandSpec>> {
    let v = volume(layout, id)?;
    let dev = vol_dev(layout, v)?;
    let dev = dev.as_str();
    let Some(fs) = &v.fs else {
        return unsupported("the file system is unknown, so its label cannot be changed");
    };
    let mounted = v.is_mounted();
    let offline_only = || {
        if mounted {
            invalid(format!("unmount {} before changing the label of a {fs} file system", v.display_name()))
        } else {
            Ok(())
        }
    };
    Ok(vec![match fs {
        FsKind::Ext2 | FsKind::Ext3 | FsKind::Ext4 => {
            check_label(label, 16, "ext")?;
            cmd("e2label", [dev, label])
        }
        FsKind::Xfs => {
            check_label(label, 12, "xfs")?;
            if let Some(mp) = v.mount_points.first() {
                cmd("xfs_io", ["-c".to_string(), format!("label -s {label}"), mp.clone()])
            } else {
                cmd("xfs_admin", ["-L", label, dev])
            }
        }
        FsKind::Btrfs => {
            check_label(label, 255, "btrfs")?;
            let target = v.mount_points.first().map_or(dev, String::as_str);
            cmd("btrfs", ["filesystem", "label", target, label])
        }
        FsKind::Fat32 | FsKind::Fat16 => {
            offline_only()?;
            check_label(label, 11, "FAT")?;
            cmd("fatlabel", [dev, &label.to_ascii_uppercase()])
        }
        FsKind::Exfat => {
            offline_only()?;
            check_label(label, 15, "exFAT")?;
            cmd("exfatlabel", [dev, label])
        }
        FsKind::Ntfs => {
            offline_only()?;
            check_label(label, 128, "NTFS")?;
            cmd("ntfslabel", [dev, label])
        }
        FsKind::Swap => {
            offline_only()?;
            check_label(label, 15, "swap")?;
            cmd("swaplabel", ["-L", label, dev])
        }
        other => return unsupported(format!("changing the label of a {other} volume is not supported")),
    }])
}

fn sanitize_mount_name(s: &str) -> String {
    let n: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') { c } else { '_' })
        .collect();
    let n = n.trim_start_matches('.').to_string();
    if n.is_empty() { "volume".into() } else { n }
}

fn mount(layout: &Layout, id: &str, mount_point: Option<&str>) -> Result<Vec<CommandSpec>> {
    let v = volume(layout, id)?;
    let dev = dev_of_volume(v)?;
    if v.is_mounted() {
        return invalid(format!("volume {} is already mounted at {}", v.display_name(), v.mount_points.join(", ")));
    }
    match &v.fs {
        None => return invalid("the volume has no known file system"),
        Some(FsKind::Swap | FsKind::LvmPv | FsKind::MdMember) => {
            return invalid("this is not a mountable file system");
        }
        Some(FsKind::Other(n)) if n == "crypto_LUKS" => return invalid("unlock the encrypted volume first"),
        Some(_) => {}
    }
    let mp = match mount_point {
        Some(m) => m.trim_end_matches('/').to_string(),
        None => {
            let base = if v.label.is_empty() { &v.id } else { &v.label };
            format!("{DEFAULT_MOUNT_ROOT}/{}", sanitize_mount_name(base))
        }
    };
    check_abs_path(&mp)?;
    if mp.is_empty() || ["/proc", "/sys", "/dev"].iter().any(|r| mp == *r || mp.starts_with(&format!("{r}/"))) {
        return invalid(format!("refusing to mount over {mp:?}"));
    }
    if layout
        .volumes
        .iter()
        .any(|o| o.mount_points.iter().any(|m| m.trim_end_matches('/') == mp))
    {
        return invalid(format!("something is already mounted at {mp}"));
    }
    Ok(vec![cmd("mkdir", ["-p", &mp]), cmd("mount", [dev, &mp])])
}

fn unmount(layout: &Layout, id: &str) -> Result<Vec<CommandSpec>> {
    let v = volume(layout, id)?;
    if v.mount_points.is_empty() {
        return invalid(format!("volume {} is not mounted", v.display_name()));
    }
    Ok(v.mount_points
        .iter()
        .rev()
        .map(|m| cmd("umount", [m.as_str()]))
        .collect())
}

fn convert_style(layout: &Layout, id: &str, to: PartitionStyle) -> Result<Vec<CommandSpec>> {
    let d = disk(layout, id)?;
    ensure_disk_idle(layout, d)?;
    if layout.volumes_on_disk(&d.id).next().is_some() {
        return invalid("the disk holds a file system; convert only an empty disk");
    }
    if d.partition_style == to {
        return invalid(format!("the disk is already {to:?}"));
    }
    // Wipe first so no stale GPT header or backup survives a switch to MBR (and vice versa).
    let dev = disk_dev(d);
    let wipe = cmd("wipefs", ["--all", &dev]);
    let label = match to {
        PartitionStyle::Gpt => "label: gpt\n",
        PartitionStyle::Mbr => "label: dos\n",
        PartitionStyle::Raw => return Ok(vec![wipe]),
        PartitionStyle::Apm | PartitionStyle::Unknown => {
            return unsupported(format!("{to:?} partition tables cannot be created on Linux"));
        }
    };
    Ok(vec![wipe, cmd("sfdisk", ["--wipe", "always", &dev]).with_stdin(label)])
}

// ---------------------------------------------------------------------------------------------
// RAID and pools
// ---------------------------------------------------------------------------------------------

fn level_arg(level: &RaidLevel) -> Option<(&'static str, usize)> {
    Some(match level {
        RaidLevel::Raid0 => ("0", 2),
        RaidLevel::Raid1 => ("1", 2),
        RaidLevel::Raid5 => ("5", 3),
        RaidLevel::Raid6 => ("6", 4),
        RaidLevel::Raid10 => ("10", 4),
        RaidLevel::Linear => ("linear", 1),
        _ => return None,
    })
}

fn raid_create(
    layout: &Layout,
    kind: &RaidKind,
    level: &RaidLevel,
    name: &str,
    members: &[String],
) -> Result<Vec<CommandSpec>> {
    check_name(name)?;
    let mut devs = Vec::new();
    for m in members {
        let d = disk(layout, m)?;
        ensure_disk_idle(layout, d)?;
        devs.push(disk_dev(d));
    }
    let wipe: Vec<CommandSpec> = devs.iter().map(|d| cmd("wipefs", ["--all", d.as_str()])).collect();
    let mut out = wipe;
    match kind {
        RaidKind::Mdadm => {
            let Some((lvl, min)) = level_arg(level) else {
                return unsupported(format!("mdadm cannot build {level:?}"));
            };
            if members.len() < min {
                return invalid(format!("{level:?} needs at least {min} disks"));
            }
            let mut args = vec![
                "--create".to_string(),
                format!("/dev/md/{name}"),
                "--run".into(),
                format!("--level={lvl}"),
                format!("--raid-devices={}", devs.len()),
                "--metadata=1.2".into(),
                format!("--name={name}"),
            ];
            args.extend(devs);
            out.push(CommandSpec::new("mdadm", args));
        }
        RaidKind::Lvm => {
            let lv_type = match level {
                RaidLevel::Pool => None,
                RaidLevel::Linear => Some(vec![]),
                RaidLevel::Raid1 if members.len() >= 2 => Some(vec!["--type".to_string(), "raid1".into(), "-m1".into()]),
                _ => return unsupported(format!("LVM {level:?} is not supported (use Pool, Linear or Raid1)")),
            };
            let mut pv = vec!["-ff".to_string(), "-y".into()];
            pv.extend(devs.iter().cloned());
            out.push(CommandSpec::new("pvcreate", pv));
            let mut vg = vec![name.to_string()];
            vg.extend(devs);
            out.push(CommandSpec::new("vgcreate", vg));
            if let Some(extra) = lv_type {
                let mut a = vec!["-y".to_string(), "-l".into(), "100%FREE".into(), "-n".into(), "data".into()];
                a.extend(extra);
                a.push(name.to_string());
                out.push(CommandSpec::new("lvcreate", a));
            }
        }
        RaidKind::Btrfs => {
            let profile = match level {
                RaidLevel::Linear => "single",
                RaidLevel::Raid0 => "raid0",
                RaidLevel::Raid1 => "raid1",
                RaidLevel::Raid10 => "raid10",
                _ => return unsupported(format!("btrfs {level:?} is not supported here")),
            };
            let mut a = vec![
                "-f".to_string(),
                "-L".into(),
                name.into(),
                "-d".into(),
                profile.into(),
                "-m".into(),
                if profile == "single" || profile == "raid0" { profile.into() } else { "raid1".into() },
            ];
            a.extend(devs);
            out.push(CommandSpec::new("mkfs.btrfs", a));
        }
        RaidKind::Zfs => {
            let mut a = vec!["create".to_string(), "-f".into(), name.into()];
            match level {
                RaidLevel::Raid1 if members.len() >= 2 => a.push("mirror".into()),
                RaidLevel::Raid5 if members.len() >= 3 => a.push("raidz".into()),
                RaidLevel::Raid6 if members.len() >= 4 => a.push("raidz2".into()),
                RaidLevel::Raid0 | RaidLevel::Linear => {}
                _ => return unsupported(format!("ZFS {level:?} needs more disks or is not supported")),
            }
            a.extend(devs);
            out.push(CommandSpec::new("zpool", a));
        }
        other => return unsupported(format!("{other:?} does not exist on Linux")),
    }
    Ok(out)
}

fn raid_set<'a>(layout: &'a Layout, set: &str) -> Result<&'a RaidSet> {
    layout.raid_set(set).ok_or_else(|| DiskError::NotFound(format!("RAID set {set}")))
}

fn md_dev(set: &RaidSet) -> String {
    format!("/dev/{}", set.id)
}

fn raid_add(layout: &Layout, set: &str, disk_id: &str) -> Result<Vec<CommandSpec>> {
    let s = raid_set(layout, set)?;
    let d = disk(layout, disk_id)?;
    ensure_disk_idle(layout, d)?;
    let dev = disk_dev(d);
    let dev = dev.as_str();
    let wipe = cmd("wipefs", ["--all", dev]);
    Ok(match s.kind {
        RaidKind::Mdadm => vec![wipe, cmd("mdadm", [md_dev(s).as_str(), "--add", dev])],
        RaidKind::Lvm => vec![
            wipe,
            cmd("pvcreate", ["-ff", "-y", dev]),
            cmd("vgextend", [s.name.as_str(), dev]),
        ],
        RaidKind::Btrfs => {
            let mp = member_mount(layout, s).ok_or_else(|| {
                DiskError::Invalid("mount the btrfs file system first; devices are added to a mounted file system".into())
            })?;
            vec![wipe, cmd("btrfs", ["device", "add", "-f", dev, &mp])]
        }
        _ => return unsupported(format!("adding a member to a {:?} set is not supported", s.kind)),
    })
}

fn raid_replace(layout: &Layout, set: &str, old: &str, new_disk: &str) -> Result<Vec<CommandSpec>> {
    let s = raid_set(layout, set)?;
    let d = disk(layout, new_disk)?;
    ensure_disk_idle(layout, d)?;
    let member = s
        .members
        .iter()
        .find(|m| m.device == old)
        .ok_or_else(|| DiskError::NotFound(format!("RAID member {old}")))?;
    let dev = disk_dev(d);
    let dev = dev.as_str();
    let wipe = cmd("wipefs", ["--all", dev]);
    Ok(match s.kind {
        RaidKind::Mdadm => {
            let md = md_dev(s);
            let dead = matches!(
                member.state,
                crate::model::MemberState::Faulty | crate::model::MemberState::Missing | crate::model::MemberState::Removed
            );
            if dead {
                vec![
                    wipe,
                    cmd("mdadm", [md.as_str(), "--remove", old]),
                    cmd("mdadm", [md.as_str(), "--add", dev]),
                ]
            } else {
                vec![
                    wipe,
                    cmd("mdadm", [md.as_str(), "--add", dev]),
                    cmd("mdadm", [md.as_str(), "--replace", old, "--with", dev]),
                ]
            }
        }
        RaidKind::Lvm => vec![
            wipe,
            cmd("pvcreate", ["-ff", "-y", dev]),
            cmd("vgextend", [s.name.as_str(), dev]),
            cmd("pvmove", [old, dev]),
            cmd("vgreduce", [s.name.as_str(), old]),
        ],
        RaidKind::Btrfs => {
            let mp = member_mount(layout, s)
                .ok_or_else(|| DiskError::Invalid("mount the btrfs file system first".into()))?;
            vec![wipe, cmd("btrfs", ["replace", "start", "-f", "-B", old, dev, &mp])]
        }
        RaidKind::Zfs => vec![wipe, cmd("zpool", ["replace", "-f", s.name.as_str(), old, dev])],
        _ => return unsupported(format!("replacing a member of a {:?} set is not supported", s.kind)),
    })
}

fn raid_scrub(layout: &Layout, set: &str) -> Result<Vec<CommandSpec>> {
    let s = raid_set(layout, set)?;
    Ok(match s.kind {
        RaidKind::Mdadm => vec![cmd("mdadm", ["--action=check", md_dev(s).as_str()])],
        RaidKind::Btrfs => {
            let mp = member_mount(layout, s)
                .ok_or_else(|| DiskError::Invalid("mount the btrfs file system first".into()))?;
            vec![cmd("btrfs", ["scrub", "start", &mp])]
        }
        RaidKind::Zfs => vec![cmd("zpool", ["scrub", s.name.as_str()])],
        _ => return unsupported(format!("scrubbing a {:?} set is not supported", s.kind)),
    })
}

/// A mount point of any volume whose device is one of the set's members.
fn member_mount(layout: &Layout, set: &RaidSet) -> Option<String> {
    layout
        .volumes
        .iter()
        .filter(|v| {
            v.device_path
                .as_deref()
                .is_some_and(|p| set.members.iter().any(|m| m.device == p))
        })
        .find_map(|v| v.mount_points.first().cloned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    fn part(n: u32, off: u64, size: u64, vol: Option<&str>) -> Partition {
        Partition {
            id: format!("loop0p{n}"),
            number: n,
            device_path: Some(format!("/dev/loop0p{n}")),
            offset_bytes: off,
            size_bytes: size,
            type_id: None,
            type_name: None,
            name: None,
            volume_id: vol.map(Into::into),
        }
    }

    fn vol(id: &str, fs: FsKind, label: &str, mounts: &[&str], used: bool) -> Volume {
        Volume {
            id: id.into(),
            device_path: Some(format!("/dev/{id}")),
            fs: Some(fs),
            label: label.into(),
            mount_points: mounts.iter().map(|s| s.to_string()).collect(),
            drive_letter: None,
            size_bytes: 100 * MIB,
            free_bytes: Some(50 * MIB),
            in_use: used,
            backing_disks: vec!["loop0".into()],
        }
    }

    fn disk_with(style: PartitionStyle, parts: Vec<Partition>) -> Disk {
        Disk {
            id: "loop0".into(),
            device_path: "/dev/loop0".into(),
            model: "Loop".into(),
            serial: "loop-0000000000001234".into(),
            firmware: None,
            bus: Bus::Virtual,
            media: MediaKind::Unknown,
            size_bytes: 256 * MIB,
            logical_sector_size: 512,
            physical_sector_size: 512,
            partition_style: style,
            is_system: false,
            is_boot: false,
            removable: false,
            partitions: parts,
            stable_id: None,
            content: DiskContent::Read,
        }
    }

    fn layout(d: Disk, vols: Vec<Volume>) -> Layout {
        Layout { disks: vec![d], volumes: vols, raid_sets: vec![], degraded: vec![] }
    }

    fn render(c: &[CommandSpec]) -> Vec<String> {
        c.iter().map(|c| c.render()).collect()
    }

    #[test]
    fn node_names() {
        assert_eq!(partition_node("/dev/loop0", 1), "/dev/loop0p1");
        assert_eq!(partition_node("/dev/nvme0n1", 2), "/dev/nvme0n1p2");
        assert_eq!(partition_node("/dev/sdb", 3), "/dev/sdb3");
    }

    #[test]
    fn create_on_blank_disk_writes_a_gpt_and_formats() {
        let l = layout(disk_with(PartitionStyle::Raw, vec![]), vec![]);
        let c = build_commands(
                &Operation::CreatePartition {
                    disk: "loop0".into(),
                    size_bytes: Some(100 * MIB),
                    fs: Some(FsKind::Ext4),
                    label: Some("data".into()),
                },
                &l,
            )
            .unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].program, "sfdisk");
        assert_eq!(c[0].stdin.as_deref(), Some("label: gpt\nsize=204800, type=L\n"));
        assert_eq!(render(&c)[1], "mkfs.ext4 -q -L data /dev/loop0p1");
        assert!(!c[1].args.contains(&"-F".to_string()), "no force on a new partition");
    }

    #[test]
    fn create_appends_with_lowest_free_number() {
        let l = layout(
            disk_with(PartitionStyle::Gpt, vec![part(1, MIB, 50 * MIB, None), part(3, 60 * MIB, 20 * MIB, None)]),
            vec![],
        );
        let c = build_commands(
                &Operation::CreatePartition {
                    disk: "loop0".into(),
                    size_bytes: Some(30 * MIB),
                    fs: Some(FsKind::Fat32),
                    label: Some("usb".into()),
                },
                &l,
            )
            .unwrap();
        assert_eq!(c[0].args[0], "--append");
        assert!(c[0].stdin.as_deref().unwrap().contains(GPT_BASIC_DATA));
        assert_eq!(render(&c)[1], "mkfs.vfat -F 32 -n USB /dev/loop0p2");
    }

    #[test]
    fn create_rejects_too_big_unknown_style_and_raw_with_fs() {
        let l = layout(disk_with(PartitionStyle::Gpt, vec![part(1, MIB, 200 * MIB, None)]), vec![]);
        let big = Operation::CreatePartition { disk: "loop0".into(), size_bytes: Some(100 * MIB), fs: None, label: None };
        assert!(matches!(build_commands(&big, &l), Err(DiskError::Invalid(_))));
        let l = layout(disk_with(PartitionStyle::Unknown, vec![]), vec![]);
        assert!(build_commands(&big, &l).is_err());
        let l = layout(disk_with(PartitionStyle::Raw, vec![]), vec![vol("loop0", FsKind::Ext4, "", &[], false)]);
        assert!(build_commands(&big, &l).is_err());
    }

    #[test]
    fn delete_and_format() {
        let l = layout(
            disk_with(PartitionStyle::Gpt, vec![part(1, MIB, 100 * MIB, Some("loop0p1"))]),
            vec![vol("loop0p1", FsKind::Ext4, "x", &[], false)],
        );
        let c = build_commands(&Operation::DeletePartition { partition: "loop0p1".into() }, &l)
            .unwrap();
        assert_eq!(render(&c), vec!["wipefs --all /dev/loop0p1", "sfdisk --delete /dev/loop0 1"]);
        let c = build_commands(
                &Operation::Format {
                    target: FormatTarget::Volume("loop0p1".into()),
                    fs: FsKind::Xfs,
                    label: "new".into(),
                    quick: true,
                },
                &l,
            )
            .unwrap();
        assert_eq!(render(&c), vec!["wipefs --all /dev/loop0p1", "mkfs.xfs -f -L new /dev/loop0p1"]);
    }

    #[test]
    fn labels_are_validated() {
        assert!(mkfs(&FsKind::Ext4, "/dev/x", "12345678901234567", false).is_err());
        assert!(mkfs(&FsKind::Ext4, "/dev/x", "-F", false).is_err());
        assert!(mkfs(&FsKind::Fat32, "/dev/x", "a.b", false).is_err());
        assert!(mkfs(&FsKind::Apfs, "/dev/x", "", false).is_err());
    }

    #[test]
    fn busy_volumes_are_refused_by_the_builder() {
        let l = layout(
            disk_with(PartitionStyle::Gpt, vec![part(1, MIB, 100 * MIB, Some("loop0p1"))]),
            vec![vol("loop0p1", FsKind::MdMember, "", &[], true)],
        );
        let e = build_commands(&Operation::DeletePartition { partition: "loop0p1".into() }, &l)
            .unwrap_err();
        assert!(e.to_string().contains("in use"), "{e}");
    }

    #[test]
    fn mount_unmount_label() {
        let l = layout(
            disk_with(PartitionStyle::Gpt, vec![part(1, MIB, 100 * MIB, Some("loop0p1"))]),
            vec![vol("loop0p1", FsKind::Ext4, "my data", &[], false)],
        );
        let c = build_commands(&Operation::Mount { volume: "loop0p1".into(), mount_point: None }, &l)
            .unwrap();
        assert_eq!(render(&c), vec!["mkdir -p /mnt/dirscape/my_data", "mount /dev/loop0p1 /mnt/dirscape/my_data"]);
        for bad in ["relative", "/proc/x", "/a/../b", "/"] {
            assert!(
                build_commands(&Operation::Mount { volume: "loop0p1".into(), mount_point: Some(bad.into()) }, &l)
                    .is_err(),
                "{bad}"
            );
        }
        let c = build_commands(&Operation::SetLabel { volume: "loop0p1".into(), label: "renamed".into() }, &l)
            .unwrap();
        assert_eq!(render(&c), vec!["e2label /dev/loop0p1 renamed"]);

        let l = layout(
            disk_with(PartitionStyle::Gpt, vec![part(1, MIB, 100 * MIB, Some("loop0p1"))]),
            vec![vol("loop0p1", FsKind::Ext4, "d", &["/mnt/a", "/mnt/b"], false)],
        );
        let c = build_commands(&Operation::Unmount { volume: "loop0p1".into() }, &l)
            .unwrap();
        assert_eq!(render(&c), vec!["umount /mnt/b", "umount /mnt/a"]);
        assert!(build_commands(&Operation::Mount { volume: "loop0p1".into(), mount_point: None }, &l)
            .is_err());
    }

    #[test]
    fn resize_orders_fs_and_table_correctly() {
        let l = layout(
            disk_with(PartitionStyle::Gpt, vec![part(1, MIB, 100 * MIB, Some("loop0p1"))]),
            vec![vol("loop0p1", FsKind::Ext4, "d", &[], false)],
        );
        let shrink = build_commands(&Operation::ResizePartition { partition: "loop0p1".into(), new_size_bytes: 60 * MIB }, &l)
            .unwrap();
        assert_eq!(shrink[0].program, "e2fsck");
        assert_eq!(shrink[1].render(), "resize2fs /dev/loop0p1 61440K");
        assert_eq!(shrink[2].program, "sfdisk", "the table shrinks only after the file system");
        let grow = build_commands(&Operation::ResizePartition { partition: "loop0p1".into(), new_size_bytes: 150 * MIB }, &l)
            .unwrap();
        assert_eq!(grow[0].program, "sfdisk", "the table grows before the file system");
        assert_eq!(grow[2].program, "resize2fs");
        let too_big = build_commands(&Operation::ResizePartition { partition: "loop0p1".into(), new_size_bytes: 400 * MIB }, &l);
        assert!(too_big.is_err());
    }

    #[test]
    fn raid_commands() {
        let mut l = layout(disk_with(PartitionStyle::Raw, vec![]), vec![]);
        let mut d2 = l.disks[0].clone();
        d2.id = "loop1".into();
        d2.device_path = "/dev/loop1".into();
        l.disks.push(d2);
        let c = build_commands(
                &Operation::RaidCreate {
                    kind: RaidKind::Mdadm,
                    level: RaidLevel::Raid1,
                    name: "data".into(),
                    members: vec!["loop0".into(), "loop1".into()],
                },
                &l,
            )
            .unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(
            c[2].render(),
            "mdadm --create /dev/md/data --run --level=1 --raid-devices=2 --metadata=1.2 --name=data /dev/loop0 /dev/loop1"
        );
        assert!(build_commands(
                &Operation::RaidCreate {
                    kind: RaidKind::Mdadm,
                    level: RaidLevel::Raid5,
                    name: "x".into(),
                    members: vec!["loop0".into(), "loop1".into()],
                },
                &l,
            )
            .is_err());
        assert!(build_commands(
                &Operation::RaidCreate {
                    kind: RaidKind::AppleRaid,
                    level: RaidLevel::Raid1,
                    name: "x".into(),
                    members: vec!["loop0".into(), "loop1".into()],
                },
                &l,
            )
            .is_err());
        assert!(build_commands(
                &Operation::RaidCreate {
                    kind: RaidKind::Mdadm,
                    level: RaidLevel::Raid1,
                    name: "--bad".into(),
                    members: vec!["loop0".into(), "loop1".into()],
                },
                &l,
            )
            .is_err());

        // replace: dead member is removed first, healthy member is replaced online
        l.raid_sets.push(RaidSet {
            id: "md0".into(),
            name: "data".into(),
            kind: RaidKind::Mdadm,
            level: RaidLevel::Raid1,
            size_bytes: 1,
            members: vec![
                RaidMember { disk_id: Some("a".into()), device: "/dev/sdx".into(), state: MemberState::Faulty, size_bytes: None },
                RaidMember { disk_id: Some("b".into()), device: "/dev/sdy".into(), state: MemberState::Active, size_bytes: None },
            ],
            degraded: true,
            rebuild_progress: None,
            scrub_progress: None,
            volume_ids: vec![],
        });
        let c = build_commands(&Operation::RaidReplaceMember { set: "md0".into(), old_member: "/dev/sdx".into(), new_disk: "loop1".into() }, &l)
            .unwrap();
        assert_eq!(render(&c)[1], "mdadm /dev/md0 --remove /dev/sdx");
        assert_eq!(render(&c)[2], "mdadm /dev/md0 --add /dev/loop1");
        let c = build_commands(&Operation::RaidReplaceMember { set: "md0".into(), old_member: "/dev/sdy".into(), new_disk: "loop1".into() }, &l)
            .unwrap();
        assert_eq!(render(&c)[2], "mdadm /dev/md0 --replace /dev/sdy --with /dev/loop1");
        let c = build_commands(&Operation::RaidScrub { set: "md0".into() }, &l).unwrap();
        assert_eq!(render(&c), vec!["mdadm --action=check /dev/md0"]);
    }

    #[test]
    fn convert_style() {
        let l = layout(disk_with(PartitionStyle::Raw, vec![]), vec![]);
        let c = build_commands(&Operation::ConvertPartitionStyle { disk: "loop0".into(), to: PartitionStyle::Mbr }, &l)
            .unwrap();
        assert_eq!(render(&c)[0], "wipefs --all /dev/loop0");
        assert_eq!(c[1].stdin.as_deref(), Some("label: dos\n"));
        assert!(build_commands(&Operation::ConvertPartitionStyle { disk: "loop0".into(), to: PartitionStyle::Apm }, &l)
            .is_err());
        assert!(build_commands(&Operation::AssignDriveLetter { volume: "x".into(), letter: 'E' }, &l)
            .is_err());
    }

    /// Finding: identity is re-checked in the elevated run right before the first write.
    #[test]
    fn writes_start_with_an_identity_guard() {
        let mut d = disk_with(PartitionStyle::Gpt, vec![part(1, MIB, 100 * MIB, Some("loop0p1"))]);
        d.stable_id = Some("/var/tmp/disk.img".into());
        let l = layout(d.clone(), vec![vol("loop0p1", FsKind::Ext4, "x", &[], false)]);
        let del = Operation::DeletePartition { partition: "loop0p1".into() };
        let c = LinuxCommandBuilder.build(&del, &l).unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].program, "sh");
        assert_eq!(c[0].args[1], GUARD_SCRIPT);
        assert_eq!(
            &c[0].args[2..],
            ["dirscape-guard", "/dev/loop0", &(256 * MIB).to_string(), "loop", "/var/tmp/disk.img"]
        );
        assert_eq!(render(&c)[1], "wipefs --all /dev/loop0p1");
        // Relabeling writes too; mounting does not.
        let relabel = Operation::SetLabel { volume: "loop0p1".into(), label: "y".into() };
        assert_eq!(LinuxCommandBuilder.build(&relabel, &l).unwrap()[0].program, "sh");
        let mount = Operation::Mount { volume: "loop0p1".into(), mount_point: Some("/mnt/x".into()) };
        assert_ne!(LinuxCommandBuilder.build(&mount, &l).unwrap()[0].program, "sh");

        // No stable identity: refuse rather than write by kernel name alone.
        let mut d2 = d;
        d2.stable_id = None;
        let l2 = layout(d2, vec![vol("loop0p1", FsKind::Ext4, "x", &[], false)]);
        assert!(matches!(LinuxCommandBuilder.build(&del, &l2), Err(DiskError::Invalid(_))));
    }

    #[test]
    fn physical_disks_are_addressed_by_id() {
        let mut d = disk_with(PartitionStyle::Gpt, vec![part(1, MIB, 100 * MIB, Some("sdb1"))]);
        d.id = "sdb".into();
        d.device_path = "/dev/sdb".into();
        d.bus = Bus::Sata;
        d.partitions[0].id = "sdb1".into();
        d.partitions[0].device_path = Some("/dev/sdb1".into());
        d.stable_id = Some("/dev/disk/by-id/ata-WDC_WD40_WX12AB34".into());
        let mut v = vol("sdb1", FsKind::Ext4, "x", &[], false);
        v.device_path = Some("/dev/sdb1".into());
        v.backing_disks = vec!["sdb".into()];
        let l = layout(d, vec![v]);
        let c = LinuxCommandBuilder
            .build(&Operation::DeletePartition { partition: "sdb1".into() }, &l)
            .unwrap();
        assert_eq!(&c[0].args[5..], ["by-id", "/dev/disk/by-id/ata-WDC_WD40_WX12AB34"]);
        assert_eq!(
            render(&c)[1..],
            [
                "wipefs --all /dev/disk/by-id/ata-WDC_WD40_WX12AB34-part1",
                "sfdisk --delete /dev/disk/by-id/ata-WDC_WD40_WX12AB34 1"
            ]
        );
    }

    /// The guard script itself, against a real block device (read-only: it only reads sysfs and
    /// resolves links).
    #[cfg(target_os = "linux")]
    #[test]
    fn guard_script_accepts_the_planned_disk_and_stops_on_any_difference() {
        use std::process::Command;
        let Some(name) = std::fs::read_dir("/sys/class/block").ok().and_then(|r| {
            r.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .find(|n| std::path::Path::new(&format!("/dev/{n}")).exists())
        }) else {
            eprintln!("no block device visible; skipping");
            return;
        };
        let sectors: u64 = std::fs::read_to_string(format!("/sys/class/block/{name}/size"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good");
        let bad = dir.path().join("bad");
        std::os::unix::fs::symlink(format!("/dev/{name}"), &good).unwrap();
        std::os::unix::fs::symlink("/dev/null", &bad).unwrap();
        let run = |size: u64, link: &std::path::Path| {
            Command::new("sh")
                .args(["-c", GUARD_SCRIPT, "dirscape-guard", &format!("/dev/{name}"), &size.to_string(), "by-id"])
                .arg(link)
                .output()
                .unwrap()
                .status
                .code()
        };
        assert_eq!(run(sectors * 512, &good), Some(0));
        assert_eq!(run(sectors * 512 + 512, &good), Some(97), "size change not caught");
        assert_eq!(run(sectors * 512, &bad), Some(97), "different disk not caught");
        assert_eq!(run(sectors * 512, &dir.path().join("missing")), Some(97));
    }
}
