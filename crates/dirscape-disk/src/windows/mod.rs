//! Windows backend.
//!
//! - Inventory: native Win32 (`PhysicalDriveN` storage IOCTLs, drive layout, volume APIs), plus
//!   `MSFT_Disk` for the `IsSystem` / `IsBoot` flags. Works unelevated.
//! - Health: NVMe health log, ATA SMART, `MSFT_StorageReliabilityCounter`. SMART detail needs
//!   administrator rights; the error or the report's `source` says so.
//! - RAID: Storage Spaces through the Storage cmdlets.
//! - Operations: Storage cmdlets in `powershell.exe -NoProfile -NonInteractive -Command`, run
//!   only through [`crate::DiskManager`] and [`UacElevation`].
//!
//! ```no_run
//! use dirscape_disk::{ActionLog, DiskInventory};
//! let manager = dirscape_disk::windows::manager(
//!     r"C:\path\to\data",
//!     ActionLog::new(r"C:\path\to\data\disk-actions.jsonl"),
//! )
//! .unwrap();
//! let layout = manager.inventory().layout().unwrap();
//! println!("{} disks", layout.disks.len());
//! ```

mod builder;
mod elevate;
mod ffi;
mod health;
mod inventory;
mod raid;

use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub use elevate::UacElevation;

use crate::actionlog::ActionLog;
use crate::error::{DiskError, Result};
use crate::model::{HealthReport, Layout};
use crate::plan::Operation;
use crate::runner::{CommandOutput, CommandRunner, CommandSpec};
use crate::safety::SafetyContext;
use crate::traits::{CommandBuilder, DiskHealth, DiskInventory, DiskManager, RaidStatus};

/// Inventory, health, RAID status and command building for Windows.
#[derive(Debug, Clone)]
pub struct WindowsBackend {
    use_cim: bool,
}

impl Default for WindowsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsBackend {
    /// Full inventory, including the `MSFT_Disk` flags (adds about 1.5 s per snapshot).
    pub fn new() -> Self {
        Self { use_cim: true }
    }

    /// Native calls only. The system disk is still found from the volume holding `%SystemRoot%`.
    pub fn native_only() -> Self {
        Self { use_cim: false }
    }

    /// Is this process running as an administrator?
    pub fn is_elevated() -> bool {
        ffi::is_elevated()
    }

    /// The command for `Optimize-Volume -ReTrim` on a volume. The core has no operation for
    /// TRIM (it changes no data), so callers run it with [`UacElevation`] themselves.
    pub fn retrim_command(&self, volume: &str) -> Result<CommandSpec> {
        builder::retrim(&self.layout()?, volume)
    }
}

impl DiskInventory for WindowsBackend {
    fn layout(&self) -> Result<Layout> {
        // The two PowerShell queries are independent and each takes a second or more.
        let (layout, pools) = std::thread::scope(|s| {
            let pools = s.spawn(raid::read_pools);
            let layout = inventory::scan_layout(self.use_cim);
            (layout, pools.join().ok().and_then(|r| r.ok()))
        });
        let mut layout = layout?;
        if let Some(pools) = pools {
            layout.raid_sets = raid::to_raid_sets(&pools, &layout);
        }
        Ok(layout)
    }
}

impl DiskHealth for WindowsBackend {
    fn health(&self, disk: &str) -> Result<HealthReport> {
        let number = inventory::disk_number(disk)
            .ok_or_else(|| DiskError::NotFound(format!("disk {disk}")))?;
        if !inventory::physical_drive_numbers().contains(&number) {
            return Err(DiskError::NotFound(format!("disk {disk}")));
        }
        let bus = inventory::bus_of(number);
        health::read_health(disk, &bus)
    }
}

impl RaidStatus for WindowsBackend {
    fn raid_sets(&self) -> Result<Vec<crate::model::RaidSet>> {
        let pools = raid::read_pools()?;
        let layout = inventory::scan_layout(false)?;
        Ok(raid::to_raid_sets(&pools, &layout))
    }
}

impl CommandBuilder for WindowsBackend {
    fn build(&self, op: &Operation, layout: &Layout) -> Result<Vec<CommandSpec>> {
        builder::build(op, layout)
    }
}

/// Like [`crate::runner::SystemRunner`] but never opens a console window.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsRunner;

impl CommandRunner for WindowsRunner {
    fn run(&self, cmd: &CommandSpec) -> Result<CommandOutput> {
        let mut child = Command::new(&cmd.program)
            .args(&cmd.args)
            .stdin(if cmd.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(ffi::CREATE_NO_WINDOW)
            .spawn()?;
        if let Some(input) = &cmd.stdin
            && let Some(mut s) = child.stdin.take()
        {
            s.write_all(input.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        Ok(CommandOutput {
            status: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// A [`DiskManager`] wired for Windows: this backend, hidden process runner, UAC elevation and
/// the default refusal rules (`%SystemRoot%`, `%SystemDrive%` and `data_dir` stay safe).
pub fn manager(data_dir: impl Into<PathBuf>, log: ActionLog) -> Result<DiskManager> {
    let backend = WindowsBackend::new();
    Ok(DiskManager::new(
        Box::new(backend.clone()),
        Box::new(backend),
        Box::new(WindowsRunner),
        Box::new(UacElevation::default()),
        SafetyContext::new(data_dir)?,
        log,
    ))
}

#[cfg(test)]
mod tests;
