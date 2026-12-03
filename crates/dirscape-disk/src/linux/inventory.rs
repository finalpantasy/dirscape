//! Disk, partition, volume and RAID inventory from `/sys`, `/proc`, superblock probing and the
//! optional LVM / btrfs / ZFS tools.
//!
//! Everything under `/sys` is world readable. Reading partition tables and superblocks needs
//! read access to the device node (root, or the `disk` group); without it the backend falls back
//! to the udev database and `/proc/self/mountinfo`, and labels or partition styles it cannot
//! learn stay unknown instead of being guessed.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::mounts::{
    Exclusive, MountEntry, OpenPaths, is_block_backed, parse_fstab, probe_exclusive,
    read_mountinfo, read_swaps, scan_open_paths, scan_other_namespaces,
};
use super::probe::{self, Table};
use super::raid::{self, BlockLookup};
use super::sysfs::{
    Paths, UdevInfo, by_id_links, list_names, loop_serial, pick_by_id, read_trim, read_u64,
    udev_for,
};
use crate::error::{DiskError, Result};
use crate::model::{
    Bus, Disk, DiskContent, FsKind, Layout, MediaKind, Partition, PartitionStyle, RaidSet, Volume,
};
use crate::runner::{CommandRunner, SystemRunner};
use crate::safety::owning_volume;
use crate::traits::{DiskInventory, RaidStatus};

/// Knobs for [`LinuxInventory`].
#[derive(Debug, Clone)]
pub struct InventoryOptions {
    /// List read-only loop devices (snap squashfs images). Off by default: they are noise.
    pub include_readonly_loops: bool,
    /// Look through `/proc/*/fd` to tell idle mounted volumes from busy ones. When off, or when
    /// some process cannot be inspected, mounted volumes are reported `in_use` (fail safe).
    pub scan_open_files: bool,
}

impl Default for InventoryOptions {
    fn default() -> Self {
        Self {
            include_readonly_loops: false,
            scan_open_files: true,
        }
    }
}

/// Read-only Linux inventory. Implements [`DiskInventory`] and [`RaidStatus`].
pub struct LinuxInventory {
    pub paths: Paths,
    pub opts: InventoryOptions,
    runner: Arc<dyn CommandRunner>,
}

impl Default for LinuxInventory {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxInventory {
    pub fn new() -> Self {
        Self::with(Paths::default(), InventoryOptions::default(), Arc::new(SystemRunner))
    }

    pub fn with(paths: Paths, opts: InventoryOptions, runner: Arc<dyn CommandRunner>) -> Self {
        Self { paths, opts, runner }
    }

    pub(crate) fn runner(&self) -> &dyn CommandRunner {
        self.runner.as_ref()
    }

    /// Everything the layout is made of, plus the topology the RAID code needs.
    fn scan(&self) -> Scan {
        let p = &self.paths;
        let mut topo = Topology {
            paths: p.clone(),
            disks: Vec::new(),
            part_parent: HashMap::new(),
            sizes: HashMap::new(),
        };
        let mut degraded = Vec::new();
        // Mount state is unknown for some device: unmounted volumes that an exclusive open
        // cannot prove free are then reported in use (fail closed).
        let mut uncertain = false;
        let mounts = match read_mountinfo(p) {
            Ok(m) => m,
            Err(e) => {
                degraded.push(format!("{e}; which volumes are mounted is unknown"));
                uncertain = true;
                Vec::new()
            }
        };
        let others = scan_other_namespaces(p, &mounts);
        if !others.complete {
            uncertain = true;
        }
        let swaps = read_swaps(p);
        let open = if self.opts.scan_open_files { scan_open_paths(p) } else { Default::default() };

        let mut kinds: Vec<(String, DevKind)> = Vec::new();
        for name in list_names(p.sys.join("block")) {
            let Some(kind) = self.classify(&name) else {
                continue;
            };
            if kind.is_disk() {
                topo.disks.push(name.clone());
            }
            kinds.push((name, kind));
        }

        // Partition map first, so every later lookup can walk from a partition to its disk.
        let mut disk_parts: Vec<(String, Vec<RawPart>)> = Vec::new();
        for (name, kind) in &kinds {
            if !kind.is_disk() {
                continue;
            }
            let parts = list_partitions(p, name);
            for rp in &parts {
                topo.part_parent.insert(rp.name.clone(), name.clone());
                topo.sizes.insert(rp.name.clone(), rp.size_bytes);
            }
            topo.sizes
                .insert(name.clone(), read_u64(p.block(name).join("size")).unwrap_or(0) * 512);
            disk_parts.push((name.clone(), parts));
        }

        // Every block device the kernel knows (also the ones not listed, such as read-only
        // snap loops), by `major:minor`, so a mount can always be traced to its device.
        let mut devno_name: HashMap<String, String> = HashMap::new();
        let mut dm_names: HashMap<String, String> = HashMap::new();
        for name in list_names(p.sys.join("block")) {
            if let Some(d) = read_trim(p.block(&name).join("dev")) {
                devno_name.insert(d, name.clone());
            }
            if let Some(dm) = read_trim(p.block(&name).join("dm/name")) {
                dm_names.insert(dm, name.clone());
            }
            for child in list_names(p.block(&name)) {
                let dir = p.block(&name).join(&child);
                if dir.join("partition").exists()
                    && let Some(d) = read_trim(dir.join("dev"))
                {
                    devno_name.insert(d, child);
                }
            }
        }
        let known: HashSet<&String> = devno_name.values().collect();

        // btrfs: every member of a mounted file system is listed under /sys/fs/btrfs/<uuid>,
        // whatever devno the mount shows (btrfs mounts carry an anonymous 0:NN devno).
        let btrfs = btrfs_members(p);
        // ZFS: datasets mount as `pool/dataset`; the pool's member devices come from zpool.
        let zfs_used = mounts.iter().chain(&others.entries).any(|m| m.fstype == "zfs")
            || !list_names(p.proc.join("spl/kstat/zfs")).is_empty();
        let zfs = if zfs_used { zfs_members(self.runner(), p, &dm_names) } else { Some(HashMap::new()) };
        if zfs_used && zfs.is_none() {
            uncertain = true;
        }
        let resolve = |m: &MountEntry| -> Vec<String> {
            let mut names: Vec<String> = Vec::new();
            if let Some(n) = devno_name.get(&m.devno) {
                names.push(n.clone());
            } else if let Some(n) = resolve_dev_path(p, &m.source, &dm_names) {
                names.push(n);
            }
            if m.fstype == "zfs"
                && let Some(z) = &zfs
                && let Some(devs) = z.get(m.source.split('/').next().unwrap_or(""))
            {
                names.extend(devs.iter().cloned());
            }
            for members in btrfs.values() {
                if names.iter().any(|n| members.contains(n)) {
                    names.extend(members.iter().cloned());
                }
            }
            names.sort();
            names.dedup();
            names.retain(|n| known.contains(n));
            names
        };
        let mut mounted: HashMap<String, Vec<MountEntry>> = HashMap::new();
        for m in &mounts {
            let names = resolve(m);
            if names.is_empty() && is_block_backed(m) {
                uncertain = true;
            }
            for n in names {
                mounted.entry(n).or_default().push(m.clone());
            }
        }
        let mut elsewhere: HashSet<String> = HashSet::new();
        for m in &others.entries {
            let names = resolve(m);
            if names.is_empty() && is_block_backed(m) {
                uncertain = true;
            }
            elsewhere.extend(names);
        }
        let mut pooled: HashSet<String> = btrfs.values().flatten().cloned().collect();
        if let Some(z) = &zfs {
            pooled.extend(z.values().flatten().cloned());
        }

        let by_id = by_id_links(p);
        let mut disks = Vec::new();
        let mut volumes: Vec<Volume> = Vec::new();
        let mut dm_volumes: Vec<(String, String)> = Vec::new();
        let ctx = VolCtx {
            paths: p,
            mounted: &mounted,
            elsewhere: &elsewhere,
            pooled: &pooled,
            uncertain,
            swaps: &swaps,
            open: &open,
        };

        for (name, parts) in &disk_parts {
            let kind = &kinds.iter().find(|(n, _)| n == name).unwrap().1;
            let (mut disk, vols) = self.build_disk(&ctx, name, kind, parts);
            if !matches!(kind, DevKind::Loop { .. }) {
                disk.stable_id = by_id
                    .get(name)
                    .and_then(|links| pick_by_id(links, &disk.serial))
                    .map(|l| p.dev.join("disk/by-id").join(l).to_string_lossy().into_owned());
            }
            disks.push(disk);
            volumes.extend(vols);
        }

        // Virtual block devices: md and device-mapper.
        for (name, kind) in &kinds {
            match kind {
                DevKind::Md | DevKind::Dm => {
                    let (id, dev_path) = if *kind == DevKind::Dm {
                        let dm = read_trim(p.block(name).join("dm/name")).unwrap_or_else(|| name.clone());
                        (dm.clone(), p.dev.join("mapper").join(&dm))
                    } else {
                        (name.clone(), p.dev.join(name))
                    };
                    let size = read_u64(p.block(name).join("size")).unwrap_or(0) * 512;
                    if size == 0 {
                        continue; // inactive array
                    }
                    let devno = read_trim(p.block(name).join("dev")).unwrap_or_default();
                    let v = ctx.volume(
                        &id,
                        name,
                        &devno,
                        &dev_path,
                        &p.dev.join(name),
                        size,
                        topo.backing(name, 0),
                        true,
                    );
                    if *kind == DevKind::Dm {
                        dm_volumes.push((id.clone(), id.clone()));
                    }
                    if let Some(v) = v {
                        volumes.push(v);
                    }
                }
                _ => {}
            }
        }

        let mut layout = Layout {
            disks,
            volumes,
            raid_sets: Vec::new(),
            degraded,
        };
        let hints = boot_hints(p, &mounts, &devno_name, &dm_names);
        mark_system_and_boot(&mut layout, &hints);
        Scan {
            layout,
            topo,
            dm_volumes,
        }
    }

