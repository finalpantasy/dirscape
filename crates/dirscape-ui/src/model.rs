//! Display model: file-type categories, the flattened tree the layouts work on, formatting.

use dirscape_proto::{SizeBasis, TreeNode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Folder,
    Image,
    Video,
    Audio,
    Archive,
    Document,
    Code,
    Executable,
    Data,
    Disk,
    Other,
    /// Synthetic "smaller items" remainder.
    Smaller,
}

impl Kind {
    pub const ALL: [Kind; 11] = [
        Kind::Folder,
        Kind::Image,
        Kind::Video,
        Kind::Audio,
        Kind::Archive,
        Kind::Document,
        Kind::Code,
        Kind::Executable,
        Kind::Data,
        Kind::Disk,
        Kind::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Folder => "Folders",
            Kind::Image => "Images",
            Kind::Video => "Video",
            Kind::Audio => "Audio",
            Kind::Archive => "Archives",
            Kind::Document => "Documents",
            Kind::Code => "Code and text",
            Kind::Executable => "Programs",
            Kind::Data => "Data and caches",
            Kind::Disk => "Disk images",
            Kind::Other => "Other",
            Kind::Smaller => "Smaller items",
        }
    }

    /// Base colour (sRGB 0xRRGGBB) before cushion shading.
    pub fn color(self) -> u32 {
        match self {
            Kind::Folder => 0x5f7099,
            Kind::Image => 0x2fb8a6,
            Kind::Video => 0xe0508f,
            Kind::Audio => 0x9a6bf0,
            Kind::Archive => 0xf0932b,
            Kind::Document => 0x4a8df0,
            Kind::Code => 0x58c15a,
            Kind::Executable => 0xe8604c,
            Kind::Data => 0xe5c03a,
            Kind::Disk => 0xc77d4b,
            Kind::Other => 0x8d97a8,
            Kind::Smaller => 0x4b5366,
        }
    }
}

pub fn kind_of_name(name: &str, is_dir: bool) -> Kind {
    if is_dir {
        return Kind::Folder;
    }
    let ext = match name.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() => e.to_ascii_lowercase(),
        _ => return Kind::Other,
    };
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "heic" | "heif" | "avif"
        | "svg" | "ico" | "psd" | "xcf" | "raw" | "cr2" | "nef" | "arw" | "dng" | "exr" | "hdr"
        | "dds" | "tga" | "ktx" | "ktx2" => Kind::Image,
        "mp4" | "mkv" | "mov" | "avi" | "wmv" | "webm" | "flv" | "m4v" | "mpg" | "mpeg" | "m2ts"
        | "vob" | "bik" | "usm" => Kind::Video,
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "wma" | "opus" | "aiff" | "mid" | "midi" | "wem"
        | "bnk" | "fsb" => Kind::Audio,
        "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "cab" | "lz4" | "jar"
        | "apk" | "whl" | "nupkg" | "crate" | "deb" | "rpm" => Kind::Archive,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "rtf" | "epub"
        | "mobi" | "pages" | "numbers" | "key" | "csv" => Kind::Document,
        "rs" | "c" | "h" | "cpp" | "hpp" | "cc" | "cs" | "py" | "js" | "mjs" | "ts" | "tsx" | "jsx"
        | "java" | "kt" | "go" | "rb" | "php" | "swift" | "lua" | "gd" | "gdshader" | "wgsl" | "glsl"
        | "hlsl" | "sh" | "ps1" | "bat" | "cmd" | "toml" | "yaml" | "yml" | "json" | "xml" | "html"
        | "css" | "md" | "txt" | "log" | "ini" | "cfg" | "lock" | "tscn" | "tres" | "sql" | "rst"
        | "obj" | "fbx" | "gltf" | "glb" | "blend" => Kind::Code,
        "exe" | "dll" | "sys" | "msi" | "so" | "dylib" | "o" | "lib" | "a" | "pdb" | "rlib" | "rmeta"
        | "pyd" | "node" | "scr" | "efi" | "class" | "pyc" | "ilk" | "exp" | "d" => {
            Kind::Executable
        }
        "db" | "sqlite" | "sqlite3" | "mdb" | "mdf" | "ldf" | "bak" | "dat" | "bin" | "pak" | "bank"
        | "cache" | "idx" | "pack" | "dmp" | "etl" | "tmp" | "ldb" | "wal" | "shm" | "sav" | "data" => {
            Kind::Data
        }
        "vhd" | "vhdx" | "vmdk" | "vdi" | "iso" | "img" | "qcow2" | "wim" | "esd" | "dmg" | "swm" => {
            Kind::Disk
        }
        _ => Kind::Other,
    }
}

