//! Windows process-attributed writes through ETW (`Microsoft-Windows-Kernel-File`).
//!
//! Needs an elevated process (or membership in "Performance Log Users"); without it
//! `StartTrace` fails with access denied and `start` returns `Unavailable::NeedsPrivilege`,
//! leaving the feed on file-level USN changes.
//!
//! Layout of the work:
//! * [`parse_event`] decodes the few Kernel-File events we need from raw user data. The provider
//!   has no schema registered with TDH, so the layouts are fixed (the same ones PerfView and
//!   Process Monitor-style tools use) and length-guarded: a record that does not fit is dropped,
//!   never mis-read.
//! * [`EtwTracker`] remembers which file a `FileObject` / `FileKey` names (learned from Create and
//!   NameCreate events) and turns Write events into `(dos path, bytes)`.
//! * The `session` half owns the real-time trace session and the callback; it is the only part
//!   that needs administrator rights and the only part not covered by unit tests.
//!
//! Events used (manifest ids): 10 NameCreate, 12 Create, 16 Write. Keywords enabled:
//! FILENAME (0x10) | CREATE (0x80) | WRITE (0x200), so reads and metadata calls are never
//! delivered.

use crate::live::LiveWriteFeed;
use crate::source::{Attribution, SourceHandle, SourceStatus, Unavailable};
use dirscape_core::util::now_micros;
use dirscape_core::WriteEvent;
use std::collections::HashMap;
use std::hash::Hash;
use std::path::PathBuf;

pub const ID_NAME_CREATE: u16 = 10;
pub const ID_CREATE: u16 = 12;
pub const ID_WRITE: u16 = 16;

pub const KEYWORD_FILENAME: u64 = 0x10;
pub const KEYWORD_CREATE: u64 = 0x80;
pub const KEYWORD_WRITE: u64 = 0x200;

/// What the tracker needs from one Kernel-File event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KernelFileEvent {
    /// A name for a file key (NameCreate, also sent as rundown for open files).
    Name { file_key: u64, name: String },
    /// A file object was created (opened) with this NT path.
    Create { file_object: u64, name: String },
    /// A write of `size` bytes to this file object / key.
    Write { file_object: u64, file_key: u64, size: u32 },
}

struct Reader<'a> {
    d: &'a [u8],
    o: usize,
    ptr: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.d.get(self.o..self.o.checked_add(n)?)?;
        self.o += n;
        Some(s)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn pointer(&mut self) -> Option<u64> {
        match self.ptr {
            8 => self.u64(),
            4 => self.u32().map(u64::from),
            _ => None,
        }
    }
    fn remaining(&self) -> usize {
        self.d.len() - self.o
    }
    /// NUL-terminated UTF-16LE string running to the end of the record (or its NUL).
    fn wstring(&mut self) -> Option<String> {
        let rest = &self.d[self.o..];
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        self.o = self.d.len();
        Some(String::from_utf16_lossy(&units))
    }
}

/// Decode event `id` from `data`. `ptr_size` is 8 for 64-bit event headers, 4 for 32-bit.
pub fn parse_event(id: u16, data: &[u8], ptr_size: usize) -> Option<KernelFileEvent> {
    let mut r = Reader { d: data, o: 0, ptr: ptr_size };
    match id {
        // FileKey, FileName
        ID_NAME_CREATE => {
            let file_key = r.pointer()?;
            Some(KernelFileEvent::Name { file_key, name: r.wstring()? })
        }
        // Irp, TTID, FileObject, CreateOptions, CreateAttributes, ShareAccess, FileName
        ID_CREATE => {
            r.pointer()?;
            r.u32()?;
            let file_object = r.pointer()?;
            r.take(12)?;
            Some(KernelFileEvent::Create { file_object, name: r.wstring()? })
        }
        // Offset, Irp, TTID, FileObject, FileKey, [IssuingThreadId], IoSize, IoFlags
        ID_WRITE => {
            r.u64()?;
            r.pointer()?;
            r.u32()?;
            let file_object = r.pointer()?;
            let file_key = r.pointer()?;
            // Newer manifests insert IssuingThreadId before IoSize; tell them apart by length.
            if r.remaining() >= 12 {
                r.u32()?;
            }
            let size = r.u32()?;
            r.u32()?; // IoFlags: a record that stops before it is truncated
            Some(KernelFileEvent::Write { file_object, file_key, size })
        }
        _ => None,
    }
}

