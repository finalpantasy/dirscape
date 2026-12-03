//! Whole-backend tests over recorded `diskutil` output. They run on any OS: a
//! [`FixtureRunner`] answers the commands [`MacInventory`] issues, so nothing here touches a disk.
//!
//! The fixtures describe one Mac:
//! - `disk0` internal NVMe, holds the running system (APFS container `disk1`, volume `disk1s1s1`
//!   mounted at `/`, data volume `disk1s5`);
//! - `disk2` a GPT USB stick with a FAT32 and an ExFAT partition, hardware serial known;
//! - `disk3` a blank USB disk `system_profiler` does not know (no serial);
//! - `disk4` an AppleRAID mirror, degraded and rebuilding, built from `disk2s3` and `disk3s2`;
//! - `disk5` a mounted disk image (`scratch.dmg`).

use std::sync::Arc;

use super::diskutil::{parse_apfs_list, parse_applerai, parse_hdiutil_info, parse_list, parse_serials};
use super::inventory::{MacInventory, Snapshot, assemble};
use super::plistx::image_serial;
use crate::actionlog::ActionLog;
use crate::error::{DiskError, Result};
use crate::model::{Bus, FsKind, Layout, MemberState, PartitionStyle, RaidKind, RaidLevel};
use crate::error::Refusal;
use crate::plan::{Confirmation, Operation};
use crate::runner::{AlreadyElevated, CommandOutput, CommandRunner, CommandSpec};
use crate::safety::SafetyContext;
use crate::traits::{DiskHealth, DiskInventory, DiskOps, RaidStatus};

const LIST: &str = include_str!("fixtures/list.plist");
const APFS: &str = include_str!("fixtures/apfs_list.plist");
const RAID: &str = include_str!("fixtures/applerai_list.plist");
const HDIUTIL: &str = include_str!("fixtures/hdiutil_info.plist");
const SYSTEM_PROFILER: &str = include_str!("fixtures/system_profiler.json");

/// Answers the exact commands the inventory runs. Anything else exits 127, like a missing tool.
struct FixtureRunner;

impl FixtureRunner {
    fn info(id: &str) -> Option<&'static str> {
        Some(match id {
            "disk0" => include_str!("fixtures/info_disk0.plist"),
            "/" | "disk1s1s1" => include_str!("fixtures/info_disk1s1s1.plist"),
            "disk1s5" => include_str!("fixtures/info_disk1s5.plist"),
            "disk2" => include_str!("fixtures/info_disk2.plist"),
            "disk2s2" => include_str!("fixtures/info_disk2s2.plist"),
            "disk4" => include_str!("fixtures/info_disk4.plist"),
            "disk5" => include_str!("fixtures/info_disk5.plist"),
            "disk5s2" => include_str!("fixtures/info_disk5s2.plist"),
            _ => return None,
        })
    }
}

fn missing() -> CommandOutput {
    CommandOutput {
        status: Some(127),
        stdout: String::new(),
        stderr: "not in the fixtures".into(),
    }
}

impl CommandRunner for FixtureRunner {
    fn run(&self, cmd: &CommandSpec) -> Result<CommandOutput> {
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        Ok(match (cmd.program.as_str(), args.as_slice()) {
            ("diskutil", ["list", "-plist"]) => CommandOutput::ok(LIST),
            ("diskutil", ["apfs", "list", "-plist"]) => CommandOutput::ok(APFS),
            ("diskutil", ["appleRAID", "list", "-plist"]) => CommandOutput::ok(RAID),
            ("diskutil", ["info", "-plist", id]) => match Self::info(id) {
                Some(t) => CommandOutput::ok(t),
                None => CommandOutput {
                    status: Some(1),
                    stdout: String::new(),
                    stderr: format!("Could not find disk: {id}"),
                },
            },
            ("system_profiler", _) => CommandOutput::ok(SYSTEM_PROFILER),
            ("hdiutil", ["info", "-plist"]) => CommandOutput::ok(HDIUTIL),
            // /Volumes/SCRATCH has an open file; every other mount proves it has none.
            ("lsof", [.., "--", mount]) => {
                if *mount == "/Volumes/SCRATCH" {
                    CommandOutput::ok("812\n")
                } else {
                    CommandOutput {
                        status: Some(1),
                        stdout: String::new(),
                        stderr: String::new(),
                    }
                }
            }
            _ => missing(),
        })
    }
}

fn inventory() -> MacInventory {
    MacInventory::with_runner(Arc::new(FixtureRunner))
}

fn layout() -> Layout {
    inventory().layout().expect("fixture layout")
}

fn snapshot() -> Snapshot {
    inventory().snapshot().expect("fixture snapshot")
}

// ---------------------------------------------------------------------------------------------
// Parsers
// ---------------------------------------------------------------------------------------------

