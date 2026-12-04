//! dupes, clean, relocate, compress, undo. File actions run here, in the user's own process,
//! and are logged by `dirscape-tools`; the service never does them.

use super::{check_fields, confirm, dir_log, fmt_for, page_limit, take_page};
use crate::cli::*;
use crate::conn::{DefaultRoot, Scope, Session, abs, abs_str};
use crate::err::{CliError, CliResult};
use crate::schema::*;
use crate::{fmt, out, render};
use dirscape_core::CancelToken;
use dirscape_proto::*;
use dirscape_sys::compression::AdviseOptions;
use dirscape_tools::{ActionSource, compress as tcompress, delete, organize as torganize, relocate as trelocate};
use std::io::Write;
use std::path::PathBuf;

// ---- dupes -------------------------------------------------------------------------------

pub fn parse_keep(s: &str) -> KeepRule {
    match s.to_ascii_lowercase().as_str() {
        "newest" => KeepRule::Newest,
        "oldest" => KeepRule::Oldest,
        "shortest" | "shortest-path" => KeepRule::ShortestPath,
        _ => KeepRule::InFolder { path: abs_str(std::path::Path::new(s)) },
    }
}

pub fn dupes(g: &Global, a: DupesArgs) -> CliResult<()> {
    let paths: Vec<PathBuf> = a.paths.iter().map(|p| abs(p)).collect();
    let min_size = fmt::parse_size(&a.min_size).map_err(CliError::Usage)?;
    let limit = page_limit(g, a.limit, 50);
    let req = DupesRequest {
        paths: paths.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        min_size,
        max_groups: render::fetch_count(g.offset, limit),
        keep: a.keep.as_deref().map(parse_keep),
    };
    let mut s = Session::open(g, Scope::new(paths.clone()))?;
    let show_progress = out::stderr_is_terminal() && !g.quiet && !g.json && !g.agent;
    let mut last = std::time::Instant::now();
    let mut drew = false;
    let mut resp = s.call_or_local(|c| {
        c.dupes(req.clone(), &mut |p: ProgressDto| {
            if show_progress && last.elapsed() > std::time::Duration::from_millis(200) {
                last = std::time::Instant::now();
                let total = p.total.map(|t| format!("/{t}")).unwrap_or_default();
                eprint!("\r{} {}{}        ", p.stage, p.done, total);
                drew = true;
            }
        })
    })?;
    if drew {
        eprint!("\r{:40}\r", "");
    }
    let base = if paths.len() == 1 { paths.first().cloned() } else { None };
    let mut f = fmt_for(g, base);
    f.page = take_page(g, &mut resp.groups, limit, None);
    if g.json {
        out::json(&resp);
    } else if g.agent {
        out::emit(&render::dupes_agent(&resp, &f));
    } else {
        out::emit(&render::dupes_human(&resp, &f));
    }
    Ok(())
}

// ---- clean -------------------------------------------------------------------------------

fn safety_dto(s: SafetyArg) -> Safety {
    match s {
        SafetyArg::Safe => Safety::Safe,
        SafetyArg::Rebuildable => Safety::Rebuildable,
        SafetyArg::Review => Safety::Review,
    }
}

