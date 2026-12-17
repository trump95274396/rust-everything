use crate::runtime::{ServiceConfig, run_service_runtime};
use ntfs_core::UsnCancelHandle;
use std::ffi::c_void;
use std::sync::OnceLock;
use windows::Win32::Foundation::NO_ERROR;
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW,
    SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_HANDLE, SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
    StartServiceW,
};
use windows::core::{PCWSTR, PWSTR};

pub const SERVICE_NAME: &str = "RustEverythingSvc";
pub const SERVICE_DISPLAY_NAME: &str = "Rust Everything Search Service";
pub const SERVICE_DESC: &str =
    "High-speed NTFS $MFT and USN Journal file indexing service for rust-everything.";

static SERVICE_CANCEL: OnceLock<UsnCancelHandle> = OnceLock::new();
static SERVICE_CONFIG: OnceLock<ServiceConfig> = OnceLock::new();
static STATUS_HANDLE: OnceLock<usize> = OnceLock::new();

struct ScHandleGuard(SC_HANDLE);
impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Exclusively owned SCM/Service handle.
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn install_service(cfg: &ServiceConfig) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut bin_path = format!(r#""{}" --service"#, exe.display());
    if let Some(ref addr) = cfg.http_bind {
        bin_path.push_str(&format!(" --http {addr}"));
    }
    if let Some((ref u, ref p)) = cfg.http_auth {
        bin_path.push_str(&format!(" --http-auth {u}:{p}"));
    }
    if cfg.http_download {
        bin_path.push_str(" --http-download");
    }
    if let Some(ref addr) = cfg.etp_bind {
        bin_path.push_str(&format!(" --etp {addr}"));
    }

    let scm = ScHandleGuard(
        // SAFETY: Connects to local Service Control Manager (requires Administrator).
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }
            .map_err(|e| format!("OpenSCManagerW failed (run as Administrator): {e}"))?,
    );

    let name_w = to_wide_null(SERVICE_NAME);
    let disp_w = to_wide_null(SERVICE_DISPLAY_NAME);
    let bin_w = to_wide_null(&bin_path);

    let svc = ScHandleGuard(
        // SAFETY: Registers LocalSystem auto-start Win32 own-process service.
        unsafe {
            CreateServiceW(
                scm.0,
                PCWSTR(name_w.as_ptr()),
                PCWSTR(disp_w.as_ptr()),
                windows::Win32::System::Services::SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(bin_w.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
        }
        .map_err(|e| format!("CreateServiceW failed: {e}"))?,
    );

    let mut desc_w = to_wide_null(SERVICE_DESC);
    let desc = SERVICE_DESCRIPTIONW {
        lpDescription: PWSTR(desc_w.as_mut_ptr()),
    };
    // SAFETY: Sets human-readable service description shown in services.msc.
    let _ = unsafe {
        ChangeServiceConfig2W(
            svc.0,
            SERVICE_CONFIG_DESCRIPTION,
            Some(&desc as *const _ as *const c_void),
        )
    };

    Ok(())
}

pub fn uninstall_service() -> Result<(), String> {
    let scm = ScHandleGuard(
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }
            .map_err(|e| format!("OpenSCManagerW failed (run as Administrator): {e}"))?,
    );
    let name_w = to_wide_null(SERVICE_NAME);
    let svc = ScHandleGuard(
        unsafe {
            OpenServiceW(
                scm.0,
                PCWSTR(name_w.as_ptr()),
                windows::Win32::System::Services::SERVICE_ALL_ACCESS,
            )
        }
        .map_err(|e| format!("OpenServiceW failed: {e}"))?,
    );

    let mut status = SERVICE_STATUS::default();
    let _ = unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) };
    unsafe { DeleteService(svc.0) }.map_err(|e| format!("DeleteService failed: {e}"))?;
    Ok(())
}

