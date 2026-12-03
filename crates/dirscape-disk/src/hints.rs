//! Ready-to-copy `ds disk ...` command lines for the read-only front ends.
//!
//! The UI never changes a disk. For a selected disk or RAID set it shows the exact commands a
//! person would run in a terminal, with the real ids filled in. The commands print the plan and
//! change nothing until `--confirm` is added, so every hint ends without it and says what to add.
//!
//! Placeholders (`<label>`, `<size>`, `<fs>`, `<disk>`, `<member>`) stand for values only the
//! person can choose. [`CONFIRM_HINT`] is the `--confirm` argument: the plan itself says what it
//! needs (the last 4 characters of the disk serial, or the volume label), so the serial is not
//! repeated here.

use crate::model::{Disk, FsKind, Layout, PartitionStyle, RaidMember, RaidSet, Volume};

/// What to append to run a printed plan.
pub const CONFIRM_HINT: &str = "--confirm <serial-tail>";

/// One change a person can make from a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    /// What it does, in a few words.
    pub what: String,
    /// The command, without `--confirm`.
    pub command: String,
}

/// Why changes to this disk are not offered, when they are not.
pub fn blocked_reason(disk: &Disk) -> Option<&'static str> {
    if disk.is_system || disk.is_boot {
        Some("System or boot disk: Dirscape never changes it.")
    } else if disk.serial.trim().is_empty() {
        Some("No serial number: the change could not be confirmed against this disk.")
    } else {
        None
    }
}

fn quote(arg: &str) -> String {
    let arg = if arg.len() > 1 { arg.trim_end_matches(['\\', '/']) } else { arg };
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/' | '\\' | '+' | '=' | '@'));
    if plain { arg.to_string() } else { format!("\"{}\"", arg.replace('"', "\\\"")) }
}

fn volume_ref(v: &Volume) -> String {
    quote(&v.display_name())
}

fn fs_arg(fs: Option<&FsKind>) -> &'static str {
    match fs {
        Some(FsKind::Ntfs) => "ntfs",
        Some(FsKind::Refs) => "refs",
        Some(FsKind::Exfat) => "exfat",
        Some(FsKind::Fat32) => "fat32",
        Some(FsKind::Ext4) => "ext4",
        Some(FsKind::Xfs) => "xfs",
        Some(FsKind::Btrfs) => "btrfs",
        Some(FsKind::Apfs) => "apfs",
        Some(FsKind::HfsPlus) => "hfs-plus",
        _ => "<fs>",
    }
}

fn hint(what: impl Into<String>, command: String) -> Hint {
    Hint { what: what.into(), command }
}

/// Commands for one disk: its volumes first (label, format, mount or unmount), then the disk
/// itself (new partition, delete a partition, convert). Empty when [`blocked_reason`] says why.
pub fn disk_hints(layout: &Layout, disk: &Disk) -> Vec<Hint> {
    if blocked_reason(disk).is_some() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let id = quote(&disk.id);
    let vols: Vec<&Volume> = layout.volumes_on_disk(&disk.id).take(2).collect();
    // The most useful few come first (a front end may show only the first four): rename and
    // format the first volume, then the disk-level changes, then mount state and the rest.
    if let Some(v) = vols.first() {
        let (r, name) = (volume_ref(v), v.display_name());
        out.push(hint(format!("Rename {name}"), format!("ds disk label {r} <label>")));
        out.push(hint(format!("Erase and format {name}"), format!("ds disk format {r} --fs {}", fs_arg(v.fs.as_ref()))));
    }
    out.push(hint("New partition in free space", format!("ds disk partition create {id} --size <size> --fs <fs>")));
    if let Some(p) = disk.partitions.iter().find(|p| p.volume_id.is_none()).or(disk.partitions.first()) {
        out.push(hint(format!("Delete partition {}", p.number), format!("ds disk partition delete {}", quote(&p.id))));
    }
    if disk.partitions.is_empty() {
        let to = if disk.partition_style == PartitionStyle::Mbr { "gpt" } else { "mbr" };
        out.push(hint(format!("Convert the blank disk to {}", to.to_uppercase()), format!("ds disk convert {id} --to {to}")));
    }
    for (k, v) in vols.iter().enumerate() {
        let (r, name) = (volume_ref(v), v.display_name());
        if k > 0 {
            out.push(hint(format!("Rename {name}"), format!("ds disk label {r} <label>")));
            out.push(hint(format!("Erase and format {name}"), format!("ds disk format {r} --fs {}", fs_arg(v.fs.as_ref()))));
        }
        if v.is_mounted() {
            out.push(hint(format!("Unmount {name}"), format!("ds disk unmount {r}")));
        } else {
            out.push(hint(format!("Mount {name}"), format!("ds disk mount {r}")));
        }
    }
    out
}

