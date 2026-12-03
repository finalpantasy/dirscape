//! `ds disks`, `ds disk ...`, `ds raid`: disk inventory, health, RAID status, speed and surface
//! tests, and the disk changes.
//!
//! The read side goes through `dirscape_disk::system::reader()`. Changes go through the
//! `DiskManager`, in this process, and the manager does the safety work: it names the target disk,
//! lists what would be lost, refuses system, boot and data disks, and runs only with the typed
//! confirmation. Elevation is asked for per action, by the manager, never held by the service.
//! This file has no force flag and no way around a refusal; `--agent` cannot run a change at all.

use super::{check_fields, fmt_for, page_limit, take_page};
use crate::cli::*;
use crate::diskfmt::{self, DISK_FIELDS, DiskDetail, HEALTH_FIELDS, HealthRow, RAID_FIELDS, health_row};
use crate::err::{CliError, CliResult};
use crate::schema::{BenchOutput, DiskActionOutput};
use crate::{fmt, out};
use dirscape_disk::bench::{self, BenchConfig, BenchPhase};
use dirscape_disk::surface::{self, ScanOptions};
use dirscape_disk::system::{self, Reader};
use dirscape_disk::{
    Confirmation, DiskError, DiskManager, DiskOps, FsKind, Layout, Operation, PartitionStyle, Plan, RaidKind,
    RaidLevel,
};
use std::path::{Path, PathBuf};

