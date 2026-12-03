//! Windows service (LocalSystem, auto-start with delayed start) through the Service Control
//! Manager, plus the supervisor that runs the body when the SCM launched us.
//!
//! The pipe DACL needs the interactive user's SID. It is stored twice: as `--user-sid <SID>` on
//! the service command line and as `Parameters\UserSid` under the service's registry key, so the
//! daemon can find it either way.

use super::{InstallOutcome, ServiceSpec, ServiceState, with_user_sid};
use crate::ipc::{is_plain_sid_string, sid_to_string, token_user_sid};
use crate::{Result, SysError};
use dirscape_core::CancelToken;
use std::ffi::{OsStr, OsString};
use std::io;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo,
    ServiceStartType, ServiceState as ScmState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT, ERROR_SERVICE_ALREADY_RUNNING,
    ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS, ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOT_ACTIVE,
    HANDLE,
};
use windows_sys::Win32::Security::{LookupAccountNameW, SID_NAME_USE};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTSDomainName, WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW, WTSQueryUserToken,
    WTSUserName,
};

const NO_SESSION: u32 = 0xFFFF_FFFF;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScmFailure {
    Denied,
    Missing,
    Exists,
    NotActive,
    AlreadyRunning,
    MarkedForDelete,
    Other,
}

/// Win32 error code from the Service Control Manager to a case we handle. Pure.
pub(crate) fn classify(code: Option<i32>) -> ScmFailure {
    match code.map(|c| c as u32) {
        Some(ERROR_ACCESS_DENIED) => ScmFailure::Denied,
        Some(ERROR_SERVICE_DOES_NOT_EXIST) => ScmFailure::Missing,
        Some(ERROR_SERVICE_EXISTS) => ScmFailure::Exists,
        Some(ERROR_SERVICE_NOT_ACTIVE) => ScmFailure::NotActive,
        Some(ERROR_SERVICE_ALREADY_RUNNING) => ScmFailure::AlreadyRunning,
        Some(ERROR_SERVICE_MARKED_FOR_DELETE) => ScmFailure::MarkedForDelete,
        _ => ScmFailure::Other,
    }
}

fn code_of(e: &windows_service::Error) -> Option<i32> {
    match e {
        windows_service::Error::Winapi(io) => io.raw_os_error(),
        _ => None,
    }
}

fn map_err(e: windows_service::Error, what: &str) -> SysError {
    match classify(code_of(&e)) {
        ScmFailure::Denied => SysError::NotElevated(format!("{what} needs an elevated (administrator) prompt")),
        _ => match e {
            windows_service::Error::Winapi(io) => SysError::Io(io),
            other => SysError::Other(format!("{what}: {other}")),
        },
    }
}

fn open_manager(access: ServiceManagerAccess, what: &str) -> Result<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, access).map_err(|e| map_err(e, what))
}

// ---------------------------------------------------------------------------------------------
// Definition
// ---------------------------------------------------------------------------------------------

/// The SCM definition for `spec` with `args` as the launch arguments. Pure.
pub(crate) fn service_info(spec: &ServiceSpec, args: &[String]) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(&spec.name),
        display_name: OsString::from(&spec.display_name),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: spec.exe.clone(),
        launch_arguments: args.iter().map(OsString::from).collect(),
        dependencies: vec![],
        // LocalSystem.
        account_name: None,
        account_password: None,
    }
}

fn arg_sid(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--user-sid" {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix("--user-sid=") {
            return Some(v.to_string());
        }
    }
    None
}

fn services_key(name: &str) -> String {
    format!("SYSTEM\\CurrentControlSet\\Services\\{name}\\Parameters")
}

