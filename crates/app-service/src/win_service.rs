use crate::runtime::{
    AUTH_FILE_NAME, ServiceConfig, run_service_runtime_with_hooks, save_auth_file,
};
use ntfs_core::UsnCancelHandle;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR,
};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW, SC_HANDLE,
    SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_START, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
    SERVICE_STATUS_HANDLE, SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
    StartServiceW,
};
use windows::core::{PCWSTR, PWSTR};

pub const SERVICE_NAME: &str = "RustEverythingSvc";
pub const SERVICE_DISPLAY_NAME: &str = "Rust Everything Search Service";
pub const SERVICE_DESC: &str =
    "High-speed NTFS $MFT and USN Journal file indexing service for rust-everything.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScmStatusState {
    state: u32,
    checkpoint: u32,
}

impl ScmStatusState {
    const fn new() -> Self {
        Self {
            state: SERVICE_STOPPED.0,
            checkpoint: 0,
        }
    }

    fn set_state(&mut self, next: SERVICE_STATUS_CURRENT_STATE) -> u32 {
        self.state = next.0;
        if next == SERVICE_RUNNING || next == SERVICE_STOPPED {
            self.checkpoint = 0;
        } else {
            self.checkpoint = self.checkpoint.saturating_add(1);
        }
        self.checkpoint
    }

    /// Transitions `START_PENDING -> RUNNING` only. Never overwrites `STOP_PENDING` or `STOPPED`.
    fn try_enter_running(&mut self) -> bool {
        if self.state == SERVICE_START_PENDING.0 {
            self.set_state(SERVICE_RUNNING);
            true
        } else {
            false
        }
    }

    /// Advances checkpoint ONLY while in `START_PENDING` or `STOP_PENDING`.
    fn try_tick_pending(&mut self) -> Option<(SERVICE_STATUS_CURRENT_STATE, u32)> {
        let cur = SERVICE_STATUS_CURRENT_STATE(self.state);
        if cur == SERVICE_START_PENDING || cur == SERVICE_STOP_PENDING {
            self.checkpoint = self.checkpoint.saturating_add(1);
            Some((cur, self.checkpoint))
        } else {
            None
        }
    }

    /// Transitions any active state to `STOP_PENDING` (never re-enters from `STOPPED`).
    fn try_enter_stop_pending(&mut self) -> Option<u32> {
        if self.state == SERVICE_STOPPED.0 {
            return None;
        }
        Some(self.set_state(SERVICE_STOP_PENDING))
    }
}

static SERVICE_CANCEL: OnceLock<UsnCancelHandle> = OnceLock::new();
static SERVICE_CONFIG: OnceLock<ServiceConfig> = OnceLock::new();
static STATUS_HANDLE: OnceLock<usize> = OnceLock::new();
/// Serializes all state transitions, checkpoint increments, and `SetServiceStatus` calls so
/// heartbeat, `on_ready`, `service_ctrl`, and `service_main` can never race or revert state.
static STATUS_LOCK: Mutex<ScmStatusState> = Mutex::new(ScmStatusState::new());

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

fn win_err_code(e: &windows::core::Error) -> u32 {
    let hr = e.code().0 as u32;
    if (hr & 0xFFFF_0000) == 0x8007_0000 {
        hr & 0xFFFF
    } else {
        hr
    }
}

fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// Resolves a potentially relative path against `base_dir` (usually current working directory)
/// so SCM launches (`C:\Windows\System32`) receive unambiguous absolute paths.
pub fn absolutize_path_with_base(p: &Path, base_dir: &Path) -> PathBuf {
    let combined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    };
    if let Ok(canon) = std::fs::canonicalize(&combined) {
        strip_verbatim(&canon)
    } else {
        strip_verbatim(&combined)
    }
}

/// Returns a cloned `ServiceConfig` with all filesystem path options resolved to absolute paths.
pub fn absolutize_service_config(cfg: &ServiceConfig, base_dir: &Path) -> ServiceConfig {
    let mut out = cfg.clone();
    out.cache_dir = absolutize_path_with_base(&cfg.cache_dir, base_dir);
    out.auth_file = cfg
        .auth_file
        .as_ref()
        .map(|p| absolutize_path_with_base(p, base_dir));
    out.extra_folders = cfg
        .extra_folders
        .iter()
        .map(|p| absolutize_path_with_base(p, base_dir))
        .collect();
    out.efu_files = cfg
        .efu_files
        .iter()
        .map(|p| absolutize_path_with_base(p, base_dir))
        .collect();
    out
}