pub fn clean(g: &Global, a: CleanArgs) -> CliResult<()> {
    let paths: Vec<PathBuf> = a.paths.iter().map(|p| abs(p)).collect();
    let min_bytes = fmt::parse_size(&a.min_size).map_err(CliError::Usage)?;
    let max_safety = match (a.max_safety, a.delete) {
        (Some(s), _) => Some(safety_dto(s)),
        (None, true) => Some(Safety::Rebuildable),
        (None, false) => None,
    };
    let req = CleanupRequest {
        paths: paths.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        min_bytes,
        max_safety,
        detectors: a.detectors.clone(),
    };
    let mut scope = Scope::new(paths.clone());
    scope.default_root = DefaultRoot::Home;
    let mut s = Session::open(g, scope)?;
    let mut resp = s.call(|c| c.cleanup(req.clone()))?;
    let base = if paths.len() == 1 { paths.first().cloned() } else { None };
    let mut f = fmt_for(g, base);
    if a.delete {
        if let Some(n) = a.limit {
            resp.findings.truncate(n);
        }
    } else {
        check_fields(g, render::CLEAN_FIELDS)?;
        let found = resp.findings.len() as u64;
        let limit = page_limit(g, a.limit, usize::MAX);
        f.page = take_page(g, &mut resp.findings, limit, Some(found));
    }

    if !a.delete {
        if g.json {
            out::json(&resp);
        } else if g.agent {
            out::emit(&render::clean_agent(&resp, &f));
        } else {
            out::emit(&render::clean_human(&resp, &f));
            if !g.quiet && !resp.findings.is_empty() {
                eprintln!("Review the list, then run again with --delete to move the removable ones to the trash.");
            }
        }
        return Ok(());
    }

    // Deleting: only removable findings (never report-only), at most the chosen safety level.
    let selected: Vec<CleanupFinding> = resp.findings.iter().filter(|c| !c.report_only).cloned().collect();
    let total: u64 = selected.iter().map(|c| c.allocated).sum();
    if selected.is_empty() {
        if g.json {
            out::json(&CleanOutput { findings: vec![], total_allocated: 0, outcome: None });
        } else {
            out::emit("nothing to delete\n");
        }
        return Ok(());
    }
    if !g.json {
        let shown = CleanupResponse { findings: selected.clone(), total_allocated: total };
        out::emit(&if g.agent { render::clean_agent(&shown, &f) } else { render::clean_human(&shown, &f) });
    }
    confirm(
        &format!("Move {} item(s), {} on disk, to the trash?", selected.len(), fmt::size(total, false)),
        a.yes,
    )?;
    let log = dir_log()?;
    let targets: Vec<PathBuf> = selected.iter().map(|c| PathBuf::from(&c.path)).collect();
    let outcome = delete::trash_paths(&targets, &log, ActionSource::Cli)?;
    if g.json {
        out::json(&CleanOutput { findings: selected, total_allocated: total, outcome: Some(outcome) });
    } else {
        let line = format!(
            "moved {} item(s), {} to the trash{}",
            outcome.deleted,
            fmt::size(outcome.bytes, false),
            if outcome.action_id.is_empty() { String::new() } else { format!(" (undo with: ds undo {})", outcome.action_id) }
        );
        out::emitln(&line);
        for sk in &outcome.skipped {
            eprintln!("skipped {}: {}", sk.path, sk.reason);
        }
    }
    Ok(())
}

// ---- relocate ----------------------------------------------------------------------------

pub fn relocate(g: &Global, a: RelocateArgs) -> CliResult<()> {
    let from = abs(&a.from);
    let mut to = abs(&a.to);
    // An existing folder as destination means "inside it".
    if to.is_dir() {
        if let Some(name) = from.file_name() {
            to = to.join(name);
        }
    }
    let opts = trelocate::RelocateOptions {
        leave_link: !a.no_link,
        verify_hash: !a.no_verify,
        remove_source: !a.keep_source,
    };
    let plan = trelocate::plan_relocate(&from, &to, &opts)?;
    if !g.json {
        out::emitln(&format!(
            "move {} -> {}: {} files, {}, {} free at the destination{}",
            plan.from.display(),
            plan.to.display(),
            plan.files,
            fmt::size(plan.bytes, false),
            fmt::size(plan.dest_free, false),
            match (&plan.link, opts.remove_source) {
                (Some(k), true) => format!(", {k:?} left at the old location"),
                _ => String::new(),
            }
        ));
        for w in &plan.warnings {
            out::emitln(&format!("warning: {w}"));
        }
        for b in &plan.blockers {
            out::emitln(&format!("blocked: {b}"));
        }
    }
    if !plan.blockers.is_empty() {
        if g.json {
            out::json(&RelocateOutput { plan, dry_run: a.dry_run, outcome: None });
        }
        return Err(CliError::Exit(5));
    }
    if a.dry_run {
        if g.json {
            out::json(&RelocateOutput { plan, dry_run: true, outcome: None });
        }
        return Ok(());
    }
    confirm(
        &format!(
            "Copy {} to {}{}?",
            fmt::size(plan.bytes, false),
            plan.to.display(),
            if opts.remove_source { ", verify, then move the original to the trash" } else { "" }
        ),
        a.yes,
    )?;
    let log = dir_log()?;
    let cancel = CancelToken::new();
    let show = out::stderr_is_terminal() && !g.quiet && !g.json && !g.agent;
    let total = plan.bytes.max(1);
    let mut last = std::time::Instant::now();
    let outcome = trelocate::execute_relocate(&plan, &opts, &log, ActionSource::Cli, &cancel, &mut |done, _files| {
        if show && last.elapsed() > std::time::Duration::from_millis(250) {
            last = std::time::Instant::now();
            eprint!("\rcopied {} ({:.0}%)   ", fmt::size(done, false), done as f64 * 100.0 / total as f64);
        }
    })?;
    if show {
        eprint!("\r{:50}\r", "");
        let _ = std::io::stderr().flush();
    }
    if g.json {
        out::json(&RelocateOutput { plan, dry_run: false, outcome: Some(outcome) });
    } else {
        out::emitln(&format!(
            "copied {} files ({}), verified: {}, original {}{}",
            outcome.files_copied,
            fmt::size(outcome.bytes_copied, false),
            if outcome.verified { "yes" } else { "no" },
            if outcome.source_removed { "moved to the trash" } else { "left in place" },
            if outcome.action_id.is_empty() { String::new() } else { format!(" (undo with: ds undo {})", outcome.action_id) }
        ));
        for sk in &outcome.skipped {
            eprintln!("skipped {}: {}", sk.path, sk.reason);
        }
    }
    Ok(())
}

