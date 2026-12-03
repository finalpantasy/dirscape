//! Compression advisor and apply (design feature 8; platform matrix last row).
//!
//! * Windows NTFS: LZX/XPRESS via `compact.exe /c /exe:<alg>` (WOF). Advice samples files and
//!   compresses the sample in memory to estimate the ratio; it never modifies anything.
//! * macOS APFS: transparent decmpfs; estimate by sampling, apply via `ditto --hfsCompression`
//!   into a temp sibling then swap (only if the file did not change meanwhile and really shrank).
//! * Linux btrfs: `btrfs property set <dir> compression zstd` plus a recompressing defragment of
//!   the files; other filesystems: `supported = false`, report only.
//!
//! Apply runs in the caller's (user's) process; per-file failures are collected, never fatal.
//! Cancelling `apply`/`remove` returns `Ok` with what was done so far (the caller holds the token
//! and knows it cancelled); cancelling `advise` returns `SysError::Cancelled`.
//!
//! How the estimate works: files at or above `min_file_size` that are not obviously incompressible
//! (archives, images, video, ...) are sampled with probability proportional to their size, so the
//! few large files that decide the outcome are the ones read. Up to 1 MiB (three 256 KiB slices
//! for bigger files) of each sampled file is deflated in memory with a pure-Rust deflater, the
//! deflate ratio is mapped to the target method's ratio, rounded to whole 4 KiB clusters (a file
//! has to shrink by a cluster before it saves anything), and the mean saving fraction is applied
//! to all eligible bytes.

use crate::{Result, SysError};
use dirscape_core::CancelToken;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::Metadata;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[cfg(unix)]
#[path = "compression/unix.rs"]
mod imp;
#[cfg(windows)]
#[path = "compression/windows.rs"]
mod imp;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompressionMethod {
    NtfsLzx,
    NtfsXpress8k,
    ApfsDecmpfs,
    BtrfsZstd,
}

#[derive(Clone, Debug)]
pub struct AdviseOptions {
    /// Stop sampling after this many files.
    pub max_sample_files: usize,
    /// Stop sampling after reading this many bytes.
    pub max_sample_bytes: u64,
    /// Ignore files smaller than this (not worth compressing).
    pub min_file_size: u64,
}