/// Quotes a single argument according to Windows `CommandLineToArgvW` / CRT argv rules,
/// preventing whitespace splitting, trailing-backslash escape bugs, and argument injection.
pub fn quote_win_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty()
        || arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '"'));
    if !needs_quotes {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // Double all pending backslashes, then escape the quote itself.
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            c => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(c);
            }
        }
    }
    // Double any trailing backslashes so they don't escape the closing quote.
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Builds the full SCM `lpBinaryPathName` command line with proper quoting of `exe` and every flag.
/// Never embeds plaintext HTTP/ETP credentials in `ImagePath` (uses `auth_file` instead).
pub fn build_service_command_line(
    exe: &Path,
    cfg: &ServiceConfig,
    auth_file: Option<&Path>,
) -> String {
    let exe_str = exe.to_string_lossy();
    let exe_quoted = if exe_str.contains('"') {
        quote_win_arg(&exe_str)
    } else {
        // Always quote the executable path per SCM best practice (prevents unquoted service path hijacking).
        let mut s = String::with_capacity(exe_str.len() + 2);
        s.push('"');
        s.push_str(&exe_str);
        if exe_str.ends_with('\\') {
            s.push('\\');
        }
        s.push('"');
        s
    };

    let mut parts = vec![exe_quoted, "--service".to_string()];
    if let Some(ref addr) = cfg.http_bind {
        parts.push("--http".into());
        parts.push(quote_win_arg(addr));
    }
    if cfg.http_download {
        parts.push("--http-download".into());
    }
    if let Some(ref cors) = cfg.http_cors {
        parts.push("--http-cors".into());
        parts.push(quote_win_arg(cors));
    }
    if let Some(ref addr) = cfg.etp_bind {
        parts.push("--etp".into());
        parts.push(quote_win_arg(addr));
    }
    if let Some(af) = auth_file {
        parts.push("--auth-file".into());
        parts.push(quote_win_arg(&af.to_string_lossy()));
    }
    parts.push("--cache-dir".into());
    parts.push(quote_win_arg(&cfg.cache_dir.to_string_lossy()));
    if cfg.pipe_name != ipc_protocol::DEFAULT_PIPE_NAME {
        parts.push("--pipe".into());
        parts.push(quote_win_arg(&cfg.pipe_name));
    }
    for folder in &cfg.extra_folders {
        parts.push("--folder".into());
        parts.push(quote_win_arg(&folder.to_string_lossy()));
    }
    for efu in &cfg.efu_files {
        parts.push("--efu".into());
        parts.push(quote_win_arg(&efu.to_string_lossy()));
    }
    parts.join(" ")
}

pub fn install_service(cfg: &ServiceConfig) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let cwd = std::env::current_dir().map_err(|e| format!("current_dir failed: {e}"))?;
    let abs_cfg = absolutize_service_config(cfg, &cwd);

    // Persist any credentials in a SYSTEM/Admin-only config file instead of world-readable SCM ImagePath.
    let auth_file_path = if abs_cfg.http_auth.is_some() || abs_cfg.etp_auth.is_some() {
        let p = abs_cfg
            .auth_file
            .clone()
            .unwrap_or_else(|| abs_cfg.cache_dir.join(AUTH_FILE_NAME));
        save_auth_file(&p, abs_cfg.http_auth.as_ref(), abs_cfg.etp_auth.as_ref())?;
        Some(p)
    } else if let Some(ref existing) = abs_cfg.auth_file {
        Some(existing.clone())
    } else {
        let stale = abs_cfg.cache_dir.join(AUTH_FILE_NAME);
        if stale.exists() {
            let _ = std::fs::remove_file(stale);
        }
        None
    };

    let bin_path = build_service_command_line(&exe, &abs_cfg, auth_file_path.as_deref());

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
                SERVICE_ALL_ACCESS,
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

