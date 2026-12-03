//! macOS inventory: runs the read-only tools, parses them, and assembles one [`Layout`].
//!
//! [`assemble`] is a pure function over a [`Snapshot`] of parsed tool output, so every rule here
//! (what is a disk, what is a volume, which disk is the system disk) is tested on fixtures on any
//! OS. [`MacInventory`] only gathers the snapshot.
//!
//! How the pieces map to the model:
//!
//! - A **disk** is a physical or disk-image whole disk. APFS container disks (`disk3`, marked
//!   synthesized) and AppleRAID virtual disks are not disks: they are [`RaidSet`]s
//!   (`ApfsContainer` / `AppleRaid`) whose volumes are backed by the physical disks underneath.
//! - A **volume** is an APFS volume, a file system on a partition or on a whole disk, or a RAID
//!   member partition (`in_use`, so nothing can reformat it while its set is live).
//! - **System disk**: the physical disks under the container (or disk) that `diskutil info /`
//!   names. **Boot disk**: the disk of that volume's `BooterDeviceIdentifier`.
//! - **Serial**: the hardware serial from `system_profiler`; for a disk image
//!   [`image_serial`]; otherwise `uuid-` plus the disk's GUID when diskutil reports one; otherwise
//!   empty, which the safety engine treats as "cannot be confirmed".
//! - **in_use**: every volume in the system container is in use; any other mounted volume is in
//!   use unless `lsof` proved nothing has files open on it; unmounted volumes are idle, except
//!   AppleRAID members.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::diskutil::{
    ApfsContainer, AppleRaidSet, Info, ListDisk, ListPart, parse_apfs_list, parse_applerai,
    parse_hdiutil_info, parse_info, parse_list, parse_serials,
};
use super::plistx::{image_serial, is_safe_id, slice_number, strip_dev, whole_disk_of};
use crate::error::{DiskError, Result};
use crate::model::{
    Bus, Disk, DiskContent, FsKind, Layout, MediaKind, MemberState, Partition, PartitionStyle, RaidKind,
    RaidLevel, RaidMember, RaidSet, Volume,
};
use crate::runner::{CommandRunner, CommandSpec, SystemRunner};

/// The first partition starts after the 20 KiB GPT header area diskutil leaves.
const FIRST_PARTITION_OFFSET: u64 = 20480;

/// Everything the assembler needs, already parsed.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub list: Vec<ListDisk>,
    /// `diskutil info` per device id; ids whose call failed are simply absent.
    pub infos: HashMap<String, Info>,
    pub apfs: Vec<ApfsContainer>,
    pub raid: Vec<AppleRaidSet>,
    /// Whole-disk id -> hardware serial.
    pub serials: HashMap<String, String>,
    /// Whole-disk id -> disk image path.
    pub images: HashMap<String, String>,
    /// `diskutil info /`.
    pub root: Option<Info>,
    /// Mount point -> whether files are open on it (`false` is only recorded when `lsof` proved
    /// it; a missing entry means unknown, which counts as in use).
    pub busy: HashMap<String, bool>,
}

fn bus_of(info: Option<&Info>) -> Bus {
    let Some(p) = info.and_then(|i| i.bus_protocol.as_deref()) else {
        return Bus::Unknown;
    };
    match p.to_ascii_lowercase().as_str() {
        "pci-express" | "apple fabric" | "nvme" => Bus::Nvme,
        "sata" | "ata" => Bus::Sata,
        "sas" => Bus::Sas,
        "scsi" => Bus::Scsi,
        "usb" => Bus::Usb,
        "thunderbolt" => Bus::Thunderbolt,
        "secure digital" | "sd" => Bus::Sd,
        "disk image" => Bus::Virtual,
        "unknown" | "" => Bus::Unknown,
        other => Bus::Other(other.to_string()),
    }
}

fn media_of(info: Option<&Info>, bus: &Bus) -> MediaKind {
    match info.and_then(|i| i.solid_state) {
        Some(true) if *bus == Bus::Nvme => MediaKind::Nvme,
        Some(true) => MediaKind::Ssd,
        Some(false) => MediaKind::Rotational,
        None => MediaKind::Unknown,
    }
}