fn disk_error(e: DiskError) -> CliError {
    match e {
        DiskError::Refused(r) => CliError::Refused(r.to_string()),
        DiskError::NotFound(m) => CliError::Usage(format!("not found: {m}")),
        DiskError::Invalid(m) => CliError::Usage(m),
        DiskError::Unsupported(m) => CliError::Unsupported(m),
        DiskError::CommandFailed { index, message, report } => {
            let detail = report
                .results
                .get(index)
                .map(|r| r.output.stderr.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(|s| format!(": {s}"))
                .unwrap_or_default();
            CliError::Other(format!("command {index} failed: {message}{detail}"))
        }
        other => CliError::Other(other.to_string()),
    }
}

fn layout(reader: &dyn Reader) -> CliResult<Layout> {
    reader.layout().map_err(disk_error)
}

// ---- reads -------------------------------------------------------------------------------

pub fn disks(g: &Global) -> CliResult<()> {
    check_fields(g, DISK_FIELDS)?;
    let reader = system::reader();
    let lay = layout(reader.as_ref())?;
    if g.json {
        out::json(&lay);
        return Ok(());
    }
    if g.agent {
        let mut f = fmt_for(g, None);
        let limit = page_limit(g, None, usize::MAX);
        let total = lay.disks.len() as u64;
        // Only the disk rows are paged; the volumes stay whole because rows name them.
        let mut shown = lay;
        f.page = take_page(g, &mut shown.disks, limit, Some(total));
        out::emit(&diskfmt::disks_agent(&shown, &f));
        return Ok(());
    }
    out::emit(&diskfmt::disks_human(&lay));
    Ok(())
}

pub fn raid(g: &Global) -> CliResult<()> {
    check_fields(g, RAID_FIELDS)?;
    let reader = system::reader();
    let mut sets = reader.raid_sets().map_err(disk_error)?;
    if g.json {
        out::json(&serde_json::json!({ "raid_sets": sets }));
    } else if g.agent {
        let mut f = fmt_for(g, None);
        let total = sets.len() as u64;
        f.page = take_page(g, &mut sets, page_limit(g, None, usize::MAX), Some(total));
        out::emit(&diskfmt::raid_agent(&sets, &f));
    } else {
        out::emit(&diskfmt::raid_human(&sets));
    }
    Ok(())
}

pub fn disk(g: &Global, a: DiskArgs) -> CliResult<()> {
    match a.op {
        None => match a.id {
            Some(id) => detail(g, &id),
            None => Err(CliError::Usage("name a disk id (see `ds disks`) or a subcommand (see `ds disk --help`)".into())),
        },
        Some(DiskCmd::Health(h)) => health(g, h),
        Some(DiskCmd::Bench(b)) => bench_cmd(g, b),
        Some(DiskCmd::Scan(s)) => scan_cmd(g, s),
        Some(change) => change_cmd(g, change),
    }
}

fn detail(g: &Global, id: &str) -> CliResult<()> {
    let reader = system::reader();
    let lay = layout(reader.as_ref())?;
    let disk = lay.disk(id).cloned().ok_or_else(|| CliError::Usage(format!("no disk with id '{id}'; see `ds disks`")))?;
    let volumes = lay.volumes_on_disk(id).cloned().collect();
    let health = health_row(reader.as_ref(), id);
    let d = DiskDetail { disk, volumes, health };
    if g.json {
        out::json(&d);
    } else if g.agent {
        out::emit(&diskfmt::detail_agent(&d));
    } else {
        out::emit(&diskfmt::detail_human(&d));
    }
    Ok(())
}

fn health(g: &Global, a: DiskHealthArgs) -> CliResult<()> {
    check_fields(g, HEALTH_FIELDS)?;
    let reader = system::reader();
    let lay = layout(reader.as_ref())?;
    let mut ids: Vec<String> = match &a.id {
        Some(id) => {
            if lay.disk(id).is_none() {
                return Err(CliError::Usage(format!("no disk with id '{id}'; see `ds disks`")));
            }
            vec![id.clone()]
        }
        None => lay.disks.iter().map(|d| d.id.clone()).collect(),
    };
    let total = ids.len() as u64;
    let mut f = fmt_for(g, None);
    if g.agent {
        f.page = take_page(g, &mut ids, page_limit(g, None, usize::MAX), Some(total));
    }
    let rows: Vec<HealthRow> = ids.iter().map(|id| health_row(reader.as_ref(), id)).collect();
    if g.json {
        out::json(&serde_json::json!({ "health": rows }));
    } else if g.agent {
        out::emit(&diskfmt::health_agent(&rows, &f));
    } else {
        out::emit(&diskfmt::health_human(&rows));
    }
    Ok(())
}

// ---- bench and surface scan --------------------------------------------------------------

/// A folder on the volume named by the user: an existing folder, a drive letter, a mount point,
/// a volume id or a unique label.
fn volume_dir(lay: &Layout, arg: &str) -> CliResult<PathBuf> {
    let arg = arg.trim();
    let bytes = arg.as_bytes();
    let letter_only = bytes.len() <= 3
        && bytes.first().is_some_and(|b| b.is_ascii_alphabetic())
        && (bytes.len() == 1 || bytes.get(1) == Some(&b':'))
        && bytes.get(2).is_none_or(|b| *b == b'\\' || *b == b'/');
    if letter_only && cfg!(windows) {
        let p = PathBuf::from(format!("{}:{}", &arg[..1].to_ascii_uppercase(), std::path::MAIN_SEPARATOR));
        if p.is_dir() {
            return Ok(p);
        }
    }
    let direct = Path::new(arg);
    if direct.is_dir() {
        return Ok(direct.to_path_buf());
    }
    let id = resolve_volume(lay, arg)?;
    let v = lay.volume(&id).expect("resolved above");
    if let Some(m) = v.mount_points.first() {
        return Ok(PathBuf::from(m));
    }
    if let Some(l) = v.drive_letter {
        return Ok(PathBuf::from(format!("{l}:{}", std::path::MAIN_SEPARATOR)));
    }
    Err(CliError::Usage(format!("volume '{arg}' is not mounted; mount it first")))
}

fn bench_cmd(g: &Global, a: DiskBenchArgs) -> CliResult<()> {
    let reader = system::reader();
    let lay = layout(reader.as_ref())?;
    let dir = volume_dir(&lay, &a.volume)?;
    let size = fmt::parse_size(&a.size).map_err(CliError::Usage)?;
    let mut cfg = BenchConfig::new(&dir);
    cfg.file_size = size;
    cfg.rand_duration = std::time::Duration::from_secs(a.seconds.max(1));
    let show = out::stderr_is_terminal() && !g.quiet && !g.json && !g.agent;
    let mut last = std::time::Instant::now();
    let result = bench::run(&cfg, &mut |p| {
        if show && last.elapsed() > std::time::Duration::from_millis(250) {
            last = std::time::Instant::now();
            eprint!("\r{:?} {:.0}%      ", p.phase, p.fraction * 100.0);
        }
        true
    })
    .map_err(disk_error)?;
    if show {
        eprint!("\r{:40}\r", "");
    }
    if g.json {
        out::json(&BenchOutput { directory: dir.to_string_lossy().into_owned(), result });
        return Ok(());
    }
    let phases = [
        (BenchPhase::SeqWrite, "seq write", &result.seq_write),
        (BenchPhase::SeqRead, "seq read", &result.seq_read),
        (BenchPhase::RandWrite, "random write", &result.rand_write),
        (BenchPhase::RandRead, "random read", &result.rand_read),
    ];
    if g.agent {
        for (_, name, r) in phases.iter() {
            if let Some(r) = r {
                out::emitln(&format!("{}\t{:.0} MB/s\t{:.0} IOPS", name.replace(' ', "_"), r.mb_per_s, r.iops));
            }
        }
        out::emitln(&format!(
            "{} file{}",
            af_size(result.file_size),
            if result.cache_bypassed { "" } else { "; OS cache not bypassed" }
        ));
    } else {
        let rows: Vec<Vec<String>> = phases
            .iter()
            .filter_map(|(_, name, r)| {
                r.as_ref().map(|r| vec![name.to_string(), format!("{:.0} MB/s", r.mb_per_s), format!("{:.0}", r.iops)])
            })
            .collect();
        out::emit(&fmt::table(
            &["test", "speed", "IOPS"],
            &[fmt::Align::Left, fmt::Align::Right, fmt::Align::Right],
            &rows,
        ));
        if !g.quiet {
            eprintln!(
                "{} test file in {}{}",
                fmt::size(result.file_size, false),
                dir.display(),
                if result.cache_bypassed { "" } else { "; the OS cache could not be bypassed, so reads may look fast" }
            );
        }
    }
    Ok(())
}

fn af_size(n: u64) -> String {
    dirscape_agent::format::human_size(n)
}

fn scan_cmd(g: &Global, a: DiskScanArgs) -> CliResult<()> {
    let reader = system::reader();
    let lay = layout(reader.as_ref())?;
    let (path, disk_size) = match lay.disk(&a.device) {
        Some(d) => (PathBuf::from(&d.device_path), Some(d.size_bytes)),
        None => (PathBuf::from(&a.device), None),
    };
    let mut opts = ScanOptions::default();
    opts.size = match &a.size {
        Some(s) => Some(fmt::parse_size(s).map_err(CliError::Usage)?),
        // Raw disks on Windows need the size up front; the inventory knows it.
        None => disk_size,
    };
    let show = out::stderr_is_terminal() && !g.quiet && !g.json && !g.agent;
    let mut last = std::time::Instant::now();
    let report = surface::scan_path(&path, &opts, &mut |p| {
        if show && last.elapsed() > std::time::Duration::from_millis(250) {
            last = std::time::Instant::now();
            eprint!(
                "\r{:.0}%  unreadable {}      ",
                p.bytes_done as f64 * 100.0 / p.total_bytes.max(1) as f64,
                fmt::size(p.unreadable_bytes, false)
            );
        }
        true
    })
    .map_err(disk_error)?;
    if show {
        eprint!("\r{:50}\r", "");
    }
    if g.json {
        out::json(&report);
        return Ok(());
    }
    let compact = g.agent;
    out::emitln(&format!(
        "scanned {} of {} in {:.0} s: {} unreadable in {} range{}{}",
        fmt::size(report.bytes_scanned, compact),
        fmt::size(report.total_bytes, compact),
        report.seconds,
        fmt::size(report.unreadable_bytes, compact),
        report.unreadable.len(),
        if report.unreadable.len() == 1 { "" } else { "s" },
        if report.cancelled { " (cancelled)" } else if report.short { " (the device ended early)" } else { "" }
    ));
    let limit = page_limit(g, None, 50);
    let mut ranges = report.unreadable.clone();
    let page = take_page(g, &mut ranges, limit, Some(report.unreadable.len() as u64));
    for r in &ranges {
        out::emitln(&format!("{}\t{}", r.offset, fmt::size(r.len, compact)));
    }
    if page.more {
        out::emitln(&format!("more ranges: --offset {}", g.offset + ranges.len()));
    }
    Ok(())
}

// ---- changes -----------------------------------------------------------------------------

fn fs_kind(f: FsArg) -> FsKind {
    match f {
        FsArg::Ntfs => FsKind::Ntfs,
        FsArg::Refs => FsKind::Refs,
        FsArg::Exfat => FsKind::Exfat,
        FsArg::Fat32 => FsKind::Fat32,
        FsArg::Ext4 => FsKind::Ext4,
        FsArg::Xfs => FsKind::Xfs,
        FsArg::Btrfs => FsKind::Btrfs,
        FsArg::Apfs => FsKind::Apfs,
        FsArg::HfsPlus => FsKind::HfsPlus,
    }
}

fn raid_kind(k: Option<RaidKindArg>) -> RaidKind {
    match k {
        Some(RaidKindArg::StorageSpaces) => RaidKind::StorageSpaces,
        Some(RaidKindArg::Mdadm) => RaidKind::Mdadm,
        Some(RaidKindArg::AppleRaid) => RaidKind::AppleRaid,
        Some(RaidKindArg::Lvm) => RaidKind::Lvm,
        Some(RaidKindArg::Btrfs) => RaidKind::Btrfs,
        Some(RaidKindArg::Zfs) => RaidKind::Zfs,
        None if cfg!(windows) => RaidKind::StorageSpaces,
        None if cfg!(target_os = "macos") => RaidKind::AppleRaid,
        None => RaidKind::Mdadm,
    }
}

fn raid_level(l: RaidLevelArg) -> RaidLevel {
    match l {
        RaidLevelArg::Raid0 => RaidLevel::Raid0,
        RaidLevelArg::Raid1 => RaidLevel::Raid1,
        RaidLevelArg::Raid5 => RaidLevel::Raid5,
        RaidLevelArg::Raid6 => RaidLevel::Raid6,
        RaidLevelArg::Raid10 => RaidLevel::Raid10,
        RaidLevelArg::Linear => RaidLevel::Linear,
        RaidLevelArg::Simple => RaidLevel::Simple,
        RaidLevelArg::Mirror => RaidLevel::Mirror,
        RaidLevelArg::Parity => RaidLevel::Parity,
        RaidLevelArg::DualParity => RaidLevel::DualParity,
    }
}

fn style(s: StyleArg) -> PartitionStyle {
    match s {
        StyleArg::Gpt => PartitionStyle::Gpt,
        StyleArg::Mbr => PartitionStyle::Mbr,
    }
}

/// A volume id from an id, drive letter, mount point or unique label.
fn resolve_volume(lay: &Layout, arg: &str) -> CliResult<String> {
    let arg = arg.trim();
    if lay.volume(arg).is_some() {
        return Ok(arg.to_string());
    }
    let trimmed = arg.trim_end_matches(['/', '\\']);
    let letter = match trimmed.as_bytes() {
        [l] if l.is_ascii_alphabetic() => Some(*l as char),
        [l, b':'] if l.is_ascii_alphabetic() => Some(*l as char),
        _ => None,
    };
    for v in &lay.volumes {
        let by_letter = letter.is_some_and(|c| v.drive_letter.is_some_and(|d| d.eq_ignore_ascii_case(&c)));
        let by_mount = v.mount_points.iter().any(|m| m.trim_end_matches(['/', '\\']).eq_ignore_ascii_case(trimmed));
        if by_letter || by_mount {
            return Ok(v.id.clone());
        }
    }
    let by_label: Vec<&dirscape_disk::Volume> =
        lay.volumes.iter().filter(|v| !v.label.is_empty() && v.label.eq_ignore_ascii_case(arg)).collect();
    match by_label.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => Err(CliError::Usage(format!("no volume matches '{arg}'; use an id, drive letter, mount point or label"))),
        _ => Err(CliError::Usage(format!("more than one volume is labeled '{arg}'; use its id"))),
    }
}

