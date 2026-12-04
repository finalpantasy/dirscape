# Dirscape contracts

Status: authoritative for the parallel build that starts 2026-12-03. The design is
`docs/specs/2026-12-03-dirscape-design.md`; this file is how the crates fit together. When this file
and a crate's rustdoc disagree, the rustdoc of the owning crate wins (it is compiled); then fix this file.

Integration status (2026-12-03): every crate is implemented and the workspace builds, checks and tests green.
No `todo!()` bodies remain; the text below that still says "stub" or `todo!()` describes the original plan, and the
rustdoc of each crate is the final word. Run `cargo check --workspace --all-targets --target <t>` for
`x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-apple-darwin`
before reporting done.

### Changes made during integration (additive unless noted)

Dependencies and layout
- `dirscape-cli` and `dirscape-ui` depend on the `dirscape-svc` library (and on `dirscape-disk`; the CLI also on `dirscape-agent`). Its `Engine` is the one in-process
  fallback engine: the CLI and the UI answer through `InProcessClient<Engine>`, so every front end shares one
  query grammar, ranking, history and tools. `dirscape-svc` depends on `dirscape-tools` (the `Dupes` handler).
  `dirscape-ui` no longer carries its own engine or its own mini query language.
- Root `Cargo.toml` `[workspace.dependencies]` gained `dirscape-svc`, `clap` and `toml`.
- Dependency graph, as built: core <- scan-{win,mac,linux} <- scan; core <- sys <- proto <- history, tools <- svc
  <- cli, ui.

dirscape-core
- `Index::apply` keeps hard-link counts of the other names current. A feed reports `link(2)`/`unlink(2)` for the
  one name that changed; a `Created` file with `nlink >= 2` or a `Deleted` file whose `nlink >= 2` now rewrites
  `nlink` (and sets or clears `HARDLINKED`) on every other live name of the same `FileId`. The reference index
  does the same, and the property tests cover it. Entries with `nlink` 0 (unknown, Windows walk) or 1 are
  left alone. Totals never depended on this: hard-link groups are counted once by `FileId`.
- `query::TimeSpec::DayStart { days_ago }` (today = 0, yesterday = 1; UTC day starts).
- `MemoryUsage` and `Index::memory_usage()`; `EntryId` is `#[repr(transparent)]` and Pod.
- Store `FORMAT_VERSION` is 3 (version 3: narrower columns, whole-second times, no folded-name blob). An older file gives `Error::UnsupportedVersion`; the engine logs it and rescans.
- `Index::reorganize()` repacks without renumbering; `Index::compact()` renumbers and returns the remap
  (callers must not keep `EntryId`s across it; the service and fallback never do).
- Not done, by decision: an "attribute-only upsert" `FsChange` (the Linux feeds send a full `Created` for file
  attribute changes; correct, slightly more work) and a "replaying history" feed state (the macOS feed exposes
  `FsEventsFeed::history_done()` for a future UI that wants to delay live activity until replay finishes).

dirscape-sys
- `ipc::Endpoint::service_default()` is the one name every client uses (CLI, UI, MCP, tray). The service uses
  `Endpoint::for_user(sid)` for the SID recorded at install time. `ipc::SOCKET_FILE_NAME` is public.
- `service::installed_user_id(name)`; the daemon uses it when started by the supervisor without `--user-sid`.
  `service::run_under_supervisor` is called exactly once per process (Windows allows one dispatcher call).

dirscape-proto
- `Handler::server_info` (default method) lets `Hello` report the real server name and version.
- `StatusResponse::write_attribution` (`serde(default)`): `"process (etw)"`, `"process (fanotify)"` or
  `"file-level: <reason>"`.

dirscape-history and the service wiring
- Per feed batch the service calls `HistoryStore::records_before(&index, &batch.changes, now)` BEFORE
  `Index::apply_all`, then `append_changes`, then `LiveWriteFeed::publish(&batch.writes)`; when the feed carried no
  write events it publishes `LiveWriteFeed::publish_records(&records)` (file-level events). `records_for` (after
  apply) remains for callers that cannot take records first, but it has no previous sizes.
