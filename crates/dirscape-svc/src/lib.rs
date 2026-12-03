//! Dirscape engine and service host. Owner: svc-cli agent.
//!
//! * [`engine`]  volumes, scanning, change feeds, persistence and the protocol `Handler`
//! * [`view`]    DTO building and the `top` / `tree` views
//! * [`config`]  `config.toml`
//! * [`roots`]   default roots per OS
//! * [`log`]     the service log
//!
//! The `dirscape-svc` binary wraps this library in the OS service host. The CLI links the same
//! library for its in-process fallback, so a command behaves the same with or without a service.
//!
//! Anti-goal enforced here: the engine never deletes, moves, hashes or reads file contents when
//! built with `allow_content_reads = false` (the service). File actions live in `dirscape-tools`
//! and run in the user's own process.

pub mod config;
pub mod engine;
pub mod log;
pub mod procmem;
pub mod roots;
pub mod view;
pub(crate) mod rescan;
mod volume;

pub use config::Config;
pub use engine::{Engine, EngineOptions, Readiness};
