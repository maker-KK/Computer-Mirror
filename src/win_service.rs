//! Windows `NT AUTHORITY\SYSTEM` Service, Secure Desktop (`Winlogon` / UAC) Tracking,
//! SYSTEM-safe Workstation Locking, and Software SAS (`Ctrl+Alt+Del`) support.
//!
//! Architecture:
//! - `--service`: Runs under Windows SCM in Session 0 as `LocalSystem`.
//!   Monitors `WTSGetActiveConsoleSessionId()` and launches `ComputerMirrorHost.exe --session-worker`
//!   inside the active physical console session using a duplicated `SYSTEM` primary token with
//!   `TokenSessionId` set to that console session (identical to Splashtop/Sunshine/RustDesk).
//!   Assigns the worker to a kill-on-close Win32 Job Object so orphan workers cannot outlive SCM stop.
//! - `--session-worker`: Runs in the active console session with `SYSTEM` privileges.
//!   Capture and input threads call `sync_thread_to_input_desktop()` so DXGI Desktop Duplication
//!   and `SendInput` seamlessly follow `Default` <-> `Winlogon` (lock screen, login, UAC).
//! - Normal (non-service) user mode continues to work unchanged, and `sync_thread_to_input_desktop()`
//!   safely becomes a quiet no-op whenever the caller lacks permission to open `Winlogon`.

use crate::auth::unix_timestamp_secs;
use crate::config::AppConfig;
use crate::rescue::{
    run_rescue_server_blocking, spawn_rescue_server, spawn_rescue_server_with_retry,
    RescueBackend, RescueConfigOverrides, RescueOsKind, RescueServerHandle, WorkerHealthSnapshot,
};
use crate::win_host_ui::host_log;
use std::ffi::c_void;
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, FreeLibrary, GetLastError, ERROR_CALL_NOT_IMPLEMENTED, ERROR_NO_TOKEN,
    GENERIC_ALL, HANDLE, LUID, NO_ERROR, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, ImpersonateLoggedOnUser, LookupPrivilegeValueW,
    RevertToSelf, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId,
    LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ALL_ACCESS,
    TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTSGetActiveConsoleSessionId, WTSQueryUserToken,
};
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
    SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, GetCurrentProcess, GetCurrentThreadId, OpenEventW,
    OpenProcess, OpenProcessToken, ResetEvent, SetEvent, TerminateProcess, WaitForSingleObject,
    CREATE_NO_WINDOW, PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, STARTUPINFOW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};

pub const SERVICE_NAME: &str = "ComputerMirrorService";
const WORKER_STOP_EVENT_NAME: &str = "Global\\ComputerMirrorV2WorkerStop";
const WORKER_HEARTBEAT_EVENT_NAME: &str = "Global\\ComputerMirrorV2WorkerHeartbeat";
const DESKTOP_ACCESS_FALLBACK: u32 = 0x0001 | 0x0002 | 0x0040 | 0x0080 | 0x0100; // READ|CREATE|WRITE|ENUM|SWITCH
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const EVENT_SYNCHRONIZE: u32 = 0x0010_0000;
const EVENT_MODIFY_STATE: u32 = 0x0002;
const WORKER_STARTUP_GRACE: Duration = Duration::from_secs(25);
const WORKER_HEARTBEAT_STALE: Duration = Duration::from_secs(18);
const WORKER_WATCHDOG_HANG: Duration = Duration::from_secs(35);
const WORKER_WATCHDOG_COOLDOWN: Duration = Duration::from_secs(90);

const SHTDN_REASON_MAJOR_APPLICATION: u32 = 0x0004_0000;
const SHTDN_REASON_MINOR_MAINTENANCE: u32 = 0x0000_0001;
const SHTDN_REASON_FLAG_PLANNED: u32 = 0x8000_0000;

static SERVICE_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
static SERVICE_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SESSION_CHANGE_SIGNALED: AtomicBool = AtomicBool::new(false);
static SERVICE_STATUS_HANDLE_RAW: AtomicUsize = AtomicUsize::new(0);
static SERVICE_CHECKPOINT: AtomicU32 = AtomicU32::new(1);

#[link(name = "user32")]
extern "system" {
    fn LockWorkStation() -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn InitiateSystemShutdownExW(
        lp_machine_name: *const u16,
        lp_message: *const u16,
        dw_timeout: u32,
        b_force_apps_closed: i32,
        b_reboot_after_shutdown: i32,
        dw_reason: u32,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn SetThreadExecutionState(es_flags: u32) -> u32;
}

const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
const ES_CONTINUOUS: u32 = 0x8000_0000;

/// Wakes a powered-off display (for example, Windows 11's 60-second `VIDEOCONLOCK`
/// display-off timeout on the post-reboot `Winlogon` sign-in screen) without moving
/// the cursor or injecting clicks/keystrokes.
pub fn wake_display_for_remote_session() {
    unsafe {
        let _ = SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
    }
    let _ = sync_thread_to_input_desktop();
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: crate::win_input::CM_SYNTHETIC_EXTRA_INFO,
            },
        },
    };
    unsafe {
        let _ = SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
    }
}