    fn classify(&self, name: &str) -> Option<DevKind> {
        let p = &self.paths;
        let numbered = |prefix: &str| {
            name.strip_prefix(prefix)
                .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
        };
        if name.starts_with("ram") || name.starts_with("zram") || name.starts_with("fd") || name.starts_with("sr") {
            return None;
        }
        if is_hidden_nvme_path(name) {
            return None;
        }
        if numbered("md") {
            return Some(DevKind::Md);
        }
        if numbered("dm-") {
            return Some(DevKind::Dm);
        }
        let size = read_u64(p.block(name).join("size")).unwrap_or(0);
        if numbered("loop") {
            let backing = read_trim(p.block(name).join("loop/backing_file"))?;
            if size == 0 {
                return None;
            }
            if read_trim(p.block(name).join("ro")).as_deref() == Some("1") && !self.opts.include_readonly_loops {
                return None;
            }
            return Some(DevKind::Loop { backing });
        }
        if size == 0 {
            return None;
        }
        Some(DevKind::Physical)
    }

    fn build_disk(
        &self,
        ctx: &VolCtx<'_>,
        name: &str,
        kind: &DevKind,
        parts: &[RawPart],
    ) -> (Disk, Vec<Volume>) {
        let p = &self.paths;
        let base = p.block(name);
        let devno = read_trim(base.join("dev")).unwrap_or_default();
        let size = read_u64(base.join("size")).unwrap_or(0) * 512;
        let lss = read_u64(base.join("queue/logical_block_size")).unwrap_or(512) as u32;
        let pss = read_u64(base.join("queue/physical_block_size")).unwrap_or(512) as u32;
        let udev = udev_for(p, &devno);
        let dev_path = p.dev.join(name);

        let reader = open_reader(&dev_path);
        let mut table: Option<Table> = reader.as_ref().and_then(|r| probe::read_table(r, lss));
        // A FAT or NTFS boot sector also ends in 55 AA; a file system at offset 0 is not a table.
        if table.as_ref().is_some_and(|t| t.style == PartitionStyle::Mbr)
            && reader.as_ref().is_some_and(|r| probe::probe_fs(r).is_some())
        {
            table = None;
        }
        let readable = reader.as_ref().is_some_and(|r| r(0, 512).is_some_and(|b| b.len() == 512));

        // Whole-disk file systems are found by `volume` below.
        let style = match (&table, readable) {
            (Some(t), _) => t.style,
            (None, true) => {
                if parts.is_empty() { PartitionStyle::Raw } else { PartitionStyle::Unknown }
            }
            (None, false) => match udev.part_table.as_deref() {
                Some("gpt") => PartitionStyle::Gpt,
                Some("dos") => PartitionStyle::Mbr,
                _ if parts.is_empty() && udev.fs_type.is_some() => PartitionStyle::Raw,
                _ => PartitionStyle::Unknown,
            },
        };

        let mut partitions = Vec::new();
        let mut volumes = Vec::new();
        for rp in parts {
            let entry = table
                .as_ref()
                .and_then(|t| t.entries.iter().find(|e| e.first_lba * u64::from(lss) == rp.offset_bytes));
            let part_dev = p.dev.join(&rp.name);
            let part_udev = udev_for(p, &rp.devno);
            let vol = ctx.volume(
                &rp.name,
                &rp.name,
                &rp.devno,
                &part_dev,
                &part_dev,
                rp.size_bytes,
                vec![name.to_string()],
                false,
            );
            let volume_id = vol.as_ref().map(|v| v.id.clone());
            if let Some(v) = vol {
                volumes.push(v);
            }
            partitions.push(Partition {
                id: rp.name.clone(),
                number: rp.number,
                device_path: Some(part_dev.to_string_lossy().into_owned()),
                offset_bytes: rp.offset_bytes,
                size_bytes: rp.size_bytes,
                // udev knows the type without root; the ESP check needs it.
                type_id: entry.map(|e| e.type_id.clone()).or(part_udev.part_type.clone()),
                type_name: entry.and_then(|e| e.type_name.clone()),
                name: entry.and_then(|e| e.name.clone()),
                volume_id,
            });
        }
        partitions.sort_by_key(|p| p.number);

        if parts.is_empty() && matches!(style, PartitionStyle::Raw | PartitionStyle::Unknown) {
            let v = ctx.volume(name, name, &devno, &dev_path, &dev_path, size, vec![name.to_string()], false);
            // A whole-disk volume needs a signature or a mount; `volume` returns None otherwise.
            if let Some(v) = v {
                volumes.push(v);
            }
        }
        let content = match &reader {
            None => DiskContent::Unread,
            Some(_) if !readable => DiskContent::Unread,
            Some(r) if style == PartitionStyle::Raw && volumes.is_empty() && is_blank(r, size) => {
                DiskContent::Blank
            }
            Some(_) => DiskContent::Read,
        };

        let (model, serial, firmware, bus, media, removable) = match kind {
            DevKind::Loop { backing } => (
                format!(
                    "Loop device ({})",
                    Path::new(backing).file_name().and_then(|f| f.to_str()).unwrap_or("?")
                ),
                loop_serial(backing),
                None,
                Bus::Virtual,
                MediaKind::Unknown,
                false,
            ),
            _ => {
                let real = fs::canonicalize(&base).unwrap_or_else(|_| base.clone());
                let real_s = real.to_string_lossy();
                let bus = detect_bus(name, &real_s, &read_trim(base.join("device/model")).unwrap_or_default());
                let rotational = read_trim(base.join("queue/rotational"));
                let media = if name.starts_with("nvme") {
                    MediaKind::Nvme
                } else {
                    match rotational.as_deref() {
                        Some("1") => MediaKind::Rotational,
                        Some("0") => MediaKind::Ssd,
                        _ => MediaKind::Unknown,
                    }
                };
                let vendor = read_trim(base.join("device/vendor")).unwrap_or_default();
                let model = read_trim(base.join("device/model")).unwrap_or_default();
                let model = match (vendor.as_str(), model.as_str()) {
                    ("", "") => name.to_string(),
                    ("" | "ATA", m) => m.to_string(),
                    (v, "") => v.to_string(),
                    (v, m) => format!("{v} {m}"),
                };
                (
                    model,
                    disk_serial(&base, &udev),
                    read_trim(base.join("device/firmware_rev")).or_else(|| read_trim(base.join("device/rev"))),
                    bus,
                    media,
                    read_trim(base.join("removable")).as_deref() == Some("1"),
                )
            }
        };

        (
            Disk {
                id: name.to_string(),
                device_path: dev_path.to_string_lossy().into_owned(),
                model,
                serial,
                firmware,
                bus,
                media,
                size_bytes: size,
                logical_sector_size: lss,
                physical_sector_size: pss,
                partition_style: style,
                is_system: false,
                is_boot: false,
                removable,
                partitions,
                stable_id: match kind {
                    DevKind::Loop { backing } => Some(backing.trim().to_string()),
                    _ => None,
                },
                content,
            },
            volumes,
        )
    }

