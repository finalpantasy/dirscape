//! Plans: what will happen, to which disk, what is lost, and the exact commands.
//!
//! A [`Plan`] is built by [`crate::DiskManager`] from an [`Operation`], a fresh
//! [`Layout`] and the backend's [`crate::CommandBuilder`]. Losses are computed here, from the
//! layout, never by a backend, so every OS lists them the same way.
//!
//! Rendering (`Display`) is the text the CLI prints and the UI shows before asking for the
//! confirmation. It always contains: the operation, every target disk with model, serial and
//! exact size, every partition and volume that will be lost with used bytes, every command,
//! whether it can be undone, and what to type.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{DiskError, Refusal, Result};
use crate::model::{
    DiskContent, DiskId, FsKind, Layout, PartitionId, PartitionStyle, RaidKind, RaidLevel,
    VolumeId, human_bytes,
};
use crate::runner::CommandSpec;

/// A partition or the volume on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatTarget {
    Volume(VolumeId),
    Partition(PartitionId),
}

/// Every change the disk manager can make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Operation {
    /// New partition in free space. `size_bytes: None` means all free space.
    CreatePartition {
        disk: DiskId,
        size_bytes: Option<u64>,
        fs: Option<FsKind>,
        label: Option<String>,
    },
    DeletePartition {
        partition: PartitionId,
    },
    /// Grow or shrink a partition and its file system.
    ResizePartition {
        partition: PartitionId,
        new_size_bytes: u64,
    },
    Format {
        target: FormatTarget,
        fs: FsKind,
        label: String,
        quick: bool,
    },
    SetLabel {
        volume: VolumeId,
        label: String,
    },
    Mount {
        volume: VolumeId,
        mount_point: Option<String>,
    },
    Unmount {
        volume: VolumeId,
    },
    AssignDriveLetter {
        volume: VolumeId,
        letter: char,
    },
    /// MBR to GPT or back. Only on a disk with no partitions.
    ConvertPartitionStyle {
        disk: DiskId,
        to: PartitionStyle,
    },
    RaidCreate {
        kind: RaidKind,
        level: RaidLevel,
        name: String,
        members: Vec<DiskId>,
    },
    RaidAddMember {
        set: String,
        disk: DiskId,
    },
    RaidReplaceMember {
        set: String,
        /// Member device as [`crate::RaidMember::device`] names it.
        old_member: String,
        new_disk: DiskId,
    },
    RaidScrub {
        set: String,
    },
}

impl Operation {
    /// Writes to a partition table, a file system or RAID metadata.
    pub fn destructive(&self) -> bool {
        !matches!(
            self,
            Operation::SetLabel { .. }
                | Operation::Mount { .. }
                | Operation::Unmount { .. }
                | Operation::AssignDriveLetter { .. }
                | Operation::RaidScrub { .. }
        )
    }

    /// Can be undone by another operation without losing data.
    pub fn reversible(&self) -> bool {
        matches!(
            self,
            Operation::CreatePartition { .. }
                | Operation::SetLabel { .. }
                | Operation::Mount { .. }
                | Operation::Unmount { .. }
                | Operation::AssignDriveLetter { .. }
                | Operation::ConvertPartitionStyle { .. }
                | Operation::RaidScrub { .. }
        )
    }

