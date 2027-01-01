# Ferris Launcher v2

Native Windows x64 Minecraft launcher built with Rust and Slint. The launcher itself does not require Java; Java is managed separately for game processes.

## Workspace

- `crates/flm-core`: UI-independent paths, configuration, networking, Mojang metadata, verified downloads, Java discovery and process launch primitives.
- `apps/desktop`: Slint desktop shell and composition root.
- `.github/workflows/windows-ci.yml`: Windows MSVC build, tests, Clippy and the downloadable `ferris-launcher-windows-x64` artifact.

## Requirements

- Rust stable (Slint 1.19.1 requires Rust 1.95 or newer).
- Windows 10/11 x64 with the MSVC toolchain and Windows SDK for the packaged build.

## Build

```powershell
rustup update stable
rustup target add x86_64-pc-windows-msvc
cargo fmt --all -- --check
cargo check --workspace --all-targets --target x86_64-pc-windows-msvc
cargo test --workspace --all-targets --target x86_64-pc-windows-msvc
cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc -- -D warnings
cargo build --workspace --release --target x86_64-pc-windows-msvc
```

The CI workflow uploads `ferris-launcher.exe`, the application icon, build metadata and a SHA-256 checksum as `ferris-launcher-windows-x64`.

## Data locations

- Standard mode: `%APPDATA%\\FerrisLauncher`.
- Portable mode: `FerrisLauncherData` beside the executable when `portable.flag` exists beside the executable.

The shared root contains profiles, common assets/libraries/versions/runtimes, logs, temporary files and backups. Profile directory names are UUIDs; the display name is never used as a path.

## Current implementation boundary

This repository is being delivered in small, independently reviewable roadmap stages. The first stage establishes the workspace, native shell, safe data layout and configuration store, cached Mojang catalog, network test, verified streaming-download primitive, Java discovery and process-launch building blocks. Modloaders, Modrinth, Microsoft/Xbox authentication and migration/release automation beyond the CI artifact are outside this stage.
