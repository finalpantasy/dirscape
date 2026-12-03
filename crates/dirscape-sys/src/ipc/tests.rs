use super::*;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    endpoint: Endpoint,
    #[cfg(unix)]
    dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    #[cfg(windows)]
    {
        Fixture {
            endpoint: Endpoint::NamedPipe(format!(
                r"\\.\pipe\dirscape-test-{}-{n}",
                std::process::id()
            )),
        }
    }
    #[cfg(unix)]
    {
        let _ = n;
        let dir = tempfile::Builder::new().prefix("dsipc").tempdir().unwrap();
        Fixture { endpoint: Endpoint::UnixSocket(dir.path().join(SOCKET_FILE_NAME)), dir }
    }
}

const WAIT: Duration = Duration::from_secs(10);

/// Accept one connection on a thread and run `serve` on it.
fn serve_once<F>(listener: IpcListener, serve: F) -> std::thread::JoinHandle<()>
where
    F: FnOnce(IpcStream) + Send + 'static,
{
    std::thread::spawn(move || {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Some(s) = listener.accept_timeout(Duration::from_millis(100)).unwrap() {
                serve(s);
                return;
            }
        }
        panic!("no client within {WAIT:?}");
    })
}

#[test]
fn sid_string_validation() {
    assert!(is_plain_sid_string("S-1-5-21-1-2-3-1001"));
    assert!(is_plain_sid_string("S-1-5-18"));
    assert!(!is_plain_sid_string(""));
    assert!(!is_plain_sid_string("S-1-5-18)(A;;GA;;;WD"));
    assert!(!is_plain_sid_string("alice"));
}

#[test]
fn current_user_and_endpoint() {
    let id = current_user_id().unwrap();
    assert!(!id.is_empty());
    let ep = Endpoint::for_current_user().unwrap();
    #[cfg(windows)]
    assert_eq!(ep, Endpoint::NamedPipe(format!(r"\\.\pipe\dirscape-{id}")));
    #[cfg(unix)]
    assert!(matches!(&ep, Endpoint::UnixSocket(p) if p.ends_with(SOCKET_FILE_NAME)));
    assert!(!ep.display().is_empty());
}

#[cfg(windows)]
#[test]
fn sddl_shape() {
    let s = imp::pipe_sddl("S-1-5-21-1-2-3-1001", "S-1-5-21-1-2-3-1002");
    assert_eq!(
        s,
        "D:P(A;;GA;;;S-1-5-21-1-2-3-1001)(A;;GA;;;SY)(A;;0x12019b;;;BA)(A;;0x12019b;;;S-1-5-21-1-2-3-1002)"
    );
}

#[test]
fn round_trip_echo() {
    let f = fixture();
    let listener = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    assert_eq!(listener.endpoint(), &f.endpoint);
    let server = serve_once(listener, |mut s| {
        let mut buf = [0u8; 64];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => s.write_all(&buf[..n]).unwrap(),
            }
        }
    });
    let mut c = connect(&f.endpoint, WAIT).unwrap();
    c.write_all(b"hello dirscape").unwrap();
    let mut got = [0u8; 14];
    c.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"hello dirscape");
    c.shutdown().unwrap();
    drop(c);
    server.join().unwrap();
}

#[test]
fn large_duplex_with_clones() {
    const N: usize = 3 << 20;
    let f = fixture();
    let listener = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    // Server: reader thread feeds a writer thread through the clone, echoing everything.
    let server = serve_once(listener, |s| {
        let mut r = s.try_clone().unwrap();
        let mut w = s;
        let mut buf = vec![0u8; 8192];
        let mut total = 0;
        while total < N {
            let n = r.read(&mut buf).unwrap();
            assert!(n > 0);
            w.write_all(&buf[..n]).unwrap();
            total += n;
        }
    });
    let c = connect(&f.endpoint, WAIT).unwrap();
    let mut reader = c.try_clone().unwrap();
    let mut writer = c;
    let payload: Vec<u8> = (0..N).map(|i| (i % 251) as u8).collect();
    let expect = payload.clone();
    let wt = std::thread::spawn(move || writer.write_all(&payload).unwrap());
    let mut back = vec![0u8; N];
    reader.read_exact(&mut back).unwrap();
    assert!(back == expect, "echoed bytes differ");
    wt.join().unwrap();
    server.join().unwrap();
}

