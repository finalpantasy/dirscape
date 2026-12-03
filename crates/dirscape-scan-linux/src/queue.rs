//! Bounded hand-off queue between a kernel reader (a thread draining an inotify/fanotify fd, or
//! the FSEvents dispatch-queue callback) and `ChangeFeed::next_batch`. Pure std; the macOS
//! crate includes this file with `#[path]`.
//!
//! Draining the kernel promptly into user space keeps the kernel queue from overflowing during
//! bursts while the service is busy applying a previous batch. If user space falls too far
//! behind as well (`cap` items), further items are dropped and the overflow flag is raised so
//! the feed reports `RescanNeeded(Overflow)`.

use dirscape_core::CancelToken;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub(crate) struct Drained<T> {
    pub items: Vec<T>,
    pub overflowed: bool,
    /// Fatal reader error (the feed is dead after this).
    pub error: Option<String>,
}

struct Inner<T> {
    items: VecDeque<T>,
    overflowed: bool,
    error: Option<String>,
}

pub(crate) struct EventQueue<T> {
    inner: Mutex<Inner<T>>,
    cv: Condvar,
    cap: usize,
}

impl<T> EventQueue<T> {
    pub(crate) fn new(cap: usize) -> Self {
        EventQueue {
            inner: Mutex::new(Inner { items: VecDeque::new(), overflowed: false, error: None }),
            cv: Condvar::new(),
            cap,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner<T>> {
        // A poisoned lock only means another thread panicked mid-push; the data is still a
        // valid queue.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Append items. `same` returns true when an item is a redundant repeat of the item queued
    /// just before it (consecutive identical modifications); such repeats are dropped.
    pub(crate) fn push_all(
        &self,
        items: impl IntoIterator<Item = T>,
        same: impl Fn(&T, &T) -> bool,
    ) {
        let mut g = self.lock();
        let mut any = false;
        for it in items {
            if g.items.back().is_some_and(|b| same(b, &it)) {
                continue;
            }
            if g.items.len() >= self.cap {
                g.overflowed = true;
                continue;
            }
            g.items.push_back(it);
            any = true;
        }
        drop(g);
        if any {
            self.cv.notify_all();
        }
    }

    /// Record that something was lost without being able to queue it (undecodable bytes).
    #[allow(dead_code)] // the macOS crate shares this file and does not call it
    pub(crate) fn mark_lost(&self) {
        self.lock().overflowed = true;
        self.cv.notify_all();
    }

    pub(crate) fn set_error(&self, msg: String) {
        self.lock().error.get_or_insert(msg);
        self.cv.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().items.len()
    }

    /// Wait up to `timeout` for anything, then take everything. Returns early (empty) when
    /// `cancel` fires.
    pub(crate) fn wait_drain(&self, timeout: Duration, cancel: &CancelToken) -> Drained<T> {
        let deadline = Instant::now() + timeout;
        let mut g = self.lock();
        loop {
            if !g.items.is_empty() || g.overflowed || g.error.is_some() || cancel.is_cancelled() {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let slice = (deadline - now).min(Duration::from_millis(50));
            g = self.cv.wait_timeout(g, slice).unwrap_or_else(|e| e.into_inner()).0;
        }
        Drained {
            items: g.items.drain(..).collect(),
            overflowed: std::mem::take(&mut g.overflowed),
            error: g.error.clone(),
        }
    }

    /// Take whatever arrives within `wait` (used to catch the second half of a rename).
    pub(crate) fn drain_more(&self, wait: Duration) -> Vec<T> {
        let deadline = Instant::now() + wait;
        let mut g = self.lock();
        while g.items.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            g = self.cv.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        g.items.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn coalesce_cap_and_wait() {
        let q = EventQueue::new(3);
        q.push_all([1, 1, 2, 2, 3, 4, 5], |a, b| a == b);
        assert_eq!(q.len(), 3);
        let d = q.wait_drain(Duration::from_millis(1), &CancelToken::new());
        assert_eq!(d.items, vec![1, 2, 3]);
        assert!(d.overflowed);
        let d = q.wait_drain(Duration::from_millis(1), &CancelToken::new());
        assert!(d.items.is_empty() && !d.overflowed && d.error.is_none());
    }

    #[test]
    fn wakes_on_push_and_cancel() {
        let q = Arc::new(EventQueue::new(10));
        let q2 = q.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            q2.push_all([7], |_, _| false);
        });
        let start = Instant::now();
        let d = q.wait_drain(Duration::from_secs(5), &CancelToken::new());
        assert_eq!(d.items, vec![7]);
        assert!(start.elapsed() < Duration::from_secs(4));
        t.join().unwrap();

        let c = CancelToken::new();
        c.cancel();
        let start = Instant::now();
        let d = q.wait_drain(Duration::from_secs(5), &c);
        assert!(d.items.is_empty());
        assert!(start.elapsed() < Duration::from_secs(1));
        q.set_error("boom".into());
        assert_eq!(
            q.wait_drain(Duration::from_secs(5), &CancelToken::new()).error.as_deref(),
            Some("boom")
        );
        assert!(q.drain_more(Duration::from_millis(1)).is_empty());
    }
}