    fn sets(&self, scan: &Scan) -> Vec<RaidSet> {
        let p = &self.paths;
        let mut sets = Vec::new();
        if let Ok(text) = fs::read_to_string(p.proc.join("mdstat")) {
            let mut aliases = HashMap::new();
            for n in list_names(p.dev.join("md")) {
                if let Ok(t) = fs::read_link(p.dev.join("md").join(&n))
                    && let Some(target) = t.file_name().and_then(|f| f.to_str())
                {
                    aliases.insert(target.to_string(), n);
                }
            }
            let mut arrays = raid::parse_mdstat(&text);
            raid::apply_md_sysfs(&mut arrays, &p.sys);
            sets.extend(raid::md_to_sets(&arrays, &aliases, &scan.topo));
        }
        sets.extend(raid::collect_pools(self.runner(), &scan.topo, &scan.dm_volumes));
        sets
    }
}

impl DiskInventory for LinuxInventory {
    fn layout(&self) -> Result<Layout> {
        let mut scan = self.scan();
        if scan.layout.disks.is_empty() && !self.paths.sys.join("block").exists() {
            return Err(DiskError::Unsupported(format!(
                "{} is not readable; is this Linux?",
                self.paths.sys.display()
            )));
        }
        let sets = self.sets(&scan);
        // md arrays are volumes too (already added); link their ids.
        scan.layout.raid_sets = sets;
        Ok(scan.layout)
    }
}

impl RaidStatus for LinuxInventory {
    fn raid_sets(&self) -> Result<Vec<RaidSet>> {
        let scan = self.scan();
        Ok(self.sets(&scan))
    }
}

// ---------------------------------------------------------------------------------------------

struct Scan {
    layout: Layout,
    topo: Topology,
    /// `(dm name, volume id)` of every device-mapper volume.
    dm_volumes: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DevKind {
    Physical,
    Loop { backing: String },
    Md,
    Dm,
}

impl DevKind {
    fn is_disk(&self) -> bool {
        matches!(self, DevKind::Physical | DevKind::Loop { .. })
    }
}

struct RawPart {
    name: String,
    number: u32,
    devno: String,
    offset_bytes: u64,
    size_bytes: u64,
}

fn list_partitions(p: &Paths, disk: &str) -> Vec<RawPart> {
    let base = p.block(disk);
    let mut out = Vec::new();
    for child in list_names(&base) {
        let dir = base.join(&child);
        let Some(number) = read_u64(dir.join("partition")) else {
            continue;
        };
        out.push(RawPart {
            name: child,
            number: number as u32,
            devno: read_trim(dir.join("dev")).unwrap_or_default(),
            offset_bytes: read_u64(dir.join("start")).unwrap_or(0) * 512,
            size_bytes: read_u64(dir.join("size")).unwrap_or(0) * 512,
        });
    }
    out.sort_by_key(|r| r.number);
    out
}

/// Which disks a block device ultimately lives on.
pub(crate) struct Topology {
    paths: Paths,
    disks: Vec<String>,
    part_parent: HashMap<String, String>,
    sizes: HashMap<String, u64>,
}

impl Topology {
    pub(crate) fn backing(&self, name: &str, depth: u8) -> Vec<String> {
        if let Some(parent) = self.part_parent.get(name) {
            return vec![parent.clone()];
        }
        if self.disks.iter().any(|d| d == name) {
            return vec![name.to_string()];
        }
        if depth > 8 {
            return vec![];
        }
        let mut out: Vec<String> = Vec::new();
        for slave in list_names(self.paths.block(name).join("slaves")) {
            for d in self.backing(&slave, depth + 1) {
                if !out.contains(&d) {
                    out.push(d);
                }
            }
        }
        out
    }
}

impl BlockLookup for Topology {
    fn disk_of(&self, device_name: &str) -> Option<String> {
        // Names may come from symlinks such as /dev/disk/by-id/x.
        let name = Path::new(&self.paths.dev.join(device_name))
            .canonicalize()
            .ok()
            .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
            .unwrap_or_else(|| device_name.to_string());
        self.backing(&name, 0).into_iter().next()
    }
    fn size_of(&self, device_name: &str) -> Option<u64> {
        self.sizes.get(device_name).copied()
    }
}

/// Shared inputs for building volumes.
struct VolCtx<'a> {
    paths: &'a Paths,
    /// Mounts in this namespace, by the kernel name of every device behind them.
    mounted: &'a HashMap<String, Vec<MountEntry>>,
    /// Devices mounted in another mount namespace.
    elsewhere: &'a HashSet<String>,
    /// Members of a mounted btrfs file system or an imported ZFS pool.
    pooled: &'a HashSet<String>,
    /// Some mount could not be traced to its device (or the mount table is unreadable).
    uncertain: bool,
    swaps: &'a [String],
    open: &'a OpenPaths,
}

impl VolCtx<'_> {
    /// A volume for a block device if it holds a file system, a RAID/LVM signature or a mount.
    #[allow(clippy::too_many_arguments)]
    fn volume(
        &self,
        id: &str,
        sys_name: &str,
        devno: &str,
        shown_path: &Path,
        read_path: &Path,
        size_bytes: u64,
        backing_disks: Vec<String>,
        always: bool,
    ) -> Option<Volume> {
        let mounted_as: Vec<&MountEntry> = self.mounted.get(sys_name).map(|v| v.iter().collect()).unwrap_or_default();
        let reader = open_reader(read_path);
        let probed = reader.as_ref().and_then(|r| probe::probe_fs(r));
        let udev: UdevInfo = udev_for(self.paths, devno);
        let swap_active = self.swaps.iter().any(|s| {
            Path::new(s) == read_path
                || Path::new(s) == shown_path
                || fs::canonicalize(s).is_ok_and(|c| c == read_path)
        });

        let fs = probed
            .as_ref()
            .map(|p| p.kind.clone())
            .or_else(|| udev.fs_type.as_deref().map(fs_from_name))
            .or_else(|| mounted_as.first().map(|m| fs_from_name(&m.fstype)))
            .or_else(|| swap_active.then_some(FsKind::Swap));
        // Not mounted here: is it mounted (or held) anywhere else?
        let exclusive = if mounted_as.is_empty() { probe_exclusive(read_path) } else { Exclusive::Unknown };
        let elsewhere = self.elsewhere.contains(sys_name);
        let pooled = self.pooled.contains(sys_name);
        let undetermined = mounted_as.is_empty() && self.uncertain && exclusive != Exclusive::Free;
        let held_unseen = elsewhere || pooled || exclusive == Exclusive::Busy || undetermined;
        if fs.is_none() && mounted_as.is_empty() && !always && !held_unseen {
            // Unformatted partition, or one we are not allowed to read: no volume. Logical
            // devices (md, device-mapper) are volumes even when blank, so they can be formatted.
            return None;
        }
        let label = probed
            .as_ref()
            .map(|p| p.label.clone())
            .filter(|l| !l.is_empty())
            .or_else(|| udev.fs_label.clone())
            .unwrap_or_default();

        let mut mount_points: Vec<String> = Vec::new();
        for m in &mounted_as {
            if !mount_points.contains(&m.mount_point) {
                mount_points.push(m.mount_point.clone());
            }
        }
        let free_bytes = mounted_as
            .iter()
            .find(|m| m.root == "/")
            .or(mounted_as.first())
            .and_then(|m| statvfs_free(&m.mount_point));

        let holders = !list_names(self.paths.class_block(sys_name).join("holders")).is_empty();
        let busy_mount = mount_points
            .iter()
            .any(|m| self.open.uses_mount(m) != Some(false));
        let in_use = holders || swap_active || busy_mount || held_unseen;

        Some(Volume {
            id: id.to_string(),
            device_path: Some(shown_path.to_string_lossy().into_owned()),
            fs,
            label,
            mount_points,
            drive_letter: None,
            size_bytes,
            free_bytes,
            in_use,
            backing_disks,
        })
    }
}