    /// Short human description.
    pub fn summary(&self) -> String {
        match self {
            Operation::CreatePartition {
                disk,
                size_bytes,
                fs,
                label,
            } => {
                let size = size_bytes.map_or("all free space".to_string(), human_bytes);
                let fs = fs.as_ref().map_or(String::new(), |f| format!(", format {f}"));
                let label = label
                    .as_deref()
                    .map_or(String::new(), |l| format!(", label \"{l}\""));
                format!("create partition on disk {disk} ({size}{fs}{label})")
            }
            Operation::DeletePartition { partition } => format!("delete partition {partition}"),
            Operation::ResizePartition {
                partition,
                new_size_bytes,
            } => format!(
                "resize partition {partition} to {} ({new_size_bytes} bytes)",
                human_bytes(*new_size_bytes)
            ),
            Operation::Format {
                target,
                fs,
                label,
                quick,
            } => {
                let t = match target {
                    FormatTarget::Volume(v) => format!("volume {v}"),
                    FormatTarget::Partition(p) => format!("partition {p}"),
                };
                let q = if *quick { "quick " } else { "full " };
                format!("{q}format {t} as {fs}, label \"{label}\"")
            }
            Operation::SetLabel { volume, label } => {
                format!("set label of volume {volume} to \"{label}\"")
            }
            Operation::Mount {
                volume,
                mount_point,
            } => match mount_point {
                Some(m) => format!("mount volume {volume} at {m}"),
                None => format!("mount volume {volume}"),
            },
            Operation::Unmount { volume } => format!("unmount volume {volume}"),
            Operation::AssignDriveLetter { volume, letter } => {
                format!("assign drive letter {letter}: to volume {volume}")
            }
            Operation::ConvertPartitionStyle { disk, to } => {
                format!("convert disk {disk} partition style to {to:?}")
            }
            Operation::RaidCreate {
                kind,
                level,
                name,
                members,
            } => format!(
                "create {kind:?} {level:?} set \"{name}\" from disks {}",
                members.join(", ")
            ),
            Operation::RaidAddMember { set, disk } => format!("add disk {disk} to RAID set {set}"),
            Operation::RaidReplaceMember {
                set,
                old_member,
                new_disk,
            } => format!("replace member {old_member} of RAID set {set} with disk {new_disk}"),
            Operation::RaidScrub { set } => format!("scrub RAID set {set}"),
        }
    }
}

/// Identity of a target disk as shown to the user. Re-checked at execute time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetDisk {
    pub id: DiskId,
    pub device_path: String,
    pub model: String,
    pub serial: String,
    pub size_bytes: u64,
}

/// The volume a volume-only operation acts on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetVolume {
    pub id: VolumeId,
    pub label: String,
    pub display_name: String,
}

/// One partition and/or volume whose data will be lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loss {
    pub disk_id: DiskId,
    pub partition_id: Option<PartitionId>,
    pub partition_number: Option<u32>,
    pub volume_id: Option<VolumeId>,
    pub volume_name: Option<String>,
    pub fs: Option<FsKind>,
    pub label: String,
    pub size_bytes: u64,
    /// `None` when the backend cannot tell (unmounted or unknown file system): treat as full.
    pub used_bytes: Option<u64>,
}

impl Loss {
    /// Stable key for comparing loss lists (ignores used bytes, which change all the time).
    pub(crate) fn key(&self) -> (String, Option<String>, Option<String>) {
        (
            self.disk_id.clone(),
            self.partition_id.clone(),
            self.volume_id.clone(),
        )
    }
}

/// What the user must type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmKind {
    /// Last 4 serial characters of every target disk, in plan order, separated by spaces.
    SerialTail,
    /// The target volume's label.
    VolumeLabel,
}

/// What the user typed. No other way to authorize an execution exists, and it is only checked
/// inside [`crate::DiskOps::execute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation(String);

impl Confirmation {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Number of serial characters the user types.
pub const SERIAL_TAIL_LEN: usize = 4;

/// Which operations confirm by volume label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Disk,
    Volume,
}

/// A plan as built by [`crate::DiskManager`]. Read-only outside this crate: the fields can only
/// be read through the accessors. A plan that was saved and edited (it deserializes) is still
/// rebuilt from a fresh inventory and compared at execute time, so an edit is refused there.
///
/// ```compile_fail
/// fn tamper(p: &mut dirscape_disk::Plan) {
///     p.commands.clear(); // private field
/// }
/// ```
///
/// A confirmation is checked only inside [`crate::DiskOps::execute`]:
///
/// ```compile_fail
/// fn pre_check(p: &dirscape_disk::Plan, c: &dirscape_disk::Confirmation) {
///     let _ = p.check_confirmation(c); // not public
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub(crate) id: String,
    pub(crate) created_unix_ms: u64,
    pub(crate) operation: Operation,
    pub(crate) summary: String,
    pub(crate) targets: Vec<TargetDisk>,
    pub(crate) target_volume: Option<TargetVolume>,
    pub(crate) losses: Vec<Loss>,
    pub(crate) commands: Vec<CommandSpec>,
    pub(crate) destructive: bool,
    pub(crate) reversible: bool,
    pub(crate) confirm: ConfirmKind,
}

