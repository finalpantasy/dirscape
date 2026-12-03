//! Backend traits and the one [`DiskOps`] implementation, [`DiskManager`].
//!
//! A per-OS backend implements the read side ([`DiskInventory`], [`DiskHealth`], [`RaidStatus`])
//! and a [`CommandBuilder`] that maps an [`Operation`] to OS tool invocations. It does not
//! implement [`DiskOps`]: [`DiskManager`] wraps the backend and owns planning, safety checks,
//! confirmation, elevation, running and logging, so the safety contract is written once.

use serde::{Deserialize, Serialize};

use crate::actionlog::{ActionLog, LogRecord, now_unix_ms};
use crate::error::{DiskError, Refusal, Result};
use crate::model::{
    Disk, DiskId, FsKind, HealthReport, Layout, PartitionStyle, RaidKind, RaidLevel, RaidSet,
};
use crate::plan::{
    ConfirmKind, Confirmation, FormatTarget, Operation, Plan, Scope, TargetDisk, TargetVolume,
    resolve,
};
use crate::runner::{CommandResult, CommandRunner, CommandSpec, Elevation};
use crate::safety::{SafetyContext, same_plan};

/// Read-only inventory. Safe to expose to agents and MCP.
pub trait DiskInventory: Send + Sync {
    /// One consistent snapshot of disks, volumes and RAID sets.
    fn layout(&self) -> Result<Layout>;

    fn list(&self) -> Result<Vec<Disk>> {
        Ok(self.layout()?.disks)
    }

    fn get(&self, id: &str) -> Result<Disk> {
        self.layout()?
            .disks
            .into_iter()
            .find(|d| d.id == id)
            .ok_or_else(|| DiskError::NotFound(format!("disk {id}")))
    }
}

/// Read-only SMART / NVMe health. Safe to expose to agents and MCP.
pub trait DiskHealth: Send + Sync {
    fn health(&self, disk: &str) -> Result<HealthReport>;
}

/// Read-only RAID / pool status. Safe to expose to agents and MCP.
pub trait RaidStatus: Send + Sync {
    fn raid_sets(&self) -> Result<Vec<RaidSet>>;
}

/// Per-OS mapping from an operation to the exact commands. Must be deterministic for the same
/// operation and layout: execute rebuilds the commands and refuses when they differ from the
/// plan the user confirmed.
pub trait CommandBuilder: Send + Sync {
    /// Return [`DiskError::Unsupported`] for operations this OS or tool set cannot do.
    fn build(&self, op: &Operation, layout: &Layout) -> Result<Vec<CommandSpec>>;
}

/// What happened when a plan ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionReport {
    pub plan_id: String,
    pub succeeded: bool,
    pub results: Vec<CommandResult>,
    pub before: Layout,
    pub after: Option<Layout>,
}

/// Plan, then confirm, then run. Never exposed to MCP or `--agent` automation.
pub trait DiskOps {
    /// Build a plan for any operation. Refusals come back as [`DiskError::Refused`].
    fn plan(&self, op: Operation) -> Result<Plan>;

    /// Run a plan the user saw. `confirmation` must match [`Plan::expected_confirmation`].
    fn execute(&self, plan: &Plan, confirmation: &Confirmation) -> Result<ExecutionReport>;

