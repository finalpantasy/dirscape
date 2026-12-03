//! macOS health: the drive's own SMART verdict from `diskutil info`, plus the full attribute set
//! from `smartctl --json` when it is installed and can read the disk.
//!
//! `diskutil` only reports `Verified`, `Failing` or `Not Supported`, so a disk behind a USB bridge
//! often has no data at all; that is reported as [`DiskError::Unsupported`], never as healthy.

use super::diskutil::Info;
use super::inventory::MacInventory;
use super::plistx::whole_disk_of;
use super::smartctl::smartctl_health;
use crate::actionlog::now_unix_ms;
use crate::error::{DiskError, Result};
use crate::model::HealthReport;
use crate::traits::DiskHealth;

/// The verdict `diskutil` printed, as a report with only `predicted_failure` filled in.
/// `None` when the drive does not report SMART.
pub fn health_from_info(disk_id: &str, info: &Info) -> Option<HealthReport> {
    let status = info.smart_status.as_deref()?.trim().to_ascii_lowercase();
    let predicted_failure = match status.as_str() {
        "verified" => Some(false),
        "failing" | "about to fail" | "failed" => Some(true),
        _ => return None,
    };
    Some(HealthReport {
        disk_id: disk_id.to_string(),
        collected_unix_ms: now_unix_ms(),
        source: "diskutil-smart".into(),
        predicted_failure,
        ..Default::default()
    })
}

impl DiskHealth for MacInventory {
    fn health(&self, disk: &str) -> Result<HealthReport> {
        if whole_disk_of(disk).as_deref() != Some(disk) {
            return Err(DiskError::NotFound(format!("disk {disk}")));
        }
        let info = self
            .info(disk)
            .filter(|i| i.whole_disk)
            .ok_or_else(|| DiskError::NotFound(format!("disk {disk}")))?;
        let basic = health_from_info(disk, &info);
        let device = format!("/dev/{disk}");
        match smartctl_health(self.runner(), &device, disk) {
            Ok(mut full) => {
                if full.predicted_failure.is_none() {
                    full.predicted_failure = basic.and_then(|b| b.predicted_failure);
                }
                Ok(full)
            }
            Err(e) => basic.ok_or_else(|| {
                DiskError::Unsupported(format!(
                    "{disk} reports no SMART data (diskutil: {}; smartctl: {e})",
                    info.smart_status.as_deref().unwrap_or("none"),
                ))
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::diskutil::parse_info;

    #[test]
    fn verdicts() {
        let ok = parse_info(include_str!("fixtures/info_disk0.plist")).unwrap();
        let r = health_from_info("disk0", &ok).unwrap();
        assert_eq!(r.predicted_failure, Some(false));
        assert_eq!(r.source, "diskutil-smart");

        let usb = parse_info(include_str!("fixtures/info_disk2.plist")).unwrap();
        assert!(health_from_info("disk2", &usb).is_none());

        let mut failing = ok.clone();
        failing.smart_status = Some("Failing".into());
        assert_eq!(health_from_info("disk0", &failing).unwrap().predicted_failure, Some(true));
        failing.smart_status = Some("About to Fail".into());
        assert_eq!(health_from_info("disk0", &failing).unwrap().predicted_failure, Some(true));
    }
}