fn is_down(m: &RaidMember) -> bool {
    use crate::model::MemberState::*;
    matches!(m.state, Faulty | Missing | Removed)
}

/// Commands for one RAID set or pool: scrub, add a disk, replace a failed member.
pub fn raid_hints(set: &RaidSet) -> Vec<Hint> {
    let id = quote(&set.id);
    let mut out = vec![
        hint("Check the set for errors", format!("ds disk raid-scrub {id}")),
        hint("Add a disk to the set", format!("ds disk raid-add {id} <disk>")),
    ];
    let member = set.members.iter().find(|m| is_down(m)).map(|m| quote(&m.device)).unwrap_or_else(|| "<member>".into());
    out.push(hint("Replace a member", format!("ds disk raid-replace {id} {member} <disk>")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    fn disk(id: &str, sys: bool) -> Disk {
        Disk {
            id: id.into(),
            device_path: format!("/dev/{id}"),
            model: "M".into(),
            serial: "SER12345".into(),
            firmware: None,
            bus: Bus::Usb,
            media: MediaKind::Ssd,
            size_bytes: 1 << 40,
            logical_sector_size: 512,
            physical_sector_size: 4096,
            partition_style: PartitionStyle::Gpt,
            is_system: sys,
            is_boot: false,
            removable: true,
            partitions: vec![],
            stable_id: None,
            content: DiskContent::Read,
        }
    }

    fn vol(id: &str, letter: Option<char>, label: &str) -> Volume {
        Volume {
            id: id.into(),
            device_path: None,
            fs: Some(FsKind::Ntfs),
            label: label.into(),
            mount_points: vec![],
            drive_letter: letter,
            size_bytes: 1000,
            free_bytes: Some(500),
            in_use: false,
            backing_disks: vec!["d1".into()],
        }
    }

    #[test]
    fn a_system_disk_gets_no_commands() {
        let l = Layout { disks: vec![disk("d0", true)], ..Default::default() };
        assert!(blocked_reason(&l.disks[0]).is_some());
        assert!(disk_hints(&l, &l.disks[0]).is_empty());
        let mut d = disk("d1", false);
        d.serial = "  ".into();
        assert!(disk_hints(&l, &d).is_empty());
    }

    #[test]
    fn volume_and_disk_commands_carry_the_real_ids() {
        let l = Layout {
            disks: vec![disk("d1", false)],
            volumes: vec![vol("v1", Some('E'), "Data"), vol("v2", None, "My Backup")],
            ..Default::default()
        };
        let h = disk_hints(&l, &l.disks[0]);
        let cmds: Vec<&str> = h.iter().map(|h| h.command.as_str()).collect();
        assert!(cmds.contains(&"ds disk label E: <label>"), "{cmds:?}");
        assert!(cmds.contains(&"ds disk format E: --fs ntfs"));
        assert!(cmds.contains(&"ds disk mount \"My Backup\""));
        assert!(cmds.contains(&"ds disk partition create d1 --size <size> --fs <fs>"));
        assert!(cmds.contains(&"ds disk convert d1 --to mbr"));
        assert!(h.iter().all(|h| !h.command.contains("--confirm")), "hints never carry the confirmation");
    }

    #[test]
    fn mount_points_lose_their_trailing_separator() {
        assert_eq!(quote("D:\\mnt\\x\\"), "D:\\mnt\\x");
        assert_eq!(quote("/"), "/");
        assert_eq!(quote("a b"), "\"a b\"");
    }

    #[test]
    fn raid_replace_names_the_failed_member() {
        let set = RaidSet {
            id: "md0".into(),
            name: "data".into(),
            kind: RaidKind::Mdadm,
            level: RaidLevel::Raid1,
            size_bytes: 1,
            members: vec![
                RaidMember { disk_id: None, device: "sda1".into(), state: MemberState::Active, size_bytes: None },
                RaidMember { disk_id: None, device: "sdb1".into(), state: MemberState::Faulty, size_bytes: None },
            ],
            degraded: true,
            rebuild_progress: None,
            scrub_progress: None,
            volume_ids: vec![],
        };
        let h = raid_hints(&set);
        assert!(h.iter().any(|h| h.command == "ds disk raid-replace md0 sdb1 <disk>"), "{h:?}");
    }
}