/// Keeps the Windows display & system awake on the current thread while an interactive
/// remote session is open (prevents `VIDEOCONLOCK` from blanking the pre-login screen
/// mid-login) and restores normal power management automatically on drop.
pub struct RemoteDisplayWakeGuard {
    active: bool,
}

impl RemoteDisplayWakeGuard {
    pub fn acquire(active: bool) -> Self {
        if active {
            wake_display_for_remote_session();
            unsafe {
                let _ = SetThreadExecutionState(
                    ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED,
                );
            }
        }
        Self { active }
    }
}

impl Drop for RemoteDisplayWakeGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Marks this process as running in service or session-worker mode (`SYSTEM` context).
pub fn set_service_mode(active: bool) {
    SERVICE_MODE_ACTIVE.store(active, Ordering::Release);
    if active {
        enable_service_privileges();
    }
}

/// Explicitly enables `LocalSystem` token privileges needed for session spawning,
/// `WTSQueryUserToken` / `CreateProcessAsUserW` fallback locking, and remote OS reboot.
pub fn enable_service_privileges() {
    const PRIVS: [&str; 4] = [
        "SeTcbPrivilege",
        "SeAssignPrimaryTokenPrivilege",
        "SeIncreaseQuotaPrivilege",
        "SeShutdownPrivilege",
    ];
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
            || token.is_null()
        {
            return;
        }
        for name in PRIVS {
            let mut luid = LUID {
                LowPart: 0,
                HighPart: 0,
            };
            let wname = wide(name);
            if LookupPrivilegeValueW(null(), wname.as_ptr(), &mut luid) != 0 {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                let _ = AdjustTokenPrivileges(token, 0, &tp, 0, null_mut(), null_mut());
            }
        }
        let _ = CloseHandle(token);
    }
}

/// Returns true if running as `--service`, `--session-worker`, or under the `SYSTEM` account.
pub fn is_service_or_system_context() -> bool {
    if SERVICE_MODE_ACTIVE.load(Ordering::Acquire) {
        return true;
    }
    std::env::var("USERNAME")
        .map(|u| u.eq_ignore_ascii_case("SYSTEM") || u.ends_with('$'))
        .unwrap_or(false)
}

/// Shared ProgramData directory readable by both `SYSTEM` and interactive users.
pub fn program_data_dir() -> PathBuf {
    let base = std::env::var("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"));
    let dir = base.join("ComputerMirror");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Queries the name of a Win32 desktop handle (e.g. `"Default"`, `"Winlogon"`).
