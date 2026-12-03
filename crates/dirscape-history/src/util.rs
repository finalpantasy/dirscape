//! Small shared helpers: hashing, atomic writes, path matching.

use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use crate::{HistoryError, Result};

const fn crc64_table() -> [u64; 256] {
    let mut t = [0u64; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u64;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 { (c >> 1) ^ 0xC96C_5795_D787_0F42 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const fn crc32_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC64: [u64; 256] = crc64_table();
static CRC32: [u32; 256] = crc32_table();

/// CRC-64/XZ of `data`, little-endian. Integrity check on every stored block (detects torn
/// writes and bit rot; not a security measure). Pure Rust, no dependencies.
pub(crate) fn hash8(data: &[u8]) -> [u8; 8] {
    let mut c = !0u64;
    for &b in data {
        c = CRC64[((c ^ u64::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    (!c).to_le_bytes()
}

/// CRC-32 (IEEE) of `data`, little-endian. Used for change-log frames and folder-name hashes.
pub(crate) fn hash4(data: &[u8]) -> [u8; 4] {
    let mut c = !0u32;
    for &b in data {
        c = CRC32[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    (!c).to_le_bytes()
}

/// Folder name for a volume key. Keys from `volume_key_from_path` are already safe; anything
/// else is mapped to `[A-Za-z0-9._-]` and suffixed with a short hash so two different keys never
/// share a folder.
pub fn volume_dir_name(key: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-';
    if !key.is_empty() && key != "." && key != ".." && key.chars().all(safe) {
        return key.to_string();
    }
    let mut out: String = key.chars().map(|c| if safe(c) { c } else { '_' }).collect();
    if out.is_empty() || out == "." || out == ".." {
        out = "volume".into();
    }
    let h = hash4(key.as_bytes());
    out.push('~');
    for b in h {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Write `bytes` to `path` atomically: temp file in the same folder, fsync, rename.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut f = dirscape_core::private::create_file(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(HistoryError::Io(e));
    }
    Ok(())
}

fn fold_if(s: &str, case_sensitive: bool) -> String {
    if case_sensitive { s.to_string() } else { dirscape_core::util::fold_name(s) }
}

/// `abs` relative to `root` as a `/`-joined string (`""` for the root itself). `None` when `abs`
/// is not under `root`. Name comparison follows `case_sensitive`.
pub fn rel_of(root: &Path, abs: &Path, case_sensitive: bool) -> Option<String> {
    let mut r = root.components().filter(|c| !matches!(c, Component::CurDir)).peekable();
    let mut a = abs.components().filter(|c| !matches!(c, Component::CurDir));
    for rc in &mut r {
        let ac = a.next()?;
        let rs = rc.as_os_str().to_string_lossy();
        let as_ = ac.as_os_str().to_string_lossy();
        // Drive prefixes and roots always compare case-insensitively / by separator class.
        let same = match (rc, ac) {
            (Component::RootDir, Component::RootDir) => true,
            (Component::Prefix(_), Component::Prefix(_)) => {
                rs.eq_ignore_ascii_case(&as_)
            }
            _ => fold_if(&rs, case_sensitive) == fold_if(&as_, case_sensitive),
        };
        if !same {
            return None;
        }
    }
    let parts: Vec<String> = a
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    Some(parts.join("/"))
}

/// Absolute path string for `rel` under `root` (native separators).
pub fn abs_of(root: &Path, rel: &str) -> String {
    if rel.is_empty() {
        return root.to_string_lossy().into_owned();
    }
    let mut p = root.to_path_buf();
    for part in rel.split('/') {
        p.push(part);
    }
    p.to_string_lossy().into_owned()
}

/// Is `path` equal to or under `prefix`? Component-wise; ASCII-case-insensitive on Windows and
/// macOS (the common default file systems there).
pub fn path_under(path: &Path, prefix: &Path) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        let mut p = path.components();
        for pc in prefix.components() {
            match p.next() {
                Some(c) => {
                    if !c.as_os_str().to_string_lossy().eq_ignore_ascii_case(
                        &pc.as_os_str().to_string_lossy(),
                    ) {
                        return false;
                    }
                }
                None => return false,
            }
        }
        true
    } else {
        path.starts_with(prefix)
    }
}

pub(crate) fn corrupt(msg: impl Into<String>) -> HistoryError {
    HistoryError::Corrupt(msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_names_are_safe_and_distinct() {
        assert_eq!(volume_dir_name("c"), "c");
        let a = volume_dir_name("a/b");
        let b = volume_dir_name("a?b");
        assert_ne!(a, b);
        assert!(a.starts_with("a_b~"));
        assert_ne!(volume_dir_name(".."), "..");
    }

    #[test]
    fn crc_known_answers() {
        // Standard check values for "123456789".
        assert_eq!(u32::from_le_bytes(hash4(b"123456789")), 0xCBF4_3926);
        assert_eq!(u64::from_le_bytes(hash8(b"123456789")), 0x995D_C9BB_DF19_39FA);
        assert_ne!(hash8(b"a"), hash8(b"b"));
    }

    #[test]
    fn rel_paths() {
        let root = Path::new(if cfg!(windows) { r"C:\data" } else { "/data" });
        let abs = root.join("a").join("b");
        assert_eq!(rel_of(root, &abs, true).as_deref(), Some("a/b"));
        assert_eq!(rel_of(root, root, true).as_deref(), Some(""));
        let other = Path::new(if cfg!(windows) { r"C:\other\a" } else { "/other/a" });
        assert_eq!(rel_of(root, other, true), None);
        assert_eq!(abs_of(root, "a/b"), abs.to_string_lossy());
    }

    #[test]
    fn under() {
        let p = Path::new("/x/y/z");
        assert!(path_under(p, Path::new("/x/y")));
        assert!(!path_under(p, Path::new("/x/yy")));
    }
}
