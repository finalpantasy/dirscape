# Dirscape: design

Name: Dirscape (directory + landscape: your disk as a map you can search). CLI: `dirscape`, short alias `ds`.
Status: design, not yet approved. Date: 2026-12-03.

## Intent

A Rust replacement for both WizTree (where is my space going) and Everything (find any file
instantly). One live index serves both. It is faster, lighter, and better looking than either,
with a frosted-glass UI. The brief is bigger and bolder than the author's past side projects: the demo
should make people stop scrolling.

Why one app: both tools read the same NTFS master file table. WizTree throws its scan away on
exit and rescans every launch; Everything keeps an index but cannot show space. Keeping one
compact index live through the USN change journal gives instant search, an always-current
space map, and history (what changed, when), which neither tool has.

## Goals

1. Cold first index and warm launch both measurably faster than WizTree and Everything on
   the author's own drives. Idle RAM lower than Everything for the same file count.
2. Search results update per keystroke at 10M+ files.
3. Space map stays current without rescans.
4. Every feature works from a CLI with JSON output, and from an MCP server, so agents can use it.
5. The UI is beautiful: native frosted glass on each OS, GPU-drawn, smooth zoom and animation.
6. Windows, macOS, and Linux from the first release (2026-12-03). One codebase; each OS
   gets the fastest scanner and change feed it offers.

## Non-goals

- File content search (full-text inside files). Names, paths, sizes, dates and attributes only.
- Cloud sync, accounts, telemetry.
- Windows 10 visual parity. Windows 10 runs with a plain dark backdrop instead of glass.

## Anti-goals (failure even if it works)

- Heavier than Everything at idle, or a launch the user can feel.
- Any delete or move that can surprise the user: no silent permanent deletes, no deletes run with
  the service's SYSTEM rights.
- Exposing one user's file names to other users on the same PC.
- A web-view UI (Electron, Tauri). It defeats "lighter".
- Cleanup suggestions that break something (deleting a cache an app needs without saying so).

## Constraints

- Language: Rust, stable toolchain.
- Targets: x86_64-pc-windows-msvc (Windows 10/11), aarch64-apple-darwin + x86_64-apple-darwin
  (macOS 13+), x86_64-unknown-linux-gnu (glibc, kernel 5.10+). Every crate must pass
  `cargo check --target` for all four from Windows; prefer pure-Rust dependencies (no C build
  scripts) so cross-checks work without a C cross-toolchain. Linux tests run in WSL Ubuntu.
  macOS is compile-checked locally; real macOS runs happen in CI (GitHub Actions macos runner)
  once the owner approves pushing.
- Privileged access (raw NTFS, fanotify) is optional speed; every OS must work fully unprivileged
  with its fallback.
- Repo lives at `A:\dev\dirscape` (rule: active work lives on A:). Private until the owner decides to
  publish; if published, it goes out under the `finalpantasy` handle with no personal details.