impl Plan {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn created_unix_ms(&self) -> u64 {
        self.created_unix_ms
    }
    pub fn operation(&self) -> &Operation {
        &self.operation
    }
    pub fn summary(&self) -> &str {
        &self.summary
    }
    pub fn targets(&self) -> &[TargetDisk] {
        &self.targets
    }
    pub fn target_volume(&self) -> Option<&TargetVolume> {
        self.target_volume.as_ref()
    }
    pub fn losses(&self) -> &[Loss] {
        &self.losses
    }
    pub fn commands(&self) -> &[CommandSpec] {
        &self.commands
    }
    pub fn destructive(&self) -> bool {
        self.destructive
    }
    pub fn reversible(&self) -> bool {
        self.reversible
    }
    pub fn confirm(&self) -> ConfirmKind {
        self.confirm
    }

    /// The exact text the user must type.
    pub fn expected_confirmation(&self) -> std::result::Result<String, Refusal> {
        match self.confirm {
            ConfirmKind::VolumeLabel => Ok(self
                .target_volume
                .as_ref()
                .map(|v| v.label.trim().to_string())
                .unwrap_or_default()),
            ConfirmKind::SerialTail => {
                let mut parts = Vec::new();
                for t in &self.targets {
                    let s = t.serial.trim();
                    if s.is_empty() {
                        return Err(Refusal::NoConfirmationToken { disk: t.id.clone() });
                    }
                    let chars: Vec<char> = s.chars().collect();
                    let start = chars.len().saturating_sub(SERIAL_TAIL_LEN);
                    parts.push(chars[start..].iter().collect::<String>());
                }
                Ok(parts.join(" "))
            }
        }
    }

    /// Human hint for the prompt (does not reveal more than the plan already shows).
    pub fn confirmation_hint(&self) -> String {
        match self.confirm {
            ConfirmKind::VolumeLabel => "the volume label".to_string(),
            ConfirmKind::SerialTail if self.targets.len() > 1 => format!(
                "the last {SERIAL_TAIL_LEN} serial characters of each disk, in order, separated by spaces"
            ),
            ConfirmKind::SerialTail => {
                format!("the last {SERIAL_TAIL_LEN} characters of the disk serial")
            }
        }
    }

    /// Whether `c` is the text this plan asks for. Display only: it authorizes nothing, and
    /// [`crate::DiskOps::execute`] checks again together with every other safety rule.
    pub fn confirmation_matches(&self, c: &Confirmation) -> bool {
        self.check_confirmation(c).is_ok()
    }

    /// Exact match after trimming, collapsing inner whitespace and ignoring ASCII case. Only
    /// [`crate::DiskOps::execute`] calls this.
    pub(crate) fn check_confirmation(&self, c: &Confirmation) -> std::result::Result<(), Refusal> {
        let expected = self.expected_confirmation()?;
        if expected.is_empty() {
            // A volume op with an empty label is turned into SerialTail at build time; this is
            // a belt-and-braces guard.
            return Err(Refusal::ConfirmationMismatch {
                expected_hint: self.confirmation_hint(),
            });
        }
        if normalize(&c.0) == normalize(&expected) {
            Ok(())
        } else {
            Err(Refusal::ConfirmationMismatch {
                expected_hint: self.confirmation_hint(),
            })
        }
    }

    /// Total bytes known to be in use on everything that will be lost.
    pub fn used_bytes_lost(&self) -> u64 {
        self.losses.iter().filter_map(|l| l.used_bytes).sum()
    }
}

