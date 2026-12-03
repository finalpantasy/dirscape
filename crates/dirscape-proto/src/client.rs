//! Client side: the `Client` trait the CLI and UI program against, plus the IPC implementation.
//!
//! The CLI/UI fallback (no service running) implements the SAME trait in-process (an engine
//! behind `Client`), so command code never branches on "service or not".

use crate::dto::*;
use crate::message::*;
use crate::frame::{FrameError, read_frame, write_frame};
use dirscape_sys::ipc::{self, Endpoint};
use std::io::{BufRead, BufReader, Write};
use std::ops::ControlFlow;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("no service is listening ({0})")]
    NotRunning(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("server error: {0}")]
    Server(ErrorBody),
    #[error("unexpected response: {0}")]
    Unexpected(String),
    #[error("protocol version mismatch: server speaks {server}, client {client}")]
    ProtoMismatch { server: u32, client: u32 },
}

pub type ClientResult<T> = Result<T, ClientError>;

/// What the client says about itself in `Hello`.
#[derive(Clone, Debug)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

/// A connection (or in-process engine) that answers requests.
pub trait Client: Send {
    /// Send one request and return its terminal response (`Response::Ok` for a stream that
    /// ended with `End`). `on_event` receives every `Event` frame in order; returning
    /// `ControlFlow::Break` makes the client send `Cancel` and finish the call with
    /// `Err(Server(Cancelled))` or the terminal reply, whichever the server produces.
    fn call(
        &mut self,
        request: Request,
        on_event: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> ClientResult<Response>;

    // ---- typed helpers (provided) ---------------------------------------------------------

    fn call_plain(&mut self, request: Request) -> ClientResult<Response> {
        self.call(request, &mut |_| ControlFlow::Continue(()))
    }

    fn status(&mut self) -> ClientResult<StatusResponse> {
        match self.call_plain(Request::Status)? {
            Response::Status(r) => Ok(r),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }
    fn search(&mut self, req: SearchRequest) -> ClientResult<SearchResponse> {
        match self.call_plain(Request::Search(req))? {
            Response::Search(r) => Ok(r),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }
    fn top(&mut self, req: TopRequest) -> ClientResult<TopResponse> {
        match self.call_plain(Request::Top(req))? {
            Response::Top(r) => Ok(r),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }
    fn tree(&mut self, req: TreeRequest) -> ClientResult<TreeResponse> {
        match self.call_plain(Request::Tree(req))? {
            Response::Tree(r) => Ok(r),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }
    fn diff(&mut self, req: DiffRequest) -> ClientResult<DiffResponse> {
        match self.call_plain(Request::Diff(req))? {
            Response::Diff(r) => Ok(r),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }
    fn timeline(&mut self, req: TimelineRequest) -> ClientResult<TimelineResponse> {
        match self.call_plain(Request::Timeline(req))? {
            Response::Timeline(r) => Ok(r),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }
    fn dupes(
        &mut self,
        req: DupesRequest,
        on_progress: &mut dyn FnMut(ProgressDto),
    ) -> ClientResult<DupesResponse> {
        let mut sink = |e: Event| {
            if let Event::Progress(p) = e {
                on_progress(p);
            }
            ControlFlow::Continue(())
        };
        match self.call(Request::Dupes(req), &mut sink)? {
            Response::Dupes(r) => Ok(r),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }
    fn cleanup(&mut self, req: CleanupRequest) -> ClientResult<CleanupResponse> {
        match self.call_plain(Request::Cleanup(req))? {
            Response::Cleanup(r) => Ok(r),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }
    fn rescan(&mut self, req: RescanRequest) -> ClientResult<u64> {
        match self.call_plain(Request::Rescan(req))? {
            Response::RescanStarted { job } => Ok(job),
            other => Err(ClientError::Unexpected(format!("{other:?}"))),
        }
    }
    /// Stream write events until `on_write` returns `Break` (then the subscription is cancelled).
    fn watch(
        &mut self,
        filter: LiveFilter,
        on_write: &mut dyn FnMut(WriteEventDto) -> ControlFlow<()>,
    ) -> ClientResult<()> {
        let mut sink = |e: Event| match e {
            Event::Write(w) => on_write(w),
            Event::Progress(_) => ControlFlow::Continue(()),
        };
        match self.call(Request::LiveFeedSubscribe { filter }, &mut sink) {
            Ok(_) => Ok(()),
            Err(ClientError::Server(e)) if e.code == ErrorCode::Cancelled => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Boxed clients (what the CLI holds after choosing service or in-process engine).
impl<C: Client + ?Sized> Client for Box<C> {
    fn call(
        &mut self,
        request: Request,
        on_event: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> ClientResult<Response> {
        (**self).call(request, on_event)
    }
}

/// Client over a byte-stream transport (`dirscape-sys::ipc`, or any reader/writer pair).
pub struct IpcClient {
    reader: Box<dyn BufRead + Send>,
    writer: Box<dyn Write + Send>,
    next_id: u64,
    hello: Response,
    endpoint: Option<Endpoint>,
}

impl IpcClient {
    /// Connect and perform the `Hello` handshake. `ClientError::NotRunning` when nothing
    /// listens (the caller then starts its in-process engine). Fails fast; retries only a busy
    /// pipe, for at most `timeout`.
    pub fn connect(
        endpoint: &Endpoint,
        info: &ClientInfo,
        timeout: Duration,
    ) -> ClientResult<IpcClient> {
        let stream = ipc::connect(endpoint, timeout).map_err(|e| match &e {
            dirscape_sys::SysError::Io(io)
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                ClientError::NotRunning(format!("{}: {e}", endpoint.display()))
            }
            _ => ClientError::Transport(format!("{}: {e}", endpoint.display())),
        })?;
        // Bound the handshake so a wedged server cannot hang the CLI.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let read_half = stream.try_clone().map_err(|e| ClientError::Transport(e.to_string()))?;
        let control = stream.try_clone().map_err(|e| ClientError::Transport(e.to_string()))?;
        let mut client = IpcClient::over(BufReader::new(read_half), stream, info)?;
        client.endpoint = Some(endpoint.clone());
        // Back to blocking reads for the life of the connection (streams can idle).
        let _ = control.set_read_timeout(None);
        Ok(client)
    }

    /// Handshake over any reader/writer pair (in-memory pipes in tests, or a transport the
    /// caller opened itself).
    pub fn over<R, W>(reader: R, writer: W, info: &ClientInfo) -> ClientResult<IpcClient>
    where
        R: BufRead + Send + 'static,
        W: Write + Send + 'static,
    {
        let mut reader: Box<dyn BufRead + Send> = Box::new(reader);
        let mut writer: Box<dyn Write + Send> = Box::new(writer);
        let hello_req = RequestFrame {
            id: 1,
            request: Request::Hello {
                client: info.name.clone(),
                client_version: info.version.clone(),
                proto: PROTO_VERSION,
            },
        };
        write_frame(&mut writer, &hello_req).map_err(frame_err)?;
        let hello = loop {
            let frame: ReplyFrame = read_frame(&mut reader)
                .map_err(frame_err)?
                .ok_or_else(|| ClientError::Transport("connection closed during handshake".into()))?;
            match frame.reply {
                Reply::Response { response: r @ Response::Hello { .. } } => break r,
                Reply::Error { error } => {
                    return Err(match error.code {
                        ErrorCode::ProtoMismatch => {
                            ClientError::ProtoMismatch { server: 0, client: PROTO_VERSION }
                        }
                        _ => ClientError::Server(error),
                    });
                }
                _ => continue,
            }
        };
        if let Response::Hello { proto, .. } = &hello {
            if *proto != PROTO_VERSION {
                return Err(ClientError::ProtoMismatch { server: *proto, client: PROTO_VERSION });
            }
        }
        Ok(IpcClient { reader, writer, next_id: 2, hello, endpoint: None })
    }

    /// The server's `Hello` answer.
    pub fn server_hello(&self) -> &Response {
        &self.hello
    }

    /// Where this client connected (`None` for a client built with [`over`](Self::over)).
    pub fn endpoint(&self) -> Option<&Endpoint> {
        self.endpoint.as_ref()
    }

    fn fresh_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = if self.next_id == u64::MAX { 2 } else { self.next_id + 1 };
        id
    }
}

fn frame_err(e: FrameError) -> ClientError {
    ClientError::Transport(e.to_string())
}

impl Client for IpcClient {
    fn call(
        &mut self,
        request: Request,
        on_event: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> ClientResult<Response> {
        let id = self.fresh_id();
        write_frame(&mut self.writer, &RequestFrame { id, request }).map_err(frame_err)?;
        let mut cancel_sent = false;
        loop {
            let frame: ReplyFrame = read_frame(&mut self.reader)
                .map_err(frame_err)?
                .ok_or_else(|| ClientError::Transport("connection closed by the server".into()))?;
            if frame.id != id {
                // id 0 carries connection-level errors (malformed frame, denied).
                if frame.id == 0 {
                    if let Reply::Error { error } = frame.reply {
                        return Err(ClientError::Server(error));
                    }
                }
                // Anything else is a late reply of an earlier (cancelled) call; ignore it.
                continue;
            }
            match frame.reply {
                Reply::Event { event } => {
                    if !cancel_sent && on_event(event).is_break() {
                        cancel_sent = true;
                        let cancel_id = self.fresh_id();
                        write_frame(
                            &mut self.writer,
                            &RequestFrame { id: cancel_id, request: Request::Cancel { target: id } },
                        )
                        .map_err(frame_err)?;
                    }
                }
                // `Subscribed` opens a stream; the terminal frame is `End` or `Error`.
                Reply::Response { response: Response::Subscribed } => continue,
                Reply::Response { response } => return Ok(response),
                Reply::End => return Ok(Response::Ok),
                Reply::Error { error } => return Err(ClientError::Server(error)),
            }
        }
    }
}
