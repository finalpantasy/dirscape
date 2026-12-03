//! Tests that use the real machine. They only read: no destructive operation is ever executed,
//! and a `RecordingRunner` proves nothing was handed to a process.

use std::sync::Arc;

use super::*;
use crate::error::Refusal;
use crate::model::{Bus, FsKind, HealthStatus, PartitionStyle};
use crate::plan::FormatTarget;
use crate::runner::{AlreadyElevated, RecordingRunner};
use crate::traits::DiskOps;

struct Shared(Arc<RecordingRunner>);
impl CommandRunner for Shared {
    fn run(&self, cmd: &CommandSpec) -> Result<CommandOutput> {
        self.0.run(cmd)
    }
}

/// Serves one real snapshot again and again, so a test plans many operations without paying
/// for a new inventory (about four seconds) each time.
struct Snapshot(Layout);
impl DiskInventory for Snapshot {
    fn layout(&self) -> Result<Layout> {
        Ok(self.0.clone())
    }
}

fn manager_over(layout: Layout) -> (DiskManager, Arc<RecordingRunner>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(RecordingRunner::new());
    let m = DiskManager::new(
        Box::new(Snapshot(layout)),
        Box::new(WindowsBackend::native_only()),
        Box::new(Shared(runner.clone())),
        Box::new(AlreadyElevated),
        SafetyContext::new(dir.path().join("data")).unwrap(),
        ActionLog::new(dir.path().join("log.jsonl")),
    );
    (m, runner, dir)
}

#[test]
fn inventory_finds_the_system_disk_and_is_consistent() {
    let layout = WindowsBackend::new().layout().expect("inventory");
    assert!(!layout.disks.is_empty(), "no disks found");

    let system: Vec<_> = layout.disks.iter().filter(|d| d.is_system).collect();
    assert!(!system.is_empty(), "no disk is marked is_system");

    // The Windows directory lives on a volume backed by a system disk.
    let root = std::env::var("SystemRoot").unwrap().to_ascii_uppercase();
    let os_vol = layout
        .volumes
        .iter()
        .filter(|v| {
            v.mount_points
                .iter()
                .any(|m| root.starts_with(&m.to_ascii_uppercase()))
        })
        .max_by_key(|v| v.mount_points.iter().map(String::len).max())
        .expect("a volume holds %SystemRoot%");
    assert!(os_vol.in_use);
    assert!(
        os_vol
            .backing_disks
            .iter()
            .all(|b| layout.disk(b).is_some_and(|d| d.is_system && d.is_boot)),
        "OS volume disks must be system and boot: {:?}",
        os_vol.backing_disks
    );

    for d in &layout.disks {
        eprintln!(
            "{} {:?} serial={:?} {:?}/{:?} {} bytes {:?} system={} boot={} parts={}",
            d.id,
            d.model,
            d.serial,
            d.bus,
            d.media,
            d.size_bytes,
            d.partition_style,
            d.is_system,
            d.is_boot,
            d.partitions.len()
        );
        assert!(d.size_bytes > 0, "{} has no size", d.id);
        assert!(!d.model.is_empty(), "{} has no model", d.id);
        assert!(!d.serial.is_empty(), "{} has no serial or unique id", d.id);
        assert!(d.logical_sector_size >= 512);
        let mut last_end = 0;
        for p in &d.partitions {
            assert!(p.offset_bytes >= last_end, "{} partitions overlap", d.id);
            assert!(p.offset_bytes + p.size_bytes <= d.size_bytes, "{} partition past the end", d.id);
            last_end = p.offset_bytes + p.size_bytes;
            if let Some(v) = &p.volume_id {
                let vol = layout.volume(v).expect("partition names a known volume");
                assert!(vol.backing_disks.contains(&d.id));
            }
        }
    }
    for v in &layout.volumes {
        for b in &v.backing_disks {
            assert!(layout.disk(b).is_some(), "volume {} names unknown disk {b}", v.id);
        }
        if v.drive_letter.is_some() {
            assert!(v.is_mounted() && v.in_use, "{}", v.id);
        }
    }
}

#[test]
fn volumes_report_mounts_and_sizes() {
    let layout = WindowsBackend::native_only().layout().unwrap();
    let c = layout
        .volumes
        .iter()
        .find(|v| v.drive_letter == Some('C'))
        .expect("C: volume");
    assert!(c.size_bytes > 0 && c.free_bytes.is_some());
    assert!(c.free_bytes.unwrap() <= c.size_bytes);
    assert!(c.fs.is_some());
    assert!(c.mount_points.iter().any(|m| m == "C:\\"));
    assert!(!c.backing_disks.is_empty());
}

