//! Agent integration helpers for Dirscape (design feature 12).
//!
//! Pure Rust, no dependency on the main crates, so it can be wired into the CLI later:
//!
//! * [`format`]: token-lean table output (`--agent` / `--compact`, `--fields`, `--offset`) with a
//!   JSON fallback.
//! * [`classify`]: spots expensive recursive listings and size scans in Bash/PowerShell command
//!   strings and returns the equivalent `ds` command.
//! * [`hook`]: the Claude Code `PreToolUse` hook protocol (`ds agent hook`). Warn only, never
//!   blocks.
//! * [`tokens`]: the token estimator used by `ds bench --agent`.

pub mod classify;
pub mod format;
pub mod hook;
pub mod tokens;