fn desktop_name(hdesk: *mut c_void) -> Option<String> {
    if hdesk.is_null() {
        return None;
    }
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            hdesk,
            UOI_NAME as i32,
            buf.as_mut_ptr().cast(),
            (buf.len() * 2) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Synchronizes the calling thread to the currently active Windows input desktop
/// (`Default`, `Winlogon`, `Screen-saver`, etc.).
///
/// IMPORTANT: Must only be called on threads that do NOT own any Win32 windows or hooks
/// (capture thread and input/control thread are windowless).
/// Returns `true` if the thread was switched to a different desktop, `false` if already on the
/// active desktop or if access was denied (standard non-SYSTEM user on `Winlogon`).
pub fn sync_thread_to_input_desktop() -> bool {
    unsafe {
        let mut input_desk = OpenInputDesktop(0, 0, GENERIC_ALL);
        if input_desk.is_null() {
            input_desk = OpenInputDesktop(0, 0, DESKTOP_ACCESS_FALLBACK);
        }
        if input_desk.is_null() {
            // Expected in non-SYSTEM user mode while `Winlogon` secure desktop is active.
            return false;
        }

        // Do NOT close the handle returned by GetThreadDesktop!
        let cur_desk = GetThreadDesktop(GetCurrentThreadId());
        let cur_name = desktop_name(cur_desk).unwrap_or_default();
        let inp_name = desktop_name(input_desk).unwrap_or_default();

        if !inp_name.is_empty() && cur_name.eq_ignore_ascii_case(&inp_name) {
            let _ = CloseDesktop(input_desk);
            return false;
        }

        let switched = SetThreadDesktop(input_desk) != 0;
        let err = if switched { 0 } else { GetLastError() };
        let _ = CloseDesktop(input_desk);

        if switched {
            host_log(&format!(
                "[desktop] Thread switched desktop: '{cur_name}' -> '{inp_name}'"
            ));
            true
        } else {
            if is_service_or_system_context() {
                host_log(&format!(
                    "[desktop] SetThreadDesktop('{cur_name}' -> '{inp_name}') failed (err={err})"
                ));
            }
            false
        }
    }
}

/// Returns the active input desktop name if accessible (e.g. `"Default"` or `"Winlogon"`).
pub fn current_input_desktop_name() -> Option<String> {
    unsafe {
        let mut input_desk = OpenInputDesktop(0, 0, DESKTOP_ACCESS_FALLBACK);
        if input_desk.is_null() {
            input_desk = OpenInputDesktop(0, 0, 0x0001); // DESKTOP_READOBJECTS
        }
        if input_desk.is_null() {
            return None;
        }
        let name = desktop_name(input_desk);
        let _ = CloseDesktop(input_desk);
        name
    }
}

/// Locks the active Windows workstation safely in both standard user mode and `SYSTEM` service mode.
///
/// In `SYSTEM` mode, `LockWorkStation()` fails unless invoked under the active interactive user's
/// token (impersonation, or fallback `rundll32.exe user32.dll,LockWorkStation` as that user).
pub fn lock_active_session_workstation() -> bool {
    if !is_service_or_system_context() {
        return unsafe { LockWorkStation() != 0 };
    }

    enable_service_privileges();
    unsafe {
        let sid = WTSGetActiveConsoleSessionId();
        if sid == 0 || sid == u32::MAX {
            return false;
        }
        let mut user_token: HANDLE = null_mut();
        if WTSQueryUserToken(sid, &mut user_token) == 0 || user_token.is_null() {
            let err = GetLastError();
            if err == ERROR_NO_TOKEN {
                // No user is logged on to the console session -> already at lock/logon screen.
                host_log(&format!(
                    "[security] Console session {sid} has no logged-on user (ERROR_NO_TOKEN); already locked"
                ));
                return true;
            }
            host_log(&format!(
                "[security] WTSQueryUserToken(session={sid}) failed (err={err}); cannot lock workstation"
            ));
            return false;
        }

        // Attempt 1: Impersonate the logged-on interactive user and invoke LockWorkStation().
        let mut locked = false;
        if ImpersonateLoggedOnUser(user_token) != 0 {
            locked = LockWorkStation() != 0;
            let _ = RevertToSelf();
        }

        // Attempt 2: Fallback via CreateProcessAsUserW -> rundll32.exe user32.dll,LockWorkStation
        if !locked {
            let mut desktop = wide(r"WinSta0\Default");
            let mut cmd = wide("rundll32.exe user32.dll,LockWorkStation");
            let exe = wide(r"C:\Windows\System32\rundll32.exe");
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = desktop.as_mut_ptr();
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            if CreateProcessAsUserW(
                user_token,
                exe.as_ptr(),
                cmd.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW,
                null(),
                null(),
                &si,
                &mut pi,
            ) != 0
            {
                let _ = WaitForSingleObject(pi.hProcess, 1500);
                let _ = CloseHandle(pi.hThread);
                let _ = CloseHandle(pi.hProcess);
                locked = true;
            } else {
                host_log(&format!(
                    "[security] Failed to launch LockWorkStation helper in session {sid} (err={})",
                    GetLastError()
                ));
            }
        }

        let _ = CloseHandle(user_token);
        locked
    }
}

/// Sends a Secure Attention Sequence (`Ctrl+Alt+Del`) via `System32\sas.dll!SendSAS(FALSE)` when
/// running as a privileged `SYSTEM` service/worker (requires `SoftwareSASGeneration` policy).
pub fn send_sas_if_available() -> bool {
    if !is_service_or_system_context() {
        return false;
    }
    unsafe {
        let dll = wide("sas.dll");
        // Strictly load from System32 to prevent DLL search-order hijacking under SYSTEM!
        let hmod = LoadLibraryExW(dll.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if hmod.is_null() {
            return false;
        }
        let proc = GetProcAddress(hmod, b"SendSAS\0".as_ptr());
        let ok = if let Some(f) = proc {
            let send_sas: extern "system" fn(i32) = std::mem::transmute(f);
            send_sas(0); // FALSE = called from a Windows service / SYSTEM context
            host_log("[security] Dispatched Software SAS (Ctrl+Alt+Del)");
            true
        } else {
            false
        };
        let _ = FreeLibrary(hmod);
        ok
    }
}

/// Enables `SeShutdownPrivilege` on the current process token (works for both SYSTEM and
/// interactive users who hold local shutdown rights) and initiates a Windows OS reboot.
pub fn reboot_windows_os(force: bool) -> Result<String, String> {
    enable_service_privileges();
    let msg = wide(if force {
        "Computer Mirror Out-of-Band Rescue: Emergency forced reboot requested."
    } else {
        "Computer Mirror Out-of-Band Rescue: Remote reboot requested."
    });
    let reason = SHTDN_REASON_MAJOR_APPLICATION
        | SHTDN_REASON_MINOR_MAINTENANCE
        | SHTDN_REASON_FLAG_PLANNED;
    let ok = unsafe {
        InitiateSystemShutdownExW(
            null(),
            msg.as_ptr(),
            0,
            if force { 1 } else { 0 },
            1,
            reason,
        )
    };
    if ok != 0 {
        return Ok(format!(
            "InitiateSystemShutdownExW dispatched (force={force})"
        ));
    }
    let api_err = unsafe { GetLastError() };
    host_log(&format!(
        "[rescue] InitiateSystemShutdownExW(force={force}) failed (err={api_err}); falling back to shutdown.exe"
    ));

    let mut args = vec!["/r", "/t", "0"];
    if force {
        args.push("/f");
    }
    let out = Command::new(r"C:\Windows\System32\shutdown.exe")
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("shutdown.exe failed after Win32 err={api_err}: {e}"))?;
    if out.status.success() {
        Ok(format!("shutdown.exe /r dispatched (force={force})"))
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(format!(
            "Windows reboot failed (Win32 err={api_err}, shutdown.exe exit={:?}: {stderr})",
            out.status.code()
        ))
    }
}

/// Monitors service stop requests, parent service liveness, and publishes liveness heartbeats
/// from inside `--session-worker` back to Session 0 `ComputerMirrorService`.
pub struct WorkerStopMonitor {
    stop_event: HANDLE,
    heartbeat_event: HANDLE,
    parent_proc: HANDLE,
    orphaned: bool,
    last_pulse_secs: AtomicU64,
}

unsafe impl Send for WorkerStopMonitor {}
unsafe impl Sync for WorkerStopMonitor {}

impl WorkerStopMonitor {
    pub fn open(parent_pid: Option<u32>) -> Self {
        unsafe {
            let name = wide(WORKER_STOP_EVENT_NAME);
            let stop_event = OpenEventW(EVENT_SYNCHRONIZE, 0, name.as_ptr());
            let hb_name = wide(WORKER_HEARTBEAT_EVENT_NAME);
            let heartbeat_event = OpenEventW(EVENT_MODIFY_STATE, 0, hb_name.as_ptr());
            let parent_proc = parent_pid
                .map(|pid| OpenProcess(PROCESS_SYNCHRONIZE, 0, pid))
                .unwrap_or(null_mut());
            // If parent service already vanished before the worker could attach, exit immediately
            // rather than lingering as an orphan holding UDP ports and the Global mutex.
            let orphaned = stop_event.is_null() || (parent_pid.is_some() && parent_proc.is_null());
            if orphaned {
                host_log("[service] Worker could not attach to parent service/stop event; marking orphaned");
            }
            let mon = Self {
                stop_event,
                heartbeat_event,
                parent_proc,
                orphaned,
                last_pulse_secs: AtomicU64::new(0),
            };
            mon.pulse_heartbeat();
            mon
        }
    }

    /// Signals the Session 0 watchdog that the worker event/capture loop is making progress
    /// (rate-limited to at most once per second for negligible overhead).
    pub fn pulse_heartbeat(&self) {
        if self.heartbeat_event.is_null() {
            return;
        }
        let now = unix_timestamp_secs();
        let prev = self.last_pulse_secs.load(Ordering::Relaxed);
        if now == prev && prev != 0 {
            return;
        }
        self.last_pulse_secs.store(now, Ordering::Relaxed);
        unsafe {
            let _ = SetEvent(self.heartbeat_event);
        }
    }

    pub fn should_stop(&self) -> bool {
        if self.orphaned {
            return true;
        }
        unsafe {
            if !self.stop_event.is_null() && WaitForSingleObject(self.stop_event, 0) == WAIT_OBJECT_0
            {
                return true;
            }
            if !self.parent_proc.is_null()
                && WaitForSingleObject(self.parent_proc, 0) == WAIT_OBJECT_0
            {
                return true;
            }
            false
        }
    }
}

impl Drop for WorkerStopMonitor {
    fn drop(&mut self) {
        unsafe {
            if !self.stop_event.is_null() {
                let _ = CloseHandle(self.stop_event);
            }
            if !self.heartbeat_event.is_null() {
                let _ = CloseHandle(self.heartbeat_event);
            }
            if !self.parent_proc.is_null() {
                let _ = CloseHandle(self.parent_proc);
            }
        }
    }
}

/// Reports current Windows service state to the Service Control Manager.
unsafe fn report_service_status(state: u32, exit_code: u32, wait_hint_ms: u32) {
    let handle = SERVICE_STATUS_HANDLE_RAW.load(Ordering::Acquire) as SERVICE_STATUS_HANDLE;
    if handle.is_null() {
        return;
    }
    let controls_accepted = if state == SERVICE_RUNNING {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
    } else {
        0
    };
    let check_point = if state == SERVICE_RUNNING || state == SERVICE_STOPPED {
        0
    } else {
        SERVICE_CHECKPOINT.fetch_add(1, Ordering::Relaxed)
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: controls_accepted,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: check_point,
        dwWaitHint: wait_hint_ms,
    };
    let _ = SetServiceStatus(handle, &status);
}

unsafe extern "system" fn service_ctrl_handler(
    control: u32,
    event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            host_log("[service] Stop/Shutdown requested by Windows SCM");
            SERVICE_STOP_REQUESTED.store(true, Ordering::Release);
            report_service_status(SERVICE_STOP_PENDING, NO_ERROR, 5000);
            NO_ERROR
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            host_log(&format!(
                "[service] WTS session change notification (event_type={event_type})"
            ));
            SESSION_CHANGE_SIGNALED.store(true, Ordering::Release);
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

/// Creates a kill-on-close Win32 Job Object so any spawned session worker is guaranteed to
/// terminate if the Session 0 service process crashes or is forcefully terminated.
unsafe fn create_worker_job_object() -> HANDLE {
    let job = CreateJobObjectW(null(), null());
    if job.is_null() {
        return null_mut();
    }
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if SetInformationJobObject(
        job,
        JobObjectExtendedLimitInformation,
        (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
        std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
    ) == 0
    {
        let _ = CloseHandle(job);
        return null_mut();
    }
    job
}

fn strip_wait_pid_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--wait-pid" {
            i += 2;
            continue;
        }
        if args[i].starts_with("--wait-pid=") {
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

/// Waits up to 6s for a previous host PID to exit when `--wait-pid <pid>` is passed
/// (eliminates SingleInstanceGuard and UDP port bind races during user-mode fallback restarts).
pub fn wait_for_pid_exit_if_requested(args: &[String]) {
    let Some(pid) = service_arg_value(args, "--wait-pid").and_then(|s| s.parse::<u32>().ok())
    else {
        return;
    };
    if pid == 0 || pid == std::process::id() {
        return;
    }
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !h.is_null() {
            let _ = WaitForSingleObject(h, 6000);
            let _ = CloseHandle(h);
        }
    }
    std::thread::sleep(Duration::from_millis(120));
}

struct WinServiceRescueState {
    worker_alive: AtomicBool,
    worker_healthy: AtomicBool,
    restart_requested: AtomicBool,
}

struct WinServiceRescueBackend {
    state: Arc<WinServiceRescueState>,
    is_supervisor: bool,
    privileged: bool,
}

impl RescueBackend for WinServiceRescueBackend {
    fn os_kind(&self) -> RescueOsKind {
        RescueOsKind::Windows
    }

    fn health_snapshot(&self) -> WorkerHealthSnapshot {
        WorkerHealthSnapshot {
            worker_alive: self.state.worker_alive.load(Ordering::Acquire),
            worker_healthy: self.state.worker_healthy.load(Ordering::Acquire),
            privileged: self.privileged,
            is_supervisor: self.is_supervisor,
        }
    }

    fn can_reboot(&self) -> bool {
        // SYSTEM services and standard interactive Windows desktop sessions both allow
        // local shutdown/reboot via SeShutdownPrivilege / shutdown.exe.
        true
    }

    fn restart_host(&self, _cfg: &AppConfig) -> Result<String, String> {
        if self.is_supervisor {
            self.state.restart_requested.store(true, Ordering::Release);
            Ok("Session 0 supervisor queued immediate worker restart".into())
        } else {
            let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
            let orig_args: Vec<String> = std::env::args().skip(1).collect();
            let mut new_args = strip_wait_pid_args(&orig_args);
            new_args.push("--wait-pid".into());
            new_args.push(std::process::id().to_string());
            Command::new(&exe)
                .args(&new_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed to respawn ComputerMirrorHost.exe: {e}"))?;
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(120));
                std::process::exit(0);
            });
            Ok("Respawned user-mode Windows host with --wait-pid handoff".into())
        }
    }

    fn reboot_os(&self, force: bool, _cfg: &AppConfig) -> Result<String, String> {
        reboot_windows_os(force)
    }

    fn log(&self, msg: &str) {
        host_log(msg);
    }
}

