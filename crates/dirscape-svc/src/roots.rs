//! Which roots the service indexes by default, per OS.

use std::path::PathBuf;

/// Default roots when `config.toml` names none: every fixed local volume.
pub fn default_roots() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        fixed_drives()
    }
    #[cfg(target_os = "macos")]
    {
        macos_roots()
    }
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string("/proc/self/mounts") {
            Ok(text) => {
                let roots = parse_linux_mounts(&text);
                if roots.is_empty() { vec![PathBuf::from("/")] } else { roots }
            }
            Err(_) => vec![PathBuf::from("/")],
        }
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        vec![PathBuf::from("/")]
    }
}

#[cfg(windows)]
fn fixed_drives() -> Vec<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: GetLogicalDrives takes no arguments and returns a bitmask.
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `root` is a valid NUL-terminated UTF-16 string that outlives the call.
        let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
        if kind == DRIVE_FIXED {
            out.push(PathBuf::from(format!("{letter}:\\")));
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn macos_roots() -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from("/")];
    if let Ok(rd) = std::fs::read_dir("/Volumes") {
        let mut extra: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                // The boot volume shows up as a symlink to `/`; real volumes are directories.
                std::fs::symlink_metadata(p).map(|m| m.is_dir() && !m.file_type().is_symlink()).unwrap_or(false)
            })
            .collect();
        extra.sort();
        out.extend(extra);
    }
    out
}

fn unescape_mount(s: &str) -> String {
    // /proc/self/mounts encodes space, tab, newline and backslash as \040 \011 \012 \134.
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Mount points of real, local, disk-backed filesystems from `/proc/self/mounts` text.
/// Pure, so it is tested on every OS.
pub fn parse_linux_mounts(text: &str) -> Vec<PathBuf> {
    const DISK_FS: &[&str] = &[
        "ext2", "ext3", "ext4", "btrfs", "xfs", "zfs", "f2fs", "jfs", "reiserfs", "bcachefs",
        "vfat", "exfat", "ntfs", "ntfs3", "fuseblk",
    ];
    let mut out: Vec<PathBuf> = Vec::new();
    for line in text.lines() {
        let mut f = line.split_whitespace();
        let (_dev, mp, fs) = match (f.next(), f.next(), f.next()) {
            (Some(d), Some(m), Some(t)) => (d, m, t),
            _ => continue,
        };
        if !DISK_FS.contains(&fs) {
            continue;
        }
        let mp = unescape_mount(mp);
        if mp.starts_with("/proc") || mp.starts_with("/sys") || mp.starts_with("/dev") {
            continue;
        }
        let p = PathBuf::from(mp);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_mounts() {
        let text = "\
sysfs /sys sysfs rw 0 0
/dev/sda2 / ext4 rw,relatime 0 0
tmpfs /run tmpfs rw 0 0
/dev/sda1 /boot/efi vfat rw 0 0
/dev/sdb1 /mnt/my\\040disk btrfs rw 0 0
/dev/sdb1 /mnt/my\\040disk btrfs rw 0 0
C:\\ /mnt/c 9p rw 0 0
";
        let got = parse_linux_mounts(text);
        assert_eq!(
            got,
            vec![PathBuf::from("/"), PathBuf::from("/boot/efi"), PathBuf::from("/mnt/my disk")]
        );
    }
}