- At start-up an elevated service calls `start_process_attribution` (ETW on Windows, fanotify on Linux) and reports
  the result in `StatusResponse::write_attribution`; it is stopped with the engine.
- `ChangeRecord` gained `allocated`, `prev_logical`, `prev_allocated`, `is_dir`; change-log format version 1.

dirscape-tools
- `ActionKind::Relocate` carries `source_receipt: Option<TrashReceipt>` (serde default). `cleanup::Matcher` gained
  `FileName`, `alt_names`, `sibling_markers`, `child_markers`, `per_child`; `DetectorDef::min_bytes`;

dirscape-disk and dirscape-agent (merged into `crates/` on 2026-12-03)
- Both are leaf crates: neither depends on another Dirscape crate.
  `dirscape-cli` uses both; `dirscape-ui` uses `dirscape-disk` (read-only, see section 9).
- `dirscape_disk::system::reader()` returns the read-only `Reader` (`DiskInventory + DiskHealth + RaidStatus`) for this
  OS; `system::manager()` returns the `DiskManager` that can plan and execute changes. Only the CLI calls `manager()`.
  The UI and the MCP server hold a `Reader`, so no change operation is reachable from them by type.
- `dirscape_disk::hints` (new): `disk_hints(layout, disk)`, `raid_hints(set)`, `blocked_reason(disk)`, `CONFIRM_HINT`.
  Ready-to-copy `ds disk ...` command lines without `--confirm`, for front ends that must not change disks. A CLI
  test parses every hint with the CLI's own clap parser and checks that its volume reference resolves.
- `dirscape-svc` no longer uses `Instant::now() - Duration` for "long ago" (it panics shortly after boot on
  Windows). `crates/dirscape-svc/tests/instant_arith.rs` scans every crate's sources and fails on the pattern.
  `run_detectors_with` and `all_builtin_detectors`. `SysOps` is the seam to `dirscape-sys` (real and fake).

## 1. Ownership

| Agent | Owns (may edit) | Must not edit |
|---|---|---|
| core | `dirscape-core` | everything else |
| scan-win | `dirscape-scan`, `dirscape-scan-win` | |
| scan-unix | `dirscape-scan-mac`, `dirscape-scan-linux` | `dirscape-scan` (ask via report) |
| sys | `dirscape-sys` | |
| svc-cli | `dirscape-proto`, `dirscape-svc`, `dirscape-cli` | |
| ui | `dirscape-ui` | |
| disk-agent | `dirscape-disk`, `dirscape-agent` | |
| history | `dirscape-history` | `dirscape-proto` DTOs |
| tools | `dirscape-tools` | `dirscape-proto` DTOs, `dirscape-sys` |

Rules for every agent:

1. Edit only crates you own, plus the `Cargo.toml` of your own crates. Do NOT edit the root `Cargo.toml`
   or `Cargo.lock` by hand; add third-party dependencies to your own crate's `Cargo.toml` with an explicit
   version (prefer `workspace = true` for the ones already listed in `[workspace.dependencies]`).
2. Agents cannot talk to each other. If you need a change in a crate you do not own, do not make it:
   work around it inside your crate and list it under `api_changes_needed` in your report. The
   architect applies additive changes between rounds. Adding a field with `#[serde(default)]` or a new
   enum variant is "additive"; renaming or removing is not allowed.
3. Do not change a signature documented as final. You may add items. You may replace any
   `todo!()` body and any reference implementation, but the documented behavior and the existing tests of
   that item must keep passing (add tests; do not delete them).
4. No panics on bad input from disk, OS or network; return errors. `todo!()` is only allowed in code you
   have not reached yet, and must be gone from your crate before you report done.
5. Pure-Rust dependencies only (no C build scripts). OS code behind `cfg(target_os)` / `cfg(windows)`.
   Unsafe only for FFI, each block with a `// SAFETY:` comment.
6. Tests never need admin/root. Use `tempfile` dirs. Never touch files outside the repo and temp dirs.
7. No personal names, emails or user-profile paths in any file. Public identity is the `finalpantasy` handle.
8. Windows cargo goes through `tools\cargo-low.cmd` (BelowNormal). Linux tests run in WSL (`CARGO_TARGET_DIR=$HOME/dirscape-target`).
   One heavy process at a time; nothing over 10 minutes.

