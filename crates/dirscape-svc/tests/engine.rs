//! The engine answering real requests over the real OS transport, on a temp folder, with a
//! private data folder (nothing touches a real index and no change feed is started).

use dirscape_core::CancelToken;
use dirscape_proto::*;
use dirscape_svc::engine::{Engine, EngineOptions, Readiness};
use dirscape_sys::dirs::DataDirs;
use dirscape_sys::ipc::{AccessPolicy, Endpoint};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn data_dirs(home: &Path) -> DataDirs {
    let h = home.to_path_buf();
    DataDirs::discover_with(&move |k: &str| -> Option<OsString> {
        let sub = match k {
            "HOME" | "USERPROFILE" => return Some(h.clone().into_os_string()),
            "LOCALAPPDATA" => "local",
            "PROGRAMDATA" => "programdata",
            "XDG_DATA_HOME" => "xdg-data",
            "XDG_CONFIG_HOME" => "xdg-config",
            "XDG_STATE_HOME" => "xdg-state",
            "XDG_RUNTIME_DIR" => "xdg-run",
            _ => return None,
        };
        Some(h.join(sub).into_os_string())
    })
    .unwrap()
}

fn fixture(root: &Path) {
    for (rel, len) in [("a/big.bin", 200 * 1024), ("a/note.txt", 12), ("b/twin1.bin", 64 * 1024), ("b/twin2.bin", 64 * 1024)] {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![7u8; len]).unwrap();
    }
}

fn endpoint(dir: &Path) -> Endpoint {
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let _ = dir;
        Endpoint::NamedPipe(format!(r"\\.\pipe\dirscape-svc-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)))
    }
    #[cfg(not(windows))]
    {
        Endpoint::UnixSocket(dir.join("svc.sock"))
    }
}

fn connect(ep: &Endpoint) -> IpcClient {
    let info = ClientInfo { name: "engine-test".into(), version: "0".into() };
    let start = Instant::now();
    loop {
        match IpcClient::connect(ep, &info, Duration::from_secs(2)) {
            Ok(c) => return c,
            Err(ClientError::NotRunning(_)) if start.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("connect failed: {e}"),
        }
    }
}

fn quiet(mut o: EngineOptions) -> EngineOptions {
    // No change feed, no timers: the test controls when scanning happens.
    o.follow = false;
    o.rescan_interval = None;
    o
}

fn serve_and_run(opts: EngineOptions, body: impl FnOnce(&mut IpcClient, &Engine)) {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine::start(opts).unwrap());
    assert!(matches!(engine.wait_ready(Duration::from_secs(60), &mut |_| {}), Readiness::Ready));
    let ep = endpoint(tmp.path());
    let server = Server::new(engine.clone(), ep.clone(), AccessPolicy::CurrentUserOnly);
    let shutdown = CancelToken::new();
    std::thread::scope(|s| {
        let sd = shutdown.clone();
        let srv = s.spawn(move || server.run(&sd));
        let mut client = connect(&ep);
        body(&mut client, &engine);
        drop(client);
        shutdown.cancel();
        srv.join().unwrap().unwrap();
    });
    engine.stop();
}

#[test]
fn service_role_answers_queries_but_never_reads_contents() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    let opts = quiet(EngineOptions::service(vec![root.path().to_path_buf()], data_dirs(home.path())));
    serve_and_run(opts, |c, _| {
        let st = c.status().unwrap();
        assert_eq!(st.volumes.len(), 1);
        assert!(st.volumes[0].entries >= 4, "{st:?}");

        let top = c
            .top(TopRequest { path: Some(root.path().to_string_lossy().into_owned()), count: 3, by: SizeBasis::Logical, kind: TopKind::Files })
            .unwrap();
        assert_eq!(top.items[0].name, "big.bin");
        assert_eq!(top.scope.as_ref().unwrap().files, 4);

        let tree = c
            .tree(TreeRequest { path: Some(root.path().to_string_lossy().into_owned()), depth: 2, max_children: 10, by: SizeBasis::Logical, min_bytes: 0 })
            .unwrap();
        assert_eq!(tree.root.children.len(), 2);

        let hits = c.search(SearchRequest::new("twin")).unwrap();
        assert_eq!(hits.total_matches, 2, "{hits:?}");

        // A bad query is a parse error with a position, and the connection survives it.
        match c.search(SearchRequest::new("size:>")) {
            Err(ClientError::Server(e)) => assert_eq!(e.code, ErrorCode::ParseError),
            other => panic!("{other:?}"),
        }
        assert!(c.status().is_ok());

        // The service never reads file contents: hashing is left to the caller's own process.
        let req = DupesRequest { paths: vec![root.path().to_string_lossy().into_owned()], min_size: 1024, max_groups: 10, keep: None };
        match c.dupes(req, &mut |_| {}) {
            Err(ClientError::Server(e)) => assert_eq!(e.code, ErrorCode::Unsupported),
            other => panic!("{other:?}"),
        }
    });
}

#[test]
fn fallback_role_hashes_duplicates() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    let opts = quiet(EngineOptions::fallback(vec![root.path().to_path_buf()], data_dirs(home.path())));
    serve_and_run(opts, |c, _| {
        let req = DupesRequest { paths: vec![root.path().to_string_lossy().into_owned()], min_size: 1024, max_groups: 10, keep: Some(KeepRule::Newest) };
        let r = c.dupes(req, &mut |_| {}).unwrap();
        assert_eq!(r.groups.len(), 1, "{r:?}");
        assert_eq!(r.groups[0].files.len(), 2);
        assert_eq!(r.groups[0].wasted_bytes, 64 * 1024);
        assert!(r.groups[0].suggested_keep.is_some());
        assert!(r.complete);
    });
}