fn parse_letter(s: &str) -> CliResult<char> {
    let t = s.trim().trim_end_matches([':', '\\', '/']);
    let mut chars = t.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => Ok(c.to_ascii_uppercase()),
        _ => Err(CliError::Usage(format!("'{s}' is not a drive letter"))),
    }
}

fn data_dir() -> CliResult<PathBuf> {
    let dirs = dirscape_sys::dirs::DataDirs::discover()?;
    let _ = std::fs::create_dir_all(&dirs.user_data);
    Ok(dirs.user_data)
}

fn change_cmd(g: &Global, cmd: DiskCmd) -> CliResult<()> {
    let confirm = match &cmd {
        DiskCmd::Partition(PartitionCmd::Create(a)) => &a.confirm,
        DiskCmd::Partition(PartitionCmd::Delete(a)) => &a.confirm,
        DiskCmd::Partition(PartitionCmd::Resize(a)) => &a.confirm,
        DiskCmd::Format(a) => &a.confirm,
        DiskCmd::Label(a) => &a.confirm,
        DiskCmd::Mount(a) => &a.confirm,
        DiskCmd::Unmount(a) => &a.confirm,
        DiskCmd::Letter(a) => &a.confirm,
        DiskCmd::Convert(a) => &a.confirm,
        DiskCmd::RaidCreate(a) => &a.confirm,
        DiskCmd::RaidAdd(a) => &a.confirm,
        DiskCmd::RaidReplace(a) => &a.confirm,
        DiskCmd::RaidScrub(a) => &a.confirm,
        DiskCmd::Health(_) | DiskCmd::Bench(_) | DiskCmd::Scan(_) => unreachable!("read commands are handled before"),
    };
    if g.agent && confirm.confirm.is_some() {
        return Err(CliError::Refused(
            "disk changes never run with --agent: show the plan to the person and have them run the command in a terminal".into(),
        ));
    }
    let data = data_dir()?;
    let mgr = system::manager(&data, data.join("actions").join("disk-actions.jsonl")).map_err(disk_error)?;
    let lay = mgr.inventory().layout().map_err(disk_error)?;
    let plan = build_plan(&mgr, &lay, &cmd)?;
    present(g, &mgr, plan, confirm)
}