// ---- compress ----------------------------------------------------------------------------

pub fn compress(g: &Global, a: CompressArgs) -> CliResult<()> {
    let root = match &a.path {
        Some(p) => abs(p),
        None => abs(&std::env::current_dir()?),
    };
    let cancel = CancelToken::new();
    check_fields(g, render::COMPRESS_FIELDS)?;
    if a.apply && g.offset > 0 {
        return Err(CliError::Usage("--offset pages the advice list; it cannot be combined with --apply".into()));
    }
    let mut advice =
        tcompress::advise_folders(&root, &AdviseOptions::default(), render::fetch_count(g.offset, a.limit), &cancel)?;
    let more = render::page_vec(&mut advice, g.offset, a.limit);
    let items: Vec<CompressAdviceItem> = advice
        .iter()
        .map(|(p, adv)| CompressAdviceItem {
            path: p.to_string_lossy().into_owned(),
            method: adv.method,
            estimated_saved_bytes: adv.estimated_saved_bytes,
            ratio: adv.ratio,
            apply_supported: adv.apply_supported,
            note: adv.note.clone(),
        })
        .collect();

    let show = |applied: &[CompressApplied]| {
        if g.json {
            out::json(&CompressOutput { advice: items.clone(), applied: applied.to_vec() });
            return;
        }
        if g.agent {
            let mut f = fmt_for(g, Some(root.clone()));
            f.page = render::Page { offset: g.offset, limit: a.limit, more, total: None };
            out::emit(&render::compress_agent(&items, &f));
            return;
        }
        if items.is_empty() {
            out::emitln("nothing worth compressing here (or compression is not supported on this filesystem)");
            return;
        }
        let rows: Vec<Vec<String>> = items
            .iter()
            .map(|i| {
                vec![
                    fmt::size(i.estimated_saved_bytes, g.agent),
                    format!("{:.0}%", (1.0 - i.ratio as f64) * 100.0),
                    i.method.map(|m| format!("{m:?}")).unwrap_or_default(),
                    fmt::relative_to(&i.path, Some(&root)),
                ]
            })
            .collect();
        out::emit(&fmt::table(
            &["saves", "ratio", "method", "folder"],
            &[fmt::Align::Right, fmt::Align::Right, fmt::Align::Left, fmt::Align::Left],
            &rows,
        ));
        for i in items.iter().filter(|i| !i.note.is_empty()) {
            out::emitln(&format!("note ({}): {}", fmt::relative_to(&i.path, Some(&root)), i.note));
        }
    };

    if !a.apply {
        show(&[]);
        if !g.quiet && !g.json && !items.is_empty() {
            eprintln!("Run again with --apply to compress these folders (undo is logged).");
        }
        return Ok(());
    }

    let todo: Vec<(&PathBuf, &dirscape_sys::compression::CompressionAdvice)> =
        advice.iter().filter(|(_, adv)| adv.apply_supported && adv.method.is_some()).map(|(p, adv)| (p, adv)).collect();
    if todo.is_empty() {
        show(&[]);
        return Err(CliError::Refused("nothing can be compressed here: no folder where this system can apply compression".into()));
    }
    if !g.json {
        show(&[]);
    }
    let saved: u64 = todo.iter().map(|(_, adv)| adv.estimated_saved_bytes).sum();
    confirm(&format!("Compress {} folder(s), saving about {}?", todo.len(), fmt::size(saved, false)), a.yes)?;
    let log = dir_log()?;
    let mut applied = Vec::new();
    for (path, adv) in todo {
        let method = adv.method.expect("filtered above");
        let (action_id, outcome) =
            tcompress::apply_logged(path, method, &log, ActionSource::Cli, &cancel, &mut |_| {})?;
        applied.push(CompressApplied {
            path: path.to_string_lossy().into_owned(),
            action_id,
            files_done: outcome.files_done,
            files_skipped: outcome.files_skipped,
            bytes_before: outcome.bytes_before,
            bytes_after: outcome.bytes_after,
        });
    }
    if g.json {
        out::json(&CompressOutput { advice: items, applied });
    } else {
        for c in &applied {
            out::emitln(&format!(
                "compressed {}: {} -> {} (undo with: ds undo {})",
                fmt::relative_to(&c.path, Some(&root)),
                fmt::size(c.bytes_before, false),
                fmt::size(c.bytes_after, false),
                c.action_id
            ));
        }
    }
    Ok(())
}

