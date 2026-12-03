//! Dirscape wire protocol. Owner: svc-cli agent.
//!
//! * [`dto`]     result/request data types shared by service, CLI `--json`, MCP, UI, history, tools
//! * [`message`] `Request` / `Response` / `Event` / `Reply` and the frame envelopes
//! * [`frame`]   JSON-lines framing (implemented)
//! * [`client`]  `Client` trait + `IpcClient`
//! * [`server`]  `Handler` trait + `Server`
//! * [`inproc`]  `Client` over a `Handler` in the same process (CLI/UI fallback)
//! * [`pipe`]    in-memory duplex byte pipes (tests, embedding)

pub mod client;
pub mod dto;
pub mod frame;
pub mod inproc;
pub mod message;
pub mod pipe;
pub mod server;

pub use client::{Client, ClientError, ClientInfo, ClientResult, IpcClient};
pub use dto::*;
pub use inproc::InProcessClient;
pub use frame::{FrameError, read_frame, write_frame};
pub use message::{
    ErrorBody, ErrorCode, Event, MAX_FRAME_BYTES, PROTO_VERSION, Reply, ReplyFrame, Request,
    RequestFrame, Response,
};
pub use server::{
    EventSink, HANDSHAKE_TIMEOUT, Handler, IDLE_TIMEOUT, Limits, MAX_CONNECTIONS_PER_PEER, RequestContext,
    Server, ServerError, serve_connection, serve_connection_with,
};
