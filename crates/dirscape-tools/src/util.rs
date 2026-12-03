//! Internal helpers shared by the tool modules: path safety, globbing, hashing, tree stats.

use crate::os;
use dirscape_proto::SkippedItem;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

/// Bytes hashed from the head and again from the tail by the cheap duplicate pre-filter.
pub(crate) const PARTIAL_BYTES: u64 = 64 * 1024;

pub(crate) fn skipped(path: &Path, reason: impl Into<String>) -> SkippedItem {
    SkippedItem { path: path.display().to_string(), reason: reason.into() }
}

pub(crate) fn env_var(name: &str) -> Option<String> {
    std::env::var_os(name).and_then(|v| v.into_string().ok()).filter(|s| !s.is_empty())
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    let order: [&str; 2] = if cfg!(windows) { ["USERPROFILE", "HOME"] } else { ["HOME", "USERPROFILE"] };
    order.iter().find_map(|n| env_var(n)).map(PathBuf::from)
}

fn fold(s: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) { s.to_lowercase() } else { s.to_string() }
}

/// Component strings of a path, folded when the OS default is case-insensitive.
fn comps(p: &Path) -> Vec<String> {
    p.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| fold(&c.as_os_str().to_string_lossy()))
        .collect()
}

/// Same path ignoring trailing separators and (on Windows/macOS) case.
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    comps(a) == comps(b)
}

/// Component-wise prefix test. `case_insensitive` overrides the OS default.
pub(crate) fn path_starts_with(path: &Path, prefix: &Path, case_insensitive: bool) -> bool {
    let conv = |p: &Path| -> Vec<String> {
        p.components()
            .filter(|c| !matches!(c, Component::CurDir))
            .map(|c| {
                let s = c.as_os_str().to_string_lossy();
                if case_insensitive { s.to_lowercase() } else { s.into_owned() }
            })
            .collect()
    };
    let (a, b) = (conv(path), conv(prefix));
    a.len() >= b.len() && a[..b.len()] == b[..]
}

/// A stable string for hashing/ordering path lists.
pub(crate) fn path_key(p: &Path) -> String {
    comps(p).join("/")
}

#[cfg(windows)]
const SYSTEM_DIRS: &[&str] = &[
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "users",
    "system volume information",
    "$recycle.bin",
    "recovery",
    "boot",
];
#[cfg(not(windows))]
const SYSTEM_DIRS: &[&str] = &[
    "bin", "boot", "dev", "etc", "home", "lib", "lib32", "lib64", "mnt", "opt", "private", "proc",
    "root", "run", "sbin", "srv", "sys", "tmp", "usr", "var", "volumes", "system", "library",
    "applications", "users",
];

/// Why `path` must never be the target of a delete, relocate or compress; `None` if it may be.
pub(crate) fn protected_reason(path: &Path) -> Option<String> {
    let parent = match path.parent() {
        None => return Some("is a filesystem root".into()),
        Some(p) => p,
    };
    if let Some(home) = home_dir() {
        if same_path(path, &home) {
            return Some("is the user's profile folder".into());
        }
        if home.parent().is_some_and(|hp| same_path(path, hp)) {
            return Some("holds all user profiles".into());
        }
    }
    if parent.parent().is_none() {
        let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        if SYSTEM_DIRS.contains(&name.as_str()) {
            return Some("is a system folder".into());
        }
    }
    crate::protect::deep_reason(path)
}

/// Lexical and link checks for an action target. Existence is NOT required (callers report
/// missing paths separately so previews and tokens stay stable).
pub(crate) fn validate_action_path(path: &Path) -> std::result::Result<(), String> {
    if !path.is_absolute() {
        return Err("not an absolute path".into());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
        return Err("contains . or .. components".into());
    }
    if let Some(r) = protected_reason(path) {
        return Err(format!("refused: {r}"));
    }
    // An ancestor that is a link would make the action land somewhere the path does not say.
    // Root-level system aliases (/var, /tmp on macOS, C:\Documents and Settings) are exempt.
    for anc in path.ancestors().skip(1) {
        let Some(par) = anc.parent() else { continue };
        if par.parent().is_none() {
            continue;
        }
        if let Ok(md) = std::fs::symlink_metadata(anc) {
            if os::is_link_like(&md) {
                return Err(format!("path passes through a link at {}", anc.display()));
            }
        }
    }
    Ok(())
}

/// Case-insensitive glob with `*` and `?`; `|` separates alternatives.
pub(crate) fn glob_any(patterns: &str, text: &str) -> bool {
    patterns.split('|').any(|p| glob_match(p.trim(), text))
}

pub(crate) fn has_wildcard(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}

pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    if !has_wildcard(pattern) {
        // Fast path for plain names (every file is tested against these in detector scans).
        return if pattern.is_ascii() && text.is_ascii() {
            pattern.eq_ignore_ascii_case(text)
        } else {
            pattern.to_lowercase() == text.to_lowercase()
        };
    }
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub(crate) fn hash_file(path: &Path) -> io::Result<blake3::Hash> {
    let mut f = std::fs::File::open(path)?;
    let mut h = blake3::Hasher::new();
    h.update_reader(&mut f)?;
    Ok(h.finalize())
}