#[test]
fn list_lists_every_disk_with_its_partitions_and_volumes() {
    let list = parse_list(LIST).unwrap();
    let ids: Vec<&str> = list.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, ["disk0", "disk1", "disk2", "disk3", "disk4", "disk5"]);
    let d0 = &list[0];
    assert_eq!(d0.partitions.len(), 2);
    assert!(d0.size > 200_000_000_000);
    let synthesized = &list[1];
    assert!(synthesized.apfs_volumes.len() >= 5, "{:?}", synthesized.apfs_volumes);
    assert!(synthesized.partitions.iter().all(|p| !p.id.is_empty()));
}

#[test]
fn apfs_list_maps_container_to_its_physical_store() {
    let c = parse_apfs_list(APFS).unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].reference, "disk1");
    assert!(c[0].stores.iter().any(|s| s == "disk0s2"), "{:?}", c[0]);
    assert!(c[0].volumes.iter().any(|v| v.id == "disk1s1"));
}

#[test]
fn applerai_list_reads_members_and_rebuild() {
    let sets = parse_applerai(RAID);
    assert_eq!(sets.len(), 1);
    let s = &sets[0];
    assert_eq!(s.device.as_deref(), Some("disk4"));
    assert!(s.members.len() >= 2);
    assert_eq!(s.rebuild_percent, Some(42.5));
}

#[test]
fn hdiutil_maps_every_node_of_an_image_to_its_file() {
    let images = parse_hdiutil_info(HDIUTIL);
    assert_eq!(
        images.get("disk5").map(String::as_str),
        Some("/private/tmp/dirscape-test/scratch.dmg")
    );
    assert!(!images.contains_key("disk5s2"), "only whole disks are keyed");
}

#[test]
fn system_profiler_serials_are_keyed_by_whole_disk() {
    let serials = parse_serials(SYSTEM_PROFILER);
    assert_eq!(serials.get("disk0").map(String::as_str), Some("C02H1234ABCD5678"));
    assert!(serials.contains_key("disk2"), "{serials:?}");
    assert!(!serials.contains_key("disk3"));
}

#[test]
fn garbage_is_an_error_not_a_panic() {
    assert!(parse_list("not a plist").is_err());
    assert!(parse_list("").is_err());
    assert!(parse_apfs_list("<plist/>").is_ok() || parse_apfs_list("<plist/>").is_err());
    assert!(parse_applerai("garbage").is_empty());
    assert!(parse_hdiutil_info("garbage").is_empty());
    assert!(parse_serials("{").is_empty());
}

// ---------------------------------------------------------------------------------------------
// Assembled layout
// ---------------------------------------------------------------------------------------------

#[test]
fn internal_disk_is_system_and_boot() {
    let l = layout();
    let d = l.disk("disk0").expect("disk0");
    assert!(d.is_system, "{d:?}");
    assert!(d.is_boot, "{d:?}");
    assert_eq!(d.bus, Bus::Nvme);
    assert_eq!(d.serial, "C02H1234ABCD5678");
    assert_eq!(d.device_path, "/dev/disk0");
    assert!(!d.removable);
}

#[test]
fn usb_stick_has_its_hardware_serial_and_is_not_system() {
    let l = layout();
    let d = l.disk("disk2").expect("disk2");
    assert!(!d.is_system && !d.is_boot, "{d:?}");
    assert_eq!(d.bus, Bus::Usb);
    assert!(!d.serial.is_empty());
    assert_eq!(d.serial_tail(4).unwrap().len(), 4);
}

#[test]
fn a_disk_nothing_can_name_has_no_serial_and_cannot_be_confirmed() {
    let l = layout();
    let d = l.disk("disk3").expect("disk3");
    assert_eq!(d.serial, "", "{d:?}");
    assert!(d.serial_tail(4).is_none());
}

#[test]
fn disk_image_gets_a_serial_from_its_path() {
    let l = layout();
    let d = l.disk("disk5").expect("disk5");
    assert_eq!(d.serial, image_serial("/private/tmp/dirscape-test/scratch.dmg"));
    assert!(d.serial.starts_with("image-"));
    assert_eq!(d.bus, Bus::Virtual);
}

#[test]
fn synthesized_and_raid_disks_are_not_physical_disks() {
    let l = layout();
    assert!(l.disk("disk1").is_none(), "APFS container must not be a Disk");
    assert!(l.disk("disk4").is_none(), "AppleRAID set must not be a Disk");
    assert_eq!(l.disks.len(), 4, "{:?}", l.disks.iter().map(|d| &d.id).collect::<Vec<_>>());
}

