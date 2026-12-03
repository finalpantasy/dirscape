//! OS seams for Dirscape. Owner: sys agent.
//!
//! Everything platform-specific that is NOT scanning lives here, so `dirscape-tools`,
//! `dirscape-proto`, the service, the CLI and the UI stay platform-neutral. Each module exposes
//! one portable API (below); per-OS code is in `windows.rs` / `macos.rs` / `linux.rs` (or
//! `unix.rs`) next to it, selected with `cfg(target_os)`. Signatures are stable (additions only). Pure helpers (plist/unit rendering, path math) are
//! compiled and unit-tested on every OS.
//!
//! * [`dirs`]        data/config/log/runtime directories per OS
//! * [`ipc`]         local IPC transport: named pipe with DACL (Windows) / Unix socket 0600
//! * [`trash`]       move to Recycle Bin / Finder trash / freedesktop trash, and restore
//! * [`link`]        directory junction (Windows) / symlink (Unix) for Relocate
//! * [`compression`] compression advisor and apply (NTFS LZX, APFS decmpfs, btrfs zstd)
//! * [`service`]     install/start/stop the background service (Windows service, launchd, systemd)

pub mod compression;
pub mod dirs;
pub mod error;
pub mod ipc;
pub mod link;
pub mod securedir;
pub mod service;
pub mod trash;
mod util;

pub use error::{Result, SysError};