pub(crate) fn write_reg_string(root: HKEY, subkey: &str, value: &str, data: &str) -> io::Result<()> {
    let sub = wide(subkey);
    let mut key: HKEY = null_mut();
    // SAFETY: valid NUL-terminated key path; `key` receives the opened handle.
    let rc = unsafe {
        RegCreateKeyExW(root, sub.as_ptr(), 0, null(), REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, null(), &mut key, null_mut())
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    let (name, bytes) = (wide(value), wide(data));
    // SAFETY: `bytes` holds `len * 2` readable bytes, NUL included, as REG_SZ requires.
    let rc = unsafe { RegSetValueExW(key, name.as_ptr(), 0, REG_SZ, bytes.as_ptr().cast(), (bytes.len() * 2) as u32) };
    // SAFETY: `key` was opened above.
    unsafe { RegCloseKey(key) };
    if rc != 0 { Err(io::Error::from_raw_os_error(rc as i32)) } else { Ok(()) }
}

pub(crate) fn read_reg_string(root: HKEY, subkey: &str, value: &str) -> io::Result<Option<String>> {
    let (sub, name) = (wide(subkey), wide(value));
    let mut len = 0u32;
    // SAFETY: first call only asks for the size.
    let rc = unsafe { RegGetValueW(root, sub.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, null_mut(), null_mut(), &mut len) };
    match rc {
        0 => {}
        2 | 3 => return Ok(None), // ERROR_FILE_NOT_FOUND / ERROR_PATH_NOT_FOUND
        e => return Err(io::Error::from_raw_os_error(e as i32)),
    }
    let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` has `len` writable bytes.
    let rc = unsafe {
        RegGetValueW(root, sub.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, null_mut(), buf.as_mut_ptr().cast(), &mut len)
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Ok(Some(String::from_utf16_lossy(&buf[..n])))
}

pub(super) fn installed_user_id(name: &str) -> Result<Option<String>> {
    Ok(read_reg_string(HKEY_LOCAL_MACHINE, &services_key(name), "UserSid")?.filter(|s| is_plain_sid_string(s)))
}

// ---------------------------------------------------------------------------------------------
// Control
// ---------------------------------------------------------------------------------------------

const ACCESS: ServiceAccess = ServiceAccess::QUERY_STATUS
    .union(ServiceAccess::START)
    .union(ServiceAccess::STOP)
    .union(ServiceAccess::CHANGE_CONFIG)
    .union(ServiceAccess::QUERY_CONFIG);

fn wait_state(svc: &Service, want: ScmState, timeout: Duration) -> bool {
    let end = Instant::now() + timeout;
    loop {
        match svc.query_status() {
            Ok(s) if s.current_state == want => return true,
            Err(_) => return false,
            _ => {}
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn stop_and_wait(svc: &Service, what: &str) -> Result<bool> {
    match svc.stop() {
        Ok(_) => {}
        Err(e) if classify(code_of(&e)) == ScmFailure::NotActive => return Ok(true),
        Err(e) => return Err(map_err(e, what)),
    }
    Ok(wait_state(svc, ScmState::Stopped, Duration::from_secs(20)))
}

fn start_service(svc: &Service, what: &str) -> Result<()> {
    match svc.start::<&OsStr>(&[]) {
        Ok(()) => Ok(()),
        Err(e) if classify(code_of(&e)) == ScmFailure::AlreadyRunning => Ok(()),
        Err(e) => Err(map_err(e, what)),
    }
}

pub(super) fn install(spec: &ServiceSpec) -> Result<InstallOutcome> {
    let sid = match arg_sid(&spec.args) {
        Some(s) => s,
        None => interactive_user_id()?,
    };
    if !is_plain_sid_string(&sid) {
        return Err(SysError::Other(format!("{sid:?} is not a SID")));
    }
    let args = with_user_sid(&spec.args, &sid);
    let info = service_info(spec, &args);
    let manager = open_manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE, "installing the service")?;

    let mut out = InstallOutcome::default();
    let service = match manager.create_service(&info, ACCESS) {
        Ok(s) => s,
        Err(e) if classify(code_of(&e)) == ScmFailure::Exists => {
            let s = manager.open_service(&spec.name, ACCESS).map_err(|e| map_err(e, "opening the service"))?;
            s.change_config(&info).map_err(|e| map_err(e, "updating the service"))?;
            out.notes.push("The service already existed; its definition was updated.".into());
            s
        }
        Err(e) if classify(code_of(&e)) == ScmFailure::MarkedForDelete => {
            return Err(SysError::Other(
                "the previous service is still being deleted; close the Services window and try again".into(),
            ));
        }
        Err(e) => return Err(map_err(e, "creating the service")),
    };
    service.set_description(&spec.description).map_err(|e| map_err(e, "setting the description"))?;
    service.set_delayed_auto_start(true).map_err(|e| map_err(e, "setting delayed start"))?;
    // Restart after a crash: 5 s, 30 s, then 2 min. The counter resets after a quiet day.
    let restart = |secs| ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(secs) };
    let actions = ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86_400)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart(5), restart(30), restart(120)]),
    };
    if let Err(e) = service.update_failure_actions(actions) {
        out.notes.push(format!("Crash-restart actions were not set: {e}"));
    }
    write_reg_string(HKEY_LOCAL_MACHINE, &services_key(&spec.name), "UserSid", &sid)
        .map_err(|e| SysError::Io(io::Error::new(e.kind(), format!("cannot record the user SID: {e}"))))?;

    // A running service keeps its old command line until it restarts.
    if !stop_and_wait(&service, "stopping the old service")? {
        out.notes.push("The service did not stop within 20 seconds; it will use the new definition after a restart.".into());
        return Ok(out);
    }
    start_service(&service, "starting the service")?;
    out.started = true;
    Ok(out)
}

fn open_existing(name: &str, access: ServiceAccess, manager: ServiceManagerAccess, what: &str) -> Result<Option<Service>> {
    let manager = open_manager(manager, what)?;
    match manager.open_service(name, access) {
        Ok(s) => Ok(Some(s)),
        Err(e) if classify(code_of(&e)) == ScmFailure::Missing => Ok(None),
        Err(e) => Err(map_err(e, what)),
    }
}

pub(super) fn uninstall(name: &str) -> Result<()> {
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
    let Some(svc) = open_existing(name, access, ServiceManagerAccess::CONNECT, "removing the service")? else {
        return Ok(());
    };
    // Even a service that refuses to stop can be marked for deletion.
    let _ = stop_and_wait(&svc, "stopping the service");
    match svc.delete() {
        Ok(()) => Ok(()),
        Err(e) if classify(code_of(&e)) == ScmFailure::MarkedForDelete => Ok(()),
        Err(e) => Err(map_err(e, "removing the service")),
    }
}

fn existing_or_missing(name: &str, access: ServiceAccess, what: &str) -> Result<Service> {
    open_existing(name, access, ServiceManagerAccess::CONNECT, what)?
        .ok_or_else(|| SysError::NotFound(std::path::PathBuf::from(name)))
}

pub(super) fn start(name: &str) -> Result<()> {
    let svc = existing_or_missing(name, ServiceAccess::START | ServiceAccess::QUERY_STATUS, "starting the service")?;
    start_service(&svc, "starting the service")
}

pub(super) fn stop(name: &str) -> Result<()> {
    let svc = existing_or_missing(name, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS, "stopping the service")?;
    if stop_and_wait(&svc, "stopping the service")? {
        Ok(())
    } else {
        Err(SysError::Other("the service did not stop within 20 seconds".into()))
    }
}

/// SCM state to ours. Pure.
pub(crate) fn map_state(s: ScmState) -> ServiceState {
    match s {
        ScmState::Running | ScmState::StartPending | ScmState::ContinuePending => ServiceState::Running,
        ScmState::Stopped | ScmState::StopPending => ServiceState::Stopped,
        ScmState::Paused | ScmState::PausePending => ServiceState::Unknown,
    }
}

pub(super) fn status(name: &str) -> Result<ServiceState> {
    let Some(svc) = open_existing(name, ServiceAccess::QUERY_STATUS, ServiceManagerAccess::CONNECT, "querying the service")?
    else {
        return Ok(ServiceState::NotInstalled);
    };
    let st = svc.query_status().map_err(|e| map_err(e, "querying the service"))?;
    Ok(map_state(st.current_state))
}

// ---------------------------------------------------------------------------------------------
// The interactive user
// ---------------------------------------------------------------------------------------------

fn lookup_sid(account: &str) -> Option<String> {
    let name = wide(account);
    let (mut sid_len, mut dom_len) = (0u32, 0u32);
    let mut kind: SID_NAME_USE = 0;
    // SAFETY: size query; null buffers with zero lengths are allowed.
    unsafe { LookupAccountNameW(null(), name.as_ptr(), null_mut(), &mut sid_len, null_mut(), &mut dom_len, &mut kind) };
    if sid_len == 0 {
        return None;
    }
    let mut sid = vec![0u64; (sid_len as usize).div_ceil(8)];
    let mut dom = vec![0u16; dom_len as usize + 1];
    // SAFETY: the buffers are at least as large as the lengths passed.
    let ok = unsafe {
        LookupAccountNameW(null(), name.as_ptr(), sid.as_mut_ptr().cast(), &mut sid_len, dom.as_mut_ptr(), &mut dom_len, &mut kind)
    };
    if ok == 0 {
        return None;
    }
    sid_to_string(sid.as_mut_ptr().cast()).ok()
}

fn session_string(session: u32, class: i32) -> Option<String> {
    let mut p: *mut u16 = null_mut();
    let mut bytes = 0u32;
    // SAFETY: WTS_CURRENT_SERVER_HANDLE is null; `p` receives a WTS-allocated string.
    if unsafe { WTSQuerySessionInformationW(null_mut(), session, class, &mut p, &mut bytes) } == 0 || p.is_null() {
        return None;
    }
    let mut n = 0;
    // SAFETY: the returned buffer is a NUL-terminated UTF-16 string of `bytes` bytes.
    while n < (bytes as usize / 2) && unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` code units were just measured inside the buffer.
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) });
    // SAFETY: `p` came from WTSQuerySessionInformationW.
    unsafe { WTSFreeMemory(p.cast()) };
    Some(s)
}

