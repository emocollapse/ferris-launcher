# Stage 1 architecture

## Dependency direction

`apps/desktop` owns the Slint view and composition root. It adapts typed core services to UI models and schedules asynchronous work outside the Slint event loop. `crates/flm-core` does not depend on Slint.

```text
Slint views
    │ properties and callbacks
    ▼
apps/desktop (view models, event loop, composition root)
    │ typed service calls
    ▼
flm-core
    ├── paths and config
    ├── network and Mojang metadata
    ├── verified artifact downloads
    ├── Java discovery
    └── process launch primitives
```

## Data layout

Standard mode uses `%APPDATA%\\FerrisLauncher`. Portable mode is selected only by the presence of `portable.flag` beside the executable and stores data in `FerrisLauncherData` beside it. Portable mode must pass a write probe before layout initialization.

The root contains `instances`, `assets`, `libraries`, `versions`, `runtimes`, `logs`, `tmp`, `backups` and `cache`. Profile directories are UUIDs; display names are validated labels and never become paths.

## Persistence invariants

- Settings and profile files use a temporary sibling file, flush/sync, then atomic replacement.
- The previous settings file is retained as `settings.toml.bak`.
- Corrupt settings are quarantined as `settings.toml.broken.<unix-time>`; the source is never silently overwritten.
- A schema newer than the running application is rejected without modifying the source file.
- Invalid profile files are skipped and left intact for diagnosis.

## Network and cache

The shared HTTP client has a unique application User-Agent, connection/request timeouts, proxy policy and a bounded semaphore. Mojang's version manifest is persisted as a last-good cache with ETag support. Manifest cache is available when the network is unavailable.

Downloads stream to a unique temporary file, report byte progress, support cooperative cancellation, verify the expected size and SHA-1 when provided, and publish the target only after verification.

## UI responsiveness

Catalog refresh and connection tests run on Tokio workers. Results are delivered to Slint through `invoke_from_event_loop`; network operations are not run from UI callbacks. The initial window is built from local profile metadata before the first catalog response.
