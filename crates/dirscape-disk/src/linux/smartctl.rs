//! `smartctl --json` decoding. Shared by the Linux and macOS backends (the macOS module includes
//! this file by path), so it depends on the core crate only.

use serde_json::Value;

use crate::actionlog::now_unix_ms;
use crate::error::{DiskError, Result};
use crate::model::{HealthReport, RawAttribute};
use crate::runner::{CommandRunner, CommandSpec};

fn u(v: &Value) -> Option<u64> {
    v.as_u64()
}

/// Decode `smartctl --json -a` output (ATA or NVMe).
pub fn parse_smartctl(disk_id: &str, json: &str) -> Result<HealthReport> {
    let v: Value = serde_json::from_str(json)?;
    let mut r = HealthReport {
        disk_id: disk_id.to_string(),
        collected_unix_ms: now_unix_ms(),
        source: "smartctl".into(),
        ..Default::default()
    };
    let mut any = false;
    if let Some(t) = v["temperature"]["current"].as_f64() {
        r.temperature_c = Some(t as f32);
    }
    if let Some(h) = u(&v["power_on_time"]["hours"]) {
        r.power_on_hours = Some(h);
    }
    if let Some(passed) = v["smart_status"]["passed"].as_bool() {
        r.predicted_failure = Some(!passed);
        any = true;
    }
    if let Some(table) = v["ata_smart_attributes"]["table"].as_array() {
        any = true;
        for a in table {
            let id = u(&a["id"]).unwrap_or(0) as u16;
            let raw = u(&a["raw"]["value"]).unwrap_or(0);
            let value = u(&a["value"]).map(|x| x as u16);
            match id {
                5 => r.reallocated_sectors = Some(raw & 0xFFFF_FFFF_FFFF),
                197 => r.pending_sectors = Some(raw & 0xFFFF_FFFF_FFFF),
                // Normalised "life left" counters: wear = 100 - value.
                177 | 231 | 233 => {
                    if let Some(val) = value
                        && r.wear_percent.is_none()
                        && (1..=100).contains(&val)
                    {
                        r.wear_percent = Some((100 - val) as u8);
                    }
                }
                _ => {}
            }
            r.raw_attributes.push(RawAttribute {
                id,
                name: a["name"].as_str().unwrap_or("").to_string(),
                value,
                worst: u(&a["worst"]).map(|x| x as u16),
                threshold: u(&a["thresh"]).map(|x| x as u16),
                raw,
            });
        }
        if let Some(pf) = r.predicted_failure
            && !pf
        {
            // A failing normalised attribute is a prediction even when the overall flag passed.
            let failing = table.iter().any(|a| {
                matches!((u(&a["value"]), u(&a["thresh"])), (Some(v), Some(t)) if t > 0 && v <= t)
            });
            if failing {
                r.predicted_failure = Some(true);
            }
        }
    }
    if let Some(n) = v.get("nvme_smart_health_information_log") {
        any = true;
        r.wear_percent = u(&n["percentage_used"]).map(|x| x.min(100) as u8);
        r.media_errors = u(&n["media_errors"]);
        if r.temperature_c.is_none() {
            r.temperature_c = n["temperature"].as_f64().map(|t| t as f32);
        }
        if r.power_on_hours.is_none() {
            r.power_on_hours = u(&n["power_on_hours"]);
        }
        let cw = u(&n["critical_warning"]).unwrap_or(0);
        if cw & 0b1_1101 != 0 {
            r.predicted_failure = Some(true);
        }
        if let Some(obj) = n.as_object() {
            for (k, val) in obj {
                if let Some(raw) = val.as_u64() {
                    r.raw_attributes.push(RawAttribute {
                        id: 0,
                        name: k.clone(),
                        value: None,
                        worst: None,
                        threshold: None,
                        raw,
                    });
                }
            }
        }
    }
    if !any {
        let msg = v["smartctl"]["messages"][0]["string"]
            .as_str()
            .unwrap_or("no SMART data in smartctl output");
        return Err(DiskError::Unsupported(msg.to_string()));
    }
    Ok(r)
}

/// smartctl exits with a bit mask even on success, so the JSON on stdout decides.
pub fn smartctl_health(runner: &dyn CommandRunner, device: &str, disk_id: &str) -> Result<HealthReport> {
    let out = runner.run(&CommandSpec::new("smartctl", ["--json", "-a", device]))?;
    if out.stdout.trim().is_empty() {
        return Err(DiskError::Unsupported(format!(
            "smartctl produced no output for {device}: {}",
            out.stderr.trim()
        )));
    }
    parse_smartctl(disk_id, &out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HealthStatus;

    const ATA: &str = r#"{
      "smartctl": {"exit_status": 0},
      "smart_status": {"passed": true},
      "temperature": {"current": 34},
      "power_on_time": {"hours": 20000},
      "ata_smart_attributes": {"table": [
        {"id": 5, "name": "Reallocated_Sector_Ct", "value": 100, "worst": 100, "thresh": 10, "raw": {"value": 8}},
        {"id": 197, "name": "Current_Pending_Sector", "value": 100, "worst": 100, "thresh": 0, "raw": {"value": 0}},
        {"id": 177, "name": "Wear_Leveling_Count", "value": 95, "worst": 95, "thresh": 0, "raw": {"value": 120}}
      ]}}"#;

    #[test]
    fn smartctl_ata() {
        let r = parse_smartctl("sda", ATA).unwrap();
        assert_eq!(r.reallocated_sectors, Some(8));
        assert_eq!(r.pending_sectors, Some(0));
        assert_eq!(r.wear_percent, Some(5));
        assert_eq!(r.power_on_hours, Some(20000));
        assert_eq!(r.raw_attributes.len(), 3);
        assert_eq!(r.status(), HealthStatus::Warning);
    }

    #[test]
    fn smartctl_nvme_and_errors() {
        let j = r#"{"smart_status":{"passed":true},"temperature":{"current":41},
          "nvme_smart_health_information_log":{"critical_warning":0,"percentage_used":2,"media_errors":0,"power_on_hours":50,"temperature":41}}"#;
        let r = parse_smartctl("nvme0n1", j).unwrap();
        assert_eq!(r.wear_percent, Some(2));
        assert_eq!(r.status(), HealthStatus::Good);
        let denied = r#"{"smartctl":{"messages":[{"string":"Smartctl open device: /dev/sda failed: Permission denied"}]}}"#;
        let e = parse_smartctl("sda", denied).unwrap_err();
        assert!(e.to_string().contains("Permission denied"));
        let fail = r#"{"smart_status":{"passed":false}}"#;
        assert_eq!(parse_smartctl("sda", fail).unwrap().status(), HealthStatus::Failing);
    }
}