fn style_of(d: &ListDisk) -> PartitionStyle {
    match d.content.as_str() {
        "GUID_partition_scheme" => PartitionStyle::Gpt,
        "FDisk_partition_scheme" => PartitionStyle::Mbr,
        "Apple_partition_scheme" => PartitionStyle::Apm,
        _ if d.partitions.is_empty() => PartitionStyle::Raw,
        _ => PartitionStyle::Unknown,
    }
}

fn fs_of(info: Option<&Info>, content: &str) -> Option<FsKind> {
    if let Some(i) = info {
        let name = i.fs_name.as_deref().unwrap_or("").to_ascii_lowercase();
        match i.fs_type.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("apfs") => return Some(FsKind::Apfs),
            Some("hfs") => return Some(FsKind::HfsPlus),
            Some("exfat") => return Some(FsKind::Exfat),
            Some("ntfs") => return Some(FsKind::Ntfs),
            Some("msdos") => {
                return Some(if name.contains("fat16") { FsKind::Fat16 } else { FsKind::Fat32 });
            }
            Some(other) if !other.is_empty() => return Some(FsKind::Other(other.to_string())),
            _ => {}
        }
    }
    match content {
        "EFI" => Some(FsKind::Fat32),
        "Apple_HFS" | "Apple_HFSX" => Some(FsKind::HfsPlus),
        "Apple_RAID" | "Apple_RAID_Offline" => Some(FsKind::Other("AppleRAID member".into())),
        _ => None,
    }
}

fn type_name(content: &str) -> String {
    match content {
        "EFI" => "EFI System",
        "Apple_APFS" => "Apple APFS container",
        "Apple_APFS_ISC" => "Apple APFS iSC",
        "Apple_APFS_Recovery" => "Apple APFS recovery",
        "Apple_HFS" => "Apple HFS/HFS+",
        "Apple_Boot" => "Apple Boot",
        "Apple_RAID" => "Apple RAID member",
        "Microsoft Basic Data" => "Microsoft basic data",
        other => other,
    }
    .to_string()
}

fn is_apfs_store_content(c: &str) -> bool {
    c.starts_with("Apple_APFS")
}

fn is_raid_member_content(c: &str) -> bool {
    c.starts_with("Apple_RAID")
}

fn push_unique(v: &mut Vec<String>, s: String) {
    if !s.is_empty() && !v.contains(&s) {
        v.push(s);
    }
}

struct Ctx<'a> {
    s: &'a Snapshot,
    system_disks: HashSet<String>,
    /// Container references that hold the running system.
    system_containers: HashSet<String>,
    /// Partition ids that belong to an AppleRAID set.
    raid_members: HashSet<String>,
}

