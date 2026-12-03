//! Server side: the `Handler` trait the service implements, and the connection loop.
//!
//! `dirscape-svc` implements `Handler` once; the in-process fallback engine reuses the same
//! handler through an in-memory `Client` adapter ([`crate::inproc::InProcessClient`]), so
//! service and fallback cannot diverge.

use crate::frame::{FrameError, read_frame, write_frame};
use crate::message::*;
use dirscape_core::CancelToken;
use dirscape_sys::ipc::{self, AccessPolicy, Endpoint, IpcListener, IpcStream, PeerIdentity};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Most requests one connection may have in flight at once.
pub const MAX_IN_FLIGHT: usize = 64;
/// Most simultaneous connections `Server::run` serves.
pub const MAX_CONNECTIONS: usize = 64;

/// How long a new connection may take to send its `Hello`.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a connection with no request in flight (and so no subscription either) may stay
/// silent before the server closes it.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// Most simultaneous connections from one peer (same user and process).
pub const MAX_CONNECTIONS_PER_PEER: usize = 16;

/// Connection limits. The defaults are the constants above; tests shorten them.
#[derive(Clone, Debug)]
pub struct Limits {
    pub handshake_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_per_peer: usize,
    pub max_total: usize,
    /// How often a blocked read wakes up to check the deadlines (the stream's read timeout).
    pub poll: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            handshake_timeout: HANDSHAKE_TIMEOUT,
            idle_timeout: IDLE_TIMEOUT,
            max_per_peer: MAX_CONNECTIONS_PER_PEER,
            max_total: MAX_CONNECTIONS,
            poll: Duration::from_millis(250),
        }
    }
}

/// Counts open connections per peer; a slot is released when its guard drops.
#[derive(Default)]
pub(crate) struct PeerLimiter {
    open: Arc<Mutex<HashMap<(String, Option<u32>), usize>>>,
}

pub(crate) struct PeerSlot {
    key: (String, Option<u32>),
    open: Arc<Mutex<HashMap<(String, Option<u32>), usize>>>,
}

impl PeerLimiter {
    /// Take a slot for `peer`, or `None` when it already holds `max` connections.
    pub(crate) fn acquire(&self, peer: &PeerIdentity, max: usize) -> Option<PeerSlot> {
        let key = (peer.user.clone(), peer.pid);
        let mut map = lock(&self.open);
        let n = map.entry(key.clone()).or_insert(0);
        if *n >= max {
            return None;
        }
        *n += 1;
        Some(PeerSlot { key, open: self.open.clone() })
    }
}

impl Drop for PeerSlot {
    fn drop(&mut self) {
        let mut map = lock(&self.open);
        if let Some(n) = map.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&self.key);
            }
        }
    }
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)
}

/// Wraps the connection's reader and turns "the stream keeps timing out" into a deadline:
/// a read timeout from the transport is retried (without losing the partly read frame) until
/// the handshake or idle limit is reached, then surfaces as `TimedOut`.
struct Deadline<'a, R> {
    inner: R,
    started: Instant,
    last_data: Instant,
    /// `Some` until the handshake has completed.
    handshake: Option<Duration>,
    idle: Duration,
    in_flight: &'a InFlight,
}

impl<R: BufRead> Deadline<'_, R> {
    fn expired(&mut self) -> bool {
        if let Some(h) = self.handshake {
            return self.started.elapsed() >= h;
        }
        // A request (or a subscription) in flight is activity: the idle clock only runs while
        // the connection has nothing to do.
        if !lock(self.in_flight).is_empty() {
            self.last_data = Instant::now();
            return false;
        }
        self.last_data.elapsed() >= self.idle
    }
}

impl<R: BufRead> std::io::Read for Deadline<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = {
            let avail = self.fill_buf()?;
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            n
        };
        self.consume(n);
        Ok(n)
    }
}

impl<R: BufRead> BufRead for Deadline<'_, R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        loop {
            match self.inner.fill_buf() {
                Ok(b) => {
                    if !b.is_empty() {
                        self.last_data = Instant::now();
                    }
                    break;
                }
                Err(e) if is_timeout(&e) => {
                    if self.expired() {
                        return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "connection timed out"));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        self.inner.fill_buf()
    }

    fn consume(&mut self, amt: usize) {
        self.inner.consume(amt)
    }
}