fn normalize(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "PLAN {}: {}", self.id, self.summary)?;
        for t in &self.targets {
            writeln!(
                f,
                "  Disk {}: {}  serial {}  {} ({} bytes)  {}",
                t.id,
                t.model,
                if t.serial.is_empty() {
                    "(none)"
                } else {
                    &t.serial
                },
                human_bytes(t.size_bytes),
                t.size_bytes,
                t.device_path
            )?;
        }
        if let Some(v) = &self.target_volume {
            let label = if v.label.is_empty() {
                "(no label)".to_string()
            } else {
                format!("\"{}\"", v.label)
            };
            writeln!(f, "  Volume {}: {}  label {}", v.id, v.display_name, label)?;
        }
        if self.losses.is_empty() {
            writeln!(f, "  Data lost: none")?;
        } else {
            writeln!(
                f,
                "  DATA THAT WILL BE LOST ({} known in use):",
                human_bytes(self.used_bytes_lost())
            )?;
            for l in &self.losses {
                let part = match (&l.partition_number, &l.partition_id) {
                    (Some(n), _) => format!("partition {n}"),
                    (None, Some(p)) => format!("partition {p}"),
                    (None, None) => "whole disk".to_string(),
                };
                let vol = match &l.volume_name {
                    Some(n) => {
                        let fs = l.fs.as_ref().map_or("unknown fs".to_string(), |f| f.to_string());
                        let label = if l.label.is_empty() {
                            String::new()
                        } else {
                            format!(" \"{}\"", l.label)
                        };
                        format!(" -> volume {n}{label} {fs}")
                    }
                    None if !l.label.is_empty() => format!(" -> {}", l.label),
                    None => String::new(),
                };
                let used = l
                    .used_bytes
                    .map_or("used unknown (treat as full)".to_string(), |u| {
                        format!("{} used", human_bytes(u))
                    });
                writeln!(
                    f,
                    "    disk {} {part}{vol}, {} total, {used}",
                    l.disk_id,
                    human_bytes(l.size_bytes)
                )?;
            }
        }
        writeln!(f, "  Commands (run elevated, in order):")?;
        for (i, c) in self.commands.iter().enumerate() {
            writeln!(f, "    {}. {}", i + 1, c.render())?;
            if let Some(stdin) = &c.stdin {
                for line in stdin.lines() {
                    writeln!(f, "         | {line}")?;
                }
            }
        }
        writeln!(
            f,
            "  Reversible: {}",
            if self.reversible { "yes" } else { "NO" }
        )?;
        write!(f, "  To run it, type {}.", self.confirmation_hint())
    }
}

/// Resolved targets and losses for an operation against a layout.
pub(crate) struct Resolved {
    pub targets: Vec<DiskId>,
    pub target_volume: Option<VolumeId>,
    pub losses: Vec<Loss>,
    pub scope: Scope,
}

fn not_found(what: &str, id: &str) -> DiskError {
    DiskError::NotFound(format!("{what} {id}"))
}

/// Everything on `disk`: each partition with its volume, plus volumes backed by the disk that no
/// partition names (whole-disk file systems, spanned RAID/LVM volumes).
pub(crate) fn disk_losses(layout: &Layout, disk: &str) -> Vec<Loss> {
    let mut out = Vec::new();
    let Some(d) = layout.disk(disk) else {
        return out;
    };
    let mut seen = Vec::new();
    for p in &d.partitions {
        let v = p.volume_id.as_deref().and_then(|id| layout.volume(id));
        if let Some(v) = v {
            seen.push(v.id.clone());
        }
        out.push(partition_loss(d.id.clone(), Some(p), v));
    }
    for v in layout.volumes_on_disk(disk) {
        if !seen.contains(&v.id) {
            out.push(partition_loss(d.id.clone(), None, Some(v)));
        }
    }
    out
}

/// Label of the loss listed for a disk whose contents could not be proven empty.
pub const UNRECOGNIZED_DATA: &str = "entire disk contents (unrecognized data)";

