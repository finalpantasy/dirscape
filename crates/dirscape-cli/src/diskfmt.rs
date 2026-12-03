//! Text for disks, health and RAID, shared by the CLI and the MCP server. Human text for people,
//! agent text through `dirscape-agent` tables (named columns, `--fields`, `--offset`, footer).
//!
//! Nothing here can change a disk. Plan rendering lives in `cmd::disk`.

use crate::fmt::{self, Align};
use crate::render::Fmt;
use dirscape_agent::format::{self as af, Cell, Noun, Options, Table};
use dirscape_disk::system::Reader;
use dirscape_disk::{Disk, HealthReport, HealthStatus, Layout, MemberState, RaidSet, Volume};
use serde::{Deserialize, Serialize};

pub const DISK_FIELDS: &[&str] = &[
    "id", "device", "model", "size", "bus", "media", "style", "role", "volumes", "serial",
];
const DISK_DEFAULTS: &[&str] = &["id", "model", "size", "bus", "media", "style", "role", "volumes"];
pub const HEALTH_FIELDS: &[&str] = &[
    "id", "status", "temp", "wear", "hours", "realloc", "pending", "errors", "source", "note",
];
pub const RAID_FIELDS: &[&str] = &["id", "name", "kind", "level", "size", "state", "members", "progress"];

/// One disk's health answer: a report, or why there is none (no privilege, virtual disk, no tool).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthRow {
    pub disk_id: String,
    pub status: HealthStatus,
    #[serde(default)]
    pub report: Option<HealthReport>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Everything about one disk.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiskDetail {
    pub disk: Disk,
    pub volumes: Vec<Volume>,
    pub health: HealthRow,
}

/// Bus and media as one phrase: `nvme ssd`, `usb rotational`, `sata ssd`. NVMe media is flash, so
/// the bus already says it; `nvme nvme` would repeat itself.
fn kind(bus: &str, media: &str) -> String {
    match media {
        "nvme" => format!("{bus} ssd"),
        m if m == bus => bus.to_string(),
        m => format!("{bus} {m}"),
    }
}

fn word<T: Serialize + std::fmt::Debug>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(serde_json::Value::Object(m)) => m
            .values()
            .next()
            .and_then(|x| x.as_str())
            .map(String::from)
            .unwrap_or_else(|| format!("{v:?}")),
        _ => format!("{v:?}"),
    }
}

fn status_word(s: HealthStatus) -> &'static str {
    match s {
        HealthStatus::Good => "good",
        HealthStatus::Warning => "warning",
        HealthStatus::Failing => "failing",
        HealthStatus::Unknown => "unknown",
    }
}

fn role(d: &Disk) -> String {
    let mut r = Vec::new();
    if d.is_system {
        r.push("system");
    }
    if d.is_boot {
        r.push("boot");
    }
    if d.removable {
        r.push("removable");
    }
    r.join("+")
}

fn volume_names(layout: &Layout, d: &Disk) -> String {
    // Volumes with no letter, mount point or label only have a GUID path: count them instead.
    let (mut named, mut hidden) = (Vec::new(), 0usize);
    for v in layout.volumes_on_disk(&d.id) {
        let n = v.display_name();
        if n.starts_with(r"\\?\Volume{") {
            hidden += 1;
        } else {
            named.push(n);
        }
    }
    if hidden > 0 {
        named.push(format!("+{hidden} hidden"));
    }
    named.join(",")
}

fn table_text(t: Table, defaults: &[&str], f: &Fmt) -> String {
    let fields: Vec<String> =
        if f.fields.is_empty() { defaults.iter().map(|s| s.to_string()).collect() } else { f.fields.clone() };
    let opts = Options { root: None, limit: usize::MAX, format: af::Format::Compact, fields };
    af::render(&t, &opts).unwrap_or_else(|e| format!("error: {e}\n"))
}

fn paged(t: Table, f: &Fmt) -> Table {
    let t = t.with_offset(f.page.offset).with_more(f.page.more);
    match f.page.total {
        Some(n) => t.with_total(n),
        None => t,
    }
}

