//! Safety engine: refusals, confirmation matching, plan rendering, staleness, action log.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dirscape_disk::actionlog::LogRecord;
use dirscape_disk::plan::FormatTarget;
use dirscape_disk::runner::{AlreadyElevated, PrefixElevation};
use dirscape_disk::*;

// ---------- fixtures ----------

struct Inv(Arc<Mutex<Layout>>);
impl DiskInventory for Inv {
    fn layout(&self) -> Result<Layout> {
        Ok(self.0.lock().unwrap().clone())
    }
}

/// Two deterministic commands per operation. The second carries the operation, so the fake
/// runner can make the change it describes appear in the inventory.
struct Builder;
impl CommandBuilder for Builder {
    fn build(&self, op: &Operation, _layout: &Layout) -> Result<Vec<CommandSpec>> {
        Ok(vec![
            CommandSpec::new("fake-tool", ["step1", &op.summary()]),
            CommandSpec::new("fake-tool", ["step2".to_string(), serde_json::to_string(op).unwrap()]),
        ])
    }
}

/// Records every command; after a successful `step2` it applies the operation to the shared
/// layout (when `apply` is set), the way a real disk would change.
struct Runner {
    rec: Arc<RecordingRunner>,
    layout: Arc<Mutex<Layout>>,
    apply: Arc<AtomicBool>,
}
impl CommandRunner for Runner {
    fn run(&self, cmd: &CommandSpec) -> Result<CommandOutput> {
        let out = self.rec.run(cmd)?;
        if out.success() && self.apply.load(Ordering::SeqCst)
            && let Some(i) = cmd.args.iter().position(|a| a == "step2")
        {
            let op: Operation = serde_json::from_str(&cmd.args[i + 1]).unwrap();
            apply(&mut self.layout.lock().unwrap(), &op);
        }
        Ok(out)
    }
}

fn apply(l: &mut Layout, op: &Operation) {
    match op {
        Operation::DeletePartition { partition } => {
            let mut gone = None;
            for d in &mut l.disks {
                if let Some(i) = d.partitions.iter().position(|p| &p.id == partition) {
                    gone = d.partitions.remove(i).volume_id;
                }
            }
            l.volumes.retain(|v| Some(&v.id) != gone.as_ref());
        }
        Operation::SetLabel { volume, label } => {
            l.volumes.iter_mut().find(|v| &v.id == volume).unwrap().label = label.clone();
        }
        Operation::CreatePartition { disk, .. } => {
            let d = l.disks.iter_mut().find(|d| &d.id == disk).unwrap();
            let n = d.partitions.len() as u32 + 1;
            d.partitions.push(part(&format!("{disk}{n}"), n, GIB, None));
        }
        Operation::ConvertPartitionStyle { disk, to } => {
            l.disks.iter_mut().find(|d| &d.id == disk).unwrap().partition_style = *to;
        }
        other => panic!("the fake runner does not model {other:?}"),
    }
}

fn disk(id: &str, model: &str, serial: &str, size: u64, parts: Vec<Partition>) -> Disk {
    Disk {
        id: id.into(),
        device_path: format!("/dev/{id}"),
        model: model.into(),
        serial: serial.into(),
        firmware: None,
        bus: Bus::Sata,
        media: MediaKind::Ssd,
        size_bytes: size,
        logical_sector_size: 512,
        physical_sector_size: 4096,
        partition_style: PartitionStyle::Gpt,
        is_system: false,
        is_boot: false,
        removable: false,
        partitions: parts,
        stable_id: None,
        content: DiskContent::Read,
    }
}

fn part(id: &str, n: u32, size: u64, vol: Option<&str>) -> Partition {
    Partition {
        id: id.into(),
        number: n,
        device_path: Some(format!("/dev/{id}")),
        offset_bytes: 1 << 20,
        size_bytes: size,
        type_id: None,
        type_name: None,
        name: None,
        volume_id: vol.map(Into::into),
    }
}