/// The whole disk as one loss, for a disk that is about to get a new partition table or become a
/// RAID member while nothing on it was recognized and it is not provably blank. `None` when the
/// disk is known to be blank or the layout already lists what is on it.
pub(crate) fn unrecognized_loss(layout: &Layout, disk: &str) -> Option<Loss> {
    let d = layout.disk(disk)?;
    if d.content == DiskContent::Blank {
        return None;
    }
    if !d.partitions.is_empty() || layout.volumes_on_disk(disk).next().is_some() {
        return None;
    }
    Some(Loss {
        disk_id: d.id.clone(),
        partition_id: None,
        partition_number: None,
        volume_id: None,
        volume_name: None,
        fs: None,
        label: UNRECOGNIZED_DATA.to_string(),
        size_bytes: d.size_bytes,
        used_bytes: None,
    })
}

/// [`disk_losses`] plus the whole-disk loss when nothing on the disk was recognized.
fn wipe_losses(layout: &Layout, disk: &str) -> Vec<Loss> {
    let mut out = disk_losses(layout, disk);
    out.extend(unrecognized_loss(layout, disk));
    out
}

fn partition_loss(
    disk_id: DiskId,
    p: Option<&crate::model::Partition>,
    v: Option<&crate::model::Volume>,
) -> Loss {
    Loss {
        disk_id,
        partition_id: p.map(|p| p.id.clone()),
        partition_number: p.map(|p| p.number),
        volume_id: v.map(|v| v.id.clone()),
        volume_name: v.map(|v| v.display_name()),
        fs: v.and_then(|v| v.fs.clone()),
        label: v.map(|v| v.label.clone()).unwrap_or_default(),
        size_bytes: p.map_or_else(|| v.map_or(0, |v| v.size_bytes), |p| p.size_bytes),
        used_bytes: v.and_then(|v| v.used_bytes()),
    }
}

fn volume_targets(layout: &Layout, volume: &str) -> Result<(Vec<DiskId>, VolumeId)> {
    let v = layout
        .volume(volume)
        .ok_or_else(|| not_found("volume", volume))?;
    if v.backing_disks.is_empty() {
        return Err(DiskError::Invalid(format!(
            "volume {volume} has no known backing disk; the backend must report one"
        )));
    }
    Ok((v.backing_disks.clone(), v.id.clone()))
}

