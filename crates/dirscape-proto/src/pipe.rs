//! In-memory byte pipes (a duplex pair) for tests and for embedding a server and client in one
//! process without touching the OS transport.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Default)]
struct State {
    buf: VecDeque<u8>,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    ready: Condvar,
}

/// Read half of one direction.
pub struct PipeReader(Arc<Shared>);
/// Write half of one direction. Dropping it closes the pipe (the reader then sees EOF).
pub struct PipeWriter(Arc<Shared>);

fn one_way() -> (PipeReader, PipeWriter) {
    let shared = Arc::new(Shared::default());
    (PipeReader(shared.clone()), PipeWriter(shared))
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if !st.buf.is_empty() {
                let n = out.len().min(st.buf.len());
                for slot in out.iter_mut().take(n) {
                    *slot = st.buf.pop_front().unwrap_or(0);
                }
                return Ok(n);
            }
            if st.closed {
                return Ok(0);
            }
            let (g, _) = self
                .0
                .ready
                .wait_timeout(st, Duration::from_millis(500))
                .unwrap_or_else(|p| p.into_inner());
            st = g;
        }
    }
}

impl Write for PipeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
        }
        st.buf.extend(data.iter().copied());
        self.0.ready.notify_all();
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for PipeWriter {
    fn drop(&mut self) {
        let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        st.closed = true;
        self.0.ready.notify_all();
    }
}

impl PipeWriter {
    /// Close the pipe now (the reader sees EOF after draining).
    pub fn close(&self) {
        let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        st.closed = true;
        self.0.ready.notify_all();
    }
}

/// Both ends of a connection: `(client_reader, client_writer, server_reader, server_writer)`.
pub fn duplex() -> (PipeReader, PipeWriter, PipeReader, PipeWriter) {
    let (server_reader, client_writer) = one_way();
    let (client_reader, server_writer) = one_way();
    (client_reader, client_writer, server_reader, server_writer)
}
