//! JSON-lines framing over any `Read` / `Write`. Fully implemented and tested here; the
//! transport (`dirscape-sys::ipc`) just supplies the byte stream.

use crate::message::MAX_FRAME_BYTES;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{self, BufRead, Write};

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("frame larger than {} bytes", MAX_FRAME_BYTES)]
    TooLarge,
    /// The line was not valid JSON for the expected type. The offending line is consumed, so
    /// the stream stays usable.
    #[error("malformed frame: {0}")]
    Malformed(String),
}

/// Write one frame: compact JSON + `\n`, then flush.
pub fn write_frame<W: Write, T: Serialize>(w: &mut W, value: &T) -> Result<(), FrameError> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| FrameError::Malformed(e.to_string()))?;
    if bytes.len() + 1 > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge);
    }
    bytes.push(b'\n');
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(())
}

/// Read one frame. `Ok(None)` on clean EOF. Blank lines are skipped. A line over
/// `MAX_FRAME_BYTES` fails with `TooLarge` (the connection should then be closed: the rest of
/// that line is not consumed).
pub fn read_frame<R: BufRead, T: DeserializeOwned>(r: &mut R) -> Result<Option<T>, FrameError> {
    loop {
        let mut line: Vec<u8> = Vec::new();
        loop {
            let buf = r.fill_buf()?;
            if buf.is_empty() {
                if line.is_empty() {
                    return Ok(None);
                }
                break; // EOF mid-line: treat what we have as the last line
            }
            match buf.iter().position(|&b| b == b'\n') {
                Some(i) => {
                    line.extend_from_slice(&buf[..i]);
                    r.consume(i + 1);
                    break;
                }
                None => {
                    let n = buf.len();
                    line.extend_from_slice(buf);
                    r.consume(n);
                }
            }
            if line.len() > MAX_FRAME_BYTES {
                return Err(FrameError::TooLarge);
            }
        }
        if line.len() > MAX_FRAME_BYTES {
            return Err(FrameError::TooLarge);
        }
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        return serde_json::from_slice(&line)
            .map(Some)
            .map_err(|e| FrameError::Malformed(e.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::*;
    use std::io::Cursor;

    #[test]
    fn round_trip_many_frames() {
        let mut buf = Vec::new();
        let a = RequestFrame { id: 1, request: Request::Status };
        let b = RequestFrame {
            id: 2,
            request: Request::Search(crate::dto::SearchRequest::new("report ext:pdf")),
        };
        write_frame(&mut buf, &a).unwrap();
        write_frame(&mut buf, &b).unwrap();
        assert_eq!(buf.iter().filter(|&&c| c == b'\n').count(), 2, "one line per frame");
        let mut r = Cursor::new(buf);
        assert_eq!(read_frame::<_, RequestFrame>(&mut r).unwrap(), Some(a));
        assert_eq!(read_frame::<_, RequestFrame>(&mut r).unwrap(), Some(b));
        assert_eq!(read_frame::<_, RequestFrame>(&mut r).unwrap(), None);
    }

    #[test]
    fn malformed_line_does_not_poison_the_stream() {
        let good = RequestFrame { id: 7, request: Request::Shutdown };
        let mut buf = b"not json\n\n".to_vec();
        write_frame(&mut buf, &good).unwrap();
        let mut r = Cursor::new(buf);
        assert!(matches!(read_frame::<_, RequestFrame>(&mut r), Err(FrameError::Malformed(_))));
        assert_eq!(read_frame::<_, RequestFrame>(&mut r).unwrap(), Some(good));
    }

    #[test]
    fn wire_shape_is_stable() {
        let f = RequestFrame {
            id: 3,
            request: Request::Hello {
                client: "ds".into(),
                client_version: "0.1.0".into(),
                proto: 1,
            },
        };
        assert_eq!(
            serde_json::to_string(&f).unwrap(),
            r#"{"id":3,"request":{"type":"hello","client":"ds","client_version":"0.1.0","proto":1}}"#
        );
        let r = ReplyFrame { id: 3, reply: Reply::End };
        assert_eq!(serde_json::to_string(&r).unwrap(), r#"{"id":3,"reply":{"kind":"end"}}"#);
        let e = ReplyFrame {
            id: 0,
            reply: Reply::Error {
                error: ErrorBody { code: ErrorCode::ParseError, message: "x".into(), pos: Some(4) },
            },
        };
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"id":0,"reply":{"kind":"error","error":{"code":"parse_error","message":"x","pos":4}}}"#
        );
    }

    #[test]
    fn defaults_fill_missing_fields() {
        let req: RequestFrame =
            serde_json::from_str(r#"{"id":1,"request":{"type":"search","query":"abc"}}"#).unwrap();
        let Request::Search(s) = req.request else { panic!() };
        assert_eq!(s.limit, 100);
        assert!(s.include_dirs);
        let top: RequestFrame =
            serde_json::from_str(r#"{"id":2,"request":{"type":"top"}}"#).unwrap();
        assert!(matches!(top.request, Request::Top(_)));
    }

    #[test]
    fn oversized_frame_rejected() {
        let mut data = vec![b'x'; MAX_FRAME_BYTES + 10];
        data.push(b'\n');
        let mut r = Cursor::new(data);
        assert!(matches!(read_frame::<_, RequestFrame>(&mut r), Err(FrameError::TooLarge)));
    }
}
