//! Spot expensive recursive listings and size scans in a shell command and name the `ds`
//! command that answers the same question from the index.
//!
//! The classifier works on the command text only (it never touches the disk). It understands
//! Bash and PowerShell (plus `cmd` builtins such as `dir /s`), pipelines, `sudo`/`time` prefixes,
//! and wrappers such as `bash -c "..."`, `powershell -Command "..."`, `cmd /c ...` and `wsl ...`.
//!
//! Policy:
//!
//! * Flag a command when it walks a tree: recursive `find`, `ls -R`, `Get-ChildItem -Recurse`,
//!   `dir /s`, `tree`, `du -a`, `du -sh *`, `rg --files /`, `fd x /`, `fdupes -r`, `where /r`.
//! * Never flag cheap commands: `ls` of one directory, `find -maxdepth 1` (or 2), `git ls-files`,
//!   `du -sh one-folder`, `Get-ChildItem` without `-Recurse`, content search (`rg pattern`,
//!   `grep -r`, `Select-String`), and index-backed lookups (`locate`, `mdfind`, `es.exe`).
//! * Never flag commands that change files (`find -delete`, `-exec rm`, `| xargs rm`,
//!   `Remove-Item`): `ds` is read-only and cannot replace them.
//! * Return `None` rather than guess.

use regex::Regex;
use std::sync::LazyLock;

/// Which shell the command string is for. `Auto` is for callers that do not know: PowerShell-only
/// spellings (`-Recurse`, `Get-ChildItem`) and `cmd` builtins are still understood, but ambiguous
/// ones (`ls -r`, `find "text"`) are given the Bash meaning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    Bash,
    PowerShell,
    Auto,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    /// Stable rule id, for tests and metrics: `find`, `ls-recursive`, `du`, `tree`, `dir-s`,
    /// `gci-recurse`, `rg-files`, `fd`, `disk-usage-tool`, `dupes-tool`, `where-r`.
    pub rule: &'static str,
    pub reason: &'static str,
    /// The equivalent `ds` command, ready to run.
    pub ds: String,
}

impl Suggestion {
    /// Short note for the agent (used as hook `additionalContext`).
    pub fn message(&self) -> String {
        format!(
            "Dirscape: {} Use `{}` instead: it answers from the index, --agent output is compact, and --offset pages it. Content search stays with rg.",
            self.reason, self.ds
        )
    }
}

/// Classify a shell command. `None` = cheap, unknown, or not replaceable by `ds`.
pub fn classify(command: &str, shell: Shell) -> Option<Suggestion> {
    classify_depth(command, shell, 0)
}