fn vol(id: &str, label: &str, mounts: &[&str], in_use: bool, disk: &str, size: u64, free: u64) -> Volume {
    Volume {
        id: id.into(),
        device_path: None,
        fs: Some(FsKind::Ext4),
        label: label.into(),
        mount_points: mounts.iter().map(|s| s.to_string()).collect(),
        drive_letter: None,
        size_bytes: size,
        free_bytes: Some(free),
        in_use,
        backing_disks: vec![disk.into()],
    }
}

const GIB: u64 = 1 << 30;

/// A layout whose mount points sit under `base`, a real directory, so protected paths resolve
/// the way they do on a live system: the OS path is `base` itself (on sda) and the data
/// directory is `base/data/dirscape` (on sdd).
fn layout_at(base: &Path) -> Layout {
    let m = |rel: &str| {
        if rel.is_empty() {
            base.to_string_lossy().into_owned()
        } else {
            base.join(rel).to_string_lossy().into_owned()
        }
    };
    let mut sys = disk("sda", "System SSD", "SYS000001", 512 * GIB, vec![part("sda1", 1, 500 * GIB, Some("root"))]);
    sys.is_system = true;
    sys.is_boot = true;
    let mut bootonly = disk("sdg", "Boot Stick", "BOOT9876", 16 * GIB, vec![]);
    bootonly.is_boot = true;
    Layout {
        disks: vec![
            sys,
            disk(
                "sdb",
                "WD Red 4TB",
                "WD-WX12AB34",
                4_000_787_030_016,
                vec![part("sdb1", 1, 2000 * GIB, Some("backup")), part("sdb2", 2, 1000 * GIB, Some("scratch"))],
            ),
            disk("sdc", "Samsung 870 EVO", "S5Y7NX0T123456Z", 1000 * GIB, vec![]),
            disk("sdd", "Data Disk", "DATA4444", 2000 * GIB, vec![part("sdd1", 1, 2000 * GIB, Some("datavol"))]),
            disk("sde", "Busy Disk", "BUSY5555", 2000 * GIB, vec![part("sde1", 1, 2000 * GIB, Some("busy"))]),
            disk("sdf", "No Serial", "   ", 8 * GIB, vec![]),
            bootonly,
            disk("sdh", "Tiny", "AB", 8 * GIB, vec![]),
            disk("sdi", "Spare SSD", "XYZ9999", 1000 * GIB, vec![]),
        ],
        volumes: vec![
            vol("root", "", &[&m("")], true, "sda", 500 * GIB, 100 * GIB),
            vol("backup", "BACKUP", &[&m("mnt/backup")], false, "sdb", 2000 * GIB, 500 * GIB),
            vol("scratch", "SCRATCH", &[], false, "sdb", 1000 * GIB, 999 * GIB),
            vol("datavol", "DATA", &[&m("data")], false, "sdd", 2000 * GIB, 1000 * GIB),
            vol("busy", "BUSY", &[&m("media/busy")], true, "sde", 2000 * GIB, 1000 * GIB),
        ],
        raid_sets: vec![],
        degraded: vec![],
    }
}

struct Fx {
    layout: Arc<Mutex<Layout>>,
    runner: Arc<RecordingRunner>,
    apply: Arc<AtomicBool>,
    log: ActionLog,
    mgr: DiskManager,
    base: PathBuf,
    _dir: tempfile::TempDir,
}

/// A temp directory standing in for the root of the file system, already resolved.
fn base_dir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(base.join("data")).unwrap();
    (dir, base)
}

fn fx_full(
    dir: tempfile::TempDir,
    base: PathBuf,
    l: impl FnOnce(&Path) -> Layout,
    elevation: Box<dyn Elevation>,
    data_dir: PathBuf,
) -> Fx {
    let layout = Arc::new(Mutex::new(l(&base)));
    let runner = Arc::new(RecordingRunner::new());
    let apply = Arc::new(AtomicBool::new(true));
    let log = ActionLog::new(base.join("logs").join("disk-actions.jsonl"));
    let safety = SafetyContext::with_paths(vec![base.clone()], data_dir).unwrap();
    let mgr = DiskManager::new(
        Box::new(Inv(layout.clone())),
        Box::new(Builder),
        Box::new(Runner { rec: runner.clone(), layout: layout.clone(), apply: apply.clone() }),
        elevation,
        safety,
        log.clone(),
    );
    Fx { layout, runner, apply, log, mgr, base, _dir: dir }
}

