# Ferris Launcher v2

Native Windows x64 Minecraft launcher built with Rust and Slint. The launcher process does not require Java; Java runtimes are discovered locally or managed separately for game processes.

## Workspace

- `crates/flm-core`: UI-independent paths, configuration, networking, Mojang metadata, verified downloads, Vanilla installation, Java runtime management, launch planning and process supervision primitives.
- `apps/desktop`: Slint desktop shell and application composition root.
- `.github/workflows/windows-ci.yml`: Windows MSVC build, tests, Clippy and the downloadable `ferris-launcher-windows-x64` artifact.

## Stage 1 capabilities

- Standard data root under `%APPDATA%\\FerrisLauncher` and opt-in portable mode using `portable.flag`.
- UUID-backed profile directories and TOML settings/profile persistence with schema checks, validated global JVM memory limits, atomic writes, backup and corruption quarantine.
- Shared HTTPS client with request timeouts, configurable proxy policy, bounded concurrency and connectivity diagnostics.
- Mojang version manifest cache with ETag/last-good behavior and SHA-1 validation of downloaded version metadata.
- Cancellable streaming downloads with progress, expected-size and SHA-1 validation before publishing artifacts.
- Vanilla installation of the client JAR, applicable libraries, Windows natives, asset index, asset objects and client logging configuration.
- Native archive extraction with path traversal, symlink and decompressed-size protections.
- Java runtime discovery from managed runtimes and PATH. When the exact major is missing on Windows, the launcher can download an Eclipse Temurin JRE from Adoptium and validates its SHA-256 and archive size before extraction.
- Launch planning from Mojang version metadata, argument placeholder expansion, OS/feature rule evaluation, JVM argument normalization and classpath validation.
- Game process stdout/stderr capture, in-launcher console, process-tree termination and cooperative installation cancellation.

## Authentication boundary

Stage 1 uses a locally stored offline player identity (username and UUID). Microsoft, Xbox, XSTS and Minecraft Services authentication are not implemented in this stage. Consequently, this build is suitable for local/offline play and does not provide authenticated access to multiplayer servers that require a Microsoft account.

Network access is used for catalog refresh, game files and managed Java downloads; an offline player identity is not the same as operating the launcher with its network disabled. The `offline_mode` setting gates catalog refresh, Vanilla installation and Java provisioning/launch repair. Network diagnostics remain available as an explicit user action.

## Requirements

- Rust stable with Rust 1.95 or newer.
- Windows 10/11 x64, MSVC toolchain and Windows SDK for the packaged build.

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

The shared root contains `instances`, `assets`, `libraries`, `versions`, `runtimes`, `logs`, `tmp`, `backups` and `cache`. Profile directory names are UUIDs; display names are labels and never become paths.

## Scope exclusions

Modloaders, Modrinth integration, Microsoft/Xbox authentication, profile migration and release automation beyond the CI build artifact are outside Stage 1 and remain later roadmap work.