fn classify_depth(command: &str, shell: Shell, depth: u8) -> Option<Suggestion> {
    if depth > 3 || command.trim().is_empty() {
        return None;
    }
    let stmts = lex(command, shell);
    // A loop body in a later statement (`find ... | while read f; do rm "$f"; done`) changes files.
    let loops = stmts.iter().any(|s| s.stages.iter().any(|st| matches!(st[0].text.as_str(), "while" | "for" | "read" | "do")));
    if loops && stmts.iter().any(Stmt::mutates) {
        return None;
    }
    for stmt in stmts {
        if stmt.mutates() {
            continue;
        }
        for stage in &stmt.stages {
            if let Some(s) = analyze_stage(stage, &stmt, shell, depth) {
                return Some(s);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Tok {
    text: String,
    quoted: bool,
}

#[derive(Debug, Default)]
struct Stmt {
    stages: Vec<Vec<Tok>>,
    /// Lowercased source text of the statement (for feature regexes).
    raw: String,
}

impl Stmt {
    fn mutates(&self) -> bool {
        const MUT: &[&str] = &[
            "rm", "rmdir", "mv", "cp", "chmod", "chown", "shred", "unlink", "truncate", "rsync", "scp",
            "tar", "zip", "7z", "robocopy", "xcopy", "del", "erase", "rd", "ren", "move", "copy",
            "remove-item", "move-item", "copy-item", "rename-item", "set-content", "out-file",
            "compress-archive", "set-itemproperty", "ri", "mi", "cpi", "rni",
        ];
        self.stages.iter().flatten().any(|t| !t.quoted && MUT.contains(&t.text.to_ascii_lowercase().as_str()))
    }
}

#[allow(unused_assignments)]
fn lex(cmd: &str, shell: Shell) -> Vec<Stmt> {
    let ps = shell == Shell::PowerShell;
    // Backslash escapes only exist in Bash; in cmd and PowerShell it is a path separator.
    let posix = shell == Shell::Bash;
    let mut stmts: Vec<Stmt> = Vec::new();
    let mut stages: Vec<Vec<Tok>> = vec![Vec::new()];
    let mut cur = String::new();
    let mut has = false;
    let mut quoted = false;
    let mut start = 0usize;
    let mut it = cmd.char_indices().peekable();

    macro_rules! flush {
        () => {
            if has {
                stages.last_mut().unwrap().push(Tok { text: std::mem::take(&mut cur), quoted });
            }
            has = false;
            quoted = false;
        };
    }
    macro_rules! new_stage {
        () => {
            if !stages.last().unwrap().is_empty() {
                stages.push(Vec::new());
            }
        };
    }
    macro_rules! end_stmt {
        ($end:expr) => {
            let end: usize = $end;
            let raw = cmd.get(start.min(end)..end).unwrap_or("").to_ascii_lowercase();
            let st = std::mem::replace(&mut stages, vec![Vec::new()]);
            let st: Vec<Vec<Tok>> = st.into_iter().filter(|s| !s.is_empty()).collect();
            if !st.is_empty() {
                stmts.push(Stmt { stages: strip_redirects(st), raw });
            }
            start = end + 1;
        };
    }

    while let Some((idx, c)) = it.next() {
        match c {
            '\'' => {
                has = true;
                quoted = true;
                loop {
                    match it.next() {
                        None => break,
                        Some((_, '\'')) => {
                            if ps && matches!(it.peek(), Some((_, '\''))) {
                                cur.push('\'');
                                it.next();
                            } else {
                                break;
                            }
                        }
                        Some((_, ch)) => cur.push(ch),
                    }
                }
            }
            '"' => {
                has = true;
                quoted = true;
                loop {
                    match it.next() {
                        None => break,
                        Some((_, '"')) => {
                            if ps && matches!(it.peek(), Some((_, '"'))) {
                                cur.push('"');
                                it.next();
                            } else {
                                break;
                            }
                        }
                        Some((_, '`')) if ps => {
                            if let Some((_, n)) = it.next() {
                                cur.push(n);
                            }
                        }
                        Some((_, '\\')) if !ps => match it.peek() {
                            Some(&(_, n)) if matches!(n, '"' | '\\' | '$' | '`') => {
                                cur.push(n);
                                it.next();
                            }
                            _ => cur.push('\\'),
                        },
                        Some((_, ch)) => cur.push(ch),
                    }
                }
            }
            '`' if ps => {
                if let Some((_, n)) = it.next() {
                    cur.push(n);
                    has = true;
                }
            }
            '\\' if posix => match it.peek() {
                Some(&(_, n))
                    if matches!(n, '(' | ')' | '"' | '\'' | ';' | ' ' | '&' | '|' | '<' | '>' | '*' | '?' | '$' | '[') =>
                {
                    cur.push(n);
                    has = true;
                    it.next();
                }
                _ => {
                    cur.push('\\');
                    has = true;
                }
            },
            '#' if !has => {
                for (_, ch) in it.by_ref() {
                    if ch == '\n' {
                        break;
                    }
                }
                flush!();
                end_stmt!(idx);
            }
            '\n' | ';' => {
                flush!();
                end_stmt!(idx);
            }
            '|' => {
                flush!();
                if matches!(it.peek(), Some((_, '|'))) {
                    it.next();
                    end_stmt!(idx);
                } else {
                    new_stage!();
                }
            }
            '&' => {
                if cur.ends_with('>') {
                    cur.push('&');
                    continue;
                }
                flush!();
                if matches!(it.peek(), Some((_, '&'))) {
                    it.next();
                    end_stmt!(idx);
                } else if !ps {
                    end_stmt!(idx);
                }
            }
            '(' | ')' => {
                flush!();
                new_stage!();
            }
            '{' | '}' if ps => {
                flush!();
                new_stage!();
            }
            '>' | '<' => {
                cur.push(c);
                has = true;
            }
            c if c.is_whitespace() => {
                flush!();
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    flush!();
    end_stmt!(cmd.len());
    stmts
}

/// Drop `> file`, `2>&1`, `&> x` and `< in` tokens.
fn strip_redirects(stages: Vec<Vec<Tok>>) -> Vec<Vec<Tok>> {
    stages
        .into_iter()
        .map(|stage| {
            let mut out = Vec::with_capacity(stage.len());
            let mut skip_next = false;
            for t in stage {
                if skip_next {
                    skip_next = false;
                    continue;
                }
                if !t.quoted {
                    let body = t.text.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
                    if body.starts_with('>') || body.starts_with('<') {
                        if body.trim_start_matches(['>', '<']).is_empty() {
                            skip_next = true;
                        }
                        continue;
                    }
                }
                out.push(t);
            }
            out
        })
        .filter(|s: &Vec<Tok>| !s.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

macro_rules! re {
    ($p:expr) => {{
        static R: LazyLock<Regex> = LazyLock::new(|| Regex::new($p).unwrap());
        &*R
    }};
}

/// Single-quote an argument unless it is plainly safe.
fn q(s: &str) -> String {
    if !s.is_empty() && re!(r"^[A-Za-z0-9_./:~=+@%-]+$").is_match(s) {
        s.to_string()
    } else if s.contains('\'') {
        format!("\"{s}\"")
    } else {
        format!("'{s}'")
    }
}

fn is_flag(a: &str) -> bool {
    a.len() > 1 && a.starts_with('-')
}

fn cmd_name(word: &str) -> String {
    let base = word.rsplit(['/', '\\']).next().unwrap_or(word).to_ascii_lowercase();
    base.strip_suffix(".exe").map(str::to_string).unwrap_or(base)
}

/// Roots where a recursive walk is expensive by definition: filesystem and drive roots, home
/// directories, and the top-level system folders.
pub fn is_broad_root(p: &str) -> bool {
    let t = p.trim();
    if t == "/" || t == "\\" {
        return true;
    }
    let n = t.trim_end_matches(['/', '\\']).to_ascii_lowercase();
    if n.is_empty() {
        return false;
    }
    const ROOTS: &[&str] = &[
        "~", "$home", "${home}", "$env:userprofile", "%userprofile%", "..", "/home", "/usr", "/var",
        "/opt", "/mnt", "/etc", "/srv", "/media", "/root", "/users", "/volumes", "/library",
        "/system", "/applications", "/private", "/nix", "c:\\users", "c:/users", "c:\\windows",
        "c:\\program files", "c:\\programdata",
    ];
    ROOTS.contains(&n.as_str())
        || re!(r"^[a-z]:$").is_match(&n)
        || re!(r"^/mnt/[a-z]$").is_match(&n)
        || re!(r"^/mnt/[a-z]/(users|windows|program files)$").is_match(&n)
        || re!(r"^/(home|users)/[^/]+$").is_match(&n)
}

fn path_or_dot(p: Option<&str>) -> String {
    p.filter(|s| !s.is_empty()).unwrap_or(".").to_string()
}

fn tree_cmd(path: &str, depth: u32) -> String {
    format!("ds tree {} -d {depth} --agent", q(path))
}

fn top_cmd(path: &str, kind: &str, n: usize) -> String {
    let mut s = format!("ds top {}", q(path));
    if !kind.is_empty() {
        s.push(' ');
        s.push_str(kind);
    }
    s.push_str(&format!(" -n {n} --agent"));
    s
}

/// Features read from the statement text around a listing command.
struct Feat {
    raw: String,
}

impl Feat {
    fn counts(&self) -> bool {
        re!(r"(\bwc\b|measure-object|\bmeasure\b)").is_match(&self.raw)
    }
    fn sums(&self) -> bool {
        re!(r"(measure-object|\bmeasure\b)[^|]*-sum|awk[^|]*\+=").is_match(&self.raw)
    }
    fn sorts_by_size(&self) -> bool {
        re!(r"sort(-object)?\s+[^|]*\b(length|size)\b|(^|\s|\|)sort\s+(-\S+\s+)*-[a-z]*[nh]|-printf\s+\S*%s").is_match(&self.raw)
    }
    fn limit(&self) -> Option<usize> {
        let r = &self.raw;
        re!(r"\bhead\s+(?:-n\s*|-)(\d+)")
            .captures(r)
            .or_else(|| re!(r"-first\s+(\d+)").captures(r))
            .and_then(|c| c[1].parse().ok())
    }
    fn hashes(&self) -> bool {
        re!(r"get-filehash|\b(md5|sha1|sha256|sha512|b3)sum\b|\bcksum\b|certutil\s+-hashfile").is_match(&self.raw)
    }
    fn content_search(&self) -> bool {
        re!(r"select-string|\bsls\b|xargs\s+(-\S+\s+)*(grep|egrep|fgrep|rg|ag|sed|awk|cat|file|wc)\b").is_match(&self.raw)
    }
    /// Query terms from PowerShell `Where-Object` clauses.
    fn ps_terms(&self) -> Vec<String> {
        let r = &self.raw;
        let unit = |s: &str| match s {
            "days" => "d",
            "hours" => "h",
            _ => "m",
        };
        let mut t = Vec::new();
        if let Some(c) = re!(r"lastwritetime\s+-(gt|ge)\s+\(?get-date\)?\.add(days|hours|minutes)\(\s*-(\d+)\s*\)").captures(r) {
            t.push(format!("modified:<{}{}", &c[3], unit(&c[2])));
        } else if let Some(c) = re!(r"lastwritetime\s+-(lt|le)\s+\(?get-date\)?\.add(days|hours|minutes)\(\s*-(\d+)\s*\)").captures(r) {
            t.push(format!("modified:>{}{}", &c[3], unit(&c[2])));
        }
        if let Some(c) = re!(r"\blength\s+-(gt|ge)\s+(\d+(?:\.\d+)?)\s*(kb|mb|gb|tb)?").captures(r) {
            t.push(format!("size:>{}{}", &c[2], c.get(3).map_or("", |m| m.as_str())));
        } else if let Some(c) = re!(r"\blength\s+-(lt|le)\s+(\d+(?:\.\d+)?)\s*(kb|mb|gb|tb)?").captures(r) {
            t.push(format!("size:<{}{}", &c[2], c.get(3).map_or("", |m| m.as_str())));
        }
        if let Some(c) = re!(r#"extension\s+-i?eq\s+['"]\.?(\w+)['"]"#).captures(r) {
            t.push(format!("ext:{}", &c[1]));
        }
        if let Some(c) = re!(r#"\bname\s+-i?like\s+['"]([^'"]+)['"]"#).captures(r) {
            t.push(c[1].to_string());
        } else if let Some(c) = re!(r#"\bname\s+-i?match\s+['"]([^'"]+)['"]"#).captures(r) {
            t.push(format!("regex:{}", &c[1]));
        }
        t
    }
}

fn mk(rule: &'static str, reason: &'static str, ds: String) -> Option<Suggestion> {
    Some(Suggestion { rule, reason, ds })
}

fn search_cmd(parts: &[String], inside: Option<&str>, files: bool, feat: &Feat) -> String {
    let mut s = format!("ds search {}", q(&parts.join(" ")));
    if let Some(p) = inside.filter(|p| *p != ".") {
        s.push_str(&format!(" --in {}", q(p)));
    }
    if files {
        s.push_str(" --files");
    }
    if feat.counts() && !feat.sums() {
        s.push_str(" -n 1");
    } else if let Some(n) = feat.limit() {
        s.push_str(&format!(" -n {n}"));
    }
    if feat.sorts_by_size() {
        s.push_str(" --sort size");
    }
    s.push_str(" --agent");
    s
}

// ---------------------------------------------------------------------------------------------
// Stage analysis
// ---------------------------------------------------------------------------------------------

/// Index of the command word after `sudo`, `time`, `VAR=x` and similar prefixes.
fn command_index(w: &[Tok]) -> Option<usize> {
    let mut i = 0;
    while i < w.len() {
        let t = w[i].text.as_str();
        match t.to_ascii_lowercase().as_str() {
            "sudo" | "doas" | "time" | "nice" | "ionice" | "nohup" | "command" | "builtin" | "exec" | "env"
            | "stdbuf" | "call" => {
                i += 1;
                while i < w.len() && is_flag(&w[i].text) {
                    let f = w[i].text.as_str();
                    i += 1;
                    if matches!(f, "-n" | "-u" | "-g" | "-c") && i < w.len() && !w[i].text.starts_with('-') {
                        i += 1;
                    }
                }
            }
            "timeout" => {
                i += 1;
                while i < w.len() && is_flag(&w[i].text) {
                    i += 1;
                }
                i += 1; // the duration
            }
            _ if !w[i].quoted && re!(r"^[A-Za-z_][A-Za-z0-9_]*=").is_match(t) => i += 1,
            _ => return Some(i),
        }
    }
    None
}

fn analyze_stage(stage: &[Tok], stmt: &Stmt, shell: Shell, depth: u8) -> Option<Suggestion> {
    let mut at = command_index(stage)?;
    // PowerShell `$x = gci -r` and `$f in gci -r`.
    if stage[at].text.starts_with('$') {
        let k = stage.iter().skip(at).position(|t| t.text == "=" || t.text.eq_ignore_ascii_case("in"))?;
        at += k + 1;
        if at >= stage.len() {
            return None;
        }
    }
    let name = cmd_name(&stage[at].text);
    let args = &stage[at + 1..];
    let feat = Feat { raw: stmt.raw.clone() };
    let ps = shell == Shell::PowerShell;

    match name.as_str() {
        "find" => rule_find(args, &feat, shell),
        "ls" => {
            if ps || args.iter().any(|a| looks_ps_recurse(&a.text)) {
                rule_gci(args, &feat)
            } else {
                rule_ls(args)
            }
        }
        "dir" => {
            if args.iter().any(|a| is_cmd_flag(&a.text, 's')) {
                rule_dir_s(args, &feat)
            } else if ps || args.iter().any(|a| looks_ps_recurse(&a.text)) {
                rule_gci(args, &feat)
            } else {
                None
            }
        }
        "gci" | "get-childitem" => rule_gci(args, &feat),
        "du" => rule_du(args),
        "tree" => rule_tree(args),
        "rg" | "ripgrep" => rule_rg(args, &feat),
        "fd" | "fdfind" => rule_fd(args, &feat),
        "ncdu" | "dust" | "gdu" | "dua" | "diskus" | "duc" => {
            let p = args.iter().rev().find(|a| !is_flag(&a.text) && a.text != "interactive").map(|a| a.text.as_str());
            mk("disk-usage-tool", "this tool scans the whole tree to size it.", top_cmd(&path_or_dot(p), "--dirs", 20))
        }
        "fdupes" | "jdupes" | "rdfind" | "duff" => {
            let p = args.iter().find(|a| !is_flag(&a.text)).map(|a| a.text.as_str());
            mk("dupes-tool", "this tool hashes files across a whole tree.", format!("ds dupes {} --agent", q(&path_or_dot(p))))
        }
        "where" => {
            if args.len() >= 3 && args[0].text.eq_ignore_ascii_case("/r") {
                let pats: Vec<String> =
                    args[2..].iter().filter(|a| !a.text.starts_with('/')).map(|a| a.text.clone()).collect();
                if pats.is_empty() {
                    return None;
                }
                mk("where-r", "`where /r` walks the whole tree.", search_cmd(&[pats.join(" | ")], Some(&args[1].text), false, &feat))
            } else {
                None
            }
        }
        "bash" | "sh" | "zsh" | "dash" | "ksh" => {
            let k = args.iter().position(|a| re!(r"^-[a-z]*c[a-z]*$").is_match(&a.text))?;
            classify_depth(&args.get(k + 1)?.text, Shell::Bash, depth + 1)
        }
        "powershell" | "pwsh" => {
            let k = args.iter().position(|a| {
                let l = a.text.to_ascii_lowercase();
                l.len() >= 2 && "-command".starts_with(l.as_str())
            })?;
            let script = args[k + 1..].iter().map(|a| a.text.as_str()).collect::<Vec<_>>().join(" ");
            classify_depth(&script, Shell::PowerShell, depth + 1)
        }
        "cmd" => {
            let k = args.iter().position(|a| a.text.eq_ignore_ascii_case("/c") || a.text.eq_ignore_ascii_case("/k"))?;
            let script = args[k + 1..].iter().map(|a| a.text.as_str()).collect::<Vec<_>>().join(" ");
            classify_depth(&script, Shell::Auto, depth + 1)
        }
        "wsl" => {
            let mut i = 0;
            while i < args.len() {
                let a = args[i].text.as_str();
                match a {
                    "-d" | "--distribution" | "-u" | "--user" | "--cd" => i += 2,
                    "-e" | "--exec" | "--" => {
                        i += 1;
                        break;
                    }
                    _ if is_flag(a) => i += 1,
                    _ => break,
                }
            }
            let rest = args.get(i..).filter(|r| !r.is_empty())?;
            if depth > 3 {
                return None;
            }
            analyze_stage(rest, stmt, Shell::Bash, depth + 1)
        }
        _ => None,
    }
}

/// `-Recurse` spelled PowerShell-style (`-Recurse`, `-rec`), not Bash `-R`.
fn looks_ps_recurse(a: &str) -> bool {
    let l = a.to_ascii_lowercase();
    let l = l.split(':').next().unwrap_or("");
    l.len() >= 3 && "-recurse".starts_with(l)
}

/// cmd.exe style switch cluster: `/s`, `/s/b`, `/a:d`.
fn is_cmd_flag_token(a: &str) -> bool {
    re!(r"^(/[A-Za-z](:[A-Za-z-]*)?)+$").is_match(a)
}

fn is_cmd_flag(a: &str, letter: char) -> bool {
    is_cmd_flag_token(a) && a[1..].split('/').any(|p| p.len() == 1 && p.eq_ignore_ascii_case(&letter.to_string()))
}

// ---------------------------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------------------------

fn rule_find(args: &[Tok], feat: &Feat, shell: Shell) -> Option<Suggestion> {
    let mut i = 0;
    let mut paths: Vec<&str> = Vec::new();
    while i < args.len() {
        let a = args[i].text.as_str();
        let unq = !args[i].quoted;
        if unq && (matches!(a, "-H" | "-L" | "-P") || re!(r"^-O\d$").is_match(a)) {
            i += 1;
        } else if unq && a == "-D" {
            i += 2;
        } else if unq && (is_flag(a) || a == "(" || a == "!") {
            break;
        } else {
            paths.push(a);
            i += 1;
        }
    }
    let expr = &args[i.min(args.len())..];
    const PREDICATES: &[&str] = &[
        "-name", "-iname", "-type", "-mtime", "-mmin", "-size", "-path", "-ipath", "-regex", "-iregex",
        "-maxdepth", "-empty", "-newer", "-newermt", "-print", "-print0", "-user", "-perm", "-exec",
        "-delete", "-prune", "-atime", "-ctime", "-wholename", "-mindepth", "-printf", "-ls",
    ];
    let has_pred = expr.iter().any(|a| PREDICATES.contains(&a.text.as_str()));
    // Windows `find "text" file` and `find /v /c ""` are string filters, not file search.
    if !has_pred && (shell != Shell::Bash || paths.iter().any(|p| re!(r"^/[A-Za-z]$").is_match(p))) {
        return None;
    }

    let mut groups: Vec<Vec<String>> = vec![Vec::new()];
    let mut excluded: Vec<String> = Vec::new();
    let mut files = false;
    let mut neg = false;
    let mut maxdepth: Option<u32> = None;
    let mut hash_exec = false;
    let mut j = 0;
    fn add(groups: &mut [Vec<String>], term: String, neg: &mut bool) {
        let term = if *neg { format!("!{term}") } else { term };
        *neg = false;
        groups.last_mut().unwrap().push(term);
    }
    while j < expr.len() {
        let a = expr[j].text.as_str();
        let val = expr.get(j + 1).map(|t| t.text.as_str());
        match a {
            "!" | "-not" => neg = true,
            "-o" | "-or" => {
                if !groups.last().unwrap().is_empty() {
                    groups.push(Vec::new());
                }
            }
            "-prune" => {
                let g = std::mem::take(groups.last_mut().unwrap());
                excluded.extend(g.into_iter().map(|t| format!("!{t}")));
            }
            "-maxdepth" => {
                maxdepth = val.and_then(|v| v.parse().ok());
                j += 1;
            }
            "-name" | "-iname" => {
                if let Some(v) = val {
                    let term = if v.contains(['*', '?']) { v.to_string() } else { format!("exact:{v}") };
                    add(&mut groups, term, &mut neg);
                }
                j += 1;
            }
            "-path" | "-ipath" | "-wholename" => {
                if let Some(v) = val {
                    let inner = v.trim_matches(|c| c == '*' || c == '/');
                    let term = if inner.contains(['*', '?']) { format!("path:{v}") } else { format!("path:{inner}") };
                    add(&mut groups, term, &mut neg);
                }
                j += 1;
            }
            "-regex" | "-iregex" => {
                if let Some(v) = val {
                    add(&mut groups, format!("regex:{v}"), &mut neg);
                }
                j += 1;
            }
            "-type" => {
                match val {
                    Some("f") if !neg => files = true,
                    Some("d") => add(&mut groups, "type:dir".into(), &mut neg),
                    Some("l") => add(&mut groups, "type:link".into(), &mut neg),
                    _ => {}
                }
                neg = false;
                j += 1;
            }
            "-size" => {
                if let Some(c) = val.and_then(|v| re!(r"^([+-]?)(\d+)([cbkMGT]?)$").captures(v)) {
                    let n = c[2].to_string();
                    let (num, unit) = match &c[3] {
                        "c" => (n, "b"),
                        "k" => (n, "kb"),
                        "M" => (n, "mb"),
                        "G" => (n, "gb"),
                        "T" => (n, "tb"),
                        _ => ((n.parse::<u64>().unwrap_or(0) * 512).to_string(), "b"),
                    };
                    let op = match &c[1] {
                        "+" => ">",
                        "-" => "<",
                        _ => "",
                    };
                    add(&mut groups, format!("size:{op}{num}{unit}"), &mut neg);
                }
                j += 1;
            }
            "-mtime" | "-mmin" => {
                if let Some(c) = val.and_then(|v| re!(r"^([+-])(\d+)$").captures(v)) {
                    let u = if a == "-mtime" { "d" } else { "m" };
                    let op = if &c[1] == "-" { "<" } else { ">" };
                    add(&mut groups, format!("modified:{op}{}{u}", &c[2]), &mut neg);
                }
                j += 1;
            }
            "-newermt" => {
                if let Some(v) = val {
                    add(&mut groups, format!("modified:>={v}"), &mut neg);
                }
                j += 1;
            }
            "-empty" => add(&mut groups, "size:empty".into(), &mut neg),
            "-delete" => return None,
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                match val.map(cmd_name).unwrap_or_default().as_str() {
                    "ls" | "du" | "stat" | "basename" | "dirname" | "realpath" | "echo" | "printf" => {}
                    "md5sum" | "sha1sum" | "sha256sum" | "sha512sum" | "cksum" | "b3sum" => hash_exec = true,
                    _ => return None,
                }
                while j < expr.len() && !matches!(expr[j].text.as_str(), ";" | "+") {
                    j += 1;
                }
            }
            _ => {}
        }
        j += 1;
    }
    if maxdepth.is_some_and(|d| d <= 2) || feat.content_search() {
        return None;
    }
    let root = paths.first().copied();
    if hash_exec || feat.hashes() {
        return mk("find", "recursive hashing walks every file.", format!("ds dupes {} --agent", q(&path_or_dot(root))));
    }
    groups.retain(|g| !g.is_empty());
    let query = match groups.len() {
        0 => String::new(),
        1 => groups[0].join(" "),
        _ => {
            let or = groups.iter().map(|g| g.join(" ")).collect::<Vec<_>>().join(" | ");
            if excluded.is_empty() { or } else { format!("({or})") }
        }
    };
    let mut parts: Vec<String> = Vec::new();
    if !query.is_empty() {
        parts.push(query);
    }
    parts.extend(excluded);
    if parts.is_empty() && !files {
        return mk("find", "a recursive find walks the whole tree.", tree_cmd(&path_or_dot(root), 3));
    }
    if parts.is_empty() {
        parts.push("type:file".into());
        files = false;
    }
    mk("find", "a recursive find walks the whole tree.", search_cmd(&parts, root, files, feat))
}

fn rule_ls(args: &[Tok]) -> Option<Suggestion> {
    let recursive = args.iter().any(|a| {
        let t = a.text.as_str();
        t == "--recursive" || (t.starts_with('-') && !t.starts_with("--") && t[1..].contains('R'))
    });
    if !recursive {
        return None;
    }
    let p = args.iter().find(|a| !is_flag(&a.text)).map(|a| a.text.as_str());
    mk("ls-recursive", "`ls -R` lists every file under the path.", tree_cmd(&path_or_dot(p), 3))
}

fn rule_du(args: &[Tok]) -> Option<Suggestion> {
    let mut all = false;
    let mut summarize = false;
    let mut depth: Option<u32> = None;
    let mut paths: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].text.as_str();
        if a == "--all" {
            all = true;
        } else if a == "--summarize" {
            summarize = true;
        } else if let Some(v) = a.strip_prefix("--max-depth=") {
            depth = v.parse().ok();
        } else if a == "--max-depth" || a == "-d" {
            depth = args.get(i + 1).and_then(|v| v.text.parse().ok());
            i += 1;
        } else if is_flag(a) && !a.starts_with("--") {
            let cluster = &a[1..];
            if let Some(rest) = cluster.strip_prefix('d').filter(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_digit())) {
                depth = rest.parse().ok();
            } else {
                all |= cluster.contains('a');
                summarize |= cluster.contains('s');
            }
        } else if !is_flag(a) {
            paths.push(a);
        }
        i += 1;
    }
    let first = paths.first().copied();
    if all {
        return mk("du", "`du -a` sizes every file under the path.", top_cmd(&path_or_dot(first), "--files", 20));
    }
    if let Some(g) = paths.iter().find(|p| p.ends_with('*') || p.contains("/*") || p.contains("\\*")) {
        let dir = g.trim_end_matches('*').trim_end_matches(['/', '\\']);
        let dir = if dir.is_empty() && g.starts_with('/') { "/" } else { dir };
        return mk("du", "`du` over `*` sizes every child tree.", top_cmd(&path_or_dot(Some(dir)), "--dirs", 20));
    }
    if depth.is_some_and(|d| d >= 1) {
        return mk("du", "`du --max-depth` walks the whole tree.", top_cmd(&path_or_dot(first), "--dirs", 20));
    }
    if !summarize && depth.is_none() {
        return mk("du", "plain `du` prints every folder under the path.", top_cmd(&path_or_dot(first), "--dirs", 20));
    }
    if let Some(p) = paths.iter().find(|p| is_broad_root(p)) {
        return mk("du", "`du -s` on a broad root walks it.", top_cmd(p, "--dirs", 20));
    }
    None
}

fn rule_tree(args: &[Tok]) -> Option<Suggestion> {
    if args.iter().any(|a| matches!(a.text.as_str(), "--help" | "--version")) {
        return None;
    }
    let mut level: Option<u32> = None;
    let mut path: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].text.as_str();
        if a == "-L" {
            level = args.get(i + 1).and_then(|v| v.text.parse().ok());
            i += 1;
        } else if let Some(v) = a.strip_prefix("-L").filter(|v| !v.is_empty()) {
            level = v.parse().ok();
        } else if let Some(v) = a.strip_prefix("--level=") {
            level = v.parse().ok();
        } else if matches!(a, "-I" | "-P" | "-o" | "--charset" | "--filelimit") {
            i += 1;
        } else if !is_flag(a) && !is_cmd_flag_token(a) && path.is_none() {
            path = Some(a);
        }
        i += 1;
    }
    if level.is_some_and(|l| l <= 2) {
        return None;
    }
    mk("tree", "`tree` walks and prints the whole tree.", tree_cmd(&path_or_dot(path), level.unwrap_or(3).clamp(3, 6)))
}

fn rule_dir_s(args: &[Tok], feat: &Feat) -> Option<Suggestion> {
    let operand = args.iter().map(|a| a.text.as_str()).find(|a| !is_cmd_flag_token(a));
    if let Some(o) = operand.filter(|o| o.contains(['*', '?'])) {
        let (dir, pat) = match o.rfind(['/', '\\']) {
            Some(k) => (if k == 0 { "/" } else { &o[..k] }, &o[k + 1..]),
            None => (".", o),
        };
        return mk("dir-s", "`dir /s` walks the whole tree.", search_cmd(&[pat.to_string()], Some(dir), false, feat));
    }
    mk("dir-s", "`dir /s` lists every file under the path.", tree_cmd(&path_or_dot(operand), 3))
}

const GCI_VALUED: &[&str] = &[
    "path", "literalpath", "filter", "include", "exclude", "depth", "attributes", "erroraction",
    "errorvariable", "warningaction", "warningvariable", "informationaction", "informationvariable",
    "outvariable", "outbuffer", "pipelinevariable",
];
const GCI_ALIASES: &[(&str, &str)] = &[
    ("lp", "literalpath"), ("psp", "path"), ("pspath", "path"), ("ea", "erroraction"), ("ev", "errorvariable"),
    ("wa", "warningaction"), ("wv", "warningvariable"), ("ia", "informationaction"),
    ("iv", "informationvariable"), ("ov", "outvariable"), ("ob", "outbuffer"), ("pv", "pipelinevariable"),
    ("ad", "directory"), ("af", "file"), ("ah", "hidden"), ("ar", "readonly"), ("as", "system"),
];
const GCI_CANON: &[&str] = &[
    "path", "literalpath", "filter", "include", "exclude", "recurse", "depth", "force", "name", "file",
    "directory", "hidden", "readonly", "system", "attributes", "followsymlink", "erroraction",
    "errorvariable", "warningaction", "warningvariable", "informationaction", "informationvariable",
    "outvariable", "outbuffer", "pipelinevariable", "verbose", "debug",
];

fn resolve_param(raw: &str) -> Option<&'static str> {
    let n = raw.to_ascii_lowercase();
    if n.is_empty() {
        return None;
    }
    if let Some((_, c)) = GCI_ALIASES.iter().find(|(a, _)| *a == n) {
        return Some(c);
    }
    // `-r`, `-re`, `-rec`: Recurse, which is what PowerShell users mean.
    if n.starts_with('r') && "recurse".starts_with(&n) {
        return Some("recurse");
    }
    GCI_CANON.iter().find(|c| c.starts_with(&n)).copied()
}

fn rule_gci(args: &[Tok], feat: &Feat) -> Option<Suggestion> {
    let mut recurse = false;
    let mut depth: Option<u32> = None;
    let mut path: Option<String> = None;
    let mut filter: Option<String> = None;
    let mut include: Option<String> = None;
    let mut file = false;
    let mut dir_only = false;
    let mut positional = 0;
    let mut i = 0;
    while i < args.len() {
        let t = args[i].text.as_str();
        if is_flag(t) && !args[i].quoted {
            let (pname, inline) = match t[1..].split_once(':') {
                Some((n, v)) => (n, Some(v)),
                None => (&t[1..], None),
            };
            let canon = resolve_param(pname);
            let valued = canon.is_some_and(|c| GCI_VALUED.contains(&c));
            let value: Option<String> = if let Some(v) = inline {
                Some(v.to_string())
            } else if valued {
                i += 1;
                args.get(i).map(|v| v.text.clone())
            } else {
                None
            };
            match canon {
                Some("recurse") => recurse = !matches!(value.as_deref(), Some("$false" | "0")),
                Some("depth") => depth = value.and_then(|v| v.parse().ok()),
                Some("path") | Some("literalpath") => path = value,
                Some("filter") => filter = value,
                Some("include") => include = value,
                Some("file") => file = true,
                Some("directory") => dir_only = true,
                _ => {}
            }
        } else {
            positional += 1;
            match positional {
                1 if path.is_none() => path = Some(t.to_string()),
                2 if filter.is_none() => filter = Some(t.to_string()),
                _ => {}
            }
        }
        i += 1;
    }
    if !recurse || depth.is_some_and(|d| d <= 2) || feat.content_search() {
        return None;
    }
    let root = path.map(|p| p.split(',').next().unwrap_or("").to_string());
    let root_s = path_or_dot(root.as_deref());
    let reason = "`Get-ChildItem -Recurse` walks the whole tree.";
    if feat.hashes() {
        return mk("gci-recurse", reason, format!("ds dupes {} --agent", q(&root_s)));
    }
    let mut parts: Vec<String> = Vec::new();
    for pat in [filter, include].into_iter().flatten() {
        let list: Vec<&str> = pat.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        if !list.is_empty() {
            parts.push(list.join(" | "));
        }
    }
    parts.extend(feat.ps_terms());
    if dir_only {
        parts.push("type:dir".into());
    }
    if !parts.is_empty() {
        return mk("gci-recurse", reason, search_cmd(&parts, Some(&root_s), file, feat));
    }
    if feat.sorts_by_size() || feat.sums() {
        let kind = if dir_only { "--dirs" } else if file || feat.sorts_by_size() { "--files" } else { "" };
        return mk("gci-recurse", reason, top_cmd(&root_s, kind, feat.limit().unwrap_or(20)));
    }
    if feat.counts() {
        return mk("gci-recurse", reason, search_cmd(&["type:file".to_string()], Some(&root_s), false, feat));
    }
    mk("gci-recurse", reason, tree_cmd(&root_s, 3))
}

fn rule_rg(args: &[Tok], feat: &Feat) -> Option<Suggestion> {
    if !args.iter().any(|a| a.text == "--files") {
        return None; // content search belongs to rg
    }
    let mut glob: Option<&str> = None;
    let mut paths: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].text.as_str();
        if matches!(a, "-g" | "--glob" | "--iglob") {
            glob = args.get(i + 1).map(|v| v.text.as_str());
            i += 1;
        } else if matches!(a, "-t" | "-T" | "--type" | "--type-not" | "-j" | "--threads" | "--max-depth" | "-d" | "--sort" | "--sortr" | "--ignore-file") {
            i += 1;
        } else if !is_flag(a) {
            paths.push(a);
        }
        i += 1;
    }
    let broad = paths.iter().copied().find(|p| is_broad_root(p))?;
    let reason = "`rg --files` over a broad root walks it.";
    match glob {
        Some(g) => mk("rg-files", reason, search_cmd(&[g.to_string()], Some(broad), true, feat)),
        None => mk("rg-files", reason, search_cmd(&["type:file".to_string()], Some(broad), false, feat)),
    }
}

