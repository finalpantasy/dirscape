//! Request / response / event messages and the frame envelopes.
//!
//! Wire format: one JSON object per line (`\n`-terminated UTF-8, no embedded newlines, at most
//! `MAX_FRAME_BYTES`). Client sends `RequestFrame`, server answers with `ReplyFrame`s carrying
//! the same `id`.
//!
//! Conversation rules:
//! 1. The first frame on a connection MUST be `Request::Hello`. The server answers
//!    `Response::Hello`, or `Error{ProtoMismatch}` and closes if `proto` majors differ.
//! 2. Every request gets exactly ONE terminal reply: `Response`, `Error`, or `End`.
//!    Streaming requests (`LiveFeedSubscribe`, and long jobs that report progress: `Dupes`,
//!    `Cleanup`, `Rescan`) may send any number of `Event` frames first.
//! 3. `LiveFeedSubscribe` replies `Response::Subscribed`, then `Event::Write` frames, until the
//!    client sends `Request::Cancel { target: <that id> }` or disconnects; the server then
//!    replies `End` for the subscription's id.
//! 4. Requests may be pipelined; replies for different ids may interleave. Replies for one id
//!    are in order.
//! 5. A malformed frame gets `Error{BadRequest}` with id 0 and the connection stays open;
//!    three in a row close it.

use crate::dto::*;
use serde::{Deserialize, Serialize};

/// Protocol version. Bump the major on breaking changes; clients and servers refuse to talk
/// across majors. Minor changes are additive (new optional fields, new request kinds that old
/// servers answer with `Error{Unsupported}`).
pub const PROTO_VERSION: u32 = 1;

/// Largest accepted frame (one line), bytes.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestFrame {
    /// Chosen by the client, unique per connection among in-flight requests. Not 0.
    pub id: u64,
    pub request: Request,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplyFrame {
    pub id: u64,
    pub reply: Reply,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    Response {
        response: Response,
    },
    Event {
        event: Event,
    },
    /// Terminal frame of a stream.
    End,
    Error {
        error: ErrorBody,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Hello {
        client: String,
        client_version: String,
        proto: u32,
    },
    Status,
    Search(SearchRequest),
    Top(TopRequest),
    Tree(TreeRequest),
    Diff(DiffRequest),
    Timeline(TimelineRequest),
    Dupes(DupesRequest),
    Cleanup(CleanupRequest),
    LiveFeedSubscribe {
        filter: LiveFilter,
    },
    Rescan(RescanRequest),
    /// Cancel an in-flight request (job or subscription) by its request id.
    Cancel {
        target: u64,
    },
    /// Ask the service to exit cleanly (same user only).
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello {
        server: String,
        server_version: String,
        proto: u32,
        pid: u32,
    },
    Status(StatusResponse),
    Search(SearchResponse),
    Top(TopResponse),
    Tree(TreeResponse),
    Diff(DiffResponse),
    Timeline(TimelineResponse),
    Dupes(DupesResponse),
    Cleanup(CleanupResponse),
    Subscribed,
    /// Rescan accepted; `job` matches `JobStatus::id` in `Status`.
    RescanStarted {
        job: u64,
    },
    /// Generic success (Cancel, Shutdown).
    Ok,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Write(WriteEventDto),
    Progress(ProgressDto),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Malformed frame or invalid arguments.
    BadRequest,
    /// The query text failed to parse (`ErrorBody::pos` is set).
    ParseError,
    NotFound,
    ProtoMismatch,
    /// Too many requests in flight / index still building and the request needs it.
    Busy,
    Cancelled,
    /// Needs a feature this platform/service does not have (e.g. write feed without ETW).
    Unsupported,
    /// The caller is not the service's user.
    Denied,
    /// The service has no index for that path (not indexed or still scanning).
    Unavailable,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    /// Character offset for `ParseError`.
    #[serde(default)]
    pub pos: Option<usize>,
}

impl ErrorBody {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        ErrorBody { code, message: message.into(), pos: None }
    }
}

