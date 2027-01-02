#![cfg(target_os = "windows")]

use crate::config::AppConfig;
use crate::platform::windows::invoke_send_sas_local;
use crate::service_ipc::{
    ServiceRequest, ServiceResponse, WINDOWS_SERVICE_DISPLAY_NAME, WINDOWS_SERVICE_NAME,
    WINDOWS_SERVICE_PIPE, decode_line, encode_line,
};
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::Notify;
use tracing::{info, warn};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    DuplicateTokenEx, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SecurityImpersonation,
    TOKEN_ALL_ACCESS, TokenPrimary,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
    TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, CreateProcessAsUserW, DETACHED_PROCESS, INFINITE, OpenEventW,
    OpenProcess, OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION,
    STARTF_USESHOWWINDOW, STARTUPINFOW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, TerminateProcess,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{BOOL, PCWSTR, PWSTR, w};
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_dispatcher;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

/// Install (or update) `RelayDeskService` as an AutoStart LocalSystem Windows Service
/// running `<exe> --service`, and start it immediately.
pub fn install_service(exe_path: &Path) -> Result<()> {
    let shared_cfg = AppConfig::shared_service_path_for_exe(Some(exe_path));
    if !shared_cfg.exists() {
        let user_cfg_path = AppConfig::default_path();
        let user_cfg = if user_cfg_path != shared_cfg && user_cfg_path.exists() {
            AppConfig::load_or_default(&user_cfg_path)
        } else {
            AppConfig::default()
        };
        user_cfg.save(&shared_cfg)?;
    }

    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("failed to open Windows Service Control Manager (run as Administrator)")?;

    let info = ServiceInfo {
        name: OsString::from(WINDOWS_SERVICE_NAME),
        display_name: OsString::from(WINDOWS_SERVICE_DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe_path.to_path_buf(),
        launch_arguments: vec![OsString::from("--service")],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };

    let service = match manager.create_service(
        &info,
        ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS,
    ) {
        Ok(svc) => svc,
        Err(_) => {
            let svc = manager.open_service(
                WINDOWS_SERVICE_NAME,
                ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS,
            )?;
            svc.change_config(&info)?;
            svc
        }
    };

    let _ = service.set_description(
        "Allows unattended remote control including Windows lock screen unlock and UAC prompts.",
    );
    if service.query_status()?.current_state != ServiceState::Running {
        service.start::<&str>(&[])?;
    }
    Ok(())
}

/// Launch `<current_exe> <flag>` with Windows UAC elevation (`runas`) from a non-elevated GUI.
/// Used by the GUI 1-click "Install Service" / "Uninstall Service" buttons.
pub fn launch_elevated_service_command(flag: &str) -> Result<()> {
    let exe = std::env::current_exe().context("cannot determine current_exe")?;
    let exe_w: Vec<u16> = exe
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let param_w: Vec<u16> = flag.encode_utf16().chain(std::iter::once(0)).collect();
    let res = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(exe_w.as_ptr()),
            PCWSTR(param_w.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) <= 32 {
        bail!("UAC elevation was canceled or ShellExecuteW failed (code {})", res.0 as isize);
    }
    Ok(())
}

/// Stop and remove `RelayDeskService` from Windows SCM.
pub fn uninstall_service() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("failed to open SCM (run as Administrator)")?;
    let service = manager
        .open_service(
            WINDOWS_SERVICE_NAME,
            ServiceAccess::STOP | ServiceAccess::QUERY_STATUS | ServiceAccess::DELETE,
        )
        .context("RelayDeskService is not installed")?;

    if service.query_status()?.current_state != ServiceState::Stopped {
        let _ = service.stop();
        for _ in 0..20 {
            if service.query_status()?.current_state == ServiceState::Stopped {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    service.delete().context("failed to delete RelayDeskService")?;
    Ok(())
}

windows_service::define_windows_service!(ffi_service_main, service_main);

/// Entry point invoked by Windows SCM when launched with `--service`.
pub fn run_windows_service() -> Result<()> {
    service_dispatcher::start(WINDOWS_SERVICE_NAME, ffi_service_main)
        .context("service_dispatcher::start failed (must be started by Windows SCM)")
}

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = run_service_inner() {
        warn!(error = %e, "RelayDeskService exited with error");
    }
}

struct SharedServiceState {
    stop_flag: AtomicBool,
    reload_flag: AtomicBool,
    active_session_id: AtomicU32,
    worker_pid: Mutex<Option<u32>>,
    config_path: PathBuf,
    wake: Notify,
}

fn run_service_inner() -> Result<()> {
    let exe_path = std::env::current_exe().context("cannot determine current_exe")?;
    let shared_cfg = AppConfig::shared_service_path_for_exe(Some(&exe_path));

    let shared = Arc::new(SharedServiceState {
        stop_flag: AtomicBool::new(false),
        reload_flag: AtomicBool::new(false),
        active_session_id: AtomicU32::new(0),
        worker_pid: Mutex::new(None),
        config_path: shared_cfg.clone(),
        wake: Notify::new(),
    });

    let shared_ctrl = Arc::clone(&shared);
    let status_handle = service_control_handler::register(WINDOWS_SERVICE_NAME, move |control| {
        match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                shared_ctrl.stop_flag.store(true, Ordering::Release);
                shared_ctrl.wake.notify_one();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::SessionChange(_) => {
                shared_ctrl.wake.notify_one();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    })?;

    let set_state = |state: ServiceState, accept: ServiceControlAccept| {
        let _ = status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        });
    };

    set_state(
        ServiceState::Running,
        ServiceControlAccept::STOP
            | ServiceControlAccept::SHUTDOWN
            | ServiceControlAccept::SESSION_CHANGE,
    );

    let rt = tokio::runtime::Runtime::new()?;
    let ipc_shared = Arc::clone(&shared);
    let ipc_task = rt.spawn(async move {
        run_named_pipe_server(ipc_shared).await;
    });

    let mut child: Option<ManagedWorker> = None;

    while !shared.stop_flag.load(Ordering::Acquire) {
        let active_sid = unsafe { WTSGetActiveConsoleSessionId() };
        shared.active_session_id.store(active_sid, Ordering::Relaxed);

        let need_reload = shared.reload_flag.swap(false, Ordering::AcqRel);
        let child_exited = child.as_ref().is_some_and(|w| !w.is_alive());
        let session_changed = child.as_ref().is_some_and(|w| w.session_id != active_sid);

        if need_reload || child_exited || session_changed {
            if let Some(old) = child.take() {
                old.terminate();
            }
            if let Ok(mut guard) = shared.worker_pid.lock() {
                *guard = None;
            }
        }

        if child.is_none() && active_sid != u32::MAX {
            match spawn_system_worker_in_session(&exe_path, &shared_cfg, active_sid) {
                Ok(worker) => {
                    info!(pid = worker.pid, session_id = active_sid, "spawned SYSTEM host worker");
                    if let Ok(mut guard) = shared.worker_pid.lock() {
                        *guard = Some(worker.pid);
                    }
                    child = Some(worker);
                }
                Err(e) => {
                    warn!(error = %e, session_id = active_sid, "failed to spawn SYSTEM worker; retrying");
                }
            }
        }

        rt.block_on(async {
            let _ = tokio::time::timeout(Duration::from_secs(1), shared.wake.notified()).await;
        });
    }

    if let Some(old) = child.take() {
        old.terminate();
    }
    ipc_task.abort();
    set_state(ServiceState::Stopped, ServiceControlAccept::empty());
    Ok(())
}

static STOP_EVENT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Block until the parent signals the named graceful-shutdown Win32 event.
/// Returns `true` if the event was signaled, or `false` if opening/waiting failed.
pub fn wait_for_stop_event(name: &str) -> bool {
    let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        if let Ok(handle) = OpenEventW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            PCWSTR(name_w.as_ptr()),
        ) {
            let signaled = WaitForSingleObject(handle, INFINITE) == WAIT_OBJECT_0;
            let _ = CloseHandle(handle);
            signaled
        } else {
            false
        }
    }
}