fn fx_with(edit: impl FnOnce(&mut Layout), elevation: Box<dyn Elevation>) -> Fx {
    let (dir, base) = base_dir();
    let data = base.join("data").join("dirscape");
    fx_full(
        dir,
        base,
        |b| {
            let mut l = layout_at(b);
            edit(&mut l);
            l
        },
        elevation,
        data,
    )
}

fn fx() -> Fx {
    fx_with(|_| {}, Box::new(AlreadyElevated))
}

fn edited(edit: impl FnOnce(&mut Layout)) -> Fx {
    fx_with(edit, Box::new(AlreadyElevated))
}

fn refusal(r: Result<Plan>) -> Refusal {
    match r {
        Err(DiskError::Refused(x)) => x,
        other => panic!("expected refusal, got {other:?}"),
    }
}

fn exec_refusal(r: Result<ExecutionReport>) -> Refusal {
    match r {
        Err(DiskError::Refused(x)) => x,
        other => panic!("expected refusal, got {other:?}"),
    }
}

// ---------- refusals ----------

#[test]
fn refuses_system_disk() {
    let f = fx();
    assert!(matches!(refusal(f.mgr.plan_delete_partition("sda1")), Refusal::SystemDisk { .. }));
    assert!(matches!(refusal(f.mgr.plan_unmount("root")), Refusal::SystemDisk { .. }));
}

#[test]
fn refuses_boot_disk() {
    let f = fx();
    assert!(matches!(
        refusal(f.mgr.plan_create_partition("sdg", None, None, None)),
        Refusal::BootDisk { .. }
    ));
}

#[test]
fn refuses_disk_holding_os_even_when_flags_are_wrong() {
    let f = edited(|l| {
        l.disks[0].is_system = false;
        l.disks[0].is_boot = false;
    });
    assert!(matches!(refusal(f.mgr.plan_delete_partition("sda1")), Refusal::HoldsOs { .. }));
}

#[test]
fn refuses_disk_holding_data_dir_by_longest_mount_prefix() {
    let f = fx();
    // base/data/dirscape lives on base/data (sdd), not on base (sda).
    assert!(matches!(
        refusal(f.mgr.plan_create_partition("sdd", None, None, None)),
        Refusal::HoldsDataDir { .. }
    ));
    // And sdc, holding neither, is fine.
    f.mgr.plan_create_partition("sdc", None, None, None).unwrap();
}

#[test]
fn refuses_disk_with_in_use_mounted_volume_for_destructive_ops_only() {
    let f = fx();
    assert!(matches!(refusal(f.mgr.plan_delete_partition("sde1")), Refusal::VolumeInUse { .. }));
    // Relabeling is not destructive.
    f.mgr.plan_set_label("busy", "BUSY2").unwrap();
}

#[test]
fn refuses_destroying_a_mounted_volume() {
    let f = fx();
    assert!(matches!(
        refusal(f.mgr.plan_delete_partition("sdb1")),
        Refusal::VolumeMounted { .. }
    ));
    assert!(matches!(
        refusal(f.mgr.plan_format(FormatTarget::Volume("backup".into()), FsKind::Exfat, "X", true)),
        Refusal::VolumeMounted { .. }
    ));
    // The unmounted partition on the same disk is fine.
    f.mgr.plan_delete_partition("sdb2").unwrap();
}

#[test]
fn refuses_convert_on_non_empty_disk() {
    let f = fx();
    assert!(matches!(
        refusal(f.mgr.plan_convert_partition_style("sdb", PartitionStyle::Mbr)),
        Refusal::DiskNotEmpty { .. } | Refusal::VolumeMounted { .. }
    ));
    let f = edited(|l| {
        l.volumes.retain(|v| v.id != "backup");
        l.disks[1].partitions.truncate(0);
        l.volumes.retain(|v| v.id != "scratch");
        l.disks[1].partitions.push(part("sdb9", 9, GIB, None));
    });
    assert!(matches!(
        refusal(f.mgr.plan_convert_partition_style("sdb", PartitionStyle::Mbr)),
        Refusal::DiskNotEmpty { .. }
    ));
    f.mgr.plan_convert_partition_style("sdc", PartitionStyle::Mbr).unwrap();
}

