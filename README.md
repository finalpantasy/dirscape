<div align="center">

<img src="assets/social-preview.png" alt="Dirscape: see where your disk space went, find any file in milliseconds" width="820">

# Dirscape

**Disk space analyzer and instant file search for Windows, macOS and Linux.**
A treemap of your drives like WizTree, search-as-you-type like Everything, one live index behind both,
plus a fast CLI and an MCP server for AI coding agents. Written in Rust.

[![CI](https://github.com/finalpantasy/dirscape/actions/workflows/ci.yml/badge.svg)](https://github.com/finalpantasy/dirscape/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/finalpantasy/dirscape?include_prereleases&sort=semver)](https://github.com/finalpantasy/dirscape/releases)
[![License: Apache 2.0 + Commons Clause](https://img.shields.io/badge/license-Apache%202.0%20%2B%20Commons%20Clause-blue)](LICENSE)
![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-informational)
![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange)

[Install](#install) · [Quick start](#quick-start) · [The app](#the-app) · [CLI](#the-cli) · [AI agents](#ai-coding-agents-claude-code-codex-antigravity-mcp) · [Disks](#disks-health-and-raid) · [Benchmarks](#benchmarks) · [FAQ](#faq)

</div>

<br>

![Dirscape treemap of C:\Windows: 41 GB in 408,000 items, colored by file type](docs/screens/treemap-windows.png)

<sub>A real render of `C:\Windows`: 408,000 items, colored by file type, with the largest files listed on the right.</sub>

## Why Dirscape

- **See where the space went.** A squarified treemap and a sunburst, sized on disk or by apparent
  size, colored by type, age or recent change. Click into a folder to zoom.
- **Find any file in milliseconds.** One query language everywhere: `report ext:pdf size:>10mb modified:<7d`.
  Results update on every keystroke, from the index, without touching the disk.
- **Stays current by itself.** Each OS uses its own change feed (NTFS USN journal, FSEvents, inotify
  or fanotify), so the map and search keep up without rescans.
- **Cleans up safely.** It finds rebuildable build output (`target/`, `node_modules`, caches),
  duplicates (size, then partial hash, then BLAKE3) and folders worth moving. Deletes go to the
  trash, and every action can be undone.
- **Checks your disks.** SMART and NVMe health, RAID sets and storage pools, partitions and volumes.
  Any change shows a plan first and needs a typed confirmation.
- **Saves AI agents a lot of reading.** `--agent` output and the MCP server answer file questions in
  14x to 125x fewer tokens than `find`, `du` and `ls` ([measured](bench-results/agent-tokens.md)).
- **No admin needed.** Everything works unprivileged. Admin or root only makes scans faster
  (raw `$MFT` read on NTFS) and live feeds more detailed.

## Install

### Package managers

| Tool | Command | Installs |
|---|---|---|
| Scoop (Windows) | `scoop install https://raw.githubusercontent.com/finalpantasy/dirscape/main/packaging/scoop/dirscape.json` | all four programs, Start menu entry |
| winget (Windows) | `winget install finalpantasy.Dirscape` | all four programs (works once the package is accepted into winget) |
| Homebrew (macOS, Linux) | `brew tap finalpantasy/dirscape https://github.com/finalpantasy/dirscape` then `brew install dirscape` | all four programs, no quarantine step |
| Cargo (any system) | `cargo install --git https://github.com/finalpantasy/dirscape --locked dirscape-cli` | `ds` and `dirscape` only, built from source |

### Download a release

Grab the archive for your system from [Releases](https://github.com/finalpantasy/dirscape/releases).
Each one holds `ds` (the CLI), `dirscape` (the same CLI, long name), `dirscape-ui` (the app) and
`dirscape-svc` (the optional background service).

| System | Archive |
|---|---|
| Windows 10/11, x64 | `dirscape-<version>-x86_64-pc-windows-msvc.zip` |
| macOS, Apple silicon | `dirscape-<version>-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `dirscape-<version>-x86_64-apple-darwin.tar.gz` |
| Linux, x64 | `dirscape-<version>-x86_64-unknown-linux-gnu.tar.gz` |

Every release also has a `SHA256SUMS` file.

<details open>
<summary><b>Windows</b></summary>

1. Unzip the archive to a folder such as `C:\Tools\dirscape`.
2. Add that folder to your `PATH`: Start, type "environment variables", Edit the system environment
   variables, Environment Variables, select `Path` under your user, Edit, New, paste the folder.
3. Open a new terminal and run `ds --version`.
4. Start the app with `dirscape-ui`. It sits in the tray; press **Alt+Space** for quick search (Ctrl+Alt+Space if another app holds Alt+Space).

</details>

<details>
<summary><b>macOS</b></summary>

```sh
tar -xzf dirscape-*-apple-darwin.tar.gz
sudo mv dirscape-*/ds dirscape-*/dirscape dirscape-*/dirscape-ui dirscape-*/dirscape-svc /usr/local/bin/
# The binaries are not notarized yet. Clear the download quarantine once:
xattr -d com.apple.quarantine /usr/local/bin/ds /usr/local/bin/dirscape /usr/local/bin/dirscape-ui /usr/local/bin/dirscape-svc
ds --version
```

Quick search is **Option+Space**. To index protected folders, give `dirscape-svc` (or your terminal)
Full Disk Access in System Settings, Privacy & Security.

</details>

<details>
<summary><b>Linux</b></summary>

```sh
tar -xzf dirscape-*-x86_64-unknown-linux-gnu.tar.gz
install -m 755 dirscape-*/{ds,dirscape,dirscape-ui,dirscape-svc} ~/.local/bin/
ds --version
```

The app needs the usual window-system libraries (`libxkbcommon` and Wayland or X11). Quick search
is **Alt+Space**. Glass blur works on KDE; other desktops get a tinted window.

</details>

### Build from source

Stable Rust 1.89 or newer. Every dependency is pure Rust.

```sh
git clone https://github.com/finalpantasy/dirscape
cd dirscape
cargo build --workspace --release      # binaries land in target/release
cargo install --path crates/dirscape-cli   # optional: put ds and dirscape on your PATH
```

## Quick start

1. **Look at a folder.** `ds top` lists the biggest files and folders under the current folder. The
   first run indexes the folder in-process and saves the index; later runs reuse it.
2. **Search.** `ds search "ext:log size:>50mb"`.
3. **Find space to free.** `ds clean ~/dev` lists rebuildable output. Nothing is deleted until you add `--delete`.
4. **Open the app.** `dirscape-ui` shows the treemap. Click a folder to zoom, Space to preview, Backspace to go up.
5. **Optional: install the background service** (below). The CLI and app then answer instantly for
   every volume, and history (`ds diff`, `ds timeline`) starts recording.

<img src="docs/screens/cli/top.png" alt="ds top crates -n 8: the largest folders with size, share and file count" width="760">

## The app

`dirscape-ui` is a GPU-drawn window (wgpu) with a frosted-glass backdrop: Mica on Windows 11,
vibrancy on macOS, KDE blur on Linux. There is no web view.

| Treemap and preview | Sunburst |
|---|---|
| ![Treemap with a file preview panel and search results](docs/screens/search.png) | ![Sunburst view of a source tree](docs/screens/sunburst.png) |
| **Quick search popup** (Alt+Space / Option+Space) | **Light theme** |
| ![Quick search popup with a code preview](docs/screens/popup.png) | ![Treemap in the light theme](docs/screens/light.png) |

| Key | Action |
|---|---|
| Ctrl+F (Cmd+F) | Focus search |
| Enter | Open a folder, or reveal a file in Explorer / Finder |
| Space | Preview the selected file (text, images, folder summary) |
| Backspace, Alt+Up | Go up a folder |
| Alt+Left | Back |
| Ctrl+D (Cmd+D) | Disks panel |
| Ctrl+R (Cmd+R) | Rescan |

Every screenshot here is a real frame from the app, rendered with
`dirscape-ui --render-png out.png --path <folder>` (see `dirscape-ui --help`).

## The CLI

`ds` and `dirscape` are the same program. Every command works without the service: it indexes the
folder you are in (or `--root`) and keeps that index for the next run.

<img src="docs/screens/demo.gif" alt="ds search answering in 0.3 ms, then ds organize previewing, moving 11 downloads into type folders, and ds undo putting them back" width="760">

```sh
ds search "report ext:pdf size:>10mb"   # find files and folders
ds top ~/dev                            # biggest files and folders
ds tree ~/dev --depth 2                 # folder tree with sizes
ds clean ~/dev                          # reclaimable build output and caches
ds dupes ~/Downloads                    # duplicate files
ds diff --since 7d                      # what grew or appeared (estimated from file times until history exists)
ds watch                                # live feed of file writes
ds relocate ~/big-folder /mnt/data      # move a folder to another drive, leave a link behind
ds organize ~/Downloads --by type       # preview sorting into Images, Documents, ...; --apply to move
ds undo                                 # list logged actions and undo one
```

<img src="docs/screens/cli/search.png" alt="ds search with a size filter, sorted by size" width="760">

<img src="docs/screens/cli/clean.png" alt="ds clean: 26.5 GB of Rust build output that rebuilds on the next cargo build" width="760">

Output modes: human tables by default, `--json` for scripts (schema in [`docs/cli.md`](docs/cli.md)),
`--agent` for language models. `--logical` switches from on-disk to apparent size.

### Query language

Terms separated by spaces mean AND, `|` means OR, `!` means NOT, parentheses group.

| Query | Finds |
|---|---|
| `readme` | Names containing "readme" (case-insensitive) |
| `*.log !path:node_modules` | Log files outside any `node_modules` |
| `ext:jpg;png size:>5mb` | Large images |
| `modified:<7d in:~/projects` | Anything changed this week under a folder |
| `type:dir name:target depth:<=3` | `target` folders near the top |
| `regex:^IMG_\d{4}\.` | Regex on the name |
| `attr:h` | Hidden files |
| `dupe: size:>100mb` | Big files that share a size with another file |

Full reference: [`docs/cli.md`](docs/cli.md#query-language).

## AI coding agents: Claude Code, Codex, Antigravity, MCP

Agents tend to answer file questions with `find`, `ls -R`, `du` or `Get-ChildItem -Recurse`. Those
walk the disk and print long, absolute paths. Dirscape answers from the index in compact form.

<img src="docs/screens/cli/agent.png" alt="ds search with --agent: tab-separated rows, relative paths, a paging footer" width="760">

- `--agent` (alias `--compact`): tab-separated rows, relative paths, 20 rows by default and a
  footer that says how to get the next page.
- `ds mcp`: an MCP server on stdio with 10 read-only tools: `search`, `top`, `diff`, `dupes`,
  `cleanup_findings`, `live_feed_snapshot`, `disks`, `disk_health`, `raid_status` and
  `organize_suggest`. No MCP tool can change a disk.
- File moves for agents: with `allow_writes = true` under `[mcp]` in the config file, `move_files`,
  `trash_delete` and `relocate` appear. Each one previews first and acts only when called again
  with the single-use token from the preview. An agent can find files with `search`, propose a
  layout, show you the plan, and move everything in one call; `ds undo` puts it all back.
- `ds agent install`: installs the skill for Claude Code, Codex and Google Antigravity, the Claude
  Code hook, and the Codex and Antigravity MCP entries (`--claude`, `--codex`, `--antigravity` pick
  one). It shows every change first, backs up files it replaces, and asks before writing.
- `ds agent hook`: a Claude Code PreToolUse hook. When an agent is about to run a recursive `find`,
  it suggests the matching `ds` command. It never blocks.

Manual setup: copy `integrations/skills/dirscape/` into `~/.claude/skills/`, `~/.agents/skills/` or
`~/.gemini/config/skills/`,
load `integrations/claude-plugin` as a Claude Code plugin, or run `claude mcp add dirscape -- ds mcp`.

**Token savings, measured** with `ds bench --agent` on the same questions answered both ways:

| Machine | Questions | Dirscape | Shell commands | Fewer tokens |
|---|---:|---:|---:|---:|
| Linux (WSL), `/usr` | 5 | 1,098 | 15,475 | 14.1x |
| Windows, 4.6 M-file dev drive | 3 | 1,360 | at least 170,148 | at least 125x |

Details per question: [`bench-results/agent-tokens.md`](bench-results/agent-tokens.md).

## Disks, health and RAID

```sh
ds disks                       # every disk: model, size, bus, partition style, role, volumes
ds disk health                 # SMART / NVMe health of every disk
ds disk PhysicalDrive1         # one disk: partitions, volumes, health
ds raid                        # RAID sets and storage pools, member states, rebuild progress
ds disk bench D:               # sequential and random speed, in a temp file on the volume
ds disk scan PhysicalDrive1    # read-only surface scan for unreadable ranges
```

<img src="docs/screens/cli/disks.png" alt="ds disks: seven drives with model, size, type, partition style and volumes" width="900">

<img src="docs/screens/cli/health.png" alt="ds disk health: NVMe temperature, wear, power-on hours and media errors" width="900">

The app has the same view under **Disks** (Ctrl+D). It only reads: for the selected disk it shows
the `ds disk ...` commands you would run.

![Disks panel showing a demo machine with a degraded mirror rebuilding](docs/screens/disks.png)

<sub>This screenshot uses the built-in demo machine (`--demo-disks`) so it can show a degraded RAID mirror.</sub>

### Changing a disk: plan, confirm, run

```sh
ds disk format E: --fs ntfs               # prints the plan: what will be erased, the exact commands
ds disk format E: --fs ntfs --confirm 21B1  # runs it; 21B1 is the last 4 characters of the disk serial
```

Operations: `partition create|delete|resize`, `format`, `label`, `mount`, `unmount`, `letter`
(Windows), `convert` (MBR or GPT, blank disk), `raid-create`, `raid-add`, `raid-replace`, `raid-scrub`.

- The plan names the disk (model, serial, size), every partition and volume that would be lost with
  its used space, and the exact OS commands.
- Nothing runs without `--confirm` and the serial tail (the volume label for label and mount
  changes). There is no `--force`. `--agent`, `--json` and MCP cannot run changes.
- The system disk, the boot disk, the disk that holds Dirscape's data and any disk with a volume in
  use are refused.
- Right before running, Dirscape rebuilds the plan from a fresh inventory and stops if anything
  changed. It then asks for elevation (UAC, `sudo` or macOS authorization) for that one change.

## Background service (optional)

The service keeps one index per volume up to date, answers the CLI and the app instantly, and
records history for `ds diff` and `ds timeline`. It never deletes, moves or hashes files.

| System | Install | What it sets up |
|---|---|---|
| Windows | `dirscape-svc install` (elevated) | A delayed-start Windows service; its pipe only accepts your account and Administrators |
| macOS | `dirscape-svc install` | A LaunchAgent started with `launchctl` |
| Linux | `dirscape-svc install` | A systemd user unit; run `loginctl enable-linger` to keep it after logout |

`dirscape-svc status | start | stop | uninstall`, or `dirscape-svc run --console` in the foreground.

## Benchmarks

### Against Everything, from the command line

Same folder (`A:\dev`, 4,613,067 entries), both tools answering from a running index, whole-process
time measured with `hyperfine` (30 runs). Match counts were identical.

| Query | `ds` | Everything `es.exe -path` |
|---|---:|---:|
| `readme` | 14.7 ms | 1,111 ms |
| `config` | 17.7 ms | 958 ms |
| `ext:rs` | 19.9 ms | 987 ms |
| `node_modules` | 14.7 ms | 1,116 ms |

This compares the command-line clients only. Everything's own window searches instantly; its CLI
slows down when a search is limited to one folder, and took 120 to 210 ms even unscoped. Full
results: [`bench-results/everything-vs-dirscape.md`](bench-results/everything-vs-dirscape.md).

### Indexing and search

`ds bench`, unelevated, on a busy development machine. Raw numbers in [`bench-results/`](bench-results).

| Folder | Entries | Cold index | Warm launch | Index memory | Search p50 / p99 |
|---|---:|---:|---:|---:|---:|
| Windows, 1.7 TB dev drive, no admin | 4.50 M | 10.2 s | 0.86 s | 513 MB | 12.1 ms / 64.8 ms |
| Windows, one 63 GB project | 174 k | 333 ms | 97 ms | 27 MB | 1.2 ms / 12.9 ms |
| Linux (WSL), `/usr` | 89 k | 173 ms | 64 ms | 25 MB | 0.9 ms / 9.8 ms |

Sizes match PowerShell's `Measure-Object` to the byte on an 11,000-file folder, and `du -sbx` on
`/usr` within 8 KB of 3.9 GB.

## Platform support

| | Windows | macOS | Linux |
|---|---|---|---|
| Fast scan | Raw `$MFT` (admin), `FSCTL_ENUM_USN_DATA` | `getattrlistbulk`, parallel | `getdents64` + `statx`, parallel |
| Unprivileged scan | Parallel walk | Parallel walk | Parallel walk |
| Live changes | USN journal | FSEvents | inotify; fanotify as root |
| Which process wrote it | ETW (admin) | No | fanotify (root) |
| Glass window | Mica Alt / acrylic | `NSVisualEffectView` | KDE blur, tint elsewhere |
| Trash | Recycle Bin | Finder trash | freedesktop trash |
| Service | Windows service | LaunchAgent | systemd user unit |

### Not yet tested on real hardware

Dirscape is new, so here is what has not been run for real yet:

- **macOS:** everything macOS-specific compiles and passes its unit tests, but has not run on a Mac.
  CI on a macOS runner is its first real run. Reports are welcome.
- **Elevated paths:** the raw `$MFT` scanner (tested on synthetic volumes and fuzzed records), the
  Windows service install, and ETW write attribution.
- **Disk changes:** plans, refusals and confirmations are tested against a recording runner and
  fixtures (and loop devices on Linux). No change has been run against a real disk yet. Try them on
  a spare or virtual disk first.

## FAQ

**Is it free?** Yes, for anyone, including at work. Selling it is not allowed. See [License](#license).

**Does it send anything anywhere?** No. There is no telemetry and no network code. The index stays
on your machine.

**Does it need admin rights?** No. Admin (or root) makes the first scan faster on NTFS and adds
detail to live feeds and SMART data; everything else works without it.

**How is this different from WizTree or Everything?** It does both jobs from one index, runs on
macOS and Linux too, keeps history of what grew, and has a CLI and MCP server built for scripts and
AI agents. WizTree and Everything are Windows-only.

**Will `ds clean` delete my files?** Not unless you pass `--delete`, and then it moves them to the
trash. `ds undo` lists every logged action and reverses it.

**Can an AI agent format my disk through MCP?** No. The MCP server only has read tools. Disk changes
exist only as `ds disk ...` commands that a person runs and confirms with the serial number.

## Project layout

```
crates/dirscape-core        index, query language, search, persistence
crates/dirscape-scan        scanner facade and the portable parallel walk
crates/dirscape-scan-win    NTFS $MFT reader, USN journal, unprivileged listing
crates/dirscape-scan-mac    getattrlistbulk scanner, FSEvents feed
crates/dirscape-scan-linux  statx scanner, inotify and fanotify feeds
crates/dirscape-sys         IPC, trash, links, compression, service install
crates/dirscape-proto       wire protocol, client, server
crates/dirscape-history     snapshots, change log, live write feed
crates/dirscape-tools       cleanup detectors, duplicates, relocate, action log
crates/dirscape-disk        disk inventory, health, RAID, planned disk changes
crates/dirscape-agent       agent output format, hook, skill installer
crates/dirscape-svc         background service and the in-process engine
crates/dirscape-cli         ds / dirscape, MCP server, benchmarks
crates/dirscape-ui          the app
tools/icon-gen              renders the icon, banner and README terminal images
```

## Contributing

Bug reports, platform test results (especially macOS) and pull requests are welcome. See
[CONTRIBUTING.md](CONTRIBUTING.md). Report security issues privately as described in
[SECURITY.md](SECURITY.md).

## License

[Apache License 2.0 with the Commons Clause](LICENSE). You can use Dirscape anywhere,
including at work, and you can change it and share your changes under the same terms. You cannot
sell it, or sell a product or paid service (hosting, support, consulting) whose value comes mainly
from Dirscape. Because of that condition it is source-available rather than OSI open source.