/// Hash of the first and last `PARTIAL_BYTES` of a file of `len` bytes. When the file is no
/// larger than twice that, the whole file is hashed and the result IS the full BLAKE3
/// (`true` in the second field).
pub(crate) fn partial_hash(path: &Path, len: u64) -> io::Result<(blake3::Hash, bool)> {
    if len <= 2 * PARTIAL_BYTES {
        return Ok((hash_file(path)?, true));
    }
    let mut f = std::fs::File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; PARTIAL_BYTES as usize];
    f.read_exact(&mut buf)?;
    h.update(&buf);
    f.seek(SeekFrom::Start(len - PARTIAL_BYTES))?;
    f.read_exact(&mut buf)?;
    h.update(&buf);
    Ok((h.finalize(), false))
}

/// What a folder holds, measured on disk (links are counted but never followed).
#[derive(Default, Debug)]
pub(crate) struct TreeStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub links: u64,
    pub has_git: bool,
    pub errors: Vec<(PathBuf, String)>,
}

pub(crate) fn tree_stats(root: &Path) -> TreeStats {
    let mut st = TreeStats::default();
    let md = match std::fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) => {
            st.errors.push((root.to_path_buf(), e.to_string()));
            return st;
        }
    };
    if os::is_link_like(&md) {
        st.links = 1;
        return st;
    }
    if !md.is_dir() {
        st.files = 1;
        st.bytes = md.len();
        return st;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) => {
                st.errors.push((dir.clone(), e.to_string()));
                continue;
            }
        };
        for entry in rd {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    st.errors.push((dir.clone(), e.to_string()));
                    continue;
                }
            };
            let md = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    st.errors.push((entry.path(), e.to_string()));
                    continue;
                }
            };
            if os::is_link_like(&md) {
                st.links += 1;
            } else if md.is_dir() {
                st.dirs += 1;
                if entry.file_name().eq_ignore_ascii_case(".git") {
                    st.has_git = true;
                }
                stack.push(entry.path());
            } else {
                st.files += 1;
                st.bytes += md.len();
            }
        }
    }
    st
}

pub(crate) fn hex(h: &blake3::Hash) -> String {
    h.to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_basics() {
        assert!(glob_match("*.exe", "Setup.EXE"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "ac"));
        assert!(glob_match("*", ""));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("*.exe", "setup.exe.txt"));
        assert!(glob_any("*.exe|*.msi", "x.MSI"));
        assert!(!glob_any("*.exe|*.msi", "x.zip"));
    }

    #[test]
    fn partial_hash_small_file_is_full_hash() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        std::fs::write(&p, b"hello world").unwrap();
        let (h, full) = partial_hash(&p, 11).unwrap();
        assert!(full);
        assert_eq!(h, blake3::hash(b"hello world"));
    }

    #[test]
    fn partial_hash_ignores_middle_bytes() {
        let d = tempfile::tempdir().unwrap();
        let len = (PARTIAL_BYTES * 4) as usize;
        let mut a = vec![7u8; len];
        let mut b = a.clone();
        b[len / 2] = 9;
        std::fs::write(d.path().join("a"), &a).unwrap();
        std::fs::write(d.path().join("b"), &b).unwrap();
        let (ha, fa) = partial_hash(&d.path().join("a"), len as u64).unwrap();
        let (hb, _) = partial_hash(&d.path().join("b"), len as u64).unwrap();
        assert!(!fa);
        assert_eq!(ha, hb, "middle differences are invisible to the partial hash");
        a[0] = 1;
        std::fs::write(d.path().join("c"), &a).unwrap();
        let (hc, _) = partial_hash(&d.path().join("c"), len as u64).unwrap();
        assert_ne!(ha, hc);
    }

    #[test]
    fn protected_paths_are_refused() {
        let root = if cfg!(windows) { PathBuf::from("C:\\") } else { PathBuf::from("/") };
        assert!(validate_action_path(&root).is_err());
        if let Some(h) = home_dir() {
            assert!(validate_action_path(&h).is_err());
        }
        let sys = if cfg!(windows) { PathBuf::from("C:\\Windows") } else { PathBuf::from("/usr") };
        assert!(validate_action_path(&sys).is_err());
        assert!(validate_action_path(Path::new("relative/path")).is_err());
        let dotdot = std::env::temp_dir().join("a").join("..").join("b");
        assert!(validate_action_path(&dotdot).is_err());
    }

    #[test]
    fn deep_system_locations_are_refused_not_just_top_level_folders() {
        let deep: &[&str] = if cfg!(windows) {
            &[r"C:\Windows\System32\drivers", r"C:\WINDOWS\system32", r"C:\Program Files\WindowsApps\x"]
        } else {
            &["/etc/ssh", "/usr/lib/thing", "/boot/grub"]
        };
        for p in deep {
            let r = validate_action_path(Path::new(p));
            assert!(r.is_err(), "{p} was accepted");
        }
    }

    #[test]
    fn ordinary_temp_path_is_accepted() {
        let d = tempfile::tempdir().unwrap();
        assert!(validate_action_path(&d.path().join("x")).is_ok());
    }

    #[test]
    fn starts_with_is_component_wise() {
        assert!(path_starts_with(Path::new("/a/b/c"), Path::new("/a/b"), false));
        assert!(!path_starts_with(Path::new("/a/bc"), Path::new("/a/b"), false));
        assert!(path_starts_with(Path::new("/A/B/c"), Path::new("/a/b"), true));
    }
}
