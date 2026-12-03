//! macOS command builder: turns an [`Operation`] into `diskutil` invocations.
//!
//! Rules this module follows so plans stay honest (the same contract as the Linux builder):
//!
//! - Commands are a pure function of the operation and the layout, so the safety engine can
//!   rebuild and compare them at execute time.
//! - Every device argument is a `diskN[sM]` identifier taken from the layout and re-validated;
//!   user text (labels, names, mount points) is checked and never starts with `-`.
//! - `diskutil` has no "slow" format: `Format { quick: false }` runs the same erase, and the plan
//!   shows exactly that command.
//! - Destructive operations on a volume that is held by something the core cannot see as
//!   mounted (an AppleRAID member) are refused here.
//! - Every operation that writes starts with an identity guard per target disk
//!   ([`GUARD_SCRIPT`]), run elevated immediately before the commands: it re-reads
//!   `diskutil info` for the `diskN` name and stops the run unless the size, the media name and
//!   the disk UUID (or, for a disk image, the image file `hdiutil info` attaches there) still
//!   match the plan. Disk numbers are reassigned on attach, so `disk4` alone proves nothing.

use super::plistx::{is_safe_id, whole_disk_of};
use crate::error::{DiskError, Result};
use crate::model::{
    Disk, FsKind, Layout, Partition, PartitionStyle, RaidKind, RaidLevel, RaidSet, Volume,
};
use crate::plan::{FormatTarget, Operation};
use crate::runner::CommandSpec;
use crate::traits::CommandBuilder;

/// Name `diskutil` needs when the caller gave none.
const DEFAULT_NAME: &str = "Untitled";
/// FAT labels must be uppercase.
const DEFAULT_FAT_NAME: &str = "UNTITLED";

fn default_name(fs: &FsKind) -> &'static str {
    if matches!(fs, FsKind::Fat16 | FsKind::Fat32) { DEFAULT_FAT_NAME } else { DEFAULT_NAME }
}
/// Remainder-of-disk size spelling `diskutil` documents (`0b`).
const REST: &str = "0B";
/// Mount points that must never be targeted.
const FORBIDDEN_MOUNT_ROOTS: [&str; 12] = [
    "/", "/System", "/dev", "/bin", "/sbin", "/usr", "/private", "/etc", "/var", "/cores",
    "/Library", "/Applications",
];

#[derive(Debug, Default, Clone, Copy)]
pub struct MacCommandBuilder;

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

/// The elevated identity guard, run as `sh -c GUARD_SCRIPT dirscape-guard <dev> <size bytes>
/// <media name> <uuid|image|none> <expected>`. Arguments are positional, never spliced in.
pub const GUARD_SCRIPT: &str = r#"set -u
fail() { echo "dirscape: $1 is not the disk that was planned ($2); nothing was changed" >&2; exit 97; }
dev=$1 size=$2 media=$3 kind=$4 want=$5
info=$(/usr/sbin/diskutil info -plist "$dev") || fail "$dev" "it is gone"
get() { printf '%s' "$info" | /usr/bin/plutil -extract "$1" raw -o - - 2>/dev/null; }
[ "$(get TotalSize)" = "$size" ] || fail "$dev" "its size differs"
[ "$(get MediaName)" = "$media" ] || fail "$dev" "its model differs"
case $kind in
uuid) [ "$(get DiskUUID)" = "$want" ] || fail "$dev" "its disk UUID differs" ;;
image) /usr/bin/hdiutil info | /usr/bin/awk -v want="$want" -v dev="$dev" '/^image-path/ { sub(/^image-path[[:space:]]*:[[:space:]]*/, ""); p = $0 } $1 == dev && p == want { f = 1 } END { exit !f }' || fail "$dev" "a different image is attached there" ;;
none) ;;
*) fail "$dev" "unknown identity kind" ;;
esac
"#;

/// The identity guard for one disk.
pub fn identity_guard(d: &Disk) -> Result<CommandSpec> {
    if !is_safe_id(&d.id) || d.device_path != format!("/dev/{}", d.id) {
        return invalid(format!("disk {} has an unexpected device path", d.id));
    }
    let (kind, want) = match d.stable_id.as_deref() {
        Some(u) if u.starts_with("uuid:") => ("uuid", u["uuid:".len()..].to_string()),
        Some(i) if i.starts_with("image:") => ("image", i["image:".len()..].to_string()),
        _ => ("none", String::new()),
    };
    Ok(cmd(
        "sh",
        [
            "-c".to_string(),
            GUARD_SCRIPT.to_string(),
            "dirscape-guard".to_string(),
            d.device_path.clone(),
            d.size_bytes.to_string(),
            d.model.clone(),
            kind.to_string(),
            want,
        ],
    ))
}

