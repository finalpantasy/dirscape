//! macOS disk backend.
//!
//! - [`MacInventory`]: [`crate::DiskInventory`] + [`crate::RaidStatus`] + [`crate::DiskHealth`]
//!   from `diskutil list|info|apfs list|appleRAID list -plist` (parsed with the `plist` crate),
//!   `system_profiler -json` (hardware serials), `hdiutil info -plist` (disk images) and
//!   `lsof` (open files). [`assemble`] turns the parsed output into one [`crate::model::Layout`]
//!   and is a pure function, tested on realistic fixtures on any OS.
//! - [`MacCommandBuilder`]: [`crate::CommandBuilder`] for `diskutil` (`partitionDisk`,
//!   `addPartition`, `eraseVolume`, `eraseDisk`, `resizeVolume`, `apfs resizeContainer|
//!   deleteContainer`, `rename`, `mount`, `unmount`, `appleRAID create|add|remove`).
//! - [`OsascriptElevation`]: one `osascript ... with administrator privileges` prompt per plan.
//! - [`manager`]: all of it wrapped in the core [`crate::DiskManager`], the only way to run a plan.
//!
//! # Identity and confirmation
//!
//! `diskutil` does not report hardware serials, so [`MacInventory`] reads them from
//! `system_profiler`. A disk image has none: its serial is `image-` + 16 hex digits of the FNV-1a
//! hash of the image path (from `hdiutil info`), and the confirmation is the last four of those
//! digits. A disk with neither gets `uuid-<DiskUUID>` when diskutil knows one, else an empty
//! serial, which the safety engine refuses to confirm.
//!
//! # What this module does not do
//!
//! There is no scrub (AppleRAID has none), no unformatted partitions, no resize of anything but
//! APFS and HFS+, and no AppleRAID levels other than mirror, stripe and concatenated.
//! `Format { quick: false }` runs the same `eraseVolume` as a quick format; `diskutil` has no
//! slower variant and the plan shows the command that will run.
//!
//! This file is also compiled into the Linux test build (see `linux/mod.rs`) so the parsers and
//! builders are tested in CI without a Mac, so everything here refers to the core crate through
//! `crate::` and to its own siblings through `super::`.

pub mod builder;
pub mod diskutil;
pub mod elevation;
pub mod health;
pub mod inventory;
pub mod plistx;
/// Shared with the Linux backend: `smartctl --json` decoding. (The Linux test build compiles this
/// module too and reuses the Linux module instead of loading the file twice.)
#[cfg(not(target_os = "linux"))]
#[path = "../linux/smartctl.rs"]
pub mod smartctl;
#[cfg(target_os = "linux")]
pub use crate::linux::smartctl;

#[cfg(test)]
mod tests;

use std::path::PathBuf;

pub use builder::MacCommandBuilder;
pub use elevation::{OsascriptElevation, default_elevation};
pub use inventory::{MacInventory, Snapshot, assemble};

use crate::actionlog::ActionLog;
use crate::runner::{CommandRunner, Elevation, SystemRunner};
use crate::safety::SafetyContext;
use crate::traits::DiskManager;

/// A [`DiskManager`] over the real system: [`MacInventory`], [`MacCommandBuilder`],
/// [`SystemRunner`] and [`default_elevation`]. `data_dir` is the Dirscape data directory (its
/// disk is protected); `log_path` is the action log.
pub fn manager(
    data_dir: impl Into<PathBuf>,
    log_path: impl Into<PathBuf>,
) -> crate::error::Result<DiskManager> {
    Ok(manager_with(
        MacInventory::new(),
        Box::new(SystemRunner),
        default_elevation(),
        SafetyContext::new(data_dir)?,
        ActionLog::new(log_path),
    ))
}

/// Same with every piece supplied (tests, or a caller with its own elevation helper).
pub fn manager_with(
    inventory: MacInventory,
    runner: Box<dyn CommandRunner>,
    elevation: Box<dyn Elevation>,
    safety: SafetyContext,
    log: ActionLog,
) -> DiskManager {
    DiskManager::new(
        Box::new(inventory),
        Box::new(MacCommandBuilder),
        runner,
        elevation,
        safety,
        log,
    )
}
