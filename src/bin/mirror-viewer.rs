#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
#[path = "viewer/launcher.rs"]
mod launcher;

use computer_mirror::config::{AppConfig, CodecChoice};
use computer_mirror::rescue::{
    format_status_report, rescue_port_for_video_port, send_rescue_request,
    send_rescue_with_fallback, RescueOp, RescueStatus,
};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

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

fn parse_explicit_port(args: &[String]) -> Result<Option<u16>, String> {
    let Some(raw) = arg_value(args, "--port") else {
        return Ok(None);
    };
    let port = raw
        .trim()
        .parse::<u16>()
        .map_err(|_| format!("Invalid port for --port: '{raw}' (expected 1024..=65532)"))?;
    if !(1024..=65532).contains(&port) {
        return Err(format!(
            "Port {port} out of range (expected 1024..=65532; control uses port+1, file uses port+2, rescue uses port+3)"
        ));
    }
    Ok(Some(port))
}

fn parse_explicit_host(args: &[String]) -> Result<Option<Ipv4Addr>, String> {
    let Some(raw) = arg_value(args, "--host") else {
        return Ok(None);
    };
    raw.trim()
        .parse::<Ipv4Addr>()
        .map(Some)
        .map_err(|_| format!("Invalid IPv4 address for --host: '{raw}'"))
}

fn write_sample_config_cli(force: bool) -> Result<PathBuf, String> {
    let dest = PathBuf::from("computer-mirror.toml");
    if dest.exists() && !force {
        return Err(format!(
            "{} already exists (pass --force to overwrite).",
            dest.display()
        ));
    }
    std::fs::write(&dest, AppConfig::sample_toml())
        .map_err(|e| format!("Failed to write {}: {e}", dest.display()))?;
    Ok(dest)
}

