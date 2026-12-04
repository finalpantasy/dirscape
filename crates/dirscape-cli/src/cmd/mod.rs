//! Command implementations.

mod agent;
mod disk;
mod live;
mod query;
pub(crate) mod tools;

pub use tools::parse_keep;

use crate::cli::{Cli, Command, Global};
use crate::err::{CliError, CliResult};
use crate::render::{self, Fmt};
use dirscape_proto::SizeBasis;
use std::io::{BufRead, Write};
use std::path::PathBuf;

pub fn run(cli: Cli) -> CliResult<()> {
    let g = &cli.global;
    match cli.command {
        Command::Search(a) => query::search(g, a),
        Command::Top(a) => query::top(g, a),
        Command::Tree(a) => query::tree(g, a),
        Command::Diff(a) => query::diff(g, a),
        Command::Timeline(a) => query::timeline(g, a),
        Command::Dupes(a) => tools::dupes(g, a),
        Command::Clean(a) => tools::clean(g, a),
        Command::Relocate(a) => tools::relocate(g, a),
        Command::Organize(a) => tools::organize(g, a),
        Command::Compress(a) => tools::compress(g, a),
        Command::Undo(a) => tools::undo(g, a),
        Command::Watch(a) => live::watch(g, a),
        Command::Disks => disk::disks(g),
        Command::Disk(a) => disk::disk(g, a),
        Command::Raid => disk::raid(g),
        Command::Agent(a) => agent::run(g, a),
        Command::Status => live::status(g),
        Command::Rescan(a) => live::rescan(g, a),
        Command::Bench(a) => crate::bench::run(g, a),
        Command::Mcp => crate::mcp::run(g),
    }
}

pub fn basis(g: &Global) -> SizeBasis {
    if g.logical { SizeBasis::Logical } else { SizeBasis::Allocated }
}

pub fn fmt_for(g: &Global, base: Option<PathBuf>) -> Fmt {
    Fmt {
        by: basis(g),
        fields: g.fields.clone(),
        base,
        page: render::Page { offset: g.offset, ..render::Page::default() },
    }
}

/// Reject a `--fields` entry that the listing has no column for.
pub fn check_fields(g: &Global, columns: &[&str]) -> CliResult<()> {
    render::check_fields(columns, &g.fields).map_err(CliError::Usage)
}

/// Rows to show: `-n` when given, otherwise the view's default (20 with `--agent`).
pub fn page_limit(g: &Global, given: Option<usize>, human_default: usize) -> usize {
    given.unwrap_or(if g.agent { dirscape_agent::format::DEFAULT_LIMIT } else { human_default })
}

/// Page a fetched list in place and describe the page for the renderers.
pub fn take_page<T>(g: &Global, items: &mut Vec<T>, limit: usize, total: Option<u64>) -> render::Page {
    let more = render::page_vec(items, g.offset, limit);
    render::Page { offset: g.offset, limit, more, total }
}

/// Ask a yes/no question on the terminal. `yes` skips the question. Without a terminal and
/// without `yes`, nothing is confirmed: destructive commands never run unattended by accident.
pub fn confirm(question: &str, yes: bool) -> CliResult<()> {
    if yes {
        return Ok(());
    }
    if !crate::out::stdin_is_terminal() {
        return Err(CliError::Refused("not confirmed: run it from a terminal, or pass --yes to go ahead without asking".into()));
    }
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err(CliError::Refused("cancelled: nothing was changed".into()))
    }
}

/// Attach the query text to a parse error so the caret can be drawn under it.
pub fn with_query(e: CliError, query: &str) -> CliError {
    match e {
        CliError::Server(b, None) if b.code == dirscape_proto::ErrorCode::ParseError => {
            CliError::Server(b, Some(query.to_string()))
        }
        other => other,
    }
}

pub fn dir_log() -> CliResult<dirscape_tools::actionlog::ActionLog> {
    let dirs = dirscape_sys::dirs::DataDirs::discover()?;
    dirscape_tools::actionlog::ActionLog::open(&dirs.action_log_dir()).map_err(CliError::from)
}