/// Account name as `DOMAIN\user`, or just `user` when there is no domain. Pure.
pub(crate) fn qualified_account(domain: &str, user: &str) -> Option<String> {
    let (d, u) = (domain.trim(), user.trim());
    if u.is_empty() {
        None
    } else if d.is_empty() {
        Some(u.to_string())
    } else {
        Some(format!("{d}\\{u}"))
    }
}

fn console_user_sid() -> Option<String> {
    // SAFETY: no preconditions.
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == NO_SESSION {
        return None;
    }
    // Needs SeTcbPrivilege, which a plain administrator does not have; then the names route runs.
    let mut token: HANDLE = null_mut();
    // SAFETY: `token` receives a handle we close below.
    if unsafe { WTSQueryUserToken(session, &mut token) } != 0 {
        let sid = token_user_sid(token).ok();
        // SAFETY: `token` was returned above.
        unsafe { CloseHandle(token) };
        if sid.is_some() {
            return sid;
        }
    }
    let user = session_string(session, WTSUserName)?;
    let domain = session_string(session, WTSDomainName).unwrap_or_default();
    lookup_sid(&qualified_account(&domain, &user)?)
}

pub(super) fn interactive_user_id() -> Result<String> {
    match console_user_sid() {
        Some(sid) => Ok(sid),
        None => crate::ipc::current_user_id(),
    }
}

