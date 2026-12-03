//! SMART and NVMe health.
//!
//! Order: NVMe health log (`IOCTL_STORAGE_QUERY_PROPERTY`, protocol specific), ATA SMART
//! (`IOCTL_ATA_PASS_THROUGH`), then `MSFT_PhysicalDisk` / `MSFT_StorageReliabilityCounter`.
//! The ATA path and the reliability counters need administrator rights; when the only thing
//! that stopped a report was missing rights, the error says so.

use std::time::Duration;

use serde::Deserialize;
use windows_sys::Win32::Storage::IscsiDisc::{ATA_FLAGS_DATA_IN, ATA_PASS_THROUGH_EX};

use super::ffi::{open_device, ioctl, run_powershell, u16_at, u32_at, u64_at};
use super::inventory::{IOCTL_STORAGE_QUERY_PROPERTY, disk_number, json_list};
use crate::actionlog::now_unix_ms;
use crate::error::{DiskError, Result};
use crate::model::{Bus, HealthReport, RawAttribute};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const IOCTL_ATA_PASS_THROUGH: u32 = 0x0004_D02C;
const ERROR_ACCESS_DENIED: i32 = 5;

/// `StorageDeviceProtocolSpecificProperty`.
const PROP_PROTOCOL_SPECIFIC: u32 = 49;
const PROTOCOL_TYPE_NVME: u32 = 3;
const NVME_DATA_TYPE_LOG_PAGE: u32 = 2;
const NVME_LOG_PAGE_HEALTH_INFO: u32 = 2;
const PROTOCOL_DATA_LEN: usize = 40;

/// Collect a health report for `disk` (`PhysicalDriveN`).
pub(crate) fn read_health(disk: &str, bus: &Bus) -> Result<HealthReport> {
    let number = disk_number(disk)
        .ok_or_else(|| DiskError::NotFound(format!("disk {disk}")))?;
    let path = format!(r"\\.\PhysicalDrive{number}");
    let mut denied = false;
    let mut notes: Vec<String> = Vec::new();

    if matches!(bus, Bus::Nvme | Bus::Unknown | Bus::Other(_)) {
        match nvme_health(&path) {
            Ok(mut r) => {
                r.disk_id = disk.to_string();
                return Ok(r);
            }
            Err(e) => {
                denied |= e.raw_os_error() == Some(ERROR_ACCESS_DENIED);
                notes.push(format!("nvme-log: {e}"));
            }
        }
    }
    if matches!(bus, Bus::Sata | Bus::Sas | Bus::Scsi | Bus::Unknown | Bus::Other(_)) {
        match ata_health(&path) {
            Ok(mut r) => {
                r.disk_id = disk.to_string();
                return Ok(r);
            }
            Err(e) => {
                denied |= e.raw_os_error() == Some(ERROR_ACCESS_DENIED);
                notes.push(format!("ata-smart: {e}"));
            }
        }
    }
    match wmi_health(number) {
        Ok(mut r) => {
            r.disk_id = disk.to_string();
            if denied {
                r.source.push_str(" (SMART detail needs administrator rights)");
            }
            Ok(r)
        }
        Err(e) => {
            notes.push(format!("wmi: {e}"));
            if denied {
                Err(DiskError::Elevation(format!(
                    "health data for {disk} needs administrator rights; run elevated ({})",
                    notes.join("; ")
                )))
            } else {
                Err(DiskError::Unsupported(format!(
                    "no health source answered for {disk} ({})",
                    notes.join("; ")
                )))
            }
        }
    }
}

// ---------------------------------------------------------------- NVMe