impl Ctx<'_> {
    fn info(&self, id: &str) -> Option<&Info> {
        self.s.infos.get(id)
    }

    fn mount_points(&self, id: &str, listed: Option<&str>, extra: &[String]) -> Vec<String> {
        let mut v = Vec::new();
        if let Some(m) = self.info(id).and_then(|i| i.mount_point.clone()) {
            push_unique(&mut v, m);
        }
        if let Some(m) = listed {
            push_unique(&mut v, m.to_string());
        }
        for m in extra {
            push_unique(&mut v, m.clone());
        }
        v
    }

    fn in_use(&self, mounts: &[String], system: bool) -> bool {
        if system {
            return true;
        }
        mounts
            .iter()
            .any(|m| self.s.busy.get(m).copied().unwrap_or(true))
    }

    /// Volumes (and, for a physical disk, partitions) of one `diskutil list` entry.
    fn entry_volumes(&self, e: &ListDisk, backing: &[String]) -> (Vec<Partition>, Vec<Volume>) {
        let mut parts = Vec::new();
        let mut vols = Vec::new();
        let mut offset = FIRST_PARTITION_OFFSET;
        for (idx, p) in e.partitions.iter().enumerate() {
            let number = slice_number(&p.id).unwrap_or(idx as u32 + 1);
            let mut part = Partition {
                id: p.id.clone(),
                number,
                device_path: Some(format!("/dev/{}", p.id)),
                offset_bytes: offset,
                size_bytes: p.size,
                type_id: Some(p.content.clone()),
                type_name: Some(type_name(&p.content)),
                name: p.name.clone(),
                volume_id: None,
            };
            offset = offset.saturating_add(p.size);
            if !is_apfs_store_content(&p.content) {
                let v = self.partition_volume(p, backing);
                part.volume_id = Some(v.id.clone());
                vols.push(v);
            }
            parts.push(part);
        }
        if e.partitions.is_empty()
            && !e.content.is_empty()
            && !e.content.ends_with("_partition_scheme")
            && !is_apfs_store_content(&e.content)
        {
            vols.push(self.whole_disk_volume(e, backing));
        }
        (parts, vols)
    }

    fn partition_volume(&self, p: &ListPart, backing: &[String]) -> Volume {
        let info = self.info(&p.id);
        let mounts = self.mount_points(&p.id, p.mount_point.as_deref(), &[]);
        let member = is_raid_member_content(&p.content) && self.raid_members.contains(&p.id);
        let in_use = member || self.in_use(&mounts, false) && !mounts.is_empty();
        Volume {
            id: p.id.clone(),
            device_path: Some(format!("/dev/{}", p.id)),
            fs: fs_of(info, &p.content),
            label: info
                .and_then(|i| i.volume_name.clone())
                .or_else(|| p.name.clone())
                .unwrap_or_default(),
            mount_points: mounts,
            drive_letter: None,
            size_bytes: info.and_then(|i| i.size).filter(|s| *s > 0).unwrap_or(p.size),
            free_bytes: info.and_then(|i| i.free_space),
            in_use,
            backing_disks: backing.to_vec(),
        }
    }

    fn whole_disk_volume(&self, e: &ListDisk, backing: &[String]) -> Volume {
        let info = self.info(&e.id);
        let mounts = self.mount_points(&e.id, e.mount_point.as_deref(), &[]);
        let in_use = !mounts.is_empty() && self.in_use(&mounts, false);
        Volume {
            id: e.id.clone(),
            device_path: Some(format!("/dev/{}", e.id)),
            fs: fs_of(info, &e.content),
            label: info
                .and_then(|i| i.volume_name.clone())
                .or_else(|| e.volume_name.clone())
                .unwrap_or_default(),
            mount_points: mounts,
            drive_letter: None,
            size_bytes: info.and_then(|i| i.size).filter(|s| *s > 0).unwrap_or(e.size),
            free_bytes: info.and_then(|i| i.free_space),
            in_use,
            backing_disks: backing.to_vec(),
        }
    }
}

fn serial_of(s: &Snapshot, id: &str) -> String {
    if let Some(sn) = s.serials.get(id) {
        return sn.clone();
    }
    if let Some(path) = s.images.get(id) {
        return image_serial(path);
    }
    s.infos
        .get(id)
        .and_then(|i| i.disk_uuid.as_deref())
        .map(|u| format!("uuid-{u}"))
        .unwrap_or_default()
}

/// What the elevated identity guard re-checks before a write: `image:<path>` for a disk image,
/// `uuid:<GUID>` when diskutil reports a disk UUID, else nothing (the guard then checks size and
/// media name).
fn stable_id_of(s: &Snapshot, id: &str) -> Option<String> {
    if let Some(path) = s.images.get(id) {
        return Some(format!("image:{path}"));
    }
    s.infos
        .get(id)
        .and_then(|i| i.disk_uuid.as_deref())
        .filter(|u| !u.is_empty())
        .map(|u| format!("uuid:{u}"))
}

fn level_of(s: &str) -> RaidLevel {
    match s.to_ascii_lowercase().as_str() {
        "mirror" | "mirrored" | "raid1" => RaidLevel::Raid1,
        "stripe" | "striped" | "raid0" => RaidLevel::Raid0,
        "concat" | "concatenated" | "linear" => RaidLevel::Linear,
        _ => RaidLevel::Other(s.to_string()),
    }
}

