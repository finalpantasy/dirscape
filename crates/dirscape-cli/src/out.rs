//! Printing helpers: broken pipes end the process quietly, JSON is compact unless a person is
//! looking at a terminal.

use serde::Serialize;
use std::io::{IsTerminal, Write};

/// Write to stdout; a closed pipe (`ds ... | head`) ends the process with success.
pub fn emit(s: &str) {
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_all(s.as_bytes()).and_then(|_| out.flush()) {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
    }
}

pub fn emitln(s: &str) {
    let mut line = String::with_capacity(s.len() + 1);
    line.push_str(s);
    line.push('\n');
    emit(&line);
}

/// Print one JSON document. Pretty when stdout is a terminal, one line otherwise (both are the
/// same schema).
pub fn json<T: Serialize>(v: &T) {
    let text = if std::io::stdout().is_terminal() {
        serde_json::to_string_pretty(v)
    } else {
        serde_json::to_string(v)
    };
    match text {
        Ok(t) => emitln(&t),
        Err(e) => eprintln!("error: cannot encode the result as JSON: {e}"),
    }
}

/// One compact JSON line (watch, NDJSON streams).
pub fn json_line<T: Serialize>(v: &T) {
    if let Ok(t) = serde_json::to_string(v) {
        emitln(&t);
    }
}

pub fn stderr_is_terminal() -> bool {
    std::io::stderr().is_terminal()
}

pub fn stdin_is_terminal() -> bool {
    std::io::stdin().is_terminal()
}