fn diskutil<I, S>(args: I) -> CommandSpec
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    CommandSpec::new("diskutil", args)
}

/// `diskutil` format name for a file system.
fn format_name(fs: &FsKind) -> Result<&'static str> {
    match fs {
        FsKind::Apfs => Ok("APFS"),
        FsKind::HfsPlus => Ok("JHFS+"),
        FsKind::Exfat => Ok("ExFAT"),
        FsKind::Fat32 => Ok("MS-DOS FAT32"),
        FsKind::Fat16 => Ok("MS-DOS FAT16"),
        other => unsupported(format!("macOS cannot create {other} file systems")),
    }
}

fn check_label(fs: &FsKind, label: &str) -> Result<()> {
    if label.is_empty() {
        return invalid("the label is empty");
    }
    if label.starts_with('-') || label.chars().any(|c| c.is_control() || c == '/' || c == ':') {
        return invalid(format!(
            "label {label:?} may not start with '-' or contain '/', ':' or control characters"
        ));
    }
    match fs {
        FsKind::Fat32 | FsKind::Fat16 | FsKind::Exfat => {
            if label.chars().count() > 11 {
                return invalid(format!("label {label:?} is longer than 11 characters"));
            }
            if matches!(fs, FsKind::Fat32 | FsKind::Fat16) && label.chars().any(|c| c.is_lowercase()) {
                return invalid(format!("FAT labels are uppercase; {label:?} has lowercase letters"));
            }
        }
        _ => {
            if label.len() > 255 {
                return invalid("the label is longer than 255 bytes");
            }
        }
    }
    Ok(())
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 27
        || name.starts_with('-')
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return invalid(format!(
            "name {name:?} must be 1 to 27 letters, digits, '_' or '-' and not start with '-'"
        ));
    }
    Ok(())
}

fn check_mount_point(p: &str) -> Result<()> {
    if !p.starts_with('/') {
        return invalid(format!("mount point {p:?} must be an absolute path"));
    }
    if p.chars().any(|c| c.is_control()) || p.split('/').any(|s| s == "..") {
        return invalid(format!("mount point {p:?} contains control characters or .."));
    }
    let trimmed = p.trim_end_matches('/');
    let first = trimmed.split('/').nth(1).map(|c| format!("/{c}")).unwrap_or_else(|| "/".into());
    if trimmed.is_empty() || FORBIDDEN_MOUNT_ROOTS.contains(&first.as_str()) {
        return invalid(format!("mount point {p:?} is a system location"));
    }
    Ok(())
}

fn size_arg(bytes: Option<u64>) -> Result<String> {
    match bytes {
        None => Ok(REST.to_string()),
        Some(0) => invalid("a partition cannot be 0 bytes"),
        Some(n) => Ok(format!("{n}B")),
    }
}

fn disk<'a>(layout: &'a Layout, id: &str) -> Result<&'a Disk> {
    if !is_safe_id(id) {
        return invalid(format!("{id:?} is not a disk identifier"));
    }
    layout.disk(id).ok_or_else(|| DiskError::NotFound(format!("disk {id}")))
}

fn volume<'a>(layout: &'a Layout, id: &str) -> Result<&'a Volume> {
    layout.volume(id).ok_or_else(|| DiskError::NotFound(format!("volume {id}")))
}

fn partition<'a>(layout: &'a Layout, id: &str) -> Result<(&'a Disk, &'a Partition)> {
    layout
        .find_partition(id)
        .ok_or_else(|| DiskError::NotFound(format!("partition {id}")))
}

/// `diskN[sM]` taken from a volume, re-validated before it reaches a command line.
fn dev_id(v: &Volume) -> Result<&str> {
    let id = v.id.as_str();
    if !is_safe_id(id) {
        return invalid(format!("volume id {id:?} is not a device identifier"));
    }
    Ok(id)
}

/// Refuse when a volume is held by an active AppleRAID set (in use but not mounted).
fn ensure_idle(v: &Volume) -> Result<()> {
    if v.in_use && !v.is_mounted() {
        return invalid(format!(
            "volume {} is in use (member of an active RAID set); remove it from the set first",
            v.display_name()
        ));
    }
    Ok(())
}

fn ensure_disk_idle(layout: &Layout, d: &Disk) -> Result<()> {
    layout.volumes_on_disk(&d.id).try_for_each(ensure_idle)
}

fn is_apfs_store(p: &Partition) -> bool {
    p.type_id.as_deref().is_some_and(|c| c.starts_with("Apple_APFS"))
}

/// The APFS container whose physical store is `partition`.
fn container_of<'a>(layout: &'a Layout, partition: &str) -> Option<&'a RaidSet> {
    let dev = format!("/dev/{partition}");
    layout
        .raid_sets
        .iter()
        .find(|r| r.kind == RaidKind::ApfsContainer && r.members.iter().any(|m| m.device == dev))
}