#[test]
fn data_written_before_close_is_delivered() {
    let f = fixture();
    let listener = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    let server = serve_once(listener, |mut s| {
        s.write_all(b"goodbye").unwrap();
        // dropped here
    });
    let mut c = connect(&f.endpoint, WAIT).unwrap();
    let mut all = Vec::new();
    c.read_to_end(&mut all).unwrap();
    assert_eq!(all, b"goodbye");
    server.join().unwrap();
}

#[test]
fn read_timeout_fires() {
    let f = fixture();
    let listener = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let server = serve_once(listener, move |_s| {
        // hold the connection open and silent
        let _ = rx.recv_timeout(WAIT);
    });
    let mut c = connect(&f.endpoint, WAIT).unwrap();
    c.set_read_timeout(Some(Duration::from_millis(150))).unwrap();
    let t = Instant::now();
    let err = c.read(&mut [0u8; 8]).unwrap_err();
    assert!(
        matches!(err.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock),
        "{err:?}"
    );
    assert!(t.elapsed() >= Duration::from_millis(100));
    assert!(t.elapsed() < Duration::from_secs(5));
    // Timeout cleared: a write from the server side would now be read; just drop the server.
    c.set_read_timeout(None).unwrap();
    tx.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn shutdown_unblocks_reader_on_clone() {
    let f = fixture();
    let listener = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let server = serve_once(listener, move |_s| {
        let _ = rx.recv_timeout(WAIT);
    });
    let c = connect(&f.endpoint, WAIT).unwrap();
    let mut reader = c.try_clone().unwrap();
    let t = std::thread::spawn(move || {
        let mut b = [0u8; 8];
        reader.read(&mut b)
    });
    std::thread::sleep(Duration::from_millis(200));
    c.shutdown().unwrap();
    let r = t.join().unwrap();
    assert!(matches!(r, Ok(0)), "{r:?}");
    tx.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn second_bind_conflicts() {
    let f = fixture();
    let _first = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    match IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly) {
        Err(crate::SysError::Conflict(_)) => {}
        Err(e) => panic!("wrong error: {e:?}"),
        Ok(_) => panic!("second listener must not bind"),
    }
}

#[test]
fn accept_times_out_with_none() {
    let f = fixture();
    let l = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    let t = Instant::now();
    assert!(l.accept_timeout(Duration::from_millis(120)).unwrap().is_none());
    let e = t.elapsed();
    assert!(e >= Duration::from_millis(80) && e < Duration::from_secs(5), "{e:?}");
    // Zero timeout polls once and returns.
    assert!(l.accept_timeout(Duration::ZERO).unwrap().is_none());
}

#[test]
fn connect_without_listener_fails_fast() {
    let f = fixture();
    let t = Instant::now();
    let err = connect(&f.endpoint, Duration::from_secs(5)).err().expect("must fail");
    assert!(t.elapsed() < Duration::from_secs(2));
    match err {
        crate::SysError::Io(e) => assert!(
            matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused),
            "{e:?}"
        ),
        other => panic!("wrong error: {other:?}"),
    }
}

#[test]
fn peer_identity_is_the_current_user() {
    let f = fixture();
    let listener = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let server = serve_once(listener, move |s| {
        tx.send(s.peer()).unwrap();
        let _ = std::thread::sleep(Duration::from_millis(100));
    });
    let c = connect(&f.endpoint, WAIT).unwrap();
    let from_server = rx.recv_timeout(WAIT).unwrap().unwrap();
    let from_client = c.peer().unwrap();
    let me = current_user_id().unwrap();
    assert_eq!(from_server.user, me);
    assert_eq!(from_client.user, me);
    assert_eq!(from_server.pid, Some(std::process::id()));
    assert_eq!(from_client.pid, Some(std::process::id()));
    server.join().unwrap();
}

