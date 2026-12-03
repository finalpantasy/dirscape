//! Errors and exit codes.
//!
//! Exit codes (documented in docs/cli.md): 0 ok, 1 other failure, 2 usage, 3 query syntax,
//! 4 index not available (service not running, still indexing, path not indexed), 5 refused or
//! declined (safety rule, blocker, or no confirmation), 6 not supported on this platform.

use dirscape_proto::{ClientError, ErrorBody, ErrorCode};
use dirscape_tools::ToolsError;

#[derive(Debug)]
pub enum CliError {
    Usage(String),
    /// An error answered by the engine; the second field is the query text for parse errors.
    Server(ErrorBody, Option<String>),
    Client(ClientError),
    Refused(String),
    /// This system cannot do it (exit 6).
    Unsupported(String),
    Io(String),
    Other(String),
    /// Exit with this code; the command already printed everything.
    Exit(i32),
}

impl From<ClientError> for CliError {
    fn from(e: ClientError) -> Self {
        match e {
            ClientError::Server(b) => CliError::Server(b, None),
            other => CliError::Client(other),
        }
    }
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        CliError::Io(e.to_string())
    }
}

impl From<ToolsError> for CliError {
    fn from(e: ToolsError) -> Self {
        match e {
            ToolsError::Refused(m) => CliError::Refused(m),
            other => CliError::Other(other.to_string()),
        }
    }
}

impl From<String> for CliError {
    fn from(e: String) -> Self {
        CliError::Other(e)
    }
}

impl From<dirscape_sys::SysError> for CliError {
    fn from(e: dirscape_sys::SysError) -> Self {
        CliError::Other(e.to_string())
    }
}

impl CliError {
    pub fn exit_code(&self) -> i32 {
        match self {
            CliError::Usage(_) => 2,
            CliError::Server(b, _) => match b.code {
                ErrorCode::ParseError => 3,
                ErrorCode::BadRequest => 2,
                ErrorCode::Unavailable | ErrorCode::Busy | ErrorCode::NotFound => 4,
                ErrorCode::Denied => 5,
                ErrorCode::Unsupported => 6,
                _ => 1,
            },
            CliError::Client(ClientError::NotRunning(_)) => 4,
            CliError::Client(_) => 1,
            CliError::Refused(_) => 5,
            CliError::Unsupported(_) => 6,
            CliError::Io(_) | CliError::Other(_) => 1,
            CliError::Exit(c) => *c,
        }
    }

    pub fn code_name(&self) -> &'static str {
        match self {
            CliError::Usage(_) => "usage",
            CliError::Server(b, _) => match b.code {
                ErrorCode::BadRequest => "bad_request",
                ErrorCode::ParseError => "parse_error",
                ErrorCode::NotFound => "not_found",
                ErrorCode::ProtoMismatch => "proto_mismatch",
                ErrorCode::Busy => "busy",
                ErrorCode::Cancelled => "cancelled",
                ErrorCode::Unsupported => "unsupported",
                ErrorCode::Denied => "denied",
                ErrorCode::Unavailable => "unavailable",
                ErrorCode::Internal => "internal",
            },
            CliError::Client(ClientError::NotRunning(_)) => "not_running",
            CliError::Client(_) => "transport",
            CliError::Refused(_) => "refused",
            CliError::Unsupported(_) => "unsupported",
            CliError::Io(_) => "io",
            CliError::Other(_) => "error",
            CliError::Exit(_) => "exit",
        }
    }

    pub fn message(&self) -> String {
        match self {
            CliError::Usage(m)
            | CliError::Refused(m)
            | CliError::Unsupported(m)
            | CliError::Io(m)
            | CliError::Other(m) => m.clone(),
            CliError::Server(b, query) => {
                let mut s = b.message.clone();
                if b.code == ErrorCode::ParseError {
                    if let (Some(q), Some(pos)) = (query, b.pos) {
                        s.push_str(&format!("\n  {q}\n  {}^", " ".repeat(pos.min(q.chars().count()))));
                    }
                }
                s
            }
            CliError::Client(e) => e.to_string(),
            CliError::Exit(_) => String::new(),
        }
    }

    /// Printed to stderr by `main`.
    pub fn report(&self, json: bool) {
        if matches!(self, CliError::Exit(_)) {
            return;
        }
        if json {
            let mut body = serde_json::json!({ "code": self.code_name(), "message": self.message() });
            if let CliError::Server(b, _) = self {
                if let Some(pos) = b.pos {
                    body["pos"] = serde_json::json!(pos);
                }
            }
            eprintln!("{}", serde_json::json!({ "error": body }));
        } else {
            eprintln!("error: {}", self.message());
        }
    }
}

pub type CliResult<T> = Result<T, CliError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_errors_show_a_caret() {
        let mut b = ErrorBody::new(ErrorCode::ParseError, "expected a value after 'ext:'");
        b.pos = Some(4);
        let e = CliError::Server(b, Some("ext: foo".into()));
        let m = e.message();
        assert!(m.contains("ext: foo"));
        assert!(m.ends_with("    ^"), "{m:?}");
        assert_eq!(e.exit_code(), 3);
    }

    #[test]
    fn exit_codes() {
        assert_eq!(CliError::Usage("x".into()).exit_code(), 2);
        assert_eq!(CliError::Refused("x".into()).exit_code(), 5);
        assert_eq!(CliError::Client(ClientError::NotRunning("x".into())).exit_code(), 4);
        assert_eq!(CliError::Server(ErrorBody::new(ErrorCode::Unsupported, "x"), None).exit_code(), 6);
    }
}