fn is_apfs_container_volume(layout: &Layout, v: &Volume) -> bool {
    whole_disk_of(&v.id)
        .and_then(|d| layout.raid_set(&d))
        .is_some_and(|r| r.kind == RaidKind::ApfsContainer)
}

impl CommandBuilder for MacCommandBuilder {
    fn build(&self, op: &Operation, layout: &Layout) -> Result<Vec<CommandSpec>> {
        let commands = build_commands(op, layout)?;
        if !(op.destructive() || matches!(op, Operation::SetLabel { .. })) {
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
            Operation::AssignDriveLetter { .. } => unsupported("drive letters do not exist on macOS"),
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
            Operation::RaidScrub { .. } => unsupported(
                "AppleRAID has no scrub; run First Aid on the volume to verify its file system",
            ),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Partitions
// ---------------------------------------------------------------------------------------------

fn create_partition(
    layout: &Layout,
    id: &str,
    size: Option<u64>,
    fs: Option<&FsKind>,
    label: Option<&str>,
) -> Result<Vec<CommandSpec>> {
    let d = disk(layout, id)?;
    let Some(fs) = fs else {
        return unsupported("diskutil cannot create an unformatted partition; choose a file system");
    };
    let fmt = format_name(fs)?;
    let name = label.filter(|l| !l.is_empty()).unwrap_or(default_name(fs));
    check_label(fs, name)?;
    let size = size_arg(size)?;
    if d.partitions.is_empty() {
        if layout.volumes_on_disk(&d.id).next().is_some() {
            return invalid("the disk holds a file system without a partition table; erase it instead");
        }
        let scheme = match d.partition_style {
            PartitionStyle::Mbr => "MBR",
            PartitionStyle::Apm => "APM",
            _ => "GPT",
        };
        return Ok(vec![diskutil(["partitionDisk", d.id.as_str(), scheme, fmt, name, size.as_str()])]);
    }
    if !matches!(d.partition_style, PartitionStyle::Gpt | PartitionStyle::Mbr | PartitionStyle::Apm) {
        return invalid("the disk has no readable partition table");
    }
    let last = d.partitions.last().expect("non-empty");
    if !is_safe_id(&last.id) {
        return invalid(format!("partition id {:?} is not a device identifier", last.id));
    }
    // diskutil places the new partition in the free space after the partition it is given.
    Ok(vec![diskutil(["addPartition", last.id.as_str(), fmt, name, size.as_str()])])
}

fn delete_partition(layout: &Layout, id: &str) -> Result<Vec<CommandSpec>> {
    let (d, p) = partition(layout, id)?;
    if !is_safe_id(&p.id) {
        return invalid(format!("partition id {:?} is not a device identifier", p.id));
    }
    if is_apfs_store(p) {
        let Some(c) = container_of(layout, &p.id) else {
            return invalid(format!("no APFS container was found on partition {}", p.id));
        };
        if !is_safe_id(&c.id) {
            return invalid(format!("container id {:?} is not a device identifier", c.id));
        }
        for v in layout.volumes_on_disk(&d.id).filter(|v| c.volume_ids.contains(&v.id)) {
            if v.is_mounted() {
                return invalid(format!(
                    "APFS volume {} is mounted; unmount it before deleting its container",
                    v.display_name()
                ));
            }
        }
        // deleteContainer leaves an empty HFS+ partition behind; turn that into free space.
        return Ok(vec![
            diskutil(["apfs", "deleteContainer", c.id.as_str()]),
            diskutil(["eraseVolume", "Free Space", "%noformat%", p.id.as_str()]),
        ]);
    }
    if let Some(v) = p.volume_id.as_deref().and_then(|v| layout.volume(v)) {
        ensure_idle(v)?;
    }
    Ok(vec![diskutil(["eraseVolume", "Free Space", "%noformat%", p.id.as_str()])])
}

fn resize_partition(layout: &Layout, id: &str, new_size: u64) -> Result<Vec<CommandSpec>> {
    let (_, p) = partition(layout, id)?;
    if !is_safe_id(&p.id) {
        return invalid(format!("partition id {:?} is not a device identifier", p.id));
    }
    if new_size == 0 {
        return invalid("a partition cannot be 0 bytes");
    }
    if new_size == p.size_bytes {
        return invalid("the partition already has that size");
    }
    let size = format!("{new_size}B");
    if is_apfs_store(p) {
        if container_of(layout, &p.id).is_none() {
            return invalid(format!("no APFS container was found on partition {}", p.id));
        }
        return Ok(vec![diskutil(["apfs", "resizeContainer", p.id.as_str(), size.as_str()])]);
    }
    let Some(v) = p.volume_id.as_deref().and_then(|v| layout.volume(v)) else {
        return unsupported("the partition holds no file system diskutil can resize");
    };
    ensure_idle(v)?;
    match v.fs {
        Some(FsKind::HfsPlus) => Ok(vec![diskutil(["resizeVolume", p.id.as_str(), size.as_str()])]),
        _ => unsupported("diskutil can only resize APFS and HFS+ volumes"),
    }
}

// ---------------------------------------------------------------------------------------------
// Volumes
// ---------------------------------------------------------------------------------------------

fn format(layout: &Layout, target: &FormatTarget, fs: &FsKind, label: &str) -> Result<Vec<CommandSpec>> {
    let v: &Volume = match target {
        FormatTarget::Volume(id) => volume(layout, id)?,
        FormatTarget::Partition(id) => {
            let (_, p) = partition(layout, id)?;
            if is_apfs_store(p) {
                return unsupported(
                    "a partition holding an APFS container is erased by deleting the partition and creating a new one",
                );
            }
            let Some(v) = p.volume_id.as_deref().and_then(|v| layout.volume(v)) else {
                return unsupported("the partition holds no file system diskutil can erase in place");
            };
            v
        }
    };
    ensure_idle(v)?;
    let dev = dev_id(v)?;
    let fmt = format_name(fs)?;
    let name = if label.is_empty() { default_name(fs) } else { label };
    check_label(fs, name)?;
    if is_apfs_container_volume(layout, v) && *fs != FsKind::Apfs {
        return unsupported(
            "an APFS volume can only be erased as APFS; erase the partition or disk to change the file system",
        );
    }
    Ok(vec![diskutil(["eraseVolume", fmt, name, dev])])
}

fn set_label(layout: &Layout, id: &str, label: &str) -> Result<Vec<CommandSpec>> {
    let v = volume(layout, id)?;
    let dev = dev_id(v)?;
    let fs = v.fs.clone().unwrap_or(FsKind::Other(String::new()));
    check_label(&fs, label)?;
    Ok(vec![diskutil(["rename", dev, label])])
}

fn mount(layout: &Layout, id: &str, mount_point: Option<&str>) -> Result<Vec<CommandSpec>> {
    let v = volume(layout, id)?;
    let dev = dev_id(v)?;
    if v.is_mounted() {
        return invalid(format!("volume {} is already mounted at {}", v.display_name(), v.mount_points.join(", ")));
    }
    match mount_point {
        None => Ok(vec![diskutil(["mount", dev])]),
        Some(p) => {
            check_mount_point(p)?;
            Ok(vec![
                cmd("mkdir", ["-p", p]),
                diskutil(["mount", "-mountPoint", p, dev]),
            ])
        }
    }
}

fn unmount(layout: &Layout, id: &str) -> Result<Vec<CommandSpec>> {
    let v = volume(layout, id)?;
    let dev = dev_id(v)?;
    if !v.is_mounted() {
        return invalid(format!("volume {} is not mounted", v.display_name()));
    }
    Ok(vec![diskutil(["unmount", dev])])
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
    let scheme = match to {
        PartitionStyle::Gpt => "GPT",
        PartitionStyle::Mbr => "MBR",
        PartitionStyle::Apm => "APM",
        PartitionStyle::Raw | PartitionStyle::Unknown => {
            return unsupported(format!("{to:?} partition tables cannot be created on macOS"));
        }
    };
    Ok(vec![diskutil(["eraseDisk", "Free Space", "%noformat%", scheme, d.id.as_str()])])
}

// ---------------------------------------------------------------------------------------------
// AppleRAID
// ---------------------------------------------------------------------------------------------

fn raid_kind(level: &RaidLevel) -> Result<&'static str> {
    match level {
        RaidLevel::Raid1 | RaidLevel::Mirror => Ok("mirror"),
        RaidLevel::Raid0 | RaidLevel::Simple => Ok("stripe"),
        RaidLevel::Linear => Ok("concat"),
        other => unsupported(format!("AppleRAID cannot build {other:?} sets")),
    }
}

fn apple_set<'a>(layout: &'a Layout, id: &str) -> Result<&'a RaidSet> {
    let s = layout
        .raid_set(id)
        .ok_or_else(|| DiskError::NotFound(format!("RAID set {id}")))?;
    if s.kind != RaidKind::AppleRaid {
        return unsupported(format!("set {id} is not an AppleRAID set"));
    }
    if !is_safe_id(&s.id) {
        return invalid(format!("set id {:?} is not a device identifier", s.id));
    }
    Ok(s)
}