// ---- disks -------------------------------------------------------------------------------

pub fn disks_agent(layout: &Layout, f: &Fmt) -> String {
    let rows: Vec<Vec<Cell>> = layout
        .disks
        .iter()
        .map(|d| {
            vec![
                Cell::Text(d.id.clone()),
                Cell::Text(d.device_path.clone()),
                Cell::Text(d.model.clone()),
                Cell::Bytes(d.size_bytes),
                Cell::Text(word(&d.bus)),
                Cell::Text(word(&d.media)),
                Cell::Text(word(&d.partition_style)),
                Cell::Text(role(d)),
                Cell::Text(volume_names(layout, d)),
                Cell::Text(d.serial.clone()),
            ]
        })
        .collect();
    table_text(paged(Table::new(DISK_FIELDS, rows), f).with_noun(Noun::DISK), DISK_DEFAULTS, f)
}

pub fn disks_human(layout: &Layout) -> String {
    if layout.disks.is_empty() {
        return "no disks found\n".into();
    }
    let rows: Vec<Vec<String>> = layout
        .disks
        .iter()
        .map(|d| {
            vec![
                d.id.clone(),
                d.model.clone(),
                fmt::size(d.size_bytes, false),
                kind(&word(&d.bus), &word(&d.media)),
                word(&d.partition_style),
                role(d),
                volume_names(layout, d),
            ]
        })
        .collect();
    let mut out = fmt::table(
        &["id", "model", "size", "type", "style", "role", "volumes"],
        &[Align::Left, Align::Left, Align::Right, Align::Left, Align::Left, Align::Left, Align::Left],
        &rows,
    );
    for note in &layout.degraded {
        out.push_str(&format!("note: {note}\n"));
    }
    out
}

// ---- one disk ----------------------------------------------------------------------------

fn health_bits(r: &HealthReport) -> Vec<String> {
    let mut bits = Vec::new();
    if let Some(t) = r.temperature_c {
        bits.push(format!("temp {t:.0}C"));
    }
    if let Some(w) = r.wear_percent {
        bits.push(format!("wear {w}%"));
    }
    if let Some(h) = r.power_on_hours {
        bits.push(format!("{h} h on"));
    }
    if let Some(n) = r.reallocated_sectors {
        bits.push(format!("reallocated {n}"));
    }
    if let Some(n) = r.pending_sectors {
        bits.push(format!("pending {n}"));
    }
    if let Some(n) = r.media_errors {
        bits.push(format!("media errors {n}"));
    }
    bits
}

pub fn detail_agent(d: &DiskDetail) -> String {
    let disk = &d.disk;
    let mut out = String::new();
    let mut kv = |k: &str, v: String| {
        out.push_str(&format!("{k}\t{}\n", fmt::tsv(&v)));
    };
    kv("id", disk.id.clone());
    kv("device", disk.device_path.clone());
    kv("model", disk.model.clone());
    kv("serial", disk.serial.clone());
    kv("size", af::human_size(disk.size_bytes));
    kv("type", format!("{} {}", kind(&word(&disk.bus), &word(&disk.media)), word(&disk.partition_style)));
    let r = role(disk);
    if !r.is_empty() {
        kv("role", r);
    }
    for p in &disk.partitions {
        let vol = p.volume_id.as_deref().and_then(|id| d.volumes.iter().find(|v| v.id == id));
        kv(
            "part",
            format!(
                "{}\t{}\t{}\t{}",
                p.number,
                af::human_size(p.size_bytes),
                p.type_name.clone().unwrap_or_default(),
                vol.map(|v| v.display_name()).unwrap_or_default()
            ),
        );
    }
    for v in &d.volumes {
        kv(
            "vol",
            format!(
                "{}\t{}\t{}\tfree {}\t{}",
                v.display_name(),
                v.fs.as_ref().map(|f| f.to_string()).unwrap_or_default(),
                af::human_size(v.size_bytes),
                v.free_bytes.map(af::human_size).unwrap_or_else(|| "?".into()),
                v.label
            ),
        );
    }
    let h = &d.health;
    let mut line = status_word(h.status).to_string();
    if let Some(r) = &h.report {
        for b in health_bits(r) {
            line.push('\t');
            line.push_str(&b);
        }
    }
    if let Some(e) = &h.error {
        line.push('\t');
        line.push_str(e);
    }
    kv("health", line);
    out
}

