# Contributing to Dirscape

Thanks for helping. Bug reports, fixes and focused features are welcome.

By contributing you agree that your contribution is licensed under the project license
(Apache License 2.0 with the Commons Clause, see `LICENSE`).

## Build

Stable Rust 1.89 or newer.

```
cargo build --workspace --release
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets
```

On Linux the UI crate needs `pkg-config libxkbcommon-dev libwayland-dev libx11-dev libxcb1-dev
libxi-dev libgl1-mesa-dev`. Every dependency is pure Rust, so you can cross-check other targets
from one machine: `cargo check --workspace --all-targets --target <triple>`.

## Test

- `cargo test --workspace` must pass on your OS. CI runs Windows, macOS and Linux.
- Linux behavior can be tested from Windows through WSL: run `cargo test --workspace` inside
  the WSL distro, on a checkout under the Linux file system (not `/mnt/c`), because inotify,
  fanotify and statx behave differently on the mounted Windows drive.
- Features that need administrator or root (raw MFT, USN journal, fanotify, partitioning) must
  have a test that runs without privileges, and the privileged path should be described in the PR.
- Add a test with each bug fix or feature.

## Safety rules for disk operations

These are not negotiable and a PR that weakens them will not be merged.

1. Every operation that changes a disk, partition, volume, RAID set or file goes through the plan
   and confirm flow: build a plan, show it, run only after the typed confirmation. No flag, config
   option, env var or code path may skip it.
2. Deletes go to the trash and every file action is written to the action log so it can be undone.
3. Destructive operations (delete, move, format, partition, RAID changes, compression, relocate)
   are never exposed through MCP or the agent hooks. `ds mcp` serves read tools only by default;
   anything that writes stays behind explicit config and still uses plan and confirm.
4. Safety checks live in `dirscape-disk` and `dirscape-tools`. Do not duplicate or bypass them in
   the CLI, the UI or the service.
5. Never run a destructive test against a real disk. Use temp directories and the fake backends.

## Pull requests

- Keep a PR to one change. Describe what and why, and how you tested it.
- Run `cargo fmt --all` and `cargo clippy --workspace --all-targets` first.
- Update `CHANGELOG.md` under `Unreleased` for user-visible changes.
- Do not add dependencies that need a C build script without discussing it in an issue first.

## Reporting problems

Use the issue templates. For security problems, follow `SECURITY.md` and do not open a public
issue.
