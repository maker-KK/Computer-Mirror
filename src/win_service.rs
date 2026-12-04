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

use crate::win_host_ui::host_log;
use std::ffi::c_void;
use std::io;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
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

pub const SERVICE_NAME: &str = "ComputerMirrorService";
const WORKER_STOP_EVENT_NAME: &str = "Global\\ComputerMirrorV2WorkerStop";
const DESKTOP_ACCESS_FALLBACK: u32 = 0x0001 | 0x0002 | 0x0040 | 0x0080 | 0x0100; // READ|CREATE|WRITE|ENUM|SWITCH
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const EVENT_SYNCHRONIZE: u32 = 0x0010_0000;

static SERVICE_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
static SERVICE_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SESSION_CHANGE_SIGNALED: AtomicBool = AtomicBool::new(false);
static SERVICE_STATUS_HANDLE_RAW: AtomicUsize = AtomicUsize::new(0);
static SERVICE_CHECKPOINT: AtomicU32 = AtomicU32::new(1);

#[link(name = "user32")]
extern "system" {
    fn LockWorkStation() -> i32;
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

/// Explicitly enables `LocalSystem` token privileges needed for session spawning and
/// `WTSQueryUserToken` / `CreateProcessAsUserW` fallback locking.
pub fn enable_service_privileges() {
    const PRIVS: [&str; 3] = [
        "SeTcbPrivilege",
        "SeAssignPrimaryTokenPrivilege",
        "SeIncreaseQuotaPrivilege",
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

/// Monitors service stop requests and parent service liveness inside `--session-worker`.
pub struct WorkerStopMonitor {
    stop_event: HANDLE,
    parent_proc: HANDLE,
    orphaned: bool,
}

unsafe impl Send for WorkerStopMonitor {}
unsafe impl Sync for WorkerStopMonitor {}

impl WorkerStopMonitor {
    pub fn open(parent_pid: Option<u32>) -> Self {
        unsafe {
            let name = wide(WORKER_STOP_EVENT_NAME);
            let stop_event = OpenEventW(EVENT_SYNCHRONIZE, 0, name.as_ptr());
            let parent_proc = parent_pid
                .map(|pid| OpenProcess(PROCESS_SYNCHRONIZE, 0, pid))
                .unwrap_or(null_mut());
            // If parent service already vanished before the worker could attach, exit immediately
            // rather than lingering as an orphan holding UDP ports and the Global mutex.
            let orphaned = stop_event.is_null() || (parent_pid.is_some() && parent_proc.is_null());
            if orphaned {
                host_log("[service] Worker could not attach to parent service/stop event; marking orphaned");
            }
            Self {
                stop_event,
                parent_proc,
                orphaned,
            }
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

struct SpawnedWorker {
    session_id: u32,
    pid: u32,
    process: HANDLE,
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
    let worker_job = create_worker_job_object();

    report_service_status(SERVICE_RUNNING, NO_ERROR, 0);
    host_log("[service] ComputerMirrorService running in Session 0 (SYSTEM)");

    let mut worker: Option<SpawnedWorker> = None;
    let mut last_spawn_attempt: Option<Instant> = None;

    while !SERVICE_STOP_REQUESTED.load(Ordering::Acquire) {
        let active_sid = WTSGetActiveConsoleSessionId();
        let valid_console_sid = active_sid != 0 && active_sid != u32::MAX;
        let session_changed = SESSION_CHANGE_SIGNALED.swap(false, Ordering::AcqRel);

        if let Some(ref w) = worker {
            if !w.is_alive() {
                host_log(&format!(
                    "[service] Worker PID {} (session {}) exited; will restart",
                    w.pid, w.session_id
                ));
                let dead = worker.take().unwrap();
                let _ = CloseHandle(dead.process);
            } else if valid_console_sid && active_sid != w.session_id {
                host_log(&format!(
                    "[service] Active console session changed ({} -> {}); restarting worker",
                    w.session_id, active_sid
                ));
                let old = worker.take().unwrap();
                old.stop_and_close(stop_event);
            } else if session_changed {
                // Same session (lock/unlock/connect) -> worker automatically follows desktops!
            }
        }

        let spawn_ready = last_spawn_attempt
            .map(|t| t.elapsed() >= Duration::from_millis(1200))
            .unwrap_or(true);
        if worker.is_none() && valid_console_sid && spawn_ready {
            last_spawn_attempt = Some(Instant::now());
            if !stop_event.is_null() {
                let _ = ResetEvent(stop_event);
            }
            match spawn_system_worker_in_session(active_sid, worker_job) {
                Ok(w) => {
                    host_log(&format!(
                        "[service] Spawned SYSTEM session worker PID {} in console session {}",
                        w.pid, w.session_id
                    ));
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

    if let Some(w) = worker.take() {
        host_log(&format!("[service] Stopping worker PID {}", w.pid));
        w.stop_and_close(stop_event);
    }
    if !worker_job.is_null() {
        let _ = CloseHandle(worker_job);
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