#[test]
fn fails_closed_when_os_volume_is_unknown() {
    let f = edited(|l| l.volumes.retain(|v| v.id != "root"));
    assert!(matches!(
        refusal(f.mgr.plan_create_partition("sdc", None, None, None)),
        Refusal::ProtectedPathUnresolved { .. }
    ));
}

#[test]
fn refuses_disk_without_serial_at_plan_time() {
    let f = fx();
    assert!(matches!(
        refusal(f.mgr.plan_create_partition("sdf", None, None, None)),
        Refusal::NoConfirmationToken { .. }
    ));
}

#[test]
fn raid_create_refuses_if_any_member_is_unsafe() {
    let f = fx();
    let r = f.mgr.plan_raid_create(RaidKind::Mdadm, RaidLevel::Raid1, "md0", &["sdc".into(), "sda".into()]);
    assert!(matches!(refusal(r), Refusal::SystemDisk { .. }));
}

// ---------- confirmation (accepted only through execute) ----------

/// Executes a fresh copy of the plan with `text`; true when it ran.
fn accepted(plan_for: impl Fn(&DiskManager) -> Plan, edit: impl Fn(&mut Layout) + Copy, text: &str) -> bool {
    let f = edited(edit);
    let plan = plan_for(&f.mgr);
    match f.mgr.execute(&plan, &Confirmation::new(text)) {
        Ok(rep) => {
            assert!(rep.succeeded);
            true
        }
        Err(DiskError::Refused(Refusal::ConfirmationMismatch { .. })) => {
            assert!(f.runner.calls().is_empty(), "{text:?} was refused but commands ran");
            false
        }
        Err(e) => panic!("{text:?}: {e:?}"),
    }
}

#[test]
fn confirmation_serial_tail_matching() {
    let f = fx();
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    assert_eq!(plan.confirm(), ConfirmKind::SerialTail);
    assert_eq!(plan.expected_confirmation().unwrap(), "AB34");
    let del = |m: &DiskManager| m.plan_delete_partition("sdb2").unwrap();
    for bad in ["", "AB3", "B34", "AB35", "WD-WX12AB34", "yes"] {
        assert!(!accepted(del, |_| {}, bad), "{bad:?} accepted");
    }
    for good in ["AB34", "ab34", "  Ab34\n"] {
        assert!(accepted(del, |_| {}, good), "{good:?} refused");
    }
}

#[test]
fn confirmation_short_serial_uses_whole_serial() {
    let f = fx();
    let plan = f.mgr.plan_create_partition("sdh", None, None, None).unwrap();
    assert_eq!(plan.expected_confirmation().unwrap(), "AB");
    assert!(accepted(|m| m.plan_create_partition("sdh", None, None, None).unwrap(), |_| {}, "ab"));
}

#[test]
fn confirmation_volume_label_for_volume_ops() {
    let f = fx();
    let plan = f.mgr.plan_set_label("scratch", "NEW").unwrap();
    assert_eq!(plan.confirm(), ConfirmKind::VolumeLabel);
    let relabel = |m: &DiskManager| m.plan_set_label("scratch", "NEW").unwrap();
    assert!(accepted(relabel, |_| {}, "scratch"));
    assert!(!accepted(relabel, |_| {}, "AB34"));
}

#[test]
fn confirmation_unlabeled_volume_falls_back_to_serial() {
    let unlabel = |l: &mut Layout| l.volumes.iter_mut().find(|v| v.id == "scratch").unwrap().label.clear();
    let f = edited(unlabel);
    let plan = f.mgr.plan_set_label("scratch", "NEW").unwrap();
    assert_eq!(plan.confirm(), ConfirmKind::SerialTail);
    assert_eq!(plan.expected_confirmation().unwrap(), "AB34");
    assert!(accepted(|m| m.plan_set_label("scratch", "NEW").unwrap(), unlabel, "AB34"));
}

