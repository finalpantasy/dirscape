//! Locations an action (delete, relocate, compress) must never touch: not only the filesystem
//! root and the top-level system folders, but deep critical places such as `C:\Windows\System32`,
//! `Program Files\WindowsApps`, `/etc`, `/usr/lib`, a mount point, or the keys under `~/.ssh`.
//!
//! Two kinds of entry:
//! * a **node** is refused only as the action target itself (`C:\Program Files` is refused,
//!   `C:\Program Files\Some App` is fine);
//! * a **tree** is refused as the target and for everything inside it (`C:\Windows\...`).
//!
//! The rules run on the path as given and again on a canonical form (symlinks, junctions,
//! 8.3 short names and `\\?\` prefixes resolved, final component left alone so a link is judged
//! as the link), so an alias cannot walk around them. Names are compared the way the OS compares
//! them: folded on Windows and macOS, exact on Linux. The one exception is the per-user folder
//! list (`Documents`, `.ssh`, ...), which is folded everywhere: a false positive there is
//! harmless, a miss is not.

use std::path::{Component, Path, PathBuf};

fn folds_case() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

/// Normal components of `path` (prefix and root dropped), optionally lowercased.
fn names(path: &Path, fold: bool) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(n) => {
                let s = n.to_string_lossy();
                Some(if fold { s.to_lowercase() } else { s.into_owned() })
            }
            _ => None,
        })
        .collect()
}

fn starts(rel: &[String], pre: &[&str]) -> bool {
    rel.len() >= pre.len() && rel.iter().zip(pre).all(|(a, b)| a == b)
}

fn is_one_of(s: &str, set: &[&str]) -> bool {
    set.contains(&s)
}

const CRED: &str = "is inside a folder that holds keys or credentials";
const PERSONAL: &str = "is a core folder of a user profile";
const SYSTEM_TREE: &str = "is inside an operating system folder";
const SYSTEM_NODE: &str = "is an operating system folder";
const MOUNT: &str = "is a mount point or volume";

/// `rel` = lowercased components below a user's profile folder.
fn profile_reason(rel: &[String]) -> Option<&'static str> {
    if rel.is_empty() {
        return None;
    }
    if starts(rel, &[".ssh"])
        || starts(rel, &[".gnupg"])
        || starts(rel, &["appdata", "roaming", "microsoft", "protect"])
        || starts(rel, &["appdata", "roaming", "microsoft", "crypto"])
        || starts(rel, &["appdata", "roaming", "microsoft", "credentials"])
        || starts(rel, &["appdata", "local", "microsoft", "credentials"])
        || starts(rel, &["library", "keychains"])
        || starts(rel, &["ntuser.dat"])
    {
        return Some(CRED);
    }
    let core1 = [
        "documents", "desktop", "downloads", "pictures", "music", "videos", "movies", "library",
        "appdata", ".config", ".local", ".cache", "my documents", "onedrive",
    ];
    if rel.len() == 1 && is_one_of(&rel[0], &core1) {
        return Some(PERSONAL);
    }
    if rel.len() == 2 {
        let (a, b) = (rel[0].as_str(), rel[1].as_str());
        if (a == "appdata" && is_one_of(b, &["local", "roaming", "locallow"]))
            || (a == ".local" && b == "share")
            || (a == "library" && is_one_of(b, &["application support", "preferences", "caches"]))
        {
            return Some(PERSONAL);
        }
    }
    None
}