pub fn start_service() -> Result<(), String> {
    let scm = ScHandleGuard(
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
            .map_err(|e| format!("OpenSCManagerW failed: {e}"))?,
    );
    let name_w = to_wide_null(SERVICE_NAME);
    let svc = ScHandleGuard(
        unsafe { OpenServiceW(scm.0, PCWSTR(name_w.as_ptr()), SERVICE_START) }
            .map_err(|e| format!("OpenServiceW failed: {e}"))?,
    );
    unsafe { StartServiceW(svc.0, None) }.map_err(|e| format!("StartServiceW failed: {e}"))?;
    Ok(())
}

pub fn stop_service() -> Result<(), String> {
    let scm = ScHandleGuard(
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
            .map_err(|e| format!("OpenSCManagerW failed: {e}"))?,
    );
    let name_w = to_wide_null(SERVICE_NAME);
    let svc = ScHandleGuard(
        unsafe { OpenServiceW(scm.0, PCWSTR(name_w.as_ptr()), SERVICE_STOP) }
            .map_err(|e| format!("OpenServiceW failed: {e}"))?,
    );
    let mut status = SERVICE_STATUS::default();
    unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) }
        .map_err(|e| format!("ControlService(STOP) failed: {e}"))?;
    Ok(())
}

pub fn query_service_status() -> Result<&'static str, String> {
    let scm = ScHandleGuard(
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
            .map_err(|e| format!("OpenSCManagerW failed: {e}"))?,
    );
    let name_w = to_wide_null(SERVICE_NAME);
    let svc = ScHandleGuard(
        unsafe { OpenServiceW(scm.0, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS) }
            .map_err(|e| format!("Service '{SERVICE_NAME}' not installed ({e})"))?,
    );
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(svc.0, &mut status) }
        .map_err(|e| format!("QueryServiceStatus failed: {e}"))?;
    Ok(match status.dwCurrentState {
        SERVICE_RUNNING => "RUNNING",
        SERVICE_STOPPED => "STOPPED",
        SERVICE_START_PENDING => "START_PENDING",
        SERVICE_STOP_PENDING => "STOP_PENDING",
        _ => "OTHER",
    })
}

pub fn run_as_windows_service(config: ServiceConfig) -> Result<(), String> {
    let _ = SERVICE_CONFIG.set(config);
    let mut name_w = to_wide_null(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name_w.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: Hands control to SCM dispatcher; returns only after `service_main` finishes.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .map_err(|e| format!("StartServiceCtrlDispatcherW failed: {e}"))?;
    Ok(())
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name_w = to_wide_null(SERVICE_NAME);
    let Ok(handle) =
        (unsafe { RegisterServiceCtrlHandlerExW(PCWSTR(name_w.as_ptr()), Some(service_ctrl), None) })
    else {
        return;
    };
    let _ = STATUS_HANDLE.set(handle.0 as usize);
    report_status(handle, SERVICE_START_PENDING, 0, 5000);

    let Ok(cancel) = UsnCancelHandle::new() else {
        report_status(handle, SERVICE_STOPPED, 1, 0);
        return;
    };
    let _ = SERVICE_CANCEL.set(cancel.clone());
    let config = SERVICE_CONFIG.get().cloned().unwrap_or_default();

    report_status(handle, SERVICE_RUNNING, 0, 0);
    let exit_code = match run_service_runtime(config, cancel) {
        Ok(()) => 0,
        Err(_) => 1,
    };
    report_status(handle, SERVICE_STOPPED, exit_code, 0);
}

unsafe extern "system" fn service_ctrl(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            if let Some(&raw) = STATUS_HANDLE.get() {
                report_status(
                    SERVICE_STATUS_HANDLE(raw as *mut c_void),
                    SERVICE_STOP_PENDING,
                    0,
                    5000,
                );
            }
            if let Some(c) = SERVICE_CANCEL.get() {
                c.cancel();
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => NO_ERROR.0,
    }
}

fn report_status(
    handle: SERVICE_STATUS_HANDLE,
    state: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE,
    exit_code: u32,
    wait_hint_ms: u32,
) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint_ms,
    };
    // SAFETY: Reports service lifecycle transition to SCM.
    let _ = unsafe { SetServiceStatus(handle, &status) };
}
