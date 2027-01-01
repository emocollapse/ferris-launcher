#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::{
    error::Error,
    fs::OpenOptions,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use flm_core::{
    config::{ConfigStore, InstanceConfig},
    downloader::{DownloadProgress, Downloader},
    instance_service::{CloneOptions, DeleteOptions, InstanceLock, InstanceService},
    java::JavaManager,
    launch::{GameProcess, OutputStream, ProcessOutput, terminate_process_tree},
    mojang::MojangCatalog,
    network::NetworkClient,
    paths::{DataMode, DataPaths},
    planner::{LaunchPlanner, OfflineIdentity},
    vanilla::{VanillaInstaller, VerificationReport},
};
use slint::{ModelRc, SharedString, VecModel, Weak};
use tokio::{runtime::Builder, sync::mpsc};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

slint::include_modules!();

fn main() -> Result<(), Box<dyn Error>> {
    let executable = std::env::current_exe()?;
    let paths = DataPaths::resolve(&executable)?;
    paths.ensure_layout()?;

    let log_file =
        OpenOptions::new().create(true).append(true).open(paths.logs.join("launcher.log"))?;
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(Mutex::new(log_file))
        .with_ansi(false)
        .init();

    let store = ConfigStore::new(paths.clone());
    let instance_service = InstanceService::new(paths.clone(), store.clone());
    let settings = store.load_settings()?;
    let offline_mode = settings.offline_mode;
    let identity = OfflineIdentity {
        username: settings.offline_username.clone(),
        uuid: Uuid::parse_str(&settings.offline_uuid)?,
    };
    let network = NetworkClient::new(settings.proxy.clone(), settings.max_parallel_downloads)?;
    let catalog = MojangCatalog::new(network.clone(), paths.cache.join("mojang"));
    let downloader = Downloader::new(network.clone());
    let installer = VanillaInstaller::new(catalog.clone(), downloader, paths.clone());
    let java_manager = JavaManager::new(paths.runtimes.clone());
    let planner = LaunchPlanner::new(paths.clone(), &settings)?;
    let runtime = Builder::new_multi_thread().enable_all().build()?;
    let app = AppWindow::new()?;

    app.set_active_page("Instances".into());
    app.set_status_line(
        format!(
            "{} mode · data root {}",
            match paths.mode {
                DataMode::Standard => "Standard",
                DataMode::Portable => "Portable",
            },
            DataPaths::display_path(&paths.root)
        )
        .into(),
    );
    app.set_instances(instance_rows(store.load_instances()?));
    app.set_crash_summary("".into());
    app.set_crash_log_path("".into());
    app.set_game_running(false);
    app.set_installing(false);
    app.set_console_text("Ferris Launcher process console\n".into());

    let active_pid = Arc::new(Mutex::new(None::<u32>));
    let install_cancellation = Arc::new(Mutex::new(None::<CancellationToken>));

    let weak = app.as_weak();
    let catalog_for_refresh = catalog.clone();
    let refresh_allow_network = !offline_mode;
    let refresh_handle = runtime.handle().clone();
    app.on_refresh_catalog(move || {
        let catalog = catalog_for_refresh.clone();
        let allow_network = refresh_allow_network;
        let weak = weak.clone();
        refresh_handle.spawn(async move {
            let result = catalog.manifest(allow_network).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(app) = weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(manifest) => {
                        let versions = manifest
                            .versions
                            .iter()
                            .map(|entry| SharedString::from(entry.id.clone()))
                            .collect::<Vec<_>>();
                        app.set_current_release(manifest.latest.release.clone().into());
                        app.set_create_version(manifest.latest.release.into());
                        app.set_versions(ModelRc::new(VecModel::from(versions)));
                        app.set_status_line(
                            "Mojang catalog updated; cached metadata is available offline".into(),
                        );
                    }
                    Err(error) => {
                        app.set_status_line(format!("Catalog unavailable: {error}").into());
                    }
                }
            });
        });
    });

    let weak = app.as_weak();
    let connection_network = network.clone();
    let connection_handle = runtime.handle().clone();
    app.on_test_connection(move || {
        let network = connection_network.clone();
        let weak = weak.clone();
        connection_handle.spawn(async move {
            let results = network.test_connection().await;
            let reachable = results.iter().filter(|result| result.reachable).count();
            let summary = results
                .iter()
                .map(|result| {
                    format!(
                        "{}: {}",
                        result.name,
                        if result.reachable {
                            result
                                .status_code
                                .map_or_else(|| "OK".into(), |code| format!("HTTP {code}"))
                        } else {
                            result.detail.clone()
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join("  |  ");
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    app.set_network_status(
                        format!("{reachable}/{} endpoints reachable · {summary}", results.len())
                            .into(),
                    );
                    app.set_status_line("Network diagnostics completed".into());
                }
            });
        });
    });

    let weak = app.as_weak();
    app.on_open_create_dialog(move || {
        if let Some(app) = weak.upgrade() {
            app.set_create_dialog_open(true);
        }
    });

    let weak = app.as_weak();
    let create_store = store.clone();
    let create_installer = installer.clone();
    let create_instances = instance_service.clone();
    let create_allow_network = !offline_mode;
    let create_handle = runtime.handle().clone();
    let create_cancel = install_cancellation.clone();
    app.on_create_instance(move |name, version| {
        let is_installing = create_cancel.lock().map(|current| current.is_some()).unwrap_or(true);
        if is_installing {
            if let Some(app) = weak.upgrade() {
                app.set_status_line("An installation is already running".into());
            }
            return;
        }
        let allow_network = create_allow_network;
        let display_name = name.to_string();
        let game_version = version.to_string();
        match create_store.create_instance(&display_name, &game_version, 4096) {
            Ok(instance) => {
                let profile_lock = match create_instances.lock_instance(instance.id) {
                    Ok(lock) => lock,
                    Err(error) => {
                        if let Some(app) = weak.upgrade() {
                            app.set_status_line(
                                format!("Profile created but cannot be locked: {error}").into(),
                            );
                        }
                        return;
                    }
                };
                let instances = create_store.load_instances().unwrap_or_else(|error| {
                    tracing::error!(error = %error, "Cannot reload instance list");
                    vec![instance.clone()]
                });
                if let Some(app) = weak.upgrade() {
                    app.set_instances(instance_rows(instances));
                    app.set_create_dialog_open(false);
                    app.set_installing(true);
                    app.set_status_line(
                        format!("Created profile {}; preparing Vanilla files…", display_name)
                            .into(),
                    );
                }

                let cancellation = CancellationToken::new();
                if let Ok(mut current) = create_cancel.lock() {
                    *current = Some(cancellation.clone());
                }
                let installer = create_installer.clone();
                let weak = weak.clone();
                let cancellation_state = create_cancel.clone();
                create_handle.spawn(async move {
                    let _profile_lock = profile_lock;
                    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
                    let install_future = installer.install(
                        &game_version,
                        allow_network,
                        cancellation.clone(),
                        Some(progress_tx),
                    );
                    tokio::pin!(install_future);
                    let mut progress_open = true;
                    let result = loop {
                        tokio::select! {
                            result = &mut install_future => break result,
                            progress = progress_rx.recv(), if progress_open => {
                                match progress {
                                    Some(progress) => {
                                        publish_download_progress(weak.clone(), progress);
                                    }
                                    None => progress_open = false,
                                }
                            }
                        }
                    };

                    if let Ok(mut current) = cancellation_state.lock() {
                        current.take();
                    }
                    let message = match result {
                        Ok(summary) => format!(
                            "Ready · downloaded {} files, reused {}, assets {}",
                            summary.downloaded, summary.reused, summary.assets
                        ),
                        Err(error) => format!("Vanilla installation failed: {error}"),
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak.upgrade() {
                            app.set_installing(false);
                            app.set_status_line(message.into());
                        }
                    });
                });
            }
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Profile was not created: {error}").into());
                }
            }
        }
    });

    let cancel_state = install_cancellation.clone();
    let weak = app.as_weak();
    app.on_cancel_install(move || {
        if let Ok(current) = cancel_state.lock()
            && let Some(cancellation) = current.as_ref()
        {
            cancellation.cancel();
            if let Some(app) = weak.upgrade() {
                app.set_status_line("Cancelling downloads…".into());
            }
        }
    });

    let weak = app.as_weak();
    let manage_store = store.clone();
    let manage_service = instance_service.clone();
    app.on_manage_instance(move |instance_id| {
        let id = match Uuid::parse_str(instance_id.as_str()) {
            Ok(id) => id,
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Invalid profile ID: {error}").into());
                }
                return;
            }
        };
        match manage_store.load_instance(id) {
            Ok(instance) => {
                let path = manage_service.instance_path(id);
                if let Some(app) = weak.upgrade() {
                    app.set_selected_instance_id(id.to_string().into());
                    app.set_selected_instance_name(instance.display_name.into());
                    app.set_selected_instance_path(DataPaths::display_path(&path).into());
                    app.set_manage_dialog_open(true);
                }
            }
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Cannot open profile manager: {error}").into());
                }
            }
        }
    });

    let weak = app.as_weak();
    let rename_service = instance_service.clone();
    let rename_store = store.clone();
    let rename_handle = runtime.handle().clone();
    app.on_rename_instance(move |instance_id, new_name| {
        let id = match Uuid::parse_str(instance_id.as_str()) {
            Ok(id) => id,
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Invalid profile ID: {error}").into());
                }
                return;
            }
        };
        let service = rename_service.clone();
        let store = rename_store.clone();
        let weak = weak.clone();
        let name = new_name.to_string();
        rename_handle.spawn_blocking(move || {
            let result = service.rename(id, &name);
            let instances = store.load_instances();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    match result {
                        Ok(instance) => {
                            app.set_selected_instance_name(instance.display_name.into());
                            match instances {
                                Ok(instances) => app.set_instances(instance_rows(instances)),
                                Err(error) => tracing::warn!(error = %error, "Cannot refresh instances after rename"),
                            }
                            app.set_status_line("Profile name updated".into());
                        }
                        Err(error) => app.set_status_line(format!("Rename failed: {error}").into()),
                    }
                }
            });
        });
    });

    let weak = app.as_weak();
    let clone_service = instance_service.clone();
    let clone_store = store.clone();
    let clone_handle = runtime.handle().clone();
    app.on_clone_instance(move |instance_id, new_name, saves, config, resourcepacks, shaderpacks, options| {
        let id = match Uuid::parse_str(instance_id.as_str()) {
            Ok(id) => id,
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Invalid profile ID: {error}").into());
                }
                return;
            }
        };
        let service = clone_service.clone();
        let store = clone_store.clone();
        let weak = weak.clone();
        let name = new_name.to_string();
        let options = CloneOptions {
            copy_saves: saves,
            copy_config: config,
            copy_resourcepacks: resourcepacks,
            copy_shaderpacks: shaderpacks,
            copy_options: options,
        };
        clone_handle.spawn_blocking(move || {
            let result = service.clone_instance(id, &name, options);
            let instances = store.load_instances();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    match result {
                        Ok(instance) => {
                            app.set_instances(instances.map(instance_rows).unwrap_or_else(|error| {
                                tracing::warn!(error = %error, "Cannot refresh profiles after clone");
                                app.get_instances()
                            }));
                            app.set_status_line(format!("Cloned profile as {} · {}", instance.display_name, instance.id).into());
                        }
                        Err(error) => app.set_status_line(format!("Clone failed: {error}").into()),
                    }
                }
            });
        });
    });

    let weak = app.as_weak();
    let folder_service = instance_service.clone();
    let folder_handle = runtime.handle().clone();
    app.on_open_instance_folder(move |instance_id| {
        let id = match Uuid::parse_str(instance_id.as_str()) {
            Ok(id) => id,
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Invalid profile ID: {error}").into());
                }
                return;
            }
        };
        let service = folder_service.clone();
        let weak = weak.clone();
        folder_handle.spawn_blocking(move || {
            let result = service.open_instance_folder(id);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    match result {
                        Ok(path) => app.set_status_line(
                            format!("Opened {}", DataPaths::display_path(&path)).into(),
                        ),
                        Err(error) => app
                            .set_status_line(format!("Cannot open profile folder: {error}").into()),
                    }
                }
            });
        });
    });

    let weak = app.as_weak();
    let verify_service = instance_service.clone();
    let verify_installer = installer.clone();
    let verify_handle = runtime.handle().clone();
    app.on_verify_instance(move |instance_id| {
        let id = match Uuid::parse_str(instance_id.as_str()) {
            Ok(id) => id,
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Invalid profile ID: {error}").into());
                }
                return;
            }
        };
        let service = verify_service.clone();
        let installer = verify_installer.clone();
        let weak = weak.clone();
        verify_handle.spawn(async move {
            let result = service.verify_vanilla(id, &installer).await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    match result {
                        Ok(report) => {
                            app.set_status_line(verification_summary(&report).into());
                            if !report.is_valid() {
                                app.set_active_page("Console".into());
                                app.set_console_text(verification_details(&report).into());
                            }
                        }
                        Err(error) => {
                            app.set_status_line(format!("Verification failed: {error}").into())
                        }
                    }
                }
            });
        });
    });

    let weak = app.as_weak();
    let repair_service = instance_service.clone();
    let repair_installer = installer.clone();
    let repair_handle = runtime.handle().clone();
    let repair_cancel = install_cancellation.clone();
    app.on_repair_instance(move |instance_id| {
        let id = match Uuid::parse_str(instance_id.as_str()) {
            Ok(id) => id,
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Invalid profile ID: {error}").into());
                }
                return;
            }
        };
        let cancellation = CancellationToken::new();
        {
            let Ok(mut current) = repair_cancel.lock() else {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line("Operation state is unavailable".into());
                }
                return;
            };
            if current.is_some() {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line("Another installation or repair is already running".into());
                }
                return;
            }
            *current = Some(cancellation.clone());
        }
        if let Some(app) = weak.upgrade() {
            app.set_installing(true);
            app.set_status_line("Preparing Vanilla repair…".into());
        }
        let service = repair_service.clone();
        let installer = repair_installer.clone();
        let weak = weak.clone();
        let cancellation_state = repair_cancel.clone();
        let allow_network = !offline_mode;
        repair_handle.spawn(async move {
            let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
            let repair = service.repair_vanilla(
                id,
                &installer,
                allow_network,
                cancellation.clone(),
                Some(progress_tx),
            );
            tokio::pin!(repair);
            let mut progress_open = true;
            let result = loop {
                tokio::select! {
                    result = &mut repair => break result,
                    progress = progress_rx.recv(), if progress_open => {
                        match progress {
                            Some(progress) => publish_download_progress(weak.clone(), progress),
                            None => progress_open = false,
                        }
                    }
                }
            };
            if let Ok(mut current) = cancellation_state.lock() {
                current.take();
            }
            let message = match result {
                Ok(summary) => format!(
                    "Repair complete for {} · downloaded {}, reused {}, assets {}",
                    summary.installed.version_id,
                    summary.downloaded,
                    summary.reused,
                    summary.assets
                ),
                Err(error) => format!("Repair failed: {error}"),
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    app.set_installing(false);
                    app.set_status_line(message.into());
                }
            });
        });
    });

    let weak = app.as_weak();
    let delete_service = instance_service.clone();
    let delete_store = store.clone();
    let delete_handle = runtime.handle().clone();
    app.on_delete_instance(move |instance_id, remove_game_files| {
        let id = match Uuid::parse_str(instance_id.as_str()) {
            Ok(id) => id,
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Invalid profile ID: {error}").into());
                }
                return;
            }
        };
        let service = delete_service.clone();
        let store = delete_store.clone();
        let weak = weak.clone();
        delete_handle.spawn_blocking(move || {
            let result = service.delete_instance(id, DeleteOptions { remove_game_files });
            let instances = store.load_instances();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    match result {
                        Ok(deleted) => {
                            match instances {
                                Ok(instances) => app.set_instances(instance_rows(instances)),
                                Err(error) => tracing::warn!(error = %error, "Cannot reload profiles after deletion"),
                            }
                            let status = deleted.warning.unwrap_or_else(|| {
                                format!("Profile archived at {}", DataPaths::display_path(&deleted.backup_path))
                            });
                            app.set_status_line(status.into());
                        }
                        Err(error) => app.set_status_line(format!("Delete failed: {error}").into()),
                    }
                }
            });
        });
    });

    let weak = app.as_weak();
    let crash_service = instance_service.clone();
    let crash_handle = runtime.handle().clone();
    app.on_open_crash_log(move |path| {
        let service = crash_service.clone();
        let path = PathBuf::from(path.as_str());
        let weak = weak.clone();
        crash_handle.spawn_blocking(move || {
            let result = service.open_path(&path);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    match result {
                        Ok(()) => app.set_status_line("Opened crash log".into()),
                        Err(error) => {
                            app.set_status_line(format!("Cannot open crash log: {error}").into())
                        }
                    }
                }
            });
        });
    });

    let weak = app.as_weak();
    app.on_navigate(move |page| {
        if let Some(app) = weak.upgrade() {
            app.set_active_page(page);
        }
    });

    let weak = app.as_weak();
    let launch_store = store.clone();
    let launch_history_store = store.clone();
    let launch_instances = instance_service.clone();
    let launch_installer = installer.clone();
    let launch_catalog = catalog.clone();
    let launch_network = network.clone();
    let launch_java = java_manager.clone();
    let launch_planner = planner.clone();
    let launch_identity = identity.clone();
    let launch_offline = offline_mode;
    let launch_pid = active_pid.clone();
    let launch_handle = runtime.handle().clone();
    app.on_launch_instance(move |instance_id| {
        let instance_id = match Uuid::parse_str(instance_id.as_str()) {
            Ok(id) => id,
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Invalid instance ID: {error}").into());
                }
                return;
            }
        };
        if launch_pid.lock().map(|pid| pid.is_some()).unwrap_or(true) {
            if let Some(app) = weak.upgrade() {
                app.set_status_line("A Minecraft process is already running".into());
            }
            return;
        }
        let profile_lock = match launch_instances.lock_instance(instance_id) {
            Ok(lock) => lock,
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Profile is busy: {error}").into());
                }
                return;
            }
        };
        if let Some(app) = weak.upgrade() {
            app.set_crash_summary("".into());
            app.set_crash_log_path("".into());
        }

        let log_path =
            launch_instances.game_path(instance_id).join("logs").join("ferris-console.log");
        let weak = weak.clone();
        let store = launch_store.clone();
        let installer = launch_installer.clone();
        let catalog = launch_catalog.clone();
        let network = launch_network.clone();
        let java_manager = launch_java.clone();
        let planner = launch_planner.clone();
        let identity = launch_identity.clone();
        let active_pid = launch_pid.clone();
        let history_store = launch_history_store.clone();
        let history_id = instance_id;
        launch_handle.spawn(async move {
            let profile_lock = profile_lock;
            let planned = async {
                let instance = store.load_instance(instance_id)?;
                let installed = match installer.verify_installed(&instance.game_version_id).await {
                    Ok(installed) => installed,
                    Err(_) => {
                        installer
                            .install(
                                &instance.game_version_id,
                                !launch_offline,
                                CancellationToken::new(),
                                None,
                            )
                            .await?
                            .installed
                    }
                };

                let manifest = catalog.manifest(!launch_offline).await?;
                let summary = manifest
                    .versions
                    .iter()
                    .find(|version| version.id == instance.game_version_id)
                    .ok_or_else(|| {
                        flm_core::FlmError::InvalidInput(format!(
                            "Version {} is absent from the cached catalog",
                            instance.game_version_id
                        ))
                    })?;
                let details = catalog.version_details(summary, !launch_offline).await?;
                let required_java = details
                    .java_version
                    .as_ref()
                    .map_or(installed.java_major, |version| version.major_version);
                let java = if launch_offline {
                    java_manager.select(required_java)?
                } else {
                    java_manager
                        .ensure_runtime(required_java, &network, CancellationToken::new(), None)
                        .await?
                };
                planner.plan(&instance, summary, &details, &installed, &java, &identity)
            }
            .await;

            let request = match planned {
                Ok(request) => request,
                Err(error) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak.upgrade() {
                            app.set_status_line(format!("Cannot launch instance: {error}").into());
                            app.set_game_running(false);
                        }
                    });
                    return;
                }
            };

            let (output_tx, output_rx) = mpsc::unbounded_channel();
            match request.spawn(output_tx).await {
                Ok(process) => {
                    let pid = process.pid;
                    if let Err(error) =
                        history_store.update_last_played(history_id, unix_time_seconds())
                    {
                        tracing::warn!(error = %error, "Cannot update last-played timestamp");
                    }
                    let updated_instances = history_store.load_instances().ok();
                    if let Ok(mut active) = active_pid.lock() {
                        *active = Some(pid);
                    }
                    let _ = slint::invoke_from_event_loop({
                        let weak = weak.clone();
                        move || {
                            if let Some(app) = weak.upgrade() {
                                if let Some(instances) = updated_instances {
                                    app.set_instances(instance_rows(instances));
                                }
                                app.set_game_running(true);
                                app.set_active_page("Console".into());
                                app.set_status_line(
                                    format!("Minecraft process started · PID {pid}").into(),
                                );
                            }
                        }
                    });
                    tokio::spawn(supervise_game_process(
                        process,
                        output_rx,
                        weak,
                        active_pid,
                        log_path,
                        profile_lock,
                    ));
                }
                Err(error) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak.upgrade() {
                            app.set_status_line(
                                format!("Minecraft failed to start: {error}").into(),
                            );
                            app.set_game_running(false);
                        }
                    });
                }
            }
        });
    });

    let weak = app.as_weak();
    let kill_pid = active_pid.clone();
    let kill_handle = runtime.handle().clone();
    app.on_kill_game(move || {
        let pid = kill_pid.lock().ok().and_then(|current| *current);
        let Some(pid) = pid else {
            if let Some(app) = weak.upgrade() {
                app.set_status_line("No active game process".into());
            }
            return;
        };
        let weak = weak.clone();
        kill_handle.spawn_blocking(move || {
            let result = terminate_process_tree(pid);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    match result {
                        Ok(()) => app
                            .set_status_line(format!("Termination requested for PID {pid}").into()),
                        Err(error) => {
                            app.set_status_line(format!("Cannot terminate game: {error}").into())
                        }
                    }
                }
            });
        });
    });

    let weak = app.as_weak();
    let startup_catalog = catalog.clone();
    runtime.handle().spawn(async move {
        match startup_catalog.manifest(!offline_mode).await {
            Ok(manifest) => {
                let versions = manifest
                    .versions
                    .iter()
                    .map(|entry| SharedString::from(entry.id.clone()))
                    .collect::<Vec<_>>();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = weak.upgrade() {
                        app.set_current_release(manifest.latest.release.clone().into());
                        app.set_create_version(manifest.latest.release.into());
                        app.set_versions(ModelRc::new(VecModel::from(versions)));
                        app.set_status_line("Ready · Mojang catalog loaded".into());
                    }
                });
            }
            Err(error) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = weak.upgrade() {
                        app.set_status_line(format!("Catalog unavailable: {error}").into());
                    }
                });
            }
        }
    });

    let result = app.run();
    if let Ok(mut cancellation) = install_cancellation.lock()
        && let Some(token) = cancellation.take()
    {
        token.cancel();
    }
    if let Ok(active) = active_pid.lock()
        && let Some(pid) = *active
    {
        let _ = terminate_process_tree(pid);
    }
    runtime.shutdown_timeout(Duration::from_secs(2));
    result?;
    Ok(())
}

