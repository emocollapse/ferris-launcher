# Stage 1 architecture

## Dependency direction

`apps/desktop` owns the Slint view and composition root. It adapts typed core services to UI models and schedules asynchronous work outside the Slint event loop. `crates/flm-core` has no dependency on Slint.

```text
Slint views
    │ properties and callbacks
    ▼
apps/desktop
    ├── UI models and event-loop callbacks
    ├── Tokio task orchestration
    ├── profile creation and Vanilla install flow
    └── game-process lifecycle and console
    │ typed service calls
    ▼
flm-core
    ├── paths and config
    ├── network and Mojang metadata
    ├── verified downloads and Vanilla installer
    ├── Java discovery and managed Temurin runtime
    ├── launch argument planner
    └── game process primitives
```

## Data layout

Standard mode uses `%APPDATA%\\FerrisLauncher`. Portable mode is selected only by the presence of `portable.flag` beside the executable and stores data in `FerrisLauncherData` beside it. Portable mode must pass a write probe before layout initialization.

The root contains `instances`, `assets`, `libraries`, `versions`, `runtimes`, `logs`, `tmp`, `backups` and `cache`. Profile directories are UUIDs; display names are validated labels and never become paths.

## Persistence invariants

- Settings and profile files use a temporary sibling file, flush/sync, then atomic replacement.
- The previous settings file is retained as `settings.toml.bak`.
- Corrupt settings are quarantined as `settings.toml.broken.<unix-time>`; the source is not silently overwritten.
- A schema newer than the running application is rejected without modifying the source file.
- Invalid profile files are skipped and left intact for diagnosis.
- Offline identity username and UUID are persisted in settings; they are not Microsoft credentials.
- Global minimum/maximum JVM heap settings are validated on load/save. Each profile's requested heap is clamped to those global limits before launch.

## Network and cache

The shared HTTPS client has an application User-Agent, connection/request timeouts, proxy policy and a bounded semaphore. Mojang's version manifest is persisted as a last-good cache with ETag support. Cached manifest and version metadata support operation when network use is disabled.

Downloads stream to a unique temporary file, report byte progress, support cooperative cancellation, verify the expected size and SHA-1 when provided, and publish the target only after verification. The Vanilla installer handles client, library, native, asset-index, asset-object and client logging artifacts. Native extraction is staged and checks archive paths, symlinks, entry count and decompressed sizes.

## Java and launch

Java discovery checks managed runtime folders and executable locations on `PATH`. On Windows, if the required Java major is absent, the manager queries Adoptium for a Temurin JRE, verifies the archive SHA-256 and size, safely extracts to a staging directory and validates the installed executable version before publishing the runtime.

The launch planner builds process arguments from Mojang version metadata. It expands metadata placeholders, evaluates OS/feature rules, validates the installed artifact graph and builds a deduplicated classpath. The process layer owns memory flags, native library path, classpath and main class. Standard output and error are streamed to the desktop console; termination targets the process tree.

Stage 1 uses a locally persisted offline identity. Microsoft/Xbox/XSTS authentication and authenticated multiplayer support are deliberately excluded.

## UI responsiveness

Catalog refresh, network diagnostics, installation, Java management and game launching run on Tokio workers. Results and progress are delivered to Slint through `invoke_from_event_loop`; network and disk-heavy operations are not run from UI callbacks. The initial window is built from local profile metadata before the first catalog response.