#[test]
fn user_sid_policy_binds_and_serves() {
    let f = fixture();
    let me = current_user_id().unwrap();
    let listener = IpcListener::bind(&f.endpoint, &AccessPolicy::UserSid(me)).unwrap();
    let server = serve_once(listener, |mut s| {
        s.write_all(b"k").unwrap();
    });
    let mut c = connect(&f.endpoint, WAIT).unwrap();
    let mut b = [0u8; 1];
    c.read_exact(&mut b).unwrap();
    server.join().unwrap();
}

#[cfg(windows)]
#[test]
fn bad_sid_is_rejected_before_it_reaches_sddl() {
    let f = fixture();
    let bad = AccessPolicy::UserSid("S-1-5-18)(A;;GA;;;WD".into());
    assert!(IpcListener::bind(&f.endpoint, &bad).is_err());
}

#[cfg(windows)]
#[test]
fn live_pipe_dacl_has_no_everyone_entry() {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
        SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
    let f = fixture();
    let _l = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    let Endpoint::NamedPipe(name) = &f.endpoint else { unreachable!() };
    let w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let mut sd = std::ptr::null_mut();
    // SAFETY: valid NUL-terminated name; out-pointer receives a LocalAlloc'd descriptor.
    let rc = unsafe {
        GetNamedSecurityInfoW(
            w.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    assert_eq!(rc, 0, "GetNamedSecurityInfoW failed with {rc}");
    let mut out: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sd` is the descriptor returned above.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut out,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0);
    let mut n = 0;
    // SAFETY: NUL-terminated string from the call above.
    while unsafe { *out.add(n) } != 0 {
        n += 1;
    }
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(out, n) });
    unsafe {
        LocalFree(out.cast());
        LocalFree(sd);
    }
    println!("live DACL: {text}");
    let me = current_user_id().unwrap();
    assert!(text.starts_with("D:P"), "{text}");
    // SDDL writes the built-in Administrator account (RID 500, the CI runners' user) as `LA`.
    let me_alias = me.ends_with("-500").then_some(";;;LA)");
    assert!(
        text.contains(&format!(";;;{me})")) || text.contains(";;;OW)") || me_alias.is_some_and(|a| text.contains(a)),
        "{text}"
    );
    assert!(text.contains(";;;SY)") && text.contains(";;;BA)"), "{text}");
    for forbidden in [";;;WD)", ";;;AN)", ";;;IU)", ";;;AU)", ";;;NU)", ";;;BU)"] {
        assert!(!text.contains(forbidden), "{forbidden} present in {text}");
    }
}

#[cfg(unix)]
#[test]
fn socket_and_directory_modes() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    let _l = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    let Endpoint::UnixSocket(p) = &f.endpoint else { unreachable!() };
    let sock_mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let dir_mode = std::fs::metadata(f.dir.path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(sock_mode, 0o600);
    assert_eq!(dir_mode, 0o700);
}

#[cfg(unix)]
#[test]
fn loose_directory_is_tightened_and_foreign_one_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let ep = Endpoint::UnixSocket(dir.path().join(SOCKET_FILE_NAME));
    let l = IpcListener::bind(&ep, &AccessPolicy::CurrentUserOnly).unwrap();
    assert_eq!(std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777, 0o700);
    drop(l);
    // /proc is root-owned on Linux; on macOS use /var (root-owned too). Skip when we are root.
    if current_user_id().unwrap() != "0" {
        let foreign = Endpoint::UnixSocket("/usr/dirscape-test.sock".into());
        assert!(IpcListener::bind(&foreign, &AccessPolicy::CurrentUserOnly).is_err());
    }
}

#[cfg(unix)]
#[test]
fn drop_removes_socket_and_stale_file_is_replaced() {
    let f = fixture();
    let Endpoint::UnixSocket(p) = &f.endpoint else { unreachable!() };
    {
        let _l = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
        assert!(p.exists());
    }
    assert!(!p.exists());
    // A stale socket file (bound, then abandoned without unlink).
    {
        let l = std::os::unix::net::UnixListener::bind(p).unwrap();
        drop(l);
    }
    assert!(p.exists());
    let l = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    drop(l);
}

#[cfg(unix)]
#[test]
fn regular_file_at_socket_path_is_never_deleted() {
    let f = fixture();
    let Endpoint::UnixSocket(p) = &f.endpoint else { unreachable!() };
    std::fs::write(p, b"precious").unwrap();
    assert!(matches!(
        IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly),
        Err(crate::SysError::Conflict(_))
    ));
    assert_eq!(std::fs::read(p).unwrap(), b"precious");
}

#[cfg(windows)]
#[test]
fn dropping_listener_frees_the_name() {
    let f = fixture();
    let l = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    drop(l);
    assert!(connect(&f.endpoint, Duration::from_millis(200)).is_err());
    let _again = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
}

#[test]
fn many_sequential_clients() {
    let f = fixture();
    let listener = std::sync::Arc::new(
        IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap(),
    );
    let l2 = listener.clone();
    let server = std::thread::spawn(move || {
        let mut served = 0;
        let deadline = Instant::now() + WAIT;
        while served < 20 && Instant::now() < deadline {
            if let Some(mut s) = l2.accept_timeout(Duration::from_millis(100)).unwrap() {
                let mut b = [0u8; 1];
                if s.read_exact(&mut b).is_ok() {
                    s.write_all(&[b[0] + 1]).unwrap();
                }
                served += 1;
            }
        }
        served
    });
    for i in 0..20u8 {
        let mut c = connect(&f.endpoint, WAIT).unwrap();
        c.write_all(&[i]).unwrap();
        let mut b = [0u8; 1];
        c.read_exact(&mut b).unwrap();
        assert_eq!(b[0], i + 1);
    }
    assert_eq!(server.join().unwrap(), 20);
}

#[cfg(windows)]
#[test]
fn only_the_current_user_or_system_may_serve_the_pipe() {
    use crate::SysError;
    let me = "S-1-5-21-1-2-3-1001";
    let never = || -> crate::Result<String> { panic!("the owner is only consulted when the token is hidden") };
    assert!(imp::server_trusted(&Ok(me.to_string()), never, me).is_ok());
    assert!(imp::server_trusted(&Ok("S-1-5-18".into()), never, me).is_ok(), "SYSTEM service");
    assert!(imp::server_trusted(&Ok("S-1-5-21-1-2-3-1002".into()), never, me).is_err(), "another user");
    assert!(imp::server_trusted(&Ok("S-1-5-19".into()), never, me).is_err(), "LocalService is not SYSTEM");
    // The OS hides a SYSTEM service's token from a normal user: the pipe's owner decides.
    let hidden = || Err(SysError::AccessDenied("token".into()));
    assert!(imp::server_trusted(&hidden(), || Ok("S-1-5-18".into()), me).is_ok());
    assert!(imp::server_trusted(&hidden(), || Ok("S-1-5-32-544".into()), me).is_ok());
    assert!(imp::server_trusted(&hidden(), || Ok(me.into()), me).is_ok());
    assert!(imp::server_trusted(&hidden(), || Ok("S-1-5-21-1-2-3-1002".into()), me).is_err());
    assert!(imp::server_trusted(&hidden(), || Err(SysError::Other("no owner".into())), me).is_err());
    // Any other failure to identify the server fails closed.
    assert!(imp::server_trusted(&Err(SysError::Other("gone".into())), never, me).is_err());
}

#[cfg(windows)]
#[test]
fn a_client_refuses_a_pipe_whose_server_is_not_who_it_expects() {
    let f = fixture();
    let _listener = IpcListener::bind(&f.endpoint, &AccessPolicy::CurrentUserOnly).unwrap();
    // The server is this very process, so it is only an impostor if the client believes the
    // current user is somebody else (the normal path is covered by every other test here).
    let err = imp::connect_as(&f.endpoint, WAIT, "S-1-5-21-9-9-9-9").err().expect("impostor accepted");
    assert!(matches!(err, crate::SysError::AccessDenied(_)), "{err:?}");
}
