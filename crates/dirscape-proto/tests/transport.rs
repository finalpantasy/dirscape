//! Protocol round trips: the same scenarios over in-memory pipes and over the real OS transport
//! (`dirscape_sys::ipc`: named pipe on Windows, Unix socket elsewhere).

use dirscape_core::CancelToken;
use dirscape_proto::pipe::duplex;
use dirscape_proto::*;
use dirscape_sys::ipc::{AccessPolicy, Endpoint, PeerIdentity};
use std::io::BufReader;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Default)]
struct TestHandler {
    live_started: AtomicUsize,
}

fn node(path: &str) -> NodeDto {
    NodeDto { volume: 1, path: path.into(), name: path.into(), logical: 7, ..Default::default() }
}

impl Handler for TestHandler {
    fn handle(
        &self,
        ctx: &RequestContext,
        request: Request,
        events: &mut dyn EventSink,
    ) -> Result<Response, ErrorBody> {
        match request {
            Request::Search(s) if s.query == "boom" => panic!("handler bug"),
            Request::Search(s) if s.query == "bad(" => Err(ErrorBody {
                code: ErrorCode::ParseError,
                message: "unbalanced".into(),
                pos: Some(3),
            }),
            Request::Search(s) => Ok(Response::Search(SearchResponse {
                hits: (0..s.limit.min(3)).map(|i| node(&format!("{}-{i}", s.query))).collect(),
                total_matches: 3,
                elapsed_us: 1,
            })),
            Request::Dupes(_) => {
                for done in 1..=3 {
                    events
                        .send(Event::Progress(ProgressDto {
                            stage: "hash".into(),
                            done,
                            total: Some(3),
                            message: String::new(),
                        }))
                        .map_err(|_| ErrorBody::new(ErrorCode::Cancelled, "gone"))?;
                }
                Ok(Response::Dupes(DupesResponse { complete: true, ..Default::default() }))
            }
            Request::LiveFeedSubscribe { .. } => {
                self.live_started.fetch_add(1, Ordering::SeqCst);
                let mut n = 0i64;
                while !ctx.cancel.is_cancelled() {
                    n += 1;
                    let ev = Event::Write(WriteEventDto {
                        at: n,
                        kind: WriteKind::Written,
                        path: format!("/f{n}"),
                        bytes: 1,
                        bytes_per_sec: 0.0,
                        pid: None,
                        process: None,
                    });
                    if events.send(ev).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(Response::Ok)
            }
            Request::Rescan(_) => {
                // Blocks until cancelled, to exercise Cancel routing.
                while !ctx.cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(ErrorBody::new(ErrorCode::Cancelled, "cancelled"))
            }
            Request::Shutdown => Ok(Response::Ok),
            _ => Err(ErrorBody::new(ErrorCode::Unsupported, "not in the test handler")),
        }
    }
}

fn info() -> ClientInfo {
    ClientInfo { name: "test".into(), version: "0".into() }
}

fn scenarios(client: &mut dyn Client, handler: &TestHandler) {
    // plain request
    let r = client.search(SearchRequest::new("abc")).unwrap();
    assert_eq!(r.hits.len(), 3);
    assert_eq!(r.hits[1].path, "abc-1");
    assert_eq!(r.total_matches, 3);

    // error with position
    match client.search(SearchRequest::new("bad(")) {
        Err(ClientError::Server(e)) => {
            assert_eq!(e.code, ErrorCode::ParseError);
            assert_eq!(e.pos, Some(3));
        }
        other => panic!("{other:?}"),
    }

    // a panicking handler becomes an internal error and the connection survives
    match client.search(SearchRequest::new("boom")) {
        Err(ClientError::Server(e)) => assert_eq!(e.code, ErrorCode::Internal),
        other => panic!("{other:?}"),
    }
    assert!(client.search(SearchRequest::new("after")).is_ok());

    // unsupported request kinds pass through as errors
    match client.status() {
        Err(ClientError::Server(e)) => assert_eq!(e.code, ErrorCode::Unsupported),
        other => panic!("{other:?}"),
    }

    // progress events precede the terminal response
    let mut seen = Vec::new();
    let d = client
        .dupes(
            DupesRequest { paths: vec![], min_size: 1, max_groups: 1, keep: None },
            &mut |p| seen.push(p.done),
        )
        .unwrap();
    assert!(d.complete);
    assert_eq!(seen, vec![1, 2, 3]);

    // live feed: stream, then stop from the callback
    let mut got = 0;
    client
        .watch(LiveFilter::default(), &mut |w| {
            got += 1;
            assert_eq!(w.kind, WriteKind::Written);
            if got == 5 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        })
        .unwrap();
    assert_eq!(got, 5);
    assert!(handler.live_started.load(Ordering::SeqCst) >= 1);

    // the connection is still usable after a cancelled stream
    assert!(client.search(SearchRequest::new("again")).is_ok());

    // cancelling a blocking request from the event callback is not possible (no events), so
    // use the raw protocol for that in `cancel_routes_to_the_right_request`.
}

#[test]
fn round_trip_over_memory_pipes() {
    let handler = Arc::new(TestHandler::default());
    let (cr, cw, sr, sw) = duplex();
    let shutdown = CancelToken::new();
    std::thread::scope(|s| {
        let h = handler.clone();
        let sd = shutdown.clone();
        let server = s.spawn(move || {
            serve_connection(
                BufReader::new(sr),
                sw,
                PeerIdentity { user: "me".into(), pid: None },
                h,
                &sd,
            )
        });
        let mut client = IpcClient::over(BufReader::new(cr), cw, &info()).unwrap();
        match client.server_hello() {
            Response::Hello { proto, .. } => assert_eq!(*proto, PROTO_VERSION),
            other => panic!("{other:?}"),
        }
        scenarios(&mut client, &handler);
        drop(client); // closes the pipes: the server loop sees EOF
        server.join().unwrap().unwrap();
    });
}

#[test]
fn round_trip_over_the_os_transport() {
    let tmp = tempfile::tempdir().unwrap();
    let endpoint = test_endpoint(tmp.path());
    let handler = Arc::new(TestHandler::default());
    let server = Server::new(handler.clone(), endpoint.clone(), AccessPolicy::CurrentUserOnly);
    let shutdown = CancelToken::new();
    std::thread::scope(|s| {
        let sd = shutdown.clone();
        let srv = s.spawn(move || server.run(&sd));
        let mut client = connect_with_retry(&endpoint);
        scenarios(&mut client, &handler);

        // two clients at once, each with its own request ids
        let mut second = connect_with_retry(&endpoint);
        assert!(second.search(SearchRequest::new("two")).is_ok());
        assert!(client.search(SearchRequest::new("one")).is_ok());

        // the service can be told to stop
        assert!(matches!(client.call_plain(Request::Shutdown), Ok(Response::Ok)));
        drop(second);
        drop(client);
        shutdown.cancel();
        srv.join().unwrap().unwrap();
    });
}

#[test]
fn nothing_listening_is_not_running() {
    let tmp = tempfile::tempdir().unwrap();
    let endpoint = test_endpoint(tmp.path());
    match IpcClient::connect(&endpoint, &info(), Duration::from_millis(200)) {
        Err(ClientError::NotRunning(_)) => {}
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("connected to nothing"),
    }
}

#[test]
fn cancel_routes_to_the_right_request_and_bad_frames_are_survivable() {
    use std::io::Write;
    let handler = Arc::new(TestHandler::default());
    let (cr, mut cw, sr, sw) = duplex();
    let shutdown = CancelToken::new();
    std::thread::scope(|s| {
        let h = handler.clone();
        let sd = shutdown.clone();
        let server = s.spawn(move || {
            serve_connection(
                BufReader::new(sr),
                sw,
                PeerIdentity { user: "me".into(), pid: None },
                h,
                &sd,
            )
        });
        let mut reader = BufReader::new(cr);
        let send = |w: &mut dirscape_proto::pipe::PipeWriter, f: &RequestFrame| {
            write_frame(w, f).unwrap();
        };
        send(
            &mut cw,
            &RequestFrame {
                id: 1,
                request: Request::Hello { client: "t".into(), client_version: "0".into(), proto: 1 },
            },
        );
        let hello: ReplyFrame = read_frame(&mut reader).unwrap().unwrap();
        assert!(matches!(hello.reply, Reply::Response { response: Response::Hello { .. } }));

        // garbage, then a blocking request, then more work while it blocks
        cw.write_all(b"this is not json\n").unwrap();
        let bad: ReplyFrame = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(bad.id, 0);
        assert!(matches!(bad.reply, Reply::Error { error } if error.code == ErrorCode::BadRequest));

        send(&mut cw, &RequestFrame { id: 5, request: Request::Rescan(RescanRequest::default()) });
        send(&mut cw, &RequestFrame { id: 6, request: Request::Search(SearchRequest::new("q")) });
        let mut saw6 = false;
        while !saw6 {
            let f: ReplyFrame = read_frame(&mut reader).unwrap().unwrap();
            assert_ne!(f.id, 5, "the blocked request must not have answered yet");
            if f.id == 6 {
                assert!(matches!(f.reply, Reply::Response { response: Response::Search(_) }));
                saw6 = true;
            }
        }
        // duplicate in-flight id is refused
        send(&mut cw, &RequestFrame { id: 5, request: Request::Status });
        let dup: ReplyFrame = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(dup.id, 5);
        assert!(matches!(dup.reply, Reply::Error { error } if error.code == ErrorCode::BadRequest));

        send(&mut cw, &RequestFrame { id: 7, request: Request::Cancel { target: 5 } });
        let mut cancelled = false;
        let mut cancel_ack = false;
        while !(cancelled && cancel_ack) {
            let f: ReplyFrame = read_frame(&mut reader).unwrap().unwrap();
            match (f.id, f.reply) {
                (5, Reply::Error { error }) => {
                    assert_eq!(error.code, ErrorCode::Cancelled);
                    cancelled = true;
                }
                (7, Reply::Response { response: Response::Ok }) => cancel_ack = true,
                other => panic!("{other:?}"),
            }
        }
        drop(cw);
        server.join().unwrap().unwrap();
    });
}

#[test]
fn first_frame_must_be_hello_and_versions_must_match() {
    let handler = Arc::new(TestHandler::default());

    // wrong protocol version
    let (cr, mut cw, sr, sw) = duplex();
    let shutdown = CancelToken::new();
    std::thread::scope(|s| {
        let h = handler.clone();
        let sd = shutdown.clone();
        let server = s.spawn(move || {
            serve_connection(
                BufReader::new(sr),
                sw,
                PeerIdentity { user: "me".into(), pid: None },
                h,
                &sd,
            )
        });
        write_frame(
            &mut cw,
            &RequestFrame {
                id: 1,
                request: Request::Hello { client: "t".into(), client_version: "0".into(), proto: 99 },
            },
        )
        .unwrap();
        let mut reader = BufReader::new(cr);
        let f: ReplyFrame = read_frame(&mut reader).unwrap().unwrap();
        assert!(matches!(f.reply, Reply::Error { error } if error.code == ErrorCode::ProtoMismatch));
        server.join().unwrap().unwrap();
    });

    // not a hello
    let (cr, mut cw, sr, sw) = duplex();
    std::thread::scope(|s| {
        let h = handler.clone();
        let sd = shutdown.clone();
        let server = s.spawn(move || {
            serve_connection(
                BufReader::new(sr),
                sw,
                PeerIdentity { user: "me".into(), pid: None },
                h,
                &sd,
            )
        });
        write_frame(&mut cw, &RequestFrame { id: 1, request: Request::Status }).unwrap();
        let mut reader = BufReader::new(cr);
        let f: ReplyFrame = read_frame(&mut reader).unwrap().unwrap();
        assert!(matches!(f.reply, Reply::Error { error } if error.code == ErrorCode::BadRequest));
        server.join().unwrap().unwrap();
    });
}

#[test]
fn in_process_client_matches_the_wire_client() {
    let handler = Arc::new(TestHandler::default());
    let mut client = InProcessClient::new(handler.clone());
    scenarios_in_process(&mut client, &handler);
}

fn scenarios_in_process(client: &mut dyn Client, handler: &TestHandler) {
    // The in-process path has no panic isolation and no wire; run the same scenarios minus the
    // panicking one.
    let r = client.search(SearchRequest::new("abc")).unwrap();
    assert_eq!(r.hits.len(), 3);
    let mut seen = Vec::new();
    client
        .dupes(
            DupesRequest { paths: vec![], min_size: 1, max_groups: 1, keep: None },
            &mut |p| seen.push(p.done),
        )
        .unwrap();
    assert_eq!(seen, vec![1, 2, 3]);
    let mut got = 0;
    client
        .watch(LiveFilter::default(), &mut |_| {
            got += 1;
            if got == 3 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        })
        .unwrap();
    assert_eq!(got, 3);
    assert!(handler.live_started.load(Ordering::SeqCst) >= 1);
}

// ---- helpers ---------------------------------------------------------------------------------

fn test_endpoint(dir: &std::path::Path) -> Endpoint {
    #[cfg(windows)]
    {
        use std::sync::atomic::AtomicU32;
        static N: AtomicU32 = AtomicU32::new(0);
        let _ = dir;
        Endpoint::NamedPipe(format!(
            r"\\.\pipe\dirscape-proto-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ))
    }
    #[cfg(not(windows))]
    {
        Endpoint::UnixSocket(dir.join("t.sock"))
    }
}

fn connect_with_retry(endpoint: &Endpoint) -> IpcClient {
    let start = std::time::Instant::now();
    loop {
        match IpcClient::connect(endpoint, &info(), Duration::from_secs(2)) {
            Ok(c) => return c,
            Err(ClientError::NotRunning(_)) if start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("connect failed: {e}"),
        }
    }
}

// ---- connection limits (finding 11) -------------------------------------------------------------

use dirscape_sys::ipc::{self, IpcStream};
use std::io::Write;

fn short_limits(handshake_ms: u64, idle_ms: u64, per_peer: usize) -> Limits {
    Limits {
        handshake_timeout: Duration::from_millis(handshake_ms),
        idle_timeout: Duration::from_millis(idle_ms),
        max_per_peer: per_peer,
        max_total: 64,
        poll: Duration::from_millis(20),
    }
}

fn with_server(limits: Limits, f: impl FnOnce(&Endpoint)) {
    let tmp = tempfile::tempdir().unwrap();
    let endpoint = test_endpoint(tmp.path());
    let handler = Arc::new(TestHandler::default());
    let server =
        Server::new(handler, endpoint.clone(), AccessPolicy::CurrentUserOnly).with_limits(limits);
    let shutdown = CancelToken::new();
    std::thread::scope(|s| {
        let sd = shutdown.clone();
        let srv = s.spawn(move || server.run(&sd));
        drop(connect_with_retry(&endpoint)); // wait until it listens
        std::thread::sleep(Duration::from_millis(150)); // let the probe's slot be released
        f(&endpoint);
        shutdown.cancel();
        srv.join().unwrap().unwrap();
    });
}

fn raw(endpoint: &Endpoint) -> (std::io::BufReader<IpcStream>, IpcStream) {
    let s = ipc::connect(endpoint, Duration::from_secs(2)).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    (std::io::BufReader::new(s.try_clone().unwrap()), s)
}

fn hello_bytes() -> Vec<u8> {
    let mut v = Vec::new();
    write_frame(
        &mut v,
        &RequestFrame {
            id: 1,
            request: Request::Hello {
                client: "raw".into(),
                client_version: "0".into(),
                proto: PROTO_VERSION,
            },
        },
    )
    .unwrap();
    v
}

/// Read replies until the server closes the connection or `within` passes. `Some(frames)` = it
/// closed; `None` = it is still open.
fn until_closed(r: &mut std::io::BufReader<IpcStream>, within: Duration) -> Option<Vec<ReplyFrame>> {
    let start = std::time::Instant::now();
    let mut got = Vec::new();
    while start.elapsed() < within {
        match read_frame::<_, ReplyFrame>(r) {
            Ok(None) => return Some(got),
            Ok(Some(f)) => got.push(f),
            Err(FrameError::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {}
            Err(_) => return Some(got),
        }
    }
    None
}

#[test]
fn a_silent_client_is_cut_off_at_the_handshake_timeout() {
    with_server(short_limits(300, 60_000, 16), |ep| {
        let (mut r, _w) = raw(ep);
        let frames = until_closed(&mut r, Duration::from_secs(5)).expect("server held a silent connection open");
        assert!(frames.iter().any(|f| matches!(&f.reply, Reply::Error { error } if error.code == ErrorCode::BadRequest)));
    });
}

#[test]
fn a_hello_trickled_in_slowly_still_completes_within_the_handshake_timeout() {
    with_server(short_limits(3_000, 60_000, 16), |ep| {
        let (mut r, mut w) = raw(ep);
        let bytes = hello_bytes();
        let (a, b) = bytes.split_at(bytes.len() / 2);
        w.write_all(a).unwrap();
        w.flush().unwrap();
        std::thread::sleep(Duration::from_millis(200)); // several poll ticks in the middle of a frame
        w.write_all(b).unwrap();
        w.flush().unwrap();
        let start = std::time::Instant::now();
        loop {
            match read_frame::<_, ReplyFrame>(&mut r) {
                Ok(Some(f)) => {
                    assert!(matches!(f.reply, Reply::Response { response: Response::Hello { .. } }), "{f:?}");
                    break;
                }
                Ok(None) => panic!("closed before answering the hello"),
                Err(FrameError::Io(e)) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
                    assert!(start.elapsed() < Duration::from_secs(5), "no hello answer");
                }
                Err(e) => panic!("{e}"),
            }
        }
    });
}

#[test]
fn an_idle_connection_is_closed_but_a_subscription_is_kept() {
    with_server(short_limits(3_000, 400, 16), |ep| {
        // idle after the handshake: closed
        let (mut r, mut w) = raw(ep);
        w.write_all(&hello_bytes()).unwrap();
        let frames = until_closed(&mut r, Duration::from_secs(5)).expect("idle connection stayed open");
        assert!(frames.iter().any(|f| matches!(f.reply, Reply::Response { response: Response::Hello { .. } })));

        // subscribed: events keep it alive well past the idle limit
        let (mut r, mut w) = raw(ep);
        w.write_all(&hello_bytes()).unwrap();
        write_frame(
            &mut w,
            &RequestFrame { id: 2, request: Request::LiveFeedSubscribe { filter: Default::default() } },
        )
        .unwrap();
        w.flush().unwrap();
        assert!(until_closed(&mut r, Duration::from_millis(1_500)).is_none(), "a live subscription was idled out");
    });
}

#[test]
fn a_peer_over_its_connection_cap_is_refused_and_a_closed_one_frees_a_slot() {
    with_server(short_limits(3_000, 60_000, 2), |ep| {
        let a = connect_with_retry(ep);
        let b = connect_with_retry(ep);
        // the third connection from the same process is turned away with a Busy error
        let (mut r, _w) = raw(ep);
        let frames = until_closed(&mut r, Duration::from_secs(5)).expect("over-cap connection was kept open");
        assert!(
            frames.iter().any(|f| matches!(&f.reply, Reply::Error { error } if error.code == ErrorCode::Busy)),
            "{frames:?}"
        );
        // the two that were admitted still work
        let mut a = a;
        assert!(a.search(SearchRequest::new("x")).is_ok());
        drop(b);
        // once one closes, a new connection is admitted again
        let start = std::time::Instant::now();
        loop {
            let (mut r, mut w) = raw(ep);
            w.write_all(&hello_bytes()).unwrap();
            match until_closed(&mut r, Duration::from_millis(300)) {
                None => break, // stays open: admitted
                Some(_) if start.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(50)),
                Some(f) => panic!("slot never freed: {f:?}"),
            }
        }
    });
}
