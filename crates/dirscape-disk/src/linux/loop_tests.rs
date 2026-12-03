//! Real-device tests for the Linux backend. Compiled only for tests; they do nothing unless
//! `DIRSCAPE_DISK_LOOP_TESTS=1` and the process is root.
//!
//! Hard rules for this file:
//!
//! - Only loop devices that this test attached from files in its own temp dir are ever written.
//!   Before a plan runs, [`Sandbox::guard`] checks that every target disk and every `/dev/...`
//!   argument of every command is one of those loop devices (or a partition of one, or an md
//!   array). Anything else panics before a single command runs.
//! - [`Sandbox`] cleans up in `Drop`, so a failed assertion still unmounts, stops arrays and
//!   detaches the loops before the backing files are deleted.
//! - The root-disk refusal test never runs a command: its runner records and returns success, and
//!   the test asserts nothing was recorded.
//!
//! Confirmation for a loop device is the last 4 characters of [`loop_serial`] of its backing file;
//! the tests compute it themselves from the file path, not from the inventory.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::*;
use crate::error::Refusal;
use crate::model::*;
use crate::plan::{ConfirmKind, Confirmation, FormatTarget, Operation, Plan, TargetDisk};
use crate::runner::{AlreadyElevated, CommandOutput, CommandSpec, RecordingRunner};
use crate::traits::DiskOps;

const MIB: u64 = 1024 * 1024;

static LOCK: Mutex<()> = Mutex::new(());

fn is_root() -> bool {
    // SAFETY: geteuid cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn enabled() -> bool {
    std::env::var("DIRSCAPE_DISK_LOOP_TESTS").as_deref() == Ok("1")
        && is_root()
        && elevation::on_path("losetup")
        && elevation::on_path("sfdisk")
}

fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