pub fn detail_human(d: &DiskDetail) -> String {
    let disk = &d.disk;
    let mut out = format!(
        "Disk {}: {} ({}, {} {}, {})\n",
        disk.id,
        disk.model,
        fmt::size(disk.size_bytes, false),
        word(&disk.bus),
        word(&disk.media),
        word(&disk.partition_style)
    );
    out.push_str(&format!("  device    {}\n", disk.device_path));
    out.push_str(&format!("  serial    {}\n", if disk.serial.is_empty() { "(none)" } else { &disk.serial }));
    if let Some(fw) = &disk.firmware {
        out.push_str(&format!("  firmware  {fw}\n"));
    }
    let r = role(disk);
    if !r.is_empty() {
        out.push_str(&format!("  role      {r}\n"));
    }
    if !disk.partitions.is_empty() {
        out.push_str("\nPartitions\n");
        let rows: Vec<Vec<String>> = disk
            .partitions
            .iter()
            .map(|p| {
                let vol = p.volume_id.as_deref().and_then(|id| d.volumes.iter().find(|v| v.id == id));
                vec![
                    p.id.clone(),
                    p.number.to_string(),
                    fmt::size(p.size_bytes, false),
                    p.type_name.clone().unwrap_or_default(),
                    vol.map(|v| v.display_name()).unwrap_or_default(),
                ]
            })
            .collect();
        out.push_str(&fmt::table(
            &["id", "#", "size", "type", "volume"],
            &[Align::Left, Align::Right, Align::Right, Align::Left, Align::Left],
            &rows,
        ));
    }
    if !d.volumes.is_empty() {
        out.push_str("\nVolumes\n");
        let rows: Vec<Vec<String>> = d
            .volumes
            .iter()
            .map(|v| {
                vec![
                    v.id.clone(),
                    v.display_name(),
                    v.fs.as_ref().map(|f| f.to_string()).unwrap_or_default(),
                    fmt::size(v.size_bytes, false),
                    v.free_bytes.map(|b| fmt::size(b, false)).unwrap_or_default(),
                    v.label.clone(),
                ]
            })
            .collect();
        out.push_str(&fmt::table(
            &["id", "name", "fs", "size", "free", "label"],
            &[Align::Left, Align::Left, Align::Left, Align::Right, Align::Right, Align::Left],
            &rows,
        ));
    }
    out.push_str("\nHealth: ");
    out.push_str(&health_line(&d.health));
    out.push('\n');
    out
}

fn health_line(h: &HealthRow) -> String {
    let mut line = status_word(h.status).to_string();
    if let Some(r) = &h.report {
        let bits = health_bits(r);
        if !bits.is_empty() {
            line.push_str(&format!(" ({})", bits.join(", ")));
        }
        line.push_str(&format!(" via {}", r.source));
    }
    if let Some(e) = &h.error {
        line.push_str(&format!(": {e}"));
    }
    line
}

// ---- health ------------------------------------------------------------------------------

