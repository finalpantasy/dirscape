//! RAID and pool status: md (`/proc/mdstat`), LVM (`vgs`/`pvs` JSON), btrfs, ZFS.
//!
//! The parsers are pure functions over text so they are tested on fixtures. Collection runs the
//! read-only tools through a [`CommandRunner`]; a tool that is missing or fails just contributes
//! nothing.

use std::collections::HashMap;

use serde_json::Value;

use crate::model::{MemberState, RaidKind, RaidLevel, RaidMember, RaidSet};
use crate::runner::{CommandRunner, CommandSpec};

// ---------------------------------------------------------------------------------------------
// md
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct MdMemberLine {
    pub name: String,
    /// The number in brackets in `/proc/mdstat`: the device's descriptor number, which can exceed
    /// the array size after a replacement.
    pub role: usize,
    /// The real array slot from sysfs (`md/dev-NAME/slot`): `Some(None)` is "none" (a spare),
    /// `None` when sysfs was not read.
    pub slot: Option<Option<usize>>,
    pub faulty: bool,
    pub spare: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct MdArray {
    pub name: String,
    pub active: bool,
    pub level: Option<String>,
    pub members: Vec<MdMemberLine>,
    pub blocks_kib: u64,
    /// `[n/m]`: configured devices / working devices.
    pub total: Option<usize>,
    pub up: Option<usize>,
    /// `[UU_]`
    pub status: String,
    /// `resync`, `recovery`, `check`, `repair`, `reshape` and its percentage.
    pub action: Option<(String, f32)>,
}

pub fn parse_mdstat(text: &str) -> Vec<MdArray> {
    let mut out: Vec<MdArray> = Vec::new();
    for line in text.lines() {
        if let Some((name, rest)) = line.split_once(" : ")
            && name.starts_with("md")
            && !name.contains(' ')
        {
            let mut a = MdArray {
                name: name.to_string(),
                ..Default::default()
            };
            let mut toks = rest.split_whitespace().peekable();
            a.active = toks.next() == Some("active");
            // Optional "(auto-read-only)" / "(read-only)" then the level.
            while let Some(t) = toks.peek() {
                if t.starts_with('(') {
                    toks.next();
                } else {
                    break;
                }
            }
            if let Some(t) = toks.peek()
                && !t.contains('[')
            {
                a.level = Some(t.to_string());
                toks.next();
            }
            for t in toks {
                if let Some(m) = parse_member_token(t) {
                    a.members.push(m);
                }
            }
            out.push(a);
            continue;
        }
        let Some(a) = out.last_mut() else { continue };
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.contains(" blocks") {
            if let Some(n) = t.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()) {
                a.blocks_kib = n;
            }
            for w in t.split_whitespace() {
                if let Some(inner) = w.strip_prefix('[').and_then(|w| w.strip_suffix(']')) {
                    if let Some((n, m)) = inner.split_once('/') {
                        a.total = n.parse().ok();
                        a.up = m.parse().ok();
                    } else if inner.chars().all(|c| matches!(c, 'U' | '_')) && !inner.is_empty() {
                        a.status = inner.to_string();
                    }
                }
            }
        } else if let Some((kind, pct)) = parse_progress(t) {
            a.action = Some((kind, pct));
        }
    }
    out
}

fn parse_member_token(t: &str) -> Option<MdMemberLine> {
    let open = t.find('[')?;
    let close = t[open..].find(']')? + open;
    let role: usize = t[open + 1..close].parse().ok()?;
    let flags = &t[close + 1..];
    Some(MdMemberLine {
        name: t[..open].to_string(),
        role,
        slot: None,
        faulty: flags.contains("(F)"),
        spare: flags.contains("(S)"),
    })
}

fn parse_progress(t: &str) -> Option<(String, f32)> {
    for kind in ["resync", "recovery", "check", "repair", "reshape"] {
        if let Some(pos) = t.find(&format!("{kind} = ")) {
            let after = &t[pos + kind.len() + 3..];
            let pct = after.split('%').next()?.trim().parse::<f32>().ok()?;
            return Some((kind.to_string(), pct));
        }
    }
    None
}

pub fn md_level(s: Option<&str>) -> RaidLevel {
    match s {
        Some("raid0") => RaidLevel::Raid0,
        Some("raid1") => RaidLevel::Raid1,
        Some("raid4") => RaidLevel::Raid4,
        Some("raid5") => RaidLevel::Raid5,
        Some("raid6") => RaidLevel::Raid6,
        Some("raid10") => RaidLevel::Raid10,
        Some("linear") => RaidLevel::Linear,
        Some(o) => RaidLevel::Other(o.to_string()),
        None => RaidLevel::Other("unknown".into()),
    }
}