fn service_arg_value(args: &[String], flag: &str) -> Option<String> {
    for i in 0..args.len() {
        if args[i] == flag {
            return args.get(i + 1).cloned();
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{flag}=")) {
            return Some(rest.to_owned());
        }
    }
    None
}

fn resolve_service_config_path(args: &[String]) -> Option<PathBuf> {
    if let Some(p) = service_arg_value(args, "--config") {
        return Some(PathBuf::from(p));
    }
    let pd = program_data_dir().join("computer-mirror.toml");
    if pd.exists() {
        return Some(pd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join("computer-mirror.toml");
            if beside.exists() {
                return Some(beside);
            }
        }
    }
    Some(pd)
}

/// Optional in-process Rescue fallback when `ComputerMirrorHost.exe` runs in user-tray mode
/// without the Windows `SYSTEM` service. Yields cleanly if Session 0 already owns the Rescue port.
pub fn spawn_windows_user_rescue_fallback(
    cfg: &AppConfig,
    cfg_path: Option<&Path>,
    cli_bind_ip: Option<Ipv4Addr>,
    cli_psk: Option<String>,
    loopback: bool,
) -> Option<RescueServerHandle> {
    let state = Arc::new(WinServiceRescueState {
        worker_alive: AtomicBool::new(true),
        worker_healthy: AtomicBool::new(true),
        restart_requested: AtomicBool::new(false),
    });
    let backend = Arc::new(WinServiceRescueBackend {
        state,
        is_supervisor: false,
        privileged: is_service_or_system_context(),
    });
    let overrides = RescueConfigOverrides {
        config_path: cfg_path.map(PathBuf::from),
        bind_ip: cli_bind_ip,
        auth_psk: cli_psk,
        loopback_only: loopback,
        ..Default::default()
    };
    match spawn_rescue_server(cfg.clone(), overrides, backend, None) {
        Ok(h) => Some(h),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            host_log(&format!(
                "[rescue] UDP {} already owned by ComputerMirrorService; user fallback yielding.",
                cfg.rescue_port
            ));
            None
        }
        Err(e) => {
            host_log(&format!(
                "[rescue] Warning: failed to bind user Rescue UDP {}: {e}",
                cfg.rescue_port
            ));
            None
        }
    }
}