#[test]
fn rescan_picks_up_new_files_and_shutdown_stops_the_server() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    let opts = quiet(EngineOptions::service(vec![root.path().to_path_buf()], data_dirs(home.path())));
    serve_and_run(opts, |c, _| {
        assert_eq!(c.search(SearchRequest::new("late")).unwrap().total_matches, 0);
        std::fs::write(root.path().join("late.txt"), b"x").unwrap();
        let job = c.rescan(RescanRequest { path: None, volume: None }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let st = c.status().unwrap();
            let busy = st.jobs.iter().any(|j| j.id == job);
            if !busy && c.search(SearchRequest::new("late")).unwrap().total_matches == 1 {
                break;
            }
            assert!(Instant::now() < deadline, "rescan did not finish: {st:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(matches!(c.call_plain(Request::Shutdown), Ok(Response::Ok)));
    });
}

#[test]
fn a_stored_index_is_reused_on_the_next_start() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    let dirs = data_dirs(home.path());
    for round in 0..2 {
        let opts = quiet(EngineOptions::fallback(vec![root.path().to_path_buf()], dirs.clone()));
        let engine = Engine::start(opts).unwrap();
        assert!(matches!(engine.wait_ready(Duration::from_secs(60), &mut |_| {}), Readiness::Ready), "round {round}");
        engine.with_indexes(|ix| assert!(ix.iter().map(|i| i.len()).sum::<usize>() >= 4));
        engine.stop();
    }
}

#[test]
fn rescan_of_a_folder_only_refreshes_that_folder() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    let opts = quiet(EngineOptions::service(vec![root.path().to_path_buf()], data_dirs(home.path())));
    serve_and_run(opts, |c, _| {
        std::fs::write(root.path().join("a").join("in_a.txt"), b"x").unwrap();
        std::fs::write(root.path().join("b").join("in_b.txt"), b"x").unwrap();
        std::fs::remove_file(root.path().join("a").join("note.txt")).unwrap();
        let job = c
            .rescan(RescanRequest { path: Some(root.path().join("a").to_string_lossy().into_owned()), volume: None })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let st = c.status().unwrap();
            let busy = st.jobs.iter().any(|j| j.id == job);
            if !busy && c.search(SearchRequest::new("in_a")).unwrap().total_matches == 1 {
                break;
            }
            assert!(Instant::now() < deadline, "rescan did not finish: {st:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        // The folder was refreshed (new file in, deleted file out)...
        assert_eq!(c.search(SearchRequest::new("note.txt")).unwrap().total_matches, 0);
        // ...and nothing outside it was: a full rescan would have found in_b.txt.
        assert_eq!(c.search(SearchRequest::new("in_b")).unwrap().total_matches, 0);
        // A path outside every root and a relative path are refused.
        assert!(c.rescan(RescanRequest { path: Some("relative/dir".into()), volume: None }).is_err());
    });
}

#[cfg(windows)]
#[test]
fn service_role_locks_down_its_data_folder_and_refuses_a_planted_link() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    let dirs = data_dirs(home.path());

    // A normal start: the data folder is created with an explicit ACL that leaves out `Users`.
    let engine = Engine::start(quiet(EngineOptions::service(vec![root.path().to_path_buf()], dirs.clone()))).unwrap();
    assert!(matches!(engine.wait_ready(Duration::from_secs(60), &mut |_| {}), Readiness::Ready));
    engine.stop();
    let acl = std::process::Command::new("icacls").arg(&dirs.service_data).output().unwrap();
    let acl = String::from_utf8_lossy(&acl.stdout).to_string();
    assert!(acl.contains(r"NT AUTHORITY\SYSTEM") && acl.contains(r"BUILTIN\Administrators"), "{acl}");
    assert!(!acl.contains(r"BUILTIN\Users") && !acl.contains("Everyone"), "{acl}");

    // Somebody replaces it with a link to a folder of their choosing: the service must not start.
    let elsewhere = tempfile::tempdir().unwrap();
    let home2 = tempfile::tempdir().unwrap();
    let dirs2 = data_dirs(home2.path());
    std::fs::create_dir_all(dirs2.service_data.parent().unwrap()).unwrap();
    let st = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&dirs2.service_data)
        .arg(elsewhere.path())
        .output()
        .unwrap();
    assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stdout));
    let err = Engine::start(quiet(EngineOptions::service(vec![root.path().to_path_buf()], dirs2.clone())))
        .err()
        .expect("started on top of a planted link");
    assert!(err.contains("service data folder"), "{err}");
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0, "nothing was written through the link");
    let _ = std::fs::remove_dir(&dirs2.service_data);
}

#[cfg(unix)]
#[test]
fn service_role_makes_its_data_folder_private() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    let dirs = data_dirs(home.path());
    std::fs::create_dir_all(&dirs.service_data).unwrap();
    std::fs::set_permissions(&dirs.service_data, std::fs::Permissions::from_mode(0o755)).unwrap();
    let engine = Engine::start(quiet(EngineOptions::service(vec![root.path().to_path_buf()], dirs.clone()))).unwrap();
    assert!(matches!(engine.wait_ready(Duration::from_secs(60), &mut |_| {}), Readiness::Ready));
    engine.stop();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dirs.service_data), 0o700);
    assert_eq!(mode(&dirs.index_dir(dirscape_sys::dirs::IndexRole::Service)), 0o700);
}
