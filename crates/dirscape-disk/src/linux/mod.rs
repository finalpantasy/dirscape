//! Linux disk backend.
//!
//! - [`LinuxInventory`]: [`crate::DiskInventory`] + [`crate::RaidStatus`] + [`crate::DiskHealth`]
//!   from `/sys`, `/proc/self/mountinfo`, `/proc/mdstat`, pure-Rust superblock probing, the udev
//!   database, and (when installed) `vgs`/`pvs`, `btrfs`, `zpool`, `smartctl`.
//! - [`LinuxCommandBuilder`]: [`crate::CommandBuilder`] for `sfdisk`, `mkfs.*`, `mount`, `mdadm`,
//!   LVM, btrfs, ZFS.
//! - [`default_elevation`]: root as-is, `pkexec` in a desktop session, else `sudo -n`.
//! - [`manager`]: all of it wrapped in the core [`crate::DiskManager`] (the only way to run a
//!   plan).
//!
//! # Identity and confirmation
//!
//! Disks report the kernel's `device/serial` (or udev `ID_SERIAL_SHORT`, or the `wwid`). A loop
//! device has none, so its serial is [`loop_serial`]: `loop-` + 16 hex digits of the FNV-1a hash
//! of the backing file path. The confirmation the user types for a loop device is the last four
//! of those digits.
//!
//! # Permissions
//!
//! Listing needs no privilege, but labels, partition tables and file system kinds of unmounted
//! devices need read access to the device node; without it those fields come back unknown (and
//! `Raw`/`Unknown` partition styles block `CreatePartition`). NVMe health needs root;
//! `smartctl` usually does too. All changes run through [`crate::Elevation`].

pub mod builder;
pub mod elevation;
pub mod health;
pub mod inventory;
pub mod mounts;
pub mod probe;
pub mod raid;
pub mod smartctl;
pub mod sysfs;

#[cfg(test)]
mod loop_tests;
// The macOS parsers are plain Rust; compile them into the Linux test build so their fixtures run
// in CI and WSL (the real module is `crate::macos`, built only on macOS).
#[cfg(test)]
#[path = "../macos/mod.rs"]
#[allow(dead_code, unused_imports)]
mod macos_parsers;

use std::path::PathBuf;
use std::sync::Arc;

pub use builder::{DEFAULT_MOUNT_ROOT, LinuxCommandBuilder, fstrim_command, partition_node};
pub use elevation::default_elevation;
pub use inventory::{InventoryOptions, LinuxInventory};
pub use sysfs::{Paths, loop_serial};

use crate::actionlog::ActionLog;
use crate::error::{DiskError, Result};
use crate::model::HealthReport;
use crate::runner::{CommandRunner, Elevation, SystemRunner};
use crate::safety::SafetyContext;
use crate::traits::{DiskHealth, DiskInventory, DiskManager};

impl DiskHealth for LinuxInventory {
    fn health(&self, disk: &str) -> Result<HealthReport> {
        if !sysfs::safe_dev_name(disk) || !self.paths.block(disk).exists() {
            return Err(DiskError::NotFound(format!("disk {disk}")));
        }
        if disk.starts_with("loop") || disk.starts_with("md") || disk.starts_with("dm-") {
            return Err(DiskError::Unsupported(format!("{disk} is a virtual device without SMART data")));
        }
        let dev = self.paths.dev.join(disk);
        let dev = dev.to_string_lossy();
        let mut errors = Vec::new();
        if disk.starts_with("nvme") {
            match health::nvme_health(&dev, disk) {
                Ok(r) => return Ok(r),
                Err(e) => errors.push(e.to_string()),
            }
        }
        match health::smartctl_health(self.runner(), &dev, disk) {
            Ok(r) => Ok(r),
            Err(e) => {
                errors.push(e.to_string());
                Err(DiskError::Unsupported(errors.join("; ")))
            }
        }
    }
}

/// A [`DiskManager`] over the real system: [`LinuxInventory`], [`LinuxCommandBuilder`],
/// [`SystemRunner`] and [`default_elevation`]. `data_dir` is the Dirscape data directory (its
/// disk is protected); `log_path` is the action log.
pub fn manager(data_dir: impl Into<PathBuf>, log_path: impl Into<PathBuf>) -> Result<DiskManager> {
    Ok(manager_with(
        LinuxInventory::new(),
        Box::new(SystemRunner),
        default_elevation(),
        SafetyContext::new(data_dir)?,
        ActionLog::new(log_path),
    ))
}

/// Same with every piece supplied (tests, or a caller with its own elevation helper).
pub fn manager_with(
    inventory: LinuxInventory,
    runner: Box<dyn CommandRunner>,
    elevation: Box<dyn Elevation>,
    safety: SafetyContext,
    log: ActionLog,
) -> DiskManager {
    DiskManager::new(
        Box::new(inventory),
        Box::new(LinuxCommandBuilder),
        runner,
        elevation,
        safety,
        log,
    )
}

/// Share one runner between the inventory (health, pools) and the manager.
pub fn shared_runner() -> Arc<dyn CommandRunner> {
    Arc::new(SystemRunner)
}

/// Used by tests and tools that only need the read side.
pub fn inventory() -> impl DiskInventory {
    LinuxInventory::new()
}