fn nvme_health(path: &str) -> std::io::Result<HealthReport> {
    let mut input = vec![0u8; 8 + PROTOCOL_DATA_LEN];
    input[0..4].copy_from_slice(&PROP_PROTOCOL_SPECIFIC.to_le_bytes());
    // QueryType 0 = PropertyStandardQuery.
    let fields = [
        PROTOCOL_TYPE_NVME,
        NVME_DATA_TYPE_LOG_PAGE,
        NVME_LOG_PAGE_HEALTH_INFO,
        0,                        // sub value: controller log
        PROTOCOL_DATA_LEN as u32, // data offset from the start of this struct
        512,                      // data length
        0,
        0,
        0,
        0,
    ];
    for (i, f) in fields.iter().enumerate() {
        input[8 + i * 4..12 + i * 4].copy_from_slice(&f.to_le_bytes());
    }
    // Descriptor header (8) + protocol data (40) + log (512).
    let mut out = vec![0u8; 8 + PROTOCOL_DATA_LEN + 512];
    let mut last = None;
    for access in [0, GENERIC_READ | GENERIC_WRITE] {
        let h = match open_device(path, access) {
            Ok(h) => h,
            Err(e) => {
                last = Some(e);
                continue;
            }
        };
        match ioctl(&h, IOCTL_STORAGE_QUERY_PROPERTY, &input, &mut out) {
            Ok(n) => {
                let off = 8 + u32_at(&out, 24) as usize;
                let len = u32_at(&out, 28) as usize;
                if n >= off + 512.min(len) && len >= 512 && out.len() >= off + 512 {
                    return Ok(parse_nvme_log(&out[off..off + 512]));
                }
                last = Some(std::io::Error::other("short NVMe health log"));
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("NVMe query failed")))
}

fn le128(b: &[u8]) -> u64 {
    if b.len() >= 16 && u64_at(b, 8) != 0 {
        u64::MAX
    } else {
        u64_at(b, 0)
    }
}

/// Parse the 512-byte NVMe SMART / Health Information log (page 02h).
pub(crate) fn parse_nvme_log(b: &[u8]) -> HealthReport {
    let critical = b[0];
    let kelvin = u16_at(b, 1);
    let spare = b[3];
    let spare_threshold = b[4];
    let used = b[5];
    let media_errors = le128(&b[160..176]);
    let attrs: Vec<(&str, u64)> = vec![
        ("Critical warning", u64::from(critical)),
        ("Composite temperature (K)", u64::from(kelvin)),
        ("Available spare (%)", u64::from(spare)),
        ("Available spare threshold (%)", u64::from(spare_threshold)),
        ("Percentage used", u64::from(used)),
        ("Data units read", le128(&b[32..48])),
        ("Data units written", le128(&b[48..64])),
        ("Host read commands", le128(&b[64..80])),
        ("Host write commands", le128(&b[80..96])),
        ("Controller busy time (min)", le128(&b[96..112])),
        ("Power cycles", le128(&b[112..128])),
        ("Power on hours", le128(&b[128..144])),
        ("Unsafe shutdowns", le128(&b[144..160])),
        ("Media and data integrity errors", media_errors),
        ("Error information log entries", le128(&b[176..192])),
        ("Warning composite temperature time (min)", u64::from(u32_at(b, 192))),
        ("Critical composite temperature time (min)", u64::from(u32_at(b, 196))),
    ];
    HealthReport {
        disk_id: String::new(),
        collected_unix_ms: now_unix_ms(),
        source: "nvme-log".into(),
        temperature_c: (kelvin > 0).then(|| f32::from(kelvin) - 273.15),
        wear_percent: Some(used.min(100)),
        power_on_hours: Some(le128(&b[128..144])),
        reallocated_sectors: None,
        pending_sectors: None,
        media_errors: Some(media_errors),
        // Bit 1 is "temperature over threshold", which the temperature rule already covers.
        predicted_failure: Some(critical & 0x1D != 0),
        raw_attributes: attrs
            .into_iter()
            .map(|(name, raw)| RawAttribute {
                id: 0,
                name: name.into(),
                value: None,
                worst: None,
                threshold: None,
                raw,
            })
            .collect(),
    }
}

// ---------------------------------------------------------------- ATA SMART

#[repr(C)]
struct AtaBuf {
    hdr: ATA_PASS_THROUGH_EX,
    data: [u8; 512],
}

fn ata_smart_read(path: &str, feature: u8) -> std::io::Result<[u8; 512]> {
    let h = open_device(path, GENERIC_READ | GENERIC_WRITE)?;
    // SAFETY: plain-old-data struct, all-zero is a valid value.
    let mut buf: AtaBuf = unsafe { std::mem::zeroed() };
    buf.hdr.Length = std::mem::size_of::<ATA_PASS_THROUGH_EX>() as u16;
    buf.hdr.AtaFlags = ATA_FLAGS_DATA_IN as u16;
    buf.hdr.DataTransferLength = 512;
    buf.hdr.TimeOutValue = 10;
    buf.hdr.DataBufferOffset = std::mem::offset_of!(AtaBuf, data);
    // features, count, LBA low, LBA mid (0x4F), LBA high (0xC2), device, command (SMART), reserved
    buf.hdr.CurrentTaskFile = [feature, 1, 1, 0x4F, 0xC2, 0xA0, 0xB0, 0];
    let size = std::mem::size_of::<AtaBuf>();
    // SAFETY: AtaBuf is repr(C) with no padding-sensitive reads; we only view it as bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut((&mut buf as *mut AtaBuf).cast::<u8>(), size) };
    let copy = bytes.to_vec();
    ioctl(&h, IOCTL_ATA_PASS_THROUGH, &copy, bytes)?;
    // The device's status register: bit 0 error.
    if buf.hdr.CurrentTaskFile[6] & 0x01 != 0 {
        return Err(std::io::Error::other("drive rejected the SMART command"));
    }
    Ok(buf.data)
}

fn ata_health(path: &str) -> std::io::Result<HealthReport> {
    let values = ata_smart_read(path, 0xD0)?;
    let thresholds = ata_smart_read(path, 0xD1).ok();
    Ok(parse_ata_smart(&values, thresholds.as_ref().map(|t| &t[..])))
}

/// Parse the 512-byte SMART data and (optional) threshold sectors.
pub(crate) fn parse_ata_smart(values: &[u8], thresholds: Option<&[u8]>) -> HealthReport {
    let threshold_of = |id: u8| -> Option<u16> {
        let t = thresholds?;
        (0..30).find_map(|i| {
            let o = 2 + i * 12;
            (t.get(o).copied() == Some(id) && id != 0).then(|| u16::from(t[o + 1]))
        })
    };
    let mut attrs = Vec::new();
    let mut failing = false;
    for i in 0..30 {
        let o = 2 + i * 12;
        let Some(e) = values.get(o..o + 12) else { break };
        let id = e[0];
        if id == 0 {
            continue;
        }
        let flags = u16_at(e, 1);
        let value = u16::from(e[3]);
        let threshold = threshold_of(id);
        let mut raw = [0u8; 8];
        raw[..6].copy_from_slice(&e[5..11]);
        if let Some(t) = threshold
            && t > 0
            && flags & 1 != 0 // pre-failure attribute
            && value <= t
        {
            failing = true;
        }
        attrs.push(RawAttribute {
            id: u16::from(id),
            name: ata_attribute_name(id).into(),
            value: Some(value),
            worst: Some(u16::from(e[4])),
            threshold,
            raw: u64::from_le_bytes(raw),
        });
    }
    let find = |id: u16| attrs.iter().find(|a| a.id == id);
    let wear = [231u16, 233, 177]
        .iter()
        .find_map(|&id| find(id))
        .and_then(|a| a.value)
        .map(|v| 100u16.saturating_sub(v.min(100)) as u8);
    let temp = find(194).or_else(|| find(190)).map(|a| (a.raw & 0xFF) as f32);
    HealthReport {
        disk_id: String::new(),
        collected_unix_ms: now_unix_ms(),
        source: "ata-smart".into(),
        temperature_c: temp,
        wear_percent: wear,
        power_on_hours: find(9).map(|a| a.raw & 0xFFFF_FFFF),
        reallocated_sectors: find(5).map(|a| a.raw),
        pending_sectors: find(197).map(|a| a.raw),
        media_errors: find(198).map(|a| a.raw),
        predicted_failure: Some(failing),
        raw_attributes: attrs,
    }
}

fn ata_attribute_name(id: u8) -> &'static str {
    match id {
        1 => "Raw read error rate",
        3 => "Spin-up time",
        4 => "Start/stop count",
        5 => "Reallocated sector count",
        7 => "Seek error rate",
        9 => "Power-on hours",
        10 => "Spin retry count",
        12 => "Power cycle count",
        177 => "Wear leveling count",
        184 => "End-to-end error",
        187 => "Reported uncorrectable errors",
        188 => "Command timeout",
        190 => "Airflow temperature",
        191 => "G-sense error rate",
        192 => "Power-off retract count",
        193 => "Load cycle count",
        194 => "Temperature",
        195 => "Hardware ECC recovered",
        196 => "Reallocation event count",
        197 => "Current pending sector count",
        198 => "Offline uncorrectable sector count",
        199 => "UDMA CRC error count",
        231 => "SSD life left",
        233 => "Media wearout indicator",
        241 => "Total LBAs written",
        242 => "Total LBAs read",
        _ => "Vendor attribute",
    }
}