struct ManagedWorker {
    handle: HANDLE,
    stop_event: Option<HANDLE>,
    pid: u32,
    session_id: u32,
}

impl ManagedWorker {
    fn is_alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.handle, 0) != WAIT_OBJECT_0 }
    }

    fn terminate(self) {
        unsafe {
            // Signal the worker to shut down gracefully first so `HostEngine::stop_and_wait`,
            // `AutoVddLease::drop`, and `PrivacyBlackoutGuard::drop` run before exit.
            let mut exited = false;
            if let Some(ev) = self.stop_event {
                let _ = SetEvent(ev);
                if WaitForSingleObject(self.handle, 1500) == WAIT_OBJECT_0 {
                    exited = true;
                }
                let _ = CloseHandle(ev);
            }
            if !exited {
                let _ = TerminateProcess(self.handle, 0);
                let _ = WaitForSingleObject(self.handle, 2000);
            }
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Find `winlogon.exe` in `target_session`, duplicate its `LocalSystem` token, and launch
/// `<exe> --host-only --service-worker --config <cfg>` inside that active console session.
fn spawn_system_worker_in_session(
    exe_path: &Path,
    config_path: &Path,
    target_session: u32,
) -> Result<ManagedWorker> {
    let winlogon_pid = find_winlogon_pid(target_session)
        .with_context(|| format!("winlogon.exe not found in session {target_session}"))?;

    unsafe {
        let proc = OpenProcess(PROCESS_QUERY_INFORMATION, false, winlogon_pid)
            .context("OpenProcess(winlogon.exe) failed")?;
        let mut raw_token = HANDLE::default();
        let open_tok = OpenProcessToken(proc, TOKEN_ALL_ACCESS, &mut raw_token);
        let _ = CloseHandle(proc);
        open_tok.context("OpenProcessToken(winlogon.exe) failed")?;

        let mut dup_token = HANDLE::default();
        let dup_res = DuplicateTokenEx(
            raw_token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut dup_token,
        );
        let _ = CloseHandle(raw_token);
        dup_res.context("DuplicateTokenEx failed")?;

        let stop_event_name = format!(
            "Global\\RelayDeskWorkerStop-{}-{}",
            std::process::id(),
            STOP_EVENT_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let stop_event_w: Vec<u16> = stop_event_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let stop_event = CreateEventW(None, true, false, PCWSTR(stop_event_w.as_ptr())).ok();

        let cmd = if stop_event.is_some() {
            format!(
                "\"{}\" --host-only --service-worker --config \"{}\" --stop-event \"{}\"",
                exe_path.display(),
                config_path.display(),
                stop_event_name
            )
        } else {
            format!(
                "\"{}\" --host-only --service-worker --config \"{}\"",
                exe_path.display(),
                config_path.display()
            )
        };
        let mut cmd_w: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
        let mut desktop_w: Vec<u16> = "winsta0\\default"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: 0,
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();

        let launch_res = CreateProcessAsUserW(
            Some(dup_token),
            PCWSTR::null(),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            DETACHED_PROCESS | CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        );
        let _ = CloseHandle(dup_token);
        if let Err(e) = launch_res {
            if let Some(ev) = stop_event {
                let _ = CloseHandle(ev);
            }
            return Err(e).context("CreateProcessAsUserW failed");
        }

        let _ = CloseHandle(pi.hThread);
        Ok(ManagedWorker {
            handle: pi.hProcess,
            stop_event,
            pid: pi.dwProcessId,
            session_id: target_session,
        })
    }
}

fn find_winlogon_pid(target_session: u32) -> Option<u32> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = None;
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if name.eq_ignore_ascii_case("winlogon.exe") {
                    let mut sid = u32::MAX;
                    if ProcessIdToSessionId(entry.th32ProcessID, &mut sid).is_ok()
                        && sid == target_session
                    {
                        found = Some(entry.th32ProcessID);
                        break;
                    }
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        found
    }
}

const MAX_IPC_LINE_BYTES: u64 = 64 * 1024;

/// Named-pipe IPC server allowing the desktop GUI (even non-elevated) and the SYSTEM worker
/// to query status, request config reload, or invoke Session-0 `SendSAS(FALSE)`.
async fn run_named_pipe_server(shared: Arc<SharedServiceState>) {
    let mut first_instance = true;
    loop {
        if shared.stop_flag.load(Ordering::Acquire) {
            break;
        }
        let server = match create_accessible_pipe_server(first_instance) {
            Ok(s) => {
                first_instance = false;
                s
            }
            Err(e) => {
                warn!(
                    error = %e,
                    first_instance,
                    "failed to create service named pipe; retrying"
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        if server.connect().await.is_err() {
            continue;
        }

        let shared_conn = Arc::clone(&shared);
        tokio::spawn(async move {
            let mut reader = BufReader::new(server.take(MAX_IPC_LINE_BYTES + 1));
            let mut line = String::new();
            let bytes_read = match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            let resp = if (bytes_read as u64) > MAX_IPC_LINE_BYTES || !line.ends_with('\n') {
                ServiceResponse::Error {
                    message: format!(
                        "IPC request exceeded {MAX_IPC_LINE_BYTES}-byte limit or lacked newline"
                    ),
                }
            } else {
                match decode_line::<ServiceRequest>(&line) {
                    Ok(ServiceRequest::Status) => ServiceResponse::Status {
                        running: !shared_conn.stop_flag.load(Ordering::Relaxed),
                        active_session_id: shared_conn.active_session_id.load(Ordering::Relaxed),
                        worker_pid: shared_conn.worker_pid.lock().ok().and_then(|g| *g),
                        config_path: shared_conn.config_path.display().to_string(),
                    },
                    Ok(ServiceRequest::ReloadConfig) => {
                        shared_conn.reload_flag.store(true, Ordering::Release);
                        shared_conn.wake.notify_one();
                        ServiceResponse::Ok
                    }
                    Ok(ServiceRequest::SendSas) => match invoke_send_sas_local() {
                        Ok(()) => ServiceResponse::Ok,
                        Err(e) => ServiceResponse::Error {
                            message: e.to_string(),
                        },
                    },
                    Err(e) => ServiceResponse::Error {
                        message: format!("invalid IPC request: {e}"),
                    },
                }
            };
            if let Ok(encoded) = encode_line(&resp) {
                let mut pipe = reader.into_inner().into_inner();
                let _ = pipe.write_all(encoded.as_bytes()).await;
                let _ = pipe.flush().await;
            }
        });
    }
}

fn create_accessible_pipe_server(
    first_instance: bool,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    // Allow Interactive Users (local desktop GUI) read/write + SYSTEM & Administrators full control,
    // blocking remote/network/batch accounts.
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:(A;;GRGW;;;IU)(A;;GA;;;SY)(A;;GA;;;BA)"),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .context("ConvertStringSecurityDescriptorToSecurityDescriptorW failed")?;

        let mut sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: BOOL(0),
        };
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first_instance)
            .reject_remote_clients(true);
        let pipe = opts.create_with_security_attributes_raw(
            WINDOWS_SERVICE_PIPE,
            (&mut sa as *mut SECURITY_ATTRIBUTES).cast(),
        );
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        Ok(pipe?)
    }
}

/// Send a synchronous JSON-line IPC request to `\\.\pipe\relaydesk-service`.
/// Uses blocking OS file I/O rather than spawning a Tokio runtime so it is safe to call
/// from UI threads, dedicated OS threads, or inside existing Tokio worker tasks.
fn send_ipc_request_sync(req: &ServiceRequest) -> Result<ServiceResponse> {
    use std::io::{BufRead, Read, Write};

    const ERROR_PIPE_BUSY: i32 = 231;
    let mut last_err = None;
    let mut pipe_opt = None;
    for _ in 0..5 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(WINDOWS_SERVICE_PIPE)
        {
            Ok(f) => {
                pipe_opt = Some(f);
                break;
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.into()),
        }
    }
    let mut pipe = match pipe_opt {
        Some(p) => p,
        None => return Err(last_err.unwrap().into()),
    };

    let encoded = encode_line(req)?;
    pipe.write_all(encoded.as_bytes())?;
    pipe.flush()?;

    let mut reader = std::io::BufReader::new(pipe.take(MAX_IPC_LINE_BYTES + 1));
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if (n as u64) > MAX_IPC_LINE_BYTES {
        bail!("service IPC response exceeded {MAX_IPC_LINE_BYTES}-byte limit");
    }
    Ok(decode_line(&line)?)
}

pub fn query_service_status() -> Option<ServiceResponse> {
    send_ipc_request_sync(&ServiceRequest::Status).ok()
}

/// If `RelayDeskService` is running, return the active config path it reports over IPC
/// (falling back to [`AppConfig::shared_service_path`] if the reported path is empty).
pub fn running_service_config_path() -> Option<PathBuf> {
    match query_service_status() {
        Some(ServiceResponse::Status {
            running: true,
            config_path,
            ..
        }) => {
            let trimmed = config_path.trim();
            if trimmed.is_empty() {
                Some(AppConfig::shared_service_path())
            } else {
                Some(PathBuf::from(trimmed))
            }
        }
        _ => None,
    }
}

pub fn request_service_reload() -> Result<()> {
    match send_ipc_request_sync(&ServiceRequest::ReloadConfig)? {
        ServiceResponse::Ok => Ok(()),
        ServiceResponse::Error { message } => bail!(message),
        _ => Ok(()),
    }
}

pub fn request_service_send_sas() -> Result<()> {
    match send_ipc_request_sync(&ServiceRequest::SendSas)? {
        ServiceResponse::Ok => Ok(()),
        ServiceResponse::Error { message } => bail!(message),
        _ => Ok(()),
    }
}

pub fn is_service_running() -> bool {
    matches!(
        query_service_status(),
        Some(ServiceResponse::Status { running: true, .. })
    )
}