/// Standalone foreground Rescue daemon mode on Windows (`ComputerMirrorHost.exe --rescue-daemon`).
pub fn run_windows_rescue_daemon(args: &[String]) -> io::Result<()> {
    let cfg_path = resolve_service_config_path(args);
    let cfg = AppConfig::load(cfg_path.as_deref());
    let overrides = RescueConfigOverrides {
        config_path: cfg_path,
        bind_ip: service_arg_value(args, "--bind").and_then(|s| s.parse::<Ipv4Addr>().ok()),
        rescue_port: service_arg_value(args, "--rescue-port").and_then(|s| s.parse::<u16>().ok()),
        auth_psk: service_arg_value(args, "--psk"),
        rescue_psk: service_arg_value(args, "--rescue-psk"),
        allow_remote_rescue: None,
        allow_remote_reboot: if args.iter().any(|a| a == "--allow-reboot") {
            Some(true)
        } else {
            None
        },
        loopback_only: args.iter().any(|a| a == "--loopback-test"),
    };
    let state = Arc::new(WinServiceRescueState {
        worker_alive: AtomicBool::new(false),
        worker_healthy: AtomicBool::new(false),
        restart_requested: AtomicBool::new(false),
    });
    let backend = Arc::new(WinServiceRescueBackend {
        state,
        is_supervisor: true,
        privileged: is_service_or_system_context(),
    });
    let stop = Arc::new(AtomicBool::new(false));
    run_rescue_server_blocking(cfg, overrides, backend, stop)
}

