//! ASCII case-insensitive matching of stored name bytes against already-folded patterns.
//!
//! The index keeps one copy of each name. A name's fold (`util::fold_name`) equals its ASCII
//! lowercase unless the index marks the name `F_SPECIAL` and stores the fold beside it, so every
//! case-insensitive comparison runs on the "fold source" bytes (the name, or the stored fold) with
//! ASCII letters lowered on the fly. Patterns passed here are folds, so their ASCII letters are
//! already lowercase; non-ASCII bytes compare exactly.

use memchr::arch::all::packedpair::{HeuristicFrequencyRank, Pair};
use memchr::memmem;
use std::cmp::Ordering;

/// `a` lowered equals `pat` (a fold).
#[inline]
pub(crate) fn eq(a: &[u8], pat: &[u8]) -> bool {
    a.len() == pat.len() && a.eq_ignore_ascii_case(pat)
}

#[inline]
pub(crate) fn starts_with(a: &[u8], pat: &[u8]) -> bool {
    a.len() >= pat.len() && a[..pat.len()].eq_ignore_ascii_case(pat)
}

#[inline]
pub(crate) fn ends_with(a: &[u8], pat: &[u8]) -> bool {
    a.len() >= pat.len() && a[a.len() - pat.len()..].eq_ignore_ascii_case(pat)
}

/// Order of the lowered forms of `a` and `b`.
#[inline]
pub(crate) fn cmp(a: &[u8], b: &[u8]) -> Ordering {
    a.iter().map(u8::to_ascii_lowercase).cmp(b.iter().map(u8::to_ascii_lowercase))
}

/// Append `a` lowered.
#[inline]
pub(crate) fn push_lower(out: &mut Vec<u8>, a: &[u8]) {
    let n = out.len();
    out.extend_from_slice(a);
    out[n..].make_ascii_lowercase();
}

/// Rough byte frequency in file names, case-insensitive (higher = more common), for picking the
/// two rarest needle bytes. The NUL record separator is the most common byte of the blob.
struct NameRank;

impl HeuristicFrequencyRank for NameRank {
    fn rank(&self, b: u8) -> u8 {
        match b.to_ascii_lowercase() {
            0 => 255,
            b'e' => 245,
            b'.' => 240,
            b'a' => 235,
            b's' => 232,
            b't' => 230,
            b'i' | b'o' => 228,
            b'0' | b'1' | b'2' => 225,
            b'r' | b'n' => 225,
            b'3'..=b'9' => 212,
            b'l' => 215,
            b'c' | b'd' => 210,
            b'p' | b'm' => 205,
            b'_' | b' ' | b'u' => 200,
            b'g' | b'-' => 195,
            b'h' | b'f' => 190,
            b'b' => 185,
            b'y' => 170,
            b'w' => 165,
            b'v' | b'k' => 160,
            b'x' => 150,
            0xC3 => 130,
            b'j' => 120,
            b'z' => 110,
            b'q' => 100,
            0x80..=0xFF => 80,
            _ => 100,
        }
    }
}

/// Two needle bytes checked per haystack position before the full comparison. A haystack byte
/// `h` matches needle byte `b` when `h | m == b` (`m` = 0x20 for letters, else 0).
#[derive(Clone, Copy, Debug)]
struct PairSpec {
    i1: usize,
    i2: usize,
    b1: u8,
    b2: u8,
    m1: u8,
    m2: u8,
}

