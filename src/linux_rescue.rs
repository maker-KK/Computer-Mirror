//! Ubuntu / Linux Out-of-Band Rescue Daemon & Host Worker Watchdog.
//!
//! Designed specifically for headless / GPU-heavy Linux workstations
//! where CUDA OOM, Xorg/GDM3 freezes, or encoder deadlocks can hang the desktop session:
//! - `ComputerMirrorHost --rescue-daemon` runs as a tiny `root` systemd service
//!   (`computer-mirror-rescue.service`, `OOMScoreAdjust=-950`, `Nice=-15`, `KillMode=process`)
//!   with ZERO X11/Wayland/libavcodec/PulseAudio initialization.
//! - Monitors the desktop `ComputerMirrorHost` worker via `/proc` + per-user tmpfs heartbeat
//!   (`/run/user/<uid>/computer-mirror-host.heartbeat`) using monotonic stall tracking
//!   (immune to NTP jumps and suspend/resume) and auto-restarts explicitly hung workers.
//! - Implements non-blocking 3-stage emergency forced reboot escalation:
//!   1. `systemctl reboot --force --no-block`
//!   2. Detached `sync()` + `/sbin/reboot -f` (if systemd PID 1 is wedged)
//!   3. Kernel SysRq (`s` -> `u` -> `b` via `/proc/sysrq-trigger`) as the final software escape hatch.

use crate::auth::unix_timestamp_secs;
use crate::config::AppConfig;
use crate::rescue::{
    run_rescue_server_blocking, spawn_rescue_server, RescueBackend, RescueConfigOverrides,
    RescueOsKind, RescueServerHandle, WorkerHealthSnapshot,
};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HEARTBEAT_FILE_NAME: &str = "computer-mirror-host.heartbeat";
const HEARTBEAT_STALE_SECS: u64 = 15;
const WATCHDOG_HANG_CONSECUTIVE_SECS: u64 = 40;
const WATCHDOG_COOLDOWN: Duration = Duration::from_secs(120);

extern "C" {
    fn geteuid() -> u32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn sync();
}

const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

fn is_root() -> bool {
    unsafe { geteuid() == 0 }
}

fn current_uid() -> u32 {
    unsafe { geteuid() }
}

/// Waits up to `max_wait` for a previous host PID to exit (prevents UDP socket bind races during
/// in-process fallback restarts without invoking any shell).
pub fn wait_for_pid_exit_if_requested(args: &[String]) {
    let Some(pid) = arg_value(args, "--wait-pid").and_then(|s| s.parse::<u32>().ok()) else {
        return;
    };
    if pid <= 1 || pid == std::process::id() {
        return;
    }
    let proc_dir = format!("/proc/{pid}");
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if !Path::new(&proc_dir).exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    // Brief grace so the kernel finishes releasing UDP sockets after process exit.
    std::thread::sleep(Duration::from_millis(120));
}

fn heartbeat_path_for_uid(uid: u32) -> Option<PathBuf> {
    let dir = PathBuf::from(format!("/run/user/{uid}"));
    if dir.is_dir() {
        return Some(dir.join(HEARTBEAT_FILE_NAME));
    }
    None
}

fn current_worker_heartbeat_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(xdg);
        if p.is_dir() {
            return Some(p.join(HEARTBEAT_FILE_NAME));
        }
    }
    heartbeat_path_for_uid(current_uid())
}

/// Rate-limited heartbeat pulse called from `linux_host.rs` main & session loops (every ~2s).
pub fn pulse_worker_heartbeat() {
    static LAST_PULSE_SECS: AtomicU64 = AtomicU64::new(0);
    let now = unix_timestamp_secs();
    let prev = LAST_PULSE_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(prev) < 2 {
        return;
    }
    LAST_PULSE_SECS.store(now, Ordering::Relaxed);

    let Some(dst) = current_worker_heartbeat_path() else {
        return;
    };
    let pid = std::process::id();
    let uid = current_uid();
    let payload = format!("pid={pid}\nuid={uid}\nts={now}\n");
    let tmp = dst.with_extension("heartbeat.tmp");
    if fs::write(&tmp, payload.as_bytes()).is_ok() {
        let _ = fs::rename(&tmp, &dst);
    }
}