#[test]
fn every_destructive_plan_on_the_system_disk_is_refused() {
    let layout = WindowsBackend::new().layout().unwrap();
    let (m, runner, _dir) = manager_over(layout.clone());
    let sys = layout.disks.iter().find(|d| d.is_system).expect("system disk");
    let is_sys_refusal = |e: crate::DiskError| {
        matches!(
            e,
            crate::DiskError::Refused(Refusal::SystemDisk { .. } | Refusal::BootDisk { .. })
        )
    };

    assert!(is_sys_refusal(m.plan_create_partition(&sys.id, None, None, None).unwrap_err()));
    assert!(is_sys_refusal(
        m.plan_convert_partition_style(&sys.id, PartitionStyle::Mbr).unwrap_err()
    ));
    assert!(is_sys_refusal(
        m.plan_raid_create(
            crate::RaidKind::StorageSpaces,
            crate::RaidLevel::Simple,
            "x",
            std::slice::from_ref(&sys.id),
        )
        .unwrap_err()
    ));
    for p in &sys.partitions {
        assert!(is_sys_refusal(m.plan_delete_partition(&p.id).unwrap_err()), "{}", p.id);
        assert!(is_sys_refusal(
            m.plan_resize_partition(&p.id, p.size_bytes).unwrap_err()
        ));
        assert!(is_sys_refusal(
            m.plan_format(FormatTarget::Partition(p.id.clone()), FsKind::Ntfs, "X", true)
                .unwrap_err()
        ));
        if let Some(v) = &p.volume_id {
            assert!(is_sys_refusal(
                m.plan_format(FormatTarget::Volume(v.clone()), FsKind::Ntfs, "X", true).unwrap_err()
            ));
            assert!(is_sys_refusal(m.plan_set_label(v, "x").unwrap_err()));
            assert!(is_sys_refusal(m.plan_unmount(v).unwrap_err()));
        }
    }
    assert!(runner.calls().is_empty(), "planning must not run anything");
}

#[test]
fn planning_real_partitions_of_idle_disks_builds_guarded_commands() {
    // Real disks and partitions, but with every non-system volume unmounted, as it would be
    // after the user unmounted it. Nothing is executed.
    let mut layout = WindowsBackend::new().layout().unwrap();
    let mut system: Vec<String> = layout
        .disks
        .iter()
        .filter(|d| d.is_system || d.is_boot)
        .map(|d| d.id.clone())
        .collect();
    // The test's data directory lives under the temp directory; its disk stays protected.
    let temp = crate::safety::canonicalize_lenient(&std::env::temp_dir()).unwrap();
    if let Some(v) = crate::safety::owning_volume(&layout, &temp) {
        system.extend(v.backing_disks.iter().cloned());
    }
    for v in &mut layout.volumes {
        if !v.backing_disks.iter().any(|d| system.contains(d)) {
            v.mount_points.clear();
            v.drive_letter = None;
            v.in_use = false;
        }
    }
    let (m, runner, _dir) = manager_over(layout.clone());
    let mut planned = 0;
    for d in layout.disks.iter().filter(|d| !system.contains(&d.id)) {
        for p in &d.partitions {
            let plan = m.plan_delete_partition(&p.id).expect("idle disk plans");
            let text = plan.to_string();
            assert!(text.contains(&d.model) && text.contains(&d.serial), "{text}");
            assert!(text.contains("Remove-Partition"), "{text}");
            assert_eq!(plan.commands.len(), 1);
            let script = &plan.commands[0].args[3];
            assert!(script.contains(&format!("-notcontains '{}'", d.serial)), "{script}");
            assert!(script.contains(&format!("-ne {}", d.size_bytes)), "{script}");
            assert!(!plan.reversible && plan.destructive);
            planned += 1;
        }
        let fmt = m.plan_set_label(
            d.partitions.iter().find_map(|p| p.volume_id.as_ref()).map_or("none", |v| v.as_str()),
            "x",
        );
        if let Some(Err(e)) = d.partitions.iter().any(|p| p.volume_id.is_some()).then_some(fmt) {
            panic!("label plan failed: {e}");
        }
    }
    assert!(planned > 0, "no partitions on non-system disks to plan against");
    assert!(runner.calls().is_empty(), "planning must not run anything");
}

#[test]
fn health_reports_data_or_says_why_not() {
    let backend = WindowsBackend::new();
    let layout = backend.layout().unwrap();
    let mut got = 0;
    let mut nvme_log = false;
    for d in &layout.disks {
        match backend.health(&d.id) {
            Ok(r) => {
                eprintln!(
                    "{} {}: source={} status={:?} temp={:?} wear={:?} poh={:?} media_err={:?}",
                    d.id, d.model, r.source, r.status(), r.temperature_c, r.wear_percent,
                    r.power_on_hours, r.media_errors
                );
                assert_eq!(r.disk_id, d.id);
                assert!(r.collected_unix_ms > 0);
                nvme_log |= r.source == "nvme-log" && r.status() != HealthStatus::Unknown;
                got += 1;
            }
            Err(e) => {
                eprintln!("{} {}: {e}", d.id, d.model);
                assert!(
                    matches!(e, crate::DiskError::Elevation(_) | crate::DiskError::Unsupported(_)),
                    "unexpected error kind: {e:?}"
                );
            }
        }
    }
    eprintln!("health for {got} of {} disks (elevated: {})", layout.disks.len(), WindowsBackend::is_elevated());
    assert!(
        nvme_log || !layout.disks.iter().any(|d| d.bus == Bus::Nvme),
        "an NVMe disk is present but no NVMe health log was readable"
    );
    assert!(backend.health("PhysicalDrive9999").is_err());
    assert!(backend.health("sda").is_err());
}

#[test]
fn raid_status_runs() {
    let sets = WindowsBackend::new().raid_sets().expect("storage spaces query");
    for s in &sets {
        assert_eq!(s.kind, crate::RaidKind::StorageSpaces);
    }
}

#[test]
fn manager_helper_builds() {
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path(), ActionLog::new(dir.path().join("l.jsonl"))).unwrap();
    assert!(m.inventory().layout().is_ok());
    assert!(!m.safety().protected().is_empty());
}
