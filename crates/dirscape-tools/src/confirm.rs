//! Confirmation tokens for two-step actions (preview, then act).
//!
//! A token is 128 random bits from the operating system's generator, shown as 32 hex digits. It is
//! single use (redeeming it removes it, even when the action it is presented for turns out to
//! differ), expires after five minutes, and is bound to a hash of the exact action the caller
//! was shown. Presenting it with anything else, or after the thing it describes changed, fails
//! and the caller has to preview again.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long a token stays valid.
pub const TOKEN_TTL: Duration = Duration::from_secs(300);
/// Most previews that may wait for a confirmation at once; the oldest is dropped past this.
pub const MAX_PENDING: usize = 32;

/// Hash of everything that defines an action and its previewed effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionHash([u8; 32]);

/// Builds an [`ActionHash`] from length-prefixed fields so no two field lists collide.
pub struct ActionHasher(blake3::Hasher);

impl ActionHasher {
    /// `kind` names the action ("trash", "relocate"); a token for one kind never works for another.
    pub fn new(kind: &str) -> ActionHasher {
        let mut h = ActionHasher(blake3::Hasher::new());
        h.str(kind);
        h
    }
    pub fn str(&mut self, s: &str) -> &mut Self {
        self.0.update(&(s.len() as u64).to_le_bytes());
        self.0.update(s.as_bytes());
        self
    }
    pub fn num(&mut self, n: u64) -> &mut Self {
        self.0.update(&n.to_le_bytes());
        self
    }
    pub fn flag(&mut self, b: bool) -> &mut Self {
        self.0.update(&[b as u8]);
        self
    }
    pub fn finish(&self) -> ActionHash {
        ActionHash(*self.0.finalize().as_bytes())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfirmError {
    /// No such token (never issued, already used, or evicted).
    Unknown,
    Expired,
    /// The action or what it would affect is no longer what was previewed.
    Changed,
    /// The system's random generator failed; no token was issued.
    NoRandomness(String),
}

impl std::fmt::Display for ConfirmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfirmError::Unknown => write!(f, "unknown or already used confirmation token; run the preview again"),
            ConfirmError::Expired => write!(f, "that confirmation token expired; run the preview again"),
            ConfirmError::Changed => write!(
                f,
                "the action differs from the one that was previewed (other arguments, or the files changed); run the preview again"
            ),
            ConfirmError::NoRandomness(e) => write!(f, "cannot create a secure confirmation token: {e}"),
        }
    }
}

struct Entry<T> {
    expires: Instant,
    hash: ActionHash,
    payload: T,
}

/// Outstanding previews waiting to be confirmed.
pub struct Confirmations<T> {
    pending: HashMap<String, Entry<T>>,
    ttl: Duration,
}

impl<T> Default for Confirmations<T> {
    fn default() -> Self {
        Self::new()
    }
}

fn new_token() -> Result<String, ConfirmError> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| ConfirmError::NoRandomness(e.to_string()))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

impl<T> Confirmations<T> {
    pub fn new() -> Self {
        Self::with_ttl(TOKEN_TTL)
    }

    pub fn with_ttl(ttl: Duration) -> Self {
        Confirmations { pending: HashMap::new(), ttl }
    }

    /// Remember `payload` under a fresh token tied to `hash`.
    pub fn issue(&mut self, hash: ActionHash, payload: T) -> Result<String, ConfirmError> {
        let now = Instant::now();
        self.pending.retain(|_, e| e.expires > now);
        while self.pending.len() >= MAX_PENDING {
            let oldest = self.pending.iter().min_by_key(|(_, e)| e.expires).map(|(k, _)| k.clone());
            match oldest {
                Some(k) => self.pending.remove(&k),
                None => break,
            };
        }
        let token = new_token()?;
        self.pending.insert(token.clone(), Entry { expires: now + self.ttl, hash, payload });
        Ok(token)
    }

    /// Consume `token`. It works once: the entry is removed whatever the outcome, so a wrong
    /// guess or a changed action costs the token. Returns the payload only if `hash` is the
    /// hash the token was issued for.
    pub fn redeem(&mut self, token: &str, hash: &ActionHash) -> Result<T, ConfirmError> {
        let e = self.pending.remove(token.trim()).ok_or(ConfirmError::Unknown)?;
        if e.expires <= Instant::now() {
            return Err(ConfirmError::Expired);
        }
        if e.hash != *hash {
            return Err(ConfirmError::Changed);
        }
        Ok(e.payload)
    }

    /// Like [`redeem`](Self::redeem) but `hash` is computed only after the token is known to be
    /// live and consumed (so an unknown token does not trigger the work of re-measuring the
    /// action). `now_hash` returns `Err` text when the action can no longer be evaluated.
    pub fn redeem_with(
        &mut self,
        token: &str,
        now_hash: impl FnOnce(&T) -> Result<ActionHash, String>,
    ) -> Result<T, String> {
        let e = self.pending.remove(token.trim()).ok_or_else(|| ConfirmError::Unknown.to_string())?;
        if e.expires <= Instant::now() {
            return Err(ConfirmError::Expired.to_string());
        }
        let now = now_hash(&e.payload)?;
        if e.hash != now {
            return Err(ConfirmError::Changed.to_string());
        }
        Ok(e.payload)
    }