#[derive(Clone, Debug)]
enum Imp {
    /// No ASCII letters: plain byte search.
    Exact(memmem::Finder<'static>),
    /// One letter: its two cases.
    One(u8, u8),
    Pair(PairSpec),
}

/// Substring search for a folded needle in un-lowered bytes (ASCII case ignored).
#[derive(Clone, Debug)]
pub(crate) struct CiFinder {
    needle: Box<[u8]>,
    /// `0x20` where the needle byte is a letter: `(h | mask) == needle` ignores ASCII case.
    mask: Box<[u8]>,
    imp: Imp,
}

fn case_mask(b: u8) -> u8 {
    if b.is_ascii_lowercase() { 0x20 } else { 0 }
}

impl CiFinder {
    pub(crate) fn new(needle: &[u8]) -> CiFinder {
        let needle: Box<[u8]> = needle.iter().map(u8::to_ascii_lowercase).collect();
        let imp = if !needle.iter().any(u8::is_ascii_lowercase) {
            Imp::Exact(memmem::Finder::new(&needle[..]).into_owned())
        } else if needle.len() == 1 {
            Imp::One(needle[0], needle[0].to_ascii_uppercase())
        } else {
            let p = Pair::with_ranker(&needle, NameRank).expect("needle has two bytes");
            let (i1, i2) = (usize::from(p.index1()), usize::from(p.index2()));
            let (b1, b2) = (needle[i1], needle[i2]);
            Imp::Pair(PairSpec { i1, i2, b1, b2, m1: case_mask(b1), m2: case_mask(b2) })
        };
        let mask = needle.iter().map(|&b| case_mask(b)).collect();
        CiFinder { needle, mask, imp }
    }