/// `rel` = lowercased components below a Windows drive root (`C:\`) or a WSL `/mnt/c`.
pub(crate) fn windows_reason(rel: &[String]) -> Option<&'static str> {
    let first = rel.first()?.as_str();
    if is_one_of(
        first,
        &[
            "windows",
            "system volume information",
            "$recycle.bin",
            "recovery",
            "boot",
            "efi",
            "documents and settings",
            "$windows.~bt",
            "$windows.~ws",
        ],
    ) {
        return Some(if rel.len() == 1 { SYSTEM_NODE } else { SYSTEM_TREE });
    }
    if is_one_of(first, &["program files", "program files (x86)"]) {
        if rel.len() == 1 {
            return Some(SYSTEM_NODE);
        }
        if is_one_of(
            rel[1].as_str(),
            &[
                "windowsapps",
                "common files",
                "windows defender",
                "windows defender advanced threat protection",
                "windows nt",
                "windowspowershell",
                "windows mail",
                "modifiablewindowsapps",
            ],
        ) {
            return Some(SYSTEM_TREE);
        }
        return None;
    }
    if first == "programdata" {
        if rel.len() == 1 {
            return Some(SYSTEM_NODE);
        }
        if rel[1] == "microsoft" {
            return Some(SYSTEM_TREE);
        }
        return None;
    }
    if first == "users" {
        return match rel.len() {
            1 => Some(SYSTEM_NODE),
            2 => Some(PERSONAL), // a whole profile folder (Public, Default, any user)
            _ => {
                if is_one_of(rel[1].as_str(), &["default", "default user", "all users"]) {
                    return Some(SYSTEM_TREE);
                }
                profile_reason(&rel[2..])
            }
        };
    }
    None
}

/// `c` = components below `/` (case-folded on macOS).
pub(crate) fn unix_reason(c: &[String]) -> Option<&'static str> {
    let first = c.first()?.as_str();
    if is_one_of(
        first,
        &["bin", "sbin", "lib", "lib32", "lib64", "libx32", "boot", "dev", "proc", "sys", "etc", "system"],
    ) {
        return Some(if c.len() == 1 { SYSTEM_NODE } else { SYSTEM_TREE });
    }
    if first == "usr" {
        // `/usr/local` is where an admin installs things: its contents are fair game.
        if c.len() >= 3 && c[1] == "local" {
            return None;
        }
        return Some(if c.len() == 1 { SYSTEM_NODE } else { SYSTEM_TREE });
    }
    if first == "private" && c.len() >= 2 {
        if c[1] == "etc" || starts(&c[1..], &["var", "db"]) {
            return Some(SYSTEM_TREE);
        }
        return None;
    }
    if first == "var" && c.len() >= 2 {
        if starts(&c[1..], &["lib", "dpkg"]) || starts(&c[1..], &["lib", "rpm"]) || starts(&c[1..], &["lib", "pacman"]) {
            return Some(SYSTEM_TREE);
        }
        if c.len() == 2 && is_one_of(&c[1], &["lib", "log", "db", "spool"]) {
            return Some(SYSTEM_NODE);
        }
        return None;
    }
    if is_one_of(first, &["mnt", "media", "volumes"]) {
        // WSL: `/mnt/c/...` is a Windows drive.
        if first == "mnt" && c.len() >= 2 && c[1].len() == 1 && c[1].as_bytes()[0].is_ascii_alphabetic() {
            let rel: Vec<String> = c[2..].iter().map(|s| s.to_lowercase()).collect();
            if rel.is_empty() {
                return Some(MOUNT);
            }
            return windows_reason(&rel);
        }
        if c.len() == 2 {
            return Some(MOUNT);
        }
        return None;
    }
    if first == "run" && c.len() == 4 && c[1] == "media" {
        return Some(MOUNT);
    }
    if is_one_of(first, &["home", "users"]) {
        return match c.len() {
            1 => Some(SYSTEM_NODE),
            2 => Some(PERSONAL),
            _ => {
                let rel: Vec<String> = c[2..].iter().map(|s| s.to_lowercase()).collect();
                profile_reason(&rel)
            }
        };
    }
    if first == "root" {
        let rel: Vec<String> = c[1..].iter().map(|s| s.to_lowercase()).collect();
        return profile_reason(&rel);
    }
    if is_one_of(first, &["library", "applications"]) && c.len() == 1 {
        return Some(SYSTEM_NODE);
    }
    None
}