fn sh(program: &str, args: &[&str]) -> CommandOutput {
    let out = Command::new(program).args(args).output().unwrap_or_else(|e| panic!("{program}: {e}"));
    CommandOutput {
        status: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[derive(Clone)]
struct LoopDev {
    /// `/dev/loopN`, exactly as `losetup --show` printed it.
    path: String,
    /// `loopN`
    id: String,
    backing: String,
}

impl LoopDev {
    /// Independent of the inventory: the user types the tail of the hash of the file path.
    fn tail(&self) -> String {
        let s = loop_serial(&self.backing);
        s[s.len() - 4..].to_string()
    }
    fn is_still_ours(&self) -> bool {
        fs::read_to_string(format!("/sys/block/{}/loop/backing_file", self.id))
            .map(|s| s.trim() == self.backing)
            .unwrap_or(false)
    }
}

struct Sandbox {
    dir: tempfile::TempDir,
    loops: Vec<LoopDev>,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            dir: tempfile::Builder::new().prefix("dirscape-disk-test-").tempdir().unwrap(),
            loops: Vec::new(),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn attach(&mut self, name: &str, size: u64) -> LoopDev {
        let file = self.path(name);
        File::create(&file).unwrap().set_len(size).unwrap();
        let backing = file.to_string_lossy().into_owned();
        let out = sh("losetup", &["--find", "--show", "--partscan", &backing]);
        assert!(out.success(), "losetup failed: {}", out.stderr);
        let path = out.stdout.trim().to_string();
        let id = path.strip_prefix("/dev/").unwrap_or("").to_string();
        assert!(
            id.strip_prefix("loop").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
            "unexpected loop device path {path:?}"
        );
        let dev = LoopDev { path, id, backing };
        assert!(dev.is_still_ours(), "{} does not point at our file", dev.path);
        self.loops.push(dev.clone());
        dev
    }

    /// Panics unless the plan touches only our loop devices and md arrays built from them.
    fn guard(&self, plan: &Plan) {
        for t in &plan.targets {
            assert!(
                self.loops.iter().any(|l| l.path == t.device_path && l.is_still_ours()),
                "plan targets {} which is not one of our loop devices",
                t.device_path
            );
        }
        let creating = matches!(plan.operation, crate::plan::Operation::RaidCreate { .. });
        for c in &plan.commands {
            for a in c.args.iter().chain(std::iter::once(&c.program)) {
                if a.starts_with("/dev/") && !owns_dev(&self.loops, a, creating) {
                    panic!("command {} touches {a}, which is not ours", c.render());
                }
                if a.starts_with('/') && !a.starts_with("/dev/") && !a.starts_with(self.dir.path().to_str().unwrap()) {
                    panic!("command {} uses path {a} outside the sandbox", c.render());
                }
            }
        }
    }

    fn is_ours_md(&self, md: &str) -> bool {
        is_ours_md(&self.loops, md)
    }

    fn manager(&self) -> DiskManager {
        let inv = LinuxInventory::new();
        manager_with(
            inv,
            Box::new(SystemRunner),
            Box::new(AlreadyElevated),
            SafetyContext::new(self.path("data")).unwrap(),
            ActionLog::new(self.path("actions.jsonl")),
        )
    }

    fn disk(&self, m: &DiskManager, l: &LoopDev) -> Disk {
        m.inventory().get(&l.id).unwrap_or_else(|e| panic!("{}: {e}", l.id))
    }

    /// Confirm with the independently computed tails of `loops`, in plan order.
    fn run(&self, m: &DiskManager, plan: &Plan, loops: &[&LoopDev]) -> crate::traits::ExecutionReport {
        self.guard(plan);
        eprintln!("{plan}");
        let typed = match plan.confirm {
            ConfirmKind::SerialTail => loops.iter().map(|l| l.tail()).collect::<Vec<_>>().join(" "),
            ConfirmKind::VolumeLabel => plan.target_volume.as_ref().unwrap().label.clone(),
        };
        // A wrong confirmation must be refused and must change nothing.
        let wrong = m.execute(plan, &Confirmation::new("zzzz"));
        assert!(
            matches!(wrong, Err(DiskError::Refused(Refusal::ConfirmationMismatch { .. }))),
            "wrong confirmation was not refused: {wrong:?}"
        );
        match m.execute(plan, &Confirmation::new(typed)) {
            Ok(r) => r,
            Err(e) => panic!("execute failed: {e}"),
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // Unmount anything mounted from our loops or md arrays built from them.
        if let Ok(mi) = fs::read_to_string("/proc/self/mountinfo") {
            for e in mounts::parse_mountinfo(&mi).iter().rev() {
                // Exact device match only: `/dev/loop1` must not claim `/dev/loop10`.
                let ours = Path::new(&e.mount_point).starts_with(self.dir.path())
                    || (e.source.starts_with("/dev/") && owns_dev(&self.loops, &e.source, false));
                if ours {
                    let _ = sh("umount", &[&e.mount_point]);
                }
            }
        }
        // Stop arrays whose every member is ours.
        if let Ok(rd) = fs::read_dir("/sys/block") {
            let mds: Vec<String> = rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("md") && n[2..].bytes().all(|b| b.is_ascii_digit()))
                .collect();
            for md in mds {
                if self.is_ours_md(&md) {
                    let _ = sh("mdadm", &["--stop", &format!("/dev/{md}")]);
                }
            }
        }
        for l in &self.loops {
            if l.is_still_ours() {
                let _ = sh("losetup", &["--detach", &l.path]);
            }
        }
        // The temp dir (and the backing files) goes away after this.
    }
}

/// True when `a` names one of `loops` exactly, a partition of one (`/dev/loopNpK`), or an md
/// array (or a partition of one) whose every member is ours. `/dev/md/<name>` that does not
/// exist yet is accepted only while the plan creates that array (its members are the plan's
/// targets, which are checked separately).
fn owns_dev(loops: &[LoopDev], a: &str, creating: bool) -> bool {
    let is_part_of = |base: &str, x: &str| {
        x == base
            || x.strip_prefix(base).is_some_and(|r| {
                r.strip_prefix('p').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
    };
    if loops.iter().any(|l| is_part_of(&l.path, a)) {
        return true;
    }
    let Some(rest) = a.strip_prefix("/dev/md") else {
        return false;
    };
    let kernel = if let Some(array) = rest.strip_prefix('/') {
        match fs::canonicalize(a) {
            Ok(c) => c.to_string_lossy().into_owned(),
            Err(_) => return creating && !array.is_empty() && !array.contains('/'),
        }
    } else {
        a.to_string()
    };
    let Some(name) = kernel.strip_prefix("/dev/") else {
        return false;
    };
    // `md127p1` -> `md127`
    let md = match name[2..].find('p') {
        Some(i) => &name[..2 + i],
        None => name,
    };
    md.len() > 2 && md[2..].bytes().all(|b| b.is_ascii_digit()) && is_part_of(&format!("/dev/{md}"), &kernel) && is_ours_md(loops, md)
}

/// An md array whose every member (whole loop or loop partition) is one of ours.
fn is_ours_md(loops: &[LoopDev], md: &str) -> bool {
    let slaves = fs::read_dir(format!("/sys/block/{md}/slaves"))
        .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>())
        .unwrap_or_default();
    !slaves.is_empty()
        && slaves.iter().all(|s| {
            loops.iter().any(|l| {
                s == &l.id
                    || s.strip_prefix(&format!("{}p", l.id)).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
        })
}

/// Runs without root or loop devices: the ownership checks the guard and the cleanup rely on.
#[test]
fn sandbox_ownership_is_exact() {
    let loops = vec![LoopDev { path: "/dev/loop7".into(), id: "loop7".into(), backing: "/nonexistent/a.img".into() }];
    assert!(owns_dev(&loops, "/dev/loop7", false));
    assert!(owns_dev(&loops, "/dev/loop7p2", false));
    for other in ["/dev/loop70", "/dev/loop7x", "/dev/loop7p", "/dev/loop", "/dev/sda", "/dev/md999999", "/dev/md999999p1", "/dev/mdx"] {
        assert!(!owns_dev(&loops, other, false), "{other} claimed");
    }
    // A named array that does not exist yet: only while creating it.
    assert!(owns_dev(&loops, "/dev/md/dirscape-test-none", true));
    assert!(!owns_dev(&loops, "/dev/md/dirscape-test-none", false));
    assert!(!owns_dev(&loops, "/dev/md/a/b", true));
    assert!(!is_ours_md(&loops, "md999999"));
}

fn volume_for_partition<'a>(l: &'a Layout, disk: &str, number: u32) -> &'a Volume {
    let d = l.disk(disk).unwrap();
    let p = d.partitions.iter().find(|p| p.number == number).unwrap_or_else(|| panic!("no partition {number}"));
    l.volume(p.volume_id.as_deref().unwrap_or_else(|| panic!("partition {number} has no volume"))).unwrap()
}

// ---------------------------------------------------------------------------------------------

#[test]
fn loop_partition_format_label_mount_resize_cycle() {
    let _g = lock();
    if !enabled() {
        eprintln!("SKIPPED: set DIRSCAPE_DISK_LOOP_TESTS=1 and run as root");
        return;
    }
    let mut sb = Sandbox::new();
    let l0 = sb.attach("disk0.img", 256 * MIB);
    let m = sb.manager();

    let d = sb.disk(&m, &l0);
    assert_eq!(d.serial, loop_serial(&l0.backing), "synthetic serial");
    assert_eq!(d.device_path, l0.path);
    assert_eq!(d.size_bytes, 256 * MIB);
    assert_eq!(d.partition_style, PartitionStyle::Raw);
    assert!(d.partitions.is_empty() && !d.is_system && !d.is_boot);

    // 1. Partition + ext4.
    let plan = m.plan_create_partition(&l0.id, Some(100 * MIB), Some(FsKind::Ext4), Some("data1")).unwrap();
    assert!(plan.reversible && plan.destructive);
    assert_eq!(plan.expected_confirmation().unwrap(), l0.tail().to_ascii_lowercase());
    let r = sb.run(&m, &plan, &[&l0]);
    assert!(r.succeeded);
    let lay = m.inventory().layout().unwrap();
    let d = lay.disk(&l0.id).unwrap();
    assert_eq!(d.partition_style, PartitionStyle::Gpt);
    assert_eq!(d.partitions.len(), 1);
    assert_eq!(d.partitions[0].size_bytes, 100 * MIB);
    assert_eq!(d.partitions[0].type_name.as_deref(), Some("Linux filesystem"));
    let v1 = volume_for_partition(&lay, &l0.id, 1);
    assert_eq!(v1.fs, Some(FsKind::Ext4));
    assert_eq!(v1.label, "data1");
    let p1_id = d.partitions[0].id.clone();
    let v1_id = v1.id.clone();

    // 2. Second partition, FAT32: appended, number 2, rest of the disk untouched.
    let plan = m.plan_create_partition(&l0.id, Some(50 * MIB), Some(FsKind::Fat32), Some("usb")).unwrap();
    sb.run(&m, &plan, &[&l0]);
    let lay = m.inventory().layout().unwrap();
    assert_eq!(lay.disk(&l0.id).unwrap().partitions.len(), 2);
    let v2 = volume_for_partition(&lay, &l0.id, 2);
    assert_eq!((v2.fs.clone(), v2.label.as_str()), (Some(FsKind::Fat32), "USB"));
    let p2_id = lay.disk(&l0.id).unwrap().partitions[1].id.clone();
    assert_eq!(volume_for_partition(&lay, &l0.id, 1).label, "data1", "partition 1 was not touched");

    // 3. Relabel: volume-only operation, confirmed by the current label.
    let plan = m.plan_set_label(&v1_id, "renamed").unwrap();
    assert_eq!(plan.confirm, ConfirmKind::VolumeLabel);
    assert_eq!(plan.expected_confirmation().unwrap(), "data1");
    sb.run(&m, &plan, &[&l0]);
    let lay = m.inventory().layout().unwrap();
    assert_eq!(lay.volume(&v1_id).unwrap().label, "renamed");

    // 4. Mount, write, and watch the safety rules react.
    let mnt = sb.path("mnt1");
    let plan = m.plan_mount(&v1_id, Some(mnt.to_str().unwrap())).unwrap();
    sb.run(&m, &plan, &[&l0]);
    fs::write(mnt.join("hello.txt"), b"dirscape").unwrap();
    let lay = m.inventory().layout().unwrap();
    let v = lay.volume(&v1_id).unwrap();
    assert_eq!(v.mount_points, vec![mnt.to_string_lossy().into_owned()]);
    assert!(v.free_bytes.unwrap() > 50 * MIB);
    assert!(!v.in_use, "nothing holds the mount open");
    let refused = m.plan_format(FormatTarget::Volume(v1_id.clone()), FsKind::Ext4, "x", true);
    assert!(
        matches!(refused, Err(DiskError::Refused(Refusal::VolumeMounted { .. } | Refusal::VolumeInUse { .. }))),
        "formatting a mounted volume must be refused: {refused:?}"
    );
    let refused = m.plan_delete_partition(&p1_id);
    assert!(matches!(refused, Err(DiskError::Refused(_))), "{refused:?}");
    // A process with its cwd inside the mount makes it busy.
    let holder = Command::new("sleep").arg("30").current_dir(&mnt).spawn().unwrap();
    let busy = m.inventory().layout().unwrap().volume(&v1_id).unwrap().in_use;
    let mut holder = holder;
    let _ = holder.kill();
    let _ = holder.wait();
    assert!(busy, "a process inside the mount must mark it in use");

    // 5. Unmount, then shrink and grow the ext4 partition.
    let plan = m.plan_unmount(&v1_id).unwrap();
    sb.run(&m, &plan, &[&l0]);
    assert!(!m.inventory().layout().unwrap().volume(&v1_id).unwrap().is_mounted());
    let plan = m.plan_resize_partition(&p1_id, 60 * MIB).unwrap();
    sb.run(&m, &plan, &[&l0]);
    assert_eq!(volume_size(&m, &l0, 1), 60 * MIB);
    let plan = m.plan_resize_partition(&p1_id, 100 * MIB).unwrap();
    sb.run(&m, &plan, &[&l0]);
    assert_eq!(volume_size(&m, &l0, 1), 100 * MIB);
    // The file written earlier survived the shrink and grow.
    let plan = m.plan_mount(&v1_id, Some(mnt.to_str().unwrap())).unwrap();
    sb.run(&m, &plan, &[&l0]);
    assert_eq!(fs::read(mnt.join("hello.txt")).unwrap(), b"dirscape");
    let plan = m.plan_unmount(&v1_id).unwrap();
    sb.run(&m, &plan, &[&l0]);

    // 6. Reformat the FAT partition as ext4 by partition id, then delete both.
    let plan = m
        .plan_format(FormatTarget::Partition(p2_id.clone()), FsKind::Ext4, "second", true)
        .unwrap();
    sb.run(&m, &plan, &[&l0]);
    let lay = m.inventory().layout().unwrap();
    let v2 = volume_for_partition(&lay, &l0.id, 2);
    assert_eq!((v2.fs.clone(), v2.label.as_str()), (Some(FsKind::Ext4), "second"));
    for p in [&p2_id, &p1_id] {
        let plan = m.plan_delete_partition(p).unwrap();
        assert!(!plan.reversible);
        assert!(!plan.losses.is_empty());
        sb.run(&m, &plan, &[&l0]);
    }
    assert!(sb.disk(&m, &l0).partitions.is_empty());

    // 7. Empty GPT -> MBR.
    let plan = m.plan_convert_partition_style(&l0.id, PartitionStyle::Mbr).unwrap();
    sb.run(&m, &plan, &[&l0]);
    assert_eq!(sb.disk(&m, &l0).partition_style, PartitionStyle::Mbr);

    // The log has a begin and an end for every run, and refusals for the wrong confirmations.
    let log = ActionLog::new(sb.path("actions.jsonl")).read_all().unwrap();
    let begins = log.iter().filter(|r| matches!(r, crate::actionlog::LogRecord::Begin { .. })).count();
    let ends = log.iter().filter(|r| matches!(r, crate::actionlog::LogRecord::End { succeeded: true, .. })).count();
    assert_eq!(begins, ends);
    assert!(begins >= 12, "{begins}");
    assert!(log.iter().any(|r| matches!(r, crate::actionlog::LogRecord::Refused { .. })));
}

fn volume_size(m: &DiskManager, l: &LoopDev, partition: u32) -> u64 {
    let lay = m.inventory().layout().unwrap();
    let d = lay.disk(&l.id).unwrap();
    let p = d.partitions.iter().find(|p| p.number == partition).unwrap();
    let v = lay.volume(p.volume_id.as_deref().unwrap()).unwrap();
    assert_eq!(v.size_bytes, p.size_bytes);
    p.size_bytes
}

#[test]
fn loop_md_raid1_create_degrade_replace_scrub() {
    let _g = lock();
    if !enabled() || !elevation::on_path("mdadm") || !Path::new("/proc/mdstat").exists() {
        eprintln!("SKIPPED: needs DIRSCAPE_DISK_LOOP_TESTS=1, root, mdadm and the md kernel module");
        return;
    }
    let mut sb = Sandbox::new();
    let a = sb.attach("raid-a.img", 256 * MIB);
    let b = sb.attach("raid-b.img", 256 * MIB);
    let c = sb.attach("raid-c.img", 256 * MIB);
    let m = sb.manager();

    // Create: two disks, so two tails, in member order.
    let plan = m
        .plan_raid_create(RaidKind::Mdadm, RaidLevel::Raid1, "dsk", &[a.id.clone(), b.id.clone()])
        .unwrap();
    assert_eq!(plan.targets.len(), 2);
    assert_eq!(plan.expected_confirmation().unwrap(), format!("{} {}", a.tail(), b.tail()).to_ascii_lowercase());
    // Typing only one disk's tail is not enough.
    let one = m.execute(&plan, &Confirmation::new(a.tail()));
    assert!(matches!(one, Err(DiskError::Refused(Refusal::ConfirmationMismatch { .. }))));
    sb.run(&m, &plan, &[&a, &b]);

    let md_id = wait_for_set(&m, |s| s.members.len() == 2 && s.members.iter().all(|x| x.state == MemberState::Active) && !s.degraded && s.rebuild_progress.is_none());
    let lay = m.inventory().layout().unwrap();
    let set = lay.raid_set(&md_id).unwrap();
    assert_eq!(set.kind, RaidKind::Mdadm);
    assert_eq!(set.level, RaidLevel::Raid1);
    let mut member_disks: Vec<_> = set.members.iter().map(|x| x.disk_id.clone().unwrap()).collect();
    member_disks.sort();
    let mut want = vec![a.id.clone(), b.id.clone()];
    want.sort();
    assert_eq!(member_disks, want);
    assert!(set.size_bytes > 200 * MIB && set.size_bytes < 256 * MIB);
    // The loop members now hold an md signature and are held by the array.
    let va = lay.volume(&a.id).expect("member volume");
    assert_eq!(va.fs, Some(FsKind::MdMember));
    assert!(va.in_use);
    // Destroying an active member is refused by the backend even though nothing is mounted.
    let refused = m.plan_create_partition(&a.id, None, None, None);
    assert!(refused.is_err(), "an active md member must not be partitioned");

    // Format the array (a volume backed by both disks), mount it, write, unmount.
    let md_vol = lay.volume(&md_id).expect("md volume").clone();
    assert_eq!(md_vol.backing_disks.len(), 2);
    let plan = m
        .plan_format(FormatTarget::Volume(md_vol.id.clone()), FsKind::Ext4, "raidfs", true)
        .unwrap();
    assert_eq!(plan.targets.len(), 2);
    sb.run(&m, &plan, &[&a, &b]);
    let mnt = sb.path("mnt-md");
    let plan = m.plan_mount(&md_vol.id, Some(mnt.to_str().unwrap())).unwrap();
    sb.run(&m, &plan, &[&a, &b]);
    fs::write(mnt.join("data.txt"), b"mirrored").unwrap();
    let plan = m.plan_unmount(&md_vol.id).unwrap();
    sb.run(&m, &plan, &[&a, &b]);

    // Degrade it by hand (no Operation exists for failing a disk), on our loop only.
    assert!(b.is_still_ours());
    let out = sh("mdadm", &[&format!("/dev/{md_id}"), "--fail", &b.path]);
    assert!(out.success(), "{}", out.stderr);
    wait_for_set(&m, |s| s.degraded && s.members.iter().any(|x| x.state == MemberState::Faulty));
    let lay = m.inventory().layout().unwrap();
    let set = lay.raid_set(&md_id).unwrap();
    assert!(set.needs_attention());
    let faulty = set.members.iter().find(|x| x.state == MemberState::Faulty).unwrap();
    assert_eq!(faulty.device, b.path);
    assert_eq!(faulty.disk_id.as_deref(), Some(b.id.as_str()));

    // Replace the failed member with the third disk and wait for the rebuild.
    let plan = m.plan_raid_replace_member(&md_id, &b.path, &c.id).unwrap();
    assert_eq!(plan.targets.len(), 1);
    sb.run(&m, &plan, &[&c]);
    wait_for_set(&m, |s| {
        !s.degraded
            && s.rebuild_progress.is_none()
            && s.members.iter().filter(|x| x.state == MemberState::Active).count() == 2
            && s.members.iter().any(|x| x.disk_id.as_deref() == Some(c.id.as_str()))
    });
    // The data written before the failure is still there.
    let plan = m.plan_mount(&md_vol.id, Some(mnt.to_str().unwrap())).unwrap();
    sb.run(&m, &plan, &[&a, &c]);
    assert_eq!(fs::read(mnt.join("data.txt")).unwrap(), b"mirrored");
    let plan = m.plan_unmount(&md_vol.id).unwrap();
    sb.run(&m, &plan, &[&a, &c]);

    // Add the removed disk back as a spare, then scrub.
    let plan = m.plan_raid_add_member(&md_id, &b.id).unwrap();
    sb.run(&m, &plan, &[&b]);
    wait_for_set(&m, |s| s.members.iter().any(|x| x.state == MemberState::Spare && x.disk_id.as_deref() == Some(b.id.as_str())));
    let plan = m.plan_raid_scrub(&md_id).unwrap();
    assert!(!plan.destructive);
    sb.run(&m, &plan, &[&a, &b, &c]);
    wait_for_set(&m, |s| s.scrub_progress.is_none() && !s.degraded);
}

fn wait_for_set<F: Fn(&RaidSet) -> bool>(m: &DiskManager, f: F) -> String {
    // Our array is the only md set in these tests' sandbox; others on the machine are ignored
    // by requiring every member to be a loop device.
    let end = Instant::now() + Duration::from_secs(90);
    let mut last = String::new();
    while Instant::now() < end {
        let lay = m.inventory().layout().unwrap();
        for s in &lay.raid_sets {
            if s.kind == RaidKind::Mdadm && s.members.iter().all(|x| x.device.starts_with("/dev/loop")) {
                if f(s) {
                    return s.id.clone();
                }
                last = format!("{s:#?}");
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let mdstat = fs::read_to_string("/proc/mdstat").unwrap_or_default();
    panic!("timed out waiting for RAID state; last set seen:\n{last}\n/proc/mdstat:\n{mdstat}");
}

// ---------------------------------------------------------------------------------------------

struct SharedRunner(Arc<RecordingRunner>);
impl CommandRunner for SharedRunner {
    fn run(&self, cmd: &CommandSpec) -> Result<CommandOutput> {
        self.0.run(cmd)
    }
}

/// The disk holding `/` must be refused for every operation, with every way in: planning,
/// and executing a hand-made plan with a correct confirmation. No command may ever run: the
/// runner here only records.
#[test]
fn root_disk_is_refused_and_nothing_runs() {
    let _g = lock();
    let dir = tempfile::tempdir().unwrap();
    let inv = LinuxInventory::new();
    let lay = inv.layout().unwrap();
    for d in &lay.disks {
        eprintln!(
            "disk {} {} serial={} {:?} system={} boot={} parts={}",
            d.id,
            d.model,
            d.serial,
            d.partition_style,
            d.is_system,
            d.is_boot,
            d.partitions.len()
        );
    }
    let Some(root_disk) = lay.disks.iter().find(|d| d.is_system).cloned() else {
        eprintln!("SKIPPED: no block device backs / here (container or overlay root)");
        // Fail closed instead: with no volume for "/", the engine must refuse everything.
        if let Some(any) = lay.disks.first() {
            let rec = Arc::new(RecordingRunner::new());
            let m = DiskManager::new(
                Box::new(LinuxInventory::new()),
                Box::new(LinuxCommandBuilder),
                Box::new(SharedRunner(rec.clone())),
                Box::new(AlreadyElevated),
                SafetyContext::new(dir.path()).unwrap(),
                ActionLog::new(dir.path().join("log.jsonl")),
            );
            let e = m.plan_convert_partition_style(&any.id, PartitionStyle::Gpt);
            assert!(matches!(e, Err(DiskError::Refused(Refusal::ProtectedPathUnresolved { .. }))), "{e:?}");
        }
        return;
    };
    assert!(!root_disk.serial.is_empty(), "the root disk reports no serial; cannot build a confirmation");
    let root_vol = lay.volumes_on_disk(&root_disk.id).find(|v| v.mount_points.iter().any(|p| p == "/")).expect("volume mounted at /").clone();

    let rec = Arc::new(RecordingRunner::new());
    let log_path = dir.path().join("log.jsonl");
    let m = DiskManager::new(
        Box::new(LinuxInventory::new()),
        Box::new(LinuxCommandBuilder),
        Box::new(SharedRunner(rec.clone())),
        Box::new(AlreadyElevated),
        SafetyContext::new(dir.path()).unwrap(),
        ActionLog::new(&log_path),
    );

    let is_sys = |r: &Result<Plan>| matches!(r, Err(DiskError::Refused(Refusal::SystemDisk { disk })) if disk == &root_disk.id);
    assert!(is_sys(&m.plan_create_partition(&root_disk.id, Some(100 * MIB), Some(FsKind::Ext4), Some("x"))));
    assert!(is_sys(&m.plan_convert_partition_style(&root_disk.id, PartitionStyle::Gpt)));
    assert!(is_sys(&m.plan_format(FormatTarget::Volume(root_vol.id.clone()), FsKind::Ext4, "x", true)));
    assert!(is_sys(&m.plan_unmount(&root_vol.id)));
    assert!(is_sys(&m.plan_set_label(&root_vol.id, "x")));
    assert!(is_sys(&m.plan_mount(&root_vol.id, Some("/mnt/x"))));
    if let Some(p) = root_disk.partitions.first() {
        assert!(is_sys(&m.plan_delete_partition(&p.id)));
        assert!(is_sys(&m.plan_format(FormatTarget::Partition(p.id.clone()), FsKind::Ext4, "x", true)));
        // Ask for the current size: on hosts where this partition is `/` itself, a tiny size
        // fails the "smaller than the space in use" check first, which is not what this tests.
        let r = m.plan_resize_partition(&p.id, p.size_bytes.max(10 * MIB));
        assert!(is_sys(&r), "{r:?}");
    }
    // Any RAID built with the root disk among the members is refused too.
    if let Some(other) = lay.disks.iter().find(|d| d.id != root_disk.id) {
        let r = m.plan_raid_create(RaidKind::Mdadm, RaidLevel::Raid1, "evil", &[other.id.clone(), root_disk.id.clone()]);
        assert!(matches!(r, Err(DiskError::Refused(_))), "{r:?}");
    }

    // A hand-made plan with the correct serial tail still cannot run.
    let target = TargetDisk {
        id: root_disk.id.clone(),
        device_path: root_disk.device_path.clone(),
        model: root_disk.model.clone(),
        serial: root_disk.serial.trim().to_string(),
        size_bytes: root_disk.size_bytes,
    };
    let op = Operation::ConvertPartitionStyle { disk: root_disk.id.clone(), to: PartitionStyle::Gpt };
    let forged = Plan {
        id: "forged".into(),
        created_unix_ms: crate::actionlog::now_unix_ms(),
        summary: op.summary(),
        destructive: true,
        reversible: true,
        operation: op,
        targets: vec![target],
        target_volume: None,
        losses: vec![],
        commands: vec![CommandSpec::new("sfdisk", ["--wipe", "always", root_disk.device_path.as_str()]).with_stdin("label: gpt\n")],
        confirm: ConfirmKind::SerialTail,
    };
    let right = forged.expected_confirmation().unwrap();
    let r = m.execute(&forged, &Confirmation::new(right));
    assert!(
        matches!(r, Err(DiskError::Refused(Refusal::SystemDisk { .. }))),
        "forged plan on the root disk must be refused: {r:?}"
    );
    assert!(rec.calls().is_empty(), "no command may run: {:?}", rec.calls());
    let log = ActionLog::new(&log_path).read_all().unwrap();
    assert!(log.iter().any(|r| matches!(r, crate::actionlog::LogRecord::Refused { refusal: Refusal::SystemDisk { .. }, .. })));
    assert!(!log.iter().any(|r| matches!(r, crate::actionlog::LogRecord::Begin { .. })));
}

#[test]
fn health_of_virtual_devices_is_unsupported_not_a_guess() {
    let inv = LinuxInventory::new();
    assert!(matches!(inv.health("../etc"), Err(DiskError::NotFound(_))));
    assert!(matches!(inv.health("definitely-missing"), Err(DiskError::NotFound(_))));
}