struct SpawnedWorker {
    session_id: u32,
    pid: u32,
    process: HANDLE,
    spawned_at: Instant,
}

impl SpawnedWorker {
    fn is_alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process, 0) != WAIT_OBJECT_0 }
    }

    fn stop_and_close(self, stop_event: HANDLE) {
        unsafe {
            if !stop_event.is_null() {
                let _ = SetEvent(stop_event);
            }
            if WaitForSingleObject(self.process, 3500) != WAIT_OBJECT_0 {
                host_log(&format!(
                    "[service] Worker PID {} did not exit in 3.5s; terminating",
                    self.pid
                ));
                let _ = TerminateProcess(self.process, 0);
                let _ = WaitForSingleObject(self.process, 1000);
            }
            let _ = CloseHandle(self.process);
        }
    }
}

/// Spawns `ComputerMirrorHost.exe --session-worker` in the target Windows session
/// using a duplicated `SYSTEM` primary token (`TokenSessionId = session_id`).
fn spawn_system_worker_in_session(session_id: u32, job: HANDLE) -> io::Result<SpawnedWorker> {
    let exe = std::env::current_exe()?;
    let work_dir = exe
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(program_data_dir);

    // Forward any non-service CLI options (e.g. --config, --bind, --codec, --fps) to the worker.
    let mut forwarded = Vec::new();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--service" || a == "--session-worker" {
            i += 1;
            continue;
        }
        if a == "--parent-pid" {
            i += 2;
            continue;
        }
        forwarded.push(quote_arg(a));
        i += 1;
    }

    let parent_pid = std::process::id();
    let mut cmdline = format!(
        "{} --session-worker --parent-pid {parent_pid}",
        quote_arg(&exe.to_string_lossy())
    );
    for a in forwarded {
        cmdline.push(' ');
        cmdline.push_str(&a);
    }

    unsafe {
        let mut self_token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut self_token) == 0 {
            return Err(io::Error::last_os_error());
        }

        let mut dup_token: HANDLE = null_mut();
        let dup_ok = DuplicateTokenEx(
            self_token,
            MAXIMUM_ALLOWED,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut dup_token,
        );
        let _ = CloseHandle(self_token);
        if dup_ok == 0 || dup_token.is_null() {
            return Err(io::Error::last_os_error());
        }

        let sid = session_id;
        let set_ok = SetTokenInformation(
            dup_token,
            TokenSessionId,
            (&sid as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        if set_ok == 0 {
            let err = io::Error::last_os_error();
            let _ = CloseHandle(dup_token);
            return Err(err);
        }

        let exe_w = wide(&exe.to_string_lossy());
        let mut cmd_w = wide(&cmdline);
        let dir_w = wide(&work_dir.to_string_lossy());
        let mut desktop_w = wide(r"WinSta0\Default");

        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop_w.as_mut_ptr();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

        let created = CreateProcessAsUserW(
            dup_token,
            exe_w.as_ptr(),
            cmd_w.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_NO_WINDOW,
            null(),
            dir_w.as_ptr(),
            &si,
            &mut pi,
        );
        let _ = CloseHandle(dup_token);

        if created == 0 {
            return Err(io::Error::last_os_error());
        }
        if !job.is_null() {
            let _ = AssignProcessToJobObject(job, pi.hProcess);
        }
        let _ = CloseHandle(pi.hThread);
        Ok(SpawnedWorker {
            session_id,
            pid: pi.dwProcessId,
            process: pi.hProcess,
            spawned_at: Instant::now(),
        })
    }
}