### Dependency graph (no cycles; a crate may depend only on crates to its left)

```
dirscape-core
  <- dirscape-scan-win | dirscape-scan-mac | dirscape-scan-linux   (cfg-gated, empty on other OSes)
  <- dirscape-scan   (facade + walk; target-specific deps on the three OS crates)
  <- dirscape-sys    (uses core::CancelToken, core::Error)
  <- dirscape-proto  (core + sys)
  <- dirscape-history (core + proto)
  <- dirscape-tools   (core + proto + sys)
  <- dirscape-svc  (core scan sys proto history tools)
  <- dirscape-cli  (core scan sys proto history tools svc)
  <- dirscape-ui   (core sys proto svc disk)

dirscape-disk, dirscape-agent   (leaves: no Dirscape dependencies; used by cli, and disk also by ui)
```

Binaries: `dirscape-svc` (`dirscape-svc`), `dirscape-cli` (`dirscape` and `ds`, same `src/main.rs`; cargo
prints a harmless "present in multiple build targets" warning), `dirscape-ui` (`dirscape-ui`).

## 2. dirscape-core (platform-neutral)

Everything below is re-exported from the crate root (`dirscape_core::X`).

### Ids and flags (`ids.rs`)
- `VolumeId(u32)`: one indexed filesystem or scan root.
- `EntryId(u32)`: slot in ONE index. `EntryId::ROOT` = 0, `EntryId::NONE` = `u32::MAX`. Never sent on the
  wire, never stored in snapshots or logs: use paths there. Ids are invalidated by `Index::compact()`
  (`meta().generation` increments).
- `FileId { lo: u64, hi: u64 }`: platform identity. NTFS: `lo` = MFT reference (record | seq << 48), `hi` = 0
  (ReFS 128-bit: low/high). macOS/Linux: `lo` = inode, `hi` = `st_dev`. `FileId::NONE` = unknown. Equal
  non-NONE ids in one index are the same file (hard links).
- `EntryFlags(u32)`: `DIR SYMLINK HIDDEN SYSTEM READONLY CLOUD_ONLY REPARSE_POINT COMPRESSED SPARSE
  ENCRYPTED HARDLINKED UNREADABLE LOSSY_NAME MOUNT_POINT`, internal `DELETED`. Serializes as a number.

### Entry and volume (`entry.rs`)
- `Entry { parent, flags, logical, allocated, modified, created, file_id, nlink }`, `Copy`. Times are
  `i64` microseconds since the Unix epoch, `0` = unknown (`util::filetime_to_micros`, `unix_to_micros`,
  `system_time_to_micros`, `now_micros`). Directories carry `logical = 0` unless the OS reports otherwise.
  CLOUD_ONLY entries MUST have `allocated = 0` (design call 5). The name is not in `Entry`: `Index::name(id)`.
- `VolumeInfo { id, key, root_path, label, fs: FsKind, case_sensitive, total_bytes, free_bytes }`.
  `key` is filesystem-safe lowercase (`c`, `a-dev`, `root`, `vol-1a2b3c4d`); see `scan::volume_key_from_path`.
  `root_path` is what `EntryId::ROOT` means (a mount point or any scanned directory).
- `IndexMeta { scanned_at, scanner, cursor: ChangeCursor, orphans, generation, scan_started }`. `scan_started` is when the last full scan began; the index keeps whole-second times, so a feed that reconciles by time (Linux inotify attach) re-checks entries stored in or after that second.
- Names are UTF-8. Non-Unicode OS names are converted lossily and flagged `LOSSY_NAME`; actions refuse
  to operate on a `LOSSY_NAME` entry by reconstructed path.

### Index and builder (`index.rs`)
- `IndexBuilder::new(info)` (root at slot 0), `IndexBuilder::fragment()` for worker threads.
  `add(parent, name, entry) -> EntryId`, `add_unordered(parent_key, name, entry)` (NTFS: parents resolved in
  `finish` by `file_id.lo` of directories and `set_root_key`), `graft(parent, fragment)`,
  `set_root_entry`, `meta_mut`, `finish() -> Result<Index>`. Unresolvable parents and parent cycles are
  attached under a synthetic `<orphaned>` directory and counted in `meta.orphans`.
