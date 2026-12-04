# Dirscape command line

`dirscape` and `ds` are the same program. It answers file and space questions from an index. With the background service (`dirscape-svc`) running, answers are instant and cover every indexed volume. Without it, `ds` builds an index of the folder you are in (or `--root`) inside its own process, stores it, and reuses it for the next run.

Runs on Windows, macOS and Linux. Nothing here needs administrator or root rights.

## Commands

| Command | What it does |
|---|---|
| `ds search <query...>` | Find files and folders. Query language below. |
| `ds top [path]` | Largest files and folders under a path. |
| `ds tree [path]` | Folder tree with sizes. |
| `ds diff --since 7d [path]` | Folders that grew, shrank, appeared or vanished. Uses history snapshots; without them, an estimate from file times. |
| `ds timeline [path]` | Size of a folder over time. Needs service history. |
| `ds dupes [paths...]` | Duplicate files: size, then partial hash, then BLAKE3. Reads file contents in your own process. |
| `ds clean [paths...]` | Reclaimable data (build output, caches). `--delete` moves the listed findings to the trash. |
| `ds watch [path]` | Live feed of file writes. |
| `ds relocate <from> <to>` | Move a folder to another drive, leave a link behind, verify with BLAKE3. |
| `ds organize [dir]` | Sort a folder into subfolders (`--by type\|ext\|year\|month`) or apply a list of moves (`--plan`). Previews unless `--apply`; one undo restores everything. |
| `ds compress [path]` | Estimate, or with `--apply` perform, transparent compression. |
| `ds undo [id]` | List logged actions, or undo one. |
| `ds status` | Service and index status. |
| `ds rescan [path]` | Rescan from disk. |
| `ds disks` | Every disk: size, bus, media, partition style, role, volumes. Read-only. |
| `ds disk <id>` | One disk in detail: partitions, volumes, health. Read-only. |
| `ds disk health [id]` | SMART or NVMe health of every disk, or one. Read-only. |
| `ds raid` | RAID sets and storage pools with member states. Read-only. |
| `ds disk bench <volume>` | Speed test in a temporary file on a volume. |
| `ds disk scan <device>` | Read-only surface scan of a disk, device or image. |
| `ds disk partition\|format\|label\|mount\|unmount\|letter\|convert\|raid-*` | Change a disk. Prints a plan; runs only with `--confirm` (see Disks). |
| `ds agent hook`, `ds agent install` | Claude Code hook and skill installer (see Agent integration). |
| `ds bench` | Benchmark (see Bench). |
| `ds mcp` | MCP server on stdio (see MCP). |

Global flags work on every command: `--json`, `--agent` (alias `--compact`), `--fields`, `--no-service`, `--root <dir>` (repeatable), `--logical`, `-q`.

Sizes are on-disk (allocated) bytes unless `--logical` is given. Times are microseconds since the Unix epoch in JSON and local-time text otherwise. The index keeps file times to the whole second (fractions are dropped), except times before 1970 or after 2106, which it keeps exactly.

## Where answers come from