/// What block-layer facts the converters need.
pub trait BlockLookup {
    fn disk_of(&self, device_name: &str) -> Option<String>;
    fn size_of(&self, device_name: &str) -> Option<u64>;
}

/// Fill each member's real slot from `<sys>/block/<md>/md/dev-<member>/slot`. mdstat's bracket
/// number is a descriptor number: after a replacement the new disk is `[2]` in a two-disk
/// mirror while it sits in slot 1, which is the position `[UU]` refers to.
pub fn apply_md_sysfs(arrays: &mut [MdArray], sys: &std::path::Path) {
    for a in arrays {
        for m in &mut a.members {
            let file = sys.join("block").join(&a.name).join("md").join(format!("dev-{}", m.name)).join("slot");
            if let Ok(text) = std::fs::read_to_string(file) {
                let t = text.trim();
                m.slot = if t == "none" { Some(None) } else { t.parse().ok().map(Some) };
            }
        }
    }
}

pub fn md_to_sets(arrays: &[MdArray], aliases: &HashMap<String, String>, b: &dyn BlockLookup) -> Vec<RaidSet> {
    arrays
        .iter()
        .map(|a| {
            let recovering = a
                .action
                .as_ref()
                .is_some_and(|(k, _)| matches!(k.as_str(), "recovery" | "resync" | "reshape"));
            // Position in the array: the sysfs slot when known, else the mdstat number.
            // `None` is a device holding no slot (a spare).
            let position = |m: &MdMemberLine| match m.slot {
                Some(slot) => slot,
                None => Some(m.role),
            };
            let mut ordered: Vec<&MdMemberLine> = a.members.iter().collect();
            ordered.sort_by_key(|m| position(m).unwrap_or(usize::MAX));
            let members = ordered
                .into_iter()
                .map(|m| {
                    let pos = position(m);
                    let beyond = pos.is_some_and(|p| a.total.is_some_and(|t| p >= t));
                    let state = if m.faulty {
                        MemberState::Faulty
                    } else if m.spare || pos.is_none() {
                        MemberState::Spare
                    } else if beyond {
                        // Only a device number past the array size (no sysfs): a replaced disk.
                        if recovering { MemberState::Rebuilding } else { MemberState::Active }
                    } else if pos.is_some_and(|p| a.status.as_bytes().get(p) == Some(&b'_')) {
                        if recovering {
                            MemberState::Rebuilding
                        } else {
                            MemberState::Missing
                        }
                    } else {
                        MemberState::Active
                    };
                    RaidMember {
                        disk_id: b.disk_of(&m.name),
                        device: format!("/dev/{}", m.name),
                        state,
                        size_bytes: b.size_of(&m.name),
                    }
                })
                .collect();
            let degraded = a.up.zip(a.total).is_some_and(|(u, t)| u < t)
                || a.members.iter().any(|m| m.faulty)
                || a.status.contains('_');
            let (mut rebuild, mut scrub) = (None, None);
            if let Some((k, p)) = &a.action {
                match k.as_str() {
                    "check" | "repair" => scrub = Some(*p),
                    _ => rebuild = Some(*p),
                }
            }
            RaidSet {
                id: a.name.clone(),
                name: aliases.get(&a.name).cloned().unwrap_or_else(|| a.name.clone()),
                kind: RaidKind::Mdadm,
                level: md_level(a.level.as_deref()),
                size_bytes: a.blocks_kib.saturating_mul(1024),
                members,
                degraded,
                rebuild_progress: rebuild,
                scrub_progress: scrub,
                volume_ids: vec![a.name.clone()],
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// LVM
// ---------------------------------------------------------------------------------------------

pub const VGS_ARGS: [&str; 8] = [
    "--reportformat",
    "json",
    "--units",
    "b",
    "--nosuffix",
    "-o",
    "vg_name,vg_size,vg_free,pv_count",
    "--noheadings",
];
pub const PVS_ARGS: [&str; 8] = [
    "--reportformat",
    "json",
    "--units",
    "b",
    "--nosuffix",
    "-o",
    "pv_name,vg_name,pv_size,pv_attr",
    "--noheadings",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Vg {
    pub name: String,
    pub size: u64,
    pub free: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pv {
    pub device: String,
    pub vg: String,
    pub size: u64,
    pub missing: bool,
}

fn lvm_rows(json: &str, key: &str) -> Vec<Value> {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return vec![];
    };
    v["report"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|r| r[key].as_array().cloned().unwrap_or_default())
        .collect()
}

fn num(v: &Value) -> u64 {
    match v {
        Value::String(s) => s.split('.').next().unwrap_or("0").parse().unwrap_or(0),
        Value::Number(n) => n.as_u64().unwrap_or(0),
        _ => 0,
    }
}

pub fn parse_vgs(json: &str) -> Vec<Vg> {
    lvm_rows(json, "vg")
        .iter()
        .filter_map(|r| {
            Some(Vg {
                name: r["vg_name"].as_str()?.to_string(),
                size: num(&r["vg_size"]),
                free: num(&r["vg_free"]),
            })
        })
        .collect()
}

pub fn parse_pvs(json: &str) -> Vec<Pv> {
    lvm_rows(json, "pv")
        .iter()
        .filter_map(|r| {
            Some(Pv {
                device: r["pv_name"].as_str()?.to_string(),
                vg: r["vg_name"].as_str().unwrap_or("").to_string(),
                size: num(&r["pv_size"]),
                missing: r["pv_attr"].as_str().is_some_and(|a| a.as_bytes().get(2) == Some(&b'm')),
            })
        })
        .collect()
}

pub fn lvm_to_sets(vgs: &[Vg], pvs: &[Pv], b: &dyn BlockLookup, volumes: &[(String, String)]) -> Vec<RaidSet> {
    vgs.iter()
        .map(|vg| {
            let members: Vec<RaidMember> = pvs
                .iter()
                .filter(|p| p.vg == vg.name)
                .map(|p| {
                    let name = p.device.rsplit('/').next().unwrap_or(&p.device).to_string();
                    RaidMember {
                        disk_id: b.disk_of(&name),
                        device: p.device.clone(),
                        state: if p.missing { MemberState::Missing } else { MemberState::Active },
                        size_bytes: Some(p.size),
                    }
                })
                .collect();
            let degraded = members.iter().any(|m| m.state != MemberState::Active);
            // dm names double every dash inside the VG name: "my-vg" -> "my--vg-lv".
            let prefix = format!("{}-", vg.name.replace('-', "--"));
            RaidSet {
                id: format!("lvm:{}", vg.name),
                name: vg.name.clone(),
                kind: RaidKind::Lvm,
                level: RaidLevel::Pool,
                size_bytes: vg.size,
                members,
                degraded,
                rebuild_progress: None,
                scrub_progress: None,
                volume_ids: volumes
                    .iter()
                    .filter(|(dm_name, _)| dm_name.starts_with(&prefix))
                    .map(|(_, id)| id.clone())
                    .collect(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// btrfs
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
pub struct BtrfsFs {
    pub label: String,
    pub uuid: String,
    pub devices: Vec<(String, u64)>,
    pub missing: bool,
}

pub fn parse_btrfs_show(text: &str) -> Vec<BtrfsFs> {
    let mut out: Vec<BtrfsFs> = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Label:") {
            let (label, uuid) = rest.split_once("uuid:").unwrap_or((rest, ""));
            let label = label.trim().trim_matches('\'');
            out.push(BtrfsFs {
                label: if label == "none" { String::new() } else { label.to_string() },
                uuid: uuid.trim().to_string(),
                ..Default::default()
            });
        } else if t.starts_with("devid") {
            let Some(fs) = out.last_mut() else { continue };
            let w: Vec<&str> = t.split_whitespace().collect();
            let size = w
                .iter()
                .position(|x| *x == "size")
                .and_then(|i| w.get(i + 1))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let path = w
                .iter()
                .position(|x| *x == "path")
                .map(|i| w[i + 1..].join(" "))
                .unwrap_or_default();
            if path.contains("missing") {
                fs.missing = true;
            }
            fs.devices.push((path, size));
        } else if t.contains("devices missing")
            && let Some(fs) = out.last_mut()
        {
            fs.missing = true;
        }
    }
    out
}

pub fn btrfs_to_sets(list: &[BtrfsFs], b: &dyn BlockLookup) -> Vec<RaidSet> {
    list.iter()
        .filter(|f| f.devices.len() > 1)
        .map(|f| RaidSet {
            id: format!("btrfs:{}", f.uuid),
            name: if f.label.is_empty() { f.uuid.clone() } else { f.label.clone() },
            kind: RaidKind::Btrfs,
            level: RaidLevel::Pool,
            size_bytes: f.devices.iter().map(|d| d.1).sum(),
            members: f
                .devices
                .iter()
                .map(|(p, s)| {
                    let name = p.rsplit('/').next().unwrap_or(p).to_string();
                    RaidMember {
                        disk_id: b.disk_of(&name),
                        device: p.clone(),
                        state: if p.contains("missing") { MemberState::Missing } else { MemberState::Active },
                        size_bytes: Some(*s),
                    }
                })
                .collect(),
            degraded: f.missing,
            rebuild_progress: None,
            scrub_progress: None,
            volume_ids: vec![],
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// ZFS
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ZPool {
    pub name: String,
    pub size: u64,
    pub health: String,
    pub level: Option<RaidLevel>,
    pub devices: Vec<(String, String)>,
    pub scrub_pct: Option<f32>,
    pub resilver_pct: Option<f32>,
}

pub fn parse_zpool_list(text: &str) -> Vec<ZPool> {
    text.lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split('\t').collect();
            let w = if w.len() >= 3 { w } else { l.split_whitespace().collect() };
            if w.len() < 3 {
                return None;
            }
            Some(ZPool {
                name: w[0].to_string(),
                size: w[1].parse().ok()?,
                health: w[2].to_string(),
                ..Default::default()
            })
        })
        .collect()
}

/// Fill devices, level and scan progress from `zpool status -P <pool>` output.
pub fn parse_zpool_status(pool: &mut ZPool, text: &str) {
    let mut in_config = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("NAME") && t.contains("STATE") {
            in_config = true;
            continue;
        }
        if t.starts_with("errors:") {
            in_config = false;
        }
        if let Some(pos) = t.find("% done") {
            let before = &t[..pos];
            let pct = before
                .split_whitespace()
                .last()
                .and_then(|n| n.parse::<f32>().ok());
            if text.contains("resilver in progress") {
                pool.resilver_pct = pct;
            } else {
                pool.scrub_pct = pct;
            }
        }
        if !in_config {
            continue;
        }
        let w: Vec<&str> = t.split_whitespace().collect();
        if w.len() < 2 {
            continue;
        }
        if w[0].starts_with("mirror") {
            pool.level = Some(RaidLevel::Raid1);
        } else if w[0].starts_with("raidz1") {
            pool.level = Some(RaidLevel::Raid5);
        } else if w[0].starts_with("raidz2") {
            pool.level = Some(RaidLevel::Raid6);
        } else if w[0].starts_with('/') {
            pool.devices.push((w[0].to_string(), w[1].to_string()));
        }
    }
    if pool.level.is_none() {
        pool.level = Some(RaidLevel::Raid0);
    }
}

pub fn zpool_to_sets(pools: &[ZPool], b: &dyn BlockLookup) -> Vec<RaidSet> {
    pools
        .iter()
        .map(|p| RaidSet {
            id: format!("zfs:{}", p.name),
            name: p.name.clone(),
            kind: RaidKind::Zfs,
            level: p.level.clone().unwrap_or(RaidLevel::Pool),
            size_bytes: p.size,
            members: p
                .devices
                .iter()
                .map(|(d, st)| {
                    let name = d.rsplit('/').next().unwrap_or(d).to_string();
                    RaidMember {
                        disk_id: b.disk_of(&name),
                        device: d.clone(),
                        state: match st.as_str() {
                            "ONLINE" => MemberState::Active,
                            "OFFLINE" | "REMOVED" => MemberState::Removed,
                            "UNAVAIL" => MemberState::Missing,
                            "DEGRADED" | "FAULTED" => MemberState::Faulty,
                            _ => MemberState::Unknown,
                        },
                        size_bytes: None,
                    }
                })
                .collect(),
            degraded: p.health != "ONLINE",
            rebuild_progress: p.resilver_pct,
            scrub_progress: p.scrub_pct,
            volume_ids: vec![],
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Collection
// ---------------------------------------------------------------------------------------------

fn run_ok(runner: &dyn CommandRunner, program: &str, args: &[&str]) -> Option<String> {
    let out = runner.run(&CommandSpec::new(program, args.iter().copied())).ok()?;
    out.success().then_some(out.stdout)
}

/// Run the optional tools and convert whatever they report.
pub(crate) fn collect_pools(
    runner: &dyn CommandRunner,
    b: &dyn BlockLookup,
    dm_volumes: &[(String, String)],
) -> Vec<RaidSet> {
    let mut sets = Vec::new();
    if let Some(vgs) = run_ok(runner, "vgs", &VGS_ARGS) {
        let pvs = run_ok(runner, "pvs", &PVS_ARGS).unwrap_or_default();
        sets.extend(lvm_to_sets(&parse_vgs(&vgs), &parse_pvs(&pvs), b, dm_volumes));
    }
    if let Some(show) = run_ok(runner, "btrfs", &["filesystem", "show", "--raw"]) {
        sets.extend(btrfs_to_sets(&parse_btrfs_show(&show), b));
    }
    if let Some(list) = run_ok(runner, "zpool", &["list", "-H", "-p", "-o", "name,size,health"]) {
        let mut pools = parse_zpool_list(&list);
        for p in &mut pools {
            if let Some(st) = run_ok(runner, "zpool", &["status", "-P", &p.name]) {
                parse_zpool_status(p, &st);
            }
        }
        sets.extend(zpool_to_sets(&pools, b));
    }
    sets
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lookup;
    impl BlockLookup for Lookup {
        fn disk_of(&self, n: &str) -> Option<String> {
            Some(n.trim_end_matches(|c: char| c.is_ascii_digit()).to_string())
        }
        fn size_of(&self, _: &str) -> Option<u64> {
            Some(1 << 28)
        }
    }

    const MDSTAT: &str = "\
Personalities : [raid1] [raid0] [raid6] [raid5] [raid4] [raid10]
md1 : active raid1 sdc1[2] sdb1[0] sdd1[3](S)
      976630464 blocks super 1.2 [2/1] [U_]
      [>....................]  recovery =  2.5% (24415616/976630464) finish=119.2min speed=133046K/sec
      bitmap: 1/8 pages [4KB], 65536KB chunk

md0 : active raid1 loop3[1](F) loop2[0]
      253952 blocks super 1.2 [2/1] [U_]

md2 : active raid0 sde[1] sdf[0]
      2000000 blocks super 1.2 512k chunks

md3 : active raid5 sdg1[0] sdh1[1] sdi1[3]
      3906762752 blocks super 1.2 level 5, 512k chunk, algorithm 2 [3/3] [UUU]
      [=>...................]  check =  8.0% (156470592/1953381376) finish=300.0min speed=99999K/sec

unused devices: <none>
";

    #[test]
    fn mdstat_parse() {
        let a = parse_mdstat(MDSTAT);
        assert_eq!(a.len(), 4);
        assert_eq!(a[0].name, "md1");
        assert_eq!(a[0].level.as_deref(), Some("raid1"));
        assert_eq!(a[0].members.len(), 3);
        assert!(a[0].members[2].spare);
        assert_eq!((a[0].total, a[0].up), (Some(2), Some(1)));
        assert_eq!(a[0].status, "U_");
        assert_eq!(a[0].action, Some(("recovery".into(), 2.5)));
        assert!(a[1].members[0].faulty);
        assert_eq!(a[1].blocks_kib, 253952);
        assert_eq!(a[2].level.as_deref(), Some("raid0"));
        assert_eq!(a[2].total, None);
        assert_eq!(a[3].action, Some(("check".into(), 8.0)));
    }

    #[test]
    fn md_replaced_member_keeps_a_high_descriptor_number() {
        // A two-disk mirror after a replacement: the new disk is [2] but sits in slot 1.
        let text = "Personalities : [raid1]\nmd127 : active raid1 loop2[2] loop0[0]\n      261120 blocks super 1.2 [2/2] [UU]\n\nunused devices: <none>\n";
        let mut arrays = parse_mdstat(text);
        let sets = md_to_sets(&arrays, &HashMap::new(), &Lookup);
        assert_eq!(sets[0].members.iter().filter(|m| m.state == MemberState::Active).count(), 2);
        assert!(!sets[0].degraded);
        // With sysfs the slots are exact, and a device with no slot is a spare.
        arrays[0].members[0].slot = Some(Some(1));
        arrays[0].members[1].slot = Some(Some(0));
        let sets = md_to_sets(&arrays, &HashMap::new(), &Lookup);
        assert_eq!(sets[0].members[0].device, "/dev/loop0");
        assert!(sets[0].members.iter().all(|m| m.state == MemberState::Active));
        arrays[0].members[0].slot = Some(None);
        let sets = md_to_sets(&arrays, &HashMap::new(), &Lookup);
        assert_eq!(sets[0].members.last().unwrap().state, MemberState::Spare);
    }

    #[test]
    fn mdstat_to_sets() {
        let arrays = parse_mdstat(MDSTAT);
        let mut aliases = HashMap::new();
        aliases.insert("md0".to_string(), "data".to_string());
        let sets = md_to_sets(&arrays, &aliases, &Lookup);
        let md1 = &sets[0];
        assert!(md1.degraded);
        assert_eq!(md1.level, RaidLevel::Raid1);
        assert_eq!(md1.members[0].state, MemberState::Active);
        assert_eq!(md1.members[1].state, MemberState::Rebuilding);
        assert_eq!(md1.members[2].state, MemberState::Spare);
        assert_eq!(md1.rebuild_progress, Some(2.5));
        assert_eq!(md1.size_bytes, 976630464 * 1024);
        let md0 = &sets[1];
        assert_eq!(md0.name, "data");
        assert_eq!(md0.members[1].state, MemberState::Faulty);
        assert_eq!(md0.members[0].state, MemberState::Active);
        assert!(md0.needs_attention());
        assert!(!sets[2].degraded);
        assert_eq!(sets[3].scrub_progress, Some(8.0));
        assert!(!sets[3].degraded);
    }

    #[test]
    fn lvm_json() {
        let vgs = r#"{"report":[{"vg":[{"vg_name":"my-vg","vg_size":"2147483648","vg_free":"1073741824","pv_count":"2"}]}]}"#;
        let pvs = r#"{"report":[{"pv":[
            {"pv_name":"/dev/loop2","vg_name":"my-vg","pv_size":"1073741824","pv_attr":"a--"},
            {"pv_name":"[unknown]","vg_name":"my-vg","pv_size":"1073741824","pv_attr":"a-m"}]}]}"#;
        let v = parse_vgs(vgs);
        let p = parse_pvs(pvs);
        assert_eq!(v[0].size, 2147483648);
        assert!(p[1].missing && !p[0].missing);
        let sets = lvm_to_sets(&v, &p, &Lookup, &[("my--vg-root".into(), "my--vg-root".into()), ("other-x".into(), "other-x".into())]);
        assert_eq!(sets[0].kind, RaidKind::Lvm);
        assert!(sets[0].degraded);
        assert_eq!(sets[0].volume_ids, vec!["my--vg-root".to_string()]);
        assert_eq!(parse_vgs("not json").len(), 0);
    }

    #[test]
    fn btrfs_show() {
        let t = "\
Label: 'data'  uuid: 11111111-2222-3333-4444-555555555555
\tTotal devices 2 FS bytes used 1048576
\tdevid    1 size 1073741824 used 218103808 path /dev/loop2
\tdevid    2 size 1073741824 used 218103808 path /dev/loop3

Label: none  uuid: aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee
\tTotal devices 1 FS bytes used 3
\tdevid    1 size 100 used 1 path /dev/sda3
";
        let f = parse_btrfs_show(t);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].label, "data");
        assert_eq!(f[0].devices[1], ("/dev/loop3".to_string(), 1073741824));
        assert_eq!(f[1].label, "");
        let sets = btrfs_to_sets(&f, &Lookup);
        assert_eq!(sets.len(), 1, "single-device file systems are not RAID sets");
        assert_eq!(sets[0].size_bytes, 2147483648);
    }

    #[test]
    fn zpool() {
        let mut pools = parse_zpool_list("tank\t2147483648\tDEGRADED\n");
        let st = "\
  pool: tank
 state: DEGRADED
  scan: scrub in progress since Tue Dec  1 10:00:00 2026
\t1.2G / 2.0G scanned, 41.50% done, 0:01:00 to go
config:

\tNAME            STATE     READ WRITE CKSUM
\ttank            DEGRADED     0     0     0
\t  mirror-0      DEGRADED     0     0     0
\t    /dev/loop2  ONLINE       0     0     0
\t    /dev/loop3  UNAVAIL      0     0     0

errors: No known data errors
";
        parse_zpool_status(&mut pools[0], st);
        assert_eq!(pools[0].level, Some(RaidLevel::Raid1));
        assert_eq!(pools[0].scrub_pct, Some(41.5));
        let sets = zpool_to_sets(&pools, &Lookup);
        assert!(sets[0].degraded);
        assert_eq!(sets[0].members[1].state, MemberState::Missing);
    }
}
