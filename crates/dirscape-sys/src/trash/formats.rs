//! Pure encoders and parsers for trash metadata. Compiled and tested on every OS even though each
//! OS uses only its own part.

#![allow(dead_code)]

// ---------------------------------------------------------------------------------------------
// Windows `$Recycle.Bin` `$I` records
// ---------------------------------------------------------------------------------------------

/// Contents of a `$I<id>` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecycleInfo {
    pub original: String,
    pub size: u64,
    /// Windows FILETIME of the deletion.
    pub deleted_filetime: u64,
}

fn u64_le(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn utf16_until_nul(raw: &[u8]) -> String {
    let units: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// Parse version 1 (Vista to Windows 8.1: fixed 520-byte path) and version 2 (Windows 10+:
/// length-prefixed path) records. `None` for anything else or truncated data.
pub fn parse_recycle_info(b: &[u8]) -> Option<RecycleInfo> {
    let version = u64_le(b, 0)?;
    let size = u64_le(b, 8)?;
    let deleted_filetime = u64_le(b, 16)?;
    let original = match version {
        1 => utf16_until_nul(b.get(24..24 + 520)?),
        2 => {
            let chars = u32::from_le_bytes(b.get(24..28)?.try_into().ok()?) as usize;
            if chars == 0 || chars > 32_768 {
                return None;
            }
            utf16_until_nul(b.get(28..28 + chars * 2)?)
        }
        _ => return None,
    };
    if original.is_empty() {
        return None;
    }
    Some(RecycleInfo { original, size, deleted_filetime })
}

/// Build a version 2 record (used by tests and by nothing else: Windows writes its own).
pub fn build_recycle_info_v2(original: &str, size: u64, deleted_filetime: u64) -> Vec<u8> {
    let units: Vec<u16> = original.encode_utf16().chain(Some(0)).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&2u64.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&deleted_filetime.to_le_bytes());
    out.extend_from_slice(&(units.len() as u32).to_le_bytes());
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// `$R...` payload name -> its `$I...` record name.
pub fn recycle_info_name(r_name: &str) -> Option<String> {
    let rest = r_name.strip_prefix("$R").or_else(|| r_name.strip_prefix("$r"))?;
    Some(format!("$I{rest}"))
}

/// `$I...` record name -> its `$R...` payload name.
pub fn recycle_payload_name(i_name: &str) -> Option<String> {
    let rest = i_name.strip_prefix("$I").or_else(|| i_name.strip_prefix("$i"))?;
    Some(format!("$R{rest}"))
}

// ---------------------------------------------------------------------------------------------
// freedesktop trash
// ---------------------------------------------------------------------------------------------

/// Percent-encode a path for `Path=`: unreserved characters and `/` stay, every other byte (also
/// non-UTF-8 ones) becomes `%XX`.
pub fn encode_trash_path(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Inverse of [`encode_trash_path`]; malformed escapes are kept literally.
pub fn decode_trash_path(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Text of `info/<name>.trashinfo`. `deletion_date` is local time `YYYY-MM-DDThh:mm:ss`.
pub fn trashinfo_text(path_raw: &[u8], deletion_date: &str) -> String {
    format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        encode_trash_path(path_raw),
        deletion_date
    )
}

/// `(decoded Path bytes, DeletionDate)` of a `.trashinfo` file.
pub fn parse_trashinfo(text: &str) -> Option<(Vec<u8>, Option<String>)> {
    let mut in_group = false;
    let mut path = None;
    let mut date = None;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with('[') {
            in_group = line == "[Trash Info]";
            continue;
        }
        if !in_group {
            continue;
        }
        if let Some(v) = line.strip_prefix("Path=") {
            path.get_or_insert_with(|| decode_trash_path(v));
        } else if let Some(v) = line.strip_prefix("DeletionDate=") {
            date.get_or_insert_with(|| v.to_string());
        }
    }
    path.map(|p| (p, date))
}

/// `YYYY-MM-DDThh:mm:ss` from calendar fields.
pub fn format_deletion_date(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> String {
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}")
}

/// `name`, `name.2`, `name.3`, ... : the n-th candidate trash name (n starts at 1).
pub fn candidate_name(name: &[u8], n: u32) -> Vec<u8> {
    if n <= 1 {
        name.to_vec()
    } else {
        let mut v = name.to_vec();
        v.extend_from_slice(format!(".{n}").as_bytes());
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycle_v2_round_trip_and_v1() {
        let raw = build_recycle_info_v2(r"C:\Users\x\café 1.txt", 1234, 133_000_000_000_000_000);
        let info = parse_recycle_info(&raw).unwrap();
        assert_eq!(info.original, r"C:\Users\x\café 1.txt");
        assert_eq!(info.size, 1234);
        assert_eq!(info.deleted_filetime, 133_000_000_000_000_000);

        let mut v1 = Vec::new();
        v1.extend_from_slice(&1u64.to_le_bytes());
        v1.extend_from_slice(&7u64.to_le_bytes());
        v1.extend_from_slice(&9u64.to_le_bytes());
        let mut path: Vec<u8> = r"D:\a\b".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        path.resize(520, 0);
        v1.extend_from_slice(&path);
        let info = parse_recycle_info(&v1).unwrap();
        assert_eq!((info.original.as_str(), info.size), (r"D:\a\b", 7));
    }

    #[test]
    fn recycle_garbage_is_none() {
        assert_eq!(parse_recycle_info(&[]), None);
        assert_eq!(parse_recycle_info(&[0u8; 40]), None);
        let mut raw = build_recycle_info_v2("C:\\a", 1, 1);
        raw.truncate(30);
        assert_eq!(parse_recycle_info(&raw), None);
        // absurd length field
        let mut raw = build_recycle_info_v2("C:\\a", 1, 1);
        raw[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_recycle_info(&raw), None);
    }

    #[test]
    fn recycle_names_map_both_ways() {
        assert_eq!(recycle_info_name("$R1ABCD.txt").as_deref(), Some("$I1ABCD.txt"));
        assert_eq!(recycle_payload_name("$I1ABCD.txt").as_deref(), Some("$R1ABCD.txt"));
        assert_eq!(recycle_info_name("plain.txt"), None);
    }

    #[test]
    fn path_encoding_round_trips() {
        for raw in [
            &b"/home/u/My File (1).txt"[..],
            "/home/u/caf\u{e9}/\u{65e5}\u{672c}".as_bytes(),
            b"/a/100%/x y",
            &[b'/', b'a', 0xFF, 0xFE, b'z'][..],
        ] {
            let enc = encode_trash_path(raw);
            assert!(enc.is_ascii());
            assert!(!enc.contains(' '));
            assert_eq!(decode_trash_path(&enc), raw);
        }
        assert_eq!(encode_trash_path(b"/a b"), "/a%20b");
        assert_eq!(decode_trash_path("%zz%4"), b"%zz%4");
    }

    #[test]
    fn trashinfo_round_trip() {
        let t = trashinfo_text(b"/home/u/a b.txt", "2026-12-03T10:11:12");
        assert_eq!(
            t,
            "[Trash Info]\nPath=/home/u/a%20b.txt\nDeletionDate=2026-12-03T10:11:12\n"
        );
        let (p, d) = parse_trashinfo(&t).unwrap();
        assert_eq!(p, b"/home/u/a b.txt");
        assert_eq!(d.as_deref(), Some("2026-12-03T10:11:12"));
        // Other groups and CRLF are tolerated; no Path means not a trashinfo.
        assert!(parse_trashinfo("[Other]\nPath=/x\n").is_none());
        let (p, _) = parse_trashinfo("[Trash Info]\r\nPath=/y\r\n").unwrap();
        assert_eq!(p, b"/y");
    }

    #[test]
    fn candidates_and_dates() {
        assert_eq!(candidate_name(b"a.txt", 1), b"a.txt");
        assert_eq!(candidate_name(b"a.txt", 3), b"a.txt.3");
        assert_eq!(format_deletion_date(2026, 1, 2, 3, 4, 5), "2026-01-02T03:04:05");
    }
}