#[test]
fn confirmation_multi_disk_needs_every_tail_in_order() {
    let f = fx();
    let plan = f
        .mgr
        .plan_raid_create(RaidKind::Mdadm, RaidLevel::Raid1, "md0", &["sdc".into(), "sdi".into()])
        .unwrap();
    assert_eq!(plan.expected_confirmation().unwrap(), "456Z 9999");
    for bad in ["9999 456Z", "456Z", "9999"] {
        let r = exec_refusal(f.mgr.execute(&plan, &Confirmation::new(bad)));
        assert!(matches!(r, Refusal::ConfirmationMismatch { .. }), "{bad:?}: {r:?}");
    }
    assert!(f.runner.calls().is_empty());
}

// ---------- rendering ----------

#[test]
fn plan_rendering_shows_disk_losses_commands_and_prompt() {
    let f = fx();
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    let text = plan.to_string();
    for needle in [
        "delete partition sdb2",
        "WD Red 4TB",
        "serial WD-WX12AB34",
        "4000787030016 bytes",
        "/dev/sdb",
        "DATA THAT WILL BE LOST",
        "partition 2",
        "\"SCRATCH\"",
        "ext4",
        "1.0 GiB used",
        "fake-tool step1 \"delete partition sdb2\"",
        "fake-tool step2",
        "Reversible: NO",
        "last 4 characters of the disk serial",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
    assert_eq!(plan.losses().len(), 1);
    assert_eq!(plan.losses()[0].used_bytes, Some(GIB));
    assert!(plan.destructive() && !plan.reversible());
}

#[test]
fn whole_disk_losses_list_every_partition() {
    let f = edited(|l| {
        // Unmount backup so sdb can be consumed by a RAID set.
        l.volumes.iter_mut().find(|v| v.id == "backup").unwrap().mount_points.clear();
        // sdc is known to be blank, so it adds no "unrecognized data" loss.
        l.disks[2].content = DiskContent::Blank;
    });
    let plan = f
        .mgr
        .plan_raid_create(RaidKind::Mdadm, RaidLevel::Raid1, "md0", &["sdb".into(), "sdc".into()])
        .unwrap();
    let vols: Vec<_> = plan.losses().iter().filter_map(|l| l.volume_id.clone()).collect();
    assert_eq!(vols, vec!["backup".to_string(), "scratch".to_string()]);
    assert_eq!(plan.used_bytes_lost(), 1500 * GIB + GIB);
    let text = plan.to_string();
    assert!(text.contains("Samsung 870 EVO") && text.contains("WD Red 4TB"));
    assert!(text.contains("each disk, in order"));
}

// ---------- execution ----------

#[test]
fn execute_runs_commands_and_logs_before_and_after() {
    let f = fx();
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    let rep = f.mgr.execute(&plan, &Confirmation::new("ab34")).unwrap();
    assert!(rep.succeeded);
    assert_eq!(f.runner.calls(), plan.commands());
    let recs = f.log.read_all().unwrap();
    assert_eq!(recs.len(), 2);
    match &recs[0] {
        LogRecord::Begin { plan: p, before, .. } => {
            assert_eq!(p.id(), plan.id());
            assert_eq!(before.disks.len(), 9);
        }
        r => panic!("{r:?}"),
    }
    match &recs[1] {
        LogRecord::End { succeeded, after, results, .. } => {
            assert!(succeeded);
            assert!(after.is_some());
            assert_eq!(results.len(), 2);
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn wrong_confirmation_runs_nothing_and_is_logged() {
    let f = fx();
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    let r = exec_refusal(f.mgr.execute(&plan, &Confirmation::new("1234")));
    assert!(matches!(r, Refusal::ConfirmationMismatch { .. }));
    assert!(f.runner.calls().is_empty());
    let recs = f.log.read_all().unwrap();
    assert!(matches!(recs.as_slice(), [LogRecord::Refused { .. }]));
}

#[test]
fn swapped_disk_between_plan_and_execute_is_refused() {
    let f = fx();
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    f.layout.lock().unwrap().disks[1].serial = "OTHER-DISK-9999".into();
    let r = exec_refusal(f.mgr.execute(&plan, &Confirmation::new("AB34")));
    assert!(matches!(r, Refusal::PlanStale { .. }), "{r:?}");
    assert!(f.runner.calls().is_empty());
}

#[test]
fn volume_mounted_after_planning_is_refused_at_execute() {
    let f = fx();
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    f.layout.lock().unwrap().volumes[2].mount_points.push("/mnt/scratch".into());
    let r = exec_refusal(f.mgr.execute(&plan, &Confirmation::new("AB34")));
    assert!(matches!(r, Refusal::VolumeMounted { .. }), "{r:?}");
    assert!(f.runner.calls().is_empty());
}

/// Plans are read-only outside the crate; a caller that wants to tamper has to go through
/// serialization, which is what these tests do.
fn tamper(plan: &Plan, edit: impl FnOnce(&mut serde_json::Value)) -> Plan {
    let mut v = serde_json::to_value(plan).unwrap();
    edit(&mut v);
    serde_json::from_value(v).unwrap()
}

#[test]
fn tampered_commands_are_refused() {
    let f = fx();
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    let plan = tamper(&plan, |v| {
        v["commands"][0] = serde_json::to_value(CommandSpec::new("dd", ["if=/dev/zero", "of=/dev/sda"])).unwrap();
    });
    let r = exec_refusal(f.mgr.execute(&plan, &Confirmation::new("AB34")));
    assert!(matches!(r, Refusal::PlanStale { .. }));
    assert!(f.runner.calls().is_empty());
}

#[test]
fn tampered_target_to_system_disk_is_refused() {
    let f = fx();
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    let plan = tamper(&plan, |v| {
        v["operation"] = serde_json::to_value(Operation::DeletePartition { partition: "sda1".into() }).unwrap();
    });
    let r = exec_refusal(f.mgr.execute(&plan, &Confirmation::new("AB34")));
    assert!(matches!(r, Refusal::SystemDisk { .. }), "{r:?}");
    assert!(f.runner.calls().is_empty());
}

#[test]
fn expired_plan_is_refused() {
    let f = fx();
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    let plan = tamper(&plan, |v| v["created_unix_ms"] = 1.into());
    let r = exec_refusal(f.mgr.execute(&plan, &Confirmation::new("AB34")));
    assert!(matches!(r, Refusal::PlanExpired { .. }));
}

#[test]
fn failing_command_stops_the_run_and_is_logged() {
    let f = fx();
    f.runner.push_output(CommandOutput::failed(5, "device busy\n"));
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    match f.mgr.execute(&plan, &Confirmation::new("AB34")) {
        Err(DiskError::CommandFailed { index, message, report }) => {
            assert_eq!(index, 0);
            assert_eq!(message, "device busy");
            assert!(!report.succeeded);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(f.runner.calls().len(), 1, "second command must not run");
    let recs = f.log.read_all().unwrap();
    assert!(matches!(&recs[1], LogRecord::End { succeeded: false, .. }));
}

#[test]
fn prefix_elevation_wraps_commands_but_logs_the_planned_ones() {
    let f = fx_with(|_| {}, Box::new(PrefixElevation::sudo_non_interactive()));
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    f.mgr.execute(&plan, &Confirmation::new("AB34")).unwrap();
    let calls = f.runner.calls();
    assert_eq!(calls[0].program, "sudo");
    assert_eq!(&calls[0].args[..3], &["-n", "--", "fake-tool"]);
    match &f.log.read_all().unwrap()[1] {
        LogRecord::End { results, .. } => assert_eq!(results[0].command, plan.commands()[0]),
        r => panic!("{r:?}"),
    }
}

#[test]
fn health_status_rules() {
    let mut h = HealthReport::default();
    assert_eq!(h.status(), HealthStatus::Unknown);
    h.wear_percent = Some(10);
    h.media_errors = Some(0);
    assert_eq!(h.status(), HealthStatus::Good);
    h.wear_percent = Some(93);
    assert_eq!(h.status(), HealthStatus::Warning);
    h.wear_percent = Some(10);
    h.pending_sectors = Some(1);
    assert_eq!(h.status(), HealthStatus::Warning);
    h.predicted_failure = Some(true);
    assert_eq!(h.status(), HealthStatus::Failing);
}

// ---------- disk identity (serials) ----------

#[test]
fn refuses_placeholder_serials() {
    for serial in ["To Be Filled By O.E.M.", "0000000000", "--------", "Default String", "Samsung 870 EVO"] {
        let f = edited(|l| l.disks[2].serial = serial.into());
        let r = refusal(f.mgr.plan_convert_partition_style("sdc", PartitionStyle::Mbr));
        assert!(matches!(r, Refusal::PlaceholderSerial { .. }), "{serial:?}: {r:?}");
    }
    assert!(dirscape_disk::safety::is_placeholder_serial("123456789", "x"));
    assert!(!dirscape_disk::safety::is_placeholder_serial("S5Y7NX0T123456Z", "Samsung 870 EVO"));
}

#[test]
fn refuses_duplicate_serials() {
    // Two bridges reporting the same serial: confirming "the last 4 characters" cannot tell
    // them apart, so neither may be written.
    let f = edited(|l| l.disks[8].serial = "s5y7nx0t123456z".into());
    let r = refusal(f.mgr.plan_convert_partition_style("sdc", PartitionStyle::Mbr));
    assert!(matches!(&r, Refusal::DuplicateSerial { other, .. } if other == "sdi"), "{r:?}");
    let r = refusal(f.mgr.plan_create_partition("sdi", None, None, None));
    assert!(matches!(&r, Refusal::DuplicateSerial { other, .. } if other == "sdc"), "{r:?}");
}

// ---------- unrecognized data ----------

#[test]
fn unrecognized_disk_contents_are_listed_as_lost() {
    let f = edited(|l| l.disks[2].partition_style = PartitionStyle::Raw);
    let plan = f.mgr.plan_create_partition("sdc", None, None, None).unwrap();
    let loss = plan
        .losses()
        .iter()
        .find(|l| l.label == dirscape_disk::plan::UNRECOGNIZED_DATA)
        .unwrap_or_else(|| panic!("no whole-disk loss in {:?}", plan.losses()));
    assert_eq!(loss.size_bytes, 1000 * GIB);
    assert!(plan.to_string().contains(dirscape_disk::plan::UNRECOGNIZED_DATA));
    assert!(plan.destructive());

    // A disk the backend proved blank loses nothing.
    let f = edited(|l| {
        l.disks[2].partition_style = PartitionStyle::Raw;
        l.disks[2].content = DiskContent::Blank;
    });
    assert!(f.mgr.plan_create_partition("sdc", None, None, None).unwrap().losses().is_empty());
}

#[test]
fn refuses_unknown_disk_that_was_not_read() {
    let f = edited(|l| {
        l.disks[2].partition_style = PartitionStyle::Unknown;
        l.disks[2].content = DiskContent::Unread;
    });
    let r = refusal(f.mgr.plan_convert_partition_style("sdc", PartitionStyle::Gpt));
    assert!(matches!(r, Refusal::DiskUnreadable { .. }), "{r:?}");
}

// ---------- degraded inventory ----------

#[test]
fn degraded_inventory_refuses_destructive_ops() {
    let f = edited(|l| l.degraded.push("CIM query failed: access denied".into()));
    let r = refusal(f.mgr.plan_delete_partition("sdb2"));
    assert!(matches!(&r, Refusal::InventoryDegraded { why } if why.contains("CIM")), "{r:?}");
    // Non-destructive work still plans.
    f.mgr.plan_set_label("scratch", "NEW").unwrap();
}

// ---------- protected paths ----------

/// A directory link: a symlink on Unix, a junction on Windows (no privilege needed).
fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let st = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "mklink /J failed");
    }
}

#[test]
fn protected_path_through_a_link_protects_the_disk_it_lands_on() {
    let (dir, base) = base_dir();
    let real = base.join("sdcmount").join("dirscape");
    std::fs::create_dir_all(&real).unwrap();
    let link = base.join("datalink");
    link_dir(&real, &link);
    let sdc_mount = base.join("sdcmount").to_string_lossy().into_owned();
    let f = fx_full(
        dir,
        base,
        |b| {
            let mut l = layout_at(b);
            l.volumes.push(vol("sdcvol", "C", &[&sdc_mount], false, "sdc", 1000 * GIB, GIB));
            l.disks[2].partitions.push(part("sdc1", 1, 1000 * GIB, Some("sdcvol")));
            l
        },
        Box::new(AlreadyElevated),
        link.clone(),
    );
    // As written, the link sits on the OS volume; resolved, it is on sdc.
    let r = refusal(f.mgr.plan_raid_create(RaidKind::Mdadm, RaidLevel::Raid1, "md0", &["sdc".into(), "sdi".into()]));
    assert!(matches!(&r, Refusal::HoldsDataDir { disk, .. } if disk == "sdc"), "{r:?}");
}

#[test]
fn dangling_protected_link_fails_closed() {
    let (dir, base) = base_dir();
    let real = base.join("target");
    std::fs::create_dir_all(&real).unwrap();
    let link = base.join("datalink");
    link_dir(&real, &link);
    let f = fx_full(dir, base, layout_at, Box::new(AlreadyElevated), link.clone());
    std::fs::remove_dir(&real).unwrap();
    let r = refusal(f.mgr.plan_create_partition("sdc", None, None, None));
    assert!(matches!(r, Refusal::ProtectedPathUnresolvable { .. }), "{r:?}");
}

#[test]
fn protected_path_case_follows_the_platform() {
    let f = edited(|l| {
        let d = l.volumes.iter_mut().find(|v| v.id == "datavol").unwrap();
        d.mount_points = vec![d.mount_points[0].to_uppercase()];
    });
    let r = f.mgr.plan_create_partition("sdd", None, None, None);
    if cfg!(any(windows, target_os = "macos")) {
        // DATA and data are the same directory here.
        assert!(matches!(refusal(r), Refusal::HoldsDataDir { .. }));
    } else {
        // On Linux they are different directories; the data dir is on the OS volume (sda).
        r.unwrap();
    }
    let _ = &f.base;
}

// ---------- construction ----------

#[test]
fn safety_context_rejects_an_empty_os_list() {
    let dir = tempfile::tempdir().unwrap();
    assert!(SafetyContext::with_paths(vec![], dir.path()).is_err());
    assert!(SafetyContext::with_paths(vec![PathBuf::new()], dir.path()).is_err());
    assert!(SafetyContext::with_paths(vec![dir.path().into()], "").is_err());
    let s = SafetyContext::with_paths(vec![dir.path().into()], dir.path().join("d")).unwrap();
    // A longer plan lifetime than the default is capped.
    let s = s.with_max_plan_age(std::time::Duration::from_secs(1 << 30));
    assert_eq!(s.max_plan_age(), SafetyContext::DEFAULT_MAX_PLAN_AGE);
}

// ---------- outcome ----------

#[test]
fn success_report_without_a_visible_change_is_not_trusted() {
    let f = fx();
    f.apply.store(false, Ordering::SeqCst); // the commands "succeed" but nothing changes
    let plan = f.mgr.plan_delete_partition("sdb2").unwrap();
    match f.mgr.execute(&plan, &Confirmation::new("AB34")) {
        Err(DiskError::OutcomeUnverified { detail, .. }) => assert!(detail.contains("still there"), "{detail}"),
        other => panic!("{other:?}"),
    }
    let recs = f.log.read_all().unwrap();
    assert!(matches!(&recs[1], LogRecord::End { succeeded: false, .. }));
    assert!(f.layout.lock().unwrap().find_partition("sdb2").is_some());
}