    fn plan_create_partition(
        &self,
        disk: &str,
        size_bytes: Option<u64>,
        fs: Option<FsKind>,
        label: Option<&str>,
    ) -> Result<Plan> {
        self.plan(Operation::CreatePartition {
            disk: disk.into(),
            size_bytes,
            fs,
            label: label.map(Into::into),
        })
    }
    fn plan_delete_partition(&self, partition: &str) -> Result<Plan> {
        self.plan(Operation::DeletePartition {
            partition: partition.into(),
        })
    }
    fn plan_resize_partition(&self, partition: &str, new_size_bytes: u64) -> Result<Plan> {
        self.plan(Operation::ResizePartition {
            partition: partition.into(),
            new_size_bytes,
        })
    }
    fn plan_format(&self, target: FormatTarget, fs: FsKind, label: &str, quick: bool) -> Result<Plan> {
        self.plan(Operation::Format {
            target,
            fs,
            label: label.into(),
            quick,
        })
    }
    fn plan_set_label(&self, volume: &str, label: &str) -> Result<Plan> {
        self.plan(Operation::SetLabel {
            volume: volume.into(),
            label: label.into(),
        })
    }
    fn plan_mount(&self, volume: &str, mount_point: Option<&str>) -> Result<Plan> {
        self.plan(Operation::Mount {
            volume: volume.into(),
            mount_point: mount_point.map(Into::into),
        })
    }
    fn plan_unmount(&self, volume: &str) -> Result<Plan> {
        self.plan(Operation::Unmount {
            volume: volume.into(),
        })
    }
    fn plan_assign_drive_letter(&self, volume: &str, letter: char) -> Result<Plan> {
        self.plan(Operation::AssignDriveLetter {
            volume: volume.into(),
            letter: letter.to_ascii_uppercase(),
        })
    }
    fn plan_convert_partition_style(&self, disk: &str, to: PartitionStyle) -> Result<Plan> {
        self.plan(Operation::ConvertPartitionStyle {
            disk: disk.into(),
            to,
        })
    }
    fn plan_raid_create(
        &self,
        kind: RaidKind,
        level: RaidLevel,
        name: &str,
        members: &[DiskId],
    ) -> Result<Plan> {
        self.plan(Operation::RaidCreate {
            kind,
            level,
            name: name.into(),
            members: members.to_vec(),
        })
    }
    fn plan_raid_add_member(&self, set: &str, disk: &str) -> Result<Plan> {
        self.plan(Operation::RaidAddMember {
            set: set.into(),
            disk: disk.into(),
        })
    }
    fn plan_raid_replace_member(&self, set: &str, old_member: &str, new_disk: &str) -> Result<Plan> {
        self.plan(Operation::RaidReplaceMember {
            set: set.into(),
            old_member: old_member.into(),
            new_disk: new_disk.into(),
        })
    }
    fn plan_raid_scrub(&self, set: &str) -> Result<Plan> {
        self.plan(Operation::RaidScrub { set: set.into() })
    }
}

/// The safety engine wrapped around a backend. The fields are private: the only way to run a
/// command through it is [`DiskOps::execute`] with a plan it built and a typed confirmation, and
/// the [`SafetyContext`] it holds can only come from that type's validating constructors.
///
/// ```compile_fail
/// fn swap(m: &mut dirscape_disk::DiskManager, s: dirscape_disk::SafetyContext) {
///     m.safety = s; // private field
/// }
/// ```
pub struct DiskManager {
    inventory: Box<dyn DiskInventory>,
    builder: Box<dyn CommandBuilder>,
    runner: Box<dyn CommandRunner>,
    elevation: Box<dyn Elevation>,
    safety: SafetyContext,
    log: ActionLog,
}

impl DiskManager {
    /// The read-only inventory this manager plans against.
    pub fn inventory(&self) -> &dyn DiskInventory {
        self.inventory.as_ref()
    }

    /// The refusal rules in force (read-only).
    pub fn safety(&self) -> &SafetyContext {
        &self.safety
    }

    /// The action log every execution writes to.
    pub fn action_log(&self) -> &ActionLog {
        &self.log
    }

    pub fn new(
        inventory: Box<dyn DiskInventory>,
        builder: Box<dyn CommandBuilder>,
        runner: Box<dyn CommandRunner>,
        elevation: Box<dyn Elevation>,
        safety: SafetyContext,
        log: ActionLog,
    ) -> Self {
        Self {
            inventory,
            builder,
            runner,
            elevation,
            safety,
            log,
        }
    }

    fn plan_with(&self, op: Operation, layout: &Layout, id: String, created: u64) -> Result<Plan> {
        let resolved = resolve(&op, layout)?;
        self.safety.check(&op, &resolved, layout)?;
        let commands = self.builder.build(&op, layout)?;
        if commands.is_empty() {
            return Err(DiskError::Invalid(
                "the backend produced no commands for this operation".into(),
            ));
        }
        let targets: Vec<TargetDisk> = resolved
            .targets
            .iter()
            .filter_map(|id| layout.disk(id))
            .map(|d| TargetDisk {
                id: d.id.clone(),
                device_path: d.device_path.clone(),
                model: d.model.clone(),
                serial: d.serial.trim().to_string(),
                size_bytes: d.size_bytes,
            })
            .collect();
        let target_volume = resolved
            .target_volume
            .as_deref()
            .and_then(|id| layout.volume(id))
            .map(|v| TargetVolume {
                id: v.id.clone(),
                label: v.label.clone(),
                display_name: v.display_name(),
            });
        let label_ok = target_volume
            .as_ref()
            .is_some_and(|v| !v.label.trim().is_empty());
        let confirm = if resolved.scope == Scope::Volume && label_ok {
            ConfirmKind::VolumeLabel
        } else {
            ConfirmKind::SerialTail
        };
        let plan = Plan {
            id,
            created_unix_ms: created,
            summary: op.summary(),
            destructive: op.destructive(),
            reversible: op.reversible(),
            operation: op,
            targets,
            target_volume,
            losses: resolved.losses,
            commands,
            confirm,
        };
        // Fail at plan time when the plan could never be confirmed.
        plan.expected_confirmation()?;
        Ok(plan)
    }

