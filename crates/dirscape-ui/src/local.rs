//! In-process engine used when no service answers: the same `dirscape_svc::Engine` the CLI runs
//! as its fallback, so the UI and the service share one query grammar, one ranking and one
//! history. It scans the chosen path with the best scanner the current rights allow, follows the
//! live change feed when the OS gives one, and answers through `dirscape_proto::Client`.

use dirscape_proto::{Client, ClientResult, Event, InProcessClient, Request, Response};
use dirscape_svc::engine::{Engine, EngineOptions};
use dirscape_sys::dirs::DataDirs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub struct LocalOptions {
    pub root: PathBuf,
    /// Read and write the persisted fallback index. Off for headless renders and tests.
    pub persist: bool,
}

pub struct LocalEngine {
    engine: Arc<Engine>,
    client: InProcessClient<Engine>,
    root: PathBuf,
}

impl LocalEngine {
    /// Start indexing `opts.root`. Returns at once; requests answer `Unavailable` and `Status`
    /// reports a scan in progress until the first index is searchable.
    pub fn start(opts: LocalOptions) -> LocalEngine {
        let dirs = DataDirs::discover().unwrap_or_else(|_| temp_dirs());
        let mut eo = EngineOptions::fallback(vec![opts.root.clone()], dirs);
        eo.follow = true;
        eo.server_name = "dirscape-ui".into();
        eo.persist_interval = Duration::from_secs(300);
        if !opts.persist {
            // Headless renders and tests: always a fresh scan, nothing written.
            eo.force_rescan = true;
            eo.save_on_exit = false;
            eo.history = false;
        }
        let engine = match Engine::start(eo) {
            Ok(e) => Arc::new(e),
            Err(e) => {
                // An empty root list is the only start-up failure; fall back to the temp dir so
                // the UI still opens and shows an (empty) result instead of crashing.
                let mut eo = EngineOptions::fallback(vec![std::env::temp_dir()], temp_dirs());
                eo.history = false;
                eo.save_on_exit = false;
                eprintln!("dirscape-ui: cannot start the in-process engine: {e}");
                Arc::new(Engine::start(eo).expect("engine over the temp dir"))
            }
        };
        let client = InProcessClient::new(engine.clone());
        LocalEngine { engine, client, root: opts.root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Private scratch folders for a session where the user's data directories cannot be located.
fn temp_dirs() -> DataDirs {
    let base = std::env::temp_dir().join("dirscape-ui");
    DataDirs {
        service_data: base.clone(),
        user_data: base.clone(),
        config: base.clone(),
        logs: base.join("logs"),
        runtime: base,
    }
}

impl Drop for LocalEngine {
    fn drop(&mut self) {
        self.engine.stop();
    }
}

impl Client for LocalEngine {
    fn call(
        &mut self,
        request: Request,
        on_event: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> ClientResult<Response> {
        self.client.call(request, on_event)
    }
}