- `Index` read API: `info() meta() root() len() slot_count() is_live() entry(id) name(id) parent(id)
  children(id) child_count(id) iter_ids() depth(id) path(id) lookup(&Path) lookup_child(parent,name)
  resolve(&Locator) links_of(FileId) is_counted(id) totals(id) all_totals()`.
- Mutation: `apply(&FsChange) -> ApplyOutcome`, `apply_all(&[FsChange]) -> ApplySummary`, `meta_mut()`,
  `compact() -> Vec<EntryId>` (old slot -> new id), `needs_compaction()`.
- Hard links: every name is its own `Entry`; bytes count ONCE. The live entry with the lowest `EntryId`
  among entries sharing a `FileId` is the counted one (`is_counted`). Directory totals therefore sum
  correctly: a parent's total equals the sum of its children's totals plus its own size. Directories and
  entries with `FileId::NONE` always count.
- `Totals { logical, allocated, files, dirs }`: subtree including the entry itself; `files` counts every
  non-directory name, `dirs` excludes the queried directory.
- Case rules come from `VolumeInfo::case_sensitive` for `lookup`, `lookup_child` and `FsChange` resolution.
- The shipped implementation is a Vec-based reference (O(subtree) totals). The core agent may swap the
  internals for struct-of-arrays + memmap but keeps this API and these semantics; the unit tests in
  `index.rs` are the acceptance tests.

### Change feeds (`change.rs`)
- `FsChange`: `Created{parent: Locator, name, entry}`, `Deleted{target}`, `Renamed{target, new_parent,
  new_name}`, `Resized{target, logical, allocated, modified}`, `AttrsChanged{target, flags, modified}`,
  `RescanNeeded{scope: Option<Locator>, reason}`.
- `Locator`: `Path(PathBuf)` (absolute), `Id(FileId)` (lowest-id live link), `Child{parent, name}`
  (USN style: parent id + name; picks a specific hard link). Feeds use whichever their OS provides.
- Semantics: `Created` is an UPSERT (existing child with that name, case rules applied, is updated in
  place; a file/dir type change replaces it). Deleting a directory removes its subtree. `Renamed` replaces
  an existing destination; moving a directory into itself yields `RescanRequested`. `Unresolved` is a
  normal outcome for events about things the index never saw; many of them for one directory means ask
  for a rescan of it.
- `ChangeCursor(Vec<u8>)`: opaque, persisted in `IndexMeta::cursor`. Helpers `from_u64s/to_u64s`.
  USN feed: `[journal_id, next_usn]`. FSEvents: `[event_id]` (+ volume uuid hash as second u64).
  inotify/fanotify: empty (not resumable).
- `trait ChangeFeed: Send { kind(); current_cursor(); attach(&Index) (default no-op; inotify adds
  watches here); next_batch(timeout, &CancelToken) -> Result<FeedBatch{changes, cursor, writes}> }`.
  Empty batch on timeout. Errors are fatal for that feed (caller rescans). `FeedBatch::cursor` is the
  position AFTER the batch; store it in the index only after applying the batch.
- `FeedStart::{Fresh, Resumed, Reset(reason)}` and `OpenedFeed { feed, start }` are what `open_feed` returns.
  `Reset` means the cursor was unusable and the caller MUST rescan (the feed already runs from "now").

### Scanners (`scan.rs`)
- `trait Scanner: Send + Sync { kind(); scan(root, &mut IndexBuilder, &ScanContext) -> Result<ScanReport> }`.
  `ScanContext { options: ScanOptions, cancel: CancelToken, progress: Arc<dyn ProgressSink> }`.
  A scanner never fails because individual entries are unreadable: skip, count in `ScanReport::skipped`,
  keep at most 100 `ScanIssue` samples. Observe `cancel` at least once per directory (`Error::Cancelled`).
  Do not cross filesystem boundaries unless `options.cross_filesystems`; emit such directories as
  leaf `MOUNT_POINT` entries. Symlinks, junctions and mount points are leaves (never followed).
  `ScanReport::start_cursor` is for scanners that capture a journal position themselves.