// ---------------------------------------------------------------------------------------------
// Supervisor
// ---------------------------------------------------------------------------------------------

type Body = Box<dyn FnOnce(CancelToken) -> i32 + Send>;

struct Slot {
    name: String,
    body: Body,
}

/// Handed from `run_under_supervisor` to `service_main` (which runs on an SCM thread).
static SLOT: Mutex<Option<Slot>> = Mutex::new(None);
static EXIT: Mutex<Option<i32>> = Mutex::new(None);
static CONSOLE_TOKEN: Mutex<Option<CancelToken>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

define_windows_service!(ffi_service_main, service_main);

fn status_of(state: ScmState, accept: ServiceControlAccept, exit: ServiceExitCode, hint: Duration) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accept,
        exit_code: exit,
        checkpoint: 0,
        wait_hint: hint,
        process_id: None,
    }
}

fn run_body(body: Body, token: CancelToken) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(token))).unwrap_or(101)
}

fn service_main(_arguments: Vec<OsString>) {
    let Some(Slot { name, body }) = lock(&SLOT).take() else { return };
    let token = CancelToken::new();
    let handler_token = token.clone();
    let handle = service_control_handler::register(&name, move |event| match event {
        ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
            handler_token.cancel();
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    });
    let Ok(handle) = handle else {
        *lock(&EXIT) = Some(1);
        return;
    };
    let accept = ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN;
    let _ = handle.set_service_status(status_of(ScmState::Running, accept, ServiceExitCode::NO_ERROR, Duration::ZERO));
    let code = run_body(body, token);
    *lock(&EXIT) = Some(code);
    let exit = if code == 0 { ServiceExitCode::NO_ERROR } else { ServiceExitCode::ServiceSpecific(code as u32) };
    let _ = handle.set_service_status(status_of(
        ScmState::Stopped,
        ServiceControlAccept::empty(),
        exit,
        Duration::ZERO,
    ));
}

unsafe extern "system" fn console_handler(kind: u32) -> i32 {
    match kind {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT | CTRL_LOGOFF_EVENT => {
            if let Some(t) = lock(&CONSOLE_TOKEN).as_ref() {
                t.cancel();
            }
            1
        }
        _ => 0,
    }
}

