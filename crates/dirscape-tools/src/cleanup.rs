//! Detectors are DATA: TOML or JSON files (`DetectorDef`). The builtin set is embedded in the
//! crate (`data/detectors/*.toml`); users add their own in `DataDirs::detectors_dir()`.
//!
//! Detection reads only the index (no disk access): a finding is a path plus its subtree totals.
//! Sizes are advisory; whoever deletes re-stats first.

use crate::util::{self, glob_any, glob_match, has_wildcard, skipped};
use crate::Result;
use dirscape_core::{EntryId, Index, Micros};
use dirscape_proto::{CleanupFinding, CleanupRequest, Safety, SkippedItem};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// How a detector finds candidates in the index (no disk access needed).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "match", rename_all = "snake_case")]
pub enum Matcher {
    /// A directory with this exact name (or one of `alt_names`). With markers it only matches
    /// when ALL `sibling_markers` exist in its PARENT directory (`target` next to
    /// `Cargo.toml`), OR ANY `child_markers` entry exists inside it (`CACHEDIR.TAG`,
    /// `pyvenv.cfg`). With no markers the name alone matches.
    DirName {
        name: String,
        #[serde(default)]
        alt_names: Vec<String>,
        #[serde(default)]
        sibling_markers: Vec<String>,
        #[serde(default)]
        child_markers: Vec<String>,
    },
    /// A fixed directory, with `~`, `$VAR` and `%VAR%` expanded (shader caches, Xcode
    /// DerivedData, `~/.cache`). `*` and `?` are allowed inside a path component. With
    /// `per_child` each direct child is its own finding and the folder itself is never offered
    /// (use it for folders that must keep existing, like temp and cache roots).
    Path {
        path: String,
        #[serde(default)]
        per_child: bool,
    },
    /// Files in a directory matching a glob (`|` separates alternatives) and older than
    /// `min_age_days` (old installers in Downloads). One finding per file.
    FileGlob {
        dir: String,
        pattern: String,
        #[serde(default)]
        min_age_days: u32,
    },
    /// Any file anywhere whose name matches the glob (Docker/WSL virtual disks).
    FileName { pattern: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectorDef {
    pub id: String,
    pub title: String,
    /// `windows`, `macos`, `linux`; empty = all.
    #[serde(default)]
    pub os: Vec<String>,
    pub matcher: Matcher,
    pub safety: Safety,
    /// "rebuilds on next cargo build".
    pub cost: String,
    /// Show but never offer to delete (Docker/WSL disks, journald, package caches).
    #[serde(default)]
    pub report_only: bool,
    /// Findings smaller than this many allocated bytes are dropped (keeps per-child lists short).
    #[serde(default)]
    pub min_bytes: u64,
}

#[derive(Deserialize)]
struct DetectorFile {
    #[serde(default)]
    detector: Vec<DetectorDef>,
}

const BUILTIN_FILES: &[(&str, &str)] = &[
    ("common.toml", include_str!("../data/detectors/common.toml")),
    ("windows.toml", include_str!("../data/detectors/windows.toml")),
    ("macos.toml", include_str!("../data/detectors/macos.toml")),
    ("linux.toml", include_str!("../data/detectors/linux.toml")),
];

fn parse_toml(text: &str) -> std::result::Result<Vec<DetectorDef>, String> {
    toml::from_str::<DetectorFile>(text).map(|f| f.detector).map_err(|e| e.to_string())
}

fn parse_json(text: &str) -> std::result::Result<Vec<DetectorDef>, String> {
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let v = match v {
        serde_json::Value::Object(ref o) if o.contains_key("detector") => o["detector"].clone(),
        other => other,
    };
    match v {
        serde_json::Value::Array(_) => serde_json::from_value(v).map_err(|e| e.to_string()),
        serde_json::Value::Object(_) => {
            serde_json::from_value::<DetectorDef>(v).map(|d| vec![d]).map_err(|e| e.to_string())
        }
        _ => Err("expected a detector object or an array of them".into()),
    }
}

/// Every embedded detector, for all operating systems.
pub fn all_builtin_detectors() -> Vec<DetectorDef> {
    let mut out = Vec::new();
    for (name, text) in BUILTIN_FILES {
        match parse_toml(text) {
            Ok(mut v) => out.append(&mut v),
            // Guarded by a unit test; a broken embedded file must not take the app down.
            Err(e) => debug_assert!(false, "builtin detector file {name} is invalid: {e}"),
        }
    }
    out
}

fn os_matches(def: &DetectorDef, os: &str) -> bool {
    def.os.is_empty() || def.os.iter().any(|o| o.eq_ignore_ascii_case(os))
}

/// Detectors compiled into the binary, filtered to the running OS.
pub fn builtin_detectors() -> Vec<DetectorDef> {
    all_builtin_detectors().into_iter().filter(|d| os_matches(d, std::env::consts::OS)).collect()
}

/// Load user detector files (`*.toml`, `*.json`) from a directory. Unreadable or invalid files
/// are listed, not fatal. A missing directory is an empty result.
pub fn load_detectors(dir: &Path) -> Result<(Vec<DetectorDef>, Vec<SkippedItem>)> {
    let mut defs = Vec::new();
    let mut bad = Vec::new();
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((defs, bad)),
        Err(e) => return Err(e.into()),
    };
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in rd {
        match entry {
            Ok(e) => files.push(e.path()),
            Err(e) => bad.push(skipped(dir, e.to_string())),
        }
    }
    files.sort();
    for p in files {
        let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if ext != "toml" && ext != "json" {
            continue;
        }
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) => {
                bad.push(skipped(&p, e.to_string()));
                continue;
            }
        };
        let parsed = if ext == "toml" { parse_toml(&text) } else { parse_json(&text) };
        match parsed {
            Ok(mut v) => defs.append(&mut v),
            Err(e) => bad.push(skipped(&p, format!("invalid detector file: {e}"))),
        }
    }
    Ok((defs, bad))
}