/// `nvme0c0n1`: the per-controller path node of a multipath namespace; `nvme0n1` is the real one.
fn is_hidden_nvme_path(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("nvme") else {
        return false;
    };
    let parts: Vec<&str> = rest.split(['c', 'n']).collect();
    parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

pub(crate) fn fs_from_name(n: &str) -> FsKind {
    match n {
        "ext4" => FsKind::Ext4,
        "ext3" => FsKind::Ext3,
        "ext2" => FsKind::Ext2,
        "xfs" => FsKind::Xfs,
        "btrfs" => FsKind::Btrfs,
        "vfat" | "fat32" | "msdos" => FsKind::Fat32,
        "exfat" => FsKind::Exfat,
        "ntfs" | "ntfs3" => FsKind::Ntfs,
        "swap" => FsKind::Swap,
        "LVM2_member" => FsKind::LvmPv,
        "linux_raid_member" => FsKind::MdMember,
        "zfs" | "zfs_member" => FsKind::Zfs,
        o => FsKind::Other(o.to_string()),
    }
}

fn open_reader(path: &Path) -> Option<impl Fn(u64, usize) -> Option<Vec<u8>>> {
    let f = File::open(path).ok()?;
    Some(move |off: u64, len: usize| {
        let mut buf = vec![0u8; len];
        let mut done = 0;
        while done < len {
            match f.read_at(&mut buf[done..], off + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return if done == 0 { None } else { Some(buf[..done].to_vec()) },
            }
        }
        buf.truncate(done);
        (done > 0).then_some(buf)
    })
}

fn statvfs_free(path: &str) -> Option<u64> {
    let c = CString::new(path).ok()?;
    // SAFETY: `s` is a zeroed plain-old-data struct that statvfs fills in; `c` is NUL terminated.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut s) };
    (rc == 0).then(|| (s.f_bavail as u64).saturating_mul(s.f_frsize as u64))
}

fn detect_bus(name: &str, real_path: &str, model: &str) -> Bus {
    if name.starts_with("nvme") || real_path.contains("/nvme/") {
        Bus::Nvme
    } else if real_path.contains("/usb") {
        Bus::Usb
    } else if name.starts_with("mmcblk") {
        Bus::Sd
    } else if real_path.contains("/virtio") || real_path.contains("/vmbus") || real_path.contains("/vbd") || model == "Virtual Disk" {
        Bus::Virtual
    } else if real_path.contains("/ata") {
        Bus::Sata
    } else if real_path.contains("/sas") || real_path.contains("/end_device") {
        Bus::Sas
    } else if real_path.contains("/host") || real_path.contains("/target") {
        Bus::Scsi
    } else {
        Bus::Unknown
    }
}

/// The best stable hardware identifier the kernel or udev gives for a disk.
fn disk_serial(base: &Path, udev: &UdevInfo) -> String {
    for f in ["device/serial", "serial"] {
        if let Some(s) = read_trim(base.join(f)) {
            return s;
        }
    }
    if let Some(s) = &udev.serial {
        return s.clone();
    }
    if let Some(w) = read_trim(base.join("device/wwid")) {
        // "naa.6002248...", "eui.0025...", "t10.ATA     MODEL     SERIAL"
        let id = w.split_once('.').map_or(w.as_str(), |(_, r)| r);
        return id.split_whitespace().last().unwrap_or(id).to_string();
    }
    String::new()
}

/// Mount points that hold the boot loader.
const BOOT_PATHS: [&str; 3] = ["/boot", "/boot/efi", "/efi"];

/// What the mount table and `/etc/fstab` say about the boot partitions.
#[derive(Debug, Default, Clone)]
pub(crate) struct BootHints {
    /// fstab entries for a boot path: `(mount point, kernel name of the device)`, `None` when
    /// the entry names a device that cannot be found.
    pub fstab: Vec<(String, Option<String>)>,
    /// Boot paths whose only mount here is an autofs trigger (systemd automount): the real file
    /// system mounts on first access, so the mount table does not show its device yet.
    pub autofs_only: Vec<String>,
    /// Boot paths with a real (non-autofs) mount here.
    pub mounted: Vec<String>,
}

pub(crate) fn boot_hints(
    p: &Paths,
    mounts: &[MountEntry],
    devno_name: &HashMap<String, String>,
    dm_names: &HashMap<String, String>,
) -> BootHints {
    let mut h = BootHints::default();
    for bp in BOOT_PATHS {
        let here: Vec<&MountEntry> = mounts.iter().filter(|m| m.mount_point == bp).collect();
        if here.iter().any(|m| m.fstype != "autofs") {
            h.mounted.push(bp.to_string());
        } else if !here.is_empty() {
            h.autofs_only.push(bp.to_string());
        }
    }
    let Ok(text) = fs::read_to_string(p.etc.join("fstab")) else {
        return h;
    };
    // Every partition and disk with its udev facts, to match UUID=/LABEL=/PARTUUID=/PARTLABEL=.
    let udev: Vec<(String, UdevInfo)> = devno_name
        .iter()
        .map(|(devno, name)| (name.clone(), udev_for(p, devno)))
        .collect();
    for e in parse_fstab(&text) {
        let mp = e.mount_point.trim_end_matches('/');
        if !BOOT_PATHS.contains(&mp) {
            continue;
        }
        let by = |dir: &str, key: &str| -> Option<String> {
            fs::canonicalize(p.dev.join("disk").join(dir).join(key))
                .ok()
                .and_then(|c| c.file_name().map(|f| f.to_string_lossy().into_owned()))
                .filter(|n| devno_name.values().any(|v| v == n))
        };
        let pick = |f: &dyn Fn(&UdevInfo) -> Option<&String>, key: &str| -> Option<String> {
            udev.iter()
                .find(|(_, u)| f(u).is_some_and(|v| v.eq_ignore_ascii_case(key)))
                .map(|(n, _)| n.clone())
        };
        let spec = e.spec.as_str();
        let dev = if let Some(k) = spec.strip_prefix("UUID=") {
            by("by-uuid", k).or_else(|| pick(&|u| u.fs_uuid.as_ref(), k))
        } else if let Some(k) = spec.strip_prefix("PARTUUID=") {
            by("by-partuuid", k).or_else(|| pick(&|u| u.part_uuid.as_ref(), k))
        } else if let Some(k) = spec.strip_prefix("LABEL=") {
            by("by-label", k).or_else(|| pick(&|u| u.fs_label.as_ref(), k))
        } else if let Some(k) = spec.strip_prefix("PARTLABEL=") {
            by("by-partlabel", k).or_else(|| pick(&|u| u.part_name.as_ref(), k))
        } else {
            resolve_dev_path(p, spec, dm_names).filter(|n| devno_name.values().any(|v| v == n))
        };
        h.fstab.push((mp.to_string(), dev));
    }
    h
}

/// GPT type of the EFI system partition, and its MBR type.
const ESP_GPT: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";

fn is_esp(p: &Partition) -> bool {
    p.type_id.as_deref().is_some_and(|t| {
        let t = t.to_ascii_lowercase();
        t == ESP_GPT || t == "ef" || t == "0xef"
    })
}

/// Flag the disks behind `/` as system, and as boot: the ones behind `/boot`, `/boot/efi` and
/// `/efi`, every disk holding an EFI system partition, and the disks of the `/etc/fstab`
/// entries for those paths. When a boot path is only an automount trigger (or its fstab entry
/// names a device that cannot be found) and nothing else locates the boot partition, the
/// layout is marked degraded, so nothing destructive runs (fail closed).
pub(crate) fn mark_system_and_boot(layout: &mut Layout, hints: &BootHints) {
    let backing = |l: &Layout, path: &str| -> HashSet<String> {
        owning_volume(l, &PathBuf::from(path))
            .map(|v| v.backing_disks.iter().cloned().collect())
            .unwrap_or_default()
    };
    let system = backing(layout, "/");
    let mut boot = HashSet::new();
    for path in BOOT_PATHS {
        boot.extend(backing(layout, path));
    }
    let mut esp_found = false;
    for d in &layout.disks {
        if d.partitions.iter().any(is_esp) {
            boot.insert(d.id.clone());
            esp_found = true;
        }
    }
    let disk_of = |l: &Layout, name: &str| -> Vec<String> {
        if let Some((d, _)) = l.find_partition(name) {
            return vec![d.id.clone()];
        }
        if l.disk(name).is_some() {
            return vec![name.to_string()];
        }
        l.volume(name).map(|v| v.backing_disks.clone()).unwrap_or_default()
    };
    let mut fstab_found = false;
    let mut unsure = Vec::new();
    for (mp, dev) in &hints.fstab {
        match dev {
            Some(n) => {
                let ds = disk_of(layout, n);
                fstab_found |= !ds.is_empty();
                boot.extend(ds);
            }
            None if !hints.mounted.contains(mp) => unsure.push(mp.clone()),
            None => {}
        }
    }
    for mp in &hints.autofs_only {
        let resolved = hints.fstab.iter().any(|(m, d)| m == mp && d.is_some());
        if !resolved && !esp_found && !fstab_found {
            unsure.push(mp.clone());
        }
    }
    for d in &mut layout.disks {
        d.is_system = system.contains(&d.id);
        d.is_boot = boot.contains(&d.id);
    }
    unsure.sort();
    unsure.dedup();
    if !unsure.is_empty() {
        layout.degraded.push(format!(
            "the device behind {} cannot be located, so the boot disk is unknown",
            unsure.join(", ")
        ));
    }
}

/// Kernel name of the device a `/dev/...` path names (`/dev/sdb1`, `/dev/mapper/vg-lv`,
/// `/dev/disk/by-uuid/...`).
fn resolve_dev_path(p: &Paths, path: &str, dm_names: &HashMap<String, String>) -> Option<String> {
    let rest = path.strip_prefix("/dev/")?;
    if rest.is_empty() || rest.split('/').any(|c| c == "..") {
        return None;
    }
    if let Ok(c) = fs::canonicalize(p.dev.join(rest))
        && let Some(f) = c.file_name()
    {
        return Some(f.to_string_lossy().into_owned());
    }
    if let Some(dm) = rest.strip_prefix("mapper/") {
        return dm_names.get(dm).cloned();
    }
    (!rest.contains('/')).then(|| rest.to_string())
}

/// Members of every mounted btrfs file system: uuid -> kernel names.
fn btrfs_members(p: &Paths) -> HashMap<String, Vec<String>> {
    let base = p.sys.join("fs/btrfs");
    let mut out = HashMap::new();
    for uuid in list_names(&base) {
        let devs = list_names(base.join(&uuid).join("devices"));
        if !devs.is_empty() {
            out.insert(uuid, devs);
        }
    }
    out
}

/// Members of every imported ZFS pool: pool -> kernel names. `None` when `zpool` cannot be run.
fn zfs_members(
    runner: &dyn CommandRunner,
    p: &Paths,
    dm_names: &HashMap<String, String>,
) -> Option<HashMap<String, Vec<String>>> {
    let run = |args: &[&str]| -> Option<String> {
        let out = runner
            .run(&crate::runner::CommandSpec::new("zpool", args.iter().copied()))
            .ok()?;
        out.success().then_some(out.stdout)
    };
    let list = run(&["list", "-H", "-p", "-o", "name,size,health"])?;
    let mut out = HashMap::new();
    for mut pool in raid::parse_zpool_list(&list) {
        let st = run(&["status", "-P", &pool.name])?;
        raid::parse_zpool_status(&mut pool, &st);
        let names: Vec<String> = pool
            .devices
            .iter()
            .filter_map(|(d, _)| resolve_dev_path(p, d, dm_names))
            .collect();
        out.insert(pool.name.clone(), names);
    }
    Some(out)
}

/// The start and end of the disk (1 MiB each, where partition tables and file system, RAID,
/// LVM and ZFS labels live) are all zeros.
fn is_blank(r: &impl Fn(u64, usize) -> Option<Vec<u8>>, size: u64) -> bool {
    const SPAN: u64 = 1 << 20;
    let zero = |off: u64, len: u64| -> bool {
        r(off, len as usize).is_some_and(|b| b.len() as u64 == len && b.iter().all(|&x| x == 0))
    };
    if size == 0 {
        return false;
    }
    let head = size.min(SPAN);
    zero(0, head) && (size <= SPAN || zero(size - size.min(SPAN), size.min(SPAN)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::RecordingRunner;

    /// Build a fake /sys, /proc and /dev tree.
    struct Fake {
        dir: tempfile::TempDir,
    }

    impl Fake {
        fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap() }
        }
        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }
        fn put(&self, rel: &str, content: &str) {
            let p = self.path(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        fn disk(&self, name: &str, sectors: u64, devno: &str, model: &str, serial: &str) {
            let b = format!("sys/block/{name}");
            self.put(&format!("{b}/size"), &sectors.to_string());
            self.put(&format!("{b}/dev"), devno);
            self.put(&format!("{b}/queue/logical_block_size"), "512");
            self.put(&format!("{b}/queue/physical_block_size"), "4096");
            self.put(&format!("{b}/queue/rotational"), "0");
            self.put(&format!("{b}/removable"), "0");
            self.put(&format!("{b}/device/model"), model);
            self.put(&format!("{b}/device/serial"), serial);
        }
        fn part(&self, disk: &str, name: &str, n: u32, start: u64, sectors: u64, devno: &str) {
            let b = format!("sys/block/{disk}/{name}");
            self.put(&format!("{b}/partition"), &n.to_string());
            self.put(&format!("{b}/start"), &start.to_string());
            self.put(&format!("{b}/size"), &sectors.to_string());
            self.put(&format!("{b}/dev"), devno);
        }
        fn inv(&self) -> LinuxInventory {
            LinuxInventory::with(
                Paths {
                    sys: self.path("sys"),
                    proc: self.path("proc"),
                    dev: self.path("dev"),
                    udev_data: self.path("udev"),
                    etc: self.path("etc"),
                },
                InventoryOptions { include_readonly_loops: false, scan_open_files: false },
                Arc::new(RecordingRunner::new()),
            )
        }
    }

    #[test]
    fn fake_tree_layout() {
        let f = Fake::new();
        f.disk("nvme0n1", 2_000_000, "259:0", "Samsung SSD 990", "S7XXNJ0W123456A");
        f.part("nvme0n1", "nvme0n1p1", 1, 2048, 1_000_000, "259:1");
        f.part("nvme0n1", "nvme0n1p2", 2, 1_002_048, 900_000, "259:2");
        f.disk("sdb", 4_000_000, "8:16", "Backup", "WD-ABCD9876");
        f.part("sdb", "sdb1", 1, 2048, 3_000_000, "8:17");
        f.put(
            "proc/self/mountinfo",
            "30 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n31 30 259:1 / /boot/efi rw - vfat /dev/nvme0n1p1 rw\n40 30 8:17 / /mnt/backup rw - ext4 /dev/sdb1 rw\n",
        );
        f.put("proc/swaps", "Filename Type Size Used Priority\n");
        // Hidden multipath node and a ram disk must not show up.
        f.disk("nvme0c0n1", 1000, "259:9", "x", "y");
        f.put("sys/block/ram0/size", "8192");
        // A read-only snap loop is hidden by default.
        f.put("sys/block/loop3/size", "100");
        f.put("sys/block/loop3/ro", "1");
        f.put("sys/block/loop3/loop/backing_file", "/var/lib/snapd/snaps/core.snap");
        f.put("sys/block/loop3/dev", "7:3");
        // An attached read-write loop appears with a synthetic serial.
        f.put("sys/block/loop4/size", "524288");
        f.put("sys/block/loop4/ro", "0");
        f.put("sys/block/loop4/loop/backing_file", "/tmp/x/disk.img");
        f.put("sys/block/loop4/dev", "7:4");
        // An unattached loop is hidden.
        f.put("sys/block/loop5/size", "0");

        let l = f.inv().layout().unwrap();
        let ids: Vec<&str> = l.disks.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["loop4", "nvme0n1", "sdb"]);

        let nv = l.disk("nvme0n1").unwrap();
        assert_eq!(nv.serial, "S7XXNJ0W123456A");
        assert_eq!(nv.bus, Bus::Nvme);
        assert_eq!(nv.media, MediaKind::Nvme);
        assert_eq!(nv.size_bytes, 2_000_000 * 512);
        assert_eq!(nv.physical_sector_size, 4096);
        assert_eq!(nv.partitions.len(), 2);
        assert_eq!(nv.partitions[1].offset_bytes, 1_002_048 * 512);
        assert!(nv.is_system, "root lives on nvme0n1p2");
        assert!(nv.is_boot, "/boot/efi lives on nvme0n1p1");
        let sdb = l.disk("sdb").unwrap();
        assert!(!sdb.is_system && !sdb.is_boot);

        let lp = l.disk("loop4").unwrap();
        assert_eq!(lp.serial, loop_serial("/tmp/x/disk.img"));
        assert_eq!(lp.bus, Bus::Virtual);

        // Volumes come from mountinfo when the device nodes cannot be read.
        let root = l.volume("nvme0n1p2").unwrap();
        assert_eq!(root.fs, Some(FsKind::Ext4));
        assert_eq!(root.mount_points, vec!["/".to_string()]);
        assert_eq!(root.backing_disks, vec!["nvme0n1".to_string()]);
        assert!(root.in_use, "no open-file scan: mounted volumes are in use");
        assert_eq!(l.volume("nvme0n1p1").unwrap().fs, Some(FsKind::Fat32));
        assert_eq!(l.volumes_on_disk("sdb").count(), 1);
        assert_eq!(nv.partitions[1].volume_id.as_deref(), Some("nvme0n1p2"));
        // Unreadable device nodes: the table style is unknown, not guessed.
        assert_eq!(nv.partition_style, PartitionStyle::Unknown);
    }

    #[test]
    fn md_volume_and_holders() {
        let f = Fake::new();
        f.disk("sdb", 1_000_000, "8:16", "A", "SNB");
        f.disk("sdc", 1_000_000, "8:32", "B", "SNC");
        f.put("sys/block/sdb/holders/md0", "");
        f.put("sys/class/block/sdb/holders/md0", "");
        f.put("sys/block/md0/size", "999000");
        f.put("sys/block/md0/dev", "9:0");
        // md0 slaves: symlinks are not needed, a directory entry per slave is enough here.
        f.put("sys/block/md0/slaves/sdb", "");
        f.put("sys/block/md0/slaves/sdc", "");
        f.put("proc/self/mountinfo", "");
        f.put(
            "proc/mdstat",
            "Personalities : [raid1]\nmd0 : active raid1 sdc[1] sdb[0]\n      499500 blocks super 1.2 [2/2] [UU]\n\nunused devices: <none>\n",
        );
        f.put("udev/b9:0", "E:ID_FS_TYPE=ext4\nE:ID_FS_LABEL=raid\n");
        let l = f.inv().layout().unwrap();
        let md = l.volume("md0").unwrap();
        assert_eq!(md.label, "raid");
        assert_eq!(md.backing_disks, vec!["sdb".to_string(), "sdc".to_string()]);
        assert_eq!(l.raid_sets.len(), 1);
        assert_eq!(l.raid_sets[0].members.len(), 2);
        assert_eq!(l.raid_sets[0].members[0].disk_id.as_deref(), Some("sdb"));
        assert!(!l.raid_sets[0].degraded);
    }

    #[test]
    fn no_sysfs_is_unsupported() {
        let f = Fake::new();
        assert!(matches!(f.inv().layout(), Err(DiskError::Unsupported(_))));
    }

    /// Two data disks (sdb, sdc) with one partition each, and an OS disk (sda).
    fn three_disks() -> Fake {
        let f = Fake::new();
        f.disk("sda", 1_000_000, "8:0", "OS", "OS-SERIAL-1");
        f.part("sda", "sda1", 1, 2048, 900_000, "8:1");
        f.disk("sdb", 1_000_000, "8:16", "B", "SER-B-0001");
        f.part("sdb", "sdb1", 1, 2048, 900_000, "8:17");
        f.disk("sdc", 1_000_000, "8:32", "C", "SER-C-0001");
        f.part("sdc", "sdc1", 1, 2048, 900_000, "8:33");
        f.put("udev/b8:1", "E:ID_FS_TYPE=ext4\n");
        f.put("udev/b8:17", "E:ID_FS_TYPE=ext4\n");
        f.put("udev/b8:33", "E:ID_FS_TYPE=ext4\n");
        f.put("proc/swaps", "Filename Type Size Used Priority\n");
        f
    }
    const ROOT: &str = "30 1 8:1 / / rw - ext4 /dev/sda1 rw\n";

    /// Finding 1: a btrfs mount shows an anonymous `0:NN` devno; every member listed in
    /// /sys/fs/btrfs must count as mounted.
    #[test]
    fn btrfs_mount_marks_every_member_device() {
        let f = three_disks();
        f.put("proc/self/mountinfo", &format!("{ROOT}40 30 0:45 / /mnt/pool rw - btrfs /dev/sdb1 rw\n"));
        f.put("sys/fs/btrfs/0c1d-uuid/devices/sdb1", "");
        f.put("sys/fs/btrfs/0c1d-uuid/devices/sdc1", "");
        let l = f.inv().layout().unwrap();
        for v in ["sdb1", "sdc1"] {
            let v = l.volume(v).unwrap_or_else(|| panic!("no volume {v}"));
            assert!(v.in_use, "{} is part of a mounted btrfs", v.id);
            assert_eq!(v.mount_points, vec!["/mnt/pool".to_string()], "{}", v.id);
        }
        assert!(l.degraded.is_empty(), "{:?}", l.degraded);
    }

    /// Finding 1: a mount that exists only in another process's mount namespace.
    #[test]
    fn mount_in_another_namespace_is_in_use() {
        let f = three_disks();
        f.put("proc/self/mountinfo", ROOT);
        f.put("proc/4242/mountinfo", &format!("{ROOT}50 30 8:33 / /srv/data rw - ext4 /dev/sdc1 rw\n"));
        let l = f.inv().layout().unwrap();
        let c = l.volume("sdc1").unwrap();
        assert!(c.in_use && !c.is_mounted(), "{c:?}");
        assert!(!l.volume("sdb1").unwrap().in_use, "nothing holds sdb1");
    }

    /// Finding 1: when other processes are hidden from us, an unmounted volume cannot be proven
    /// free, so it is in use (fail closed).
    #[test]
    fn hidden_processes_make_unmounted_volumes_in_use() {
        let f = three_disks();
        f.put("proc/self/mountinfo", &format!("{ROOT}25 30 0:5 / /proc rw - proc proc rw,hidepid=2\n"));
        let l = f.inv().layout().unwrap();
        assert!(l.volume("sdb1").unwrap().in_use);
        let f = three_disks();
        f.put("proc/self/mountinfo", &format!("{ROOT}25 30 0:5 / /proc rw - proc proc rw\n"));
        assert!(!f.inv().layout().unwrap().volume("sdb1").unwrap().in_use);
    }

    /// Finding 1: no mount table at all means mount state is unknown everywhere.
    #[test]
    fn unreadable_mount_table_degrades_the_inventory() {
        let f = three_disks();
        let l = f.inv().layout().unwrap();
        assert!(l.degraded.iter().any(|d| d.contains("mountinfo")), "{:?}", l.degraded);
        assert!(l.volume("sdb1").unwrap().in_use);
    }

    /// Finding 1: a block-backed mount whose device cannot be traced.
    #[test]
    fn untraceable_block_mount_fails_closed() {
        let f = three_disks();
        f.put("proc/self/mountinfo", &format!("{ROOT}60 30 0:77 / /mnt/x rw - xfs /dev/disk/by-uuid/gone rw\n"));
        assert!(f.inv().layout().unwrap().volume("sdb1").unwrap().in_use);
    }

    /// Finding 7: a disk holding an EFI system partition is a boot disk, mounted or not.
    #[test]
    fn esp_partition_type_marks_the_disk_boot() {
        let f = three_disks();
        f.put("proc/self/mountinfo", ROOT);
        f.put("udev/b8:17", "E:ID_FS_TYPE=vfat\nE:ID_PART_ENTRY_TYPE=c12a7328-f81f-11d2-ba4b-00a0c93ec93b\n");
        let l = f.inv().layout().unwrap();
        assert!(l.disk("sdb").unwrap().is_boot);
        assert!(!l.disk("sdc").unwrap().is_boot);
        assert!(l.disk("sda").unwrap().is_system);
    }

    /// Finding 7: the partition fstab names for /boot/efi is boot even when it is not mounted.
    #[test]
    fn fstab_boot_entry_marks_the_disk_boot() {
        let f = three_disks();
        f.put("proc/self/mountinfo", ROOT);
        f.put("udev/b8:33", "E:ID_FS_TYPE=vfat\nE:ID_PART_ENTRY_UUID=abcd-01\n");
        f.put("etc/fstab", "# comment\nUUID=x / ext4 defaults 0 1\nPARTUUID=ABCD-01 /boot/efi vfat umask=0077 0 1\n");
        let l = f.inv().layout().unwrap();
        assert!(l.disk("sdc").unwrap().is_boot);
        assert!(!l.disk("sdb").unwrap().is_boot);
        assert!(l.degraded.is_empty(), "{:?}", l.degraded);
    }

    /// Finding 7: /boot/efi behind a systemd automount that was never triggered, with nothing
    /// else naming the ESP: the boot disk is unknown, so the inventory is degraded.
    #[test]
    fn autofs_boot_efi_without_other_evidence_degrades() {
        let f = three_disks();
        f.put("proc/self/mountinfo", &format!("{ROOT}45 30 0:50 / /boot/efi rw - autofs systemd-1 rw,fd=1\n"));
        let l = f.inv().layout().unwrap();
        assert!(l.degraded.iter().any(|d| d.contains("/boot/efi")), "{:?}", l.degraded);
        // With an ESP on sdb, that disk is boot and the layout is usable.
        f.put("udev/b8:17", "E:ID_FS_TYPE=vfat\nE:ID_PART_ENTRY_TYPE=C12A7328-F81F-11D2-BA4B-00A0C93EC93B\n");
        let l = f.inv().layout().unwrap();
        assert!(l.degraded.is_empty(), "{:?}", l.degraded);
        assert!(l.disk("sdb").unwrap().is_boot);
    }

    /// Finding 7: an fstab boot entry naming a device that does not exist is not ignored.
    #[test]
    fn fstab_boot_entry_for_a_missing_device_degrades() {
        let f = three_disks();
        f.put("proc/self/mountinfo", ROOT);
        f.put("etc/fstab", "UUID=0000-DEAD /boot vfat defaults 0 2\n");
        let l = f.inv().layout().unwrap();
        assert!(l.degraded.iter().any(|d| d.contains("/boot")), "{:?}", l.degraded);
    }

    /// Finding 2: physical disks carry their /dev/disk/by-id path for the elevated guard.
    #[test]
    fn physical_disks_get_a_by_id_stable_id() {
        let f = three_disks();
        f.put("proc/self/mountinfo", ROOT);
        fs::create_dir_all(f.path("dev/disk/by-id")).unwrap();
        f.put("dev/sdb", "");
        std::os::unix::fs::symlink("../../sdb", f.path("dev/disk/by-id/ata-B_SER-B-0001")).unwrap();
        std::os::unix::fs::symlink("../../sdb", f.path("dev/disk/by-id/wwn-0x5000")).unwrap();
        let l = f.inv().layout().unwrap();
        let want = f.path("dev/disk/by-id/ata-B_SER-B-0001").to_string_lossy().into_owned();
        assert_eq!(l.disk("sdb").unwrap().stable_id.as_deref(), Some(want.as_str()));
        assert_eq!(l.disk("sdc").unwrap().stable_id, None);
    }
}