// ---------------------------------------------------------------- MSFT_* fallback

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WmiHealth {
    #[serde(default)]
    health: Option<String>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    wear: Option<u8>,
    #[serde(default)]
    power_on_hours: Option<u64>,
    #[serde(default)]
    read_errors_uncorrected: Option<u64>,
    #[serde(default)]
    write_errors_uncorrected: Option<u64>,
    #[serde(default)]
    counters: bool,
}

fn wmi_health(number: u32) -> std::io::Result<HealthReport> {
    let script = format!(
        "$d = Get-PhysicalDisk | Where-Object DeviceId -eq '{number}' | Select-Object -First 1; \
         if (-not $d) {{ throw 'no MSFT_PhysicalDisk for this disk' }}; \
         $r = $null; try {{ $r = $d | Get-StorageReliabilityCounter }} catch {{ }}; \
         [pscustomobject]@{{ Health=[string]$d.HealthStatus; Counters=($null -ne $r); \
         Temperature=$r.Temperature; Wear=$r.Wear; PowerOnHours=$r.PowerOnHours; \
         ReadErrorsUncorrected=$r.ReadErrorsUncorrected; \
         WriteErrorsUncorrected=$r.WriteErrorsUncorrected }} | ConvertTo-Json -Compress"
    );
    let text = run_powershell(&script, Duration::from_secs(120))?;
    let w: WmiHealth = json_list::<WmiHealth>(&text)
        .into_iter()
        .next()
        .ok_or_else(|| std::io::Error::other("empty MSFT_PhysicalDisk answer"))?;
    Ok(report_from_wmi(&w))
}