/// Stable hash of a path (FNV-1a), used to match items between two layouts.
pub fn key_of(path: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[derive(Clone, Debug)]
pub struct ANode {
    pub key: u64,
    pub parent: u32,
    pub depth: u16,
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    /// Size in the active basis; children are sorted by this.
    pub size: u64,
    pub logical: u64,
    pub allocated: u64,
    pub files: u64,
    pub dirs: u64,
    pub modified: i64,
    pub flags: u32,
    pub kind: Kind,
    pub children: Vec<u32>,
    /// The synthetic "smaller items" remainder of a directory.
    pub other: bool,
}

pub const NO_NODE: u32 = u32::MAX;

/// A tree flattened into an arena (index 0 = root). Immutable once built.
#[derive(Clone, Debug, Default)]
pub struct Arena {
    pub nodes: Vec<ANode>,
}

impl Arena {
    pub fn from_tree(root: &TreeNode, basis: SizeBasis) -> Arena {
        let mut a = Arena::default();
        a.push(root, NO_NODE, 0, basis);
        a
    }

    fn push(&mut self, t: &TreeNode, parent: u32, depth: u16, basis: SizeBasis) -> u32 {
        let n = &t.node;
        let size = match basis {
            SizeBasis::Logical => n.logical,
            SizeBasis::Allocated => n.allocated,
        };
        let idx = self.nodes.len() as u32;
        self.nodes.push(ANode {
            key: key_of(&n.path),
            parent,
            depth,
            name: if n.name.is_empty() { n.path.clone() } else { n.name.clone() },
            path: n.path.clone(),
            is_dir: n.is_dir,
            size,
            logical: n.logical,
            allocated: n.allocated,
            files: n.files,
            dirs: n.dirs,
            modified: n.modified,
            flags: n.flags,
            kind: kind_of_name(&n.name, n.is_dir),
            children: Vec::new(),
            other: false,
        });
        // Children in descending size of the active basis.
        let mut order: Vec<&TreeNode> = t.children.iter().collect();
        let key = |c: &TreeNode| match basis {
            SizeBasis::Logical => c.node.logical,
            SizeBasis::Allocated => c.node.allocated,
        };
        order.sort_by_key(|c| std::cmp::Reverse(key(c)));
        let mut kids = Vec::with_capacity(order.len() + 1);
        for c in order {
            if key(c) == 0 {
                continue;
            }
            kids.push(self.push(c, idx, depth + 1, basis));
        }
        if t.omitted_bytes > 0 && !t.children.is_empty() {
            let oi = self.nodes.len() as u32;
            let path = format!("{}\u{0}smaller", n.path);
            self.nodes.push(ANode {
                key: key_of(&path),
                parent: idx,
                depth: depth + 1,
                name: format!("{} smaller items", t.omitted_children),
                path: n.path.clone(),
                is_dir: false,
                size: t.omitted_bytes,
                logical: t.omitted_bytes,
                allocated: t.omitted_bytes,
                files: t.omitted_children,
                dirs: 0,
                modified: 0,
                flags: 0,
                kind: Kind::Smaller,
                children: Vec::new(),
                other: true,
            });
            kids.push(oi);
        }
        self.nodes[idx as usize].children = kids;
        idx
    }

    pub fn root(&self) -> &ANode {
        &self.nodes[0]
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Ancestor chain from the root to `idx` inclusive.
    pub fn chain(&self, idx: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut cur = idx;
        while cur != NO_NODE {
            out.push(cur);
            cur = self.nodes[cur as usize].parent;
        }
        out.reverse();
        out
    }

    pub fn find_key(&self, key: u64) -> Option<u32> {
        self.nodes.iter().position(|n| n.key == key).map(|i| i as u32)
    }
}

// ---------------------------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------------------------

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if v >= 100.0 {
        format!("{:.0} {}", v, UNITS[u])
    } else if v >= 10.0 {
        format!("{:.1} {}", v, UNITS[u])
    } else {
        format!("{:.2} {}", v, UNITS[u])
    }
}

pub fn human_count(n: u64) -> String {
    if n >= 10_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1e6)
    } else if n >= 10_000 {
        format!("{:.0}K", n as f64 / 1e3)
    } else if n >= 1000 {
        format!("{},{:03}", n / 1000, n % 1000)
    } else {
        n.to_string()
    }
}