// ---- undo --------------------------------------------------------------------------------

pub fn undo(g: &Global, a: UndoArgs) -> CliResult<()> {
    let log = dir_log()?;
    match &a.id {
        None => {
            check_fields(g, render::ACTION_FIELDS)?;
            let mut list = log.list(render::fetch_count(g.offset, a.limit))?;
            let mut f = fmt_for(g, None);
            f.page = take_page(g, &mut list, a.limit, None);
            if g.json {
                out::json(&ActionList { actions: list });
            } else if g.agent {
                out::emit(&render::actions_agent(&list, &f));
            } else {
                out::emit(&render::actions_human(&list));
            }
            Ok(())
        }
        Some(id) => {
            let outcome = log.undo(id, &CancelToken::new())?;
            if g.json {
                out::json(&outcome);
            } else {
                out::emitln(&format!("restored {} item(s) for action {}", outcome.restored, outcome.id));
                for sk in &outcome.skipped {
                    eprintln!("skipped {}: {}", sk.path, sk.reason);
                }
            }
            Ok(())
        }
    }
}

// ---- organize ----------------------------------------------------------------------------

/// Read a move list: `[{"from","to"}]` or `{"moves": [...]}`. Relative paths are taken from the
/// current folder.
pub fn parse_moves(text: &str) -> Result<Vec<torganize::Move>, String> {
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("plan is not JSON: {e}"))?;
    let list = match &v {
        serde_json::Value::Array(a) => a.clone(),
        serde_json::Value::Object(o) => match o.get("moves") {
            Some(serde_json::Value::Array(a)) => a.clone(),
            _ => return Err("plan object needs a \"moves\" array".into()),
        },
        _ => return Err("plan must be a list of {\"from\", \"to\"} objects".into()),
    };
    list.iter()
        .enumerate()
        .map(|(i, m)| {
            let get = |k: &str| {
                m.get(k)
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| abs(std::path::Path::new(s)))
                    .ok_or_else(|| format!("move {} has no \"{k}\" path", i + 1))
            };
            Ok(torganize::Move { from: get("from")?, to: get("to")? })
        })
        .collect()
}