/// Builtin detectors for this OS with user detectors layered on top (same `id` replaces).
pub fn merged_detectors(user: Vec<DetectorDef>) -> Vec<DetectorDef> {
    let mut all = builtin_detectors();
    for u in user {
        if let Some(slot) = all.iter_mut().find(|d| d.id == u.id) {
            *slot = u;
        } else {
            all.push(u);
        }
    }
    all
}

// ---------------------------------------------------------------------------------------------
// Path patterns
// ---------------------------------------------------------------------------------------------

/// Expand `~`, `$VAR`, `${VAR}` and `%VAR%`. `None` if any referenced variable is unset.
pub fn expand_vars(s: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut out = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '~' && i == 0 && (chars.len() == 1 || chars[1] == '/' || chars[1] == '\\') {
            out.push_str(&env("HOME").or_else(|| env("USERPROFILE"))?);
            i += 1;
        } else if c == '%' {
            let end = chars[i + 1..].iter().position(|&x| x == '%')? + i + 1;
            let name: String = chars[i + 1..end].iter().collect();
            if name.is_empty() {
                return None;
            }
            out.push_str(&env(&name)?);
            i = end + 1;
        } else if c == '$' {
            if chars.get(i + 1) == Some(&'{') {
                let end = chars[i + 2..].iter().position(|&x| x == '}')? + i + 2;
                let name: String = chars[i + 2..end].iter().collect();
                out.push_str(&env(&name)?);
                i = end + 1;
            } else {
                let mut j = i + 1;
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                if j == i + 1 {
                    out.push('$');
                    i += 1;
                } else {
                    let name: String = chars[i + 1..j].iter().collect();
                    out.push_str(&env(&name)?);
                    i = j;
                }
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    Some(out)
}

/// A pattern split into a root and components (components may contain `*` / `?`).
fn split_pattern(expanded: &str) -> Option<(PathBuf, Vec<String>)> {
    let comps: Vec<String> =
        expanded.split(['/', '\\']).filter(|c| !c.is_empty()).map(|c| c.to_string()).collect();
    if comps.is_empty() {
        return None;
    }
    let is_drive = comps[0].len() == 2
        && comps[0].ends_with(':')
        && comps[0].chars().next().is_some_and(|c| c.is_ascii_alphabetic());
    if is_drive {
        return Some((PathBuf::from(format!("{}\\", comps[0])), comps[1..].to_vec()));
    }
    if expanded.starts_with('/') || expanded.starts_with('\\') {
        return Some((PathBuf::from(std::path::MAIN_SEPARATOR_STR), comps));
    }
    None
}

fn resolve_dirs(index: &Index, root: &Path, comps: &[String]) -> Vec<EntryId> {
    let first_wild = comps.iter().position(|c| has_wildcard(c)).unwrap_or(comps.len());
    let mut prefix = root.to_path_buf();
    for c in &comps[..first_wild] {
        prefix.push(c);
    }
    let Some(start) = index.lookup(&prefix) else { return Vec::new() };
    let mut cur = vec![start];
    for c in &comps[first_wild..] {
        let mut next = Vec::new();
        for id in cur {
            for ch in index.children(id) {
                if index.name(ch).is_some_and(|n| glob_match(c, n)) {
                    next.push(ch);
                }
            }
        }
        cur = next;
    }
    cur.into_iter().filter(|&id| index.entry(id).is_some_and(|e| e.is_dir())).collect()
}

// ---------------------------------------------------------------------------------------------
// Running detectors
// ---------------------------------------------------------------------------------------------

struct Cand {
    vol: usize,
    id: EntryId,
    def: usize,
    /// Higher wins ties between detectors that found the same path.
    specificity: u8,
}

fn subtree_last_modified(index: &Index, id: EntryId) -> Micros {
    let mut best = 0;
    let mut stack = vec![id];
    while let Some(cur) = stack.pop() {
        if let Some(e) = index.entry(cur) {
            best = best.max(e.modified);
        }
        stack.extend(index.children(cur));
    }
    best
}

fn dir_name_matches(index: &Index, id: EntryId, m: &Matcher) -> bool {
    let Matcher::DirName { sibling_markers, child_markers, .. } = m else { return false };
    if sibling_markers.is_empty() && child_markers.is_empty() {
        return true;
    }
    let parent = index.parent(id).unwrap_or(EntryId::NONE);
    let siblings_ok = !sibling_markers.is_empty()
        && !parent.is_none()
        && sibling_markers.iter().all(|mk| index.lookup_child(parent, mk).is_some());
    let child_ok =
        !child_markers.is_empty() && child_markers.iter().any(|mk| index.lookup_child(id, mk).is_some());
    siblings_ok || child_ok
}

/// Run detectors against indexes (read-only). Findings are sorted by allocated bytes
/// descending and never overlap (a nested finding inside a bigger one is dropped).
pub fn run_detectors(
    indexes: &[&Index],
    defs: &[DetectorDef],
    request: &CleanupRequest,
) -> Vec<CleanupFinding> {
    run_detectors_with(
        indexes,
        defs,
        request,
        &util::env_var,
        dirscape_core::util::now_micros(),
        std::env::consts::OS,
    )
}

/// `run_detectors` with the environment, clock and OS name injected (tests, remote indexes).
pub fn run_detectors_with(
    indexes: &[&Index],
    defs: &[DetectorDef],
    request: &CleanupRequest,
    env: &dyn Fn(&str) -> Option<String>,
    now: Micros,
    os: &str,
) -> Vec<CleanupFinding> {
    let active: Vec<usize> = (0..defs.len())
        .filter(|&i| {
            os_matches(&defs[i], os)
                && (request.detectors.is_empty() || request.detectors.contains(&defs[i].id))
        })
        .collect();

    // Name lookups for the single index pass.
    let mut dir_names: HashMap<String, Vec<usize>> = HashMap::new();
    let mut file_name_defs: Vec<usize> = Vec::new();
    for &d in &active {
        match &defs[d].matcher {
            Matcher::DirName { name, alt_names, .. } => {
                for n in std::iter::once(name).chain(alt_names.iter()) {
                    dir_names.entry(n.to_lowercase()).or_default().push(d);
                }
            }
            Matcher::FileName { .. } => file_name_defs.push(d),
            _ => {}
        }
    }

    let mut cands: Vec<Cand> = Vec::new();
    for (vi, index) in indexes.iter().enumerate() {
        if !dir_names.is_empty() || !file_name_defs.is_empty() {
            for id in index.iter_ids() {
                if id == EntryId::ROOT {
                    continue;
                }
                let Some(e) = index.entry(id) else { continue };
                let Some(name) = index.name(id) else { continue };
                if e.is_dir() {
                    if dir_names.is_empty() {
                        continue;
                    }
                    if let Some(ds) = dir_names.get(&name.to_lowercase()) {
                        for &d in ds {
                            let Matcher::DirName { name: n0, alt_names, .. } = &defs[d].matcher
                            else {
                                continue;
                            };
                            let exact_ok = index.info().case_sensitive.then(|| {
                                std::iter::once(n0).chain(alt_names.iter()).any(|n| n == name)
                            });
                            if exact_ok == Some(false) {
                                continue;
                            }
                            if dir_name_matches(index, id, &defs[d].matcher) {
                                cands.push(Cand { vol: vi, id, def: d, specificity: 2 });
                            }
                        }
                    }
                } else {
                    for &d in &file_name_defs {
                        if let Matcher::FileName { pattern } = &defs[d].matcher {
                            if glob_any(pattern, name) {
                                cands.push(Cand { vol: vi, id, def: d, specificity: 2 });
                            }
                        }
                    }
                }
            }
        }
        for &d in &active {
            match &defs[d].matcher {
                Matcher::Path { path, per_child } => {
                    let Some(exp) = expand_vars(path, env) else { continue };
                    let Some((root, comps)) = split_pattern(&exp) else { continue };
                    for dir in resolve_dirs(index, &root, &comps) {
                        if *per_child {
                            for ch in index.children(dir) {
                                cands.push(Cand { vol: vi, id: ch, def: d, specificity: 0 });
                            }
                        } else {
                            cands.push(Cand { vol: vi, id: dir, def: d, specificity: 1 });
                        }
                    }
                }
                Matcher::FileGlob { dir, pattern, min_age_days } => {
                    let Some(exp) = expand_vars(dir, env) else { continue };
                    let Some((root, comps)) = split_pattern(&exp) else { continue };
                    let min_age = i64::from(*min_age_days) * 86_400 * 1_000_000;
                    for d_id in resolve_dirs(index, &root, &comps) {
                        for ch in index.children(d_id) {
                            let (Some(e), Some(n)) = (index.entry(ch), index.name(ch)) else {
                                continue;
                            };
                            if e.is_dir() || !glob_any(pattern, n) {
                                continue;
                            }
                            if min_age > 0 && (e.modified == 0 || now - e.modified < min_age) {
                                continue;
                            }
                            cands.push(Cand { vol: vi, id: ch, def: d, specificity: 1 });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Turn candidates into findings, applying size, safety and scope filters.
    struct Built {
        cand: usize,
        finding: CleanupFinding,
        depth: u32,
    }
    let scopes: Vec<PathBuf> = request.paths.iter().map(PathBuf::from).collect();
    let mut built: Vec<Built> = Vec::new();
    for (ci, c) in cands.iter().enumerate() {
        let def = &defs[c.def];
        if request.max_safety.is_some_and(|m| def.safety > m) {
            continue;
        }
        let index = indexes[c.vol];
        let Some(path) = index.path(c.id) else { continue };
        if !scopes.is_empty()
            && !scopes
                .iter()
                .any(|s| util::path_starts_with(&path, s, !index.info().case_sensitive))
        {
            continue;
        }
        let Some(t) = index.totals(c.id) else { continue };
        if t.allocated == 0 && t.logical == 0 {
            continue;
        }
        if t.allocated < def.min_bytes.max(request.min_bytes) {
            continue;
        }
        built.push(Built {
            cand: ci,
            depth: index.depth(c.id).unwrap_or(0),
            finding: CleanupFinding {
                detector: def.id.clone(),
                title: def.title.clone(),
                volume: index.info().id.0,
                path: path.display().to_string(),
                logical: t.logical,
                allocated: t.allocated,
                files: t.files,
                safety: def.safety,
                cost: def.cost.clone(),
                report_only: def.report_only,
                last_modified: subtree_last_modified(index, c.id),
            },
        });
    }
    built.sort_by(|a, b| {
        b.finding
            .allocated
            .cmp(&a.finding.allocated)
            .then(a.depth.cmp(&b.depth))
            .then(cands[b.cand].specificity.cmp(&cands[a.cand].specificity))
            .then(a.finding.path.cmp(&b.finding.path))
    });

    // Drop findings nested inside (or equal to) a bigger kept one.
    let mut kept: Vec<CleanupFinding> = Vec::new();
    let mut kept_at: HashMap<(usize, EntryId), usize> = HashMap::new();
    let mut noted: HashSet<(usize, String)> = HashSet::new();
    for b in &built {
        let c = &cands[b.cand];
        let index = indexes[c.vol];
        let mut cur = c.id;
        let mut covered_by: Option<usize> = None;
        while !cur.is_none() {
            if let Some(&k) = kept_at.get(&(c.vol, cur)) {
                covered_by = Some(k);
                break;
            }
            cur = index.parent(cur).unwrap_or(EntryId::NONE);
        }
        match covered_by {
            None => {
                kept_at.insert((c.vol, c.id), kept.len());
                kept.push(b.finding.clone());
            }
            Some(k) => {
                // A report-only item inside something deletable must stay visible: deleting
                // the outer folder would take it too.
                if b.finding.report_only
                    && !kept[k].report_only
                    && kept[k].path != b.finding.path
                    && noted.insert((k, b.finding.path.clone()))
                {
                    kept[k].cost.push_str(&format!(
                        "; contains {} ({}), which deleting this would also remove",
                        b.finding.title, b.finding.path
                    ));
                }
            }
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::synthetic;

    fn root() -> &'static str {
        if cfg!(windows) { "C:\\data" } else { "/data" }
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> =
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k| m.get(k).cloned()
    }

    fn run(index: &Index, defs: &[DetectorDef], env: &dyn Fn(&str) -> Option<String>) -> Vec<CleanupFinding> {
        run_detectors_with(&[index], defs, &CleanupRequest::default(), env, 0, "any")
    }

    fn builtin_by_id(id: &str) -> DetectorDef {
        // OS filtering has its own test; clear it so every detector can run on any host.
        let mut d = all_builtin_detectors().into_iter().find(|d| d.id == id).unwrap_or_else(|| panic!("{id}"));
        d.os.clear();
        d
    }

    #[test]
    fn builtin_files_parse_and_cover_the_design() {
        let all = all_builtin_detectors();
        let mut ids: Vec<&str> = all.iter().map(|d| d.id.as_str()).collect();
        let n = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), n, "detector ids are unique");
        for need in [
            "rust-target", "node-modules", "python-venv", "python-pycache", "godot-import-cache",
            "directx-shader-cache", "nvidia-shader-cache", "amd-shader-cache", "steam-shader-cache",
            "docker-desktop-disk", "wsl-distro-disk", "windows-user-temp", "windows-update-download",
            "old-installers", "xcode-derived-data", "ios-simulators", "library-caches",
            "homebrew-cache", "user-cache", "journald-logs", "flatpak-system-runtimes",
            "apt-package-cache",
        ] {
            assert!(ids.contains(&need), "missing builtin detector {need}");
        }
        for d in &all {
            for o in &d.os {
                assert!(["windows", "macos", "linux"].contains(&o.as_str()), "{}: bad os {o}", d.id);
            }
            assert!(!d.cost.is_empty() && !d.title.is_empty(), "{}", d.id);
        }
        // Things that must never be offered for deletion.
        for id in ["docker-desktop-disk", "wsl-distro-disk", "journald-logs", "apt-package-cache"] {
            assert!(builtin_by_id(id).report_only, "{id} is report only");
        }
        assert!(!builtin_detectors().is_empty());
        assert!(builtin_detectors().iter().all(|d| os_matches(d, std::env::consts::OS)));
    }

    #[test]
    fn rust_target_needs_cargo_toml_or_cachedir_tag() {
        let idx = synthetic(
            root(),
            &[
                "dir proj", "file proj/Cargo.toml 10", "dir proj/target", "file proj/target/a.rlib 5000",
                "dir other", "dir other/target", "file other/target/x 7000",
                "dir tagged", "dir tagged/target", "file tagged/target/CACHEDIR.TAG 40", "file tagged/target/y 900",
            ],
        );
        let f = run(&idx, &[builtin_by_id("rust-target")], &|_| None);
        let paths: Vec<&str> = f.iter().map(|x| x.path.as_str()).collect();
        assert_eq!(f.len(), 2, "{paths:?}");
        assert!(paths.iter().any(|p| p.contains("proj") && p.ends_with("target")));
        assert!(paths.iter().any(|p| p.contains("tagged")));
        assert!(!paths.iter().any(|p| p.contains("other")), "no marker, not a cargo target");
        assert_eq!(f[0].allocated, 5000);
        assert_eq!(f[0].safety, Safety::Rebuildable);
        assert_eq!(f[0].cost, "rebuilds on next cargo build");
    }

    #[test]
    fn nested_findings_are_dropped_and_results_sorted() {
        let idx = synthetic(
            root(),
            &[
                "dir web", "file web/package.json 1", "dir web/node_modules", "file web/node_modules/big 9000",
                "dir web/node_modules/dep", "dir web/node_modules/dep/node_modules", "file web/node_modules/dep/node_modules/z 4000",
                "dir py", "dir py/__pycache__", "file py/__pycache__/m.pyc 100",
            ],
        );
        let defs = [builtin_by_id("node-modules"), builtin_by_id("python-pycache")];
        let f = run(&idx, &defs, &|_| None);
        assert_eq!(f.len(), 2, "nested node_modules folded into the outer one");
        assert_eq!(f[0].detector, "node-modules");
        assert_eq!(f[0].allocated, 13_000);
        assert_eq!(f[1].detector, "python-pycache");
        assert!(f[0].allocated >= f[1].allocated);
    }

    #[test]
    fn venv_needs_pyvenv_cfg_and_godot_needs_project_file() {
        let idx = synthetic(
            root(),
            &[
                "dir a", "dir a/.venv", "file a/.venv/pyvenv.cfg 10", "file a/.venv/lib 500",
                "dir b", "dir b/venv", "file b/venv/notes.txt 500",
                "dir g", "file g/project.godot 5", "dir g/.godot", "file g/.godot/cache 300",
                "dir h", "dir h/.godot", "file h/.godot/cache 300",
            ],
        );
        let defs = [builtin_by_id("python-venv"), builtin_by_id("godot-import-cache")];
        let f = run(&idx, &defs, &|_| None);
        assert_eq!(f.len(), 2);
        let sep = std::path::MAIN_SEPARATOR;
        assert!(f.iter().any(|x| x.detector == "python-venv" && x.path.ends_with(&format!("a{sep}.venv"))));
        assert!(f.iter().any(|x| x.detector == "godot-import-cache" && x.path.ends_with(&format!("g{sep}.godot"))));
    }

    #[test]
    fn path_detector_expands_env_and_per_child_hides_the_root() {
        let idx = synthetic(
            root(),
            &[
                "dir home", "dir home/cache", "dir home/cache/app1", "file home/cache/app1/f 20000000",
                "dir home/cache/app2", "file home/cache/app2/f 100", "file home/cache/loose 15000000",
            ],
        );
        let sep = std::path::MAIN_SEPARATOR;
        let home = format!("{}{sep}home", root());
        let def = DetectorDef {
            id: "t".into(),
            title: "T".into(),
            os: vec![],
            matcher: Matcher::Path { path: "$MYHOME/cache".into(), per_child: true },
            safety: Safety::Review,
            cost: "c".into(),
            report_only: false,
            min_bytes: 10 << 20,
        };
        let f = run(&idx, &[def.clone()], &env_of(&[("MYHOME", &home)]));
        let paths: Vec<String> = f.iter().map(|x| x.path.clone()).collect();
        assert_eq!(f.len(), 2, "{paths:?}");
        assert!(paths[0].ends_with("app1"));
        assert!(paths[1].ends_with("loose"));
        // Unset variable: no findings, no panic.
        assert!(run(&idx, &[def.clone()], &|_| None).is_empty());
        // Whole-folder form finds the folder itself.
        let mut whole = def;
        whole.matcher = Matcher::Path { path: "${MYHOME}/cache".into(), per_child: false };
        whole.min_bytes = 0;
        let f = run(&idx, &[whole], &env_of(&[("MYHOME", &home)]));
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].files, 3);
    }

    #[test]
    fn path_wildcards_expand_components() {
        let idx = synthetic(
            root(),
            &[
                "dir Packages", "dir Packages/Distro1", "dir Packages/Distro1/LocalState", "file Packages/Distro1/LocalState/a 10",
                "dir Packages/Distro2", "dir Packages/Distro2/LocalState", "file Packages/Distro2/LocalState/b 30",
                "dir Packages/Distro3", "dir Packages/Distro3/Other", "file Packages/Distro3/Other/c 99",
            ],
        );
        let sep = std::path::MAIN_SEPARATOR;
        let def = DetectorDef {
            id: "w".into(),
            title: "W".into(),
            os: vec![],
            matcher: Matcher::Path { path: format!("{}{sep}Packages{sep}*{sep}LocalState", root()), per_child: false },
            safety: Safety::Review,
            cost: "c".into(),
            report_only: true,
            min_bytes: 0,
        };
        let f = run(&idx, &[def], &|_| None);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].allocated, 30);
        assert!(f.iter().all(|x| x.report_only));
    }

    #[test]
    fn file_glob_respects_age_and_lists_each_file() {
        let day = 86_400i64 * 1_000_000;
        let now = 1_000 * day;
        let mut b = dirscape_core::IndexBuilder::new(dirscape_core::VolumeInfo::simple(
            dirscape_core::VolumeId(1),
            "x",
            root(),
        ));
        let dl = b.add(EntryId::ROOT, "Downloads", dirscape_core::Entry::dir());
        let file = |size, age_days: i64| dirscape_core::Entry::file(size, size).with_times(now - age_days * day, 0);
        b.add(dl, "old.exe", file(5_000_000, 200));
        b.add(dl, "new.exe", file(5_000_000, 3));
        b.add(dl, "notes.txt", file(5_000_000, 400));
        b.add(dl, "unknown.msi", file(5_000_000, 0).with_times(0, 0));
        let idx = b.finish().unwrap();
        let sep = std::path::MAIN_SEPARATOR;
        let def = DetectorDef {
            id: "inst".into(),
            title: "Installer".into(),
            os: vec![],
            matcher: Matcher::FileGlob {
                dir: format!("{}{sep}Downloads", root()),
                pattern: "*.exe|*.msi".into(),
                min_age_days: 90,
            },
            safety: Safety::Review,
            cost: "re-download".into(),
            report_only: false,
            min_bytes: 0,
        };
        let f = run_detectors_with(&[&idx], &[def], &CleanupRequest::default(), &|_| None, now, "any");
        assert_eq!(f.len(), 1);
        assert!(f[0].path.ends_with("old.exe"));
    }

    #[test]
    fn file_name_detector_finds_virtual_disks_report_only() {
        let idx = synthetic(
            root(),
            &["dir Docker", "dir Docker/wsl", "file Docker/wsl/docker_data.vhdx 90000000", "file Docker/other.vhdx 5"],
        );
        let f = run(&idx, &[builtin_by_id("docker-desktop-disk")], &|_| None);
        assert_eq!(f.len(), 1);
        assert!(f[0].report_only);
        assert_eq!(f[0].safety, Safety::Review);
    }

    #[test]
    fn request_filters_apply() {
        let idx = synthetic(
            root(),
            &[
                "dir p", "file p/Cargo.toml 1", "dir p/target", "file p/target/a 5000",
                "dir q", "dir q/__pycache__", "file q/__pycache__/m 50",
            ],
        );
        let defs = [builtin_by_id("rust-target"), builtin_by_id("python-pycache")];
        let go = |req: CleanupRequest| {
            run_detectors_with(&[&idx], &defs, &req, &|_| None, 0, "any")
        };
        assert_eq!(go(CleanupRequest::default()).len(), 2);
        assert_eq!(go(CleanupRequest { min_bytes: 1000, ..Default::default() }).len(), 1);
        let safe_only = go(CleanupRequest { max_safety: Some(Safety::Safe), ..Default::default() });
        assert_eq!(safe_only.len(), 1);
        assert_eq!(safe_only[0].detector, "python-pycache");
        let only = go(CleanupRequest { detectors: vec!["rust-target".into()], ..Default::default() });
        assert_eq!(only.len(), 1);
        let scoped = go(CleanupRequest {
            paths: vec![format!("{}{}q", root(), std::path::MAIN_SEPARATOR)],
            ..Default::default()
        });
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].detector, "python-pycache");
    }

    #[test]
    fn os_filter_excludes_other_platforms() {
        let idx = synthetic(root(), &["dir a", "dir a/__pycache__", "file a/__pycache__/x 10"]);
        let mut d = builtin_by_id("python-pycache");
        d.os = vec!["macos".into()];
        let on_mac = run_detectors_with(&[&idx], &[d.clone()], &CleanupRequest::default(), &|_| None, 0, "macos");
        let on_win = run_detectors_with(&[&idx], &[d], &CleanupRequest::default(), &|_| None, 0, "windows");
        assert_eq!(on_mac.len(), 1);
        assert!(on_win.is_empty());
    }

    #[test]
    fn report_only_inside_deletable_is_called_out() {
        let idx = synthetic(
            root(),
            &["dir w", "file w/package.json 1", "dir w/node_modules", "file w/node_modules/a 10", "file w/node_modules/ext4.vhdx 5000"],
        );
        let defs = [builtin_by_id("node-modules"), builtin_by_id("wsl-distro-disk")];
        let f = run(&idx, &defs, &|_| None);
        assert_eq!(f.len(), 1);
        assert!(f[0].cost.contains("WSL distribution virtual disk"), "{}", f[0].cost);
    }

    #[test]
    fn user_detector_files_load_from_toml_and_json_and_bad_ones_are_listed() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("mine.toml"),
            r#"[[detector]]
id = "unity-library"
title = "Unity Library"
safety = "rebuildable"
cost = "Unity reimports"
matcher = { match = "dir_name", name = "Library", sibling_markers = ["Assets"] }
"#,
        )
        .unwrap();
        std::fs::write(
            d.path().join("other.json"),
            r#"{"id":"j","title":"J","safety":"safe","cost":"c","matcher":{"match":"path","path":"~/x"}}"#,
        )
        .unwrap();
        std::fs::write(d.path().join("broken.toml"), "[[detector]]\nid = ").unwrap();
        std::fs::write(d.path().join("readme.txt"), "ignore me").unwrap();
        let (defs, bad) = load_detectors(d.path()).unwrap();
        let mut ids: Vec<&str> = defs.iter().map(|x| x.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, vec!["j", "unity-library"]);
        assert_eq!(bad.len(), 1);
        assert!(bad[0].path.ends_with("broken.toml"));
        assert!(load_detectors(&d.path().join("missing")).unwrap().0.is_empty());
        let merged = merged_detectors(defs);
        assert!(merged.iter().any(|x| x.id == "unity-library"));
    }

    #[test]
    fn expand_vars_handles_all_forms() {
        let env = env_of(&[("HOME", "/h"), ("A", "1"), ("ProgramFiles(x86)", "C:\\PF")]);
        assert_eq!(expand_vars("~/x", &env).unwrap(), "/h/x");
        assert_eq!(expand_vars("~", &env).unwrap(), "/h");
        assert_eq!(expand_vars("$A/${A}/%A%", &env).unwrap(), "1/1/1");
        assert_eq!(expand_vars("%ProgramFiles(x86)%\\S", &env).unwrap(), "C:\\PF\\S");
        assert!(expand_vars("$NOPE/x", &env).is_none());
        assert_eq!(expand_vars("a~b", &env).unwrap(), "a~b");
    }
}
