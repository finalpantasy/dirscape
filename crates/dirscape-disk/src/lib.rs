//! Platform-neutral heart of Dirscape disk management (design feature 13).
//!
//! # What lives here
//!
//! - [`model`]: what a disk, partition, volume, health report and RAID set look like, the same on
//!   every OS. A [`model::Layout`] is one consistent snapshot of all of them.
//! - [`traits`]: what a per-OS backend implements: [`DiskInventory`], [`DiskHealth`],
//!   [`RaidStatus`], and a [`CommandBuilder`] that turns an [`Operation`] into the OS tool
//!   invocations. [`DiskOps`] (plan, then execute) is implemented once, here, by
//!   [`DiskManager`], so no backend can skip the safety engine.
//! - [`plan`]: [`Plan`], [`Operation`], [`Loss`] and plan rendering.
//! - [`safety`]: the refusal rules and confirmation matching.
//! - [`runner`]: [`CommandRunner`] (real or fake) and the [`Elevation`] hook.
//! - [`actionlog`]: JSON-lines action log with before/after layouts.
//! - [`bench`]: non-destructive temp-file benchmark.
//! - [`surface`]: read-only surface scan.
//! - `windows`, `macos`, `linux`: backend stubs, compiled only on their OS.
//!
//! # The safety contract (anti-goal: never destroy the wrong disk)
//!
//! 1. Every change is plan, then confirm, then run. [`DiskOps::plan_format`] and friends return a
//!    [`Plan`] that names the target disk (model, serial, size), every partition and volume that
//!    will be lost with its used bytes, and the exact commands (program and arguments).
//! 2. [`DiskOps::execute`] takes the plan and a [`Confirmation`]. The confirmation must equal the
//!    last 4 characters of the target disk's serial (or the volume label for volume-only
//!    operations). There is no bypass flag anywhere in this crate.
//! 3. Refused outright, at plan time and again at execute time against a fresh inventory: the
//!    system disk, the boot disk, any disk holding the running OS or the Dirscape data directory,
//!    and any disk with an in-use mounted volume. A destructive operation is also refused while
//!    any volume it would destroy is still mounted.
//! 4. At execute time the plan is rebuilt from a fresh inventory. If the target disk's identity,
//!    the loss list or the commands differ from the plan that was shown, execution is refused, so a
//!    swapped disk or an edited plan cannot run.
//! 5. The elevated run re-identifies every target disk immediately before its first write (by
//!    `/dev/disk/by-id` or loop backing file on Linux, disk UUID or image file on macOS, disk
//!    number plus serial on Windows) and stops if the disk changed while elevation was pending.
//! 6. A success report is not trusted on its own: the inventory is read again and the expected
//!    change must be visible, or execute returns [`DiskError::OutcomeUnverified`].
//! 7. Every execute call writes JSON lines to the action log: a `begin` record with the layout
//!    before, then an `end` record with the layout after and every command's result (or a
//!    `refused` record with the reason).
//!
//! Agents and MCP must only ever see the read-only traits ([`DiskInventory`], [`DiskHealth`],
//! [`RaidStatus`], [`bench`]). [`DiskOps`] is for the interactive CLI and UI only.

pub mod actionlog;
pub mod bench;
pub mod error;
pub mod hints;
mod io_util;
pub mod model;
pub mod plan;
pub mod runner;
pub mod safety;
pub mod surface;
pub mod system;
pub mod traits;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

pub use actionlog::ActionLog;
pub use error::{DiskError, Refusal, Result};
pub use model::*;
pub use plan::{ConfirmKind, Confirmation, Loss, Operation, Plan, Scope, TargetDisk};
pub use runner::{CommandOutput, CommandRunner, CommandSpec, Elevation, RecordingRunner};
pub use safety::SafetyContext;
pub use traits::{
    CommandBuilder, DiskHealth, DiskInventory, DiskManager, DiskOps, ExecutionReport, RaidStatus,
};