impl std::fmt::Display for ErrorBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt<T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(v: T) {
        let s = serde_json::to_string(&v).unwrap();
        assert!(!s.contains('\n'));
        let back: T = serde_json::from_str(&s).unwrap_or_else(|e| panic!("{e}: {s}"));
        assert_eq!(back, v, "{s}");
    }

    #[test]
    fn every_request_round_trips() {
        let reqs = vec![
            Request::Hello {
                client: "ds".into(),
                client_version: "0.1.0".into(),
                proto: PROTO_VERSION,
            },
            Request::Status,
            Request::Search(SearchRequest::new("a b")),
            Request::Top(serde_json::from_str("{}").unwrap()),
            Request::Tree(serde_json::from_str("{}").unwrap()),
            Request::Diff(DiffRequest {
                since: TimePoint::Ago { seconds: 604800 },
                until: TimePoint::Now,
                path: Some(r"C:\dev".into()),
                limit: 10,
                by: SizeBasis::Allocated,
            }),
            Request::Timeline(TimelineRequest {
                path: None,
                from: TimePoint::At { micros: 5 },
                to: TimePoint::Now,
                max_points: 50,
            }),
            Request::Dupes(DupesRequest {
                paths: vec!["/x".into()],
                min_size: 1,
                max_groups: 5,
                keep: Some(KeepRule::InFolder { path: "/keep".into() }),
            }),
            Request::Cleanup(CleanupRequest {
                max_safety: Some(Safety::Rebuildable),
                ..Default::default()
            }),
            Request::LiveFeedSubscribe { filter: LiveFilter::default() },
            Request::Rescan(RescanRequest::default()),
            Request::Cancel { target: 9 },
            Request::Shutdown,
        ];
        for r in reqs {
            rt(RequestFrame { id: 1, request: r });
        }
    }

    #[test]
    fn every_response_round_trips() {
        let node = NodeDto {
            volume: 1,
            path: "/a".into(),
            name: "a".into(),
            is_dir: true,
            ..Default::default()
        };
        let vol = VolumeStatus {
            id: 1,
            key: "c".into(),
            root: "C:\\".into(),
            label: "".into(),
            fs: "Ntfs".into(),
            state: VolumeState::Scanning { entries: 3, bytes: 4 },
            entries: 1,
            logical: 2,
            allocated: 3,
            total_bytes: 4,
            free_bytes: 5,
            scanner: "Walk".into(),
            feed: "None".into(),
            last_scan_at: 0,
            last_change_at: 0,
            skipped: 0,
        };
        let resps = vec![
            Response::Hello {
                server: "svc".into(),
                server_version: "0.1.0".into(),
                proto: 1,
                pid: 4,
            },
            Response::Status(StatusResponse {
                version: "0.1.0".into(),
                proto: 1,
                pid: 1,
                uptime_secs: 2,
                elevated: false,
                volumes: vec![vol],
                jobs: vec![],
                memory_bytes: 0,
                write_attribution: String::new(),
            }),
            Response::Search(SearchResponse {
                hits: vec![node.clone()],
                total_matches: 1,
                elapsed_us: 3,
            }),
            Response::Top(TopResponse {
                scope: Some(node.clone()),
                items: vec![node.clone()],
                elapsed_us: 1,
            }),
            Response::Tree(TreeResponse {
                root: TreeNode {
                    node: node.clone(),
                    children: vec![TreeNode::default()],
                    ..Default::default()
                },
                elapsed_us: 1,
            }),
            Response::Diff(DiffResponse {
                from: SnapshotRef { id: "1".into(), at: 1 },
                to: SnapshotRef { id: "live".into(), at: 2 },
                entries: vec![DiffEntry {
                    path: "/a".into(),
                    kind: DiffKind::Grew,
                    before_logical: 1,
                    after_logical: 2,
                    before_allocated: 1,
                    after_allocated: 2,
                    before_files: 0,
                    after_files: 0,
                }],
                net_logical: -5,
                net_allocated: 7,
                truncated: false,
                estimated: false,
            }),
            Response::Timeline(TimelineResponse {
                path: "/".into(),
                points: vec![TimelinePoint { at: 1, logical: 2, allocated: 3, files: 4 }],
            }),
            Response::Dupes(DupesResponse {
                groups: vec![DupeGroup {
                    size: 10,
                    hash: "ab".into(),
                    files: vec![DupeFile { volume: 1, path: "/a".into(), modified: 0 }],
                    wasted_bytes: 10,
                    suggested_keep: Some(0),
                }],
                complete: true,
                ..Default::default()
            }),
            Response::Cleanup(CleanupResponse {
                findings: vec![CleanupFinding {
                    detector: "rust-target".into(),
                    title: "Rust build output".into(),
                    volume: 1,
                    path: "/p/target".into(),
                    logical: 1,
                    allocated: 2,
                    files: 3,
                    safety: Safety::Rebuildable,
                    cost: "rebuilds on next cargo build".into(),
                    report_only: false,
                    last_modified: 0,
                }],
                total_allocated: 2,
            }),
            Response::Subscribed,
            Response::RescanStarted { job: 3 },
            Response::Ok,
        ];
        for r in resps {
            rt(ReplyFrame { id: 1, reply: Reply::Response { response: r } });
        }
        rt(ReplyFrame {
            id: 2,
            reply: Reply::Event {
                event: Event::Write(WriteEventDto {
                    at: 1,
                    kind: WriteKind::Written,
                    path: "/a".into(),
                    bytes: 5,
                    bytes_per_sec: 2.5,
                    pid: Some(4),
                    process: Some("x".into()),
                }),
            },
        });
        rt(ReplyFrame {
            id: 2,
            reply: Reply::Event {
                event: Event::Progress(ProgressDto {
                    stage: "hash".into(),
                    done: 1,
                    total: None,
                    message: "".into(),
                }),
            },
        });
    }
}