fn member_state(status: &str, spare: bool) -> MemberState {
    if spare {
        return MemberState::Spare;
    }
    match status.to_ascii_lowercase().as_str() {
        "online" | "ok" => MemberState::Active,
        "rebuilding" | "resyncing" => MemberState::Rebuilding,
        "failed" | "offline" | "degraded" => MemberState::Faulty,
        "missing" => MemberState::Missing,
        "removed" => MemberState::Removed,
        _ => MemberState::Unknown,
    }
}

/// Build the layout from parsed tool output. Pure.
pub fn assemble(s: &Snapshot) -> Layout {
    let raid_devices: HashSet<String> = s.raid.iter().filter_map(|r| r.device.clone()).collect();
    let raid_members: HashSet<String> = s
        .raid
        .iter()
        .flat_map(|r| r.members.iter().filter_map(|m| m.device.clone()))
        .collect();

    // APFS containers: from `apfs list` when it worked, else from the synthesized entries of
    // `diskutil list`.
    let mut containers: Vec<ApfsContainer> = s.apfs.clone();
    for e in s.list.iter().filter(|e| !e.apfs_stores.is_empty()) {
        if containers.iter().any(|c| c.reference == e.id) {
            continue;
        }
        containers.push(ApfsContainer {
            reference: e.id.clone(),
            capacity_ceiling: e.size,
            capacity_free: s.infos.get(&e.id).and_then(|i| i.free_space).unwrap_or(0),
            stores: e.apfs_stores.clone(),
            fusion: e.apfs_stores.len() > 1,
            volumes: e
                .apfs_volumes
                .iter()
                .map(|v| super::diskutil::ApfsVolume {
                    id: v.id.clone(),
                    name: v.name.clone(),
                    capacity_in_use: v.capacity_in_use,
                    ..Default::default()
                })
                .collect(),
        });
    }
    let store_disks = |c: &ApfsContainer| -> Vec<String> {
        let mut v = Vec::new();
        for st in &c.stores {
            if let Some(d) = whole_disk_of(st) {
                push_unique(&mut v, d);
            }
        }
        v
    };

    // The disks under the running system.
    let mut system_disks: HashSet<String> = HashSet::new();
    let mut system_containers: HashSet<String> = HashSet::new();
    let mut boot_disk: Option<String> = None;
    if let Some(r) = &s.root {
        let mut stores = r.apfs_stores.clone();
        if let Some(cref) = r.apfs_container.clone().or_else(|| r.parent_whole_disk.clone())
            && let Some(c) = containers.iter().find(|c| c.reference == cref)
        {
            system_containers.insert(cref.clone());
            if stores.is_empty() {
                stores = c.stores.clone();
            }
        }
        for st in &stores {
            if let Some(d) = whole_disk_of(st) {
                system_disks.insert(d);
            }
        }
        if stores.is_empty()
            && let Some(parent) = &r.parent_whole_disk
        {
            if let Some(set) = s.raid.iter().find(|x| x.device.as_deref() == Some(parent)) {
                for m in &set.members {
                    if let Some(d) = m.device.as_deref().and_then(whole_disk_of) {
                        system_disks.insert(d);
                    }
                }
            } else {
                system_disks.insert(parent.clone());
            }
        }
        boot_disk = r.booter.as_deref().and_then(whole_disk_of);
    }

    let ctx = Ctx {
        s,
        system_disks,
        system_containers,
        raid_members,
    };

    let mut layout = Layout::default();

    // Physical and disk-image disks.
    for e in &s.list {
        if !e.apfs_stores.is_empty() || raid_devices.contains(&e.id) || !is_safe_id(&e.id) {
            continue;
        }
        let info = s.infos.get(&e.id);
        let bus = bus_of(info);
        let media = media_of(info, &bus);
        let backing = vec![e.id.clone()];
        let (partitions, volumes) = ctx.entry_volumes(e, &backing);
        let block = info.and_then(|i| i.block_size).unwrap_or(512);
        let removable = info.is_some_and(|i| i.removable || i.internal == Some(false));
        layout.disks.push(Disk {
            id: e.id.clone(),
            device_path: format!("/dev/{}", e.id),
            model: info
                .and_then(|i| i.media_name.clone().or_else(|| i.io_name.clone()))
                .unwrap_or_else(|| "Unknown disk".into()),
            serial: serial_of(s, &e.id),
            firmware: None,
            bus,
            media,
            size_bytes: info.and_then(|i| i.size).filter(|n| *n > 0).unwrap_or(e.size),
            logical_sector_size: block,
            physical_sector_size: block,
            partition_style: style_of(e),
            is_system: ctx.system_disks.contains(&e.id),
            is_boot: boot_disk.as_deref() == Some(e.id.as_str()),
            removable,
            partitions,
            stable_id: stable_id_of(s, &e.id),
            content: DiskContent::Read,
        });
        layout.volumes.extend(volumes);
    }
    let disk_ids: HashSet<String> = layout.disks.iter().map(|d| d.id.clone()).collect();
    let known_disk = |id: &str| disk_ids.contains(id);

    // APFS containers: a pool set plus one volume per APFS volume.
    let mut apfs_sets = Vec::new();
    let mut apfs_volumes = Vec::new();
    for c in &containers {
        let backing: Vec<String> = store_disks(c).into_iter().filter(|d| known_disk(d)).collect();
        let listed = s.list.iter().find(|e| e.id == c.reference);
        let system = ctx.system_containers.contains(&c.reference);
        let mut volume_ids = Vec::new();
        for v in &c.volumes {
            let lv = listed.and_then(|e| e.apfs_volumes.iter().find(|x| x.id == v.id));
            let mounts = ctx.mount_points(
                &v.id,
                lv.and_then(|x| x.mount_point.as_deref()),
                lv.map(|x| x.snapshot_mounts.as_slice()).unwrap_or(&[]),
            );
            let used = v.capacity_in_use.or_else(|| lv.and_then(|x| x.capacity_in_use));
            let in_use = !mounts.is_empty() && ctx.in_use(&mounts, system) || system;
            apfs_volumes.push(Volume {
                id: v.id.clone(),
                device_path: Some(format!("/dev/{}", v.id)),
                fs: Some(FsKind::Apfs),
                label: v.name.clone().unwrap_or_default(),
                mount_points: mounts,
                drive_letter: None,
                size_bytes: used.map_or(c.capacity_ceiling, |u| u.saturating_add(c.capacity_free)),
                free_bytes: Some(c.capacity_free),
                in_use,
                backing_disks: backing.clone(),
            });
            volume_ids.push(v.id.clone());
        }
        apfs_sets.push(RaidSet {
            id: c.reference.clone(),
            name: format!("APFS container {}", c.reference),
            kind: RaidKind::ApfsContainer,
            level: RaidLevel::Pool,
            size_bytes: c.capacity_ceiling,
            members: c
                .stores
                .iter()
                .map(|st| RaidMember {
                    disk_id: whole_disk_of(st).filter(|d| known_disk(d)),
                    device: format!("/dev/{st}"),
                    state: MemberState::Active,
                    size_bytes: s.infos.get(st).and_then(|i| i.size).or_else(|| {
                        s.list
                            .iter()
                            .flat_map(|e| e.partitions.iter())
                            .find(|p| p.id == *st)
                            .map(|p| p.size)
                    }),
                })
                .collect(),
            degraded: false,
            rebuild_progress: None,
            scrub_progress: None,
            volume_ids,
        });
    }
    layout.volumes.extend(apfs_volumes);

    // AppleRAID sets: the virtual disk's volumes plus a set.
    let mut raid_sets = Vec::new();
    for r in &s.raid {
        let members: Vec<RaidMember> = r
            .members
            .iter()
            .map(|m| {
                let dev = m.device.clone();
                RaidMember {
                    disk_id: dev.as_deref().and_then(whole_disk_of).filter(|d| known_disk(d)),
                    device: dev
                        .as_ref()
                        .map(|d| format!("/dev/{d}"))
                        .or_else(|| m.uuid.clone())
                        .unwrap_or_default(),
                    state: member_state(&m.status, m.spare),
                    size_bytes: m.size,
                }
            })
            .collect();
        let backing: Vec<String> = {
            let mut v = Vec::new();
            for m in &members {
                if let Some(d) = &m.disk_id {
                    push_unique(&mut v, d.clone());
                }
            }
            v
        };
        let mut volume_ids = Vec::new();
        if let Some(dev) = &r.device
            && let Some(e) = s.list.iter().find(|e| &e.id == dev)
        {
            let (_, vols) = ctx.entry_volumes(e, &backing);
            for mut v in vols {
                // Mounted volumes of a live set cannot be treated as idle without proof.
                v.in_use = v.in_use || !v.mount_points.is_empty() && ctx.in_use(&v.mount_points, false);
                volume_ids.push(v.id.clone());
                layout.volumes.push(v);
            }
        }
        let degraded = !r.status.eq_ignore_ascii_case("online");
        let rebuilding = members.iter().any(|m| m.state == MemberState::Rebuilding);
        raid_sets.push(RaidSet {
            id: r.device.clone().unwrap_or_else(|| r.uuid.clone()),
            name: if r.name.is_empty() { r.uuid.clone() } else { r.name.clone() },
            kind: RaidKind::AppleRaid,
            level: level_of(&r.level),
            size_bytes: r.size,
            members,
            degraded,
            rebuild_progress: if rebuilding || r.status.eq_ignore_ascii_case("rebuilding") {
                Some(r.rebuild_percent.unwrap_or(0.0))
            } else {
                None
            },
            scrub_progress: None,
            volume_ids,
        });
    }
    layout.raid_sets.extend(apfs_sets);
    layout.raid_sets.extend(raid_sets);

    // `/` is mounted from a snapshot device (`disk3s1s1`); make sure some volume owns it, because
    // the safety engine refuses everything when no volume contains a protected path.
    if let Some(r) = &s.root {
        let owns = layout
            .volumes
            .iter()
            .any(|v| v.mount_points.iter().any(|m| m == "/"));
        if !owns {
            let mut candidates = vec![r.id.clone()];
            if let Some(pos) = r.id.rfind('s')
                && pos > 4
            {
                candidates.push(r.id[..pos].to_string());
            }
            for c in candidates {
                if let Some(v) = layout.volumes.iter_mut().find(|v| v.id == c) {
                    push_unique(&mut v.mount_points, "/".into());
                    v.in_use = true;
                    break;
                }
            }
        }
    }
    layout
}