1. `ds` tries the service. The endpoint is the platform default, or `DIRSCAPE_ENDPOINT` if set.
2. If the service is not running, or `--no-service` or `DIRSCAPE_NO_SERVICE=1` is set, `ds` starts an in-process engine and says so on stderr (`-q` silences the note).
3. The in-process engine indexes these roots, first match wins: `--root`, the `DIRSCAPE_ROOTS` environment variable (a path list in the platform's `PATH` syntax), the paths named in the command, the `roots` in the config file, then the current folder (your home folder for `clean`).
4. A fallback index older than 5 minutes is refreshed. Each root keeps its own stored index.
5. Duplicate hashing always happens in your process, because the service never reads file contents.

The service and the fallback engine run the same code, so output is identical either way.

## Query language

Terms separated by spaces mean AND. `|` means OR and binds looser than AND. `!term` is NOT. `( )` groups.

| Term | Meaning |
|---|---|
| `word`, `"two words"` | Case-insensitive substring of the name. `*` or `?` in a bare word makes it a glob. |
| `name:`, `exact:`, `startswith:`, `endswith:`, `regex:` | Name matches. `regex:` takes a Rust regex. |
| `path:` | Substring of the full path. |
| `case:` | The next name or path term is case-sensitive. |
| `ext:pdf;jpg` | Extension list, no dot. |
| `type:file`, `type:dir`, `type:link` | Kind. Combine with `;`. |
| `size:>10mb`, `size:1mb..5mb`, `size:=0` | Apparent size. Units b, kb, mb, gb, tb (1024-based). Decimals allowed. |
| `allocated:` (alias `disk:`) | Size on disk, same syntax. |
| `modified:<7d`, `created:>30d` | `<7d` is within the last 7 days, `>30d` is older than 30 days. Also dates (`>=2025-01-01`, `2025-01-01..2025-02-01`), `today`, `yesterday`. Units s, m, h, d, w, mo, y. Aliases `dm:` and `dc:`. |
| `in:<dir>` | Anywhere below the folder. |
| `parent:<dir>` | Direct child of the folder. |
| `depth:<=3` | Depth below the index root. |
| `attr:h` | Attribute: `h` hidden, `s` system, `r` read-only, `c` cloud-only, `l` link, `x` unreadable. |
| `dupe:` | Files that share a size with another file (a cheap candidate filter; `ds dupes` confirms by hash). |

Examples: `report ext:pdf size:>10mb`, `modified:<7d ext:rs in:/home/me/dev`, `*.log !path:node_modules`.

A query that cannot be parsed fails with exit code 3 and points at the position:

```
error: expected a value after 'ext:'
  ext: foo
      ^
```

`ds search --in <dir>` adds `in:"<dir>"` for you. `--files` drops folders, `--sort` takes `relevance|name|path|size|allocated|modified|created`, `--reverse` flips it, `-n` and `--offset` page.

## Output modes

### Human (default)

Aligned tables. Sizes like `1.4 GB`. Meant for a person at a terminal.

### `--json`

One JSON document on stdout, stable field names, additive changes only. Pretty-printed on a terminal, compact when piped. Errors go to stderr (see Exit codes). Text on stderr is never JSON except for the error object.

`ds watch --json` prints one JSON object per line (JSON Lines), one per write event.

### `--agent` (alias `--compact`)

For programs and language models that read the output as text. Tab-separated lines, no headers, no color, no tables. Paths are relative to the search folder when one applies. Sizes are short (`1.4GB`). Default limit is 20. The last line says how many results exist and how to page:

```
src/engine.rs	48KB	2026-12-01T09:14:00Z
src/lib.rs	3.1KB	2026-11-30T17:02:00Z
212 matches; +210 more: --offset 2
```

`--fields path,size,mtime` picks and orders columns. Each listing has its own names; a name that does not belong to the listing is a usage error (exit 2) that lists the valid ones.

| Listing | Column names |
|---|---|
| Files and folders (`search`, `top`, `tree`, `diff`) | `path`, `name`, `size`, `logical`, `allocated`, `mtime`, `ctime`, `type`, `files`, `dirs`, `score`, `volume` |
| `ds disks` | `id`, `device`, `model`, `size`, `bus`, `media`, `style`, `role`, `volumes`, `serial` |
| `ds disk health` | `id`, `status`, `temp`, `wear`, `hours`, `realloc`, `pending`, `errors`, `source`, `note` |
| `ds raid` | `id`, `name`, `kind`, `level`, `size`, `state`, `members`, `progress` |

`--offset <n>` skips the first n rows. The footer line names the exact value to pass for the next page.

`--json` and `--agent` cannot be combined.

## JSON schema

Anything not listed as CLI-owned is a protocol type from `dirscape-proto`. Field names are `snake_case`. Optional fields can be missing; treat unknown fields as additions.

### Node (`NodeDto`)

```json
{
  "volume": 0,
  "path": "/home/me/dev/app/target",
  "name": "target",
  "is_dir": true,
  "logical": 812345678,
  "allocated": 815792128,
  "files": 5231,
  "dirs": 410,
  "modified": 1764720000000000,
  "created": 1764000000000000,
  "flags": 0,
  "score": 0
}
```

`files` and `dirs` are subtree counts and are 0 for files. `flags` are `dirscape_core::EntryFlags` bits. `score` is relevance in search results and 0 elsewhere.

### `ds search --json` (`SearchResponse`)

```json
{ "hits": [ <Node>, ... ], "total_matches": 212, "elapsed_us": 840 }
```

### `ds top --json` (`TopResponse`)

```json
{ "scope": <Node or null>, "items": [ <Node>, ... ], "elapsed_us": 120 }
```

### `ds tree --json` (`TreeResponse`)

```json
{
  "root": {
    "node": <Node>,
    "children": [ { "node": <Node>, "children": [...], "omitted_children": 0, "omitted_bytes": 0 } ],
    "omitted_children": 12,
    "omitted_bytes": 40960
  },
  "elapsed_us": 300
}
```

`omitted_*` count what `--max-children` and `--min-size` hid.

### `ds diff --json` (`DiffResponse`)

```json
{
  "from": { "id": "2026-11-26", "at": 1764100000000000 },
  "to":   { "id": "live",       "at": 1764720000000000 },
  "entries": [
    { "path": "/home/me/dev", "kind": "grew",
      "before_logical": 0, "after_logical": 0,
      "before_allocated": 0, "after_allocated": 0,
      "before_files": 0, "after_files": 0 }
  ],
  "net_logical": 0,
  "net_allocated": 0,
  "truncated": false
}
```

`kind` is `added`, `removed`, `grew` or `shrank`. Entries are folders (snapshots store folder totals). With no snapshot old enough, `ds diff` up to now estimates from file times instead: folders holding files created or modified since then, marked `"estimated": true` in JSON; deletions are not seen. `ds timeline` needs history and otherwise exits 6 with `unsupported`.

### `ds timeline --json` (`TimelineResponse`)

```json
{ "path": "/home/me/dev", "points": [ { "at": 1764100000000000, "logical": 0, "allocated": 0, "files": 0 } ] }
```

### `ds dupes --json` (`DupesResponse`)

```json
{
  "groups": [
    { "size": 5242880, "hash": "<blake3 hex>", "wasted_bytes": 5242880, "suggested_keep": 0,
      "files": [ { "volume": 0, "path": "/a/x.bin", "modified": 1764720000000000 } ] }
  ],
  "total_wasted_bytes": 5242880,
  "files_examined": 900,
  "files_hashed": 14,
  "skipped": [ { "path": "/a/locked.bin", "reason": "permission denied" } ],
  "complete": true
}
```

`suggested_keep` is an index into `files`, present only with `--keep`.

### `ds clean --json`

Without `--delete` it is a `CleanupResponse`:

```json
{
  "findings": [
    { "detector": "cargo-target", "title": "Rust build output", "volume": 0, "path": "/home/me/dev/app/target",
      "logical": 0, "allocated": 0, "files": 0, "safety": "rebuildable",
      "cost": "next build recompiles (about 2 min)", "report_only": false, "last_modified": 0 }
  ],
  "total_allocated": 0
}
```

`safety` is `safe`, `rebuildable` or `review`. `report_only` findings are never removable.

With `--delete` it is `CleanOutput`:

```json
{ "findings": [ <finding>, ... ], "total_allocated": 0, "outcome": <DeleteOutcome or null> }
```

`outcome` is absent when nothing was deleted (declined, or nothing selected).

### `ds relocate --json` (`RelocateOutput`)

```json
{ "plan": <RelocatePlan>, "dry_run": false, "outcome": <RelocateOutcome or null> }
```

`plan` and `outcome` come from `dirscape-tools`. `dry_run` is true when only the plan was produced.

### `ds compress --json` (`CompressOutput`)

```json
{
  "advice": [ { "path": "/a/logs", "method": "zstd", "estimated_saved_bytes": 0, "ratio": 0.4, "apply_supported": true, "note": "" } ],
  "applied": [ { "path": "/a/logs", "action_id": "...", "files_done": 0, "files_skipped": 0, "bytes_before": 0, "bytes_after": 0 } ]
}
```

### `ds undo --json`

Without an id: `{ "actions": [ <ActionRecord>, ... ] }`. With an id: the outcome of the undo.

### `ds status --json` (`StatusOutput`)

```json
{
  "mode": "service",
  "endpoint": "...",
  "note": null,
  "status": {
    "version": "0.1.0", "proto": 1, "pid": 1234, "uptime_secs": 3600, "elevated": false,
    "volumes": [ { "id": 0, "key": "...", "root": "/", "label": "", "fs": "ext4",
                   "state": { "state": "live" }, "entries": 0, "logical": 0, "allocated": 0,
                   "total_bytes": 0, "free_bytes": 0, "scanner": "...", "feed": "...",
                   "last_scan_at": 0, "last_change_at": 0, "skipped": 0 } ],
    "jobs": [ { "id": 1, "kind": "scan", "message": "", "done": 0, "total": null } ],
    "memory_bytes": 0
  }
}
```

`mode` is `service`, `in-process` or `none`. `state.state` is `scanning`, `live`, `static`, `catching_up` or `error`.

### `ds rescan --json` (`RescanOutput`)

```json
{ "mode": "service", "job": 7, "finished": false }
```

### `ds watch --json`

One object per line:

```json
{"at":1764720000000000,"kind":"written","path":"/a/b.log","bytes":4096,"bytes_per_sec":4096.0,"pid":812,"process":"app"}
```

`kind` is `created`, `written`, `deleted` or `renamed`. `pid` and `process` are present only where the OS reports them.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success. Also when the reader closed the pipe (`ds ... | head`). |
| 1 | Any other failure. |
| 2 | Usage error (bad flag, bad value). |
| 3 | The query did not parse. |
| 4 | No index available, or `ds status` found no service. |
| 5 | Refused or declined (no `--yes` and no terminal, or the action was not allowed). |
| 6 | The feature is not available here (history without the service, write feed on this platform). |

With `--json` the failure is one line on stderr:

```json
{"error":{"code":"parse_error","message":"expected a value after 'ext:'","pos":4}}
```

`code` is one of `usage`, `bad_request`, `parse_error`, `not_found`, `proto_mismatch`, `busy`, `cancelled`, `unsupported`, `denied`, `unavailable`, `internal`, `not_running`, `transport`, `refused`, `io`, `error`.

## Changing files

`ds` and the service never share file-changing code. The service only reads the index. Deleting, moving and compressing run in your own process through `dirscape-tools`, and every action is written to an action log you can list with `ds undo`.

- `ds clean --delete` moves findings to the trash. It lists what it will move and asks first. By default it only takes `rebuildable` or safer findings. Raise that with `--max-safety review`. `report_only` findings are never deleted.
- `ds relocate` copies, verifies with BLAKE3 (skip with `--no-verify`), switches, and leaves a junction or symlink (skip with `--no-link`). `--dry-run` prints the plan and stops.
- `ds compress --apply` compresses the advised folders after asking.
- `ds organize` moves files within one volume. See Organizing files below.
- Without a terminal, anything that would ask is refused (exit 5) unless `--yes` is given.

## Disks

Reading disks needs no special rights for the listing; SMART data and some details need administrator or root, and a command that cannot read something says so in a note instead of failing.

```
ds disks                 every disk: id, model, size, bus, media, style, role, volumes
ds disk PhysicalDrive1   one disk: partitions, volumes, health
ds disk health           SMART or NVMe status of every disk
ds raid                  RAID sets and storage pools, members and rebuild progress
ds disk bench E:         sequential and random speed, in a temporary file on that volume
ds disk scan PhysicalDrive1   read-only surface scan for unreadable ranges
```

`ds disk bench` writes one temporary file on the volume (default 1 GB, `--size`) and deletes it. `ds disk scan` only reads. Disk ids are the ones `ds disks` prints (`PhysicalDrive1`, `/dev/sdb`, `disk2`).

`--json` for these commands prints the `dirscape-disk` model (`Layout`, `HealthReport`, `RaidSet`); fields are additive.

### Changing a disk

These subcommands change disks: `partition create|delete|resize`, `format`, `label`, `mount`, `unmount`, `letter`, `convert`, `raid-create`, `raid-add`, `raid-replace`, `raid-scrub`.

1. Run the command as written. It prints the plan (every step, what it erases, the exact system commands) and changes nothing.
2. Read it. Run it again with `--confirm <text>`: the last 4 characters of the disk serial (one tail per disk for several disks), or the volume label for `label`, `mount` and `unmount`.

There is no `--force` and no way to skip the plan. Dirscape refuses the system and boot disk and any disk with no serial number. The plan is rebuilt from a fresh inventory when it runs, so a disk that changed since you read it is rejected. Before the first write the elevated step checks that the disk is still the one you named. Afterward the inventory is read again and the run is reported as failed unless the change is visible. Every attempt is written to the action log (JSON lines). `--agent` and `--json` can show a plan but can never run one, and the MCP server has no disk-changing tool.

Example:

```
$ ds disk label E: Backup
Plan: change the label of E: to "Backup" ...
To run it, add: --confirm <serial-tail>
$ ds disk label E: Backup --confirm 1X2Y
```

Windows asks for administrator rights once per plan (UAC). macOS asks for a password once per plan. Linux uses `pkexec` in a graphical session and `sudo -n` otherwise (run `sudo -v` first).

### Organizing files

`ds organize` has two inputs:

- `ds organize <dir> --by type|ext|year|month [--into <dir>]` sorts the top-level files of a folder into subfolders. `type` uses Images, Videos, Audio, Documents, Archives, Installers and Code, and leaves other files where they are. `year` and `month` use the modified time. Hidden files and dotfiles are skipped.
- `ds organize --plan moves.json` applies a list of moves, `[{"from": "...", "to": "..."}]` or `{"moves": [...]}`. `--plan -` reads standard input. Relative paths are taken from the current folder. This is the input an agent writes.

Both print the plan and stop. `--apply` performs it after asking (`--yes` skips the question). Before moving anything, every move is checked, and a move is skipped with a reason when:

- the source is missing;
- the destination already exists (case-only renames are allowed);
- it would move a folder into itself;
- two moves share a destination, or one source sits inside another;
- it would cross volumes (use `ds relocate` for that).

Each move is a rename, so nothing is copied and nothing is deleted. Missing destination folders are created. The whole batch is one action in the log: `ds undo <id>` moves every item back, newest first, and removes the folders it created if they are empty.

`ds organize --json` prints `{ "plan": <OrganizePlan>, "applied": false, "action_id": null, "moved": 0 }`. `plan` has `moves` (`from`, `to`, `is_dir`, `bytes`), `new_dirs`, `skipped` (`path`, `reason`) and `bytes`.

## Agent integration

Output for programs and language models: `--agent` (alias `--compact`), `--fields`, `--offset` and the MCP server. `ds bench --agent` measures the saving.

`ds agent hook` is a Claude Code `PreToolUse` hook. It reads the hook JSON on stdin and, when a Bash or PowerShell command is a slow whole-tree listing or search that `ds` answers faster, prints one tip as extra context. It warns only: it never blocks a command and always exits 0, even on bad input. `DIRSCAPE_AGENT_HOOK=0` turns it off.

`ds agent install [--claude] [--codex] [--antigravity] [--yes]` installs the Dirscape skill and the agent settings:

| Flag | Writes |
|---|---|
| `--claude` | `~/.claude/skills/dirscape/SKILL.md` and the `PreToolUse` hook entry in `~/.claude/settings.json`; prints the `claude mcp add` command for the MCP entry (it never edits `~/.claude.json`). |
| `--codex` | `~/.agents/skills/dirscape/SKILL.md` and `[mcp_servers.dirscape]` in `~/.codex/config.toml`. |
| `--antigravity` | `~/.gemini/config/skills/dirscape/SKILL.md` and `mcpServers.dirscape` in `~/.gemini/config/mcp_config.json` (Google Antigravity). |

With no flag it does all three. It shows every change first (a line diff for files that exist), asks unless `--yes`, and keeps a `.dirscape-bak` copy of any file it edits. It writes only under your home folder, and running it twice changes nothing the second time.

## MCP server

`ds mcp` speaks JSON-RPC 2.0, one message per line, on stdin and stdout. It supports `initialize` (version negotiation), `ping`, `tools/list`, `tools/call` and batches.

Add it to an MCP client as a command:

```json
{ "mcpServers": { "dirscape": { "command": "ds", "args": ["mcp"] } } }
```

Read tools, always listed:

| Tool | Arguments |
|---|---|
| `search` | `query` (required), `path`, `limit` (default 20), `offset`, `sort`, `files_only`, `format` |
| `top` | `path`, `limit`, `kind` (`both`, `files`, `dirs`), `logical`, `format` |
| `diff` | `since` (required), `until`, `path`, `limit`, `logical`, `format` |
| `dupes` | `paths`, `min_size`, `limit`, `keep`, `format` |
| `cleanup_findings` | `paths`, `min_size`, `max_safety`, `limit`, `format` |
| `live_feed_snapshot` | `path`, `seconds` (1 to 30, default 3), `limit`, `format`. Listens briefly and returns the busiest paths. |
| `organize_suggest` | `dir` and `by` (`type`, `ext`, `year` or `month`), both required; `into`, `format`. Proposes moves and returns them as the `moves` list `move_files` takes. Moves nothing. |

Disk tools, also always listed and read-only:

| Tool | Arguments |
|---|---|
| `disks` | `id` (one disk for the detail view), `format` |
| `disk_health` | `id`, `format` |
| `raid_status` | `format` |

No MCP tool changes a disk, with or without `allow_writes`: partitioning, formatting and RAID changes exist only in `ds disk` for a person at a terminal.

`format` is `text` (default, the compact `--agent` shape) or `json`. Read tools carry the `readOnlyHint` annotation.

Write tools, `trash_delete`, `relocate` and `move_files`, are not listed and refuse calls unless the config file has:

```toml
[mcp]
allow_writes = true
```

With writes enabled they still preview first. A call without `confirm` returns what would happen and a single-use token valid for 10 minutes. Calling again with `confirm` set to that token performs it. `trash_delete` takes `paths`; `relocate` takes `from`, `to` and `leave_link`; `move_files` takes `moves`, a list of `{from, to}`, and runs the same checks as `ds organize`. The token is bound to the exact request, so changing the list after the preview needs a new token. Tokens live in the server's memory only. Every write is logged, and `ds undo` reverses it.

## Environment

| Variable | Effect |
|---|---|
| `DIRSCAPE_NO_SERVICE` | Set to any value except `0` or empty to skip the service (same as `--no-service`). |
| `DIRSCAPE_ENDPOINT` | Service endpoint to use instead of the platform default. |
| `DIRSCAPE_ROOTS` | Folders for the in-process engine, in `PATH` list syntax. |

Index, config and action log live in the platform's per-user folders: `%LOCALAPPDATA%` and `%PROGRAMDATA%` on Windows, `~/Library/Application Support` on macOS, `$XDG_DATA_HOME`, `$XDG_CONFIG_HOME` and `$XDG_STATE_HOME` on Linux.

## Bench

`ds bench [path]` measures Dirscape on a folder and writes `bench-results/bench-<timestamp>.json` and `.md` (change with `--out`).

| Measure | How |
|---|---|
| Cold index | Full scan and index build of the folder, best of 3. |
| Warm launch | Wall time of a real `ds top -n 1 --json` child process against the stored index, median of 5. |
| Idle RSS | Resident memory added by holding the loaded index, measured in-process. |
| Search p50 and p99 | Ten fixed queries, `--runs` repetitions each (default 50), through the in-process client. |

The bench uses a private temporary data folder, so it never reads or changes your real index.

Competitors are run on the same folder when found on `PATH`: Everything's `es.exe`, WizTree, `plocate` or `locate`, and `ncdu`, `dust`, `gdu` or `du`. A missing tool is reported as `skipped` with a note. A tool that fails is reported as `failed` with the reason. Nothing is installed for you. `--no-competitors` skips them all.

Peak memory of child tools is read from the OS on Windows and Linux. On macOS it is not measured and shows as missing.

### `ds bench --agent`

Measures how much text an agent reads to answer the questions in `integrations/agent-bench/questions.toml` (largest folders, find by name, files over 1 GB, changed in the last 7 days, duplicates over 1 MB, build folders, newest files, disk health). For each it runs `ds ... --agent` and the shell commands an agent would usually type (`du`, `find`, `Get-ChildItem`), each alone with a 60 second limit. It counts output bytes (stdout and stderr), estimates tokens (average of bytes divided by 4 and a word-based count), and records the time. A command killed at the limit is marked `TIMEOUT` and its numbers are a lower bound. `ds` runs as a child process, so its time includes start-up and loading the index.

Results go to `bench-results/agent-tokens.<os>.json` for this machine, and `bench-results/agent-tokens.md` is rebuilt from every `agent-tokens.*.json` there, so running it on each OS gives one page. `--questions <file>` replaces the question list. The estimate is rough: real tokenizers differ.

## Not here yet

- A scoped `rescan <path>` is served as a rescan of the whole volume.