pub fn health_agent(rows: &[HealthRow], f: &Fmt) -> String {
    let cells: Vec<Vec<Cell>> = rows
        .iter()
        .map(|h| {
            let r = h.report.as_ref();
            let opt = |v: Option<u64>| v.map(Cell::Count).unwrap_or(Cell::Empty);
            vec![
                Cell::Text(h.disk_id.clone()),
                Cell::Text(status_word(h.status).to_string()),
                r.and_then(|r| r.temperature_c).map(|t| Cell::Text(format!("{t:.0}C"))).unwrap_or(Cell::Empty),
                r.and_then(|r| r.wear_percent).map(|w| Cell::Text(format!("{w}%"))).unwrap_or(Cell::Empty),
                opt(r.and_then(|r| r.power_on_hours)),
                opt(r.and_then(|r| r.reallocated_sectors)),
                opt(r.and_then(|r| r.pending_sectors)),
                opt(r.and_then(|r| r.media_errors)),
                Cell::Text(r.map(|r| r.source.clone()).unwrap_or_default()),
                Cell::Text(h.error.clone().unwrap_or_default()),
            ]
        })
        .collect();
    let defaults = ["id", "status", "temp", "wear", "hours", "realloc", "pending", "errors", "note"];
    table_text(paged(Table::new(HEALTH_FIELDS, cells), f).with_noun(Noun::DISK), &defaults, f)
}

pub fn health_human(rows: &[HealthRow]) -> String {
    if rows.is_empty() {
        return "no disks found\n".into();
    }
    let table: Vec<Vec<String>> = rows.iter().map(|h| vec![h.disk_id.clone(), health_line(h)]).collect();
    fmt::table(&["disk", "health"], &[Align::Left, Align::Left], &table)
}

// ---- raid --------------------------------------------------------------------------------

fn member_word(s: MemberState) -> &'static str {
    match s {
        MemberState::Active => "active",
        MemberState::Spare => "spare",
        MemberState::Rebuilding => "rebuilding",
        MemberState::Faulty => "faulty",
        MemberState::Missing => "missing",
        MemberState::Removed => "removed",
        MemberState::Unknown => "unknown",
    }
}

fn set_state(s: &RaidSet) -> String {
    if let Some(p) = s.rebuild_progress {
        return format!("rebuilding {p:.0}%");
    }
    if s.needs_attention() {
        return "degraded".into();
    }
    if let Some(p) = s.scrub_progress {
        return format!("checking {p:.0}%");
    }
    "ok".into()
}

fn short_device(dev: &str) -> &str {
    dev.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()).unwrap_or(dev)
}

