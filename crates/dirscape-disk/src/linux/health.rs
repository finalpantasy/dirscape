//! SMART and NVMe health: the NVMe admin ioctl (needs root) and `smartctl --json` when installed.

use std::fs::OpenOptions;
use std::os::fd::AsRawFd;

use crate::actionlog::now_unix_ms;
use crate::error::{DiskError, Result};
use crate::model::{HealthReport, RawAttribute};

// ---------------------------------------------------------------------------------------------
// NVMe SMART / Health Information log (log page 0x02)
// ---------------------------------------------------------------------------------------------

fn le128_as_u64(b: &[u8]) -> u64 {
    let mut a = [0u8; 16];
    a.copy_from_slice(&b[..16]);
    u128::from_le_bytes(a).min(u128::from(u64::MAX)) as u64
}

/// Decode the 512-byte NVMe SMART / Health Information log.
pub fn parse_nvme_smart_log(disk_id: &str, b: &[u8]) -> Result<HealthReport> {
    if b.len() < 192 {
        return Err(DiskError::Invalid(format!("NVMe SMART log is {} bytes, need 192", b.len())));
    }
    let critical = b[0];
    let kelvin = u16::from_le_bytes([b[1], b[2]]);
    let spare = b[3];
    let spare_threshold = b[4];
    let used = b[5];
    let power_on = le128_as_u64(&b[128..144]);
    let media_errors = le128_as_u64(&b[160..176]);
    let attr = |name: &str, raw: u64| RawAttribute {
        id: 0,
        name: name.to_string(),
        value: None,
        worst: None,
        threshold: None,
        raw,
    };
    Ok(HealthReport {
        disk_id: disk_id.to_string(),
        collected_unix_ms: now_unix_ms(),
        source: "nvme-log".into(),
        temperature_c: (kelvin > 0).then(|| f32::from(kelvin) - 273.15),
        wear_percent: Some(used.min(100)),
        power_on_hours: Some(power_on),
        reallocated_sectors: None,
        pending_sectors: None,
        media_errors: Some(media_errors),
        // Bits: 0 spare below threshold, 2 reliability degraded, 3 read-only, 4 backup failed.
        predicted_failure: Some(critical & 0b1_1101 != 0 || spare < spare_threshold),
        raw_attributes: vec![
            attr("critical_warning", u64::from(critical)),
            attr("available_spare_percent", u64::from(spare)),
            attr("available_spare_threshold", u64::from(spare_threshold)),
            attr("percentage_used", u64::from(used)),
            attr("data_units_read", le128_as_u64(&b[32..48])),
            attr("data_units_written", le128_as_u64(&b[48..64])),
            attr("power_cycles", le128_as_u64(&b[112..128])),
            attr("unsafe_shutdowns", le128_as_u64(&b[144..160])),
            attr("error_log_entries", le128_as_u64(&b[176..192])),
        ],
    })
}

/// `struct nvme_admin_cmd` from `<linux/nvme_ioctl.h>`: 72 bytes.
#[repr(C)]
#[derive(Default)]
struct NvmeAdminCmd {
    opcode: u8,
    flags: u8,
    rsvd1: u16,
    nsid: u32,
    cdw2: u32,
    cdw3: u32,
    metadata: u64,
    addr: u64,
    metadata_len: u32,
    data_len: u32,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
    timeout_ms: u32,
    result: u32,
}

/// `_IOWR('N', 0x41, struct nvme_admin_cmd)`
const NVME_IOCTL_ADMIN_CMD: u32 = 0xC048_4E41;

/// Read the SMART log through the kernel's admin passthrough. Needs root (CAP_SYS_ADMIN).
pub fn nvme_health(device: &str, disk_id: &str) -> Result<HealthReport> {
    let f = OpenOptions::new().read(true).open(device)?;
    let mut buf = vec![0u8; 512];
    let mut cmd = NvmeAdminCmd {
        opcode: 0x02, // Get Log Page
        nsid: 0xFFFF_FFFF,
        addr: buf.as_mut_ptr() as u64,
        data_len: 512,
        // NUMD (dwords - 1) in bits 27:16, log id 0x02 in bits 7:0.
        cdw10: ((512 / 4 - 1) << 16) | 0x02,
        ..Default::default()
    };
    // SAFETY: `cmd` is a correctly laid out nvme_admin_cmd, `addr` points at `buf` which lives
    // across the call and is `data_len` bytes, and the fd is open for the duration.
    let rc = unsafe { libc::ioctl(f.as_raw_fd(), NVME_IOCTL_ADMIN_CMD as _, &mut cmd as *mut NvmeAdminCmd) };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        return Err(DiskError::Unsupported(format!(
            "NVMe SMART log of {device}: {e} (root is required)"
        )));
    }
    parse_nvme_smart_log(disk_id, &buf)
}

// smartctl --json lives in smartctl.rs
// ---------------------------------------------------------------------------------------------

pub use super::smartctl::{parse_smartctl, smartctl_health};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HealthStatus;

    #[test]
    fn nvme_log_decodes() {
        let mut b = vec![0u8; 512];
        b[1..3].copy_from_slice(&313u16.to_le_bytes()); // 313 K = 39.85 C
        b[3] = 100;
        b[4] = 10;
        b[5] = 3;
        b[128..136].copy_from_slice(&1234u64.to_le_bytes());
        b[160..168].copy_from_slice(&0u64.to_le_bytes());
        let r = parse_nvme_smart_log("nvme0n1", &b).unwrap();
        assert!((r.temperature_c.unwrap() - 39.85).abs() < 0.01);
        assert_eq!(r.wear_percent, Some(3));
        assert_eq!(r.power_on_hours, Some(1234));
        assert_eq!(r.predicted_failure, Some(false));
        assert_eq!(r.status(), HealthStatus::Good);

        b[0] = 0b100; // reliability degraded
        let r = parse_nvme_smart_log("nvme0n1", &b).unwrap();
        assert_eq!(r.status(), HealthStatus::Failing);
        b[0] = 0;
        b[160] = 5;
        assert_eq!(parse_nvme_smart_log("x", &b).unwrap().status(), HealthStatus::Warning);
        assert!(parse_nvme_smart_log("x", &b[..100]).is_err());
    }

    #[test]
    fn ioctl_constant_matches_struct_size() {
        assert_eq!(std::mem::size_of::<NvmeAdminCmd>(), 72);
        // _IOWR: dir 3 << 30 | size 72 << 16 | 'N' << 8 | 0x41
        assert_eq!(NVME_IOCTL_ADMIN_CMD, (3 << 30) | (72 << 16) | (0x4E << 8) | 0x41);
    }
}