- License: MIT (my call; matches the owner's other public tools).
- Heavy runs (benchmarks, full scans) at BelowNormal priority, one at a time.

## Architecture

Background service + CLI + UI, one shared engine crate, one platform layer.

```
dirscape-svc   Background indexer. Owns the index, runs the scanner and change feed, answers
               queries. Windows: service (LocalSystem). macOS: launchd LaunchAgent (user).
               Linux: systemd user unit; optional system unit for fanotify.
dirscape       CLI (binary `dirscape`, also installed as `ds`). Unprivileged. JSON or table output.
dirscape-ui    Tray/menu-bar app + frosted-glass window. Unprivileged.
ds mcp         MCP server (stdio) subcommand of the CLI.
```

Transport: Windows named pipe ACL'd to the user SID + Administrators; macOS/Linux Unix domain
socket in the user's runtime dir (`$XDG_RUNTIME_DIR`, or `~/Library/Application Support/Dirscape`)
with mode 0600. Same JSON-lines protocol everywhere.

Fallback with no service running: CLI and UI run an in-process engine with the best scanner the
current privileges allow.

### Platform matrix

| | Windows | macOS | Linux |
|---|---|---|---|
| Fast full scan | Raw `$MFT` read (admin); `FSCTL_ENUM_USN_DATA` | `getattrlistbulk` parallel bulk enumeration (APFS/HFS+) | Parallel `getdents64` + `statx` walk (io_uring optional later) |
| Unprivileged scan | Parallel walk (`FindFirstFileEx` large fetch) | Same as fast scan; Full Disk Access unlocks protected folders | Same as fast scan |
| Live changes | USN journal, resumable by USN | FSEvents, resumable by event ID (`sinceWhen`) | fanotify `FAN_REPORT_DFID_NAME` whole-filesystem (root/CAP_SYS_ADMIN); inotify fallback with watch-limit handling; rescan on overflow |
| Live write feed (process) | ETW Kernel-File (admin) | Not available without Endpoint Security entitlement: show file-level changes only | fanotify gives PID (privileged); inotify: file-level only |
| Hard links | MFT `$FILE_NAME` count | `st_nlink` + inode | `st_nlink` + inode |
| Cloud placeholders | Recall/offline attributes | iCloud dataless files (`SF_DATALESS`) count 0 on disk | n/a |
| On-disk size | MFT allocated size | `st_blocks * 512` (APFS clones counted once per clone id when available) | `st_blocks * 512` |
| Frosted glass | DWM Mica Alt / acrylic | `NSVisualEffectView` behind the Metal layer | KDE: KWin blur protocol (Wayland) / `_KDE_NET_WM_BLUR_BEHIND_REGION` (X11); others: translucent tinted fallback |
| Tray + hotkey | Tray icon, Alt+Space | Menu-bar item, Option+Space | Tray (StatusNotifierItem), Super+Space where the compositor allows |
| Trash | Recycle Bin (`IFileOperation`) | Finder trash (`NSFileManager trashItem`) | freedesktop trash spec |
| Relocate link | Directory junction | Symlink | Symlink |
| Compression advisor | NTFS LZX via `compact.exe` | APFS transparent compression (decmpfs) estimate; apply via `ditto --hfsCompression` | btrfs: `btrfs property set compression zstd`; other fs: report only |

### Engine (crate `dirscape-core`, platform-neutral)

**Ingest, NTFS (Windows):** open `\\.\X:`, read `$MFT` directly in large sequential chunks (parse
FILE records, fixups, `$STANDARD_INFORMATION`, `$FILE_NAME`, `$DATA` sizes), parallel parse with
rayon. Fall back to `FSCTL_ENUM_USN_DATA` if raw read fails. Take sizes from MFT: logical size and
allocated size; hard links (multiple `$FILE_NAME`) counted once in totals.

**Ingest, other file systems:** exFAT, FAT32, ReFS, network shares, WSL paths: parallel folder
walk. ReFS uses its USN journal for live updates where supported; others rescan on a schedule
or on demand.

**Live updates:** `FSCTL_QUERY_USN_JOURNAL` + `FSCTL_READ_USN_JOURNAL` per NTFS volume. Apply
create/delete/rename/size changes to the index and to directory totals incrementally. Persist
the last applied USN with the index. On restart, replay from it; if the journal wrapped or its
ID changed, rescan that volume.

**Index layout:** struct-of-arrays, memory-mapped file per volume (memmap2). Per entry: parent
index (u32), name offset into a shared name blob (u32), name length (u16), flags/attributes,
logical size (u64), allocated size (u64), modified/created time (u64), MFT reference. Directory
aggregate sizes stored alongside. Target under 64 bytes per file plus names. Names stored once
in a blob; case-folded copy for search.

**Search:** substring via memchr/SIMD over the case-folded name blob, parallel across chunks;
trigram index for regex and fuzzy queries; filters evaluated on columns. Results stream in
order of a relevance score (exact name > prefix > substring > path match), capped and paged.

**Query language** (shared by CLI, UI, MCP):
`report ext:pdf size:>10mb modified:<7d in:A:\dev !node_modules dupe: path:"\target\" regex:^a.*z$`

**Cloud placeholders:** files marked online-only (recall-on-access / offline attributes) count
0 bytes on disk and show a cloud badge. Logical size is still shown.

### Features

1. **Space map.** GPU squarified treemap with cushion shading, smooth animated zoom, and a
   sunburst view you can switch to. Hover shows path and size; click drills in. Toggle logical vs
   on-disk size. Color by type, by age, or by "changed since".
2. **Instant search.** Main window search plus a global-hotkey popup (default Alt+Space,
   configurable) on frosted glass. Spacebar preview: images, video frame, text/code, archive
   listing, folder summary.
3. **Disk time machine.** Daily snapshot of directory totals (directory level, not per file, to
   stay small) plus a rolling log of USN events (default retention 30 days, size-capped).
   Views: "What changed since <date>", a diff tree sorted by growth, and a timeline scrubber
   that animates the treemap between snapshots. CLI: `ds diff --since 7d`.
4. **Live write feed.** What is being written right now: file, process, bytes/sec. Files and
   changes from USN; process and byte counts from ETW kernel file I/O events (service only).
5. **Smart cleanup.** Detectors for known reclaimable data: Rust `target/`, `node_modules`,
   Python venvs and caches, Godot `.godot/` import cache, shader caches (NVIDIA/AMD/DirectX/Steam),
   Docker/WSL virtual disks (report only, never delete), Windows Update and temp leftovers,
   old installers in Downloads. macOS adds Xcode DerivedData, iOS simulators and device support,
   `~/Library/Caches`, Homebrew cache. Linux adds `~/.cache`, journald logs (report only), unused
   Flatpak runtimes, package-manager caches (report only). Each finding shows size, a safety level (safe / rebuildable /
   review), and what deleting costs ("rebuilds on next cargo build"). Detectors are data files,
   easy to add.
6. **Duplicate finder.** Group by size (free from the index), then 64 KB head+tail hash, then
   full BLAKE3. Hard links are not duplicates. Results support keep-newest / keep-in-folder rules.
7. **Relocate.** Move a folder to another drive (default use: cold data from A: to K:),
   optionally leaving a directory junction so paths keep working. Verify by hash before deleting
   the source. Fully logged and undoable.
8. **Compression advisor.** Per folder, estimate savings from NTFS LZX (compact.exe) by sampling
   files; apply on request.
9. **Action log and undo.** Every delete, move, relocate, and compress goes in a log. Deletes go
   to the Recycle Bin by default; permanent delete is a separate, confirmed action. All file
   actions run in the user's own unprivileged process, never in the service.
10. **CLI.** `ds search`, `ds top [path]`, `ds tree`, `ds diff`, `ds dupes`,
    `ds clean`, `ds watch` (live feed), `ds relocate`, `ds bench`, `ds mcp`.
    `--json` everywhere, stable schema, documented.
11. **MCP server.** Read tools by default (search, top, diff, dupes, cleanup findings, live
    feed snapshot). Write tools (delete to Recycle Bin, relocate) off by default and gated
    behind a config flag, returning a preview first.
12. **Agent integration (2026-12-03).** Make Dirscape the cheapest way for Claude Code,
    Codex and other agents to answer file and space questions.
    - **Token-lean output:** `--agent` (alias `--compact`) output mode on every command: TSV-like
      lines, paths relative to the query root, human sizes, no decoration, default limit 20,
      a one-line footer with total matches and how to page (`+180 more: --offset 20`).
      `--fields name,size,mtime` to pick columns. Same shape from MCP tools (short text, not
      verbose JSON) with an optional `format: "json"`.
    - **Skill:** `integrations/skills/dirscape/SKILL.md` (Agent Skills format: frontmatter
      `name` + `description`, works for Claude Code and Codex), teaching when to reach for `ds`
      instead of recursive `ls`/`find`/`Get-ChildItem`/`du`/`grep -r --files`, with the cheapest
      command for each common question and the query syntax. Installer: `ds agent install`
      copies it to `~/.claude/skills/dirscape` and `~/.agents/skills/dirscape` (asks first,
      `--yes` to skip).
    - **Claude Code plugin:** `integrations/claude-plugin/` with plugin.json bundling the skill
      and the `ds mcp` server.
    - **Codex:** an `AGENTS.md` snippet and a `config.toml` `[mcp_servers.dirscape]` snippet;
      `ds agent install --codex` appends it after showing the diff.
    - **Optional hook:** a Claude Code PreToolUse hook script that spots expensive recursive
      listings/size scans in Bash/PowerShell commands and suggests the `ds` equivalent (warn
      only, never blocks). Off unless installed.
    - **Proof:** `ds bench --agent` measures output bytes and estimated tokens for a fixed set of
      agent questions (largest folders, find file by name, what grew this week, dupes) versus
      the usual shell commands, written to bench-results/agent-tokens.md.
13. **Disk management (2026-12-03).** One place for the disks themselves, not just files.
    - **Inventory:** physical disks (model, serial, bus, size, SSD/HDD, partition style), partitions,
      volumes, file systems, mount points/drive letters, free space; clicking a volume opens its
      space map. CLI `ds disks`, `ds disk <id>`.
    - **Health:** SMART / NVMe health log (temperature, wear %, power-on hours, reallocated and
      pending sectors, media errors, predicted failure), recorded daily into the time machine so
      trends and early warnings show ("wear +4% this month"). Tray alert on degradation.
    - **Partition and format:** create, delete, resize, format (NTFS/exFAT/FAT32/ReFS;
      APFS/HFS+/exFAT; ext4/xfs/btrfs/exFAT/vfat), label, mount/unmount, assign drive letters,
      convert MBR/GPT when empty.
    - **RAID and pools:** status, create, add/replace member, rebuild progress, scrub:
      Windows Storage Spaces; macOS AppleRAID and APFS containers; Linux mdadm, LVM, btrfs and
      ZFS (when installed). Degraded arrays raise an alert.
    - **Speed and surface tests:** sequential/random read/write benchmark on a temp file
      (non-destructive), read-only surface scan for unreadable sectors, TRIM/optimize trigger.
    - **Later in the same wave:** secure erase (NVMe format/sanitize, ATA secure erase),
      disk image backup/restore and cloning.

    **How it executes:** read paths use native APIs directly (Windows IOCTL_STORAGE_QUERY_PROPERTY,
    NVMe health log, MSFT_Disk/MSFT_StorageSpace via WMI; macOS IOKit + `diskutil list -plist`;
    Linux sysfs, `/proc/mdstat`, ioctls, optional `smartctl --json` when present). Destructive
    operations are carried out by the OS's own tools (Windows Storage PowerShell cmdlets or
    diskpart scripts, `diskutil`, `parted`/`sfdisk`/`mkfs.*`/`mdadm`/`lvm`/`btrfs`), which are
    the most-tested paths on each OS. Dirscape builds the plan, shows it, runs it, and verifies
    the result.

    **Safety rules (anti-goal: never destroy the wrong disk):**
    - Every destructive action is plan, then confirm, then run. The plan lists the exact disk
      (model, serial, size), every partition and volume that will be lost with its used bytes,
      and the exact commands.
    - Confirmation means typing the disk's last 4 serial characters (or volume label). No
      blanket "yes to all". The CLI requires `--confirm <serial-tail>`; there is no `--force`
      that skips it.
    - Refused outright: the boot/system disk, the disk holding the running OS or the Dirscape
      index, and any disk with in-use mounted volumes until they are unmounted by the user.
    - Elevation per action through a short-lived helper (UAC prompt / macOS authorization
      dialog / pkexec or sudo). The always-on background service never performs disk writes.
    - Agents and MCP: disk tools are read-only (inventory, health, RAID status, benchmarks).
      Partition, format, RAID changes and erase are never exposed to MCP or `--agent` automation.
    - Every disk action goes in the action log with before/after layouts.
    - Tests for destructive paths run only against throwaway virtual disks: Linux loop devices
      in WSL (passwordless sudo is available there), Windows VHDX and macOS `hdiutil` images in
      CI or an elevated manual run.

