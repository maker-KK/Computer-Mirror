# Contributing to Computer Mirror

Thank you for your interest in contributing to **Computer Mirror**!

## Development Prerequisites

- **Rust** 1.85+ (`rustup` stable toolchain)
- **Windows Host / Viewer**: Windows 10/11 (x64 or ARM64) with MSVC Build Tools (`x86_64-pc-windows-msvc` and/or `aarch64-pc-windows-msvc`)
- **macOS Host**: macOS 13.0+ (Apple Silicon or Intel) with Xcode Command Line Tools (`clang`)

## Building & Testing Locally

```sh
# Run unit & loopback integration tests (Windows or macOS)
cargo test --release --locked

# Build Windows Host + Viewer
cargo build --release --locked --bin mirror-host --bin mirror-viewer

# Build macOS Native Host (.app bundle)
sh packaging/build-host-macos.sh
```

On Windows, you can also run the automated local GPU loopback benchmark:

```powershell
python bench/v2-benchmark.py target/release/mirror-host.exe target/release/mirror-viewer.exe hevc 5
```

## Pull Request Guidelines

1. Keep PRs focused and well-scoped; add unit or integration tests for new logic or bug fixes.
2. Ensure `cargo test --release --locked` passes with **zero compiler warnings**.
3. Never commit personal IP addresses, PSKs, or local `computer-mirror.toml` files.

## Licensing of Contributions

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in Computer Mirror shall be dual-licensed under the **MIT License** and **Apache License, Version 2.0** (`MIT OR Apache-2.0`), without any additional terms or conditions.