/// Per-request context handed to the handler.
pub struct RequestContext {
    pub request_id: u64,
    pub peer: PeerIdentity,
    /// Cancelled when the client sends `Cancel` for this id, disconnects, or the server shuts
    /// down. Handlers poll it and return `ErrorCode::Cancelled`.
    pub cancel: CancelToken,
}

/// Where a handler sends `Event` frames for the request it is serving.
pub trait EventSink {
    /// Send one event. `Err(())` = the client is gone or cancelled; stop work.
    fn send(&mut self, event: Event) -> Result<(), ()>;
}

/// The service's request handler. Called on a worker thread per request.
pub trait Handler: Send + Sync + 'static {
    /// Produce the terminal response (`Response::Ok` ends a stream: the server turns it into
    /// an `End` frame for `LiveFeedSubscribe`). Send progress/stream events through `events`.
    ///
    /// `Hello` and `Cancel` are answered by the connection loop and never reach the handler
    /// when served over a connection; an in-process caller may still pass them, so a handler
    /// should tolerate them.
    fn handle(
        &self,
        ctx: &RequestContext,
        request: Request,
        events: &mut dyn EventSink,
    ) -> Result<Response, ErrorBody>;

    /// `(server name, server version)` for the `Hello` answer. Additive method with a default.
    fn server_info(&self) -> (String, String) {
        ("dirscape".to_string(), env!("CARGO_PKG_VERSION").to_string())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("cannot listen on {0}: {1}")]
    Bind(String, String),
    #[error("transport error: {0}")]
    Transport(String),
}

/// Writes frames from many threads through one lock. A failed write kills the connection.
struct SharedWriter<W: Write> {
    inner: Mutex<W>,
    dead: AtomicBool,
}

impl<W: Write> SharedWriter<W> {
    fn send(&self, id: u64, reply: Reply) -> Result<(), ()> {
        if self.dead.load(Ordering::Relaxed) {
            return Err(());
        }
        let frame = ReplyFrame { id, reply };
        let mut w = match self.inner.lock() {
            Ok(w) => w,
            Err(p) => p.into_inner(),
        };
        match write_frame(&mut *w, &frame) {
            Ok(()) => Ok(()),
            Err(_) => {
                self.dead.store(true, Ordering::Relaxed);
                Err(())
            }
        }
    }
}

struct Sink<'a, W: Write> {
    id: u64,
    writer: &'a SharedWriter<W>,
    cancel: &'a CancelToken,
}

impl<W: Write> EventSink for Sink<'_, W> {
    fn send(&mut self, event: Event) -> Result<(), ()> {
        if self.cancel.is_cancelled() {
            return Err(());
        }
        self.writer.send(self.id, Reply::Event { event })
    }
}

type InFlight = Mutex<HashMap<u64, CancelToken>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

fn panic_message(p: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "handler panicked".to_string()
    }
}

/// Serve one already-accepted connection until EOF or `shutdown`: handshake, then dispatch each
/// request on its own thread, serializing writes through one lock. Uses the default [`Limits`]
/// (a silent client is dropped after the handshake and idle timeouts, provided the transport
/// reports read timeouts; see [`Server`], which sets them).
pub fn serve_connection<R, W, H>(
    reader: R,
    writer: W,
    peer: PeerIdentity,
    handler: Arc<H>,
    shutdown: &CancelToken,
) -> Result<(), ServerError>
where
    R: BufRead + Send,
    W: Write + Send + 'static,
    H: Handler,
{
    serve_connection_with(reader, writer, peer, handler, shutdown, &Limits::default())
}