fn build_plan(mgr: &DiskManager, lay: &Layout, cmd: &DiskCmd) -> CliResult<Plan> {
    let size = |s: &str| fmt::parse_size(s).map_err(CliError::Usage);
    let op = match cmd {
        DiskCmd::Partition(PartitionCmd::Create(a)) => Operation::CreatePartition {
            disk: a.disk.clone(),
            size_bytes: a.size.as_deref().map(size).transpose()?,
            fs: a.fs.map(fs_kind),
            label: a.label.clone(),
        },
        DiskCmd::Partition(PartitionCmd::Delete(a)) => Operation::DeletePartition { partition: a.partition.clone() },
        DiskCmd::Partition(PartitionCmd::Resize(a)) => {
            Operation::ResizePartition { partition: a.partition.clone(), new_size_bytes: size(&a.size)? }
        }
        DiskCmd::Format(a) => {
            let target = match resolve_volume(lay, &a.target) {
                Ok(id) => dirscape_disk::plan::FormatTarget::Volume(id),
                Err(_) if lay.find_partition(&a.target).is_some() => {
                    dirscape_disk::plan::FormatTarget::Partition(a.target.clone())
                }
                Err(e) => return Err(e),
            };
            Operation::Format { target, fs: fs_kind(a.fs), label: a.label.clone(), quick: !a.full }
        }
        DiskCmd::Label(a) => Operation::SetLabel { volume: resolve_volume(lay, &a.volume)?, label: a.label.clone() },
        DiskCmd::Mount(a) => {
            Operation::Mount { volume: resolve_volume(lay, &a.volume)?, mount_point: a.mount_point.clone() }
        }
        DiskCmd::Unmount(a) => Operation::Unmount { volume: resolve_volume(lay, &a.volume)? },
        DiskCmd::Letter(a) => {
            Operation::AssignDriveLetter { volume: resolve_volume(lay, &a.volume)?, letter: parse_letter(&a.letter)? }
        }
        DiskCmd::Convert(a) => Operation::ConvertPartitionStyle { disk: a.disk.clone(), to: style(a.to) },
        DiskCmd::RaidCreate(a) => Operation::RaidCreate {
            kind: raid_kind(a.kind),
            level: raid_level(a.level),
            name: a.name.clone(),
            members: a.members.clone(),
        },
        DiskCmd::RaidAdd(a) => Operation::RaidAddMember { set: a.set.clone(), disk: a.disk.clone() },
        DiskCmd::RaidReplace(a) => Operation::RaidReplaceMember {
            set: a.set.clone(),
            old_member: a.old_member.clone(),
            new_disk: a.new_disk.clone(),
        },
        DiskCmd::RaidScrub(a) => Operation::RaidScrub { set: a.set.clone() },
        DiskCmd::Health(_) | DiskCmd::Bench(_) | DiskCmd::Scan(_) => unreachable!("read commands are handled before"),
    };
    mgr.plan(op).map_err(disk_error)
}