    #[cfg(test)]
    fn expire_all(&mut self) {
        for e in self.pending.values_mut() {
            e.expires = Instant::now();
        }
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn h(kind: &str, a: &str) -> ActionHash {
        ActionHasher::new(kind).str(a).finish()
    }

    #[test]
    fn tokens_are_128_random_bits_not_a_counter() {
        let mut c = Confirmations::<u32>::new();
        let mut seen = HashSet::new();
        for i in 0..20 {
            let t = c.issue(h("trash", "a"), i).unwrap();
            assert_eq!(t.len(), 32, "{t}");
            assert!(t.bytes().all(|b| b.is_ascii_hexdigit()), "{t}");
            assert!(seen.insert(t.clone()), "repeated token {t}");
            assert!(!t.starts_with("confirm-"), "{t}");
        }
        // Not sequential: the numeric value of consecutive tokens is not consecutive.
        let a = u128::from_str_radix(&c.issue(h("k", "x"), 0).unwrap(), 16).unwrap();
        let b = u128::from_str_radix(&c.issue(h("k", "x"), 0).unwrap(), 16).unwrap();
        assert!(a.abs_diff(b) > 1 << 64, "consecutive tokens are suspiciously close");
    }

    #[test]
    fn a_token_works_once() {
        let mut c = Confirmations::new();
        let t = c.issue(h("trash", "a"), "payload").unwrap();
        assert_eq!(c.redeem(&t, &h("trash", "a")), Ok("payload"));
        assert_eq!(c.redeem(&t, &h("trash", "a")), Err(ConfirmError::Unknown));
        assert_eq!(c.redeem("0123456789abcdef0123456789abcdef", &h("trash", "a")), Err(ConfirmError::Unknown));
    }

    #[test]
    fn a_token_expires_after_five_minutes() {
        assert_eq!(TOKEN_TTL, Duration::from_secs(300));
        let mut c = Confirmations::new();
        let t = c.issue(h("trash", "a"), 1).unwrap();
        c.expire_all();
        assert_eq!(c.redeem(&t, &h("trash", "a")), Err(ConfirmError::Expired));
        assert!(c.is_empty(), "an expired token is gone");
    }

    #[test]
    fn a_token_only_confirms_the_action_it_was_issued_for_and_is_spent_by_a_wrong_try() {
        let mut c = Confirmations::new();
        let t = c.issue(h("trash", "a"), 1).unwrap();
        assert_eq!(c.redeem(&t, &h("trash", "b")), Err(ConfirmError::Changed), "other arguments");
        assert_eq!(c.redeem(&t, &h("trash", "a")), Err(ConfirmError::Unknown), "the wrong try spent it");
        let t = c.issue(h("trash", "a"), 1).unwrap();
        assert_eq!(c.redeem(&t, &h("relocate", "a")), Err(ConfirmError::Changed), "other kind of action");
    }

    #[test]
    fn redeem_with_measures_only_a_live_token_and_binds_to_the_fresh_measurement() {
        let mut c = Confirmations::new();
        let t = c.issue(ActionHasher::new("trash").str("a").num(10).finish(), ()).unwrap();
        // The files grew since the preview: refused.
        let err = c.redeem_with(&t, |_| Ok(ActionHasher::new("trash").str("a").num(11).finish())).unwrap_err();
        assert!(err.contains("differs"), "{err}");
        let t = c.issue(ActionHasher::new("trash").str("a").num(10).finish(), ()).unwrap();
        assert!(c.redeem_with(&t, |_| Ok(ActionHasher::new("trash").str("a").num(10).finish())).is_ok());
        let mut called = false;
        let err = c
            .redeem_with("ffffffffffffffffffffffffffffffff", |_| {
                called = true;
                Ok(h("x", "y"))
            })
            .unwrap_err();
        assert!(err.contains("unknown") && !called);
    }

    #[test]
    fn field_boundaries_do_not_collide() {
        let a = ActionHasher::new("k").str("ab").str("c").finish();
        let b = ActionHasher::new("k").str("a").str("bc").finish();
        assert_ne!(a, b);
    }

    #[test]
    fn the_number_of_waiting_previews_is_capped() {
        let mut c = Confirmations::new();
        let first = c.issue(h("k", "0"), 0).unwrap();
        for i in 1..=(MAX_PENDING + 5) {
            c.issue(h("k", &i.to_string()), i).unwrap();
        }
        assert!(c.len() <= MAX_PENDING);
        assert_eq!(c.redeem(&first, &h("k", "0")), Err(ConfirmError::Unknown), "the oldest was dropped");
    }
}