- `Probe { fs, mount_root, elevated, best_scanner, best_feed, case_sensitive, label, volume_key,
  total_bytes, free_bytes }`; `Probe::fallback(root)` is the always-valid floor; `Probe::volume_info(id,
  root)` builds the `VolumeInfo`.

### Persistence (`store.rs`)
- `IndexStore::acquire(path)` takes the exclusive writer lock (`<path>.lock`, OS advisory lock, never
  blocks; `Error::Locked` if held). `load()`, `save(&Index)` (atomic temp+rename, header magic `DSIX`,
  version, length, FNV-1a checksum, postcard body), `IndexStore::peek(path)` reads without a lock (safe because
  saves are atomic) for read-only tools. Corrupt/old files give `Error::Corrupt` / `UnsupportedVersion`:
  the caller rescans. One writer per index file: the service OR the in-process fallback, never both.
  File name: `IndexStore::index_path(dir, volume_key)` = `<dir>/<key>.dsidx`.

### Query and search (`query.rs`, `search.rs`)
- AST: `Query { raw, expr: Expr }`, `Expr::{All, And, Or, Not, Pred}`, `Predicate::{Name, Path, Ext, Size,
  Allocated, Modified, Created, In, Parent, Kind, Attr, Depth, Dupe}`, `TextMatch { pattern, mode:
  MatchMode, case_sensitive }`, `NumRange`, `TimeRange`/`TimeSpec` (relative times resolved against
  `SearchOptions::now`, so results are deterministic).
- The grammar is written out at the top of `query.rs`; `parse(&str) -> Result<Query, ParseError>`.
- `search(&[&Index], &Query, &SearchOptions, &CancelToken) -> Result<SearchResults{hits: Vec<Hit{volume,
  id, score}>, total_matches, elapsed}>`. Hits are resolved through the owning `Index` while the
  caller still holds its read lock.
- Shared helpers: `CancelToken`, `Micros`, `fold_name`, `volume_key_from_path`, `ProgressSink`/`NullProgress`.

## 3. Platform scanners: dirscape-scan and the three OS crates

Each OS crate is `#![cfg(windows)]` / `#![cfg(target_os = "macos")]` / `#![cfg(target_os = "linux")]` (empty
elsewhere) and exports EXACTLY these three functions plus its concrete scanner/feed types:

```rust
pub fn probe(root: &Path) -> Probe;
pub fn best_scanner(root: &Path, allow_privileged: bool) -> Option<Box<dyn Scanner>>;   // None = use walk
pub fn open_feed(root: &Path, resume: Option<&ChangeCursor>, allow_privileged: bool)
    -> dirscape_core::Result<Option<OpenedFeed>>;                                        // None = no live feed
```

Concrete types (stubs exist): `dirscape_scan_win::{MftScanner, UsnFeed}`,
`dirscape_scan_mac::{BulkScanner, FsEventsFeed}`, `dirscape_scan_linux::{StatxScanner, InotifyFeed}`.
`allow_privileged = false` must never return something that needs admin/root.

`dirscape-scan` is the only crate other agents call: `probe(root)`, `volume_info(root, id)`,
`choose_scanner(root, &ScanPolicy) -> Box<dyn Scanner>` (never fails; `WalkScanner` is the floor),
`open_change_feed(root, resume, &ScanPolicy)`, `WalkScanner::new()`. `ScanPolicy { allow_privileged, force }`.
`WalkScanner` ships as a correct single-threaded reference (tested on Windows and Linux); scan-win replaces
it with the parallel version (`FIND_FIRST_EX_LARGE_FETCH`, per-thread `IndexBuilder::fragment()` +
`graft`) keeping `WalkScanner::new()` and behavior.

### Index lifecycle (the service and the fallback engine both do this)
1. `info = dirscape_scan::volume_info(root, id)`; `store = IndexStore::acquire(index_path)`.
2. `store.load()`: on `Ok(Some(index))`, `open_change_feed(root, Some(&index.meta().cursor))`;
   `Resumed` -> `feed.attach(&index)`, loop; `Reset`/`Fresh`/error/no index -> full scan.