#[test]
fn root_volume_is_owned_by_the_system_disk_and_in_use() {
    let l = layout();
    let root = l
        .volumes
        .iter()
        .find(|v| v.mount_points.iter().any(|m| m == "/"))
        .expect("a volume mounted at /");
    assert_eq!(root.id, "disk1s1");
    assert!(root.in_use);
    assert_eq!(root.fs, Some(FsKind::Apfs));
    assert_eq!(root.backing_disks, ["disk0"]);
}

#[test]
fn volumes_report_open_files_from_lsof() {
    let l = layout();
    let data = l.volumes.iter().find(|v| v.label == "DATA").expect("DATA");
    assert!(!data.in_use, "lsof proved nothing is open: {data:?}");
    let scratch = l.volumes.iter().find(|v| v.label == "SCRATCH").expect("SCRATCH");
    assert!(scratch.in_use, "lsof listed a process: {scratch:?}");
}

#[test]
fn apfs_container_backs_onto_the_physical_disk() {
    let l = layout();
    let set = l.raid_set("disk1").expect("container set");
    assert_eq!(set.kind, RaidKind::ApfsContainer);
    assert!(set.members.iter().any(|m| m.disk_id.as_deref() == Some("disk0")), "{set:?}");
    assert!(!set.needs_attention());
}

#[test]
fn applerai_mirror_is_degraded_and_rebuilding() {
    let l = layout();
    let set = l.raid_set("disk4").expect("mirror");
    assert_eq!(set.level, RaidLevel::Raid1);
    assert!(set.degraded);
    assert!(set.needs_attention());
    assert_eq!(set.rebuild_progress, Some(42.5));
    assert!(set.members.iter().any(|m| m.state == MemberState::Rebuilding), "{set:?}");
    assert!(set.members.iter().any(|m| m.state == MemberState::Active), "{set:?}");
    assert_eq!(set.volume_ids, ["disk4"]);
}

#[test]
fn raid_status_trait_returns_the_same_sets() {
    let sets = inventory().raid_sets().unwrap();
    let ids: Vec<&str> = sets.iter().map(|s| s.id.as_str()).collect();
    assert!(ids.contains(&"disk1") && ids.contains(&"disk4"), "{ids:?}");
}

#[test]
fn assemble_is_deterministic() {
    let s = snapshot();
    assert_eq!(assemble(&s), assemble(&s));
}

#[test]
fn a_failed_info_call_degrades_one_item_not_the_inventory() {
    let mut s = snapshot();
    s.infos.remove("disk2");
    s.infos.remove("disk2s2");
    let l = assemble(&s);
    assert!(l.disk("disk2").is_some());
}


#[test]
fn diskutil_failure_is_an_unsupported_error() {
    struct Broken;
    impl CommandRunner for Broken {
        fn run(&self, _: &CommandSpec) -> Result<CommandOutput> {
            Ok(missing())
        }
    }
    let inv = MacInventory::with_runner(Arc::new(Broken));
    assert!(matches!(inv.layout(), Err(DiskError::Unsupported(_))));
}

// ---------------------------------------------------------------------------------------------
// Health
// ---------------------------------------------------------------------------------------------

#[test]
fn health_uses_the_diskutil_verdict_when_smartctl_is_absent() {
    let r = inventory().health("disk0").unwrap();
    assert_eq!(r.predicted_failure, Some(false));
    assert_eq!(r.source, "diskutil-smart");
}

#[test]
fn health_of_a_disk_with_no_smart_is_unsupported_not_healthy() {
    assert!(matches!(inventory().health("disk2"), Err(DiskError::Unsupported(_))));
}

#[test]
fn health_refuses_partitions_and_unknown_ids() {
    assert!(matches!(inventory().health("disk0s2"), Err(DiskError::NotFound(_))));
    assert!(matches!(inventory().health("disk99"), Err(DiskError::NotFound(_))));
    assert!(inventory().health("-rf").is_err());
}

// ---------------------------------------------------------------------------------------------
// Through the core safety engine
// ---------------------------------------------------------------------------------------------

fn manager() -> (crate::traits::DiskManager, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let safety = SafetyContext::with_paths(
        vec!["/".into(), "/System/Volumes/Data".into()],
        dir.path().join("data"),
    ).unwrap();
    let log = ActionLog::new(dir.path().join("actions.log"));
    let m = super::manager_with(
        inventory(),
        Box::new(FixtureRunner),
        Box::new(AlreadyElevated),
        safety,
        log,
    );
    (m, dir)
}

#[test]
fn the_safety_engine_refuses_to_touch_the_system_disk() {
    let (m, _dir) = manager();
    for partition in ["disk0s1", "disk0s2"] {
        let err = m.plan(Operation::DeletePartition { partition: partition.into() }).unwrap_err();
        assert!(
            matches!(err, DiskError::Refused(Refusal::SystemDisk { ref disk }) if disk == "disk0"),
            "{partition}: {err:?}"
        );
    }
    let err = m
        .plan(Operation::ConvertPartitionStyle { disk: "disk0".into(), to: PartitionStyle::Mbr })
        .unwrap_err();
    assert!(matches!(err, DiskError::Refused(_)), "{err:?}");
}

