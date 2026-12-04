//! Command line definition.

use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "ds",
    version,
    about = "Dirscape: instant file search, disk usage, history and cleanup",
    long_about = "Dirscape answers file and space questions from an index instead of walking the disk.\n\
                  With the background service running (dirscape-svc install) answers are instant and\n\
                  cover every volume; without it, ds indexes the folder you are in (or --root) in its\n\
                  own process.",
    propagate_version = true,
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Debug, Clone, Default)]
pub struct Global {
    /// Print JSON (the schema in docs/cli.md) instead of text
    #[arg(long, global = true, conflicts_with = "agent")]
    pub json: bool,
    /// Token-lean text for agents: tab-separated lines, relative paths, short footer
    #[arg(long, visible_alias = "compact", global = true)]
    pub agent: bool,
    /// Columns for --agent output, comma separated; each listing has its own set (docs/cli.md).
    /// Files and folders: path,name,size,logical,allocated,mtime,ctime,type,files,dirs,score,volume
    #[arg(long, global = true, value_delimiter = ',', value_name = "COLS")]
    pub fields: Vec<String>,
    /// Skip this many rows of a listing (the --agent footer says what to pass for the next page)
    #[arg(long, global = true, default_value_t = 0, value_name = "N")]
    pub offset: usize,
    /// Do not use the background service; index in this process
    #[arg(long, global = true)]
    pub no_service: bool,
    /// Folder to index when no service answers (repeatable; default: the current folder)
    #[arg(long = "root", global = true, value_name = "DIR")]
    pub roots: Vec<PathBuf>,
    /// Rank and total by apparent size instead of size on disk
    #[arg(long, global = true)]
    pub logical: bool,
    /// No notes on stderr
    #[arg(short, long, global = true)]
    pub quiet: bool,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Find files and folders (see the query language in docs/cli.md)
    Search(SearchArgs),
    /// Largest files and folders under a path
    Top(TopArgs),
    /// Folder tree with sizes
    Tree(TreeArgs),
    /// What grew, shrank, appeared or vanished since a point in time
    Diff(DiffArgs),
    /// Size of a folder over time
    Timeline(TimelineArgs),
    /// Duplicate files (size, then partial hash, then BLAKE3)
    Dupes(DupesArgs),
    /// Reclaimable data (build output, caches); lists, or moves to the trash with --delete
    Clean(CleanArgs),
    /// Live feed of file writes
    Watch(WatchArgs),
    /// Move a folder to another drive, optionally leaving a link behind
    Relocate(RelocateArgs),
    /// Sort a folder (by type, extension, year or month) or apply a list of moves from you or
    /// an AI agent; previews first, logged, undo with `ds undo`
    Organize(OrganizeArgs),
    /// Estimate or apply transparent compression
    Compress(CompressArgs),
    /// List logged actions, or undo one
    Undo(UndoArgs),
    /// Benchmark Dirscape (and competitors when installed); with --agent, measure agent output size
    Bench(BenchArgs),
    /// Every disk with its size, bus, partition style and volumes
    Disks,
    /// One disk's detail and health; `ds disk <subcommand>` benchmarks, scans and changes disks
    Disk(DiskArgs),
    /// RAID sets and storage pools with member states
    Raid,
    /// Agent integration: the Claude Code hook and the skill installer
    Agent(AgentArgs),
    /// Service and index status
    Status,
    /// Rescan from disk
    Rescan(RescanArgs),
    /// Run the MCP server on stdio
    Mcp,
}