3. Full scan: open the feed first (`resume = None`) so changes during the scan are buffered; run
   `choose_scanner(..).scan(root, &mut builder, &ctx)`; `builder.finish()`; set `meta.scan_started` (taken before the scan), `meta.scanned_at`,
   `meta.scanner`, `meta.cursor = feed.current_cursor()` as captured at step "open feed"; `feed.attach(&index)`;
   `store.save(&index)`.
4. Loop: `feed.next_batch(..)` -> `index.apply_all(&batch.changes)` -> `index.meta_mut().cursor =
   batch.cursor` -> history `append_changes` -> publish `batch.writes` to the live feed. `rescans` in the
   summary trigger a scoped or full rescan. Save periodically and on shutdown; `compact()` when
   `needs_compaction()`.
5. Replaying already-applied changes is safe (`Created` upsert, `Unresolved` tolerated).

## 4. dirscape-sys (OS seams)

All signatures final and implemented (see the integration notes above).
- `dirs::DataDirs::discover()` -> `{service_data, user_data, config, logs, runtime}`; `index_dir(IndexRole)`,
  `history_dir(IndexRole)`, `action_log_dir()`, `config_file()`, `detectors_dir()`. `IndexRole::{Service,
  Fallback}`.
- `ipc`: `Endpoint::for_current_user()`, `Endpoint::for_user(&str)`, `Endpoint::service_default()`, `AccessPolicy::{CurrentUserOnly, UserSid(String)}`,
  `IpcListener::bind(&Endpoint, &AccessPolicy)`, `accept_timeout(Duration) -> Option<IpcStream>`,
  `ipc::connect(&Endpoint, Duration) -> IpcStream`, `IpcStream: Read + Write` with `try_clone`, `peer() ->
  PeerIdentity{user, pid}`, `set_read_timeout`, `shutdown`; `current_user_id()`.
  Windows: `\\.\pipe\dirscape-<SID>`, DACL = that SID + Administrators + SYSTEM, remote clients rejected,
  first-instance flag. Unix: `<runtime>/dirscape.sock`, dir 0700, socket 0600, peer uid checked.
- `trash::{trash(&Path) -> TrashReceipt, restore(&TrashReceipt) -> PathBuf}`.
- `link::{default_link_kind(), create_dir_link(link, target) -> LinkKind, read_dir_link(path), remove_dir_link(path)}`:
  junction on Windows, symlink elsewhere.
- `compression::{advise(dir, &AdviseOptions, &CancelToken) -> CompressionAdvice, apply(..), remove(..)}`,
  `CompressionMethod::{NtfsLzx, NtfsXpress8k, ApfsDecmpfs, BtrfsZstd}`.
- `service::{ServiceSpec, install, uninstall, start, stop, status, interactive_user_id, installed_user_id,
  run_under_supervisor(name, body), render_launch_agent_plist, render_systemd_user_unit}`.
- UI-only OS code (Mica/acrylic, NSVisualEffectView, KDE blur, tray, global hotkey) lives in `dirscape-ui`
  (it is tied to winit); sys has none of it.
- `SysError::{Io, Unsupported, NotElevated, AccessDenied, Conflict(PathBuf), NotFound(PathBuf), Cancelled, Other}`.

## 5. Wire protocol (dirscape-proto)

Transport: byte stream from `dirscape_sys::ipc`. Framing: one JSON object per line (UTF-8, compact, `\n`),
max `MAX_FRAME_BYTES` (16 MiB); `proto::frame::{write_frame, read_frame}` are implemented and tested.
Client -> server: `RequestFrame { id: u64 (non-zero, unique among in-flight), request }`. Server -> client:
`ReplyFrame { id, reply }` with `reply` = `{"kind":"response","response":..}` | `{"kind":"event","event":..}` |
`{"kind":"end"}` | `{"kind":"error","error":{code,message,pos?}}`. Enums are tagged: requests/responses/events
by `"type"` (snake_case), replies by `"kind"`.

Conversation rules (full text in `message.rs`): first frame is `hello` (client name/version/`proto`;
`PROTO_VERSION = 1`); exactly one terminal reply per request; `event` frames may precede it for streams and
progress; `live_feed_subscribe` -> `subscribed`, `write` events, ended by `cancel{target}` -> `end`; requests
may be pipelined, replies interleave by id; malformed frames get `error{bad_request}` with id 0 and the
connection stays open (three in a row close it).

