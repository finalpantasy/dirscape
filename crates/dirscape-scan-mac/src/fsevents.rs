//! FSEvents change feed through direct CoreServices / CoreFoundation FFI (no Objective-C, no
//! build script).
//!
//! One stream on the canonical root with `FileEvents | UseExtendedData | UseCFTypes | NoDefer |
//! WatchRoot`, delivered on a private serial dispatch queue into a bounded `EventQueue`; the
//! feed thread translates batches with `fsev::FsevTranslator`. The cursor is
//! `[last event id, volume UUID hash]`, so a later `open_feed` can replay history since that id
//! (`sinceWhen`), or report `FeedStart::Reset` when the volume or its event store changed.

use crate::attrbuf::Converted;
use crate::fsev::{
    CREATE_FILE_EVENTS, CREATE_NO_DEFER, CREATE_USE_CF_TYPES, CREATE_USE_EXTENDED_DATA,
    CREATE_WATCH_ROOT, FsevTranslator, ITEM_RENAMED, MacFs, RawEvent, ResumePlan, SINCE_NOW,
    encode_cursor, plan_resume, uuid_hash,
};
use crate::queue::EventQueue;
use crate::sys::{cstr_path, list_conv, lstat_conv};
use dirscape_core::{
    CancelToken, ChangeCursor, ChangeFeed, Error, FeedBatch, FeedKind, FeedStart, FsChange,
    RescanReason, Result,
};
use std::ffi::{c_char, c_void};
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const QUEUE_CAP: usize = 1_000_000;
const LATENCY_SECS: f64 = 0.05;

// ---------------------------------------------------------------------------------------------
// FFI
// ---------------------------------------------------------------------------------------------

type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type FSEventStreamRef = *mut c_void;
type DispatchQueue = *mut c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