async fn supervise_game_process(
    mut process: GameProcess,
    mut output_rx: mpsc::UnboundedReceiver<ProcessOutput>,
    weak: Weak<AppWindow>,
    active_pid: Arc<Mutex<Option<u32>>>,
    log_path: PathBuf,
    _profile_lock: InstanceLock,
) {
    let pid = process.pid;
    if let Some(parent) = log_path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            tracing::warn!(path = %parent.display(), error = %error, "Cannot create game log directory");
        }
    }
    let mut log_file = match OpenOptions::new().create(true).append(true).open(&log_path) {
        Ok(file) => Some(file),
        Err(error) => {
            tracing::warn!(path = %log_path.display(), error = %error, "Cannot open game process log");
            None
        }
    };

    let wait = process.wait();
    tokio::pin!(wait);
    let status = loop {
        tokio::select! {
            output = output_rx.recv() => {
                match output {
                    Some(output) => {
                        write_process_log(&mut log_file, &output);
                        publish_process_output(weak.clone(), output);
                    }
                    None => break wait.await,
                }
            }
            status = &mut wait => break status,
        }
    };

    while let Some(output) = output_rx.recv().await {
        write_process_log(&mut log_file, &output);
        publish_process_output(weak.clone(), output);
    }

    if let Ok(mut active) = active_pid.lock()
        && *active == Some(pid)
    {
        *active = None;
    }

    let log_path_display = DataPaths::display_path(&log_path);
    let (message, crash_summary) = match status {
        Ok(status) if status.success() => {
            (format!("Minecraft exited normally · PID {pid}"), String::new())
        }
        Ok(status) => {
            let code = status.code().map_or_else(|| "unknown".into(), |code| code.to_string());
            (
                format!("Minecraft exited with code {code} · log: {log_path_display}"),
                format!("Process exit code: {code}"),
            )
        }
        Err(error) => (
            format!("Unable to wait for Minecraft PID {pid}: {error}"),
            format!("Process supervision failed: {error}"),
        ),
    };
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            app.set_game_running(false);
            app.set_crash_summary(crash_summary.into());
            app.set_crash_log_path(log_path_display.into());
            if !app.get_crash_summary().is_empty() {
                app.set_active_page("Console".into());
            }
            app.set_status_line(message.into());
        }
    });
}