pub(crate) fn resolve(op: &Operation, layout: &Layout) -> Result<Resolved> {
    let disk_exists = |id: &str| -> Result<()> {
        layout
            .disk(id)
            .map(|_| ())
            .ok_or_else(|| not_found("disk", id))
    };
    Ok(match op {
        Operation::CreatePartition { disk, .. } => {
            disk_exists(disk)?;
            // No partition table yet: the backend writes a new one over whatever is there.
            let no_table = layout.disk(disk).is_some_and(|d| {
                matches!(d.partition_style, PartitionStyle::Raw | PartitionStyle::Unknown)
            });
            Resolved {
                targets: vec![disk.clone()],
                target_volume: None,
                losses: if no_table {
                    unrecognized_loss(layout, disk).into_iter().collect()
                } else {
                    vec![]
                },
                scope: Scope::Disk,
            }
        }
        Operation::DeletePartition { partition } => {
            let (d, p) = layout
                .find_partition(partition)
                .ok_or_else(|| not_found("partition", partition))?;
            let v = p.volume_id.as_deref().and_then(|id| layout.volume(id));
            Resolved {
                targets: vec![d.id.clone()],
                target_volume: None,
                losses: vec![partition_loss(d.id.clone(), Some(p), v)],
                scope: Scope::Disk,
            }
        }
        Operation::ResizePartition {
            partition,
            new_size_bytes,
        } => {
            let (d, p) = layout
                .find_partition(partition)
                .ok_or_else(|| not_found("partition", partition))?;
            if *new_size_bytes == 0 {
                return Err(DiskError::Invalid("new size is zero".into()));
            }
            if let Some(used) = p
                .volume_id
                .as_deref()
                .and_then(|id| layout.volume(id))
                .and_then(|v| v.used_bytes())
                && *new_size_bytes < used
            {
                return Err(DiskError::Invalid(format!(
                    "new size {} is smaller than the {} in use",
                    human_bytes(*new_size_bytes),
                    human_bytes(used)
                )));
            }
            Resolved {
                targets: vec![d.id.clone()],
                target_volume: None,
                losses: vec![],
                scope: Scope::Disk,
            }
        }
        Operation::Format { target, .. } => match target {
            FormatTarget::Volume(vid) => {
                let (targets, vid) = volume_targets(layout, vid)?;
                let v = layout.volume(&vid);
                let p = layout.disks.iter().find_map(|d| {
                    d.partitions
                        .iter()
                        .find(|p| p.volume_id.as_deref() == Some(vid.as_str()))
                        .map(|p| (d, p))
                });
                let loss = match p {
                    Some((d, p)) => partition_loss(d.id.clone(), Some(p), v),
                    None => partition_loss(targets[0].clone(), None, v),
                };
                Resolved {
                    targets,
                    target_volume: Some(vid),
                    losses: vec![loss],
                    scope: Scope::Volume,
                }
            }
            FormatTarget::Partition(pid) => {
                let (d, p) = layout
                    .find_partition(pid)
                    .ok_or_else(|| not_found("partition", pid))?;
                let v = p.volume_id.as_deref().and_then(|id| layout.volume(id));
                Resolved {
                    targets: vec![d.id.clone()],
                    target_volume: None,
                    losses: vec![partition_loss(d.id.clone(), Some(p), v)],
                    scope: Scope::Disk,
                }
            }
        },
        Operation::SetLabel { volume, .. }
        | Operation::Mount { volume, .. }
        | Operation::Unmount { volume }
        | Operation::AssignDriveLetter { volume, .. } => {
            let (targets, vid) = volume_targets(layout, volume)?;
            Resolved {
                targets,
                target_volume: Some(vid),
                losses: vec![],
                scope: Scope::Volume,
            }
        }
        Operation::ConvertPartitionStyle { disk, .. } => {
            disk_exists(disk)?;
            Resolved {
                targets: vec![disk.clone()],
                target_volume: None,
                losses: unrecognized_loss(layout, disk).into_iter().collect(),
                scope: Scope::Disk,
            }
        }
        Operation::RaidCreate { members, .. } => {
            if members.is_empty() {
                return Err(DiskError::Invalid("a RAID set needs at least one disk".into()));
            }
            let mut uniq = members.clone();
            uniq.sort();
            uniq.dedup();
            if uniq.len() != members.len() {
                return Err(DiskError::Invalid("a disk is listed twice".into()));
            }
            let mut losses = Vec::new();
            for m in members {
                disk_exists(m)?;
                losses.extend(wipe_losses(layout, m));
            }
            Resolved {
                targets: members.clone(),
                target_volume: None,
                losses,
                scope: Scope::Disk,
            }
        }
        Operation::RaidAddMember { set, disk } => {
            layout.raid_set(set).ok_or_else(|| not_found("RAID set", set))?;
            disk_exists(disk)?;
            Resolved {
                targets: vec![disk.clone()],
                target_volume: None,
                losses: wipe_losses(layout, disk),
                scope: Scope::Disk,
            }
        }
        Operation::RaidReplaceMember {
            set,
            old_member,
            new_disk,
        } => {
            let s = layout.raid_set(set).ok_or_else(|| not_found("RAID set", set))?;
            if !s.members.iter().any(|m| &m.device == old_member) {
                return Err(not_found("RAID member", old_member));
            }
            disk_exists(new_disk)?;
            Resolved {
                targets: vec![new_disk.clone()],
                target_volume: None,
                losses: wipe_losses(layout, new_disk),
                scope: Scope::Disk,
            }
        }
        Operation::RaidScrub { set } => {
            let s = layout.raid_set(set).ok_or_else(|| not_found("RAID set", set))?;
            let mut targets: Vec<DiskId> =
                s.members.iter().filter_map(|m| m.disk_id.clone()).collect();
            targets.sort();
            targets.dedup();
            if targets.is_empty() {
                return Err(DiskError::Invalid(format!(
                    "RAID set {set} has no member with a known disk"
                )));
            }
            Resolved {
                targets,
                target_volume: None,
                losses: vec![],
                scope: Scope::Disk,
            }
        }
    })
}