#[derive(Debug, Clone)]
struct WorkerProcInfo {
    pid: u32,
    uid: u32,
    exe: Option<PathBuf>,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    env: HashMap<String, String>,
}

fn parse_proc_uid(pid: u32) -> Option<u32> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse::<u32>().ok();
        }
    }
    None
}

fn read_proc_env_selected(pid: u32) -> HashMap<String, String> {
    const KEEP: [&str; 8] = [
        "DISPLAY",
        "XAUTHORITY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "HOME",
        "PATH",
        "PULSE_SERVER",
    ];
    let mut map = HashMap::new();
    let Ok(bytes) = fs::read(format!("/proc/{pid}/environ")) else {
        return map;
    };
    for entry in bytes.split(|&b| b == 0) {
        if let Ok(s) = std::str::from_utf8(entry) {
            if let Some((k, v)) = s.split_once('=') {
                if KEEP.contains(&k) && !v.contains('\0') {
                    map.insert(k.to_owned(), v.to_owned());
                }
            }
        }
    }
    map
}

fn lookup_user_by_name(username: &str) -> Option<(String, u32, String)> {
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    for line in passwd.lines() {
        let cols: Vec<&str> = line.split(':').collect();
        if cols.len() >= 6 && cols[0] == username {
            let uid = cols[2].parse::<u32>().ok()?;
            return Some((cols[0].to_owned(), uid, cols[5].to_owned()));
        }
    }
    None
}

fn lookup_user_by_uid(target_uid: u32) -> Option<(String, u32, String)> {
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    for line in passwd.lines() {
        let cols: Vec<&str> = line.split(':').collect();
        if cols.len() >= 6 {
            if let Ok(uid) = cols[2].parse::<u32>() {
                if uid == target_uid {
                    return Some((cols[0].to_owned(), uid, cols[5].to_owned()));
                }
            }
        }
    }
    None
}

fn configured_host_uid(cfg: &AppConfig) -> Option<u32> {
    let name = cfg.rescue_host_user.trim();
    if name.is_empty() {
        return None;
    }
    lookup_user_by_name(name).map(|(_, uid, _)| uid)
}