// ---------------------------------------------------------------------------------------------
// Gathering
// ---------------------------------------------------------------------------------------------

/// Reads the real system through a [`CommandRunner`].
#[derive(Clone)]
pub struct MacInventory {
    pub(crate) runner: Arc<dyn CommandRunner>,
}

impl Default for MacInventory {
    fn default() -> Self {
        Self::new()
    }
}

impl MacInventory {
    pub fn new() -> Self {
        Self::with_runner(Arc::new(SystemRunner))
    }

    pub fn with_runner(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }

    pub(crate) fn runner(&self) -> &dyn CommandRunner {
        self.runner.as_ref()
    }

    /// Stdout of a successful run; `None` on spawn failure or a non-zero exit.
    fn run_ok(&self, program: &str, args: &[&str]) -> Option<String> {
        let out = self.runner.run(&CommandSpec::new(program, args.iter().copied())).ok()?;
        out.success().then_some(out.stdout)
    }

    pub(crate) fn info(&self, id: &str) -> Option<Info> {
        let text = self.run_ok("diskutil", &["info", "-plist", id])?;
        parse_info(&text).ok()
    }

    /// One snapshot of the machine.
    pub fn snapshot(&self) -> Result<Snapshot> {
        let out = self
            .runner
            .run(&CommandSpec::new("diskutil", ["list", "-plist"]))
            .map_err(|e| DiskError::Unsupported(format!("cannot run diskutil: {e}")))?;
        if !out.success() {
            return Err(DiskError::Unsupported(format!(
                "diskutil list failed: {}",
                out.stderr.trim()
            )));
        }
        let list = parse_list(&out.stdout)?;

        let mut ids: Vec<String> = Vec::new();
        for e in &list {
            ids.push(e.id.clone());
            ids.extend(e.partitions.iter().map(|p| p.id.clone()));
            ids.extend(e.apfs_volumes.iter().map(|v| v.id.clone()));
        }
        ids.retain(|i| is_safe_id(i));
        let infos = self.infos_parallel(&ids);

        let apfs = self
            .run_ok("diskutil", &["apfs", "list", "-plist"])
            .and_then(|t| parse_apfs_list(&t).ok())
            .unwrap_or_default();
        let raid = self
            .run_ok("diskutil", &["appleRAID", "list", "-plist"])
            .map(|t| parse_applerai(&t))
            .unwrap_or_default();
        let serials = self
            .run_ok(
                "system_profiler",
                &["-json", "SPNVMeDataType", "SPSerialATADataType", "SPUSBDataType", "SPThunderboltDataType"],
            )
            .map(|t| parse_serials(&t))
            .unwrap_or_default();
        let images = self
            .run_ok("hdiutil", &["info", "-plist"])
            .map(|t| parse_hdiutil_info(&t))
            .unwrap_or_default();
        let root = self.info("/");

        let mut mounts: Vec<String> = Vec::new();
        for e in &list {
            mounts.extend(e.mount_point.clone());
            for p in &e.partitions {
                mounts.extend(p.mount_point.clone());
            }
            for v in &e.apfs_volumes {
                mounts.extend(v.mount_point.clone());
            }
        }
        for i in infos.values() {
            mounts.extend(i.mount_point.clone());
        }
        mounts.retain(|m| m != "/" && !m.starts_with("/System/"));
        mounts.sort();
        mounts.dedup();
        let busy = self.busy_parallel(&mounts);

        Ok(Snapshot {
            list,
            infos,
            apfs,
            raid,
            serials,
            images,
            root,
            busy,
        })
    }

