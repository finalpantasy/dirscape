# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - Unreleased

First public release.

### Added

- Space map: squarified treemap with cushion shading, animated zoom, sunburst view, on-disk or
  apparent size, color by type, age or change.
- Instant search with one query language shared by the UI, the CLI and MCP.
- Live index: per-OS fast scanners (NTFS MFT, macOS getattrlistbulk, Linux statx) and change feeds
  (USN journal, FSEvents, inotify and fanotify), with a folder rescan when a feed cannot continue.
- History: daily directory snapshots and a change log (`ds diff`, `ds timeline`, `ds watch`).
- Cleanup tools: reclaimable-data detectors with safety levels, duplicate finder (size, partial
  hash, BLAKE3), relocate with a link left behind, compression advisor. Every file action is
  logged and can be undone; deletes go to the trash.
- Disk management: `ds disks` (disks, partitions, volumes, health verdict) and `ds raid`. Changes
  show a plan first and run only after a typed confirmation.
- Agent integration: `--agent` compact output, `ds mcp` stdio server with read tools only by
  default, and `ds agent install` for Claude Code and Codex.
- Binaries: `dirscape` and `ds` (CLI), `dirscape-svc` (background service), `dirscape-ui` (GPU UI).
- Release builds for Windows x64, Linux x64, and macOS arm64 and x64.

### Changed

- License is the Apache License 2.0 with the Commons Clause: free to use, change and share, including at work, but not to sell.

[Unreleased]: https://github.com/finalpantasy/dirscape/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/finalpantasy/dirscape/releases/tag/v0.1.0