/// [`serve_connection`] with explicit limits.
pub fn serve_connection_with<R, W, H>(
    reader: R,
    writer: W,
    peer: PeerIdentity,
    handler: Arc<H>,
    shutdown: &CancelToken,
    limits: &Limits,
) -> Result<(), ServerError>
where
    R: BufRead + Send,
    W: Write + Send + 'static,
    H: Handler,
{
    let out = SharedWriter { inner: Mutex::new(writer), dead: AtomicBool::new(false) };
    let in_flight: InFlight = Mutex::new(HashMap::new());
    let finished = AtomicBool::new(false);
    let now = Instant::now();
    let mut reader = Deadline {
        inner: reader,
        started: now,
        last_data: now,
        handshake: Some(limits.handshake_timeout),
        idle: limits.idle_timeout,
        in_flight: &in_flight,
    };

    // ---- handshake -------------------------------------------------------------------------
    let mut malformed_in_a_row = 0u32;
    loop {
        match read_frame::<_, RequestFrame>(&mut reader) {
            Ok(None) => return Ok(()),
            Ok(Some(frame)) => match frame.request {
                Request::Hello { proto, .. } => {
                    if proto != PROTO_VERSION {
                        let _ = out.send(
                            frame.id,
                            Reply::Error {
                                error: ErrorBody::new(
                                    ErrorCode::ProtoMismatch,
                                    format!(
                                        "server speaks protocol {PROTO_VERSION}, client {proto}"
                                    ),
                                ),
                            },
                        );
                        return Ok(());
                    }
                    let (server, server_version) = handler.server_info();
                    let _ = out.send(
                        frame.id,
                        Reply::Response {
                            response: Response::Hello {
                                server,
                                server_version,
                                proto: PROTO_VERSION,
                                pid: std::process::id(),
                            },
                        },
                    );
                    reader.handshake = None;
                    reader.last_data = Instant::now();
                    break;
                }
                _ => {
                    let _ = out.send(
                        frame.id,
                        Reply::Error {
                            error: ErrorBody::new(
                                ErrorCode::BadRequest,
                                "the first frame on a connection must be hello",
                            ),
                        },
                    );
                    return Ok(());
                }
            },
            Err(FrameError::Malformed(msg)) => {
                malformed_in_a_row += 1;
                let _ = out.send(
                    0,
                    Reply::Error { error: ErrorBody::new(ErrorCode::BadRequest, msg) },
                );
                if malformed_in_a_row >= 3 {
                    return Ok(());
                }
            }
            Err(FrameError::TooLarge) => {
                let _ = out.send(
                    0,
                    Reply::Error {
                        error: ErrorBody::new(ErrorCode::BadRequest, "frame too large"),
                    },
                );
                return Ok(());
            }
            Err(FrameError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut => {
                // Connected but never said hello: a stuck or hostile client must not hold a
                // connection slot.
                let _ = out.send(
                    0,
                    Reply::Error {
                        error: ErrorBody::new(ErrorCode::BadRequest, "no hello within the handshake timeout"),
                    },
                );
                return Ok(());
            }
            Err(FrameError::Io(e)) => return Err(ServerError::Transport(e.to_string())),
        }
    }

    // ---- request loop ----------------------------------------------------------------------
    let result = std::thread::scope(|scope| {
        // Watcher: server shutdown cancels everything in flight so handlers return promptly.
        scope.spawn(|| {
            while !finished.load(Ordering::Relaxed) {
                if shutdown.is_cancelled() {
                    for t in lock(&in_flight).values() {
                        t.cancel();
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });

        let mut malformed = 0u32;
        let outcome: Result<(), ServerError> = loop {
            if shutdown.is_cancelled() || out.dead.load(Ordering::Relaxed) {
                break Ok(());
            }
            let frame = match read_frame::<_, RequestFrame>(&mut reader) {
                Ok(None) => break Ok(()),
                Ok(Some(f)) => {
                    malformed = 0;
                    f
                }
                Err(FrameError::Malformed(msg)) => {
                    malformed += 1;
                    let _ = out.send(
                        0,
                        Reply::Error { error: ErrorBody::new(ErrorCode::BadRequest, msg) },
                    );
                    if malformed >= 3 {
                        break Ok(());
                    }
                    continue;
                }
                Err(FrameError::TooLarge) => {
                    let _ = out.send(
                        0,
                        Reply::Error {
                            error: ErrorBody::new(ErrorCode::BadRequest, "frame too large"),
                        },
                    );
                    break Ok(());
                }
                Err(FrameError::Io(e)) => {
                    // Idle (nothing in flight, nothing sent for the idle limit) is a normal
                    // end for a connection that is not streaming.
                    if shutdown.is_cancelled() || e.kind() == std::io::ErrorKind::TimedOut {
                        break Ok(());
                    }
                    break Err(ServerError::Transport(e.to_string()));
                }
            };

            let id = frame.id;
            if id == 0 {
                let _ = out.send(
                    0,
                    Reply::Error {
                        error: ErrorBody::new(ErrorCode::BadRequest, "request id 0 is reserved"),
                    },
                );
                continue;
            }
            match frame.request {
                Request::Hello { .. } => {
                    let (server, server_version) = handler.server_info();
                    let _ = out.send(
                        id,
                        Reply::Response {
                            response: Response::Hello {
                                server,
                                server_version,
                                proto: PROTO_VERSION,
                                pid: std::process::id(),
                            },
                        },
                    );
                }
                Request::Cancel { target } => {
                    if let Some(t) = lock(&in_flight).get(&target) {
                        t.cancel();
                    }
                    let _ = out.send(id, Reply::Response { response: Response::Ok });
                }
                request => {
                    let token = CancelToken::new();
                    {
                        let mut map = lock(&in_flight);
                        if map.contains_key(&id) {
                            drop(map);
                            let _ = out.send(
                                id,
                                Reply::Error {
                                    error: ErrorBody::new(
                                        ErrorCode::BadRequest,
                                        "request id already in flight",
                                    ),
                                },
                            );
                            continue;
                        }
                        if map.len() >= MAX_IN_FLIGHT {
                            drop(map);
                            let _ = out.send(
                                id,
                                Reply::Error {
                                    error: ErrorBody::new(
                                        ErrorCode::Busy,
                                        "too many requests in flight on this connection",
                                    ),
                                },
                            );
                            continue;
                        }
                        map.insert(id, token.clone());
                    }
                    let handler = handler.clone();
                    let out = &out;
                    let in_flight = &in_flight;
                    let peer = peer.clone();
                    scope.spawn(move || {
                        run_request(&*handler, out, id, request, peer, token);
                        lock(in_flight).remove(&id);
                    });
                }
            }
        };
        // Client gone or shutting down: stop every in-flight handler, then the scope joins them.
        for t in lock(&in_flight).values() {
            t.cancel();
        }
        finished.store(true, Ordering::Relaxed);
        outcome
    });
    result
}

fn run_request<H: Handler, W: Write>(
    handler: &H,
    out: &SharedWriter<W>,
    id: u64,
    request: Request,
    peer: PeerIdentity,
    cancel: CancelToken,
) {
    let is_subscription = matches!(request, Request::LiveFeedSubscribe { .. });
    if is_subscription && out.send(id, Reply::Response { response: Response::Subscribed }).is_err()
    {
        return;
    }
    let ctx = RequestContext { request_id: id, peer, cancel: cancel.clone() };
    let mut sink = Sink { id, writer: out, cancel: &cancel };
    let result = catch_unwind(AssertUnwindSafe(|| handler.handle(&ctx, request, &mut sink)));
    let reply = match result {
        Ok(Ok(Response::Ok)) if is_subscription => Reply::End,
        Ok(Ok(response)) => Reply::Response { response },
        Ok(Err(error)) => Reply::Error { error },
        Err(p) => Reply::Error {
            error: ErrorBody::new(ErrorCode::Internal, format!("handler panicked: {}", panic_message(&p))),
        },
    };
    let _ = out.send(id, reply);
}

/// Accept loop over the OS transport, thread per connection.
pub struct Server<H: Handler> {
    handler: Arc<H>,
    endpoint: Endpoint,
    policy: AccessPolicy,
    limits: Limits,
}

impl<H: Handler> Server<H> {
    pub fn new(handler: Arc<H>, endpoint: Endpoint, policy: AccessPolicy) -> Self {
        Server { handler, endpoint, policy, limits: Limits::default() }
    }

    /// Replace the connection limits (handshake and idle timeouts, per-peer and total caps).
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Bind and serve until `shutdown` is cancelled. Connections from other users are refused
    /// by the transport (`AccessPolicy`) and again by comparing `PeerIdentity` here.
    pub fn run(&self, shutdown: &CancelToken) -> Result<(), ServerError> {
        let listener = IpcListener::bind(&self.endpoint, &self.policy)
            .map_err(|e| ServerError::Bind(self.endpoint.display(), e.to_string()))?;
        self.run_on(&listener, shutdown)
    }

    /// Same as [`run`](Self::run) on a listener the caller already bound (lets a caller report a
    /// bind failure before spawning threads).
    pub fn run_on(&self, listener: &IpcListener, shutdown: &CancelToken) -> Result<(), ServerError> {
        let own_user = ipc::current_user_id().ok();
        let registry: Mutex<HashMap<u64, IpcStream>> = Mutex::new(HashMap::new());
        let next_conn = AtomicU64::new(1);
        let limiter = PeerLimiter::default();
        let mut consecutive_errors = 0u32;

        let result = std::thread::scope(|scope| {
            let outcome = loop {
                if shutdown.is_cancelled() {
                    break Ok(());
                }
                match listener.accept_timeout(Duration::from_millis(200)) {
                    Ok(None) => consecutive_errors = 0,
                    Ok(Some(stream)) => {
                        consecutive_errors = 0;
                        let peer = match stream.peer() {
                            Ok(p) => p,
                            Err(_) => {
                                let _ = stream.shutdown();
                                continue;
                            }
                        };
                        if !self.peer_allowed(&peer, own_user.as_deref()) {
                            let mut s = stream;
                            let _ = write_frame(
                                &mut s,
                                &ReplyFrame {
                                    id: 0,
                                    reply: Reply::Error {
                                        error: ErrorBody::new(
                                            ErrorCode::Denied,
                                            "this service belongs to another user",
                                        ),
                                    },
                                },
                            );
                            let _ = s.shutdown();
                            continue;
                        }
                        if lock(&registry).len() >= self.limits.max_total {
                            refuse(stream, "too many connections to the service");
                            continue;
                        }
                        let Some(slot) = limiter.acquire(&peer, self.limits.max_per_peer) else {
                            refuse(stream, "too many connections from this client");
                            continue;
                        };
                        // Reads wake up this often so the connection loop can enforce the
                        // handshake and idle deadlines (the timeout is shared by every clone).
                        let _ = stream.set_read_timeout(Some(self.limits.poll));
                        let conn_id = next_conn.fetch_add(1, Ordering::Relaxed);
                        let reader = match stream.try_clone() {
                            Ok(r) => BufReader::new(r),
                            Err(_) => continue,
                        };
                        if let Ok(handle) = stream.try_clone() {
                            lock(&registry).insert(conn_id, handle);
                        }
                        let handler = self.handler.clone();
                        let registry = &registry;
                        let limits = &self.limits;
                        scope.spawn(move || {
                            let _slot = slot;
                            let _ = serve_connection_with(reader, stream, peer, handler, shutdown, limits);
                            lock(registry).remove(&conn_id);
                        });
                    }
                    Err(e) => {
                        consecutive_errors += 1;
                        if consecutive_errors > 50 {
                            break Err(ServerError::Transport(e.to_string()));
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            };
            // Unblock every connection reader so the scope can join.
            shutdown_all(&registry);
            // If we leave because of an error, still tell connections to stop.
            outcome
        });
        result
    }

    fn peer_allowed(&self, peer: &PeerIdentity, own_user: Option<&str>) -> bool {
        match &self.policy {
            // The transport already applied the DACL (administrators are allowed by design);
            // only the plain same-user policy can be re-checked here.
            AccessPolicy::CurrentUserOnly => match own_user {
                Some(me) => peer.user.is_empty() || peer.user == me,
                None => true,
            },
            AccessPolicy::UserSid(_) => true,
        }
    }
}

fn shutdown_all(registry: &Mutex<HashMap<u64, IpcStream>>) {
    // Streams of connections that already ended are removed by their threads; shut down the
    // rest. Loop because connections may finish (and deregister) while we iterate.
    let handles: Vec<IpcStream> = lock(registry).values().filter_map(|s| s.try_clone().ok()).collect();
    for h in handles {
        let _ = h.shutdown();
    }
}

/// Tell a connection it is not welcome (best effort) and close it.
fn refuse(mut stream: IpcStream, why: &str) {
    let _ = write_frame(
        &mut stream,
        &ReplyFrame { id: 0, reply: Reply::Error { error: ErrorBody::new(ErrorCode::Busy, why) } },
    );
    let _ = stream.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    struct Nothing;
    impl Handler for Nothing {
        fn handle(
            &self,
            _: &RequestContext,
            _: Request,
            _: &mut dyn EventSink,
        ) -> Result<Response, ErrorBody> {
            Ok(Response::Ok)
        }
    }

    /// A stream that never delivers a byte and reports a read timeout every few ms, like a
    /// socket with `set_read_timeout` and a silent peer.
    struct Silent {
        script: Vec<Vec<u8>>,
    }
    impl Read for Silent {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            unreachable!("only fill_buf is used")
        }
    }
    impl BufRead for Silent {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            std::thread::sleep(Duration::from_millis(5));
            match self.script.first() {
                Some(b) => Ok(b.as_slice()),
                None => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "tick")),
            }
        }
        fn consume(&mut self, amt: usize) {
            if let Some(b) = self.script.first_mut() {
                b.drain(..amt);
                if b.is_empty() {
                    self.script.remove(0);
                }
            }
        }
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn peer(user: &str, pid: u32) -> PeerIdentity {
        PeerIdentity { user: user.into(), pid: Some(pid) }
    }

    fn fast(handshake_ms: u64, idle_ms: u64) -> Limits {
        Limits {
            handshake_timeout: Duration::from_millis(handshake_ms),
            idle_timeout: Duration::from_millis(idle_ms),
            ..Limits::default()
        }
    }

    fn hello_line() -> Vec<u8> {
        let mut v = Vec::new();
        write_frame(
            &mut v,
            &RequestFrame {
                id: 1,
                request: Request::Hello {
                    client: "t".into(),
                    client_version: "0".into(),
                    proto: PROTO_VERSION,
                },
            },
        )
        .unwrap();
        v
    }

    #[test]
    fn a_connection_that_never_says_hello_is_dropped_at_the_handshake_timeout() {
        let out = Capture::default();
        let t = Instant::now();
        let r = serve_connection_with(
            Silent { script: vec![] },
            out.clone(),
            peer("u", 1),
            Arc::new(Nothing),
            &CancelToken::new(),
            &fast(120, 60_000),
        );
        assert!(r.is_ok(), "{r:?}");
        let took = t.elapsed();
        assert!(took >= Duration::from_millis(100) && took < Duration::from_secs(5), "{took:?}");
        let text = String::from_utf8(lock(&out.0).clone()).unwrap();
        assert!(text.contains("handshake"), "{text}");
    }

    #[test]
    fn a_half_sent_hello_does_not_survive_the_handshake_timeout() {
        // A slow-loris client: the start of a frame and then nothing.
        let mut line = hello_line();
        line.truncate(line.len() / 2);
        let r = serve_connection_with(
            Silent { script: vec![line] },
            Capture::default(),
            peer("u", 1),
            Arc::new(Nothing),
            &CancelToken::new(),
            &fast(120, 60_000),
        );
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    fn an_idle_connection_is_dropped_after_the_idle_timeout_but_a_busy_one_is_not() {
        // Idle: hello, then silence.
        let t = Instant::now();
        let r = serve_connection_with(
            Silent { script: vec![hello_line()] },
            Capture::default(),
            peer("u", 1),
            Arc::new(Nothing),
            &CancelToken::new(),
            &fast(5_000, 150),
        );
        assert!(r.is_ok(), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(5));

        // Busy: a request that is still running keeps the connection open past the idle limit.
        struct Slow;
        impl Handler for Slow {
            fn handle(
                &self,
                ctx: &RequestContext,
                _: Request,
                _: &mut dyn EventSink,
            ) -> Result<Response, ErrorBody> {
                std::thread::sleep(Duration::from_millis(500));
                assert!(!ctx.cancel.is_cancelled(), "the idle clock cancelled a running request");
                Ok(Response::Ok)
            }
        }
        let mut script = hello_line();
        write_frame(
            &mut script,
            &RequestFrame { id: 2, request: Request::Rescan(Default::default()) },
        )
        .unwrap();
        let out = Capture::default();
        let r = serve_connection_with(
            Silent { script: vec![script] },
            out.clone(),
            peer("u", 1),
            Arc::new(Slow),
            &CancelToken::new(),
            &fast(5_000, 150),
        );
        assert!(r.is_ok(), "{r:?}");
        let text = String::from_utf8(lock(&out.0).clone()).unwrap();
        assert!(text.contains("\"id\":2") && text.contains("\"ok\""), "request 2 never answered: {text}");
    }

    #[test]
    fn one_peer_cannot_hold_more_than_its_share_of_connections() {
        let lim = PeerLimiter::default();
        let a = peer("alice", 10);
        let b = peer("alice", 11);
        let s1 = lim.acquire(&a, 2).expect("first");
        let s2 = lim.acquire(&a, 2).expect("second");
        assert!(lim.acquire(&a, 2).is_none(), "third from the same peer must be refused");
        // another process of the same user, and another user, have their own budget
        assert!(lim.acquire(&b, 2).is_some());
        assert!(lim.acquire(&peer("bob", 10), 2).is_some());
        // a closed connection frees its slot
        drop(s1);
        assert!(lim.acquire(&a, 2).is_some());
        drop(s2);
    }
}
