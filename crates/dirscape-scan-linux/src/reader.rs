//! Background thread that drains a non-blocking inotify/fanotify descriptor into an
//! `EventQueue` as soon as the kernel has data.

use crate::kbuf::Decoded;
use crate::queue::EventQueue;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

pub(crate) struct FdReader {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FdReader {
    pub(crate) fn spawn<T: Send + 'static>(
        name: &str,
        fd: Arc<OwnedFd>,
        queue: Arc<EventQueue<T>>,
        bufsize: usize,
        decode: fn(&[u8]) -> Decoded<T>,
        same: fn(&T, &T) -> bool,
    ) -> std::io::Result<FdReader> {
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let handle = std::thread::Builder::new().name(name.to_string()).spawn(move || {
            let mut buf = vec![0u8; bufsize];
            let raw = fd.as_raw_fd();
            while !st.load(Ordering::Relaxed) {
                let mut pfd = libc::pollfd { fd: raw, events: libc::POLLIN, revents: 0 };
                // SAFETY: `pfd` is one valid pollfd; `fd` is kept open by the Arc we hold.
                let r = unsafe { libc::poll(&mut pfd, 1, 100) };
                if r < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    queue.set_error(format!("poll: {e}"));
                    return;
                }
                if r == 0 {
                    continue;
                }
                loop {
                    // SAFETY: reading into our own buffer of `buf.len()` bytes from an open fd.
                    let n = unsafe { libc::read(raw, buf.as_mut_ptr().cast(), buf.len()) };
                    if n > 0 {
                        ingest(&queue, &buf[..n as usize], decode, same);
                        continue;
                    }
                    if n == 0 {
                        break;
                    }
                    let e = std::io::Error::last_os_error();
                    match e.raw_os_error() {
                        Some(libc::EAGAIN) | Some(libc::EINTR) => break,
                        _ => {
                            queue.set_error(format!("read: {e}"));
                            return;
                        }
                    }
                }
            }
        })?;
        Ok(FdReader { stop, handle: Some(handle) })
    }
}

impl Drop for FdReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Decode one `read(2)` buffer into the queue. Bytes that could not be decoded raise the
/// queue's overflow flag, so the feed reports `RescanNeeded(Overflow)` instead of silently
/// dropping whatever those bytes described.
pub(crate) fn ingest<T>(
    queue: &EventQueue<T>,
    bytes: &[u8],
    decode: fn(&[u8]) -> Decoded<T>,
    same: fn(&T, &T) -> bool,
) {
    let d = decode(bytes);
    queue.push_all(d.items, same);
    if d.damaged {
        queue.mark_lost();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kbuf::{IN_CREATE, InotifyEvent, decode_inotify, encode_inotify};
    use dirscape_core::CancelToken;
    use std::time::Duration;

    fn same(a: &InotifyEvent, b: &InotifyEvent) -> bool {
        a == b
    }

    #[test]
    fn undecodable_bytes_raise_the_overflow_flag() {
        let ev = InotifyEvent { wd: 1, mask: IN_CREATE, cookie: 0, name: b"a".to_vec() };
        let whole = encode_inotify(&ev);

        let q = EventQueue::new(16);
        ingest(&q, &whole, decode_inotify, same);
        let d = q.wait_drain(Duration::from_millis(1), &CancelToken::new());
        assert_eq!(d.items.len(), 1);
        assert!(!d.overflowed, "a clean read must not ask for a rescan");

        // A whole event followed by a torn one: the good event is kept, the loss is reported.
        let mut torn = whole.clone();
        torn.extend_from_slice(&whole[..whole.len() - 3]);
        ingest(&q, &torn, decode_inotify, same);
        let d = q.wait_drain(Duration::from_millis(1), &CancelToken::new());
        assert_eq!(d.items.len(), 1);
        assert!(d.overflowed, "decode errors must surface as an overflow");
    }
}
