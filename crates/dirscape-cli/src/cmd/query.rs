//! search, top, tree, diff, timeline.

use super::{basis, check_fields, fmt_for, page_limit, take_page, with_query};
use crate::cli::*;
use crate::conn::{Scope, Session, abs, abs_str};
use crate::err::{CliError, CliResult};
use crate::{fmt, out, render, when};
use dirscape_proto::*;

fn sort_dto(s: SortArg) -> SortDto {
    match s {
        SortArg::Relevance => SortDto::Relevance,
        SortArg::Name => SortDto::Name,
        SortArg::Path => SortDto::Path,
        SortArg::Size => SortDto::Size,
        SortArg::Allocated => SortDto::Allocated,
        SortArg::Modified => SortDto::Modified,
        SortArg::Created => SortDto::Created,
    }
}

pub fn search(g: &Global, a: SearchArgs) -> CliResult<()> {
    let mut query = a.query.join(" ");
    let mut scope_paths = Vec::new();
    let mut base = None;
    if let Some(w) = &a.within {
        let p = abs(w);
        let text = p.to_string_lossy().into_owned();
        if text.contains('"') {
            return Err(CliError::Usage("--in: a folder name with a double quote cannot be put in a query; use in:... in the query itself".into()));
        }
        query = format!("{query} in:\"{text}\"");
        scope_paths.push(p.clone());
        base = Some(p);
    }
    check_fields(g, render::NODE_FIELDS)?;
    let limit = page_limit(g, a.limit, 100);
    let mut req = SearchRequest::new(query.clone());
    req.limit = limit;
    req.offset = g.offset;
    req.sort = sort_dto(a.sort);
    req.reverse = a.reverse;
    req.include_dirs = !a.files;

    let mut s = Session::open(g, Scope::new(scope_paths))?;
    let resp = s.call(|c| c.search(req.clone())).map_err(|e| with_query(e, &query))?;

    let f = fmt_for(g, base);
    if g.json {
        out::json(&resp);
    } else if g.agent {
        out::emit(&render::search_agent(&resp, g.offset, &f));
    } else {
        out::emit(&render::search_human(&resp, &f));
        if !g.quiet {
            eprintln!(
                "{} ({:.1} ms){}",
                render::footer(resp.total_matches, g.offset, resp.hits.len()),
                resp.elapsed_us as f64 / 1000.0,
                if s.is_service() { "" } else { ", in-process" }
            );
        }
    }
    Ok(())
}

pub fn top(g: &Global, a: TopArgs) -> CliResult<()> {
    let path = a.path.as_deref().map(abs);
    let kind = if a.files {
        TopKind::Files
    } else if a.dirs {
        TopKind::Dirs
    } else {
        TopKind::Both
    };
    check_fields(g, render::NODE_FIELDS)?;
    let limit = a.limit.unwrap_or(20);
    let req = TopRequest {
        path: path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        count: render::fetch_count(g.offset, limit),
        by: basis(g),
        kind,
    };
    let mut s = Session::open(g, Scope::new(path.iter().cloned().collect()))?;
    let mut resp = s.call(|c| c.top(req.clone()))?;
    let mut f = fmt_for(g, path);
    f.page = take_page(g, &mut resp.items, limit, None);
    if g.json {
        out::json(&resp);
    } else if g.agent {
        out::emit(&render::top_agent(&resp, &f));
    } else {
        out::emit(&render::top_human(&resp, &f));
    }
    Ok(())
}

pub fn tree(g: &Global, a: TreeArgs) -> CliResult<()> {
    let path = a.path.as_deref().map(abs);
    let min_bytes = match &a.min_size {
        Some(s) => fmt::parse_size(s).map_err(CliError::Usage)?,
        None => 0,
    };
    let req = TreeRequest {
        path: path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        depth: a.depth,
        max_children: if g.agent && a.max_children == 15 { 10 } else { a.max_children },
        by: basis(g),
        min_bytes,
    };
    let mut s = Session::open(g, Scope::new(path.iter().cloned().collect()))?;
    let resp = s.call(|c| c.tree(req.clone()))?;
    let f = fmt_for(g, path);
    if g.json {
        out::json(&resp);
    } else if g.agent {
        out::emit(&render::tree_agent(&resp, &f));
    } else {
        out::emit(&render::tree_human(&resp, &f));
    }
    Ok(())
}

pub fn diff(g: &Global, a: DiffArgs) -> CliResult<()> {
    let since = when::parse_when(&a.since).map_err(CliError::Usage)?;
    let until = match &a.until {
        Some(u) => when::parse_when(u).map_err(CliError::Usage)?,
        None => TimePoint::Now,
    };
    let path = a.path.as_deref().map(abs);
    let by = basis(g);
    check_fields(g, render::DIFF_FIELDS)?;
    let limit = page_limit(g, a.limit, 100);
    let req = DiffRequest {
        since,
        until,
        path: path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        limit: render::fetch_count(g.offset, limit),
        by,
    };
    let mut s = Session::open(g, Scope::new(path.iter().cloned().collect()))?;
    let mut resp = s.call(|c| c.diff(req.clone()))?;
    let truncated = resp.truncated;
    let mut f = fmt_for(g, path);
    f.page = take_page(g, &mut resp.entries, limit, None);
    f.page.more |= truncated;
    resp.truncated = f.page.more;
    if g.json {
        out::json(&resp);
    } else if g.agent {
        out::emit(&render::diff_agent(&resp, by, &f));
    } else {
        out::emit(&render::diff_human(&resp, by, &f));
    }
    Ok(())
}

pub fn timeline(g: &Global, a: TimelineArgs) -> CliResult<()> {
    let from = when::parse_when(&a.since).map_err(CliError::Usage)?;
    let to = match &a.until {
        Some(u) => when::parse_when(u).map_err(CliError::Usage)?,
        None => TimePoint::Now,
    };
    let path = a.path.as_deref().map(abs);
    check_fields(g, render::TIMELINE_FIELDS)?;
    let limit = page_limit(g, a.points, 60);
    let req = TimelineRequest {
        path: path.as_ref().map(|p| abs_str(p)),
        from,
        to,
        max_points: render::fetch_count(g.offset, limit),
    };
    let mut s = Session::open(g, Scope::new(path.iter().cloned().collect()))?;
    let mut resp = s.call(|c| c.timeline(req.clone()))?;
    let mut f = fmt_for(g, None);
    f.page = take_page(g, &mut resp.points, limit, None);
    if g.json {
        out::json(&resp);
    } else if g.agent {
        out::emit(&render::timeline_agent(&resp, basis(g), &f));
    } else {
        out::emit(&render::timeline_human(&resp, basis(g)));
    }
    Ok(())
}