### UI

- Native window via winit; UI drawn with wgpu; text with cosmic-text/glyphon. No web view.
- Frosted glass: DWM system backdrop (acrylic for popup, Mica Alt for main window) via
  `DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE)`, plus in-app layered translucent panels
  with blur where content sits over the treemap.
- Dark-first, light theme supported, follows system. Accent from system accent color.
- Tray icon; main window and popup open instantly because the index already lives in the
  service.
- Visual direction: calm, glassy, high-contrast type, motion that explains (zoom into the
  folder you clicked), no gimmicks. Mockups get approved before the UI milestone is built.

## Build order

1. **Engine + CLI + benchmark.** Service, MFT reader, index, USN tailing, search, `top`,
   `tree`, `--json`, `ds bench`. Exit check: benchmark beats WizTree and Everything on
   the author's C: and A: (cold index time, warm launch, idle RAM, search latency p50/p99).
2. **UI.** Tray, main window with treemap and search, hotkey popup, preview, glass.
3. **History.** Snapshots, diff, timeline scrubber, live write feed (ETW).
4. **Tools.** Cleanup detectors, duplicates, relocate, compression advisor, action log/undo.
5. **MCP + release prep.** MCP server, installer (MSI or signed setup), docs, polish.

## How we know it's right

- `ds bench` runs the same scenarios against Dirscape, WizTree CLI export, and Everything
  (`es.exe`), recording wall time and peak/idle working set. Results committed per milestone.
