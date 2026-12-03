//! Storage Spaces status: pools, virtual disks, member physical disks and running jobs, read
//! from `MSFT_StoragePool`, `MSFT_VirtualDisk`, `MSFT_PhysicalDisk` and `MSFT_StorageJob`
//! through the Storage cmdlets (one hidden PowerShell call, JSON out).
//!
//! One [`RaidSet`] per virtual disk, with id `<pool UniqueId>/<virtual disk UniqueId>`. A pool
//! with no virtual disk is a set of its own with level `Pool` and id `<pool UniqueId>`. Member
//! `device` is `<friendly name> [<physical disk UniqueId>]`.

use std::time::Duration;

use serde::{Deserialize, Deserializer};

use super::ffi::run_powershell;
use super::inventory::{disk_id, json_list};
use crate::error::{DiskError, Result};
use crate::model::{
    Layout, MemberState, RaidKind, RaidLevel, RaidMember, RaidSet,
};

const SCRIPT: &str = "\
$jobs = @(Get-StorageJob -ErrorAction SilentlyContinue); \
$pools = @(Get-StoragePool -IsPrimordial $false -ErrorAction SilentlyContinue | ForEach-Object { $p = $_; \
 [pscustomobject]@{ Name=$p.FriendlyName; Id=$p.UniqueId; Health=[string]$p.HealthStatus; \
  Op=@($p.OperationalStatus | ForEach-Object { [string]$_ }); Size=[uint64]$p.Size; \
  Disks=@(Get-PhysicalDisk -StoragePool $p | ForEach-Object { [pscustomobject]@{ \
   Name=$_.FriendlyName; Id=$_.UniqueId; DeviceId=[string]$_.DeviceId; Size=[uint64]$_.Size; \
   Health=[string]$_.HealthStatus; Op=@($_.OperationalStatus | ForEach-Object { [string]$_ }); \
   Usage=[string]$_.Usage } }); \
  VDisks=@($p | Get-VirtualDisk | ForEach-Object { $v = $_; [pscustomobject]@{ \
   Name=$v.FriendlyName; Id=$v.UniqueId; Resiliency=[string]$v.ResiliencySettingName; \
   Redundancy=[int]$v.PhysicalDiskRedundancy; Size=[uint64]$v.Size; Health=[string]$v.HealthStatus; \
   Op=@($v.OperationalStatus | ForEach-Object { [string]$_ }); \
   DiskNumbers=@($v | Get-Disk | ForEach-Object { [int]$_.Number }); \
   Jobs=@((& { if ($null -eq $global:jobs) { $global:jobs = @(Get-StorageJob -ErrorAction SilentlyContinue) }; $global:jobs }) | Where-Object { @($_ | Get-VirtualDisk -ErrorAction SilentlyContinue | \
    ForEach-Object { $_.UniqueId }) -contains $v.UniqueId } | ForEach-Object { \
    [pscustomobject]@{ Name=[string]$_.Name; State=[string]$_.JobState; \
     Percent=[double]$_.PercentComplete } }) } }) } }); \
ConvertTo-Json -InputObject @($pools) -Depth 8 -Compress";

fn one_or_many<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        One(String),
        Many(Vec<String>),
        None,
    }
    Ok(match V::deserialize(d)? {
        V::One(s) => vec![s],
        V::Many(v) => v,
        V::None => Vec::new(),
    })
}

fn numbers<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<u32>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        One(u32),
        Many(Vec<u32>),
        None,
    }
    Ok(match V::deserialize(d)? {
        V::One(n) => vec![n],
        V::Many(v) => v,
        V::None => Vec::new(),
    })
}