#[derive(Args, Debug)]
pub struct SearchArgs {
    /// Query words (joined with spaces)
    #[arg(required = true, num_args = 1.., value_name = "QUERY")]
    pub query: Vec<String>,
    /// Only below this folder (adds `in:"<path>"` to the query)
    #[arg(long = "in", value_name = "DIR")]
    pub within: Option<PathBuf>,
    /// Maximum results (default 100, 20 with --agent)
    #[arg(short = 'n', long)]
    pub limit: Option<usize>,
    #[arg(long, value_enum, default_value_t = SortArg::Relevance)]
    pub sort: SortArg,
    /// Reverse the sort direction
    #[arg(long)]
    pub reverse: bool,
    /// Files only
    #[arg(long)]
    pub files: bool,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortArg {
    Relevance,
    Name,
    Path,
    Size,
    Allocated,
    Modified,
    Created,
}

#[derive(Args, Debug)]
pub struct TopArgs {
    /// Folder to look in (default: every indexed volume)
    pub path: Option<PathBuf>,
    #[arg(short = 'n', long)]
    pub limit: Option<usize>,
    /// Files only
    #[arg(long, conflicts_with = "dirs")]
    pub files: bool,
    /// Folders only
    #[arg(long)]
    pub dirs: bool,
}

#[derive(Args, Debug)]
pub struct TreeArgs {
    pub path: Option<PathBuf>,
    /// Levels below the path
    #[arg(short, long, default_value_t = 2)]
    pub depth: u32,
    /// Children shown per folder
    #[arg(long, default_value_t = 15)]
    pub max_children: usize,
    /// Hide children smaller than this (10mb, 1.5gb)
    #[arg(long, value_name = "SIZE")]
    pub min_size: Option<String>,
}

#[derive(Args, Debug)]
pub struct DiffArgs {
    /// Start point: 7d, 12h, 2w, 3mo, 2025-01-31, yesterday
    #[arg(long)]
    pub since: String,
    /// End point (default: now)
    #[arg(long)]
    pub until: Option<String>,
    /// Only below this folder
    pub path: Option<PathBuf>,
    #[arg(short = 'n', long)]
    pub limit: Option<usize>,
}

#[derive(Args, Debug)]
pub struct TimelineArgs {
    /// Folder (default: everything)
    pub path: Option<PathBuf>,
    #[arg(long, default_value = "30d")]
    pub since: String,
    #[arg(long)]
    pub until: Option<String>,
    /// Most points returned (default 60, 20 with --agent)
    #[arg(long)]
    pub points: Option<usize>,
}

#[derive(Args, Debug)]
pub struct DupesArgs {
    /// Folders to look in (default: everything indexed)
    pub paths: Vec<PathBuf>,
    /// Ignore files smaller than this
    #[arg(long, default_value = "1mb", value_name = "SIZE")]
    pub min_size: String,
    /// Most groups returned
    #[arg(short = 'n', long)]
    pub limit: Option<usize>,
    /// Suggest which copy to keep: newest, oldest, shortest, or a folder path
    #[arg(long, value_name = "RULE")]
    pub keep: Option<String>,
}

#[derive(Args, Debug)]
pub struct CleanArgs {
    /// Folders to look in (default: your home folder when no service runs)
    pub paths: Vec<PathBuf>,
    /// Ignore findings smaller than this
    #[arg(long, default_value = "10mb", value_name = "SIZE")]
    pub min_size: String,
    /// Only findings at least this safe (default: all to list, rebuildable to delete)
    #[arg(long, value_enum)]
    pub max_safety: Option<SafetyArg>,
    /// Only these detector ids (repeatable)
    #[arg(long = "detector", value_name = "ID")]
    pub detectors: Vec<String>,
    /// Move the listed findings to the trash (asks first)
    #[arg(long)]
    pub delete: bool,
    /// Do not ask
    #[arg(short, long)]
    pub yes: bool,
    #[arg(short = 'n', long)]
    pub limit: Option<usize>,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafetyArg {
    Safe,
    Rebuildable,
    Review,
}

#[derive(Args, Debug)]
pub struct WatchArgs {
    /// Only paths below this folder
    pub path: Option<PathBuf>,
    /// Hide writes slower than this many bytes per second
    #[arg(long, default_value_t = 0)]
    pub min_rate: u64,
    /// Stop after this many seconds
    #[arg(long = "for", value_name = "SECS")]
    pub for_secs: Option<u64>,
    /// Stop after this many events
    #[arg(long)]
    pub count: Option<usize>,
}

#[derive(Args, Debug)]
pub struct OrganizeArgs {
    /// Folder whose files to sort (with --by)
    pub dir: Option<PathBuf>,
    /// Sorting rule: type (Images, Documents, ...), ext, year or month
    #[arg(long, value_name = "RULE")]
    pub by: Option<String>,
    /// Put the sorted subfolders here instead of inside the folder itself
    #[arg(long, value_name = "DIR")]
    pub into: Option<PathBuf>,
    /// JSON list of moves, [{"from": "...", "to": "..."}] or {"moves": [...]}; "-" reads stdin
    #[arg(long, value_name = "FILE", conflicts_with = "by")]
    pub plan: Option<PathBuf>,
    /// Do the moves (default: preview only)
    #[arg(long)]
    pub apply: bool,
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Args, Debug)]
pub struct RelocateArgs {
    /// Folder to move
    pub from: PathBuf,
    /// New location of the folder (an existing folder here means "put it inside")
    pub to: PathBuf,
    /// Do not leave a junction/symlink at the old location
    #[arg(long)]
    pub no_link: bool,
    /// Skip the BLAKE3 verification (size and name check only)
    #[arg(long)]
    pub no_verify: bool,
    /// Copy only; keep the original in place
    #[arg(long)]
    pub keep_source: bool,
    /// Show the plan and stop
    #[arg(long)]
    pub dry_run: bool,
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Args, Debug)]
pub struct CompressArgs {
    /// Folder whose subfolders are advised on (default: the current folder)
    pub path: Option<PathBuf>,
    /// Compress the advised folders (asks first)
    #[arg(long)]
    pub apply: bool,
    /// Most folders advised
    #[arg(short = 'n', long, default_value_t = 10)]
    pub limit: usize,
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Args, Debug)]
pub struct UndoArgs {
    /// Action id from the list (omit to list recent actions)
    pub id: Option<String>,
    /// How many actions to list
    #[arg(short = 'n', long, default_value_t = 20)]
    pub limit: usize,
}