/// Polls `QueryServiceStatus` until the service reaches `SERVICE_STOPPED` or `timeout` elapses.
fn wait_for_service_stopped(svc: SC_HANDLE, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: Queries current SCM state for open service handle.
        unsafe { QueryServiceStatus(svc, &mut status) }
            .map_err(|e| format!("QueryServiceStatus failed: {e}"))?;
        if status.dwCurrentState == SERVICE_STOPPED {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for service '{SERVICE_NAME}' to stop (state={})",
                status.dwCurrentState.0
            ));
        }
        let hint_ms = (status.dwWaitHint / 10).clamp(100, 1000);
        std::thread::sleep(Duration::from_millis(u64::from(hint_ms)));
    }
}

pub fn uninstall_service() -> Result<(), String> {
    let scm = ScHandleGuard(
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }
            .map_err(|e| format!("OpenSCManagerW failed (run as Administrator): {e}"))?,
    );
    let name_w = to_wide_null(SERVICE_NAME);
    let svc = ScHandleGuard(
        unsafe { OpenServiceW(scm.0, PCWSTR(name_w.as_ptr()), SERVICE_ALL_ACCESS) }
            .map_err(|e| format!("OpenServiceW failed: {e}"))?,
    );

    let mut status = SERVICE_STATUS::default();
    match unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) } {
        Ok(()) => {
            wait_for_service_stopped(svc.0, Duration::from_secs(30))?;
        }
        Err(e) if win_err_code(&e) == ERROR_SERVICE_NOT_ACTIVE.0 => {}
        Err(e) => {
            tracing::warn!(error = %e, "ControlService(STOP) during uninstall returned error");
            let _ = wait_for_service_stopped(svc.0, Duration::from_secs(10));
        }
    }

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
        unsafe {
            OpenServiceW(
                scm.0,
                PCWSTR(name_w.as_ptr()),
                SERVICE_STOP | SERVICE_QUERY_STATUS,
            )
        }
        .map_err(|e| format!("OpenServiceW failed: {e}"))?,
    );
    let mut status = SERVICE_STATUS::default();
    match unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) } {
        Ok(()) => wait_for_service_stopped(svc.0, Duration::from_secs(30)),
        Err(e) if win_err_code(&e) == ERROR_SERVICE_NOT_ACTIVE.0 => Ok(()),
        Err(e) => Err(format!("ControlService(STOP) failed: {e}")),
    }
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
    let Ok(handle) = (unsafe {
        RegisterServiceCtrlHandlerExW(PCWSTR(name_w.as_ptr()), Some(service_ctrl), None)
    }) else {
        return;
    };
    let handle_raw = handle.0 as usize;
    let _ = STATUS_HANDLE.set(handle_raw);
    set_status_locked(handle, SERVICE_START_PENDING, 0, 0, 10_000);

    let Ok(cancel) = UsnCancelHandle::new() else {
        tracing::error!("failed to allocate UsnCancelHandle in service_main");
        set_status_locked(
            handle,
            SERVICE_STOPPED,
            ERROR_SERVICE_SPECIFIC_ERROR.0,
            1,
            0,
        );
        return;
    };
    let _ = SERVICE_CANCEL.set(cancel.clone());
    let config = SERVICE_CONFIG.get().cloned().unwrap_or_default();

    // Background SCM progress heartbeat: atomically checks & bumps dwCheckPoint under `STATUS_LOCK`
    // only while still in START_PENDING or STOP_PENDING (cannot revert RUNNING/STOPPED!).
    let hb_stop = Arc::new(AtomicBool::new(false));
    let hb_flag = Arc::clone(&hb_stop);
    let hb_cancel = UsnCancelHandle::new().unwrap_or_else(|_| cancel.clone());
    let hb_wake = hb_cancel.clone();
    let hb_thread = std::thread::Builder::new()
        .name("scm-heartbeat".into())
        .spawn(move || {
            while !hb_flag.load(Ordering::Relaxed) {
                if hb_cancel.wait_timeout(Duration::from_millis(1500)) {
                    break;
                }
                if hb_flag.load(Ordering::Relaxed) {
                    break;
                }
                tick_pending_heartbeat(SERVICE_STATUS_HANDLE(handle_raw as *mut c_void));
            }
        })
        .ok();

    let on_ready = Box::new(move || {
        transition_start_to_running(SERVICE_STATUS_HANDLE(handle_raw as *mut c_void));
    });

    let res = run_service_runtime_with_hooks(config, cancel, Some(on_ready));

    hb_stop.store(true, Ordering::SeqCst);
    hb_wake.cancel();
    if let Some(t) = hb_thread {
        let _ = t.join();
    }

    match res {
        Ok(()) => set_status_locked(handle, SERVICE_STOPPED, NO_ERROR.0, 0, 0),
        Err(err) => {
            tracing::error!(error = %err, "service runtime terminated with error");
            set_status_locked(
                handle,
                SERVICE_STOPPED,
                ERROR_SERVICE_SPECIFIC_ERROR.0,
                1,
                0,
            );
        }
    }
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
                enter_stop_pending_locked(SERVICE_STATUS_HANDLE(raw as *mut c_void));
            }
            if let Some(c) = SERVICE_CANCEL.get() {
                c.cancel();
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => {
            if let Some(&raw) = STATUS_HANDLE.get() {
                report_current_locked(SERVICE_STATUS_HANDLE(raw as *mut c_void));
            }
            NO_ERROR.0
        }
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

fn push_status_to_scm(
    handle: SERVICE_STATUS_HANDLE,
    state: SERVICE_STATUS_CURRENT_STATE,
    checkpoint: u32,
    win32_exit_code: u32,
    service_specific_exit_code: u32,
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
        dwWin32ExitCode: win32_exit_code,
        dwServiceSpecificExitCode: service_specific_exit_code,
        dwCheckPoint: checkpoint,
        dwWaitHint: wait_hint_ms,
    };
    // SAFETY: Reports service lifecycle transition to SCM while caller holds `STATUS_LOCK`.
    let _ = unsafe { SetServiceStatus(handle, &status) };
}

