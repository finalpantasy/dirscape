//! In-process client: answers requests by calling a [`Handler`] directly, on the caller's
//! thread. The CLI and UI fallback (no service running) use this so command code never
//! branches on "service or not".

use crate::client::{Client, ClientError, ClientResult};
use crate::message::*;
use crate::server::{EventSink, Handler, RequestContext};
use dirscape_core::CancelToken;
use dirscape_sys::ipc::PeerIdentity;
use std::ops::ControlFlow;
use std::sync::Arc;

/// A [`Client`] backed by a handler in the same process.
pub struct InProcessClient<H: Handler> {
    handler: Arc<H>,
    peer: PeerIdentity,
    next_id: u64,
}

impl<H: Handler> InProcessClient<H> {
    pub fn new(handler: Arc<H>) -> Self {
        let user = dirscape_sys::ipc::current_user_id().unwrap_or_default();
        InProcessClient {
            handler,
            peer: PeerIdentity { user, pid: Some(std::process::id()) },
            next_id: 1,
        }
    }

    pub fn handler(&self) -> &Arc<H> {
        &self.handler
    }
}

struct CallSink<'a> {
    on_event: &'a mut dyn FnMut(Event) -> ControlFlow<()>,
    cancel: &'a CancelToken,
    stopped: bool,
}

impl EventSink for CallSink<'_> {
    fn send(&mut self, event: Event) -> Result<(), ()> {
        if self.stopped {
            return Err(());
        }
        match (self.on_event)(event) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(()) => {
                self.stopped = true;
                self.cancel.cancel();
                Err(())
            }
        }
    }
}

impl<H: Handler> Client for InProcessClient<H> {
    fn call(
        &mut self,
        request: Request,
        on_event: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> ClientResult<Response> {
        let id = self.next_id;
        self.next_id += 1;
        let cancel = CancelToken::new();
        let ctx = RequestContext { request_id: id, peer: self.peer.clone(), cancel: cancel.clone() };
        let mut sink = CallSink { on_event, cancel: &cancel, stopped: false };
        // A bug in a handler must not take the caller's process down: the wire server turns a
        // panic into `Internal`, and so does the in-process path.
        let handler = &self.handler;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handler.handle(&ctx, request, &mut sink)
        }));
        match outcome {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error)) => Err(ClientError::Server(error)),
            Err(_) => Err(ClientError::Server(ErrorBody::new(
                ErrorCode::Internal,
                "internal error (the request handler panicked)",
            ))),
        }
    }
}