#[derive(Args, Debug)]
pub struct BenchArgs {
    /// Folder to index and search (default: the current folder)
    pub path: Option<PathBuf>,
    /// Search repetitions per query
    #[arg(long, default_value_t = 50)]
    pub runs: usize,
    /// Where results are written
    #[arg(long, default_value = "bench-results", value_name = "DIR")]
    pub out: PathBuf,
    /// Skip competitor tools even when installed
    #[arg(long)]
    pub no_competitors: bool,
    /// With --agent: the question list (default: integrations/agent-bench/questions.toml, built in)
    #[arg(long, value_name = "FILE")]
    pub questions: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct RescanArgs {
    /// Folder to rescan (default: everything)
    pub path: Option<PathBuf>,
    /// Wait until it finishes
    #[arg(long)]
    pub wait: bool,
}

// ---- disks -------------------------------------------------------------------------------

/// `ds disk <id>` shows one disk; the subcommands below read health, test a drive, or change it.
/// Everything that changes a disk prints a plan first and runs only with `--confirm`.
#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true, arg_required_else_help = true)]
pub struct DiskArgs {
    /// Disk id as `ds disks` prints it: detail, partitions, volumes and health
    #[arg(value_name = "ID")]
    pub id: Option<String>,
    #[command(subcommand)]
    pub op: Option<DiskCmd>,
}

#[derive(Subcommand, Debug)]
pub enum DiskCmd {
    /// SMART / NVMe health of every disk, or of one
    Health(DiskHealthArgs),
    /// Speed test: sequential and random reads and writes in a temporary file on a volume
    Bench(DiskBenchArgs),
    /// Read-only surface scan of a disk or device: finds unreadable ranges
    Scan(DiskScanArgs),
    /// Create, delete or resize a partition
    #[command(subcommand)]
    Partition(PartitionCmd),
    /// Format a volume or partition (erases it)
    Format(FormatArgs),
    /// Change a volume label
    Label(LabelArgs),
    /// Mount a volume
    Mount(MountArgs),
    /// Unmount a volume
    Unmount(UnmountArgs),
    /// Assign a drive letter (Windows)
    Letter(LetterArgs),
    /// Convert a blank disk between MBR and GPT
    Convert(ConvertArgs),
    /// Create a RAID set or storage pool from whole disks (erases them)
    RaidCreate(RaidCreateArgs),
    /// Add a disk to a RAID set
    RaidAdd(RaidAddArgs),
    /// Replace a RAID member with another disk
    RaidReplace(RaidReplaceArgs),
    /// Start a consistency check of a RAID set
    RaidScrub(RaidScrubArgs),
}

/// How a change is authorized. There is no force flag: without `--confirm` the plan is printed
/// and nothing happens.
#[derive(Args, Debug, Clone, Default)]
pub struct ConfirmArgs {
    /// Run the plan. Pass the last 4 characters of the disk serial (several disks: each tail,
    /// space separated), or the volume label for label, mount and unmount
    #[arg(long, value_name = "TEXT")]
    pub confirm: Option<String>,
}

#[derive(Args, Debug)]
pub struct DiskHealthArgs {
    /// Disk id (default: every disk)
    pub id: Option<String>,
}

#[derive(Args, Debug)]
pub struct DiskBenchArgs {
    /// Volume to test: drive letter (`D:`), mount point, volume id or a folder on it
    #[arg(value_name = "VOLUME")]
    pub volume: String,
    /// Size of the test file
    #[arg(long, default_value = "1gb", value_name = "SIZE")]
    pub size: String,
    /// Seconds for each random-access phase
    #[arg(long, default_value_t = 5, value_name = "SECS")]
    pub seconds: u64,
}

#[derive(Args, Debug)]
pub struct DiskScanArgs {
    /// Disk id (see `ds disks`), device path (`\\.\PhysicalDrive1`, `/dev/sdb`) or an image file
    #[arg(value_name = "DEVICE")]
    pub device: String,
    /// Stop after this many bytes (default: the whole device)
    #[arg(long, value_name = "SIZE")]
    pub size: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum PartitionCmd {
    /// New partition in free space
    Create(PartitionCreateArgs),
    /// Delete a partition and its data
    Delete(PartitionDeleteArgs),
    /// Grow or shrink a partition and its file system
    Resize(PartitionResizeArgs),
}

#[derive(Args, Debug)]
pub struct PartitionCreateArgs {
    /// Disk id
    pub disk: String,
    /// Size of the new partition (default: all free space)
    #[arg(long, value_name = "SIZE")]
    pub size: Option<String>,
    #[arg(long, value_enum)]
    pub fs: Option<FsArg>,
    #[arg(long)]
    pub label: Option<String>,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct PartitionDeleteArgs {
    /// Partition id as `ds disk <id>` prints it
    pub partition: String,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct PartitionResizeArgs {
    pub partition: String,
    /// New size
    pub size: String,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct FormatArgs {
    /// Volume (drive letter, mount point, id, label) or partition id
    pub target: String,
    #[arg(long, value_enum)]
    pub fs: FsArg,
    #[arg(long, default_value = "")]
    pub label: String,
    /// Write zeros instead of a quick format
    #[arg(long)]
    pub full: bool,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct LabelArgs {
    pub volume: String,
    pub label: String,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct MountArgs {
    pub volume: String,
    /// Where to mount it (default: the system's choice)
    #[arg(long = "at", value_name = "PATH")]
    pub mount_point: Option<String>,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct UnmountArgs {
    pub volume: String,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct LetterArgs {
    pub volume: String,
    /// Drive letter, `E` or `E:`
    pub letter: String,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct ConvertArgs {
    pub disk: String,
    #[arg(long, value_enum)]
    pub to: StyleArg,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct RaidCreateArgs {
    /// Disk ids to use, whole disks
    #[arg(required = true, num_args = 1.., value_name = "DISK")]
    pub members: Vec<String>,
    #[arg(long)]
    pub name: String,
    #[arg(long, value_enum)]
    pub level: RaidLevelArg,
    /// Default: the native one (storage-spaces, mdadm, apple-raid)
    #[arg(long, value_enum)]
    pub kind: Option<RaidKindArg>,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct RaidAddArgs {
    pub set: String,
    pub disk: String,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct RaidReplaceArgs {
    pub set: String,
    /// The member to remove, as `ds raid` prints it
    pub old_member: String,
    /// The disk that takes its place
    pub new_disk: String,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(Args, Debug)]
pub struct RaidScrubArgs {
    pub set: String,
    #[command(flatten)]
    pub confirm: ConfirmArgs,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsArg {
    Ntfs,
    Refs,
    Exfat,
    Fat32,
    Ext4,
    Xfs,
    Btrfs,
    Apfs,
    HfsPlus,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum StyleArg {
    Gpt,
    Mbr,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaidKindArg {
    StorageSpaces,
    Mdadm,
    AppleRaid,
    Lvm,
    Btrfs,
    Zfs,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaidLevelArg {
    Raid0,
    Raid1,
    Raid5,
    Raid6,
    Raid10,
    Linear,
    Simple,
    Mirror,
    Parity,
    DualParity,
}

// ---- agent integration -------------------------------------------------------------------

#[derive(Args, Debug)]
pub struct AgentArgs {
    #[command(subcommand)]
    pub op: AgentCmd,
}

#[derive(Subcommand, Debug)]
pub enum AgentCmd {
    /// Claude Code PreToolUse hook: reads the hook JSON on stdin, may print a tip. Warns only
    /// (never blocks) and always exits 0
    Hook,
    /// Install the Dirscape skill and the agent settings; shows what it will write first
    Install(AgentInstallArgs),
}

#[derive(Args, Debug)]
pub struct AgentInstallArgs {
    /// Claude Code: skill in ~/.claude/skills/dirscape, plus the MCP entry and hook to add
    #[arg(long)]
    pub claude: bool,
    /// Codex: skill in ~/.agents/skills/dirscape and `[mcp_servers.dirscape]` in config.toml
    #[arg(long)]
    pub codex: bool,
    /// Google Antigravity: skill in ~/.gemini/config/skills/dirscape and `mcpServers.dirscape`
    /// in ~/.gemini/config/mcp_config.json
    #[arg(long)]
    pub antigravity: bool,
    /// Do not ask
    #[arg(short, long)]
    pub yes: bool,
}