fn objects<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<T>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V<T> {
        // `Many` first: a derived struct would otherwise accept an empty JSON array.
        Many(Vec<T>),
        One(T),
        None,
    }
    Ok(match V::<T>::deserialize(d)? {
        V::One(o) => vec![o],
        V::Many(v) => v,
        V::None => Vec::new(),
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Pool {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub health: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default, deserialize_with = "objects")]
    pub disks: Vec<PDisk>,
    #[serde(default, rename = "VDisks", deserialize_with = "objects")]
    pub vdisks: Vec<VDisk>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PDisk {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub health: String,
    #[serde(default, deserialize_with = "one_or_many")]
    pub op: Vec<String>,
    #[serde(default)]
    pub usage: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct VDisk {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub resiliency: String,
    #[serde(default)]
    pub redundancy: u32,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub health: String,
    #[serde(default, deserialize_with = "one_or_many")]
    pub op: Vec<String>,
    #[serde(default, deserialize_with = "numbers")]
    pub disk_numbers: Vec<u32>,
    #[serde(default, deserialize_with = "objects")]
    pub jobs: Vec<Job>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Job {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub percent: f32,
}

pub(crate) fn read_pools() -> Result<Vec<Pool>> {
    let text = run_powershell(SCRIPT, Duration::from_secs(120))
        .map_err(|e| DiskError::Unsupported(format!("Storage Spaces query failed: {e}")))?;
    Ok(json_list::<Pool>(&text))
}

pub(crate) fn level_of(resiliency: &str, redundancy: u32) -> RaidLevel {
    match resiliency.to_ascii_lowercase().as_str() {
        "simple" => RaidLevel::Simple,
        "mirror" => RaidLevel::Mirror,
        "parity" if redundancy >= 2 => RaidLevel::DualParity,
        "parity" => RaidLevel::Parity,
        "" => RaidLevel::Pool,
        other => RaidLevel::Other(other.to_string()),
    }
}

pub(crate) fn member_state(d: &PDisk) -> MemberState {
    let has = |s: &str| d.op.iter().any(|o| o.eq_ignore_ascii_case(s));
    if d.usage.eq_ignore_ascii_case("Retired") || has("Removing From Pool") {
        MemberState::Removed
    } else if has("Lost Communication") || has("Missing") {
        MemberState::Missing
    } else if d.health.eq_ignore_ascii_case("Unhealthy") || has("Predictive Failure") {
        MemberState::Faulty
    } else if has("In Service") {
        MemberState::Rebuilding
    } else if d.usage.eq_ignore_ascii_case("Hot Spare") {
        MemberState::Spare
    } else if d.health.eq_ignore_ascii_case("Healthy") && (d.op.is_empty() || has("OK")) {
        MemberState::Active
    } else {
        MemberState::Unknown
    }
}

pub(crate) fn member_device(d: &PDisk) -> String {
    format!("{} [{}]", d.name, d.id)
}

/// The physical disk UniqueId inside a member `device` string.
pub(crate) fn device_unique_id(device: &str) -> Option<&str> {
    let end = device.rfind(']')?;
    let start = device[..end].rfind('[')?;
    Some(&device[start + 1..end])
}

fn members(pool: &Pool) -> Vec<RaidMember> {
    pool.disks
        .iter()
        .map(|d| RaidMember {
            disk_id: d.device_id.parse::<u32>().ok().map(disk_id),
            device: member_device(d),
            state: member_state(d),
            size_bytes: Some(d.size),
        })
        .collect()
}

/// Turn the parsed pools into model sets. `layout` supplies the volumes each virtual disk shows.
pub(crate) fn to_raid_sets(pools: &[Pool], layout: &Layout) -> Vec<RaidSet> {
    let mut out = Vec::new();
    for pool in pools {
        let pool_unhealthy = !pool.health.eq_ignore_ascii_case("Healthy");
        if pool.vdisks.is_empty() {
            out.push(RaidSet {
                id: pool.id.clone(),
                name: pool.name.clone(),
                kind: RaidKind::StorageSpaces,
                level: RaidLevel::Pool,
                size_bytes: pool.size,
                members: members(pool),
                degraded: pool_unhealthy,
                rebuild_progress: None,
                scrub_progress: None,
                volume_ids: Vec::new(),
            });
            continue;
        }
        for v in &pool.vdisks {
            let job_progress = |pat: &[&str]| {
                v.jobs
                    .iter()
                    .filter(|j| !matches!(j.state.as_str(), "Completed" | "Suspended"))
                    .find(|j| pat.iter().any(|p| j.name.to_ascii_lowercase().contains(p)))
                    .map(|j| j.percent.clamp(0.0, 100.0))
            };
            let mut volume_ids: Vec<String> = layout
                .volumes
                .iter()
                .filter(|vol| {
                    vol.backing_disks
                        .iter()
                        .any(|b| v.disk_numbers.iter().any(|n| *b == disk_id(*n)))
                })
                .map(|vol| vol.id.clone())
                .collect();
            volume_ids.sort();
            let degraded = !v.health.eq_ignore_ascii_case("Healthy")
                || v.op.iter().any(|o| {
                    ["degraded", "incomplete", "no redundancy", "detached"]
                        .iter()
                        .any(|bad| o.to_ascii_lowercase().contains(bad))
                });
            out.push(RaidSet {
                id: format!("{}/{}", pool.id, v.id),
                name: v.name.clone(),
                kind: RaidKind::StorageSpaces,
                level: level_of(&v.resiliency, v.redundancy),
                size_bytes: v.size,
                members: members(pool),
                degraded,
                rebuild_progress: job_progress(&["regenerat", "repair", "rebuild"]),
                scrub_progress: job_progress(&["scrub", "integrity"]),
                volume_ids,
            });
        }
    }
    out
}

/// Split a set id into `(pool unique id, virtual disk unique id)`.
pub(crate) fn split_set_id(id: &str) -> (&str, Option<&str>) {
    match id.split_once('/') {
        Some((p, v)) if !v.is_empty() => (p, Some(v)),
        Some((p, _)) => (p, None),
        None => (id, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Volume;

    const SAMPLE: &str = r#"[{"Name":"Pool1","Id":"{p-1}","Health":"Warning","Op":"Degraded","Size":4000000000000,
      "Disks":[
        {"Name":"Disk A","Id":"id-a","DeviceId":"4","Size":2000000000000,"Health":"Healthy","Op":["OK"],"Usage":"Auto-Select"},
        {"Name":"Disk B","Id":"id-b","DeviceId":"5","Size":2000000000000,"Health":"Unhealthy","Op":["Lost Communication"],"Usage":"Auto-Select"},
        {"Name":"Disk C","Id":"id-c","DeviceId":"6","Size":2000000000000,"Health":"Healthy","Op":["OK"],"Usage":"Hot Spare"}],
      "VDisks":{"Name":"Data","Id":"{v-1}","Resiliency":"Mirror","Redundancy":1,"Size":1000000000000,
        "Health":"Warning","Op":["Degraded"],"DiskNumbers":9,
        "Jobs":{"Name":"Regeneration","State":"Running","Percent":42.5}}},
     {"Name":"Empty","Id":"{p-2}","Health":"Healthy","Op":["OK"],"Size":1,"Disks":[],"VDisks":[]}]"#;

    fn layout() -> Layout {
        Layout {
            disks: vec![],
            volumes: vec![Volume {
                id: r"\\?\Volume{x}\".into(),
                device_path: None,
                fs: None,
                label: String::new(),
                mount_points: vec![],
                drive_letter: None,
                size_bytes: 1,
                free_bytes: None,
                in_use: false,
                backing_disks: vec!["PhysicalDrive9".into()],
            }],
            raid_sets: vec![],
            degraded: vec![],
        }
    }

    #[test]
    fn sample_maps_to_raid_sets() {
        let pools: Vec<Pool> = json_list(SAMPLE);
        assert_eq!(pools.len(), 2);
        let sets = to_raid_sets(&pools, &layout());
        assert_eq!(sets.len(), 2);
        let d = &sets[0];
        assert_eq!(d.id, "{p-1}/{v-1}");
        assert_eq!(d.name, "Data");
        assert_eq!(d.level, RaidLevel::Mirror);
        assert!(d.degraded && d.needs_attention());
        assert_eq!(d.rebuild_progress, Some(42.5));
        assert_eq!(d.scrub_progress, None);
        assert_eq!(d.volume_ids, vec![r"\\?\Volume{x}\".to_string()]);
        assert_eq!(d.members.len(), 3);
        assert_eq!(d.members[0].state, MemberState::Active);
        assert_eq!(d.members[1].state, MemberState::Missing);
        assert_eq!(d.members[2].state, MemberState::Spare);
        assert_eq!(d.members[1].disk_id.as_deref(), Some("PhysicalDrive5"));
        assert_eq!(device_unique_id(&d.members[1].device), Some("id-b"));
        let e = &sets[1];
        assert_eq!(e.id, "{p-2}");
        assert_eq!(e.level, RaidLevel::Pool);
        assert!(!e.needs_attention());
    }

    #[test]
    fn levels_and_ids() {
        assert_eq!(level_of("Simple", 0), RaidLevel::Simple);
        assert_eq!(level_of("Parity", 1), RaidLevel::Parity);
        assert_eq!(level_of("Parity", 2), RaidLevel::DualParity);
        assert_eq!(split_set_id("{p}/{v}"), ("{p}", Some("{v}")));
        assert_eq!(split_set_id("{p}"), ("{p}", None));
    }

    #[test]
    fn live_query_runs_and_returns_a_list() {
        // No pool needed: the query must succeed on any Windows 10+ machine.
        let pools = read_pools().expect("storage spaces query");
        for p in &pools {
            assert!(!p.id.is_empty());
        }
    }
}