fn fd_size(v: &str) -> Option<String> {
    let lower = v.to_ascii_lowercase();
    let c = re!(r"^([+-])(\d+)([a-z]*)$").captures(&lower)?;
    let unit = match &c[3] {
        "k" | "kb" | "ki" | "kib" => "kb",
        "m" | "mb" | "mi" | "mib" => "mb",
        "g" | "gb" | "gi" | "gib" => "gb",
        "t" | "tb" | "ti" | "tib" => "tb",
        _ => "b",
    };
    Some(format!("size:{}{}{unit}", if &c[1] == "+" { ">" } else { "<" }, &c[2]))
}

fn rule_fd(args: &[Tok], feat: &Feat) -> Option<Suggestion> {
    let mut positional: Vec<&str> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    let mut files = false;
    let mut maxdepth: Option<u32> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].text.as_str();
        let next = args.get(i + 1).map(|v| v.text.as_str());
        match a {
            "-x" | "--exec" | "-X" | "--exec-batch" => return None,
            "-e" | "--extension" => {
                if let Some(v) = next {
                    parts.push(format!("ext:{}", v.trim_start_matches('.')));
                }
                i += 1;
            }
            "-t" | "--type" => {
                match next {
                    Some("f" | "file") => files = true,
                    Some("d" | "directory") => parts.push("type:dir".into()),
                    _ => {}
                }
                i += 1;
            }
            "-d" | "--max-depth" => {
                maxdepth = next.and_then(|v| v.parse().ok());
                i += 1;
            }
            "-S" | "--size" => {
                parts.extend(next.and_then(fd_size));
                i += 1;
            }
            "--changed-within" | "--newer" => {
                parts.extend(next.map(|v| format!("modified:<{v}")));
                i += 1;
            }
            "--changed-before" | "--older" => {
                parts.extend(next.map(|v| format!("modified:>{v}")));
                i += 1;
            }
            "-E" | "--exclude" | "-j" | "--threads" | "-c" | "--color" | "--base-directory" | "-o" | "--owner" | "--max-results" => i += 1,
            _ if is_flag(a) && !args[i].quoted => {}
            _ => positional.push(a),
        }
        i += 1;
    }
    if maxdepth.is_some_and(|d| d <= 2) {
        return None;
    }
    let roots = positional.get(1..).unwrap_or(&[]);
    let broad = roots.iter().copied().find(|p| is_broad_root(p))?;
    if let Some(p) = positional.first().copied().filter(|p| *p != "." && !p.is_empty()) {
        let term = if re!(r"[\\^$|()\[\]+{}]").is_match(p) { format!("regex:{p}") } else { p.to_string() };
        parts.insert(0, term);
    }
    let reason = "`fd` over a broad root walks it.";
    if parts.is_empty() && !files {
        return mk("fd", reason, tree_cmd(broad, 3));
    }
    if parts.is_empty() {
        parts.push("type:file".into());
        files = false;
    }
    mk("fd", reason, search_cmd(&parts, Some(broad), files, feat))
}

#[cfg(test)]
#[path = "classify_tests.rs"]
mod tests;