fn report_from_wmi(w: &WmiHealth) -> HealthReport {
    let health = w.health.as_deref().unwrap_or("Unknown");
    let uncorrected = match (w.read_errors_uncorrected, w.write_errors_uncorrected) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    };
    HealthReport {
        disk_id: String::new(),
        collected_unix_ms: now_unix_ms(),
        source: if w.counters {
            "wmi".into()
        } else {
            format!("wmi (HealthStatus {health}; reliability counters need administrator rights)")
        },
        temperature_c: w.temperature.filter(|t| *t > 0.0),
        wear_percent: w.wear,
        power_on_hours: w.power_on_hours,
        reallocated_sectors: None,
        pending_sectors: None,
        media_errors: uncorrected,
        predicted_failure: match health {
            "Healthy" => Some(false),
            "Unhealthy" => Some(true),
            _ => None,
        },
        raw_attributes: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HealthStatus;

    #[test]
    fn nvme_log_parses() {
        let mut b = vec![0u8; 512];
        b[1..3].copy_from_slice(&313u16.to_le_bytes()); // 39.85 C
        b[3] = 100;
        b[4] = 10;
        b[5] = 7;
        b[128..136].copy_from_slice(&1234u64.to_le_bytes());
        b[160..168].copy_from_slice(&0u64.to_le_bytes());
        let r = parse_nvme_log(&b);
        assert_eq!(r.source, "nvme-log");
        assert_eq!(r.wear_percent, Some(7));
        assert_eq!(r.power_on_hours, Some(1234));
        assert!((r.temperature_c.unwrap() - 39.85).abs() < 0.01);
        assert_eq!(r.status(), HealthStatus::Good);
        assert!(r.raw_attributes.iter().any(|a| a.name == "Power on hours" && a.raw == 1234));
    }

    #[test]
    fn nvme_critical_warning_fails_and_temperature_bit_does_not() {
        let mut b = vec![0u8; 512];
        b[0] = 0x04; // reliability degraded
        assert_eq!(parse_nvme_log(&b).status(), HealthStatus::Failing);
        b[0] = 0x02; // temperature only
        assert_eq!(parse_nvme_log(&b).predicted_failure, Some(false));
        let mut b = vec![0u8; 512];
        b[160..168].copy_from_slice(&5u64.to_le_bytes());
        assert_eq!(parse_nvme_log(&b).status(), HealthStatus::Warning);
    }

    fn smart_sector(attrs: &[(u8, u16, u8, u8, u64)]) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        for (i, (id, flags, value, worst, raw)) in attrs.iter().enumerate() {
            let o = 2 + i * 12;
            b[o] = *id;
            b[o + 1..o + 3].copy_from_slice(&flags.to_le_bytes());
            b[o + 3] = *value;
            b[o + 4] = *worst;
            b[o + 5..o + 11].copy_from_slice(&raw.to_le_bytes()[..6]);
        }
        b
    }
    fn threshold_sector(t: &[(u8, u8)]) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        for (i, (id, th)) in t.iter().enumerate() {
            b[2 + i * 12] = *id;
            b[3 + i * 12] = *th;
        }
        b
    }

    #[test]
    fn ata_smart_parses_and_flags_failure() {
        let v = smart_sector(&[
            (5, 0x33, 100, 100, 0),
            (9, 0x32, 90, 90, 12_000),
            (194, 0x22, 70, 60, 0x0000_0000_0028),
            (197, 0x32, 100, 100, 0),
            (231, 0x13, 95, 95, 0),
        ]);
        let t = threshold_sector(&[(5, 10), (9, 0), (194, 0), (197, 0), (231, 10)]);
        let r = parse_ata_smart(&v, Some(&t));
        assert_eq!(r.power_on_hours, Some(12_000));
        assert_eq!(r.temperature_c, Some(40.0));
        assert_eq!(r.wear_percent, Some(5));
        assert_eq!(r.predicted_failure, Some(false));
        assert_eq!(r.status(), HealthStatus::Good);

        // Reallocated sector value at its threshold: the drive predicts failure.
        let v = smart_sector(&[(5, 0x33, 8, 8, 900)]);
        let r = parse_ata_smart(&v, Some(&t));
        assert_eq!(r.predicted_failure, Some(true));
        assert_eq!(r.reallocated_sectors, Some(900));
        assert_eq!(r.status(), HealthStatus::Failing);
    }

    #[test]
    fn wmi_without_counters_says_so() {
        let w = WmiHealth {
            health: Some("Healthy".into()),
            ..Default::default()
        };
        let r = report_from_wmi(&w);
        assert!(r.source.contains("administrator"), "{}", r.source);
        assert_eq!(r.status(), HealthStatus::Good);
        let w = WmiHealth {
            health: Some("Unhealthy".into()),
            counters: true,
            ..Default::default()
        };
        let r = report_from_wmi(&w);
        assert_eq!(r.source, "wmi");
        assert_eq!(r.status(), HealthStatus::Failing);
    }
}