impl Default for AdviseOptions {
    fn default() -> Self {
        AdviseOptions {
            max_sample_files: 200,
            max_sample_bytes: 256 << 20,
            min_file_size: 16 << 10,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompressionAdvice {
    /// Best method for this folder's filesystem, `None` if none applies.
    pub method: Option<CompressionMethod>,
    /// The filesystem supports a transparent compression at all.
    pub supported: bool,
    /// `apply` can run here (may need tools such as `compact.exe` or `btrfs` on PATH).
    pub apply_supported: bool,
    /// Why not, or caveats, in one sentence for the UI.
    pub note: String,
    pub sampled_files: u64,
    pub sampled_bytes: u64,
    /// Compressed size / original size over the sample (1.0 = no gain).
    pub ratio: f32,
    /// Extrapolated saving over the whole folder, bytes.
    pub estimated_saved_bytes: u64,
    /// The folder already looks compressed (skip it).
    pub already_compressed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompressionOutcome {
    pub files_done: u64,
    pub files_skipped: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// `(path, reason)` for skipped files, capped at 1000.
    pub skipped: Vec<(PathBuf, String)>,
}

pub(crate) const SKIPPED_CAP: usize = 1000;

impl CompressionOutcome {
    pub(crate) fn skip(&mut self, path: &Path, reason: impl Into<String>) {
        self.files_skipped += 1;
        if self.skipped.len() < SKIPPED_CAP {
            self.skipped.push((path.to_path_buf(), reason.into()));
        }
    }
}

/// Allocation unit used for the "has to shrink by a whole cluster" rule.
const CLUSTER: u64 = 4096;
const SLICE: u64 = 256 << 10;
const WHOLE_FILE_MAX: u64 = 4 * SLICE;

/// Result of looking at a folder's filesystem.
pub(crate) struct FsSupport {
    pub method: Option<CompressionMethod>,
    pub supported: bool,
    pub apply_supported: bool,
    pub note: String,
}

/// Extensions of formats that are already compressed; sampling and applying skip them.
const INCOMPRESSIBLE_EXT: &[&str] = &[
    "zip", "7z", "rar", "gz", "tgz", "bz2", "xz", "zst", "lz4", "lzma", "br", "cab", "jar", "apk",
    "aab", "whl", "nupkg", "vsix", "crx", "docx", "xlsx", "pptx", "odt", "ods", "odp", "epub",
    "jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif", "jxl", "mp3", "aac", "m4a",
    "flac", "ogg", "opus", "wma", "mp4", "m4v", "mkv", "avi", "mov", "webm", "wmv", "flv", "dmg",
    "msix", "appx", "wim", "esd",
];

pub(crate) fn is_incompressible_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| INCOMPRESSIBLE_EXT.iter().any(|x| x.eq_ignore_ascii_case(e)))
        .unwrap_or(false)
}

fn round_up(n: u64, unit: u64) -> u64 {
    n.div_ceil(unit) * unit
}

// ---------------------------------------------------------------------------------------------
// Estimation (pure parts)
// ---------------------------------------------------------------------------------------------

/// Map the deflate ratio of a slice to the ratio the target method would reach.
///
/// `NtfsLzx` is calibrated against real `compact /exe:lzx` runs (ignored test
/// `calibrate_against_compact`, 100 MiB per corpus): estimate / real saving was 1.02 for Rust
/// source text, 0.92 for rlib and exe files and 1.10 for driver binaries, so one constant is
/// right to about 10%. The other methods are NOT measured: `NtfsXpress8k` follows the published
/// gap to LZX, and `ApfsDecmpfs` and `BtrfsZstd` are untested guesses (no Mac or btrfs volume
/// was available), so their estimates are rough.
pub(crate) fn method_ratio(method: CompressionMethod, deflate_ratio: f64) -> f64 {
    let scale = match method {
        CompressionMethod::NtfsLzx => 0.92,
        CompressionMethod::NtfsXpress8k => 1.05,
        CompressionMethod::ApfsDecmpfs => 1.0,
        CompressionMethod::BtrfsZstd => 0.97,
    };
    (deflate_ratio * scale).clamp(0.02, 1.0)
}

/// Saving fraction of one file after cluster rounding, given the compressed/original `ratio`.
pub(crate) fn saving_fraction(size: u64, ratio: f64) -> f64 {
    if size == 0 {
        return 0.0;
    }
    let before = round_up(size, CLUSTER);
    let est = round_up((size as f64 * ratio).ceil() as u64, CLUSTER);
    // Transparent compression stores the data uncompressed unless it saves at least a cluster.
    let after = if est + CLUSTER <= before { est } else { before };
    (before - after) as f64 / size as f64
}

/// Deterministic xorshift64* so the same folder gives the same estimate.
struct Rng(u64);

impl Rng {
    fn next_unit(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((r >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }
}

struct Sampled {
    key: f64,
    path: PathBuf,
    size: u64,
}

impl PartialEq for Sampled {
    fn eq(&self, o: &Self) -> bool {
        self.key.total_cmp(&o.key).is_eq()
    }
}
impl Eq for Sampled {}
impl PartialOrd for Sampled {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Sampled {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.key.total_cmp(&o.key)
    }
}

/// Weighted reservoir (Efraimidis-Spirakis): keeps `k` files, each with probability growing with
/// its size.
struct Reservoir {
    k: usize,
    rng: Rng,
    heap: BinaryHeap<Reverse<Sampled>>,
}

impl Reservoir {
    fn new(k: usize) -> Self {
        Reservoir { k, rng: Rng(0x9E37_79B9_7F4A_7C15), heap: BinaryHeap::new() }
    }
    fn offer(&mut self, path: &Path, size: u64) {
        if self.k == 0 {
            return;
        }
        let key = self.rng.next_unit().ln() / size.max(1) as f64;
        if self.heap.len() < self.k {
            self.heap.push(Reverse(Sampled { key, path: path.to_path_buf(), size }));
        } else if let Some(Reverse(min)) = self.heap.peek() {
            if key > min.key {
                self.heap.pop();
                self.heap.push(Reverse(Sampled { key, path: path.to_path_buf(), size }));
            }
        }
    }
    fn into_files(self) -> Vec<(PathBuf, u64)> {
        let mut v: Vec<_> = self.heap.into_iter().map(|Reverse(s)| (s.path, s.size)).collect();
        // Stable order for reproducible estimates.
        v.sort();
        v
    }
}

// ---------------------------------------------------------------------------------------------
// Walking
// ---------------------------------------------------------------------------------------------

/// Visit every candidate regular file below `dir`. Symlinks, reparse points and (Unix) other
/// filesystems are not entered. `visit` gets the path and metadata.
pub(crate) fn walk_files(
    dir: &Path,
    cancel: &CancelToken,
    visit: &mut dyn FnMut(&Path, &Metadata),
) -> Result<()> {
    let root_md = std::fs::metadata(dir).map_err(|e| crate::util::map_io(e, dir))?;
    if !root_md.is_dir() {
        return Err(SysError::Other(format!("{} is not a directory", dir.display())));
    }
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0u32;
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for entry in rd.flatten() {
            seen += 1;
            if seen % 256 == 0 && cancel.is_cancelled() {
                return Err(SysError::Cancelled);
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let Ok(md) = entry.metadata() else { continue };
            if ft.is_dir() {
                if imp::dir_is_boundary(&md, &root_md) {
                    continue;
                }
                stack.push(entry.path());
            } else if ft.is_file() {
                visit(&entry.path(), &md);
            }
        }
    }
    if cancel.is_cancelled() {
        return Err(SysError::Cancelled);
    }
    Ok(())
}

/// A file `advise` and `apply` consider at all.
fn is_candidate(path: &Path, md: &Metadata, min_size: u64, filter_ext: bool) -> bool {
    md.is_file()
        && md.len() >= min_size.max(1)
        && !(filter_ext && is_incompressible_ext(path))
        && imp::ineligible_reason(path, md).is_none()
}

/// Read up to three 256 KiB slices (or the whole file when small).
fn read_sample(path: &Path, size: u64) -> std::io::Result<Vec<Vec<u8>>> {
    let mut f = std::fs::File::open(path)?;
    let mut slices = Vec::new();
    if size <= WHOLE_FILE_MAX {
        let mut buf = Vec::with_capacity(size as usize);
        f.by_ref().take(size).read_to_end(&mut buf)?;
        slices.push(buf);
    } else {
        for at in [0, (size / 2).saturating_sub(SLICE / 2), size - SLICE] {
            f.seek(SeekFrom::Start(at))?;
            let mut buf = vec![0u8; SLICE as usize];
            f.read_exact(&mut buf)?;
            slices.push(buf);
        }
    }
    Ok(slices)
}

fn deflate_ratio(slices: &[Vec<u8>], cancel: &CancelToken) -> Option<(f64, u64)> {
    let mut original = 0u64;
    let mut compressed = 0u64;
    for s in slices {
        if cancel.is_cancelled() || s.is_empty() {
            return None;
        }
        original += s.len() as u64;
        compressed += miniz_oxide::deflate::compress_to_vec(s, 6).len() as u64;
    }
    if original == 0 { None } else { Some((compressed as f64 / original as f64, original)) }
}

/// Estimate the saving for `dir`. Read-only.
pub fn advise(
    dir: &Path,
    options: &AdviseOptions,
    cancel: &CancelToken,
) -> Result<CompressionAdvice> {
    let dir = crate::util::absolute(dir)?;
    let support = imp::detect(&dir)?;
    let mut advice = CompressionAdvice {
        method: support.method,
        supported: support.supported,
        apply_supported: support.apply_supported,
        note: support.note.clone(),
        sampled_files: 0,
        sampled_bytes: 0,
        ratio: 1.0,
        estimated_saved_bytes: 0,
        already_compressed: false,
    };
    let Some(method) = support.method.filter(|_| support.supported) else {
        return Ok(advice);
    };

    let mut reservoir = Reservoir::new(options.max_sample_files);
    let mut eligible_bytes = 0u64;
    let mut eligible_files = 0u64;
    walk_files(&dir, cancel, &mut |path, md| {
        if is_candidate(path, md, options.min_file_size, true) {
            eligible_bytes += md.len();
            eligible_files += 1;
            reservoir.offer(path, md.len());
        }
    })?;
    if eligible_files == 0 {
        advice.note = join_note(&support.note, "no files large and compressible enough to be worth it");
        return Ok(advice);
    }

    let mut fractions: Vec<f64> = Vec::new();
    let mut ratios_weighted = (0.0f64, 0u64);
    let mut compressed_on_disk = 0u64;
    let mut read_bytes = 0u64;
    for (path, size) in reservoir.into_files() {
        if cancel.is_cancelled() {
            return Err(SysError::Cancelled);
        }
        if read_bytes >= options.max_sample_bytes {
            break;
        }
        let Ok(slices) = read_sample(&path, size) else { continue };
        let Some((deflate, read)) = deflate_ratio(&slices, cancel) else {
            if cancel.is_cancelled() {
                return Err(SysError::Cancelled);
            }
            continue;
        };
        read_bytes += read;
        let ratio = method_ratio(method, deflate);
        fractions.push(saving_fraction(size, ratio));
        ratios_weighted.0 += ratio * size as f64;
        ratios_weighted.1 += size;
        if let Ok(md) = std::fs::metadata(&path) {
            if let Some(on_disk) = imp::on_disk_size(&path, &md) {
                if (on_disk as f64) < 0.8 * size as f64 {
                    compressed_on_disk += 1;
                }
            }
        }
    }
    advice.sampled_files = fractions.len() as u64;
    advice.sampled_bytes = read_bytes;
    if fractions.is_empty() {
        advice.note = join_note(&support.note, "no readable files to sample");
        return Ok(advice);
    }
    let mean_fraction = fractions.iter().sum::<f64>() / fractions.len() as f64;
    advice.ratio = (ratios_weighted.0 / ratios_weighted.1.max(1) as f64) as f32;
    advice.already_compressed = compressed_on_disk * 2 >= fractions.len() as u64;
    advice.estimated_saved_bytes =
        if advice.already_compressed { 0 } else { (eligible_bytes as f64 * mean_fraction) as u64 };
    if advice.already_compressed {
        advice.note = join_note(&support.note, "this folder already looks compressed");
    }
    Ok(advice)
}

fn join_note(a: &str, b: &str) -> String {
    if a.is_empty() { b.to_string() } else { format!("{a} {b}") }
}

// ---------------------------------------------------------------------------------------------
// apply / remove
// ---------------------------------------------------------------------------------------------

/// Files `apply` works on: candidates of any size above one cluster.
fn collect_for_apply(dir: &Path, cancel: &CancelToken) -> Result<Vec<(PathBuf, u64)>> {
    let mut v = Vec::new();
    walk_files(dir, cancel, &mut |p, md| {
        if is_candidate(p, md, 16 << 10, true) {
            v.push((p.to_path_buf(), md.len()));
        }
    })?;
    v.sort();
    Ok(v)
}

/// Every regular file `remove` should look at (any size, any extension).
fn collect_for_remove(dir: &Path, cancel: &CancelToken) -> Result<Vec<(PathBuf, u64)>> {
    let mut v = Vec::new();
    walk_files(dir, cancel, &mut |p, md| {
        if is_candidate(p, md, 1, false) {
            v.push((p.to_path_buf(), md.len()));
        }
    })?;
    v.sort();
    Ok(v)
}

fn check_method_matches(dir: &Path, method: CompressionMethod) -> Result<()> {
    let support = imp::detect(dir)?;
    let same_family = matches!(
        (support.method, method),
        (Some(CompressionMethod::NtfsLzx | CompressionMethod::NtfsXpress8k), CompressionMethod::NtfsLzx | CompressionMethod::NtfsXpress8k)
            | (Some(CompressionMethod::ApfsDecmpfs), CompressionMethod::ApfsDecmpfs)
            | (Some(CompressionMethod::BtrfsZstd), CompressionMethod::BtrfsZstd)
    );
    if !support.supported || !same_family {
        return Err(SysError::Unsupported(format!(
            "{method:?} does not apply to {}: {}",
            dir.display(),
            support.note
        )));
    }
    if !support.apply_supported {
        return Err(SysError::Unsupported(support.note));
    }
    Ok(())
}

/// Compress every eligible file under `dir`. `progress` is called with the running file count.
pub fn apply(
    dir: &Path,
    method: CompressionMethod,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<CompressionOutcome> {
    let dir = crate::util::absolute(dir)?;
    check_method_matches(&dir, method)?;
    let files = collect_for_apply(&dir, cancel)?;
    imp::apply(&dir, &files, method, cancel, progress)
}

/// Undo `apply` (decompress) for the action-log undo.
pub fn remove(
    dir: &Path,
    method: CompressionMethod,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<CompressionOutcome> {
    let dir = crate::util::absolute(dir)?;
    check_method_matches(&dir, method)?;
    let files = collect_for_remove(&dir, cancel)?;
    imp::remove(&dir, &files, method, cancel, progress)
}

/// Split `files` into batches whose command line stays under `max_chars` and `max_files`.
/// `fixed_chars` is the length of everything but the file arguments. Pure.
pub(crate) fn batches<'a>(
    files: &'a [(PathBuf, u64)],
    fixed_chars: usize,
    max_chars: usize,
    max_files: usize,
) -> Vec<&'a [(PathBuf, u64)]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = fixed_chars;
    for (i, (p, _)) in files.iter().enumerate() {
        let n = p.as_os_str().len() + 3; // quotes and a space
        if i > start && (chars + n > max_chars || i - start >= max_files) {
            out.push(&files[start..i]);
            start = i;
            chars = fixed_chars;
        }
        chars += n;
    }
    if start < files.len() {
        out.push(&files[start..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// Text-like, very compressible.
    pub(crate) fn text_bytes(n: usize) -> Vec<u8> {
        let line = b"the quick brown fox jumps over the lazy dog 0123456789 dirscape\n";
        line.iter().copied().cycle().take(n).collect()
    }

    /// Incompressible pseudo random bytes.
    pub(crate) fn noise_bytes(n: usize, mut seed: u64) -> Vec<u8> {
        (0..n)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn extension_filter() {
        assert!(is_incompressible_ext(Path::new("a/b/photo.JPG")));
        assert!(is_incompressible_ext(Path::new("x.zip")));
        assert!(!is_incompressible_ext(Path::new("main.rs")));
        assert!(!is_incompressible_ext(Path::new("noext")));
    }

    #[test]
    fn savings_respect_cluster_rounding() {
        // 1 KiB file can never shrink by a cluster.
        assert_eq!(saving_fraction(1024, 0.1), 0.0);
        // 100 KiB at 25%: 100K -> 25K, rounded up to 28K of whole clusters, saves 72K.
        let f = saving_fraction(100 * 1024, 0.25);
        assert!((f - 0.72).abs() < 0.001, "{f}");
        // Data that barely compresses saves no whole cluster.
        assert_eq!(saving_fraction(1 << 20, 0.999), 0.0);
        assert_eq!(saving_fraction(0, 0.1), 0.0);
        // Ratios stay in bounds.
        assert!(method_ratio(CompressionMethod::NtfsLzx, 5.0) <= 1.0);
        assert!(method_ratio(CompressionMethod::NtfsLzx, 0.0) >= 0.02);
    }

    #[test]
    fn reservoir_prefers_big_files_and_is_deterministic() {
        let run = || {
            let mut r = Reservoir::new(5);
            for i in 0..1000u64 {
                r.offer(Path::new(&format!("small{i}")), 100);
            }
            for i in 0..10u64 {
                r.offer(Path::new(&format!("big{i}")), 1_000_000_000);
            }
            r.into_files()
        };
        let a = run();
        assert_eq!(a, run());
        assert_eq!(a.len(), 5);
        let bigs = a.iter().filter(|(p, _)| p.to_string_lossy().starts_with("big")).count();
        assert!(bigs >= 4, "{a:?}");
        assert_eq!(Reservoir::new(0).into_files().len(), 0);
    }

    #[test]
    fn batching_respects_limits() {
        let files: Vec<(PathBuf, u64)> =
            (0..10).map(|i| (PathBuf::from(format!("/d/file{i:02}.bin")), 1)).collect();
        let b = batches(&files, 0, usize::MAX, 4);
        assert_eq!(b.iter().map(|x| x.len()).collect::<Vec<_>>(), vec![4, 4, 2]);
        let b = batches(&files, 0, 40, 100);
        assert!(b.iter().all(|x| !x.is_empty()));
        assert_eq!(b.iter().map(|x| x.len()).sum::<usize>(), 10);
        // A single over-long path still gets its own batch.
        let long = vec![(PathBuf::from("x".repeat(500)), 1)];
        assert_eq!(batches(&long, 10, 100, 10).len(), 1);
        assert!(batches(&[], 0, 10, 10).is_empty());
    }

    #[test]
    fn walk_skips_links_and_reports_files() {
        let d = tmp();
        std::fs::create_dir_all(d.path().join("a/b")).unwrap();
        std::fs::write(d.path().join("a/b/f1"), b"1").unwrap();
        std::fs::write(d.path().join("f2"), b"2").unwrap();
        let outside = tmp();
        std::fs::write(outside.path().join("never"), b"x").unwrap();
        // A link out of the tree must not be followed.
        let _ = crate::link::create_dir_link(&d.path().join("lnk"), outside.path());
        let mut seen = Vec::new();
        walk_files(d.path(), &CancelToken::new(), &mut |p, _| {
            seen.push(p.file_name().unwrap().to_string_lossy().into_owned())
        })
        .unwrap();
        seen.sort();
        assert_eq!(seen, vec!["f1", "f2"]);
        let c = CancelToken::new();
        c.cancel();
        let r = walk_files(d.path(), &c, &mut |_, _| {});
        assert!(matches!(r, Err(SysError::Cancelled)) || r.is_ok());
        assert!(matches!(
            walk_files(&d.path().join("missing"), &CancelToken::new(), &mut |_, _| {}),
            Err(SysError::NotFound(_))
        ));
    }

    #[test]
    fn deflate_proxy_separates_text_from_noise() {
        let c = CancelToken::new();
        let (t, _) = deflate_ratio(&[text_bytes(200_000)], &c).unwrap();
        let (n, _) = deflate_ratio(&[noise_bytes(200_000, 7)], &c).unwrap();
        assert!(t < 0.1, "{t}");
        assert!(n > 0.95, "{n}");
    }

    #[test]
    fn read_sample_slices_big_files() {
        let d = tmp();
        let big = d.path().join("big");
        std::fs::write(&big, vec![7u8; 3 << 20]).unwrap();
        let s = read_sample(&big, 3 << 20).unwrap();
        assert_eq!(s.len(), 3);
        assert!(s.iter().all(|x| x.len() == SLICE as usize));
        let small = d.path().join("small");
        std::fs::write(&small, vec![1u8; 1000]).unwrap();
        let s = read_sample(&small, 1000).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].len(), 1000);
    }

    #[test]
    fn advise_on_a_plain_folder_never_modifies_it() {
        let d = tmp();
        std::fs::write(d.path().join("log.txt"), text_bytes(300_000)).unwrap();
        std::fs::write(d.path().join("blob.bin"), noise_bytes(300_000, 3)).unwrap();
        std::fs::write(d.path().join("tiny.txt"), b"hi").unwrap();
        let before: Vec<_> = ["log.txt", "blob.bin", "tiny.txt"]
            .iter()
            .map(|n| std::fs::read(d.path().join(n)).unwrap())
            .collect();
        let a = advise(d.path(), &AdviseOptions::default(), &CancelToken::new()).unwrap();
        // Whatever the filesystem, the answer is well-formed and nothing was touched.
        assert!(!a.note.is_empty() || a.supported);
        if a.supported {
            assert_eq!(a.sampled_files, 2);
            assert!(a.ratio < 1.0);
            assert!(a.estimated_saved_bytes > 200_000, "{a:?}");
            assert!(a.estimated_saved_bytes < 300_000 + 300_000, "{a:?}");
        } else {
            assert_eq!(a.sampled_files, 0);
            assert_eq!(a.estimated_saved_bytes, 0);
        }
        let after: Vec<_> = ["log.txt", "blob.bin", "tiny.txt"]
            .iter()
            .map(|n| std::fs::read(d.path().join(n)).unwrap())
            .collect();
        assert_eq!(before, after);
    }

    #[test]
    fn advise_cancel_and_errors() {
        let d = tmp();
        std::fs::write(d.path().join("a.txt"), text_bytes(100_000)).unwrap();
        let c = CancelToken::new();
        c.cancel();
        let r = advise(d.path(), &AdviseOptions::default(), &c);
        assert!(matches!(r, Err(SysError::Cancelled)) || matches!(r, Ok(ref a) if !a.supported));
        assert!(advise(&d.path().join("nope"), &AdviseOptions::default(), &CancelToken::new()).is_err());
    }

    #[test]
    fn wrong_method_for_this_os_is_unsupported() {
        let d = tmp();
        let wrong = if cfg!(windows) { CompressionMethod::BtrfsZstd } else { CompressionMethod::NtfsLzx };
        let r = apply(d.path(), wrong, &CancelToken::new(), &mut |_| {});
        assert!(matches!(r, Err(SysError::Unsupported(_))), "{r:?}");
        let r = remove(d.path(), wrong, &CancelToken::new(), &mut |_| {});
        assert!(matches!(r, Err(SysError::Unsupported(_))), "{r:?}");
    }
}