Requests: `hello status search top tree diff timeline dupes cleanup live_feed_subscribe rescan cancel
shutdown`. Responses: `hello status search top tree diff timeline dupes cleanup subscribed rescan_started
ok`. Events: `write progress`. Error codes: `bad_request parse_error not_found proto_mismatch busy cancelled
unsupported denied unavailable internal`. All field-level types are in `dto.rs`; they are also the CLI
`--json` schema and the MCP tool results. Conventions: paths are absolute UTF-8 strings in native form;
sizes are `u64` bytes; times are `i64` micros since epoch; no `EntryId`s; enums are snake_case strings;
additive changes only (new fields get `#[serde(default)]`).

Traits (so CLI/UI never branch on "service or not"):
```rust
trait Client: Send { fn call(&mut self, Request, &mut dyn FnMut(Event) -> ControlFlow<()>) -> ClientResult<Response>;
                     /* provided: status search top tree diff timeline dupes cleanup rescan watch */ }
struct IpcClient; IpcClient::connect(&Endpoint, &ClientInfo, Duration) -> ClientResult<IpcClient>
trait Handler: Send + Sync + 'static { fn handle(&self, &RequestContext, Request, &mut dyn EventSink) -> Result<Response, ErrorBody>; }
fn serve_connection(reader, writer, peer, Arc<H>, &CancelToken);  struct Server<H>; Server::run(&CancelToken)
```
The service implements `Handler`; the in-process fallback engine implements `Client` by calling the same
`Handler` directly. `Handler::handle` runs on a worker thread per request and polls `ctx.cancel`.

## 6. dirscape-history and dirscape-tools

Both return `dirscape_proto` DTOs directly (never their own mirror types) so the service forwards them
unchanged. Public API (final signatures in the crates):

- `HistoryStore::{open (writer lock), open_read_only, record_snapshot(&Index, at, &SnapshotPolicy),
  list_snapshots, diff(&[&Index], &DiffRequest, now) -> DiffResponse, timeline(&[&Index], &TimelineRequest,
  now) -> TimelineResponse, append_changes, records_for(&Index, &[FsChange], at), recent_changes, prune(&RetentionPolicy,
  now), resolve_time(&TimePoint, now)}`. Snapshots are directory-level only (path, logical, allocated, files),
  default retention 30 days with a size cap, written atomically, versioned. `LiveWriteFeed::{new, publish(&[WriteEvent]),
  subscribe(LiveFilter, prime) -> Subscription, snapshot}`; `Subscription::recv(timeout)`.
- `tools::actionlog::ActionLog::{open, append, list, get, undo}` with `ActionRecord`/`ActionKind::{Trash,
  PermanentDelete, Relocate, Compress}`; `tools::delete::{preview_delete, trash_paths, permanent_delete}` (permanent
  delete needs the `PermanentDeleteToken` from the preview of the same path list); `tools::cleanup::{DetectorDef,
  Matcher::{DirName, Path, FileGlob}, builtin_detectors, load_detectors, run_detectors}` (detectors are JSON data files);
  `tools::dupes::find_duplicates`; `tools::relocate::{plan_relocate, execute_relocate}`;
  `tools::compress::{advise_folders, apply_logged}`.
- Safety rules (design anti-goals) are listed at the top of `dirscape-tools/src/lib.rs`: file actions run only in the
  user's process, every mutation is logged before success is returned, delete goes to the OS trash by default,
  roots and out-of-scope paths are refused, no elevated retries.

## 7. Data paths per OS

| | Service data | User data (fallback index, action log) | Config | Logs | IPC |
|---|---|---|---|---|---|
| Windows | `%ProgramData%\Dirscape` | `%LocalAppData%\Dirscape` | `%LocalAppData%\Dirscape\config.toml` | `<data>\logs` | `\\.\pipe\dirscape-<SID>` |
| macOS | `~/Library/Application Support/Dirscape` (same as user) | same | `.../Dirscape/config.toml` | `~/Library/Logs/Dirscape` | `.../Dirscape/dirscape.sock` |
| Linux | `$XDG_DATA_HOME/dirscape` (`~/.local/share/dirscape`) (same as user) | same | `$XDG_CONFIG_HOME/dirscape/config.toml` | `$XDG_STATE_HOME/dirscape/logs` | `$XDG_RUNTIME_DIR/dirscape.sock` (else `/tmp/dirscape-<uid>/`, 0700) |