    fn refuse(&self, plan: &Plan, refusal: Refusal, layout: Option<&Layout>) -> DiskError {
        let _ = self.log.append(&LogRecord::Refused {
            unix_ms: now_unix_ms(),
            plan_id: plan.id.clone(),
            summary: plan.summary.clone(),
            refusal: refusal.clone(),
            layout: layout.cloned().map(Box::new),
        });
        DiskError::Refused(refusal)
    }
}

impl DiskOps for DiskManager {
    fn plan(&self, op: Operation) -> Result<Plan> {
        let layout = self.inventory.layout()?;
        let now = now_unix_ms();
        let id = format!("{:x}{:04x}", now, std::process::id() & 0xffff);
        self.plan_with(op, &layout, id, now)
    }

    fn execute(&self, plan: &Plan, confirmation: &Confirmation) -> Result<ExecutionReport> {
        let before = self.inventory.layout()?;

        let age_ms = now_unix_ms().saturating_sub(plan.created_unix_ms);
        let max = self.safety.max_plan_age();
        if u128::from(age_ms) > max.as_millis() {
            return Err(self.refuse(
                plan,
                Refusal::PlanExpired {
                    max_age_secs: max.as_secs(),
                },
                Some(&before),
            ));
        }

        // Rebuild against the fresh layout: re-runs every refusal rule and the command builder.
        let fresh = match self.plan_with(
            plan.operation.clone(),
            &before,
            plan.id.clone(),
            plan.created_unix_ms,
        ) {
            Ok(p) => p,
            Err(DiskError::Refused(r)) => return Err(self.refuse(plan, r, Some(&before))),
            Err(DiskError::NotFound(what)) => {
                return Err(self.refuse(
                    plan,
                    Refusal::PlanStale {
                        detail: format!("{what} is gone"),
                    },
                    Some(&before),
                ));
            }
            Err(e) => return Err(e),
        };
        if let Err(r) = same_plan(plan, &fresh) {
            return Err(self.refuse(plan, r, Some(&before)));
        }
        if let Err(r) = plan.check_confirmation(confirmation) {
            return Err(self.refuse(plan, r, Some(&before)));
        }

        // Nothing runs unless the begin record is on disk.
        self.log.append(&LogRecord::Begin {
            unix_ms: now_unix_ms(),
            plan: Box::new(plan.clone()),
            before: Box::new(before.clone()),
        })?;

        let run = self
            .elevation
            .run_elevated(&fresh.commands, self.runner.as_ref());
        let after = self.inventory.layout();
        let (results, mut error) = match run {
            Ok(r) => (r, None),
            Err(e) => (Vec::new(), Some(e.to_string())),
        };
        let reported_ok = error.is_none()
            && results.len() == fresh.commands.len()
            && results.iter().all(|r| r.output.success());
        // The elevated side's report is not trusted on its own: a fresh inventory must show the
        // change before the run counts as a success.
        let mut unverified = None;
        if reported_ok {
            let check = match &after {
                Ok(a) => verify_outcome(&plan.operation, &before, a),
                Err(e) => Err(format!("the disks could not be read after the run: {e}")),
            };
            if let Err(detail) = check {
                error = Some(format!("outcome not verified: {detail}"));
                unverified = Some(detail);
            }
        }
        let after = after.ok();
        let succeeded = reported_ok && unverified.is_none();
        self.log.append(&LogRecord::End {
            unix_ms: now_unix_ms(),
            plan_id: plan.id.clone(),
            succeeded,
            results: results.clone(),
            after: after.clone().map(Box::new),
            error: error.clone(),
        })?;

        let report = ExecutionReport {
            plan_id: plan.id.clone(),
            succeeded,
            results,
            before,
            after,
        };
        if succeeded {
            return Ok(report);
        }
        if let Some(detail) = unverified {
            return Err(DiskError::OutcomeUnverified {
                detail,
                report: Box::new(report),
            });
        }
        if let Some(e) = error {
            return Err(DiskError::Elevation(e));
        }
        let index = report.results.len().saturating_sub(1);
        let message = report
            .results
            .last()
            .map(|r| {
                let msg = r.output.stderr.trim();
                if msg.is_empty() {
                    format!("exit status {:?}", r.output.status)
                } else {
                    msg.to_string()
                }
            })
            .unwrap_or_else(|| "no command ran".into());
        Err(DiskError::CommandFailed {
            index,
            message,
            report: Box::new(report),
        })
    }
}