fn write_process_log(log_file: &mut Option<std::fs::File>, output: &ProcessOutput) {
    let Some(file) = log_file.as_mut() else {
        return;
    };
    let stream = match output.stream {
        OutputStream::Stdout => "OUT",
        OutputStream::Stderr => "ERR",
    };
    if let Err(error) = writeln!(file, "[{stream}] {}", output.line) {
        tracing::warn!(error = %error, "Unable to write Minecraft process log");
        *log_file = None;
    }
}

fn publish_download_progress(weak: Weak<AppWindow>, progress: DownloadProgress) {
    let file_name = progress
        .destination
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "artifact".into());
    let message = match progress.expected_bytes {
        Some(total) if total > 0 => format!(
            "Downloading {file_name} · {:.1}%",
            progress.received_bytes as f64 * 100.0 / total as f64
        ),
        _ => format!("Downloading {file_name} · {} bytes", progress.received_bytes),
    };
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            app.set_status_line(message.into());
        }
    });
}

fn publish_process_output(weak: Weak<AppWindow>, output: ProcessOutput) {
    let stream = match output.stream {
        OutputStream::Stdout => "OUT",
        OutputStream::Stderr => "ERR",
    };
    let line = output.line;
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            let mut contents = app.get_console_text().to_string();
            contents.push_str(stream);
            contents.push_str("  ");
            contents.push_str(&line);
            contents.push('\n');
            const MAX_CONSOLE_BYTES: usize = 64 * 1024;
            if contents.len() > MAX_CONSOLE_BYTES {
                let mut start = contents.len() - MAX_CONSOLE_BYTES;
                while !contents.is_char_boundary(start) {
                    start += 1;
                }
                contents.drain(..start);
            }
            app.set_console_text(contents.into());
        }
    });
}

