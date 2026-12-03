//! Small helpers over the `plist` crate for `diskutil ... -plist` and `hdiutil ... -plist`.

use std::io::Cursor;

use plist::{Dictionary, Value};

use crate::error::{DiskError, Result};

/// Parse an XML (or binary) property list whose root is a dictionary.
pub fn parse_dict(text: &str) -> Result<Dictionary> {
    let value = Value::from_reader(Cursor::new(text.as_bytes()))
        .map_err(|e| DiskError::Invalid(format!("unreadable property list: {e}")))?;
    value
        .into_dictionary()
        .ok_or_else(|| DiskError::Invalid("property list root is not a dictionary".into()))
}

/// Typed lookups that return `None` instead of failing on a missing or mistyped key.
pub trait DictExt {
    fn get_str(&self, key: &str) -> Option<&str>;
    /// Non-negative integers and whole reals.
    fn get_u64(&self, key: &str) -> Option<u64>;
    fn get_f64(&self, key: &str) -> Option<f64>;
    fn get_bool(&self, key: &str) -> Option<bool>;
    /// The dictionaries in an array value (other elements are skipped).
    fn get_dicts(&self, key: &str) -> Vec<&Dictionary>;
    /// The strings in an array value.
    fn get_strings(&self, key: &str) -> Vec<String>;
    /// First of several spellings of the same key.
    fn first_str(&self, keys: &[&str]) -> Option<&str> {
        keys.iter().find_map(|k| self.get_str(k))
    }
    fn first_u64(&self, keys: &[&str]) -> Option<u64> {
        keys.iter().find_map(|k| self.get_u64(k))
    }
}

impl DictExt for Dictionary {
    fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_string)
    }

    fn get_u64(&self, key: &str) -> Option<u64> {
        let v = self.get(key)?;
        if let Some(n) = v.as_unsigned_integer() {
            return Some(n);
        }
        if let Some(n) = v.as_signed_integer() {
            return u64::try_from(n).ok();
        }
        v.as_real().filter(|f| *f >= 0.0 && f.is_finite()).map(|f| f as u64)
    }

    fn get_f64(&self, key: &str) -> Option<f64> {
        let v = self.get(key)?;
        v.as_real()
            .or_else(|| v.as_signed_integer().map(|n| n as f64))
            .or_else(|| v.as_unsigned_integer().map(|n| n as f64))
    }

    fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(Value::as_boolean)
    }

    fn get_dicts(&self, key: &str) -> Vec<&Dictionary> {
        self.get(key)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_dictionary).collect())
            .unwrap_or_default()
    }

    fn get_strings(&self, key: &str) -> Vec<String> {
        self.get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_string)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// `/dev/disk3s1` -> `disk3s1`.
pub fn strip_dev(s: &str) -> &str {
    s.strip_prefix("/dev/").unwrap_or(s)
}

/// `disk3s1s1` -> `disk3`; `disk3` -> `disk3`; anything else -> `None`.
pub fn whole_disk_of(id: &str) -> Option<String> {
    let rest = id.strip_prefix("disk")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let tail = &rest[digits.len()..];
    // What follows must be `s<digits>` repeated (slice and snapshot suffixes).
    let mut t = tail;
    while !t.is_empty() {
        let after = t.strip_prefix('s')?;
        let n: usize = after.chars().take_while(char::is_ascii_digit).count();
        if n == 0 {
            return None;
        }
        t = &after[n..];
    }
    Some(format!("disk{digits}"))
}

/// A device identifier safe to put on a command line: `disk` + digits, optionally `s` + digits
/// slices. Never starts with `-` and holds no path or option text.
pub fn is_safe_id(id: &str) -> bool {
    whole_disk_of(id).is_some()
}

/// The slice number of `disk4s2` (2), or the number of the last `s` group for snapshots.
pub fn slice_number(id: &str) -> Option<u32> {
    let rest = id.strip_prefix("disk")?;
    let after_digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let first = after_digits.strip_prefix('s')?;
    let n: String = first.chars().take_while(char::is_ascii_digit).collect();
    n.parse().ok()
}

/// FNV-1a 64-bit, for synthetic identities of disk images.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Synthetic serial of a disk image: `image-` + 16 hex digits of the FNV-1a hash of its path.
pub fn image_serial(image_path: &str) -> String {
    format!("image-{:016x}", fnv1a64(image_path.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(whole_disk_of("disk3s1s1").as_deref(), Some("disk3"));
        assert_eq!(whole_disk_of("disk12").as_deref(), Some("disk12"));
        assert_eq!(whole_disk_of("/dev/disk3"), None);
        assert_eq!(whole_disk_of("disk"), None);
        assert_eq!(whole_disk_of("disk3x"), None);
        assert_eq!(whole_disk_of("disk3s"), None);
        assert!(is_safe_id("disk0s2"));
        assert!(!is_safe_id("-disk0"));
        assert!(!is_safe_id("disk0 s2"));
        assert_eq!(slice_number("disk4s2"), Some(2));
        assert_eq!(slice_number("disk4"), None);
        assert_eq!(strip_dev("/dev/disk2s3"), "disk2s3");
    }

    #[test]
    fn image_serial_is_stable() {
        let a = image_serial("/private/tmp/a.dmg");
        assert_eq!(a, image_serial("/private/tmp/a.dmg"));
        assert_ne!(a, image_serial("/private/tmp/b.dmg"));
        assert_eq!(a.len(), "image-".len() + 16);
    }

    #[test]
    fn dict_accessors() {
        let d = parse_dict(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>A</key><string>x</string><key>N</key><integer>42</integer><key>B</key><true/>
<key>R</key><real>1.5</real><key>L</key><array><string>p</string><dict/></array>
</dict></plist>"#,
        )
        .unwrap();
        assert_eq!(d.get_str("A"), Some("x"));
        assert_eq!(d.get_u64("N"), Some(42));
        assert_eq!(d.get_bool("B"), Some(true));
        assert_eq!(d.get_f64("R"), Some(1.5));
        assert_eq!(d.get_strings("L"), vec!["p".to_string()]);
        assert_eq!(d.get_dicts("L").len(), 1);
        assert_eq!(d.get_str("missing"), None);
        assert_eq!(d.get_str("N"), None);
        assert!(parse_dict("not a plist").is_err());
    }
}