#[repr(C)]
struct CFArrayCallBacks {
    version: isize,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
    equal: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CFUUIDBytes {
    bytes: [u8; 16],
}

#[repr(C)]
struct FSEventStreamContext {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

type FSEventStreamCallback = extern "C" fn(
    stream: *const c_void,
    info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFAllocatorDefault: CFAllocatorRef;
    static kCFTypeArrayCallBacks: CFArrayCallBacks;
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external: u8,
    ) -> CFStringRef;
    fn CFArrayCreate(
        alloc: CFAllocatorRef,
        values: *const *const c_void,
        num: isize,
        callbacks: *const CFArrayCallBacks,
    ) -> CFArrayRef;
    fn CFArrayGetCount(a: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(a: CFArrayRef, i: isize) -> *const c_void;
    fn CFDictionaryGetValue(d: *const c_void, key: *const c_void) -> *const c_void;
    fn CFStringGetMaximumSizeOfFileSystemRepresentation(s: CFStringRef) -> isize;
    fn CFStringGetFileSystemRepresentation(s: CFStringRef, buf: *mut c_char, max: isize) -> u8;
    fn CFNumberGetValue(n: *const c_void, ty: isize, out: *mut c_void) -> u8;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFRelease(cf: CFTypeRef);
    fn CFUUIDGetUUIDBytes(uuid: CFTypeRef) -> CFUUIDBytes;
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        alloc: CFAllocatorRef,
        callback: FSEventStreamCallback,
        context: *mut FSEventStreamContext,
        paths: CFArrayRef,
        since_when: u64,
        latency: f64,
        flags: u32,
    ) -> FSEventStreamRef;
    fn FSEventStreamSetDispatchQueue(stream: FSEventStreamRef, queue: DispatchQueue);
    fn FSEventStreamStart(stream: FSEventStreamRef) -> u8;
    fn FSEventStreamStop(stream: FSEventStreamRef);
    fn FSEventStreamInvalidate(stream: FSEventStreamRef);
    fn FSEventStreamRelease(stream: FSEventStreamRef);
    fn FSEventsGetCurrentEventId() -> u64;
    fn FSEventsCopyUUIDForDevice(dev: libc::dev_t) -> CFTypeRef;
}

// libdispatch is part of libSystem (always linked).
unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueue;
    fn dispatch_release(object: *mut c_void);
    fn dispatch_sync_f(
        queue: DispatchQueue,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

/// Owned CoreFoundation object.
struct Cf(CFTypeRef);

impl Drop for Cf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: we own one reference (Create/Copy rule).
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cf_string(bytes: &[u8]) -> Option<Cf> {
    let len = isize::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` is valid for `len` bytes; the default allocator is a valid allocator.
    let s = unsafe {
        CFStringCreateWithBytes(
            kCFAllocatorDefault,
            bytes.as_ptr(),
            len,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    (!s.is_null()).then_some(Cf(s))
}

/// File-system bytes of a CFString.
///
/// # Safety
/// `s` must be a valid CFString.
unsafe fn cf_string_path(s: CFStringRef) -> Option<PathBuf> {
    // SAFETY: caller guarantees `s` is a CFString.
    let max = unsafe { CFStringGetMaximumSizeOfFileSystemRepresentation(s) };
    if max <= 0 || max > 1 << 20 {
        return None;
    }
    let mut buf = vec![0 as c_char; max as usize];
    // SAFETY: `buf` has `max` writable bytes.
    if unsafe { CFStringGetFileSystemRepresentation(s, buf.as_mut_ptr(), max) } == 0 {
        return None;
    }
    // SAFETY: on success the buffer holds a NUL-terminated string.
    let c = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    Some(cstr_path(c))
}

/// Hash of the FSEvents UUID of a device (0 = the volume keeps no event history).
pub(crate) fn device_uuid_hash(dev: libc::dev_t) -> u64 {
    // SAFETY: plain call; a null result means "no UUID".
    let u = unsafe { FSEventsCopyUUIDForDevice(dev) };
    if u.is_null() {
        return 0;
    }
    let owned = Cf(u);
    // SAFETY: `owned.0` is a valid CFUUID.
    let b = unsafe { CFUUIDGetUUIDBytes(owned.0) };
    uuid_hash(&b.bytes)
}

pub(crate) fn current_event_id() -> u64 {
    // SAFETY: plain call without arguments.
    unsafe { FSEventsGetCurrentEventId() }
}

// ---------------------------------------------------------------------------------------------
// Stream
// ---------------------------------------------------------------------------------------------

/// State the callback writes into (lives until the stream is invalidated and drained).
struct Shared {
    queue: EventQueue<RawEvent>,
    key_path: Cf,
    key_file_id: Cf,
}

// SAFETY: the CFString keys are immutable after creation and CoreFoundation objects may be
// read from any thread; the queue is internally synchronized.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

fn same_event(a: &RawEvent, b: &RawEvent) -> bool {
    a.path == b.path && a.flags == b.flags && a.inode == b.inode
}

extern "C" fn on_events(
    _stream: *const c_void,
    info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
) {
    // Never unwind into CoreServices.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if info.is_null() || event_paths.is_null() || event_flags.is_null() || event_ids.is_null() {
            return;
        }
        // SAFETY: `info` is the `Arc<Shared>` pointer given at creation, alive until the stream
        // is invalidated and its queue drained (see `Stream::drop`).
        let shared = unsafe { &*(info as *const Shared) };
        // SAFETY: FSEvents passes `num_events` flags and ids.
        let flags = unsafe { std::slice::from_raw_parts(event_flags, num_events) };
        // SAFETY: as above.
        let ids = unsafe { std::slice::from_raw_parts(event_ids, num_events) };
        let arr = event_paths as CFArrayRef;
        // SAFETY: with kFSEventStreamCreateFlagUseCFTypes the paths are a CFArray.
        let count = unsafe { CFArrayGetCount(arr) }.max(0) as usize;
        let mut out = Vec::with_capacity(num_events);
        // SAFETY: plain type id getters.
        let (dict_t, str_t, num_t) =
            unsafe { (CFDictionaryGetTypeID(), CFStringGetTypeID(), CFNumberGetTypeID()) };
        for i in 0..num_events.min(count) {
            // SAFETY: i < count.
            let item = unsafe { CFArrayGetValueAtIndex(arr, i as isize) };
            if item.is_null() {
                continue;
            }
            // SAFETY: `item` is a CF object from the array.
            let ty = unsafe { CFGetTypeID(item) };
            let (path_ref, id_ref) = if ty == dict_t {
                // SAFETY: `item` is a CFDictionary; the keys are CFStrings.
                unsafe {
                    (
                        CFDictionaryGetValue(item, shared.key_path.0),
                        CFDictionaryGetValue(item, shared.key_file_id.0),
                    )
                }
            } else {
                (item, std::ptr::null())
            };
            // SAFETY: type-checked CFString.
            let path = if !path_ref.is_null() && unsafe { CFGetTypeID(path_ref) } == str_t {
                // SAFETY: `path_ref` is a CFString.
                unsafe { cf_string_path(path_ref) }.unwrap_or_default()
            } else {
                PathBuf::new()
            };
            let mut inode = None;
            // SAFETY: type-checked CFNumber.
            if !id_ref.is_null() && unsafe { CFGetTypeID(id_ref) } == num_t {
                let mut v: i64 = 0;
                // SAFETY: `id_ref` is a CFNumber; `v` is a valid i64 out pointer.
                if unsafe {
                    CFNumberGetValue(id_ref, K_CF_NUMBER_SINT64_TYPE, (&mut v as *mut i64).cast())
                } != 0
                {
                    inode = Some(v as u64);
                }
            }
            out.push(RawEvent { path, flags: flags[i], id: ids[i], inode });
        }
        shared.queue.push_all(out, same_event);
    }));
}

extern "C" fn noop(_: *mut c_void) {}

/// A started stream; stopping order matters (see `drop`).
struct Stream {
    stream: FSEventStreamRef,
    queue: DispatchQueue,
    info: *const Shared,
}

// SAFETY: FSEventStream functions may be called from any thread; the callback runs on our
// private serial queue and only touches `Shared` (Sync).
unsafe impl Send for Stream {}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: stream and queue are valid until released here; after Stop + Invalidate no new
        // callbacks are scheduled, and the empty sync block waits out one already running, so
        // `info` is unused once we free it.
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            FSEventStreamRelease(self.stream);
            dispatch_sync_f(self.queue, std::ptr::null_mut(), noop);
            dispatch_release(self.queue);
            drop(Arc::from_raw(self.info));
        }
    }
}

fn start_stream(real_root: &Path, since: u64, shared: Arc<Shared>) -> Result<Stream> {
    let path = cf_string(real_root.as_os_str().as_bytes())
        .ok_or_else(|| Error::other("cannot convert the root path for FSEvents"))?;
    let values = [path.0];
    // SAFETY: one valid CFString; the CFType callbacks retain it for the array.
    let arr = unsafe {
        CFArrayCreate(kCFAllocatorDefault, values.as_ptr(), 1, &raw const kCFTypeArrayCallBacks)
    };
    if arr.is_null() {
        return Err(Error::other("CFArrayCreate failed"));
    }
    let arr = Cf(arr);
    let info = Arc::into_raw(shared);
    let mut ctx = FSEventStreamContext {
        version: 0,
        info: info as *mut c_void,
        retain: std::ptr::null(),
        release: std::ptr::null(),
        copy_description: std::ptr::null(),
    };
    let flags = CREATE_USE_CF_TYPES
        | CREATE_NO_DEFER
        | CREATE_WATCH_ROOT
        | CREATE_FILE_EVENTS
        | CREATE_USE_EXTENDED_DATA;
    // SAFETY: valid allocator, callback, context (copied by the call) and path array.
    let stream = unsafe {
        FSEventStreamCreate(
            kCFAllocatorDefault,
            on_events,
            &mut ctx,
            arr.0,
            since,
            LATENCY_SECS,
            flags,
        )
    };
    if stream.is_null() {
        // SAFETY: reclaim the reference handed to the context; nothing else saw it.
        drop(unsafe { Arc::from_raw(info) });
        return Err(Error::other("FSEventStreamCreate failed"));
    }
    // SAFETY: static NUL-terminated label; default (serial) attributes.
    let queue = unsafe { dispatch_queue_create(c"dirscape.fsevents".as_ptr(), std::ptr::null()) };
    if queue.is_null() {
        // SAFETY: the stream was never scheduled; release it and the context reference.
        unsafe {
            FSEventStreamRelease(stream);
            drop(Arc::from_raw(info));
        }
        return Err(Error::other("dispatch_queue_create failed"));
    }
    let s = Stream { stream, queue, info };
    // SAFETY: valid stream and queue.
    unsafe { FSEventStreamSetDispatchQueue(s.stream, s.queue) };
    // SAFETY: valid, scheduled stream.
    if unsafe { FSEventStreamStart(s.stream) } == 0 {
        let s = std::mem::ManuallyDrop::new(s);
        // SAFETY: the stream never started, so no callback can run; tear down without Stop.
        unsafe {
            FSEventStreamInvalidate(s.stream);
            FSEventStreamRelease(s.stream);
            dispatch_release(s.queue);
            drop(Arc::from_raw(s.info));
        }
        return Err(Error::other("FSEventStreamStart failed"));
    }
    Ok(s)
}

// ---------------------------------------------------------------------------------------------
// Feed
// ---------------------------------------------------------------------------------------------

struct LiveFs;

impl MacFs for LiveFs {
    fn stat(&self, path: &Path) -> Option<Converted> {
        lstat_conv(path)
    }
    fn list(&self, path: &Path) -> Option<Vec<Converted>> {
        list_conv(path)
    }
}

/// FSEvents feed (see module docs). Needs no privileges.
pub struct FsEventsFeed {
    shared: Arc<Shared>,
    _stream: Stream,
    translator: FsevTranslator,
    last_id: u64,
    uuid: u64,
    history_done: bool,
}

impl FsEventsFeed {
    /// Start watching `root`, resuming after `resume` when it is still valid.
    pub fn open(root: &Path, resume: Option<&ChangeCursor>) -> Result<(FsEventsFeed, FeedStart)> {
        let meta = std::fs::metadata(root)?;
        if !meta.is_dir() {
            return Err(Error::other(format!("not a directory: {}", root.display())));
        }
        let real_root = std::fs::canonicalize(root)?;
        let dev = meta.st_dev() as libc::dev_t;
        let uuid = device_uuid_hash(dev);
        let current = current_event_id();
        let plan = plan_resume(resume, uuid, current);
        let (since, start, last_id) = match plan {
            ResumePlan::Fresh => (SINCE_NOW, FeedStart::Fresh, current),
            ResumePlan::Resume(id) => (id, FeedStart::Resumed, id),
            ResumePlan::Reset => (SINCE_NOW, FeedStart::Reset(RescanReason::JournalReset), current),
        };
        let shared = Arc::new(Shared {
            queue: EventQueue::new(QUEUE_CAP),
            key_path: cf_string(b"path").ok_or_else(|| Error::other("CFString"))?,
            key_file_id: cf_string(b"fileID").ok_or_else(|| Error::other("CFString"))?,
        });
        let stream = start_stream(&real_root, since, shared.clone())?;
        let feed = FsEventsFeed {
            shared,
            _stream: stream,
            translator: FsevTranslator {
                root: root.to_path_buf(),
                real_root,
                root_dev: u64::from(meta.st_dev() as i32 as u32),
            },
            last_id,
            uuid,
            history_done: !matches!(plan, ResumePlan::Resume(_)),
        };
        Ok((feed, start))
    }

    /// Whether the replay of a resumed stream has finished (always true for fresh streams).
    pub fn history_done(&self) -> bool {
        self.history_done
    }
}

impl ChangeFeed for FsEventsFeed {
    fn kind(&self) -> FeedKind {
        FeedKind::FsEvents
    }

    fn current_cursor(&self) -> ChangeCursor {
        encode_cursor(self.last_id, self.uuid)
    }

    fn next_batch(&mut self, timeout: Duration, cancel: &CancelToken) -> Result<FeedBatch> {
        let d = self.shared.queue.wait_drain(timeout, cancel);
        if let Some(e) = d.error {
            return Err(Error::other(format!("FSEvents feed failed: {e}")));
        }
        let mut items = d.items;
        // A rename's second half normally arrives in the same callback; if the batch ends on a
        // first half, give the stream a moment so the pair is not split.
        if items
            .last()
            .is_some_and(|e| e.flags & ITEM_RENAMED != 0 && lstat_conv(&e.path).is_none())
        {
            items.extend(self.shared.queue.drain_more(Duration::from_millis(100)));
        }
        let t = self.translator.translate(&items, &LiveFs);
        if t.history_done {
            self.history_done = true;
        }
        self.last_id = self.last_id.max(t.max_id);
        let mut changes = t.changes;
        if d.overflowed {
            changes.push(FsChange::RescanNeeded { scope: None, reason: RescanReason::Overflow });
        }
        Ok(FeedBatch { changes, cursor: self.current_cursor(), writes: t.writes })
    }
}
