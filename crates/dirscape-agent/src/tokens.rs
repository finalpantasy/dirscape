//! Rough token counts for command output, used by `ds bench --agent`.
//!
//! No tokenizer is bundled, so this is an estimate with two cheap signals:
//!
//! * bytes: `ceil(bytes / 4)`, the usual rule of thumb for English and code
//! * words: each alphanumeric run costs `ceil(len / 5)`, each punctuation or non-ASCII character
//!   costs 1. Path-heavy output (many `/`, `.`, `_`) has more tokens than the byte rule says,
//!   so this catches it.
//!
//! The reported figure is the average of the two, rounded up. It is good enough to compare
//! `ds --agent` against shell output (ratios of 5x to 1000x), not to bill anyone.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Estimate {
    pub bytes: usize,
    pub byte_tokens: usize,
    pub word_tokens: usize,
    /// Average of `byte_tokens` and `word_tokens`, rounded up.
    pub tokens: usize,
}

/// `ceil(bytes / 4)`.
pub fn estimate_from_bytes(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

/// Word-based estimate (see module docs).
pub fn estimate_from_words(text: &str) -> usize {
    let mut tokens = 0;
    let mut run = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            run += 1;
            continue;
        }
        tokens += run.div_ceil(5);
        run = 0;
        if !ch.is_whitespace() {
            tokens += 1;
        }
    }
    tokens + run.div_ceil(5)
}

pub fn estimate(text: &str) -> Estimate {
    let bytes = text.len();
    let byte_tokens = estimate_from_bytes(bytes);
    let word_tokens = estimate_from_words(text);
    Estimate { bytes, byte_tokens, word_tokens, tokens: (byte_tokens + word_tokens).div_ceil(2) }
}

/// Estimate for output that may not be UTF-8 (lossy decode first).
pub fn estimate_bytes(raw: &[u8]) -> Estimate {
    let mut e = estimate(&String::from_utf8_lossy(raw));
    e.bytes = raw.len();
    e.byte_tokens = estimate_from_bytes(raw.len());
    e.tokens = (e.byte_tokens + e.word_tokens).div_ceil(2);
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_rule() {
        assert_eq!(estimate_from_bytes(0), 0);
        assert_eq!(estimate_from_bytes(1), 1);
        assert_eq!(estimate_from_bytes(4), 1);
        assert_eq!(estimate_from_bytes(5), 2);
        assert_eq!(estimate_from_bytes(4000), 1000);
    }

    #[test]
    fn words_rule() {
        assert_eq!(estimate_from_words(""), 0);
        assert_eq!(estimate_from_words("hello world"), 2);
        assert_eq!(estimate_from_words("internationalization"), 4);
        assert_eq!(estimate_from_words("src/main.rs\n"), 5);
        assert_eq!(estimate_from_words("a\tb\tc"), 3);
        assert_eq!(estimate_from_words("  \n\t "), 0);
    }

    #[test]
    fn combined() {
        let e = estimate("hello world");
        assert_eq!((e.bytes, e.byte_tokens, e.word_tokens, e.tokens), (11, 3, 2, 3));
        let e = estimate("src/main.rs\n");
        assert_eq!((e.bytes, e.byte_tokens, e.word_tokens, e.tokens), (12, 3, 5, 4));
        assert_eq!(estimate("").tokens, 0);
    }

    #[test]
    fn non_utf8_counts_raw_bytes() {
        let e = estimate_bytes(&[0xff, 0xfe, b'a', b'b']);
        assert_eq!(e.bytes, 4);
        assert_eq!(e.byte_tokens, 1);
    }

    #[test]
    fn long_path_listing_costs_more_by_words() {
        let line = r"C:\Users\x\AppData\Local\Temp\a_b_c.tmp";
        let e = estimate(line);
        assert!(e.word_tokens > e.byte_tokens);
    }
}