- Correctness: index totals cross-checked against `fsutil volume diskfree` and WizTree's
  totals on the same volume (within a stated tolerance for metadata files); search results
  cross-checked against Everything for a fixed query set.
- Live accuracy: scripted create/rename/delete storms, then compare index to a fresh scan.
- Safety: tests that relocate and delete never run in the service and always hit the log.

## Calls made after review (calls made without a further round of questions)

1. **Single user in v1.** The service serves one user only. `dirscape-svc install` records the SID of
   the interactive user (from the logged-on session that launched the elevated install, falling
   back to the current token user). The pipe DACL allows that SID plus Administrators. Other
   users get access denied. Multi-user filtering is out of scope.
2. **Benchmark gate.** Record four metrics: cold index time (start to first query answerable),
   warm launch (process start to first result), idle working set at equal file count, search
   latency p50/p99 over a fixed query set. Pass = win cold index, idle RAM, and search p50;
   warm launch within 1.25x of Everything. Competitors are optional adapters: skipped with a
   logged note when not installed (WizTree is not installed on the development PC today; Everything is,
   without `es.exe`).
3. **Service vs fallback.** One writer per index file, enforced by an exclusive file lock. The
   service stores its index under `%ProgramData%\Dirscape`. The in-process fallback stores its own
   under `%LocalAppData%\Dirscape` and runs only when the service pipe is unreachable. The
   unelevated walk scanner persists its index the same way but has no journal; it rescans on
   launch when older than a configurable age.