fn verification_summary(report: &VerificationReport) -> String {
    if report.is_valid() {
        format!(
            "Verified Minecraft {} · {}/{} artifacts valid",
            report.version_id, report.valid_artifacts, report.expected_artifacts
        )
    } else {
        format!(
            "Minecraft {} needs repair · {} of {} artifacts valid · {} issue(s)",
            report.version_id,
            report.valid_artifacts,
            report.expected_artifacts,
            report.invalid_artifacts()
        )
    }
}

fn verification_details(report: &VerificationReport) -> String {
    let mut text = format!(
        "Verification report for Minecraft {}\n{} of {} artifacts valid\n\n",
        report.version_id, report.valid_artifacts, report.expected_artifacts
    );
    for issue in &report.issues {
        text.push_str("INVALID  ");
        text.push_str(&DataPaths::display_path(&issue.path));
        text.push_str("\n         ");
        text.push_str(&issue.reason);
        text.push('\n');
    }
    text
}

fn unix_time_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn instance_rows(instances: Vec<InstanceConfig>) -> ModelRc<InstanceRow> {
    let rows = instances
        .into_iter()
        .map(|instance| InstanceRow {
            id: instance.id.to_string().into(),
            display_name: instance.display_name.into(),
            game_version: instance.game_version_id.into(),
            loader: "Vanilla".into(),
            last_played: instance
                .last_played_at
                .map(|timestamp| format!("Last played · Unix {timestamp}"))
                .unwrap_or_else(|| "Never launched".into())
                .into(),
        })
        .collect::<Vec<_>>();
    ModelRc::new(VecModel::from(rows))
}
