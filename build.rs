use std::path::PathBuf;
use std::process::Command;

fn pkg_config_flags(pkgs: &[&str], flag: &str) -> Result<Vec<String>, String> {
    let out = Command::new("pkg-config")
        .arg(flag)
        .args(pkgs)
        .output()
        .map_err(|e| format!("failed to run pkg-config: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.split_whitespace().map(str::to_owned).collect())
}

fn pkg_config_exists(pkgs: &[&str]) -> bool {
    Command::new("pkg-config")
        .arg("--exists")
        .args(pkgs)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn main() {
    println!("cargo:rerun-if-changed=packaging/icons/ComputerMirror.ico");
    println!("cargo:rerun-if-changed=src/mac_native.m");
    println!("cargo:rerun-if-changed=src/mac_viewer_native.m");
    println!("cargo:rerun-if-changed=src/linux_native.c");
    println!("cargo:rerun-if-changed=src/linux_wayland.c");

    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("windows") => {
            winresource::WindowsResource::new()
                .set_icon("packaging/icons/ComputerMirror.ico")
                .compile()
                .expect("could not embed the Computer Mirror application icon");
        }
        Ok("macos") => {
            let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR missing"));
            let obj_host = out_dir.join("mac_native.o");
            let obj_viewer = out_dir.join("mac_viewer_native.o");
            let lib = out_dir.join("libmac_native.a");

            let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
                Ok("aarch64") => "arm64",
                Ok("x86_64") => "x86_64",
                _ => "arm64",
            };

            for (src, obj) in [
                ("src/mac_native.m", &obj_host),
                ("src/mac_viewer_native.m", &obj_viewer),
            ] {
                let status = Command::new("clang")
                    .args([
                        "-c",
                        "-fobjc-arc",
                        "-O3",
                        "-arch",
                        arch,
                        "-mmacosx-version-min=13.0",
                        "-Wall",
                        "-Wextra",
                        "-Wno-unused-parameter",
                        src,
                        "-o",
                    ])
                    .arg(obj)
                    .status()
                    .unwrap_or_else(|e| panic!("failed to execute clang for {src}: {e}"));
                assert!(status.success(), "clang failed to compile {src}");
            }

            let ar_status = Command::new("ar")
                .args(["rcs"])
                .arg(&lib)
                .arg(&obj_host)
                .arg(&obj_viewer)
                .status()
                .expect("failed to execute ar for libmac_native.a");
            assert!(ar_status.success(), "ar failed to archive libmac_native.a");

            println!("cargo:rustc-link-search=native={}", out_dir.display());
            println!("cargo:rustc-link-lib=static=mac_native");
            for fw in [
                "ScreenCaptureKit",
                "VideoToolbox",
                "AudioToolbox",
                "CoreMedia",
                "CoreVideo",
                "CoreGraphics",
                "CoreImage",
                "CoreFoundation",
                "Foundation",
                "AppKit",
                "Carbon",
                "QuartzCore",
                "Metal",
            ] {
                println!("cargo:rustc-link-lib=framework={fw}");
            }
        }
        Ok("linux") => {
            let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR missing"));
            let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_owned());

            let req_pkgs = [
                "libavcodec",
                "libavutil",
                "libswscale",
                "x11",
                "xext",
                "xtst",
                "xrandr",
                "xfixes",
                "libpulse",
                "libpulse-simple",
                "sdl2",
            ];
            let mut pkgs: Vec<&str> = req_pkgs.to_vec();
            let has_wayland = pkg_config_exists(&["libpipewire-0.3", "dbus-1"]);
            if has_wayland {
                pkgs.push("libpipewire-0.3");
                pkgs.push("dbus-1");
            }

            let cflags = pkg_config_flags(&pkgs, "--cflags").unwrap_or_else(|e| {
                panic!(
                    "Missing required Linux dev packages ({e}). Install on Ubuntu:\n\
                     sudo apt install build-essential pkg-config libavcodec-dev libavutil-dev \
                     libswscale-dev libx11-dev libxext-dev libxtst-dev libxrandr-dev libxfixes-dev \
                     libpulse-dev libsdl2-dev libpipewire-0.3-dev libdbus-1-dev"
                )
            });
            let libs = pkg_config_flags(&pkgs, "--libs").expect("pkg-config --libs failed");

            let obj_main = out_dir.join("linux_native.o");
            let obj_wl = out_dir.join("linux_wayland.o");
            let lib = out_dir.join("liblinux_native.a");

            let mut objs = vec![obj_main.clone()];
            let mut cmd = Command::new(&cc);
            cmd.args([
                "-c",
                "-O3",
                "-std=gnu11",
                "-Wall",
                "-Wextra",
                "-Wno-unused-parameter",
                "-Wno-deprecated-declarations",
            ]);
            if has_wayland {
                cmd.arg("-DCM_HAVE_WAYLAND_PORTAL=1");
            }
            cmd.args(&cflags)
                .arg("src/linux_native.c")
                .arg("-o")
                .arg(&obj_main);
            let st = cmd.status().expect("failed to execute C compiler for linux_native.c");
            assert!(st.success(), "C compiler failed on src/linux_native.c");

            if has_wayland {
                let mut cmd_wl = Command::new(&cc);
                cmd_wl
                    .args([
                        "-c",
                        "-O3",
                        "-std=gnu11",
                        "-Wall",
                        "-Wextra",
                        "-Wno-unused-parameter",
                        "-DCM_HAVE_WAYLAND_PORTAL=1",
                    ])
                    .args(&cflags)
                    .arg("src/linux_wayland.c")
                    .arg("-o")
                    .arg(&obj_wl);
                let st_wl = cmd_wl
                    .status()
                    .expect("failed to execute C compiler for linux_wayland.c");
                assert!(st_wl.success(), "C compiler failed on src/linux_wayland.c");
                objs.push(obj_wl);
            }

            let mut ar = Command::new("ar");
            ar.arg("rcs").arg(&lib);
            for o in &objs {
                ar.arg(o);
            }
            assert!(ar.status().expect("ar failed").success());

            println!("cargo:rustc-link-search=native={}", out_dir.display());
            println!("cargo:rustc-link-lib=static=linux_native");
            for flag in libs {
                if let Some(dir) = flag.strip_prefix("-L") {
                    println!("cargo:rustc-link-search=native={dir}");
                } else if let Some(name) = flag.strip_prefix("-l") {
                    println!("cargo:rustc-link-lib={name}");
                }
            }
            println!("cargo:rustc-link-lib=pthread");
            println!("cargo:rustc-link-lib=m");
        }
        _ => {}
    }
}