fn members(s: &RaidSet) -> String {
    s.members
        .iter()
        .map(|m| format!("{}:{}", short_device(&m.device), member_word(m.state)))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn raid_agent(sets: &[RaidSet], f: &Fmt) -> String {
    let rows: Vec<Vec<Cell>> = sets
        .iter()
        .map(|s| {
            vec![
                Cell::Text(s.id.clone()),
                Cell::Text(s.name.clone()),
                Cell::Text(word(&s.kind)),
                Cell::Text(word(&s.level)),
                Cell::Bytes(s.size_bytes),
                Cell::Text(set_state(s)),
                Cell::Text(members(s)),
                s.rebuild_progress
                    .or(s.scrub_progress)
                    .map(|p| Cell::Text(format!("{p:.0}%")))
                    .unwrap_or(Cell::Empty),
            ]
        })
        .collect();
    let defaults = ["id", "name", "kind", "level", "size", "state", "members"];
    table_text(paged(Table::new(RAID_FIELDS, rows), f).with_noun(Noun::SET), &defaults, f)
}

pub fn raid_human(sets: &[RaidSet]) -> String {
    if sets.is_empty() {
        return "no RAID sets or storage pools found\n".into();
    }
    let rows: Vec<Vec<String>> = sets
        .iter()
        .map(|s| {
            vec![
                s.id.clone(),
                s.name.clone(),
                format!("{} {}", word(&s.kind), word(&s.level)),
                fmt::size(s.size_bytes, false),
                set_state(s),
                members(s),
            ]
        })
        .collect();
    fmt::table(
        &["id", "name", "type", "size", "state", "members"],
        &[Align::Left, Align::Left, Align::Left, Align::Right, Align::Left, Align::Left],
        &rows,
    )
}

/// Health of one disk as a table row; a failed read is a row with the error, not a failure.
pub fn health_row(reader: &dyn Reader, id: &str) -> HealthRow {
    match reader.health(id) {
        Ok(r) => HealthRow { disk_id: id.to_string(), status: r.status(), report: Some(r), error: None },
        Err(e) => HealthRow {
            disk_id: id.to_string(),
            status: dirscape_disk::HealthStatus::Unknown,
            report: None,
            error: Some(e.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirscape_disk::{Bus, DiskContent, MediaKind, PartitionStyle, RaidKind, RaidLevel, RaidMember};

    fn disk(id: &str, serial: &str) -> Disk {
        Disk {
            id: id.into(),
            device_path: format!("/dev/{id}"),
            model: "Test SSD".into(),
            serial: serial.into(),
            firmware: None,
            bus: Bus::Nvme,
            media: MediaKind::Nvme,
            size_bytes: 2 << 40,
            logical_sector_size: 512,
            physical_sector_size: 4096,
            partition_style: PartitionStyle::Gpt,
            is_system: id == "0",
            is_boot: id == "0",
            removable: false,
            partitions: vec![],
            stable_id: None,
            content: DiskContent::Read,
        }
    }

    fn layout() -> Layout {
        Layout { disks: vec![disk("0", "S1234"), disk("1", "S5678")], ..Default::default() }
    }

    #[test]
    fn disks_agent_rows_and_footer() {
        let s = disks_agent(&layout(), &Fmt::default());
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines[0], "0\tTest SSD\t2T\tnvme\tnvme\tgpt\tsystem+boot\t");
        assert_eq!(lines[1], "1\tTest SSD\t2T\tnvme\tnvme\tgpt\t\t");
        assert_eq!(lines[2], "2 disks");
        let f = Fmt { fields: vec!["id".into(), "serial".into()], ..Default::default() };
        assert_eq!(disks_agent(&layout(), &f).lines().next().unwrap(), "0\tS1234");
    }

    #[test]
    fn health_rows_show_status_and_error() {
        let rows = vec![
            HealthRow {
                disk_id: "0".into(),
                status: HealthStatus::Good,
                report: Some(HealthReport {
                    disk_id: "0".into(),
                    temperature_c: Some(38.0),
                    wear_percent: Some(3),
                    power_on_hours: Some(1200),
                    source: "nvme-log".into(),
                    predicted_failure: Some(false),
                    ..Default::default()
                }),
                error: None,
            },
            HealthRow { disk_id: "1".into(), status: HealthStatus::Unknown, report: None, error: Some("needs administrator".into()) },
        ];
        let s = health_agent(&rows, &Fmt::default());
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines[0], "0\tgood\t38C\t3%\t1200\t\t\t\t");
        assert_eq!(lines[1], "1\tunknown\t\t\t\t\t\t\tneeds administrator");
        assert_eq!(lines[2], "2 disks");
        assert!(health_human(&rows).contains("needs administrator"));
    }

    #[test]
    fn raid_state_and_members() {
        let set = RaidSet {
            id: "md0".into(),
            name: "data".into(),
            kind: RaidKind::Mdadm,
            level: RaidLevel::Raid1,
            size_bytes: 1 << 40,
            members: vec![
                RaidMember { disk_id: Some("sda".into()), device: "/dev/sda1".into(), state: MemberState::Active, size_bytes: None },
                RaidMember { disk_id: Some("sdb".into()), device: "/dev/sdb1".into(), state: MemberState::Faulty, size_bytes: None },
            ],
            degraded: true,
            rebuild_progress: None,
            scrub_progress: None,
            volume_ids: vec![],
        };
        let s = raid_agent(&[set.clone()], &Fmt::default());
        assert_eq!(s.lines().next().unwrap(), "md0\tdata\tmdadm\traid1\t1T\tdegraded\tsda1:active,sdb1:faulty");
        assert!(raid_human(&[set]).contains("degraded"));
        assert!(raid_human(&[]).contains("no RAID"));
    }
}