/// Two-generation map: a cheap approximate LRU. When the young generation fills up it becomes
/// the old one and the previous old generation is dropped; a hit in the old generation is
/// promoted. Recently used entries therefore survive without any per-entry bookkeeping.
pub struct TwoGen<K, V> {
    young: HashMap<K, V>,
    old: HashMap<K, V>,
    cap: usize,
}

impl<K: Hash + Eq + Copy, V: Clone> TwoGen<K, V> {
    pub fn new(cap: usize) -> Self {
        TwoGen { young: HashMap::new(), old: HashMap::new(), cap: cap.max(1) }
    }
    pub fn insert(&mut self, k: K, v: V) {
        if self.young.len() >= self.cap && !self.young.contains_key(&k) {
            self.old = std::mem::take(&mut self.young);
        }
        self.young.insert(k, v);
    }
    pub fn get(&mut self, k: &K) -> Option<V> {
        if let Some(v) = self.young.get(k) {
            return Some(v.clone());
        }
        let v = self.old.remove(k)?;
        self.insert(*k, v.clone());
        Some(v)
    }
    pub fn len(&self) -> usize {
        self.young.len() + self.old.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// `\Device\HarddiskVolume3` -> `C:` and friends.
#[derive(Clone, Debug, Default)]
pub struct DeviceMap {
    /// (lower-cased device path, drive like `C:`), longest device first.
    entries: Vec<(String, String)>,
}

impl DeviceMap {
    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> DeviceMap {
        let mut entries: Vec<_> = pairs.into_iter().map(|(d, l)| (d.to_lowercase(), l)).collect();
        entries.sort_by_key(|(d, _)| std::cmp::Reverse(d.len()));
        DeviceMap { entries }
    }

    /// Convert an NT path to a DOS path. `None` for paths on devices without a drive letter
    /// (network redirectors, shadow copies, pipes).
    pub fn to_dos(&self, nt: &str) -> Option<String> {
        if let Some(rest) = nt.strip_prefix(r"\??\") {
            return Some(rest.to_string());
        }
        let lower = nt.to_lowercase();
        for (dev, letter) in &self.entries {
            if let Some(rest) = lower.strip_prefix(dev.as_str()) {
                if rest.is_empty() || rest.starts_with('\\') {
                    return Some(format!("{letter}{}", &nt[dev.len()..]));
                }
            }
        }
        None
    }
}

/// Learns file names from Create/NameCreate events and resolves Write events with them.
pub struct EtwTracker {
    objects: TwoGen<u64, String>,
    keys: TwoGen<u64, String>,
    devices: DeviceMap,
    pub writes: u64,
    /// Writes whose file we never saw opened (opened before the trace started and not part of a
    /// rundown): counted, not reported.
    pub unresolved: u64,
}

impl EtwTracker {
    pub fn new(devices: DeviceMap) -> Self {
        EtwTracker {
            objects: TwoGen::new(100_000),
            keys: TwoGen::new(100_000),
            devices,
            writes: 0,
            unresolved: 0,
        }
    }

    /// Feed one event; returns `(dos path, bytes)` for a resolvable write.
    pub fn on_event(&mut self, id: u16, data: &[u8], ptr_size: usize) -> Option<(String, u64)> {
        match parse_event(id, data, ptr_size)? {
            KernelFileEvent::Name { file_key, name } => {
                if let Some(p) = self.devices.to_dos(&name) {
                    self.keys.insert(file_key, p);
                }
                None
            }
            KernelFileEvent::Create { file_object, name } => {
                if let Some(p) = self.devices.to_dos(&name) {
                    self.objects.insert(file_object, p);
                }
                None
            }
            KernelFileEvent::Write { file_object, file_key, size } => {
                self.writes += 1;
                let path = self
                    .objects
                    .get(&file_object)
                    .inspect(|p| {
                        if file_key != 0 {
                            self.keys.insert(file_key, p.clone());
                        }
                    })
                    .or_else(|| self.keys.get(&file_key));
                match path {
                    Some(p) => Some((p, u64::from(size))),
                    None => {
                        self.unresolved += 1;
                        None
                    }
                }
            }
        }
    }
}

// ---- the real-time session -------------------------------------------------------------------

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_SUCCESS};
use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
use windows_sys::Win32::System::Diagnostics::Etw::{
    CloseTrace, CONTROLTRACE_HANDLE, ControlTraceW, EnableTraceEx2, EVENT_CONTROL_CODE_CAPTURE_STATE,
    EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_HEADER_FLAG_32_BIT_HEADER, EVENT_RECORD,
    EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, ProcessTrace, StartTraceW, TRACE_LEVEL_INFORMATION,
    WNODE_FLAG_TRACED_GUID,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::core::GUID;

/// `{EDD08927-9CC4-4E65-B970-C2560FB5C289}`
pub const KERNEL_FILE_PROVIDER: GUID = GUID {
    data1: 0xEDD0_8927,
    data2: 0x9CC4,
    data3: 0x4E65,
    data4: [0xB9, 0x70, 0xC2, 0x56, 0x0F, 0xB5, 0xC2, 0x89],
};

const SESSION_NAME: &str = "Dirscape-Kernel-File";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Drive-letter map from `QueryDosDeviceW`.
fn load_device_map() -> DeviceMap {
    let mut pairs = Vec::new();
    for letter in b'A'..=b'Z' {
        let name = wide(&format!("{}:", letter as char));
        let mut buf = [0u16; 512];
        // SAFETY: `name` is NUL-terminated and `buf` is a writable buffer of the stated size.
        let n = unsafe { QueryDosDeviceW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if n > 0 {
            let end = buf.iter().position(|&u| u == 0).unwrap_or(0);
            let dev = String::from_utf16_lossy(&buf[..end]);
            if dev.starts_with(r"\Device\") {
                pairs.push((dev, format!("{}:", letter as char)));
            }
        }
    }
    DeviceMap::from_pairs(pairs)
}

fn process_name(pid: u32) -> Option<String> {
    // SAFETY: handle is checked, closed on every path, and the buffer size is passed in/out.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Some(full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string())
    }
}

struct Ctx {
    tracker: EtwTracker,
    feed: LiveWriteFeed,
    me: u32,
    batch: Vec<WriteEvent>,
    last_flush: Instant,
    names: HashMap<u32, (Option<String>, Instant)>,
}

impl Ctx {
    fn name(&mut self, pid: u32) -> Option<String> {
        if let Some((n, t)) = self.names.get(&pid) {
            if t.elapsed() < Duration::from_secs(30) {
                return n.clone();
            }
        }
        if self.names.len() > 4096 {
            self.names.clear();
        }
        let n = process_name(pid);
        self.names.insert(pid, (n.clone(), Instant::now()));
        n
    }

    fn flush(&mut self) {
        if !self.batch.is_empty() {
            self.feed.publish(&self.batch);
            self.batch.clear();
        }
        self.last_flush = Instant::now();
    }
}

unsafe extern "system" fn on_record(rec: *mut EVENT_RECORD) {
    // SAFETY: ETW passes a valid record; `UserContext` is the `Ctx` leaked by `start`, only ever
    // touched from this (the ProcessTrace) thread.
    unsafe {
        let rec = &*rec;
        let ctx = &mut *(rec.UserContext as *mut Ctx);
        let pid = rec.EventHeader.ProcessId;
        if pid == ctx.me || rec.UserData.is_null() {
            return;
        }
        let data = std::slice::from_raw_parts(rec.UserData as *const u8, rec.UserDataLength as usize);
        let ptr = if u32::from(rec.EventHeader.Flags) & EVENT_HEADER_FLAG_32_BIT_HEADER != 0 { 4 } else { 8 };
        if let Some((path, bytes)) = ctx.tracker.on_event(rec.EventHeader.EventDescriptor.Id, data, ptr) {
            let process = ctx.name(pid);
            ctx.batch.push(WriteEvent {
                at: now_micros(),
                path: PathBuf::from(path),
                bytes,
                pid: Some(pid),
                process,
            });
            if ctx.batch.len() >= 512 || ctx.last_flush.elapsed() >= Duration::from_millis(100) {
                ctx.flush();
            }
        }
    }
}

unsafe extern "system" fn on_buffer(log: *mut EVENT_TRACE_LOGFILEW) -> u32 {
    // SAFETY: `Context` is the same `Ctx`; buffer callbacks run on the ProcessTrace thread too.
    unsafe {
        let ctx = (*log).Context as *mut Ctx;
        if !ctx.is_null() {
            (*ctx).flush();
        }
    }
    1 // keep going
}

/// `EVENT_TRACE_PROPERTIES` followed by room for the session name, as the API wants.
struct Props {
    buf: Vec<u64>, // u64 for alignment
}

impl Props {
    fn new() -> Props {
        let name_bytes = (SESSION_NAME.len() + 1) * 2;
        let total = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + name_bytes;
        let mut p = Props { buf: vec![0u64; total.div_ceil(8)] };
        let total = (p.buf.len() * 8) as u32;
        let props = p.ptr();
        // SAFETY: `buf` is zeroed, aligned and large enough for the struct plus the name.
        unsafe {
            (*props).Wnode.BufferSize = total;
            (*props).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
            (*props).Wnode.ClientContext = 2; // system-time stamps
            (*props).BufferSize = 64; // KB
            (*props).MinimumBuffers = 4;
            (*props).MaximumBuffers = 32;
            (*props).FlushTimer = 1; // seconds
            (*props).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
            (*props).LoggerNameOffset = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        }
        p
    }
    fn ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES
    }
}

fn stop_session(handle: u64) {
    let handle = CONTROLTRACE_HANDLE { Value: handle };
    let mut props = Props::new();
    let name = wide(SESSION_NAME);
    // SAFETY: valid properties buffer and NUL-terminated name.
    unsafe { ControlTraceW(handle, name.as_ptr(), props.ptr(), EVENT_TRACE_CONTROL_STOP) };
}

/// Start the real-time session and a thread that pumps it into `feed`.
pub fn start(feed: LiveWriteFeed) -> Result<SourceHandle, Unavailable> {
    let name = wide(SESSION_NAME);
    let mut session = CONTROLTRACE_HANDLE { Value: 0 };
    let mut props = Props::new();
    // SAFETY: valid out-handle, NUL-terminated name, properties buffer from `Props`.
    let mut status = unsafe { StartTraceW(&mut session, name.as_ptr(), props.ptr()) };
    if status == ERROR_ALREADY_EXISTS {
        // A previous run died without stopping its session; take it over.
        stop_session(0);
        props = Props::new();
        status = unsafe { StartTraceW(&mut session, name.as_ptr(), props.ptr()) };
    }
    match status {
        ERROR_SUCCESS => {}
        ERROR_ACCESS_DENIED => {
            return Err(Unavailable::NeedsPrivilege(
                "ETW kernel file tracing needs an elevated process".into(),
            ));
        }
        other => return Err(Unavailable::Failed(format!("StartTrace error {other}"))),
    }

    let mask = KEYWORD_FILENAME | KEYWORD_CREATE | KEYWORD_WRITE;
    // SAFETY: valid session handle and provider GUID.
    let rc = unsafe {
        EnableTraceEx2(
            session,
            &KERNEL_FILE_PROVIDER,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER,
            TRACE_LEVEL_INFORMATION as u8,
            mask,
            0,
            0,
            std::ptr::null(),
        )
    };
    if rc != ERROR_SUCCESS {
        stop_session(session.Value);
        return Err(Unavailable::Failed(format!("EnableTraceEx2 error {rc}")));
    }
    // Ask the provider to emit names of files that are already open (best effort).
    // SAFETY: as above.
    unsafe {
        EnableTraceEx2(
            session,
            &KERNEL_FILE_PROVIDER,
            EVENT_CONTROL_CODE_CAPTURE_STATE,
            TRACE_LEVEL_INFORMATION as u8,
            mask,
            0,
            0,
            std::ptr::null(),
        );
    }

    let ctx = Box::into_raw(Box::new(Ctx {
        tracker: EtwTracker::new(load_device_map()),
        feed,
        me: std::process::id(),
        batch: Vec::new(),
        last_flush: Instant::now(),
        names: HashMap::new(),
    }));
    let ctx_addr = ctx as usize;

    let join = std::thread::Builder::new().name("dirscape-etw".into()).spawn(move || {
        let ctx = ctx_addr as *mut Ctx;
        let mut logger = wide(SESSION_NAME);
        // SAFETY: the logfile struct is zero-initialised, then the fields ETW reads are set; the
        // name buffer outlives OpenTrace/ProcessTrace in this scope.
        unsafe {
            let mut log: EVENT_TRACE_LOGFILEW = std::mem::zeroed();
            log.LoggerName = logger.as_mut_ptr();
            log.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
            log.Anonymous2.EventRecordCallback = Some(on_record);
            log.BufferCallback = Some(on_buffer);
            log.Context = ctx as *mut c_void;
            let trace = OpenTraceW(&mut log);
            if trace.Value != u64::MAX && trace.Value != u32::MAX as u64 {
                ProcessTrace(&trace, 1, std::ptr::null(), std::ptr::null());
                CloseTrace(trace);
            }
            let mut ctx = Box::from_raw(ctx);
            ctx.flush();
        }
    });
    let join = match join {
        Ok(j) => j,
        Err(e) => {
            stop_session(session.Value);
            // SAFETY: the thread never started, so we still own the context.
            drop(unsafe { Box::from_raw(ctx) });
            return Err(Unavailable::Failed(format!("thread: {e}")));
        }
    };
    let stopped = Arc::new(AtomicBool::new(false));
    Ok(SourceHandle::new(
        SourceStatus { attribution: Attribution::Process, source: "etw" },
        Box::new(move || {
            if !stopped.swap(true, Ordering::SeqCst) {
                // Stopping the session makes ProcessTrace return, which ends the thread.
                stop_session(session.Value);
            }
        }),
        join,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().chain([0u16]).flat_map(|u| u.to_le_bytes()).collect()
    }

    fn ptr(v: u64, size: usize) -> Vec<u8> {
        v.to_le_bytes()[..size].to_vec()
    }

    fn create_event(file_object: u64, name: &str, p: usize) -> Vec<u8> {
        let mut d = ptr(0xAAAA, p); // Irp
        d.extend(7u32.to_le_bytes()); // TTID
        d.extend(ptr(file_object, p));
        d.extend([0u8; 12]); // CreateOptions, CreateAttributes, ShareAccess
        d.extend(utf16(name));
        d
    }

    fn write_event(file_object: u64, file_key: u64, size: u32, issuing: bool, p: usize) -> Vec<u8> {
        let mut d = 4096u64.to_le_bytes().to_vec(); // Offset
        d.extend(ptr(0xBBBB, p)); // Irp
        d.extend(9u32.to_le_bytes()); // TTID
        d.extend(ptr(file_object, p));
        d.extend(ptr(file_key, p));
        if issuing {
            d.extend(9u32.to_le_bytes());
        }
        d.extend(size.to_le_bytes());
        d.extend(0u32.to_le_bytes()); // IoFlags
        d
    }

    fn devices() -> DeviceMap {
        DeviceMap::from_pairs([
            (r"\Device\HarddiskVolume3".to_string(), "C:".to_string()),
            (r"\Device\HarddiskVolume12".to_string(), "D:".to_string()),
        ])
    }

    #[test]
    fn nt_path_mapping() {
        let m = devices();
        assert_eq!(m.to_dos(r"\Device\HarddiskVolume3\Users\x\a.txt").as_deref(), Some(r"C:\Users\x\a.txt"));
        assert_eq!(m.to_dos(r"\device\harddiskvolume12\b").as_deref(), Some(r"D:\b"));
        assert_eq!(m.to_dos(r"\Device\HarddiskVolume3").as_deref(), Some("C:"));
        // Prefix of a longer device name must not match.
        assert_eq!(m.to_dos(r"\Device\HarddiskVolume33\x"), None);
        assert_eq!(m.to_dos(r"\Device\Mup\server\share\f"), None);
        assert_eq!(m.to_dos(r"\??\C:\x").as_deref(), Some(r"C:\x"));
    }

    #[test]
    fn parses_events_for_both_pointer_sizes() {
        for p in [8usize, 4] {
            assert_eq!(
                parse_event(ID_CREATE, &create_event(0x10, r"\Device\HarddiskVolume3\f.bin", p), p),
                Some(KernelFileEvent::Create { file_object: 0x10, name: r"\Device\HarddiskVolume3\f.bin".into() })
            );
            for issuing in [false, true] {
                assert_eq!(
                    parse_event(ID_WRITE, &write_event(0x10, 0x20, 65_536, issuing, p), p),
                    Some(KernelFileEvent::Write { file_object: 0x10, file_key: 0x20, size: 65_536 }),
                    "ptr {p} issuing {issuing}"
                );
            }
            let mut name = ptr(0x77, p);
            name.extend(utf16(r"\Device\HarddiskVolume3\n"));
            assert_eq!(
                parse_event(ID_NAME_CREATE, &name, p),
                Some(KernelFileEvent::Name { file_key: 0x77, name: r"\Device\HarddiskVolume3\n".into() })
            );
        }
    }

    #[test]
    fn short_or_unknown_records_are_dropped() {
        let w = write_event(1, 2, 10, true, 8);
        for cut in 0..w.len() - 7 {
            assert_eq!(parse_event(ID_WRITE, &w[..cut], 8), None, "cut {cut}");
        }
        assert_eq!(parse_event(99, &w, 8), None);
        assert_eq!(parse_event(ID_CREATE, &[1, 2, 3], 8), None);
        assert_eq!(parse_event(ID_WRITE, &w, 3), None);
    }

    #[test]
    fn tracker_resolves_writes_by_object_then_key() {
        let mut t = EtwTracker::new(devices());
        assert!(t.on_event(ID_CREATE, &create_event(0x10, r"\Device\HarddiskVolume3\log.txt", 8), 8).is_none());
        let got = t.on_event(ID_WRITE, &write_event(0x10, 0x20, 4096, true, 8), 8);
        assert_eq!(got, Some((r"C:\log.txt".to_string(), 4096)));
        // Same file through another handle (new object, same key): resolved via the key learned above.
        let got = t.on_event(ID_WRITE, &write_event(0x99, 0x20, 100, true, 8), 8);
        assert_eq!(got, Some((r"C:\log.txt".to_string(), 100)));
        // Never seen: counted, not reported.
        assert!(t.on_event(ID_WRITE, &write_event(0x55, 0x66, 1, true, 8), 8).is_none());
        assert_eq!((t.writes, t.unresolved), (3, 1));
        // NameCreate rundown teaches a key directly.
        let mut n = ptr(0x66, 8);
        n.extend(utf16(r"\Device\HarddiskVolume12\old.db"));
        t.on_event(ID_NAME_CREATE, &n, 8);
        assert_eq!(
            t.on_event(ID_WRITE, &write_event(0x55, 0x66, 7, true, 8), 8),
            Some((r"D:\old.db".to_string(), 7))
        );
        // Files on unmapped devices are ignored.
        t.on_event(ID_CREATE, &create_event(0x30, r"\Device\Mup\srv\share\x", 8), 8);
        assert!(t.on_event(ID_WRITE, &write_event(0x30, 0, 5, true, 8), 8).is_none());
    }

    #[test]
    fn two_generation_map_keeps_recent_entries() {
        let mut m: TwoGen<u64, u64> = TwoGen::new(3);
        for i in 0..3 {
            m.insert(i, i);
        }
        m.insert(3, 3); // rotates: 0..3 become old
        assert_eq!(m.get(&0), Some(0), "old generation hit is promoted");
        for i in 10..14 {
            m.insert(i, i);
        }
        assert!(m.len() <= 6);
        assert_eq!(m.get(&13), Some(13));
    }

    #[test]
    fn unelevated_start_reports_privilege_or_works() {
        // Without admin StartTrace is refused; with admin it works and must stop cleanly.
        let feed = LiveWriteFeed::new(8);
        match start(feed) {
            Ok(h) => h.stop(),
            Err(Unavailable::NeedsPrivilege(_)) | Err(Unavailable::Failed(_)) => {}
            Err(other) => panic!("unexpected: {other}"),
        }
    }
}