/// Scans `/proc` for a running `ComputerMirrorHost` / `mirror-host` streaming worker
/// (strictly excluding `--rescue-daemon`, `--probe-hw`, and our own PID).
/// When `expected_uid` is `Some`, only processes owned by that desktop user are matched.
fn find_running_worker(expected_uid: Option<u32>) -> Option<WorkerProcInfo> {
    let self_pid = std::process::id();
    let entries = fs::read_dir("/proc").ok()?;
    let mut pids: Vec<u32> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| pid != self_pid)
        .collect();
    pids.sort_unstable();

    for pid in pids {
        let Ok(cmdline_bytes) = fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if cmdline_bytes.is_empty() {
            continue;
        }
        let parts: Vec<String> = cmdline_bytes
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if parts.is_empty() {
            continue;
        }
        let base = Path::new(&parts[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if base != "ComputerMirrorHost" && base != "mirror-host" {
            continue;
        }
        if parts.iter().any(|a| a == "--rescue-daemon" || a == "--probe-hw") {
            continue;
        }
        let uid = parse_proc_uid(pid).unwrap_or(0);
        if let Some(want_uid) = expected_uid {
            if uid != want_uid {
                continue;
            }
        }
        let exe = fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .filter(|p| !p.to_string_lossy().ends_with(" (deleted)"));
        let cwd = fs::read_link(format!("/proc/{pid}/cwd")).ok();
        let env = read_proc_env_selected(pid);
        return Some(WorkerProcInfo {
            pid,
            uid,
            exe,
            args: strip_wait_pid_args(&parts[1..]),
            cwd,
            env,
        });
    }
    None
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

fn read_heartbeat(uid: u32) -> Option<(u32, u64)> {
    let path = heartbeat_path_for_uid(uid)?;
    let raw = fs::read_to_string(path).ok()?;
    let mut pid = None;
    let mut ts = None;
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("pid=") {
            pid = v.trim().parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix("ts=") {
            ts = v.trim().parse::<u64>().ok();
        }
    }
    Some((pid?, ts?))
}

fn inspect_worker_health(expected_uid: Option<u32>) -> (bool, bool, Option<(u32, u64)>) {
    let Some(worker) = find_running_worker(expected_uid) else {
        return (false, false, None);
    };
    let now = unix_timestamp_secs();
    if let Some((hb_pid, hb_ts)) = read_heartbeat(worker.uid) {
        if hb_pid == worker.pid {
            let age = now.saturating_sub(hb_ts);
            return (true, age <= HEARTBEAT_STALE_SECS, Some((hb_pid, hb_ts)));
        }
    }
    (true, true, None)
}

fn detect_desktop_user(
    cfg: &AppConfig,
    worker: Option<&WorkerProcInfo>,
) -> Option<(String, u32, String)> {
    if !cfg.rescue_host_user.trim().is_empty() {
        if let Some(u) = lookup_user_by_name(cfg.rescue_host_user.trim()) {
            return Some(u);
        }
    }
    if let Some(w) = worker {
        if w.uid >= 1000 {
            if let Some(u) = lookup_user_by_uid(w.uid) {
                return Some(u);
            }
        }
    }
    if let Ok(entries) = fs::read_dir("/run/user") {
        let mut uids: Vec<u32> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .filter(|&uid| uid >= 1000)
            .collect();
        uids.sort_unstable();
        for uid in uids {
            if let Some(u) = lookup_user_by_uid(uid) {
                return Some(u);
            }
        }
    }
    None
}

fn is_safe_systemd_unit(unit: &str) -> bool {
    !unit.is_empty()
        && unit.len() <= 128
        && unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@'))
}

fn build_user_systemctl_cmd(user: &str, uid: u32, sub_args: &[&str]) -> Command {
    let runtime_dir = format!("/run/user/{uid}");
    let bus_addr = format!("unix:path={runtime_dir}/bus");
    if is_root() {
        // IMPORTANT: Pass XDG_RUNTIME_DIR / DBUS_SESSION_BUS_ADDRESS via `env` AFTER `--`
        // so `runuser`'s PAM session reset does NOT strip them!
        let mut c = Command::new("runuser");
        c.args([
            "-u",
            user,
            "--",
            "/usr/bin/env",
            &format!("XDG_RUNTIME_DIR={runtime_dir}"),
            &format!("DBUS_SESSION_BUS_ADDRESS={bus_addr}"),
            "systemctl",
            "--user",
        ]);
        c.args(sub_args);
        c
    } else {
        let mut c = Command::new("systemctl");
        c.arg("--user");
        c.args(sub_args);
        c.env("XDG_RUNTIME_DIR", &runtime_dir);
        c.env("DBUS_SESSION_BUS_ADDRESS", &bus_addr);
        c
    }
}

fn try_restart_systemd_user_unit(user: &str, uid: u32, unit: &str) -> Option<Result<String, String>> {
    if !is_safe_systemd_unit(unit) {
        return None;
    }
    let bus_path = format!("/run/user/{uid}/bus");
    if !Path::new(&bus_path).exists() {
        return None;
    }

    let mut check = build_user_systemctl_cmd(user, uid, &["cat", unit]);
    check
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if !check.status().map(|s| s.success()).unwrap_or(false) {
        return None;
    }

    // Use `--no-block` so an already-wedged worker cannot hang the restart call for 90s.
    let mut cmd = build_user_systemctl_cmd(user, uid, &["restart", "--no-block", unit]);
    cmd.stdin(Stdio::null());
    match cmd.output() {
        Ok(out) if out.status.success() => Some(Ok(format!(
            "Restarted systemd user unit '{unit}' for {user}"
        ))),
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Some(Err(format!("systemctl --user restart {unit} failed: {err}")))
        }
        Err(e) => Some(Err(format!("Failed to invoke systemctl --user: {e}"))),
    }
}

fn terminate_pid_gracefully(pid: u32) {
    let raw_pid = pid as i32;
    if raw_pid <= 1 {
        return;
    }
    unsafe {
        let _ = kill(raw_pid, SIGTERM);
    }
    let proc_dir = format!("/proc/{pid}");
    let deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < deadline {
        if !Path::new(&proc_dir).exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    unsafe {
        let _ = kill(raw_pid, SIGKILL);
    }
    std::thread::sleep(Duration::from_millis(200));
}

fn find_host_binary_for_respawn(worker: Option<&WorkerProcInfo>) -> Option<PathBuf> {
    // When running as root supervisor, strongly prefer our own trusted system-installed
    // binary over arbitrary user-controlled paths.
    if is_root() {
        for cand in [
            PathBuf::from("/usr/local/bin/ComputerMirrorHost"),
            std::env::current_exe().unwrap_or_default(),
        ] {
            if !cand.as_os_str().is_empty() && cand.exists() {
                return Some(cand);
            }
        }
    }
    if let Some(exe) = worker.and_then(|w| w.exe.as_ref()) {
        if exe.exists() {
            return Some(exe.clone());
        }
    }
    std::env::current_exe().ok().filter(|p| p.exists())
}

fn restart_linux_host(cfg: &AppConfig) -> Result<String, String> {
    let expected_uid = configured_host_uid(cfg);
    let worker = find_running_worker(expected_uid);
    let user_info = detect_desktop_user(cfg, worker.as_ref());

    // 1. Prefer clean systemd --user restart if a user unit is installed.
    let unit = if cfg.rescue_host_service.trim().is_empty() {
        "computer-mirror-host.service"
    } else {
        cfg.rescue_host_service.trim()
    };
    if let Some((ref user, uid, _)) = user_info {
        if let Some(res) = try_restart_systemd_user_unit(user, uid, unit) {
            return res;
        }
    }

    // 2. Fallback: terminate existing worker (if any) and respawn directly into the desktop session.
    let Some(exe) = find_host_binary_for_respawn(worker.as_ref()) else {
        return Err("Could not locate ComputerMirrorHost binary to restart".into());
    };
    let respawn_args: Vec<String> = worker
        .as_ref()
        .map(|w| w.args.clone())
        .unwrap_or_default();
    let mut respawn_env: HashMap<String, String> = worker
        .as_ref()
        .map(|w| w.env.clone())
        .unwrap_or_default();
    let respawn_cwd = worker.as_ref().and_then(|w| w.cwd.clone());

    if let Some(ref w) = worker {
        terminate_pid_gracefully(w.pid);
    }

    let mut cmd = if is_root() {
        let Some((ref user, uid, ref home)) = user_info else {
            return Err("No active desktop user found to respawn ComputerMirrorHost".into());
        };
        respawn_env
            .entry("HOME".into())
            .or_insert_with(|| home.clone());
        respawn_env
            .entry("XDG_RUNTIME_DIR".into())
            .or_insert_with(|| format!("/run/user/{uid}"));
        respawn_env
            .entry("DISPLAY".into())
            .or_insert_with(|| ":0".into());
        let xauth = PathBuf::from(home).join(".Xauthority");
        if xauth.exists() {
            respawn_env
                .entry("XAUTHORITY".into())
                .or_insert_with(|| xauth.to_string_lossy().into_owned());
        }
        // Pass session env vars via `/usr/bin/env` AFTER `--` so PAM doesn't wipe them!
        let mut c = Command::new("runuser");
        c.args(["-u", user.as_str(), "--", "/usr/bin/env"]);
        for (k, v) in &respawn_env {
            c.arg(format!("{k}={v}"));
        }
        c.arg(&exe);
        c.args(&respawn_args);
        c
    } else {
        let mut c = Command::new(&exe);
        c.args(&respawn_args);
        for (k, v) in &respawn_env {
            c.env(k, v);
        }
        c
    };

    if let Some(ref cwd) = respawn_cwd {
        if cwd.is_dir() {
            cmd.current_dir(cwd);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to respawn ComputerMirrorHost: {e}"))?;
    let child_pid = child.id();
    // Reap child exit status in a tiny detached thread to avoid zombie accumulation.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(format!("Respawned ComputerMirrorHost (PID {child_pid})"))
}

fn trigger_kernel_sysrq_reboot() {
    let _ = fs::write("/proc/sys/kernel/sysrq", b"1\n");
    let _ = fs::write("/proc/sysrq-trigger", b"s\n");
    std::thread::sleep(Duration::from_millis(400));
    let _ = fs::write("/proc/sysrq-trigger", b"u\n");
    std::thread::sleep(Duration::from_millis(400));
    let _ = fs::write("/proc/sysrq-trigger", b"b\n");
}

fn run_cmd_ok(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn reboot_linux_os(force: bool) -> Result<String, String> {
    let root = is_root();

    if !force {
        if root {
            if run_cmd_ok("/bin/systemctl", &["reboot", "--no-block"])
                || run_cmd_ok("systemctl", &["reboot", "--no-block"])
            {
                return Ok("Dispatched graceful reboot via systemctl".into());
            }
            if run_cmd_ok("/sbin/shutdown", &["-r", "now"]) || run_cmd_ok("/sbin/reboot", &[]) {
                return Ok("Dispatched graceful reboot via shutdown/reboot".into());
            }
            return Err("Graceful reboot commands failed".into());
        } else {
            if run_cmd_ok("systemctl", &["reboot", "--no-block"])
                || run_cmd_ok("sudo", &["-n", "/bin/systemctl", "reboot", "--no-block"])
                || run_cmd_ok("sudo", &["-n", "/sbin/shutdown", "-r", "now"])
            {
                return Ok("Dispatched graceful reboot".into());
            }
            return Err(
                "Insufficient privileges for graceful reboot (install computer-mirror-rescue.service)"
                    .into(),
            );
        }
    }

    // Emergency forced reboot escalation (designed to survive CUDA/OOM/I/O/systemd stalls).
    // NEVER call synchronous `sync()` on the main escalation path — an I/O-wedged storage
    // subsystem would block `sync()` forever and prevent `reboot -f` / SysRq `b` from running!
    if root {
        let stage1_ok = run_cmd_ok("/bin/systemctl", &["reboot", "--force", "--no-block"])
            || run_cmd_ok("systemctl", &["reboot", "--force", "--no-block"]);

        std::thread::spawn(move || {
            if stage1_ok {
                std::thread::sleep(Duration::from_secs(5));
            }
            eprintln!("[rescue] Force-reboot escalation Stage 2: best-effort async sync + reboot -f");
            let _ = std::thread::spawn(|| unsafe { sync() });
            std::thread::sleep(Duration::from_millis(800));
            let _ = run_cmd_ok("/sbin/reboot", &["-f"]);
            let _ = run_cmd_ok("/bin/systemctl", &["reboot", "--force", "--force"]);
            std::thread::sleep(Duration::from_secs(3));
            eprintln!("[rescue] Force-reboot escalation Stage 3: kernel SysRq (s -> u -> b)");
            trigger_kernel_sysrq_reboot();
        });

        Ok("Dispatched forced reboot with reboot -f & SysRq escalation".into())
    } else {
        if run_cmd_ok("sudo", &["-n", "/bin/systemctl", "reboot", "--force", "--no-block"])
            || run_cmd_ok("sudo", &["-n", "/sbin/reboot", "-f"])
            || run_cmd_ok("systemctl", &["reboot", "--force", "--no-block"])
        {
            return Ok("Dispatched forced reboot via sudo/systemctl".into());
        }
        Err(
            "Forced reboot requires root (install computer-mirror-rescue.service via install-ubuntu-rescue.sh)"
                .into(),
        )
    }
}

struct LinuxRescueBackend {
    is_supervisor: bool,
    cfg_path: Option<PathBuf>,
    restart_lock: Mutex<()>,
}

impl LinuxRescueBackend {
    fn expected_uid(&self) -> Option<u32> {
        let cfg = AppConfig::load(self.cfg_path.as_deref());
        configured_host_uid(&cfg)
    }
}

impl RescueBackend for LinuxRescueBackend {
    fn os_kind(&self) -> RescueOsKind {
        RescueOsKind::Linux
    }

    fn health_snapshot(&self) -> WorkerHealthSnapshot {
        let (worker_alive, worker_healthy) = if self.is_supervisor {
            let (a, h, _) = inspect_worker_health(self.expected_uid());
            (a, h)
        } else {
            (true, true)
        };
        WorkerHealthSnapshot {
            worker_alive,
            worker_healthy,
            privileged: is_root(),
            is_supervisor: self.is_supervisor,
        }
    }

    fn can_reboot(&self) -> bool {
        if is_root() {
            return true;
        }
        run_cmd_ok("sudo", &["-n", "-l", "/bin/systemctl"])
            || run_cmd_ok("sudo", &["-n", "-l", "/sbin/reboot"])
            || run_cmd_ok("sudo", &["-n", "-l", "/sbin/shutdown"])
    }

    fn restart_host(&self, cfg: &AppConfig) -> Result<String, String> {
        let _guard = self.restart_lock.lock().unwrap();
        if self.is_supervisor {
            restart_linux_host(cfg)
        } else {
            // In-process fallback mode: pass `--wait-pid <our_pid>` so the new process waits for
            // our UDP sockets to close cleanly before binding, eliminating port-bind races!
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
                .map_err(|e| format!("Failed to respawn host: {e}"))?;
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(120));
                std::process::exit(0);
            });
            Ok("Respawned host process with --wait-pid handoff (fallback mode)".into())
        }
    }

    fn reboot_os(&self, force: bool, _cfg: &AppConfig) -> Result<String, String> {
        reboot_linux_os(force)
    }

    fn log(&self, msg: &str) {
        eprintln!("{msg}");
    }
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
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

/// Entry point for `ComputerMirrorHost --rescue-daemon`.
/// Runs completely independently of X11/Wayland/libavcodec/PulseAudio.
pub fn run_rescue_daemon(args: &[String]) -> io::Result<()> {
    let cfg_path = arg_value(args, "--config").map(PathBuf::from);
    let cfg = AppConfig::load(cfg_path.as_deref());

    let overrides = RescueConfigOverrides {
        config_path: cfg_path.clone(),
        bind_ip: arg_value(args, "--bind").and_then(|s| s.parse::<Ipv4Addr>().ok()),
        rescue_port: arg_value(args, "--rescue-port").and_then(|s| s.parse::<u16>().ok()),
        auth_psk: arg_value(args, "--psk"),
        rescue_psk: arg_value(args, "--rescue-psk"),
        allow_remote_rescue: None,
        allow_remote_reboot: if args.iter().any(|a| a == "--allow-reboot") {
            Some(true)
        } else {
            None
        },
        loopback_only: args.iter().any(|a| a == "--loopback-test"),
    };

    let backend = Arc::new(LinuxRescueBackend {
        is_supervisor: true,
        cfg_path: cfg_path.clone(),
        restart_lock: Mutex::new(()),
    });
    let stop = Arc::new(AtomicBool::new(false));

    // Auto-watchdog thread: uses monotonic consecutive-stall observation (immune to NTP steps
    // and system suspend/resume) and restarts ONLY when a live worker's heartbeat stays frozen
    // for >= WATCHDOG_HANG_CONSECUTIVE_SECS awake seconds.
    if !overrides.loopback_only {
        let wd_stop = stop.clone();
        let wd_backend = backend.clone();
        let wd_cfg_path = cfg_path;
        let _ = std::thread::Builder::new()
            .name("cm-linux-watchdog".into())
            .spawn(move || {
                let mut last_auto_restart: Option<Instant> = None;
                let mut last_seen_hb: Option<(u32, u64)> = None;
                let mut stale_awake_secs: u64 = 0;

                while !wd_stop.load(Ordering::Acquire) {
                    let tick_start = Instant::now();
                    for _ in 0..20 {
                        if wd_stop.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    // If the host suspended/resumed during this 10s sleep, reset stall counter.
                    if tick_start.elapsed() > Duration::from_secs(20) {
                        stale_awake_secs = 0;
                        last_seen_hb = None;
                        continue;
                    }

                    let latest_cfg = AppConfig::load(wd_cfg_path.as_deref());
                    let expected_uid = configured_host_uid(&latest_cfg);
                    let (alive, _healthy, hb_opt) = inspect_worker_health(expected_uid);
                    if !alive {
                        stale_awake_secs = 0;
                        last_seen_hb = None;
                        continue;
                    }

                    match (last_seen_hb, hb_opt) {
                        (Some((prev_pid, prev_ts)), Some((cur_pid, cur_ts)))
                            if prev_pid == cur_pid && prev_ts == cur_ts =>
                        {
                            stale_awake_secs = stale_awake_secs.saturating_add(10);
                        }
                        _ => {
                            last_seen_hb = hb_opt;
                            stale_awake_secs = 0;
                        }
                    }

                    if stale_awake_secs >= WATCHDOG_HANG_CONSECUTIVE_SECS {
                        let cooldown_ok = last_auto_restart
                            .map(|t| t.elapsed() >= WATCHDOG_COOLDOWN)
                            .unwrap_or(true);
                        if cooldown_ok {
                            last_auto_restart = Some(Instant::now());
                            stale_awake_secs = 0;
                            last_seen_hb = None;
                            wd_backend.log(&format!(
                                "[watchdog] Detected hung ComputerMirrorHost worker (heartbeat unchanged for {}s awake); auto-restarting...",
                                WATCHDOG_HANG_CONSECUTIVE_SECS
                            ));
                            match wd_backend.restart_host(&latest_cfg) {
                                Ok(msg) => wd_backend.log(&format!("[watchdog] {msg}")),
                                Err(e) => {
                                    wd_backend.log(&format!("[watchdog] Auto-restart failed: {e}"))
                                }
                            }
                        }
                    }
                }
            });
    }

    run_rescue_server_blocking(cfg, overrides, backend, stop)
}

/// Optional in-process Rescue fallback when `ComputerMirrorHost` runs without the dedicated
/// root `computer-mirror-rescue.service`. Quietly yields if UDP `rescue_port` is already owned
/// by the standalone root rescue daemon.
pub fn spawn_linux_host_rescue_fallback(
    cfg: &AppConfig,
    cfg_path: Option<&Path>,
    cli_bind_ip: Option<Ipv4Addr>,
    cli_psk: Option<String>,
    loopback: bool,
) -> Option<RescueServerHandle> {
    let overrides = RescueConfigOverrides {
        config_path: cfg_path.map(PathBuf::from),
        bind_ip: cli_bind_ip,
        auth_psk: cli_psk,
        loopback_only: loopback,
        ..Default::default()
    };
    let backend = Arc::new(LinuxRescueBackend {
        is_supervisor: false,
        cfg_path: cfg_path.map(PathBuf::from),
        restart_lock: Mutex::new(()),
    });
    match spawn_rescue_server(cfg.clone(), overrides, backend, None) {
        Ok(h) => Some(h),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            eprintln!(
                "[rescue] UDP {} already served by standalone computer-mirror-rescue daemon; yielding cleanly.",
                cfg.rescue_port
            );
            None
        }
        Err(e) => {
            eprintln!(
                "[rescue] Warning: failed to bind fallback Rescue UDP {}: {e}",
                cfg.rescue_port
            );
            None
        }
    }
}