fn raid_create(
    layout: &Layout,
    kind: &RaidKind,
    level: &RaidLevel,
    name: &str,
    members: &[String],
) -> Result<Vec<CommandSpec>> {
    if *kind != RaidKind::AppleRaid {
        return unsupported(format!("macOS builds AppleRAID sets only, not {kind:?}"));
    }
    let how = raid_kind(level)?;
    check_name(name)?;
    if members.len() < 2 {
        return invalid("an AppleRAID set needs at least two disks");
    }
    let mut seen: Vec<&str> = Vec::new();
    for m in members {
        if seen.contains(&m.as_str()) {
            return invalid(format!("disk {m} is listed twice"));
        }
        seen.push(m);
        let d = disk(layout, m)?;
        ensure_disk_idle(layout, d)?;
    }
    // AppleRAID sets carry HFS+; APFS goes on top afterwards.
    let mut args: Vec<String> = ["appleRAID", "create", how, name, "JHFS+"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    args.extend(members.iter().cloned());
    Ok(vec![diskutil(args)])
}

fn raid_add(layout: &Layout, set: &str, id: &str) -> Result<Vec<CommandSpec>> {
    let s = apple_set(layout, set)?;
    if s.level != RaidLevel::Raid1 {
        return unsupported("only mirrored AppleRAID sets can take another member");
    }
    let d = disk(layout, id)?;
    ensure_disk_idle(layout, d)?;
    Ok(vec![diskutil(["appleRAID", "add", "member", d.id.as_str(), s.id.as_str()])])
}

fn raid_replace(layout: &Layout, set: &str, old_member: &str, new_disk: &str) -> Result<Vec<CommandSpec>> {
    let s = apple_set(layout, set)?;
    if s.level != RaidLevel::Raid1 {
        return unsupported("only mirrored AppleRAID sets can replace a member");
    }
    let Some(m) = s.members.iter().find(|m| m.device == old_member) else {
        return Err(DiskError::NotFound(format!("member {old_member} of set {set}")));
    };
    // A missing member is addressed by its UUID, an attached one by its device.
    let old = m.device.strip_prefix("/dev/").unwrap_or(&m.device);
    let safe_uuid = !old.is_empty() && old.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if !is_safe_id(old) && !safe_uuid {
        return invalid(format!("member {old:?} is neither a device identifier nor a UUID"));
    }
    let d = disk(layout, new_disk)?;
    ensure_disk_idle(layout, d)?;
    Ok(vec![
        diskutil(["appleRAID", "remove", old, s.id.as_str()]),
        diskutil(["appleRAID", "add", "member", d.id.as_str(), s.id.as_str()]),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Bus, DiskContent, MediaKind, MemberState, RaidMember};

    fn render(c: &[CommandSpec]) -> Vec<String> {
        c.iter().map(|c| c.render()).collect()
    }

    fn part(id: &str, n: u32, size: u64, content: &str, vol: Option<&str>) -> Partition {
        Partition {
            id: id.into(),
            number: n,
            device_path: Some(format!("/dev/{id}")),
            offset_bytes: 0,
            size_bytes: size,
            type_id: Some(content.into()),
            type_name: None,
            name: None,
            volume_id: vol.map(Into::into),
        }
    }

    fn vol(id: &str, fs: FsKind, label: &str, mounts: &[&str], in_use: bool, backing: &str) -> Volume {
        Volume {
            id: id.into(),
            device_path: Some(format!("/dev/{id}")),
            fs: Some(fs),
            label: label.into(),
            mount_points: mounts.iter().map(|s| s.to_string()).collect(),
            drive_letter: None,
            size_bytes: 1 << 30,
            free_bytes: Some(1 << 29),
            in_use,
            backing_disks: vec![backing.into()],
        }
    }

    fn disk_with(id: &str, style: PartitionStyle, partitions: Vec<Partition>) -> Disk {
        Disk {
            id: id.into(),
            device_path: format!("/dev/{id}"),
            model: "Test".into(),
            serial: format!("SERIAL-{id}"),
            firmware: None,
            bus: Bus::Usb,
            media: MediaKind::Ssd,
            size_bytes: 8 << 30,
            logical_sector_size: 512,
            physical_sector_size: 512,
            partition_style: style,
            is_system: false,
            is_boot: false,
            removable: true,
            partitions,
            stable_id: None,
            content: DiskContent::Read,
        }
    }

    fn layout() -> Layout {
        let d2 = disk_with(
            "disk2",
            PartitionStyle::Gpt,
            vec![
                part("disk2s1", 1, 200 << 20, "EFI", Some("disk2s1")),
                part("disk2s2", 2, 4 << 30, "Microsoft Basic Data", Some("disk2s2")),
                part("disk2s3", 3, 2 << 30, "Apple_APFS", None),
            ],
        );
        let d3 = disk_with("disk3", PartitionStyle::Gpt, vec![]);
        let d6 = disk_with("disk6", PartitionStyle::Gpt, vec![part("disk6s2", 2, 2 << 30, "Apple_HFS", Some("disk6s2"))]);
        let d7 = disk_with("disk7", PartitionStyle::Gpt, vec![part("disk7s2", 2, 2 << 30, "Apple_RAID", Some("disk7s2"))]);
        Layout {
            disks: vec![d2, d3, d6, d7],
            volumes: vec![
                vol("disk2s1", FsKind::Fat32, "EFI", &[], false, "disk2"),
                vol("disk2s2", FsKind::Exfat, "DATA", &["/Volumes/DATA"], false, "disk2"),
                vol("disk8s1", FsKind::Apfs, "Work", &[], false, "disk2"),
                vol("disk6s2", FsKind::HfsPlus, "Old", &[], false, "disk6"),
                vol("disk7s2", FsKind::Other("AppleRAID member".into()), "", &[], true, "disk7"),
            ],
            degraded: vec![],
            raid_sets: vec![
                RaidSet {
                    id: "disk8".into(),
                    name: "APFS container disk8".into(),
                    kind: RaidKind::ApfsContainer,
                    level: RaidLevel::Pool,
                    size_bytes: 2 << 30,
                    members: vec![RaidMember {
                        disk_id: Some("disk2".into()),
                        device: "/dev/disk2s3".into(),
                        state: MemberState::Active,
                        size_bytes: Some(2 << 30),
                    }],
                    degraded: false,
                    rebuild_progress: None,
                    scrub_progress: None,
                    volume_ids: vec!["disk8s1".into()],
                },
                RaidSet {
                    id: "disk9".into(),
                    name: "Mirror".into(),
                    kind: RaidKind::AppleRaid,
                    level: RaidLevel::Raid1,
                    size_bytes: 1 << 30,
                    members: vec![
                        RaidMember {
                            disk_id: Some("disk6".into()),
                            device: "/dev/disk6s2".into(),
                            state: MemberState::Active,
                            size_bytes: None,
                        },
                        RaidMember {
                            disk_id: None,
                            device: "1A2B3C4D-0001-4E5F-8A6B-7C8D9E0F1A01".into(),
                            state: MemberState::Missing,
                            size_bytes: None,
                        },
                    ],
                    degraded: true,
                    rebuild_progress: None,
                    scrub_progress: None,
                    volume_ids: vec![],
                },
            ],
        }
    }

    fn build(op: Operation) -> Result<Vec<CommandSpec>> {
        build_commands(&op, &layout())
    }

    #[test]
    fn create_partition_after_the_last_one_or_on_an_empty_disk() {
        let c = build(Operation::CreatePartition {
            disk: "disk2".into(),
            size_bytes: Some(1_000_000_000),
            fs: Some(FsKind::Exfat),
            label: Some("NEW".into()),
        })
        .unwrap();
        assert_eq!(render(&c), vec!["diskutil addPartition disk2s3 ExFAT NEW 1000000000B"]);
        let c = build(Operation::CreatePartition {
            disk: "disk3".into(),
            size_bytes: None,
            fs: Some(FsKind::Fat32),
            label: None,
        })
        .unwrap();
        assert_eq!(
            render(&c),
            vec!["diskutil partitionDisk disk3 GPT \"MS-DOS FAT32\" UNTITLED 0B"]
        );
        // Unformatted partitions, ext4 and lowercase FAT labels are refused, not guessed.
        assert!(matches!(
            build(Operation::CreatePartition { disk: "disk3".into(), size_bytes: None, fs: None, label: None }),
            Err(DiskError::Unsupported(_))
        ));
        assert!(build(Operation::CreatePartition { disk: "disk3".into(), size_bytes: None, fs: Some(FsKind::Ext4), label: None }).is_err());
        assert!(build(Operation::CreatePartition { disk: "disk3".into(), size_bytes: None, fs: Some(FsKind::Fat32), label: Some("low".into()) }).is_err());
        assert!(build(Operation::CreatePartition { disk: "disk3".into(), size_bytes: Some(0), fs: Some(FsKind::Apfs), label: None }).is_err());
        assert!(build(Operation::CreatePartition { disk: "-x".into(), size_bytes: None, fs: Some(FsKind::Apfs), label: None }).is_err());
    }

    #[test]
    fn delete_and_resize() {
        let c = build(Operation::DeletePartition { partition: "disk2s2".into() }).unwrap();
        assert_eq!(render(&c), vec!["diskutil eraseVolume \"Free Space\" %noformat% disk2s2"]);
        // An APFS partition goes through its container; mounted volumes block it.
        let c = build(Operation::DeletePartition { partition: "disk2s3".into() }).unwrap();
        assert_eq!(
            render(&c),
            vec![
                "diskutil apfs deleteContainer disk8",
                "diskutil eraseVolume \"Free Space\" %noformat% disk2s3"
            ]
        );
        let mut l = layout();
        l.volumes.iter_mut().find(|v| v.id == "disk8s1").unwrap().mount_points = vec!["/Volumes/Work".into()];
        assert!(MacCommandBuilder
            .build(&Operation::DeletePartition { partition: "disk2s3".into() }, &l)
            .is_err());
        // A RAID member partition is held by its set.
        assert!(build(Operation::DeletePartition { partition: "disk7s2".into() }).is_err());

        let c = build(Operation::ResizePartition { partition: "disk6s2".into(), new_size_bytes: 1 << 30 }).unwrap();
        assert_eq!(render(&c), vec!["diskutil resizeVolume disk6s2 1073741824B"]);
        let c = build(Operation::ResizePartition { partition: "disk2s3".into(), new_size_bytes: 1 << 30 }).unwrap();
        assert_eq!(render(&c), vec!["diskutil apfs resizeContainer disk2s3 1073741824B"]);
        // exFAT cannot be resized by diskutil.
        assert!(matches!(
            build(Operation::ResizePartition { partition: "disk2s2".into(), new_size_bytes: 1 << 30 }),
            Err(DiskError::Unsupported(_))
        ));
        assert!(build(Operation::ResizePartition { partition: "disk6s2".into(), new_size_bytes: 0 }).is_err());
    }

    #[test]
    fn format_label_mount() {
        let f = |target, fs, label: &str| build(Operation::Format { target, fs, label: label.into(), quick: true });
        let c = f(FormatTarget::Volume("disk2s2".into()), FsKind::Exfat, "BACKUP").unwrap();
        assert_eq!(render(&c), vec!["diskutil eraseVolume ExFAT BACKUP disk2s2"]);
        let c = f(FormatTarget::Partition("disk6s2".into()), FsKind::Apfs, "").unwrap();
        assert_eq!(render(&c), vec!["diskutil eraseVolume APFS Untitled disk6s2"]);
        // An APFS volume stays APFS; an APFS store is not formatted in place; members are held.
        assert!(f(FormatTarget::Volume("disk8s1".into()), FsKind::Exfat, "X").is_err());
        assert!(f(FormatTarget::Volume("disk8s1".into()), FsKind::Apfs, "X").is_ok());
        assert!(f(FormatTarget::Partition("disk2s3".into()), FsKind::Apfs, "X").is_err());
        assert!(f(FormatTarget::Volume("disk7s2".into()), FsKind::HfsPlus, "X").is_err());
        assert!(f(FormatTarget::Volume("disk6s2".into()), FsKind::Ntfs, "X").is_err());
        assert!(f(FormatTarget::Volume("disk6s2".into()), FsKind::Apfs, "-rf").is_err());
        assert!(f(FormatTarget::Volume("disk6s2".into()), FsKind::Apfs, "a/b").is_err());

        let c = build(Operation::SetLabel { volume: "disk2s2".into(), label: "Docs".into() }).unwrap();
        assert_eq!(render(&c), vec!["diskutil rename disk2s2 Docs"]);
        assert!(build(Operation::SetLabel { volume: "disk2s2".into(), label: "waytoolongforexfat".into() }).is_err());

        let c = build(Operation::Mount { volume: "disk6s2".into(), mount_point: None }).unwrap();
        assert_eq!(render(&c), vec!["diskutil mount disk6s2"]);
        let c = build(Operation::Mount { volume: "disk6s2".into(), mount_point: Some("/Volumes/old disk".into()) }).unwrap();
        assert_eq!(
            render(&c),
            vec!["mkdir -p \"/Volumes/old disk\"", "diskutil mount -mountPoint \"/Volumes/old disk\" disk6s2"]
        );
        assert!(build(Operation::Mount { volume: "disk2s2".into(), mount_point: None }).is_err());
        for bad in ["relative", "/", "/System/x", "/Volumes/../etc", "/dev/disk0", "/private/var"] {
            assert!(
                build(Operation::Mount { volume: "disk6s2".into(), mount_point: Some(bad.into()) }).is_err(),
                "{bad}"
            );
        }
        let c = build(Operation::Unmount { volume: "disk2s2".into() }).unwrap();
        assert_eq!(render(&c), vec!["diskutil unmount disk2s2"]);
        assert!(build(Operation::Unmount { volume: "disk6s2".into() }).is_err());
        assert!(matches!(
            build(Operation::AssignDriveLetter { volume: "disk2s2".into(), letter: 'E' }),
            Err(DiskError::Unsupported(_))
        ));
    }

    #[test]
    fn convert_and_raid() {
        let c = build(Operation::ConvertPartitionStyle { disk: "disk3".into(), to: PartitionStyle::Mbr }).unwrap();
        assert_eq!(render(&c), vec!["diskutil eraseDisk \"Free Space\" %noformat% MBR disk3"]);
        assert!(build(Operation::ConvertPartitionStyle { disk: "disk3".into(), to: PartitionStyle::Gpt }).is_err());
        assert!(build(Operation::ConvertPartitionStyle { disk: "disk3".into(), to: PartitionStyle::Raw }).is_err());
        assert!(build(Operation::ConvertPartitionStyle { disk: "disk2".into(), to: PartitionStyle::Mbr }).is_err());

        let create = |name: &str, members: &[&str], level| {
            build(Operation::RaidCreate {
                kind: RaidKind::AppleRaid,
                level,
                name: name.into(),
                members: members.iter().map(|s| s.to_string()).collect(),
            })
        };
        let c = create("Mirror", &["disk3", "disk6"], RaidLevel::Raid1);
        // disk6 holds an idle HFS+ volume: allowed (the core lists it as data lost).
        assert_eq!(render(&c.unwrap()), vec!["diskutil appleRAID create mirror Mirror JHFS+ disk3 disk6"]);
        assert!(create("Mirror", &["disk3"], RaidLevel::Raid1).is_err());
        assert!(create("Mirror", &["disk3", "disk3"], RaidLevel::Raid1).is_err());
        assert!(create("Mirror", &["disk3", "disk7"], RaidLevel::Raid1).is_err());
        assert!(create("-bad", &["disk3", "disk6"], RaidLevel::Raid1).is_err());
        assert!(create("Mirror", &["disk3", "disk6"], RaidLevel::Raid5).is_err());
        assert!(build(Operation::RaidCreate {
            kind: RaidKind::Mdadm,
            level: RaidLevel::Raid1,
            name: "x".into(),
            members: vec!["disk3".into(), "disk6".into()],
        })
        .is_err());

        let c = build(Operation::RaidAddMember { set: "disk9".into(), disk: "disk3".into() }).unwrap();
        assert_eq!(render(&c), vec!["diskutil appleRAID add member disk3 disk9"]);
        // The missing member is removed by UUID, then the new disk is added.
        let c = build(Operation::RaidReplaceMember {
            set: "disk9".into(),
            old_member: "1A2B3C4D-0001-4E5F-8A6B-7C8D9E0F1A01".into(),
            new_disk: "disk3".into(),
        })
        .unwrap();
        assert_eq!(
            render(&c),
            vec![
                "diskutil appleRAID remove 1A2B3C4D-0001-4E5F-8A6B-7C8D9E0F1A01 disk9",
                "diskutil appleRAID add member disk3 disk9"
            ]
        );
        assert!(build(Operation::RaidReplaceMember {
            set: "disk9".into(),
            old_member: "/dev/disk99s1".into(),
            new_disk: "disk3".into(),
        })
        .is_err());
        assert!(build(Operation::RaidAddMember { set: "disk8".into(), disk: "disk3".into() }).is_err());
        assert!(matches!(
            build(Operation::RaidScrub { set: "disk9".into() }),
            Err(DiskError::Unsupported(_))
        ));
    }

    /// Finding: the elevated run re-identifies each target disk before the first write.
    #[test]
    fn writes_start_with_an_identity_guard() {
        let mut l = layout();
        l.disks[0].stable_id = Some("uuid:1111-2222".into());
        let c = MacCommandBuilder
            .build(&Operation::DeletePartition { partition: "disk2s2".into() }, &l)
            .unwrap();
        assert_eq!(c[0].program, "sh");
        assert_eq!(c[0].args[1], GUARD_SCRIPT);
        let size = l.disks[0].size_bytes.to_string();
        let model = l.disks[0].model.clone();
        assert_eq!(&c[0].args[2..], ["dirscape-guard", "/dev/disk2", &size, &model, "uuid", "1111-2222"]);
        assert!(c[1..].iter().all(|c| c.program == "diskutil"));
        // A disk image is checked against its image file.
        l.disks[0].stable_id = Some("image:/Users/x/a.dmg".into());
        let c = MacCommandBuilder
            .build(&Operation::DeletePartition { partition: "disk2s2".into() }, &l)
            .unwrap();
        assert_eq!(&c[0].args[6..], ["image", "/Users/x/a.dmg"]);
        // Mounting writes nothing and gets no guard.
        let c = MacCommandBuilder
            .build(&Operation::Mount { volume: "disk6s2".into(), mount_point: None }, &l)
            .unwrap();
        assert_eq!(c[0].program, "diskutil");
    }

    /// The guard script stops on a size or UUID difference (run on macOS only: it calls
    /// diskutil).
    #[cfg(target_os = "macos")]
    #[test]
    fn guard_script_stops_on_a_missing_disk() {
        let out = std::process::Command::new("sh")
            .args(["-c", GUARD_SCRIPT, "dirscape-guard", "/dev/disk999", "1", "x", "none", ""])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(97));
    }
}