/// Human/agent preview of a checked plan; `base` shortens paths.
pub(crate) fn organize_preview(plan: &torganize::OrganizePlan, base: Option<&std::path::Path>, agent: bool) -> String {
    let rel = |p: &str| fmt::relative_to(p, base);
    let mut s = String::new();
    if agent {
        for m in &plan.moves {
            s.push_str(&format!("{}\t{}\n", rel(&m.from), rel(&m.to)));
        }
        for k in &plan.skipped {
            s.push_str(&format!("skip\t{}\t{}\n", rel(&k.path), k.reason));
        }
        s.push_str(&format!("{} moves, {} new folders, {} skipped\n", plan.moves.len(), plan.new_dirs.len(), plan.skipped.len()));
        return s;
    }
    let rows: Vec<Vec<String>> = plan.moves.iter().map(|m| vec![rel(&m.from), "->".into(), rel(&m.to)]).collect();
    s.push_str(&fmt::table(&["from", "", "to"], &[fmt::Align::Left, fmt::Align::Left, fmt::Align::Left], &rows));
    if !plan.new_dirs.is_empty() {
        let names: Vec<String> = plan.new_dirs.iter().map(|d| rel(d)).collect();
        s.push_str(&format!("\nnew folders: {}\n", names.join(", ")));
    }
    if !plan.skipped.is_empty() {
        s.push_str(&format!("\nskipped {}:\n", plan.skipped.len()));
        for k in &plan.skipped {
            s.push_str(&format!("  {}: {}\n", rel(&k.path), k.reason));
        }
    }
    s.push_str(&format!("\n{} move(s), {}\n", plan.moves.len(), fmt::size(plan.bytes, false)));
    s
}

pub fn organize(g: &Global, a: OrganizeArgs) -> CliResult<()> {
    let (moves, base) = match (&a.plan, &a.by) {
        (Some(file), _) => {
            let text = if file.as_os_str() == "-" {
                let mut t = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut t)?;
                t
            } else {
                std::fs::read_to_string(file).map_err(|e| CliError::Io(format!("cannot read {}: {e}", file.display())))?
            };
            (parse_moves(&text).map_err(CliError::Usage)?, a.dir.as_deref().map(abs))
        }
        (None, Some(by)) => {
            let dir = abs(a.dir.as_deref().unwrap_or(std::path::Path::new(".")));
            let rule: torganize::SortRule = by.parse().map_err(CliError::Usage)?;
            let into = a.into.as_deref().map(abs);
            let moves = torganize::suggest(&dir, rule, into.as_deref())?;
            (moves, Some(dir))
        }
        (None, None) => {
            return Err(CliError::Usage(
                "say how to organize: --by type|ext|year|month, or --plan <moves.json> (a list of {\"from\", \"to\"})".into(),
            ));
        }
    };
    let plan = torganize::plan_moves(&moves);
    if !g.json {
        out::emit(&organize_preview(&plan, base.as_deref(), g.agent));
    }
    if plan.moves.is_empty() {
        if g.json {
            out::json(&OrganizeOutput { plan, applied: false, action_id: None, moved: 0 });
        } else if !g.quiet {
            out::emitln("nothing to move");
        }
        return Ok(());
    }
    if !a.apply {
        if g.json {
            out::json(&OrganizeOutput { plan, applied: false, action_id: None, moved: 0 });
        } else if !g.quiet {
            out::emitln("preview only: add --apply to move them (undo afterwards with `ds undo <id>`)");
        }
        return Ok(());
    }
    confirm(&format!("Move {} item(s)?", plan.moves.len()), a.yes)?;
    let log = dir_log()?;
    let rec = torganize::execute_plan(&plan, &log, ActionSource::Cli)?;
    let moved = match &rec.kind {
        dirscape_tools::actionlog::ActionKind::Organize { moves, .. } => moves.len(),
        _ => 0,
    };
    if g.json {
        out::json(&OrganizeOutput { plan, applied: true, action_id: Some(rec.id.clone()), moved });
    } else {
        for k in rec.skipped.iter().skip(plan.skipped.len()) {
            out::emitln(&format!("skipped {}: {}", k.path, k.reason));
        }
        out::emitln(&format!("moved {moved} item(s); undo with: ds undo {}", rec.id));
    }
    Ok(())
}