    /// Start of the first match in `hay`.
    #[inline]
    pub(crate) fn find(&self, hay: &[u8]) -> Option<usize> {
        let (n, mk) = (&self.needle[..], &self.mask[..]);
        match &self.imp {
            Imp::Exact(f) => f.find(hay),
            Imp::One(a, b) => memchr::memchr2(*a, *b, hay),
            Imp::Pair(p) => {
                if hay.len() < n.len() {
                    return None;
                }
                #[cfg(target_arch = "x86_64")]
                {
                    if hay.len() >= n.len() + 32 {
                        if std::is_x86_feature_detected!("avx2") {
                            // SAFETY: AVX2 support was just checked at run time.
                            return unsafe { x86::find_avx2(hay, n, mk, p) };
                        }
                        // SAFETY: SSE2 is part of the x86_64 baseline.
                        return unsafe { x86::find_sse2(hay, n, mk, p) };
                    }
                }
                find_scalar(hay, n, mk, p, 0)
            }
        }
    }
}

/// `h` equals the folded needle `n` ignoring ASCII case, given `n`'s letter mask `mk`
/// (8 bytes at a time).
#[inline]
fn eq_masked(h: &[u8], n: &[u8], mk: &[u8]) -> bool {
    let len = n.len();
    if h.len() != len || mk.len() != len {
        return false;
    }
    if len < 8 {
        if len >= 4 {
            // Two overlapping 4-byte words.
            let w = |s: &[u8], i: usize| u32::from_ne_bytes(s[i..i + 4].try_into().expect("4 bytes"));
            let j = len - 4;
            return w(h, 0) | w(mk, 0) == w(n, 0) && w(h, j) | w(mk, j) == w(n, j);
        }
        return (0..len).all(|k| h[k] | mk[k] == n[k]);
    }
    let word = |s: &[u8], i: usize| u64::from_ne_bytes(s[i..i + 8].try_into().expect("8 bytes"));
    let mut i = 0;
    while i + 8 <= len {
        if word(h, i) | word(mk, i) != word(n, i) {
            return false;
        }
        i += 8;
    }
    if len >= 8 && i < len {
        // Overlapping last word.
        let j = len - 8;
        return word(h, j) | word(mk, j) == word(n, j);
    }
    (i..len).all(|k| h[k] | mk[k] == n[k])
}

#[inline]
fn candidate(hay: &[u8], n: &[u8], mk: &[u8], p: &PairSpec, c: usize) -> bool {
    (hay[c + p.i1] | p.m1) == p.b1
        && (hay[c + p.i2] | p.m2) == p.b2
        && eq_masked(&hay[c..c + n.len()], n, mk)
}

/// Positions `from..=hay.len() - n.len()`, candidates found with `memchr2` on the rarer byte.
fn find_scalar(hay: &[u8], n: &[u8], mk: &[u8], p: &PairSpec, from: usize) -> Option<usize> {
    let last = hay.len().checked_sub(n.len())?;
    if from > last {
        return None;
    }
    let (lo, up) = (p.b1, if p.m1 != 0 { p.b1.to_ascii_uppercase() } else { p.b1 });
    // Byte `i1` of a match at `c` sits at `c + i1`, so search `[from + i1, last + i1]`.
    let mut at = from;
    while at <= last {
        let region = &hay[at + p.i1..=last + p.i1];
        let k = memchr::memchr2(lo, up, region)?;
        let c = at + k;
        if candidate(hay, n, mk, p, c) {
            return Some(c);
        }
        at = c + 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{PairSpec, eq_masked, find_scalar};
    use std::arch::x86_64::*;

    /// Precondition: `hay.len() >= n.len() + 16`.
    #[target_feature(enable = "sse2")]
    pub(super) unsafe fn find_sse2(hay: &[u8], n: &[u8], mk: &[u8], p: &PairSpec) -> Option<usize> {
        let last = hay.len() - n.len();
        let ptr = hay.as_ptr();
        let v1 = _mm_set1_epi8(p.b1 as i8);
        let v2 = _mm_set1_epi8(p.b2 as i8);
        let m1 = _mm_set1_epi8(p.m1 as i8);
        let m2 = _mm_set1_epi8(p.m2 as i8);
        let mut i = 0usize;
        // A block covers starts i..i+16; it is in bounds while i + 15 <= last (the loads end at
        // i + max(i1, i2) + 16 <= i + n.len() + 15 <= hay.len()).
        while i + 15 <= last {
            // SAFETY: see the bound above; unaligned loads.
            let (a, b) = unsafe {
                (
                    _mm_loadu_si128(ptr.add(i + p.i1).cast()),
                    _mm_loadu_si128(ptr.add(i + p.i2).cast()),
                )
            };
            let e1 = _mm_cmpeq_epi8(_mm_or_si128(a, m1), v1);
            let e2 = _mm_cmpeq_epi8(_mm_or_si128(b, m2), v2);
            let mut mask = _mm_movemask_epi8(_mm_and_si128(e1, e2)) as u32;
            while mask != 0 {
                let c = i + mask.trailing_zeros() as usize;
                if eq_masked(&hay[c..c + n.len()], n, mk) {
                    return Some(c);
                }
                mask &= mask - 1;
            }
            i += 16;
        }
        find_scalar(hay, n, mk, p, i)
    }

    /// Candidate starts `i..i + 32` as a bit mask. Caller keeps `i + 31 <= last`.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn block(ptr: *const u8, i: usize, p: &PairSpec, v: [__m256i; 4]) -> __m256i {
        // SAFETY: the caller's bound keeps both 32-byte loads inside the haystack (as in
        // `find_sse2`); unaligned loads.
        let (a, b) = unsafe {
            (
                _mm256_loadu_si256(ptr.add(i + p.i1).cast()),
                _mm256_loadu_si256(ptr.add(i + p.i2).cast()),
            )
        };
        let e1 = _mm256_cmpeq_epi8(_mm256_or_si256(a, v[2]), v[0]);
        let e2 = _mm256_cmpeq_epi8(_mm256_or_si256(b, v[3]), v[1]);
        _mm256_and_si256(e1, e2)
    }

    /// Precondition: `hay.len() >= n.len() + 32`.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn find_avx2(hay: &[u8], n: &[u8], mk: &[u8], p: &PairSpec) -> Option<usize> {
        let last = hay.len() - n.len();
        let ptr = hay.as_ptr();
        let v = [
            _mm256_set1_epi8(p.b1 as i8),
            _mm256_set1_epi8(p.b2 as i8),
            _mm256_set1_epi8(p.m1 as i8),
            _mm256_set1_epi8(p.m2 as i8),
        ];
        let check = |i: usize, mut mask: u32| {
            while mask != 0 {
                let c = i + mask.trailing_zeros() as usize;
                if eq_masked(&hay[c..c + n.len()], n, mk) {
                    return Some(c);
                }
                mask &= mask - 1;
            }
            None
        };
        let mut i = 0usize;
        // Two blocks per step, one branch when neither has a candidate.
        while i + 63 <= last {
            // SAFETY: i + 31 <= i + 63 <= last for both blocks.
            let (x, y) = unsafe { (block(ptr, i, p, v), block(ptr, i + 32, p, v)) };
            if _mm256_movemask_epi8(_mm256_or_si256(x, y)) != 0 {
                if let Some(c) = check(i, _mm256_movemask_epi8(x) as u32) {
                    return Some(c);
                }
                if let Some(c) = check(i + 32, _mm256_movemask_epi8(y) as u32) {
                    return Some(c);
                }
            }
            i += 64;
        }
        while i + 31 <= last {
            // SAFETY: i + 31 <= last.
            let x = unsafe { block(ptr, i, p, v) };
            if let Some(c) = check(i, _mm256_movemask_epi8(x) as u32) {
                return Some(c);
            }
            i += 32;
        }
        find_scalar(hay, n, mk, p, i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive(hay: &[u8], n: &[u8]) -> Option<usize> {
        let n: Vec<u8> = n.iter().map(u8::to_ascii_lowercase).collect();
        if n.is_empty() {
            return Some(0);
        }
        hay.windows(n.len()).position(|w| w.eq_ignore_ascii_case(&n))
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    #[test]
    fn matches_naive_search_on_random_haystacks() {
        let alphabet: &[u8] = b"aAbBkKsS.\0_1\xC3\x9C\xBC@`[{";
        let mut r = Rng(0x1234_5678);
        for round in 0..20_000 {
            let hl = r.below(if round % 10 == 0 { 300 } else { 70 }) as usize;
            let hay: Vec<u8> = (0..hl).map(|_| alphabet[r.below(alphabet.len() as u64) as usize]).collect();
            // Lengths 1..=20 cover the 1-3, 4-7 and 8+ byte comparison paths.
            let nl = 1 + r.below(if round % 2 == 0 { 6 } else { 20 }) as usize;
            let needle: Vec<u8> = if hl > nl && r.below(2) == 0 {
                let at = r.below((hl - nl) as u64) as usize;
                hay[at..at + nl].to_vec()
            } else {
                (0..nl).map(|_| alphabet[r.below(alphabet.len() as u64) as usize]).collect()
            };
            let f = CiFinder::new(&needle);
            for start in [0usize, 1, 3] {
                let h = hay.get(start..).unwrap_or(&[]);
                assert_eq!(f.find(h), naive(h, &needle), "hay {h:?} needle {needle:?}");
            }
        }
    }

    #[test]
    fn letters_fold_only_ascii() {
        // '@' (0x40) | 0x20 == '`' and '[' | 0x20 == '{': never confused with letters.
        let f = CiFinder::new(b"a");
        assert_eq!(f.find(b"@`[{A"), Some(4));
        let f = CiFinder::new(b"`x");
        assert_eq!(f.find(b"@X`X"), Some(2));
        let f = CiFinder::new("\u{fc}ber".as_bytes());
        assert_eq!(f.find("\u{dc}BER \u{fc}BER".as_bytes()), Some(6));
        assert!(eq(b"ReadMe", b"readme") && !eq(b"ReadMe", b"readm"));
        assert!(starts_with(b"ReadMe", b"rea") && ends_with(b"ReadMe", b"me"));
        assert_eq!(cmp(b"B", b"a"), Ordering::Greater);
    }
}
