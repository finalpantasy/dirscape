//! Backend actor: one thread owns the `Client` (service connection or in-process engine) and
//! answers commands from the UI thread over channels, so the UI never blocks. Stale commands
//! are coalesced (latest search / tree wins).

use crate::local::{LocalEngine, LocalOptions};
use crossbeam_channel::{Receiver, Sender, unbounded};
use dirscape_proto::{
    Client, ClientInfo, IpcClient, SearchRequest, SearchResponse, SizeBasis, StatusResponse, TopRequest, TopResponse,
    TreeRequest, TreeResponse,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Service,
    InProcess,
}

#[derive(Clone, Debug)]
pub struct SourceInfo {
    pub kind: SourceKind,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchTarget {
    Main,
    Popup,
}

pub enum Cmd {
    Tree { seq: u64, req: TreeRequest },
    Top { seq: u64, req: TopRequest },
    Search { seq: u64, target: SearchTarget, req: SearchRequest },
    Folder { seq: u64, path: String },
    Status,
    Rescan,
    SetRoot(PathBuf),
    Quit,
}

pub enum Msg {
    Source(SourceInfo),
    Status(Result<StatusResponse, String>),
    Tree { seq: u64, result: Result<TreeResponse, String> },
    Top { seq: u64, result: Result<TopResponse, String> },
    Search { seq: u64, target: SearchTarget, result: Result<SearchResponse, String> },
    Folder { seq: u64, path: String, result: Result<TreeResponse, String> },
}

pub struct Backend {
    tx: Sender<Cmd>,
    pub rx: Receiver<Msg>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone)]
pub struct BackendOptions {
    /// Directory to index when no service answers (None = home directory).
    pub path: Option<PathBuf>,
    /// Skip the service and always run in-process.
    pub force_local: bool,
    /// Persist the in-process index (off for headless).
    pub persist: bool,
}

impl Backend {
    /// Start the actor. `wake` is called (from the actor thread) after every message sent.
    pub fn start(opts: BackendOptions, wake: Arc<dyn Fn() + Send + Sync>) -> Backend {
        let (tx, crx) = unbounded::<Cmd>();
        let (mtx, rx) = unbounded::<Msg>();
        let handle = std::thread::Builder::new()
            .name("dirscape-backend".into())
            .spawn(move || actor(opts, crx, mtx, wake))
            .ok();
        Backend { tx, rx, handle }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Try the service. Any connect error means "use the in-process engine".
fn try_service() -> Option<Box<dyn Client>> {
    let endpoint = dirscape_sys::ipc::Endpoint::service_default().ok()?;
    let info = ClientInfo { name: "dirscape-ui".into(), version: env!("CARGO_PKG_VERSION").into() };
    let client = IpcClient::connect(&endpoint, &info, Duration::from_millis(300)).ok()?;
    Some(Box::new(client))
}

fn default_root() -> PathBuf {
    #[allow(deprecated)]
    std::env::home_dir().filter(|p| p.is_dir()).unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" }))
}

fn actor(opts: BackendOptions, crx: Receiver<Cmd>, mtx: Sender<Msg>, wake: Arc<dyn Fn() + Send + Sync>) {
    let send = |m: Msg| {
        let _ = mtx.send(m);
        wake();
    };
    // Connect.
    let mut client: Box<dyn Client>;
    let mut is_local = false;
    let service = if opts.force_local { None } else { try_service() };
    match service {
        Some(c) => {
            client = c;
            send(Msg::Source(SourceInfo { kind: SourceKind::Service, detail: "Dirscape service".into() }));
        }
        None => {
            let root = opts.path.clone().unwrap_or_else(default_root);
            let detail = format!("In-process index of {}", root.display());
            client = Box::new(LocalEngine::start(LocalOptions { root, persist: opts.persist }));
            is_local = true;
            send(Msg::Source(SourceInfo { kind: SourceKind::InProcess, detail }));
        }
    }

    let mut pending: Vec<Cmd> = Vec::new();
    loop {
        // Block for one command, then drain whatever else is queued so stale work is skipped.
        match crx.recv() {
            Ok(c) => pending.push(c),
            Err(_) => break,
        }
        while let Ok(c) = crx.try_recv() {
            pending.push(c);
        }
        // Coalesce: keep only the newest Search per target, Tree, Top, Folder, Status.
        let mut last_search: [Option<usize>; 2] = [None, None];
        let (mut last_tree, mut last_top, mut last_folder, mut last_status) = (None, None, None, None);
        for (i, c) in pending.iter().enumerate() {
            match c {
                Cmd::Search { target, .. } => last_search[(*target == SearchTarget::Popup) as usize] = Some(i),
                Cmd::Tree { .. } => last_tree = Some(i),
                Cmd::Top { .. } => last_top = Some(i),
                Cmd::Folder { .. } => last_folder = Some(i),
                Cmd::Status => last_status = Some(i),
                _ => {}
            }
        }
        let batch = std::mem::take(&mut pending);
        for (i, c) in batch.into_iter().enumerate() {
            match c {
                Cmd::Quit => return,
                Cmd::Search { seq, target, req } => {
                    if last_search[(target == SearchTarget::Popup) as usize] != Some(i) {
                        continue;
                    }
                    let result = client.search(req).map_err(|e| e.to_string());
                    send(Msg::Search { seq, target, result });
                }
                Cmd::Tree { seq, req } => {
                    if last_tree != Some(i) {
                        continue;
                    }
                    let result = client.tree(req).map_err(|e| e.to_string());
                    send(Msg::Tree { seq, result });
                }
                Cmd::Top { seq, req } => {
                    if last_top != Some(i) {
                        continue;
                    }
                    let result = client.top(req).map_err(|e| e.to_string());
                    send(Msg::Top { seq, result });
                }
                Cmd::Folder { seq, path } => {
                    if last_folder != Some(i) {
                        continue;
                    }
                    let req = TreeRequest {
                        path: Some(path.clone()),
                        depth: 1,
                        max_children: 6,
                        by: SizeBasis::Allocated,
                        min_bytes: 0,
                    };
                    let result = client.tree(req).map_err(|e| e.to_string());
                    send(Msg::Folder { seq, path, result });
                }
                Cmd::Status => {
                    if last_status != Some(i) {
                        continue;
                    }
                    let result = client.status().map_err(|e| e.to_string());
                    send(Msg::Status(result));
                }
                Cmd::Rescan => {
                    let _ = client.rescan(Default::default());
                }
                Cmd::SetRoot(root) => {
                    if is_local {
                        let detail = format!("In-process index of {}", root.display());
                        client = Box::new(LocalEngine::start(LocalOptions { root, persist: opts.persist }));
                        send(Msg::Source(SourceInfo { kind: SourceKind::InProcess, detail }));
                    }
                }
            }
        }
    }
}