Under a data dir: `index/<key>.dsidx` (+ `.dsidx.lock`, `.dsidx.tmp` during save), `history/<key>/...`;
under user data only: `actions/` (action log). User detectors: `<config>/detectors/*.json`. Resolve all of this through
`dirscape_sys::dirs::DataDirs`, never by hand. One index writer at a time per file (design call 3 and 9): the service
holds the lock; the fallback engine takes it only when the service endpoint is unreachable.

## 8. Test commands

- Windows: `tools\cargo-low.cmd test -p <crate>`; cross-check: `tools\cargo-low.cmd check -p <crate> --target <t>`.
- Linux: `wsl -d Ubuntu -e bash -lc "cd /mnt/a/dev/dirscape && CARGO_TARGET_DIR=$HOME/dirscape-target nice -n 10 cargo test -p <crate>"`.
- macOS code is compile-checked only here (`--target aarch64-apple-darwin`); write it against Apple docs, keep logic
  unit-testable (pure parsing/encoding functions outside the FFI shell), real runs happen in CI later.

## 9. Disks, agent output and the Disks panel

Contract between `dirscape-disk`, `dirscape-agent`, the CLI, the MCP server and the UI.

- Read side (`Reader`): `Layout` (disks, partitions, volumes), `HealthReport` per disk, `RaidSet` list. Nothing here writes.
  A health call that cannot answer (no privilege, virtual disk, tool missing) returns the reason instead of failing
  the whole call; front ends show it as a note.
- Write side (`DiskOps`, implemented once by `DiskManager`): plan, then `Confirmation` (last 4 characters of the disk
  serial, or the volume label for label, mount and unmount), then run. No force flag. System and boot disks, disks with
  no usable serial, and in-use volumes are refused at plan time and again at run time against a fresh inventory. The
  elevated step re-identifies the disk before its first write. The outcome is verified by re-reading the inventory.
  Every run is logged as JSON lines. The CLI is the only front end that calls it.
- CLI: `ds disks`, `ds disk <id>`, `ds disk health`, `ds raid` (read-only); `ds disk bench` and `ds disk scan`
  (no writes outside one temporary file); the change commands print the plan and run only with `--confirm`.
  `--agent` and `--json` never run a change.
- Agent output (`dirscape-agent`): `format` (tab-separated tables with named columns, `--fields`, `--offset`, footer
  that names the next page), `tokens::estimate` (average of bytes/4 and a word count), `classify` (is this shell
  command a slow listing or search that `ds` answers), `hook` (the `PreToolUse` handler: adds context, never blocks,
  exit 0). Column names per listing are in `docs/cli.md`.
- MCP (`ds mcp`): read tools `search`, `top`, `diff`, `dupes`, `cleanup_findings`, `live_feed_snapshot`, `disks`,
  `disk_health`, `raid_status`. Default `format` is compact text. The disk tools carry `readOnlyHint` and take no
  confirmation argument; no disk-changing tool exists, with or without `allow_writes`.
- UI Disks panel (`dirscape-ui`, `ui/disks.rs`, data in `diskdata.rs`): a mode switch at the left of the header
  (Explore, Disks; Ctrl or Cmd plus D toggles). Disk cards with health, metrics and volume usage; a detail pane with
  partitions, health and RAID; a commands card that prints the exact `ds disk ... ` lines from `dirscape_disk::hints`
  with "To run one, add: --confirm <serial-tail>". The slow reads (WMI, smartctl) run on one `DiskWorker` thread and
  wake the UI when done; the panel refreshes every 30 s while visible. There is no button that changes a disk, and a
  test walks every hit target in the panel to prove it. `dirscape-ui --render-png out.png --view disks [--demo-disks]
  [--select-disk n]` renders it headless (`--demo-disks` uses made-up disks, for docs and tests).
