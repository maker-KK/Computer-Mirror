#![cfg_attr(windows, windows_subsystem = "windows")]
//! Standalone CLI/daemon wrapper for Computer Mirror Dive (`mirror-ai` / `ComputerMirrorAI.exe`).
//! Reuses the shared `computer_mirror::dive_runtime` engine also embedded inside `mirror-viewer`.

fn main() -> std::io::Result<()> {
    computer_mirror::dive_runtime::run_standalone_main()
}