/// Canonical form of a path that may not exist yet: the parent is canonicalized (deepest
/// existing ancestor, the rest appended), the final component is kept as written so that a
/// link is judged as the link and not as what it points at.
pub(crate) fn canonical_target(path: &Path) -> PathBuf {
    let Some(name) = path.file_name() else { return path.to_path_buf() };
    let Some(parent) = path.parent() else { return path.to_path_buf() };
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let mut cur = parent;
    let base = loop {
        match std::fs::canonicalize(cur) {
            Ok(c) => break c,
            Err(_) => match (cur.file_name(), cur.parent()) {
                (Some(n), Some(p)) => {
                    tail.push(n);
                    cur = p;
                }
                _ => return path.to_path_buf(),
            },
        }
    };
    let mut out = strip_verbatim(&base);
    for t in tail.iter().rev() {
        out.push(t);
    }
    out.push(name);
    out
}

/// `\\?\C:\x` -> `C:\x`, `\\?\UNC\srv\sh` -> `\\srv\sh`. No effect off Windows.
pub(crate) fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest.to_string());
    }
    p.to_path_buf()
}

/// Why `path` is a deep critical location, judged on both its written and canonical forms.
pub(crate) fn deep_reason(path: &Path) -> Option<String> {
    let canon = canonical_target(path);
    for p in [path, canon.as_path()] {
        if let Some(r) = one_form(p) {
            return Some(r);
        }
    }
    None
}

fn one_form(path: &Path) -> Option<String> {
    let comps = names(&strip_verbatim(path), folds_case());
    let hit = if cfg!(windows) { windows_reason(&comps) } else { unix_reason(&comps) };
    if let Some(r) = hit {
        return Some(r.to_string());
    }
    let lower = names(&strip_verbatim(path), true);
    // Locations the environment moves away from the defaults.
    for (var, tree) in env_locations() {
        let Some(loc) = std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()) else { continue };
        for l in [strip_verbatim(&loc), strip_verbatim(&canonical_target(&loc))] {
            let ln = names(&l, true);
            if !ln.is_empty() && lower.len() >= ln.len() && lower[..ln.len()] == ln[..] {
                let exact = lower.len() == ln.len();
                if *tree || exact {
                    return Some((if exact { SYSTEM_NODE } else { SYSTEM_TREE }).to_string());
                }
            }
        }
    }
    // Inside the current user's profile, wherever it lives.
    if let Some(home) = crate::util::home_dir() {
        for h in [strip_verbatim(&home), strip_verbatim(&canonical_target(&home))] {
            let hn = names(&h, true);
            if !hn.is_empty() && lower.len() > hn.len() && lower[..hn.len()] == hn[..] {
                if let Some(r) = profile_reason(&lower[hn.len()..]) {
                    return Some(r.to_string());
                }
            }
        }
    }
    None
}