4. **Files the user cannot read.** The index shows them (single user, see 1). Actions that need
   content (hash, relocate, compress, delete) run in the user's process; failures are skipped and
   listed in the result, never retried with service rights.
5. **Cloud placeholders.** On-disk size = 0 when any of RECALL_ON_DATA_ACCESS, RECALL_ON_OPEN, or
   OFFLINE attributes is set; otherwise the MFT allocated size. Hydrated files count normally.
6. **Tolerance.** Index total of allocated bytes within 1% of `fsutil volume diskfree` used bytes
   after excluding NTFS metadata files. MFT-resident data counts 0 allocated bytes.
7. **Demo.** The UI is built in the same push as the engine, not gated behind the benchmark.
8. **Admin for tests.** Dev sessions may run unelevated. The MFT parser must be testable with
   synthetic and captured FILE records; live MFT/USN runs are a manual elevated check.

9. **Index paths on macOS/Linux.** Service and fallback both run as the user there, so one index
   location: `~/Library/Application Support/Dirscape` (macOS), `$XDG_DATA_HOME/dirscape` (Linux),
   still one writer per file via an exclusive lock.
10. **Platform code layout.** `dirscape-scan` holds every scanner and change feed behind
    `cfg(target_os)` modules (`windows/`, `macos/`, `linux/`, `walk/` portable). `dirscape-sys`
    holds the other OS seams (IPC transport, trash, links, compression, tray/hotkey helpers) so
    tools and UI stay platform-neutral.

## Left to the builder

- Exact crate choices beyond those named, pipe protocol encoding, index file versioning.
- Treemap layout details and shading math.
- Installer technology.
- Default hotkey if Alt+Space conflicts.
- Snapshot storage format.