fn set_status_locked(
    handle: SERVICE_STATUS_HANDLE,
    state: SERVICE_STATUS_CURRENT_STATE,
    win32_exit_code: u32,
    service_specific_exit_code: u32,
    wait_hint_ms: u32,
) {
    let mut guard = STATUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cp = guard.set_state(state);
    push_status_to_scm(
        handle,
        state,
        cp,
        win32_exit_code,
        service_specific_exit_code,
        wait_hint_ms,
    );
}

fn transition_start_to_running(handle: SERVICE_STATUS_HANDLE) {
    let mut guard = STATUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if guard.try_enter_running() {
        push_status_to_scm(handle, SERVICE_RUNNING, 0, 0, 0, 0);
    }
}

fn tick_pending_heartbeat(handle: SERVICE_STATUS_HANDLE) {
    let mut guard = STATUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((st, cp)) = guard.try_tick_pending() {
        push_status_to_scm(handle, st, cp, 0, 0, 10_000);
    }
}

fn enter_stop_pending_locked(handle: SERVICE_STATUS_HANDLE) {
    let mut guard = STATUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cp) = guard.try_enter_stop_pending() {
        push_status_to_scm(handle, SERVICE_STOP_PENDING, cp, 0, 0, 10_000);
    }
}

fn report_current_locked(handle: SERVICE_STATUS_HANDLE) {
    let guard = STATUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let st = SERVICE_STATUS_CURRENT_STATE(guard.state);
    let hint = if st == SERVICE_START_PENDING || st == SERVICE_STOP_PENDING {
        10_000
    } else {
        0
    };
    push_status_to_scm(handle, st, guard.checkpoint, 0, 0, hint);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scm_status_state_machine_prevents_races() {
        let mut st = ScmStatusState::new();
        assert_eq!(st.set_state(SERVICE_START_PENDING), 1);
        assert_eq!(st.try_tick_pending(), Some((SERVICE_START_PENDING, 2)));

        // Transition START_PENDING -> RUNNING resets checkpoint; heartbeat afterwards is a no-op!
        assert!(st.try_enter_running());
        assert_eq!(st.state, SERVICE_RUNNING.0);
        assert_eq!(st.checkpoint, 0);
        assert_eq!(st.try_tick_pending(), None);

        // STOP_PENDING accepts heartbeat ticks; on_ready MUST NOT revert STOP_PENDING back to RUNNING!
        assert_eq!(st.try_enter_stop_pending(), Some(1));
        assert!(
            !st.try_enter_running(),
            "on_ready must never overwrite STOP_PENDING"
        );
        assert_eq!(st.state, SERVICE_STOP_PENDING.0);
        assert_eq!(st.try_tick_pending(), Some((SERVICE_STOP_PENDING, 2)));

        // Once STOPPED, neither heartbeat nor stop-pending nor running may re-enter.
        assert_eq!(st.set_state(SERVICE_STOPPED), 0);
        assert_eq!(st.try_tick_pending(), None);
        assert_eq!(st.try_enter_stop_pending(), None);
        assert!(!st.try_enter_running());
    }

    #[test]
    fn test_absolutize_service_config_resolves_relative_paths() {
        let base = Path::new(r"D:\Workspace\App");
        let cfg = ServiceConfig {
            cache_dir: PathBuf::from("rel_cache"),
            auth_file: Some(PathBuf::from(r"secrets\auth.conf")),
            extra_folders: vec![PathBuf::from("docs"), PathBuf::from(r"E:\AlreadyAbs")],
            efu_files: vec![PathBuf::from("list.efu")],
            ..Default::default()
        };
        let abs = absolutize_service_config(&cfg, base);
        assert_eq!(abs.cache_dir, PathBuf::from(r"D:\Workspace\App\rel_cache"));
        assert_eq!(
            abs.auth_file,
            Some(PathBuf::from(r"D:\Workspace\App\secrets\auth.conf"))
        );
        assert_eq!(
            abs.extra_folders[0],
            PathBuf::from(r"D:\Workspace\App\docs")
        );
        assert_eq!(abs.extra_folders[1], PathBuf::from(r"E:\AlreadyAbs"));
        assert_eq!(
            abs.efu_files[0],
            PathBuf::from(r"D:\Workspace\App\list.efu")
        );
    }

    #[test]
    fn test_quote_win_arg_and_command_line_safety() {
        assert_eq!(quote_win_arg("127.0.0.1:8080"), "127.0.0.1:8080");
        assert_eq!(
            quote_win_arg(r"C:\Program Files\My App\"),
            r#""C:\Program Files\My App\\""#
        );
        assert_eq!(
            quote_win_arg(r#"a"b --http-download"#),
            r#""a\"b --http-download""#
        );
        assert_eq!(quote_win_arg(""), r#""""#);

        let cfg = ServiceConfig {
            http_bind: Some("127.0.0.1:8080".into()),
            http_auth: Some(("admin".into(), "supersecret".into())),
            etp_bind: Some("127.0.0.1:2121".into()),
            etp_auth: Some(("etp".into(), "etpsecret".into())),
            cache_dir: PathBuf::from(r"C:\Program Data\rust everything\cache"),
            extra_folders: vec![PathBuf::from(r"D:\My Docs\")],
            efu_files: vec![PathBuf::from(r"E:\Lists\backup 1.efu")],
            pipe_name: r"\\.\pipe\custom-pipe".into(),
            ..Default::default()
        };

        let auth_file = cfg.cache_dir.join(AUTH_FILE_NAME);
        let cmd = build_service_command_line(
            Path::new(r"C:\Program Files\RustEverything\everything-svc.exe"),
            &cfg,
            Some(&auth_file),
        );

        assert!(
            !cmd.contains("supersecret"),
            "plaintext http_auth leaked: {cmd}"
        );
        assert!(
            !cmd.contains("etpsecret"),
            "plaintext etp_auth leaked: {cmd}"
        );
        assert!(
            cmd.starts_with(r#""C:\Program Files\RustEverything\everything-svc.exe" --service"#)
        );
        assert!(
            cmd.contains(
                r#"--auth-file "C:\Program Data\rust everything\cache\service-auth.conf""#
            )
        );
        assert!(cmd.contains(r#"--cache-dir "C:\Program Data\rust everything\cache""#));
        assert!(cmd.contains(r#"--folder "D:\My Docs\\""#));
        assert!(cmd.contains(r#"--efu "E:\Lists\backup 1.efu""#));
        assert!(cmd.contains(r"--pipe \\.\pipe\custom-pipe"));
    }
}