fn console_mode(body: Body) -> Result<i32> {
    let token = CancelToken::new();
    *lock(&CONSOLE_TOKEN) = Some(token.clone());
    // SAFETY: `console_handler` matches PHANDLER_ROUTINE and lives for the whole process.
    let added = unsafe { SetConsoleCtrlHandler(Some(console_handler), 1) } != 0;
    let code = run_body(body, token);
    if added {
        // SAFETY: removes the handler added above.
        unsafe { SetConsoleCtrlHandler(Some(console_handler), 0) };
    }
    *lock(&CONSOLE_TOKEN) = None;
    Ok(code)
}

/// Set once the SCM has refused us: this process is a console run. Windows allows only one
/// `StartServiceCtrlDispatcher` call per process (a second one fails with "already running"),
/// so later calls go straight to console mode.
static NOT_A_SERVICE: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);

pub(super) fn run_under_supervisor(name: &str, body: Body) -> Result<i32> {
    if ACTIVE.swap(true, Ordering::SeqCst) {
        return Err(SysError::Other("a service supervisor is already running in this process".into()));
    }
    let result = supervise(name, body);
    ACTIVE.store(false, Ordering::SeqCst);
    result
}

fn supervise(name: &str, body: Body) -> Result<i32> {
    if NOT_A_SERVICE.load(Ordering::SeqCst) {
        return console_mode(body);
    }
    *lock(&SLOT) = Some(Slot { name: name.to_string(), body });
    *lock(&EXIT) = None;
    match service_dispatcher::start(name, ffi_service_main) {
        Ok(()) => Ok(lock(&EXIT).take().unwrap_or(0)),
        Err(e) if code_of(&e) == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT as i32) => {
            // Not started by the SCM: a console run. The body is still in the slot.
            NOT_A_SERVICE.store(true, Ordering::SeqCst);
            match lock(&SLOT).take() {
                Some(slot) => console_mode(slot.body),
                None => Ok(0),
            }
        }
        Err(e) => {
            lock(&SLOT).take();
            Err(map_err(e, "connecting to the service controller"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Supervisor tests share the process-wide slot.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static L: Mutex<()> = Mutex::new(());
        L.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_elevated() -> bool {
        let mut token: HANDLE = null_mut();
        // SAFETY: pseudo handle of the current process; `token` is closed below.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return false;
        }
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        // SAFETY: `e` is a valid TOKEN_ELEVATION and `len` receives its size.
        let ok = unsafe {
            GetTokenInformation(token, TokenElevation, (&mut e as *mut TOKEN_ELEVATION).cast(), size_of::<TOKEN_ELEVATION>() as u32, &mut len)
        };
        // SAFETY: `token` was opened above.
        unsafe { CloseHandle(token) };
        ok != 0 && e.TokenIsElevated != 0
    }

    const MISSING: &str = "dirscape-test-missing-service";

    #[test]
    fn error_codes_are_classified() {
        assert_eq!(classify(Some(5)), ScmFailure::Denied);
        assert_eq!(classify(Some(1060)), ScmFailure::Missing);
        assert_eq!(classify(Some(1073)), ScmFailure::Exists);
        assert_eq!(classify(Some(1062)), ScmFailure::NotActive);
        assert_eq!(classify(Some(1056)), ScmFailure::AlreadyRunning);
        assert_eq!(classify(Some(1072)), ScmFailure::MarkedForDelete);
        assert_eq!(classify(Some(2)), ScmFailure::Other);
        assert_eq!(classify(None), ScmFailure::Other);
    }

    #[test]
    fn definition_is_a_delayed_auto_start_localsystem_own_process_service() {
        let mut spec = ServiceSpec::new(r"C:\Program Files\Dirscape\dirscape-svc.exe");
        spec.args = vec!["run".into()];
        let args = with_user_sid(&spec.args, "S-1-5-21-1-2-3-1001");
        let info = service_info(&spec, &args);
        assert_eq!(info.name, OsString::from("dirscape"));
        assert_eq!(info.start_type, ServiceStartType::AutoStart);
        assert_eq!(info.service_type, ServiceType::OWN_PROCESS);
        assert!(info.account_name.is_none() && info.account_password.is_none());
        let a: Vec<String> = info.launch_arguments.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(a, ["run", "--user-sid", "S-1-5-21-1-2-3-1001"]);
        assert_eq!(arg_sid(&args).as_deref(), Some("S-1-5-21-1-2-3-1001"));
        assert_eq!(arg_sid(&["--user-sid=S-1-5-18".to_string()]).as_deref(), Some("S-1-5-18"));
        assert_eq!(arg_sid(&["run".to_string()]), None);
    }

    #[test]
    fn states_map() {
        assert_eq!(map_state(ScmState::Running), ServiceState::Running);
        assert_eq!(map_state(ScmState::StartPending), ServiceState::Running);
        assert_eq!(map_state(ScmState::Stopped), ServiceState::Stopped);
        assert_eq!(map_state(ScmState::Paused), ServiceState::Unknown);
    }

    #[test]
    fn account_names_are_qualified() {
        assert_eq!(qualified_account("PC", "alice").as_deref(), Some("PC\\alice"));
        assert_eq!(qualified_account("", "alice").as_deref(), Some("alice"));
        assert_eq!(qualified_account("PC", " "), None);
    }

    #[test]
    fn a_missing_service_is_reported_without_elevation() {
        assert_eq!(status(MISSING).unwrap(), ServiceState::NotInstalled);
        uninstall(MISSING).unwrap();
        assert!(matches!(start(MISSING), Err(SysError::NotFound(_))));
        assert!(matches!(stop(MISSING), Err(SysError::NotFound(_))));
        assert_eq!(installed_user_id(MISSING).unwrap(), None);
    }

    #[test]
    fn installing_without_elevation_is_refused_cleanly_and_creates_nothing() {
        if is_elevated() {
            eprintln!("skipped: this session is elevated and a real install must not run in tests");
            return;
        }
        let mut spec = ServiceSpec::new(std::env::current_exe().unwrap());
        spec.name = MISSING.into();
        // Pass the SID explicitly so only the SCM step is exercised.
        spec.args = vec!["run".into(), "--user-sid".into(), "S-1-5-18".into()];
        let err = install(&spec).unwrap_err();
        assert!(matches!(err, SysError::NotElevated(_)), "{err:?}");
        assert_eq!(status(MISSING).unwrap(), ServiceState::NotInstalled);
    }

    #[test]
    fn registry_strings_round_trip_under_the_user_hive() {
        let sub = format!("Software\\DirscapeTest\\{}\\Parameters", std::process::id());
        assert_eq!(read_reg_string(HKEY_CURRENT_USER, &sub, "UserSid").unwrap(), None);
        write_reg_string(HKEY_CURRENT_USER, &sub, "UserSid", "S-1-5-21-1-2-3-1001").unwrap();
        write_reg_string(HKEY_CURRENT_USER, &sub, "UserSid", "S-1-5-21-9-9-9-1002").unwrap();
        assert_eq!(
            read_reg_string(HKEY_CURRENT_USER, &sub, "UserSid").unwrap().as_deref(),
            Some("S-1-5-21-9-9-9-1002")
        );
        let root = wide(&format!("Software\\DirscapeTest\\{}", std::process::id()));
        // SAFETY: deletes only the key created above.
        let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, root.as_ptr()) };
        assert!(rc == 0 || rc == ERROR_FILE_NOT_FOUND, "{rc}");
        let top = wide("Software\\DirscapeTest");
        // SAFETY: removes the now-empty parent created by the first write.
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, top.as_ptr()) };
    }

    #[test]
    fn interactive_user_is_a_real_sid() {
        let sid = interactive_user_id().unwrap();
        assert!(is_plain_sid_string(&sid) && sid.starts_with("S-1-5-"), "{sid}");
    }

    #[test]
    fn console_run_returns_the_body_exit_code() {
        let _g = serial();
        assert_eq!(run_under_supervisor("dirscape-test", Box::new(|_| 9)).unwrap(), 9);
        assert!(lock(&SLOT).is_none() && lock(&CONSOLE_TOKEN).is_none());
        assert_eq!(run_under_supervisor("dirscape-test", Box::new(|_| panic!("boom"))).unwrap(), 101);
    }

    #[test]
    fn the_console_token_is_cancelled_by_the_ctrl_handler() {
        let _g = serial();
        let code = run_under_supervisor(
            "dirscape-test",
            Box::new(|token| {
                // Drive the handler the way Windows does, from another thread.
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(150));
                    // SAFETY: calling our own handler routine with CTRL_C_EVENT.
                    unsafe { console_handler(CTRL_C_EVENT) };
                });
                let t0 = Instant::now();
                while !token.is_cancelled() && t0.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if token.is_cancelled() { 5 } else { 6 }
            }),
        )
        .unwrap();
        assert_eq!(code, 5);
    }
}
