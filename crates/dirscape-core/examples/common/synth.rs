// Synthetic tree generator shared by `examples/bench.rs` and the bytes-per-entry test in
// `src/index/proptests.rs` (both `include!` it inside a module that first imports `Entry`,
// `EntryFlags`, `EntryId`, `FileId` and `IndexBuilder`).

pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// The seed the benchmark uses.
pub const SEED: u64 = 0x9E37_79B9_7F4A_7C15;

const WORDS: &[&str] = &[
    "report", "invoice", "photo", "img", "data", "backup", "notes", "project", "final", "draft",
    "src", "main", "lib", "test", "config", "build", "cache", "log", "temp", "assets", "video",
    "music", "track", "scan", "budget", "summary", "client", "design", "mock", "release",
    "module", "index", "readme", "license", "setup", "update", "archive", "export", "import",
    "sample", "Résumé", "Straße", "Ünïcode", "node_modules", "target", "debug", "vendor",
];
const EXTS: &[&str] = &[
    "txt", "pdf", "jpg", "png", "rs", "js", "json", "md", "dll", "exe", "log", "mp4", "docx",
    "xlsx", "zip", "html", "css", "ts", "py", "h", "c", "cpp", "o", "bin", "dat",
];

fn name(r: &mut Rng, dir: bool) -> String {
    let mut s = String::new();
    for i in 0..1 + r.below(3) {
        if i > 0 {
            s.push(['_', '-', ' ', '.'][r.below(4) as usize]);
        }
        s.push_str(WORDS[r.below(WORDS.len() as u64) as usize]);
    }
    if r.below(3) == 0 {
        s.push_str(&r.below(10_000).to_string());
    }
    if !dir {
        s.push('.');
        s.push_str(EXTS[r.below(EXTS.len() as u64) as usize]);
    }
    s
}

/// Add entries to `b` until it holds `n`. Returns the directories and their depths.
pub fn populate(b: &mut IndexBuilder, r: &mut Rng, n: usize) -> (Vec<EntryId>, Vec<u32>) {
    let mut dirs: Vec<EntryId> = vec![EntryId::ROOT];
    // Depth of each entry in `dirs`; placement stays local but is capped at a realistic depth.
    let mut depth: Vec<u32> = vec![0];
    const MAX_DEPTH: u32 = 24;
    let mut i = 0usize;
    while b.len() < n {
        // Mostly-local placement (recent directories), like a real tree walk.
        let mut k = if dirs.len() > 64 && r.below(4) != 0 {
            dirs.len() - 1 - r.below(64) as usize
        } else {
            r.below(dirs.len() as u64) as usize
        };
        while depth[k] >= MAX_DEPTH {
            k = r.below(k as u64) as usize; // an earlier, usually shallower, directory
        }
        let pick = dirs[k];
        let is_dir = r.below(100) < 9;
        let nm = format!("{}{}", name(r, is_dir), if r.below(2) == 0 { String::new() } else { format!("_{i}") });
        let fid = FileId::new(i as u64 + 16, 0);
        let mtime = 1_700_000_000_000_000 + r.below(400 * 86_400) as i64 * 1_000_000;
        let e = if is_dir {
            Entry::dir().with_file_id(fid).with_times(mtime, mtime)
        } else {
            let size = match r.below(10) {
                0 => 0,
                1..=6 => r.below(64 * 1024),
                7 | 8 => r.below(16 << 20),
                _ => r.below(4 << 30),
            };
            // A few hard links (same file id) and hidden files.
            let fid = if r.below(200) == 0 { FileId::new(16 + r.below(i as u64 + 1), 0) } else { fid };
            let mut e = Entry::file(size, size.div_ceil(4096) * 4096).with_file_id(fid).with_times(mtime, mtime);
            if r.below(50) == 0 {
                e = e.with_flags(EntryFlags::HIDDEN);
            }
            e
        };
        let id = b.add(pick, &nm, e);
        if is_dir {
            dirs.push(id);
            depth.push(depth[k] + 1);
        }
        i += 1;
    }
    (dirs, depth)
}