fn quote_arg(s: &str) -> String {
    if s.is_empty() || s.contains([' ', '\t', '"']) {
        format!("\"{}\"", s.replace('"', "\\\""))
    } else {
        s.to_owned()
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    set_service_mode(true);
    let svc_name = wide(SERVICE_NAME);
    let hstatus =
        RegisterServiceCtrlHandlerExW(svc_name.as_ptr(), Some(service_ctrl_handler), null_mut());
    if hstatus.is_null() {
        host_log(&format!(
            "[service] RegisterServiceCtrlHandlerExW failed (err={})",
            GetLastError()
        ));
        return;
    }
    SERVICE_STATUS_HANDLE_RAW.store(hstatus as usize, Ordering::Release);
    report_service_status(SERVICE_START_PENDING, NO_ERROR, 3000);

    let stop_event_name = wide(WORKER_STOP_EVENT_NAME);
    let stop_event = CreateEventW(null(), 1, 0, stop_event_name.as_ptr());
    let hb_event_name = wide(WORKER_HEARTBEAT_EVENT_NAME);
    let heartbeat_event = CreateEventW(null(), 0, 0, hb_event_name.as_ptr());
    let worker_job = create_worker_job_object();

    // Start the Session 0 Out-of-Band Rescue UDP server BEFORE spawning the console worker so
    // remote StatusPing, RestartHost, and Reboot remain reachable even if DXGI/GPU hangs!
    let svc_args: Vec<String> = std::env::args().collect();
    let cfg_path = resolve_service_config_path(&svc_args);
    let svc_cfg = AppConfig::load(cfg_path.as_deref());
    let rescue_state = Arc::new(WinServiceRescueState {
        worker_alive: AtomicBool::new(false),
        worker_healthy: AtomicBool::new(false),
        restart_requested: AtomicBool::new(false),
    });
    let rescue_backend = Arc::new(WinServiceRescueBackend {
        state: rescue_state.clone(),
        is_supervisor: true,
        privileged: true,
    });
    let rescue_overrides = RescueConfigOverrides {
        config_path: cfg_path,
        bind_ip: service_arg_value(&svc_args, "--bind").and_then(|s| s.parse::<Ipv4Addr>().ok()),
        rescue_port: service_arg_value(&svc_args, "--rescue-port")
            .and_then(|s| s.parse::<u16>().ok()),
        auth_psk: service_arg_value(&svc_args, "--psk"),
        rescue_psk: service_arg_value(&svc_args, "--rescue-psk"),
        ..Default::default()
    };
    let rescue_stop = Arc::new(AtomicBool::new(false));
    let mut rescue_server = match spawn_rescue_server_with_retry(
        svc_cfg,
        rescue_overrides,
        rescue_backend,
        Some(rescue_stop.clone()),
    ) {
        Ok(h) => Some(h),
        Err(e) => {
            host_log(&format!(
                "[rescue] Warning: Session 0 Rescue UDP server failed to start: {e}"
            ));
            None
        }
    };

    report_service_status(SERVICE_RUNNING, NO_ERROR, 0);
    host_log("[service] ComputerMirrorService running in Session 0 (SYSTEM + Out-of-Band Rescue)");

    let mut worker: Option<SpawnedWorker> = None;
    let mut last_spawn_attempt: Option<Instant> = None;
    let mut last_worker_hb: Option<Instant> = None;
    let mut last_watchdog_restart: Option<Instant> = None;
    let mut prev_tick = Instant::now();

    while !SERVICE_STOP_REQUESTED.load(Ordering::Acquire) {
        // Detect system sleep/hibernate resume (large jump between 250ms ticks) so the watchdog
        // does not falsely kill a healthy worker immediately upon wake!
        if prev_tick.elapsed() >= Duration::from_secs(5) {
            if worker.is_some() {
                last_worker_hb = Some(Instant::now());
            }
        }
        prev_tick = Instant::now();

        let active_sid = WTSGetActiveConsoleSessionId();
        let valid_console_sid = active_sid != 0 && active_sid != u32::MAX;
        let session_changed = SESSION_CHANGE_SIGNALED.swap(false, Ordering::AcqRel);

        if !heartbeat_event.is_null() && WaitForSingleObject(heartbeat_event, 0) == WAIT_OBJECT_0 {
            last_worker_hb = Some(Instant::now());
        }

        let manual_restart = rescue_state.restart_requested.swap(false, Ordering::AcqRel);
        if manual_restart {
            host_log("[service] Remote Rescue requested immediate worker restart");
            if let Some(old) = worker.take() {
                old.stop_and_close(stop_event);
            }
            last_worker_hb = None;
            last_spawn_attempt = None;
        }

        if let Some(ref w) = worker {
            if !w.is_alive() {
                host_log(&format!(
                    "[service] Worker PID {} (session {}) exited; will restart",
                    w.pid, w.session_id
                ));
                let dead = worker.take().unwrap();
                let _ = CloseHandle(dead.process);
                last_worker_hb = None;
            } else if valid_console_sid && active_sid != w.session_id {
                host_log(&format!(
                    "[service] Active console session changed ({} -> {}); restarting worker",
                    w.session_id, active_sid
                ));
                let old = worker.take().unwrap();
                old.stop_and_close(stop_event);
                last_worker_hb = None;
            } else {
                // Watchdog hang check: after startup grace, require periodic worker heartbeats.
                let hb_elapsed = last_worker_hb
                    .map(|t| t.elapsed())
                    .unwrap_or_else(|| w.spawned_at.elapsed());
                let past_grace = w.spawned_at.elapsed() >= WORKER_STARTUP_GRACE;
                let healthy = !past_grace || hb_elapsed < WORKER_HEARTBEAT_STALE;
                rescue_state.worker_alive.store(true, Ordering::Release);
                rescue_state.worker_healthy.store(healthy, Ordering::Release);

                if past_grace && hb_elapsed >= WORKER_WATCHDOG_HANG {
                    let cooldown_ok = last_watchdog_restart
                        .map(|t| t.elapsed() >= WORKER_WATCHDOG_COOLDOWN)
                        .unwrap_or(true);
                    if cooldown_ok {
                        last_watchdog_restart = Some(Instant::now());
                        host_log(&format!(
                            "[watchdog] Worker PID {} heartbeat stalled for {}s; force-restarting worker...",
                            w.pid,
                            hb_elapsed.as_secs()
                        ));
                        let hung = worker.take().unwrap();
                        hung.stop_and_close(stop_event);
                        last_worker_hb = None;
                        last_spawn_attempt = None;
                    }
                } else if session_changed {
                    // Same session (lock/unlock/connect) -> worker automatically follows desktops!
                }
            }
        }

        if worker.is_none() {
            rescue_state.worker_alive.store(false, Ordering::Release);
            rescue_state.worker_healthy.store(false, Ordering::Release);
        }

        let spawn_ready = last_spawn_attempt
            .map(|t| t.elapsed() >= Duration::from_millis(1200))
            .unwrap_or(true);
        if worker.is_none() && valid_console_sid && spawn_ready {
            last_spawn_attempt = Some(Instant::now());
            if !stop_event.is_null() {
                let _ = ResetEvent(stop_event);
            }
            if !heartbeat_event.is_null() {
                let _ = ResetEvent(heartbeat_event);
            }
            match spawn_system_worker_in_session(active_sid, worker_job) {
                Ok(w) => {
                    host_log(&format!(
                        "[service] Spawned SYSTEM session worker PID {} in console session {}",
                        w.pid, w.session_id
                    ));
                    last_worker_hb = Some(Instant::now());
                    rescue_state.worker_alive.store(true, Ordering::Release);
                    rescue_state.worker_healthy.store(true, Ordering::Release);
                    worker = Some(w);
                }
                Err(e) => {
                    host_log(&format!(
                        "[service] Failed to spawn worker in session {active_sid}: {e}"
                    ));
                }
            }
        }

        std::thread::sleep(Duration::from_millis(250));
    }

    rescue_stop.store(true, Ordering::Release);
    if let Some(mut srv) = rescue_server.take() {
        srv.stop();
    }
    if let Some(w) = worker.take() {
        host_log(&format!("[service] Stopping worker PID {}", w.pid));
        w.stop_and_close(stop_event);
    }
    if !worker_job.is_null() {
        let _ = CloseHandle(worker_job);
    }
    if !heartbeat_event.is_null() {
        let _ = CloseHandle(heartbeat_event);
    }
    if !stop_event.is_null() {
        let _ = CloseHandle(stop_event);
    }
    host_log("[service] ComputerMirrorService stopped cleanly.");
    report_service_status(SERVICE_STOPPED, NO_ERROR, 0);
}

/// Entry point for `--service` mode (invoked by Windows Service Control Manager).
pub fn run_windows_service() -> io::Result<()> {
    set_service_mode(true);
    let mut svc_name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: svc_name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        let err = io::Error::last_os_error();
        host_log(&format!(
            "[service] StartServiceCtrlDispatcherW failed (must be launched by Windows SCM): {err}"
        ));
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_display_wake_guard_inactive_is_noop() {
        let guard = RemoteDisplayWakeGuard::acquire(false);
        assert!(!guard.active);
        drop(guard);
    }

    #[test]
    fn execution_state_flags_match_win32_spec() {
        assert_eq!(ES_SYSTEM_REQUIRED, 0x0000_0001);
        assert_eq!(ES_DISPLAY_REQUIRED, 0x0000_0002);
        assert_eq!(ES_CONTINUOUS, 0x8000_0000);
        assert_eq!(
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED,
            0x8000_0003
        );
    }
}