fn run_rescue_cli(args: &[String]) -> i32 {
    let Some(raw_op) = arg_value(args, "--rescue") else {
        return 2;
    };
    let Some(op) = RescueOp::parse_cli(&raw_op) else {
        eprintln!(
            "Unknown --rescue action '{raw_op}'. Expected one of: status, restart, reboot, force-reboot"
        );
        return 2;
    };

    let cfg_path = arg_value(args, "--config").map(PathBuf::from);
    let cfg = AppConfig::load(cfg_path.as_deref());
    let cli_psk = arg_value(args, "--psk");
    let cli_port = match parse_explicit_port(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let explicit_rescue_port = arg_value(args, "--rescue-port")
        .and_then(|s| s.trim().parse::<u16>().ok());
    let explicit_host = match parse_explicit_host(args) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let cli_target = arg_value(args, "--target");

    let (host_name, ip, lan_ip, video_port, psk) = if let Some(ip) = explicit_host {
        let matched = cfg
            .targets
            .iter()
            .find(|t| t.ip == ip || t.lan_ip == Some(ip));
        let name = matched
            .map(|t| t.name.clone())
            .unwrap_or_else(|| ip.to_string());
        let vp = cli_port
            .or_else(|| matched.map(|t| t.port))
            .unwrap_or(cfg.video_port);
        let psk = cli_psk
            .or_else(|| {
                matched.map(|t| t.effective_psk(cfg.effective_rescue_psk()).to_owned())
            })
            .unwrap_or_else(|| cfg.effective_rescue_psk().to_owned());
        (name, ip, None, vp, psk)
    } else if let Some(wanted) = cli_target {
        let Some(t) = cfg
            .targets
            .iter()
            .find(|t| t.id.eq_ignore_ascii_case(&wanted) || t.name.eq_ignore_ascii_case(&wanted))
        else {
            eprintln!("Target '{wanted}' not found in computer-mirror.toml");
            return 1;
        };
        let vp = cli_port.unwrap_or(t.port);
        let psk = cli_psk
            .unwrap_or_else(|| t.effective_psk(cfg.effective_rescue_psk()).to_owned());
        (t.name.clone(), t.ip, t.lan_ip, vp, psk)
    } else {
        eprintln!(
            "Usage: ComputerMirror --rescue <status|restart|reboot|force-reboot> (--target <id> | --host <ip>) [--port <video_port>] [--rescue-port <port>] [--psk <secret>]"
        );
        return 2;
    };

    let timeout = Duration::from_millis(2500);
    let res = if let Some(rport) = explicit_rescue_port {
        send_rescue_request(ip, rport, op, &psk, timeout).map(|(r, rtt)| (r, rtt, ip))
    } else {
        send_rescue_with_fallback(ip, lan_ip, video_port, op, &psk, timeout)
    };

    match res {
        Ok((resp, rtt_ms, used_ip)) => {
            if op == RescueOp::StatusPing {
                println!("{}", format_status_report(&host_name, used_ip, rtt_ms, &resp));
            } else {
                let rport = explicit_rescue_port
                    .unwrap_or_else(|| rescue_port_for_video_port(video_port));
                println!(
                    "[rescue] {} -> {host_name} ({used_ip}:{rport}, {rtt_ms} ms): {:?} ({}) — {}",
                    op.label_ko(),
                    resp.status,
                    resp.status.label_ko(),
                    resp.message
                );
            }
            if resp.status == RescueStatus::Ok {
                0
            } else {
                1
            }
        }
        Err(e) => {
            if computer_mirror::i18n::is_korean() {
                eprintln!("[rescue] {host_name} ({ip}) {} 실패: {e}", op.label());
            } else {
                eprintln!("[rescue] {host_name} ({ip}) {} failed: {e}", op.label());
            }
            1
        }
    }
}

#[cfg(windows)]
fn main() {
    use computer_mirror::win_audio::probe_default_audio_endpoint;
    use computer_mirror::win_d3d::{D3dContext, MfGuard};
    use computer_mirror::win_decoder::probe_hardware_decoders;
    use computer_mirror::win_encoder::probe_hardware_encoders;
    use computer_mirror::win_host_ui::attach_parent_console_if_needed;
    use computer_mirror::viewer_core::ViewerExit;
    use computer_mirror::win_viewer::{run_viewer, ViewerLaunchOptions};

    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--rescue" || a.starts_with("--rescue=")) {
        attach_parent_console_if_needed();
        let code = run_rescue_cli(&args);
        std::process::exit(code);
    }

    if args.iter().any(|a| a == "--probe-hw") {
        attach_parent_console_if_needed();
        if let Ok(_mf) = MfGuard::init() {
            if let Ok(d3d) = D3dContext::new() {
                println!("Viewer GPU: {}", d3d.adapter_name);
            }
            for e in probe_hardware_encoders() {
                println!("ENC {:?}: {} (async={})", e.codec, e.name, e.is_async);
            }
            for (c, name, a) in probe_hardware_decoders() {
                println!("DEC {:?}: {} (async={})", c, name, a);
            }
            println!(
                "AUDIO: {}",
                probe_default_audio_endpoint().unwrap_or_else(|| "None".into())
            );
        }
        return;
    }

    if args.iter().any(|a| a == "--write-sample-config") {
        attach_parent_console_if_needed();
        let force = args.iter().any(|a| a == "--force");
        match write_sample_config_cli(force) {
            Ok(dest) => println!("Wrote {}", dest.display()),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let cfg_path = arg_value(&args, "--config").map(PathBuf::from);
    let loopback = args.iter().any(|a| a == "--loopback-test");
    let headless_secs = arg_value(&args, "--headless-bench").and_then(|s| s.parse::<u64>().ok());
    if loopback || headless_secs.is_some() {
        attach_parent_console_if_needed();
    }
    let cli_codec = arg_value(&args, "--codec").map(|s| CodecChoice::parse(&s));
    let cli_fps = arg_value(&args, "--fps").and_then(|s| s.parse::<u16>().ok());
    let cli_bitrate = arg_value(&args, "--bitrate").and_then(|s| s.parse::<u16>().ok());
    let cli_port = match parse_explicit_port(&args) {
        Ok(p) => p,
        Err(e) => {
            attach_parent_console_if_needed();
            eprintln!("{e}");
            if !loopback && headless_secs.is_none() {
                launcher::error(&e);
            }
            std::process::exit(2);
        }
    };
    let cli_psk = arg_value(&args, "--psk");
    let cli_target = arg_value(&args, "--target");
    let no_hud = args.iter().any(|a| a == "--no-hud");
    let no_tearing = args.iter().any(|a| a == "--no-tearing");
    let no_audio = args.iter().any(|a| a == "--no-audio");
    let explicit_host = match parse_explicit_host(&args) {
        Ok(h) => h,
        Err(e) => {
            attach_parent_console_if_needed();
            eprintln!("{e}");
            if !loopback && headless_secs.is_none() {
                launcher::error(&e);
            }
            std::process::exit(2);
        }
    };

    let mut interactive = !loopback && explicit_host.is_none() && cli_target.is_none();
    let mut use_cli_initial = true;

    loop {
        let mut cfg = AppConfig::load(cfg_path.as_deref());
        let opts = if loopback {
            ViewerLaunchOptions {
                host_name: "Loopback".into(),
                host_ip: Ipv4Addr::LOCALHOST,
                lan_ip: None,
                video_port: cli_port.unwrap_or(cfg.video_port),
                codec: cli_codec.unwrap_or(cfg.codec),
                fps: cli_fps.unwrap_or(cfg.fps),
                bitrate_mbps: cli_bitrate.unwrap_or(cfg.bitrate_mbps),
                fec_percent: cfg.fec_percent,
                match_viewer_resolution: false,
                allow_tearing: !no_tearing && cfg.allow_tearing,
                show_hud: !no_hud && cfg.show_hud,
                show_toolbar: cfg.show_toolbar,
                privacy_curtain: false,
                lock_on_disconnect: false,
                audio_enabled: false,
                auth_psk: String::new(),
                cfg_path: cfg_path.clone(),
                headless_bench_secs: headless_secs,
                targets: Vec::new(),
                initial_target_idx: None,
                global_psk: String::new(),
                cli_port,
                cli_codec,
                cli_fps,
                cli_bitrate,
                cli_psk: None,
            }
        } else if use_cli_initial && explicit_host.is_some() {
            let ip = explicit_host.unwrap();
            let remote_targets = cfg.remote_targets();
            let matched_idx = remote_targets
                .iter()
                .position(|t| t.ip == ip || t.lan_ip == Some(ip));
            let host_name = matched_idx
                .map(|i| remote_targets[i].name.clone())
                .or_else(|| {
                    cfg.targets
                        .iter()
                        .find(|t| t.ip == ip || t.lan_ip == Some(ip))
                        .map(|t| t.name.clone())
                })
                .unwrap_or_else(|| ip.to_string());
            let targets = if headless_secs.is_some() {
                Vec::new()
            } else {
                remote_targets
            };
            ViewerLaunchOptions {
                host_name,
                host_ip: ip,
                lan_ip: None,
                video_port: cli_port.unwrap_or(cfg.video_port),
                codec: cli_codec.unwrap_or(cfg.codec),
                fps: cli_fps.unwrap_or(cfg.fps),
                bitrate_mbps: cli_bitrate.unwrap_or(cfg.bitrate_mbps),
                fec_percent: cfg.fec_percent,
                match_viewer_resolution: true,
                allow_tearing: !no_tearing && cfg.allow_tearing,
                show_hud: !no_hud && cfg.show_hud,
                show_toolbar: cfg.show_toolbar,
                privacy_curtain: cfg.privacy_curtain,
                lock_on_disconnect: cfg.lock_on_disconnect,
                audio_enabled: !no_audio && cfg.audio_enabled,
                auth_psk: cli_psk.clone().unwrap_or_else(|| cfg.auth_psk.clone()),
                cfg_path: cfg_path.clone(),
                headless_bench_secs: headless_secs,
                targets,
                initial_target_idx: if headless_secs.is_some() { None } else { matched_idx },
                global_psk: cfg.auth_psk.clone(),
                cli_port,
                cli_codec,
                cli_fps,
                cli_bitrate,
                cli_psk: cli_psk.clone(),
            }
        } else {
            let idx = if use_cli_initial && cli_target.is_some() {
                let wanted = cli_target.as_ref().unwrap();
                match cfg
                    .targets
                    .iter()
                    .position(|t| t.id.eq_ignore_ascii_case(wanted))
                {
                    Some(i) => i,
                    None => {
                        let msg = if computer_mirror::i18n::is_korean() {
                            format!("설정에 '{}' 대상 호스트가 없습니다.", wanted)
                        } else {
                            format!("Target host '{}' was not found in configuration.", wanted)
                        };
                        launcher::error(&msg);
                        return;
                    }
                }
            } else {
                match launcher::choose(&mut cfg, cfg_path.as_deref()) {
                    Some(i) => i,
                    None => return,
                }
            };
            let t = &cfg.targets[idx];
            let remote_indices = cfg.remote_target_indices();
            let initial_remote_idx = remote_indices.iter().position(|&ri| ri == idx);
            let targets = if headless_secs.is_some() {
                Vec::new()
            } else {
                remote_indices
                    .into_iter()
                    .map(|ri| cfg.targets[ri].clone())
                    .collect()
            };
            ViewerLaunchOptions {
                host_name: t.name.clone(),
                host_ip: t.ip,
                lan_ip: t.lan_ip,
                video_port: cli_port.unwrap_or(t.port),
                codec: cli_codec.unwrap_or(t.codec),
                fps: cli_fps.unwrap_or(t.fps),
                bitrate_mbps: cli_bitrate.unwrap_or(t.bitrate_mbps),
                fec_percent: cfg.fec_percent,
                match_viewer_resolution: t.match_viewer_resolution,
                allow_tearing: !no_tearing && cfg.allow_tearing,
                show_hud: !no_hud && cfg.show_hud,
                show_toolbar: cfg.show_toolbar,
                privacy_curtain: cfg.privacy_curtain,
                lock_on_disconnect: cfg.lock_on_disconnect,
                audio_enabled: !no_audio && cfg.audio_enabled,
                auth_psk: cli_psk
                    .clone()
                    .unwrap_or_else(|| t.effective_psk(&cfg.auth_psk).to_owned()),
                cfg_path: cfg_path.clone(),
                headless_bench_secs: headless_secs,
                targets,
                initial_target_idx: if headless_secs.is_some() {
                    None
                } else {
                    initial_remote_idx
                },
                global_psk: cfg.auth_psk.clone(),
                cli_port,
                cli_codec,
                cli_fps,
                cli_bitrate,
                cli_psk: cli_psk.clone(),
            }
        };

        match run_viewer(opts) {
            Ok(ViewerExit::OpenLauncher) => {
                interactive = true;
                use_cli_initial = false;
                continue;
            }
            Ok(ViewerExit::Closed) | Ok(ViewerExit::SwitchHost { .. }) => {}
            Err(e) => {
                if loopback || headless_secs.is_some() {
                    eprintln!("{e}");
                    std::process::exit(1);
                } else {
                    let msg = if computer_mirror::i18n::is_korean() {
                        format!("연결 오류가 발생했습니다.\n{e}")
                    } else {
                        format!("Connection error.\n{e}")
                    };
                    launcher::error(&msg);
                }
            }
        }
        if !interactive {
            break;
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() {
    use computer_mirror::protocol::VideoCodec;
    use computer_mirror::viewer_core::{CoreViewerOptions, ViewerExit, ViewerWindowState};

    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--rescue" || a.starts_with("--rescue=")) {
        let code = run_rescue_cli(&args);
        std::process::exit(code);
    }

    if args.iter().any(|a| a == "--probe-hw") {
        #[cfg(target_os = "macos")]
        {
            println!("Computer Mirror v2.0 macOS Viewer (VideoToolbox HW HEVC/H.264 + IOSurface + AudioQueue)");
        }
        #[cfg(target_os = "linux")]
        {
            computer_mirror::linux_viewer::probe_hw();
        }
        return;
    }

    if args.iter().any(|a| a == "--write-sample-config") {
        let force = args.iter().any(|a| a == "--force");
        match write_sample_config_cli(force) {
            Ok(dest) => println!("Wrote {}", dest.display()),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let cfg_path = arg_value(&args, "--config").map(PathBuf::from);
    let loopback = args.iter().any(|a| a == "--loopback-test");
    let headless_secs = arg_value(&args, "--headless-bench").and_then(|s| s.parse::<u64>().ok());
    let cli_codec = arg_value(&args, "--codec").map(|s| CodecChoice::parse(&s));
    let cli_fps = arg_value(&args, "--fps").and_then(|s| s.parse::<u16>().ok());
    let cli_bitrate = arg_value(&args, "--bitrate").and_then(|s| s.parse::<u16>().ok());
    let cli_port = match parse_explicit_port(&args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            if !loopback && headless_secs.is_none() {
                #[cfg(target_os = "macos")]
                computer_mirror::mac_viewer::show_alert("Invalid Argument", &e, true);
                #[cfg(target_os = "linux")]
                computer_mirror::linux_viewer::show_error_linux(&e);
            }
            std::process::exit(2);
        }
    };
    let cli_psk = arg_value(&args, "--psk");
    let cli_target = arg_value(&args, "--target");
    let no_audio = args.iter().any(|a| a == "--no-audio");
    let explicit_host = match parse_explicit_host(&args) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };

    let preferred_auto_codec = if cfg!(target_os = "macos") {
        VideoCodec::Hevc
    } else {
        VideoCodec::H264
    };
    let interactive = !loopback && explicit_host.is_none() && cli_target.is_none();
    let mut pending_switch: Option<(usize, Option<usize>, Option<ViewerWindowState>, Option<String>)> =
        None;

    loop {
        let mut cfg = AppConfig::load(cfg_path.as_deref());
        let (opts, current_idx_for_run) =
            if let Some((idx, prev_idx, ws, bridged_clip)) = pending_switch.take() {
            let remote_targets = cfg.remote_targets();
            if idx >= remote_targets.len() {
                if !interactive {
                    break;
                }
                continue;
            }
            let t = &remote_targets[idx];
            (
                CoreViewerOptions {
                    host_name: t.name.clone(),
                    host_ip: t.ip,
                    lan_ip: t.lan_ip,
                    video_port: cli_port.unwrap_or(t.port),
                    codec: cli_codec.unwrap_or(t.codec),
                    preferred_auto_codec,
                    fps: cli_fps.unwrap_or(t.fps),
                    bitrate_mbps: cli_bitrate.unwrap_or(t.bitrate_mbps),
                    fec_percent: cfg.fec_percent,
                    req_width: 0,
                    req_height: 0,
                    privacy_curtain: cfg.privacy_curtain,
                    lock_on_disconnect: cfg.lock_on_disconnect,
                    audio_enabled: ws.map(|w| w.audio_enabled).unwrap_or(!no_audio && cfg.audio_enabled),
                    auth_psk: cli_psk
                        .clone()
                        .unwrap_or_else(|| t.effective_psk(&cfg.auth_psk).to_owned()),
                    headless_bench_secs: None,
                    targets: remote_targets.clone(),
                    current_target_idx: Some(idx),
                    previous_target_idx: prev_idx,
                    window_state: ws,
                    push_clipboard_on_connect: true,
                    bridged_clipboard_text: bridged_clip,
                },
                Some(idx),
            )
        } else if loopback {
            (
                CoreViewerOptions {
                    host_name: "Loopback".into(),
                    host_ip: Ipv4Addr::LOCALHOST,
                    lan_ip: None,
                    video_port: cli_port.unwrap_or(cfg.video_port),
                    codec: cli_codec.unwrap_or(cfg.codec),
                    preferred_auto_codec,
                    fps: cli_fps.unwrap_or(cfg.fps),
                    bitrate_mbps: cli_bitrate.unwrap_or(cfg.bitrate_mbps),
                    fec_percent: cfg.fec_percent,
                    req_width: 0,
                    req_height: 0,
                    privacy_curtain: false,
                    lock_on_disconnect: false,
                    audio_enabled: false,
                    auth_psk: String::new(),
                    headless_bench_secs: headless_secs,
                    targets: Vec::new(),
                    current_target_idx: None,
                    previous_target_idx: None,
                    window_state: None,
                    push_clipboard_on_connect: false,
                    bridged_clipboard_text: None,
                },
                None,
            )
        } else if let Some(ip) = explicit_host {
            let remote_targets = cfg.remote_targets();
            let matched_idx = remote_targets
                .iter()
                .position(|t| t.ip == ip || t.lan_ip == Some(ip));
            let host_name = matched_idx
                .map(|i| remote_targets[i].name.clone())
                .or_else(|| {
                    cfg.targets
                        .iter()
                        .find(|t| t.ip == ip || t.lan_ip == Some(ip))
                        .map(|t| t.name.clone())
                })
                .unwrap_or_else(|| ip.to_string());
            let targets = if headless_secs.is_some() {
                Vec::new()
            } else {
                remote_targets
            };
            let cur_idx = if headless_secs.is_some() {
                None
            } else {
                matched_idx
            };
            (
                CoreViewerOptions {
                    host_name,
                    host_ip: ip,
                    lan_ip: None,
                    video_port: cli_port.unwrap_or(cfg.video_port),
                    codec: cli_codec.unwrap_or(cfg.codec),
                    preferred_auto_codec,
                    fps: cli_fps.unwrap_or(cfg.fps),
                    bitrate_mbps: cli_bitrate.unwrap_or(cfg.bitrate_mbps),
                    fec_percent: cfg.fec_percent,
                    req_width: 0,
                    req_height: 0,
                    privacy_curtain: cfg.privacy_curtain,
                    lock_on_disconnect: cfg.lock_on_disconnect,
                    audio_enabled: !no_audio && cfg.audio_enabled,
                    auth_psk: cli_psk.clone().unwrap_or_else(|| cfg.auth_psk.clone()),
                    headless_bench_secs: headless_secs,
                    targets,
                    current_target_idx: cur_idx,
                    previous_target_idx: None,
                    window_state: None,
                    push_clipboard_on_connect: false,
                    bridged_clipboard_text: None,
                },
                cur_idx,
            )
        } else {
            let idx = if let Some(ref wanted) = cli_target {
                match cfg
                    .targets
                    .iter()
                    .position(|t| t.id.eq_ignore_ascii_case(wanted))
                {
                    Some(i) => i,
                    None => {
                        eprintln!("Target '{}' not found in computer-mirror.toml", wanted);
                        std::process::exit(1);
                    }
                }
            } else {
                #[cfg(target_os = "macos")]
                let picked =
                    computer_mirror::mac_viewer::choose_host_mac(&mut cfg, cfg_path.as_deref());
                #[cfg(target_os = "linux")]
                let picked =
                    computer_mirror::linux_viewer::choose_host_linux(&mut cfg, cfg_path.as_deref());
                match picked {
                    Some(i) => i,
                    None => return,
                }
            };
            let t = &cfg.targets[idx];
            let remote_indices = cfg.remote_target_indices();
            let initial_remote_idx = remote_indices.iter().position(|&ri| ri == idx);
            let targets = if headless_secs.is_some() {
                Vec::new()
            } else {
                remote_indices
                    .into_iter()
                    .map(|ri| cfg.targets[ri].clone())
                    .collect()
            };
            let cur_idx = if headless_secs.is_some() {
                None
            } else {
                initial_remote_idx
            };
            (
                CoreViewerOptions {
                    host_name: t.name.clone(),
                    host_ip: t.ip,
                    lan_ip: t.lan_ip,
                    video_port: cli_port.unwrap_or(t.port),
                    codec: cli_codec.unwrap_or(t.codec),
                    preferred_auto_codec,
                    fps: cli_fps.unwrap_or(t.fps),
                    bitrate_mbps: cli_bitrate.unwrap_or(t.bitrate_mbps),
                    fec_percent: cfg.fec_percent,
                    req_width: 0,
                    req_height: 0,
                    privacy_curtain: cfg.privacy_curtain,
                    lock_on_disconnect: cfg.lock_on_disconnect,
                    audio_enabled: !no_audio && cfg.audio_enabled,
                    auth_psk: cli_psk
                        .clone()
                        .unwrap_or_else(|| t.effective_psk(&cfg.auth_psk).to_owned()),
                    headless_bench_secs: headless_secs,
                    targets,
                    current_target_idx: cur_idx,
                    previous_target_idx: None,
                    window_state: None,
                    push_clipboard_on_connect: false,
                    bridged_clipboard_text: None,
                },
                cur_idx,
            )
        };

        #[cfg(target_os = "macos")]
        let res = computer_mirror::mac_viewer::run_mac_viewer(opts);
        #[cfg(target_os = "linux")]
        let res = computer_mirror::linux_viewer::run_linux_viewer(opts);

        match res {
            Ok(ViewerExit::SwitchHost {
                target_idx,
                window_state,
                bridged_clipboard_text,
            }) => {
                pending_switch = Some((
                    target_idx,
                    current_idx_for_run,
                    window_state,
                    bridged_clipboard_text,
                ));
                continue;
            }
            Ok(ViewerExit::Closed) | Ok(ViewerExit::OpenLauncher) => {}
            Err(e) => {
                eprintln!("Viewer error: {e}");
                #[cfg(target_os = "macos")]
                if !loopback && headless_secs.is_none() {
                    computer_mirror::mac_viewer::show_alert(
                        "Connection Error",
                        &format!("{e}"),
                        true,
                    );
                }
                #[cfg(target_os = "linux")]
                if !loopback && headless_secs.is_none() {
                    computer_mirror::linux_viewer::show_error_linux(&format!("{e}"));
                }
                if loopback || headless_secs.is_some() {
                    std::process::exit(1);
                }
            }
        }
        if !interactive {
            break;
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn main() {
    eprintln!("Unsupported platform for mirror-viewer.");
}