/// Does `after` show what `op` was meant to do? Checked against a fresh inventory after every
/// run, so a helper that reports success without doing the work (or a forged result) is caught.
pub(crate) fn verify_outcome(
    op: &Operation,
    before: &Layout,
    after: &Layout,
) -> std::result::Result<(), String> {
    let volume_of_partition = |l: &Layout, pid: &str| {
        l.find_partition(pid)
            .and_then(|(_, p)| p.volume_id.clone())
            .and_then(|v| l.volume(&v).cloned())
    };
    match op {
        Operation::CreatePartition { disk, .. } => {
            let was = before.disk(disk).map_or(0, |d| d.partitions.len());
            let now = after
                .disk(disk)
                .ok_or_else(|| format!("disk {disk} is gone"))?
                .partitions
                .len();
            if now > was {
                Ok(())
            } else {
                Err(format!("disk {disk} still has {now} partitions"))
            }
        }
        Operation::DeletePartition { partition } => {
            let Some((d, p)) = before.find_partition(partition) else {
                return Ok(());
            };
            let still = after.disk(&d.id).is_some_and(|a| {
                a.partitions
                    .iter()
                    .any(|q| q.number == p.number && q.offset_bytes == p.offset_bytes)
            });
            if still {
                Err(format!("partition {partition} is still there"))
            } else {
                Ok(())
            }
        }
        Operation::ResizePartition {
            partition,
            new_size_bytes,
        } => {
            let (_, p) = after
                .find_partition(partition)
                .ok_or_else(|| format!("partition {partition} is gone"))?;
            // Backends align sizes; anything within 1 MiB of the request counts.
            if p.size_bytes.abs_diff(*new_size_bytes) <= 1 << 20 {
                Ok(())
            } else {
                Err(format!(
                    "partition {partition} is {} bytes, not {new_size_bytes}",
                    p.size_bytes
                ))
            }
        }
        Operation::Format { target, fs, .. } => {
            let v = match target {
                FormatTarget::Volume(id) => after.volume(id).cloned().or_else(|| {
                    // The volume id can change when a file system is recreated; follow the
                    // partition that held it.
                    before
                        .disks
                        .iter()
                        .flat_map(|d| d.partitions.iter())
                        .find(|p| p.volume_id.as_deref() == Some(id.as_str()))
                        .and_then(|p| volume_of_partition(after, &p.id))
                }),
                FormatTarget::Partition(pid) => volume_of_partition(after, pid),
            };
            match v.and_then(|v| v.fs) {
                Some(got) if &got == fs => Ok(()),
                Some(got) => Err(format!("the file system is {got}, not {fs}")),
                None => Err(format!("no {fs} file system is visible on the target")),
            }
        }
        Operation::SetLabel { volume, label } => {
            let v = after
                .volume(volume)
                .ok_or_else(|| format!("volume {volume} is gone"))?;
            if v.label.trim().eq_ignore_ascii_case(label.trim()) {
                Ok(())
            } else {
                Err(format!("the label is {:?}, not {label:?}", v.label))
            }
        }
        Operation::Mount { volume, .. } => match after.volume(volume) {
            Some(v) if v.is_mounted() => Ok(()),
            _ => Err(format!("volume {volume} is not mounted")),
        },
        Operation::Unmount { volume } => match after.volume(volume) {
            Some(v) if v.is_mounted() => Err(format!("volume {volume} is still mounted")),
            _ => Ok(()),
        },
        Operation::AssignDriveLetter { volume, letter } => match after.volume(volume) {
            Some(v) if v.drive_letter == Some(*letter) => Ok(()),
            _ => Err(format!("volume {volume} does not have drive letter {letter}:")),
        },
        Operation::ConvertPartitionStyle { disk, to } => {
            let d = after
                .disk(disk)
                .ok_or_else(|| format!("disk {disk} is gone"))?;
            if d.partition_style == *to {
                Ok(())
            } else {
                Err(format!("disk {disk} is {:?}, not {to:?}", d.partition_style))
            }
        }
        Operation::RaidCreate { members, .. } => {
            let found = after.raid_sets.iter().any(|s| {
                members.iter().all(|m| {
                    s.members.iter().any(|x| x.disk_id.as_deref() == Some(m.as_str()))
                })
            });
            if found {
                Ok(())
            } else {
                Err("no RAID set with all the planned members is visible".into())
            }
        }
        Operation::RaidAddMember { set, disk }
        | Operation::RaidReplaceMember {
            set,
            new_disk: disk,
            ..
        } => {
            let s = after
                .raid_set(set)
                .ok_or_else(|| format!("RAID set {set} is gone"))?;
            if s.members.iter().any(|m| m.disk_id.as_deref() == Some(disk.as_str())) {
                Ok(())
            } else {
                Err(format!("disk {disk} is not a member of {set}"))
            }
        }
        Operation::RaidScrub { .. } => Ok(()),
    }
}