/// The command as the user typed it, so the next step is a paste away. `--confirm` is added by
/// the person, after reading the plan.
fn typed_command() -> String {
    let mut parts = vec!["ds".to_string()];
    for a in std::env::args().skip(1) {
        if a == "--agent" || a == "--compact" {
            continue;
        }
        parts.push(if a.is_empty() || a.contains([' ', '"', '\'']) { format!("\"{}\"", a.replace('"', "\\\"")) } else { a });
    }
    parts.join(" ")
}

fn present(g: &Global, mgr: &DiskManager, plan: Plan, confirm: &ConfirmArgs) -> CliResult<()> {
    let command = typed_command();
    let hint = plan.confirmation_hint();
    let Some(text) = &confirm.confirm else {
        if g.json {
            out::json(&DiskActionOutput { plan, command, confirm_hint: hint, executed: false, report: None });
        } else {
            out::emit(&plan.to_string());
            out::emitln(&format!(
                "\nNothing was changed. To run this plan, repeat the command with --confirm and {hint}:\n  {command} --confirm <text>"
            ));
        }
        return Ok(());
    };
    if !g.json {
        out::emit(&plan.to_string());
    }
    let confirmation = Confirmation::new(text.clone());
    if !g.quiet && !g.json && plan.confirmation_matches(&confirmation) {
        eprintln!("Confirmation accepted. Running the final safety checks; if they pass, the system will ask for administrator rights for this one change.");
    }
    let report = mgr.execute(&plan, &confirmation).map_err(disk_error)?;
    if g.json {
        out::json(&DiskActionOutput { plan, command, confirm_hint: hint, executed: true, report: Some(report) });
    } else {
        out::emitln(&format!(
            "done: {} ({} command{}, result checked against a fresh disk list)",
            plan.summary(),
            report.results.len(),
            if report.results.len() == 1 { "" } else { "s" }
        ));
        out::emitln(&format!("action log: {}", mgr.action_log().path().display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirscape_disk::{FsKind, Volume};

    fn vol(id: &str, letter: Option<char>, mounts: &[&str], label: &str) -> Volume {
        Volume {
            id: id.into(),
            device_path: None,
            fs: Some(FsKind::Ntfs),
            label: label.into(),
            mount_points: mounts.iter().map(|s| s.to_string()).collect(),
            drive_letter: letter,
            size_bytes: 100,
            free_bytes: Some(50),
            in_use: false,
            backing_disks: vec!["1".into()],
        }
    }

    fn lay() -> Layout {
        Layout {
            volumes: vec![
                vol("v1", Some('D'), &["D:\\"], "Data"),
                vol("v2", None, &["/mnt/usb"], "Backup"),
                vol("v3", None, &[], "Backup"),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn volumes_resolve_by_id_letter_mount_and_unique_label() {
        let l = lay();
        assert_eq!(resolve_volume(&l, "v2").unwrap(), "v2");
        assert_eq!(resolve_volume(&l, "d:").unwrap(), "v1");
        assert_eq!(resolve_volume(&l, "D").unwrap(), "v1");
        assert_eq!(resolve_volume(&l, "/mnt/usb/").unwrap(), "v2");
        assert_eq!(resolve_volume(&l, "data").unwrap(), "v1");
        assert!(resolve_volume(&l, "Backup").is_err(), "two volumes share the label");
        assert!(resolve_volume(&l, "nothing").is_err());
    }

    #[test]
    fn letters() {
        assert_eq!(parse_letter("e").unwrap(), 'E');
        assert_eq!(parse_letter("E:").unwrap(), 'E');
        assert!(parse_letter("EE").is_err());
        assert!(parse_letter("1").is_err());
    }

    /// Split a hint the way a shell would (double quotes only).
    fn split(cmd: &str) -> Vec<String> {
        let (mut out, mut cur, mut q, mut any) = (Vec::new(), String::new(), false, false);
        for c in cmd.chars() {
            match c {
                '"' => {
                    q = !q;
                    any = true;
                }
                ' ' if !q => {
                    if any || !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                    any = false;
                }
                c => cur.push(c),
            }
        }
        if any || !cur.is_empty() {
            out.push(cur);
        }
        out
    }

    /// Every command the UI shows must be a real `ds` command, and its volume must resolve to the
    /// volume it was written for. Checked against the CLI's own parser.
    #[test]
    fn every_ui_hint_parses_and_names_its_volume() {
        use clap::Parser;
        use dirscape_disk::{Disk, hints};
        let disk = Disk {
            id: "1".into(),
            device_path: "/dev/1".into(),
            model: "M".into(),
            serial: "SER12345".into(),
            firmware: None,
            bus: dirscape_disk::Bus::Usb,
            media: dirscape_disk::MediaKind::Ssd,
            size_bytes: 1 << 40,
            logical_sector_size: 512,
            physical_sector_size: 4096,
            partition_style: dirscape_disk::PartitionStyle::Gpt,
            is_system: false,
            is_boot: false,
            removable: true,
            partitions: vec![],
            stable_id: None,
            content: Default::default(),
        };
        let mut l = lay();
        l.disks = vec![disk];
        let mut n = 0;
        for h in hints::disk_hints(&l, &l.disks[0]) {
            let line = h.command.replace("<label>", "x").replace("<size>", "10gb").replace("<fs>", "ntfs");
            let args = split(&line);
            let cli = crate::cli::Cli::try_parse_from(args.iter().map(String::as_str))
                .unwrap_or_else(|e| panic!("{line}: {e}"));
            let crate::cli::Command::Disk(a) = cli.command else { panic!("{line} is not a disk command") };
            if let Some(crate::cli::DiskCmd::Label(x)) = a.op {
                assert!(resolve_volume(&l, &x.volume).is_ok(), "{line}");
            }
            n += 1;
        }
        assert!(n >= 6, "{n} hints");
    }

    #[test]
    fn disk_errors_map_to_exit_codes() {
        let refused = disk_error(DiskError::Refused(dirscape_disk::Refusal::SystemDisk { disk: "0".into() }));
        assert_eq!(refused.exit_code(), 5);
        assert_eq!(disk_error(DiskError::Unsupported("x".into())).exit_code(), 6);
        assert_eq!(disk_error(DiskError::NotFound("x".into())).exit_code(), 2);
    }
}