#[test]
fn a_disk_without_a_serial_cannot_be_planned_for_destruction() {
    let (m, _dir) = manager();
    let err = m.plan(Operation::DeletePartition { partition: "disk3s1".into() }).unwrap_err();
    assert!(
        matches!(err, DiskError::Refused(Refusal::NoConfirmationToken { ref disk }) if disk == "disk3"),
        "{err:?}"
    );
}

#[test]
fn a_usb_stick_plans_with_the_serial_tail_and_a_diskutil_command() {
    let (m, _dir) = manager();
    let plan = m.plan(Operation::DeletePartition { partition: "disk2s1".into() }).unwrap();
    assert!(plan.destructive);
    let tail = layout().disk("disk2").unwrap().serial_tail(4).unwrap();
    assert_eq!(plan.expected_confirmation().unwrap(), tail);
    // The elevated identity guard first, then diskutil only.
    assert_eq!(plan.commands[0].program, "sh", "{:?}", plan.commands);
    assert_eq!(plan.commands[0].args[3], "/dev/disk2");
    assert!(plan.commands[1..].iter().all(|c| c.program == "diskutil"), "{:?}", plan.commands);
    // A wrong confirmation is refused before anything runs.
    let err = m.execute(&plan, &Confirmation::new("nope")).unwrap_err();
    assert!(matches!(err, DiskError::Refused(Refusal::ConfirmationMismatch { .. })), "{err:?}");
}

/// Same machine, but `lsof` finds no open file anywhere.
struct NothingOpen;

impl CommandRunner for NothingOpen {
    fn run(&self, cmd: &CommandSpec) -> Result<CommandOutput> {
        if cmd.program == "lsof" {
            return Ok(CommandOutput { status: Some(1), ..Default::default() });
        }
        FixtureRunner.run(cmd)
    }
}

fn manager_over(runner: Arc<dyn CommandRunner>) -> (crate::traits::DiskManager, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let m = super::manager_with(
        MacInventory::with_runner(runner),
        Box::new(FixtureRunner),
        Box::new(AlreadyElevated),
        SafetyContext::with_paths(
            vec!["/".into(), "/System/Volumes/Data".into()],
            dir.path().join("data"),
        ).unwrap(),
        ActionLog::new(dir.path().join("actions.log")),
    );
    (m, dir)
}

#[test]
fn a_disk_image_is_confirmed_by_the_tail_of_its_path_hash() {
    let (m, _dir) = manager_over(Arc::new(NothingOpen));
    let plan = m.plan(Operation::DeletePartition { partition: "disk5s1".into() }).unwrap();
    let serial = image_serial("/private/tmp/dirscape-test/scratch.dmg");
    assert_eq!(plan.expected_confirmation().unwrap(), serial[serial.len() - 4..]);
}

#[test]
fn a_disk_with_an_open_file_is_refused() {
    let (m, _dir) = manager();
    let err = m.plan(Operation::DeletePartition { partition: "disk5s1".into() }).unwrap_err();
    assert!(
        matches!(err, DiskError::Refused(Refusal::VolumeInUse { ref disk, .. }) if disk == "disk5"),
        "{err:?}"
    );
}

#[test]
fn raid_members_in_use_cannot_be_deleted() {
    let (m, _dir) = manager();
    assert!(m.plan(Operation::DeletePartition { partition: "disk3s2".into() }).is_err());
}

struct Fixed(Layout);

impl DiskInventory for Fixed {
    fn layout(&self) -> Result<Layout> {
        Ok(self.0.clone())
    }
}

#[test]
fn if_no_volume_owns_root_everything_is_refused() {
    let mut l = layout();
    for v in &mut l.volumes {
        v.mount_points.retain(|m| m != "/");
    }
    let dir = tempfile::tempdir().unwrap();
    let m = crate::traits::DiskManager::new(
        Box::new(Fixed(l)),
        Box::new(super::MacCommandBuilder),
        Box::new(FixtureRunner),
        Box::new(AlreadyElevated),
        SafetyContext::with_paths(
            vec!["/".into(), "/System/Volumes/Data".into()],
            dir.path().join("data"),
        ).unwrap(),
        ActionLog::new(dir.path().join("actions.log")),
    );
    let err = m.plan(Operation::DeletePartition { partition: "disk2s1".into() }).unwrap_err();
    assert!(
        matches!(err, DiskError::Refused(Refusal::ProtectedPathUnresolved { .. })),
        "{err:?}"
    );
}