    fn infos_parallel(&self, ids: &[String]) -> HashMap<String, Info> {
        let mut out = HashMap::new();
        for chunk in ids.chunks(8) {
            let found: Vec<Option<Info>> = std::thread::scope(|sc| {
                let handles: Vec<_> = chunk.iter().map(|id| sc.spawn(|| self.info(id))).collect();
                handles.into_iter().map(|h| h.join().ok().flatten()).collect()
            });
            for (id, i) in chunk.iter().zip(found) {
                if let Some(i) = i {
                    out.insert(id.clone(), i);
                }
            }
        }
        out
    }

    /// `lsof +f -- <mount>` lists processes with files open on that file system. Exit 1 with no
    /// output proves nothing is open; anything else leaves the mount unknown (treated as busy).
    fn busy_parallel(&self, mounts: &[String]) -> HashMap<String, bool> {
        let mut out = HashMap::new();
        for chunk in mounts.chunks(4) {
            let found: Vec<Option<bool>> = std::thread::scope(|sc| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|m| {
                        sc.spawn(|| {
                            let o = self
                                .runner
                                .run(&CommandSpec::new("lsof", ["-n", "-P", "-t", "+f", "--", m.as_str()]))
                                .ok()?;
                            match (o.status, o.stdout.trim().is_empty()) {
                                (Some(0), false) => Some(true),
                                (Some(1), true) => Some(false),
                                _ => None,
                            }
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().ok().flatten()).collect()
            });
            for (m, b) in chunk.iter().zip(found) {
                if let Some(b) = b {
                    out.insert(m.clone(), b);
                }
            }
        }
        out
    }
}

impl crate::traits::DiskInventory for MacInventory {
    fn layout(&self) -> Result<Layout> {
        Ok(assemble(&self.snapshot()?))
    }
}

impl crate::traits::RaidStatus for MacInventory {
    fn raid_sets(&self) -> Result<Vec<RaidSet>> {
        use crate::traits::DiskInventory;
        Ok(self.layout()?.raid_sets)
    }
}

impl MacInventory {
    /// The disk id for a device path or id (`/dev/disk2s1` -> `disk2`), when it looks like one.
    pub fn disk_id_of(device: &str) -> Option<String> {
        whole_disk_of(strip_dev(device))
    }
}