pub fn human_percent(frac: f64) -> String {
    let p = frac * 100.0;
    if p >= 10.0 {
        format!("{p:.0}%")
    } else if p >= 1.0 {
        format!("{p:.1}%")
    } else if p >= 0.01 {
        format!("{p:.2}%")
    } else {
        "<0.01%".to_string()
    }
}

/// Days from civil date (Howard Hinnant's algorithm), for date formatting without a crate.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `2026-12-03` style date (UTC) for a microsecond timestamp; `-` when unknown.
pub fn date_string(micros: i64) -> String {
    if micros <= 0 {
        return "-".into();
    }
    let (y, m, d) = civil_from_days(micros / 1_000_000 / 86_400);
    format!("{y:04}-{m:02}-{d:02}")
}

/// "3 d ago", "2 mo ago" relative to `now`.
pub fn ago_string(micros: i64, now: i64) -> String {
    if micros <= 0 {
        return "unknown".into();
    }
    let secs = ((now - micros) / 1_000_000).max(0);
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        86_400..=2_591_999 => format!("{} d ago", secs / 86_400),
        2_592_000..=31_535_999 => format!("{} mo ago", secs / 2_592_000),
        _ => format!("{:.1} y ago", secs as f64 / 31_536_000.0),
    }
}

pub fn parent_of(path: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    p.parent().and_then(|x| {
        let s = x.to_string_lossy().to_string();
        if s.is_empty() { None } else { Some(s) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_format() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1536), "1.50 KB");
        assert_eq!(human_size(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(human_size(250 * 1024 * 1024 * 1024), "250 GB");
    }

    #[test]
    fn dates_format() {
        // 2026-12-03 00:00:00 UTC
        assert_eq!(date_string(1_796_256_000_000_000), "2026-12-03");
        assert_eq!(date_string(0), "-");
    }

    #[test]
    fn kinds() {
        assert_eq!(kind_of_name("a.PNG", false), Kind::Image);
        assert_eq!(kind_of_name("a", true), Kind::Folder);
        assert_eq!(kind_of_name(".gitignore", false), Kind::Other);
        assert_eq!(kind_of_name("x.rs", false), Kind::Code);
    }

    #[test]
    fn arena_sorts_and_adds_remainder() {
        use dirscape_proto::NodeDto;
        let mk = |name: &str, size: u64, dir: bool| TreeNode {
            node: NodeDto {
                path: format!("/r/{name}"),
                name: name.into(),
                is_dir: dir,
                logical: size,
                allocated: size,
                ..Default::default()
            },
            children: vec![],
            omitted_children: 0,
            omitted_bytes: 0,
        };
        let root = TreeNode {
            node: NodeDto { path: "/r".into(), name: "r".into(), is_dir: true, logical: 100, allocated: 100, ..Default::default() },
            children: vec![mk("a", 10, false), mk("b", 60, false), mk("c", 0, false)],
            omitted_children: 4,
            omitted_bytes: 30,
        };
        let a = Arena::from_tree(&root, SizeBasis::Allocated);
        assert_eq!(a.nodes.len(), 4);
        let kids: Vec<&str> = a.nodes[0].children.iter().map(|&i| a.nodes[i as usize].name.as_str()).collect();
        assert_eq!(kids[0], "b");
        assert_eq!(kids[1], "a");
        assert!(a.nodes[a.nodes[0].children[2] as usize].other);
    }
}