/// `(variable, whole tree?)`: a `false` entry is a node (the folder itself only).
fn env_locations() -> &'static [(&'static str, bool)] {
    if cfg!(windows) {
        &[
            ("SystemRoot", true),
            ("windir", true),
            ("ProgramFiles", false),
            ("ProgramFiles(x86)", false),
            ("ProgramW6432", false),
            ("ProgramData", false),
            ("ALLUSERSPROFILE", false),
        ]
    } else {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Vec<String> {
        s.split('/').filter(|p| !p.is_empty()).map(|p| p.to_lowercase()).collect()
    }

    #[test]
    fn windows_critical_places_are_protected_deep_and_ordinary_ones_are_not() {
        for p in [
            "Windows",
            "Windows/System32",
            "Windows/System32/drivers/etc/hosts",
            "Windows/WinSxS/x",
            "Program Files",
            "Program Files/WindowsApps/Some.App_1.0",
            "Program Files/Common Files/x",
            "Program Files (x86)",
            "ProgramData",
            "ProgramData/Microsoft/Windows/Start Menu",
            "System Volume Information/x",
            "Users",
            "Users/Public",
            "Users/bob",
            "Users/bob/AppData",
            "Users/bob/AppData/Local",
            "Users/bob/AppData/Roaming/Microsoft/Protect/S-1-5",
            "Users/bob/.ssh/id_ed25519",
            "Users/Default/NTUSER.DAT",
            "Users/bob/Documents",
        ] {
            assert!(windows_reason(&v(p)).is_some(), "{p} should be protected");
        }
        for p in [
            "Program Files/Some App",
            "Program Files (x86)/Vendor/Tool",
            "ProgramData/Vendor/cache",
            "Users/bob/Documents/old project",
            "Users/bob/AppData/Local/Temp/x",
            "Users/bob/Downloads/setup.exe",
            "dev/project/target",
            "Temp/x",
        ] {
            assert!(windows_reason(&v(p)).is_none(), "{p} should be allowed");
        }
    }

    #[test]
    fn unix_critical_places_are_protected_deep_and_ordinary_ones_are_not() {
        for p in [
            "etc",
            "etc/ssh/sshd_config",
            "usr",
            "usr/lib/x86_64-linux-gnu",
            "usr/bin/ls",
            "lib64/ld.so",
            "boot/grub",
            "var/lib/dpkg/status",
            "var/log",
            "mnt/data",
            "media/usb",
            "volumes/macintosh hd",
            "mnt/c",
            "mnt/c/windows/system32",
            "mnt/d/program files/windowsapps/x",
            "home",
            "home/bob",
            "home/bob/documents",
            "home/bob/.ssh",
            "home/bob/.ssh/id_rsa",
            "users/bob/library/keychains/login.keychain-db",
            "private/etc/hosts",
            "system/library/coreservices",
            "root/.gnupg/private-keys-v1.d",
        ] {
            assert!(unix_reason(&v(p)).is_some(), "{p} should be protected");
        }
        for p in [
            "usr/local/bin/mytool",
            "usr/local/share/x",
            "var/tmp/x",
            "var/cache/x",
            "var/log/myapp/old.log",
            "home/bob/Documents/old project",
            "home/bob/projects/x",
            "home/bob/.cache/pip/http",
            "mnt/data/projects/x",
            "mnt/c/dev/project",
            "opt/vendor/app",
            "srv/www/site",
            "tmp/x",
        ] {
            assert!(unix_reason(&v(p)).is_none(), "{p} should be allowed");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_are_judged_case_and_prefix_correctly() {
        for p in [
            r"C:\WINDOWS\System32\drivers",
            r"c:\windows\system32",
            r"C:\Program Files\WINDOWSAPPS\x",
            r"\\?\C:\Windows\System32",
            r"d:\$RECYCLE.BIN\S-1-5",
            r"C:\Users\Someone\AppData\Local",
        ] {
            assert!(deep_reason(Path::new(p)).is_some(), "{p}");
        }
        assert!(deep_reason(Path::new(r"C:\Program Files\Some App")).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_into_a_system_folder_does_not_hide_it() {
        let t = tempfile::tempdir().unwrap();
        let alias = t.path().join("alias");
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let st = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&alias)
            .arg(&sysroot)
            .output()
            .unwrap();
        assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stdout));
        let inside = alias.join("System32").join("drivers");
        assert!(deep_reason(&inside).is_some(), "junction alias hid {}", inside.display());
        // The link itself is judged as a link in a temp folder.
        assert!(deep_reason(&alias).is_none());
        let _ = std::fs::remove_dir(&alias);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_into_a_system_folder_does_not_hide_it() {
        let t = tempfile::tempdir().unwrap();
        let alias = t.path().join("alias");
        std::os::unix::fs::symlink("/usr", &alias).unwrap();
        let inside = alias.join("lib").join("thing");
        assert!(deep_reason(&inside).is_some(), "symlink alias hid {}", inside.display());
        assert!(deep_reason(&alias).is_none(), "the link itself is just a link");
    }

    #[test]
    fn strip_verbatim_forms() {
        assert_eq!(strip_verbatim(Path::new(r"\\?\C:\a\b")), PathBuf::from(r"C:\a\b"));
        assert_eq!(strip_verbatim(Path::new(r"\\?\UNC\srv\sh\a")), PathBuf::from(r"\\srv\sh\a"));
        assert_eq!(strip_verbatim(Path::new("/a/b")), PathBuf::from("/a/b"));
    }
}
