#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::{error::Error, fs::OpenOptions, sync::Mutex, time::Duration};

use flm_core::{
    config::{ConfigStore, InstanceConfig},
    mojang::MojangCatalog,
    network::NetworkClient,
    paths::{DataPaths, DataMode},
};
use slint::{ModelRc, SharedString, VecModel};
use tokio::runtime::Builder;
use tracing_subscriber::EnvFilter;

slint::include_modules!();

fn main() -> Result<(), Box<dyn Error>> {
    let executable = std::env::current_exe()?;
    let paths = DataPaths::resolve(&executable)?;
    paths.ensure_layout()?;

    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.logs.join("launcher.log"))?;
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(Mutex::new(log_file))
        .with_ansi(false)
        .init();

    let store = ConfigStore::new(paths.clone());
    let settings = store.load_settings()?;
    let network = NetworkClient::new(settings.proxy, settings.max_parallel_downloads)?;
    let catalog = MojangCatalog::new(network.clone(), paths.cache.join("mojang"));

    let runtime = Builder::new_multi_thread().enable_all().build()?;
    let app = AppWindow::new()?;

    app.set_active_page("Instances".into());
    app.set_status_line(format!(
        "{} mode · data root {}",
        match paths.mode {
            DataMode::Standard => "Standard",
            DataMode::Portable => "Portable",
        },
        DataPaths::display_path(&paths.root)
    ).into());
    app.set_instances(instance_rows(store.load_instances()?));

    let weak = app.as_weak();
    let catalog_for_refresh = catalog.clone();
    let refresh_handle = runtime.handle().clone();
    app.on_refresh_catalog(move || {
        let catalog = catalog_for_refresh.clone();
        let weak = weak.clone();
        refresh_handle.spawn(async move {
            let result = catalog.manifest(true).await;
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
                        app.set_status_line("Mojang catalog updated; cached metadata is available offline".into());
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
                            result.status_code.map_or_else(|| "OK".into(), |code| format!("HTTP {code}"))
                        } else {
                            result.detail.clone()
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join("  |  ");
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    app.set_network_status(format!("{reachable}/{} endpoints reachable · {summary}", results.len()).into());
                    app.set_status_line("Network diagnostics completed".into());
                }
            });
        });
    });

    let weak = app.as_weak();
    let create_store = store.clone();
    app.on_open_create_dialog(move || {
        if let Some(app) = weak.upgrade() {
            app.set_create_dialog_open(true);
        }
    });

    let weak = app.as_weak();
    app.on_create_instance(move |name, version| {
        let display_name = name.to_string();
        let game_version = version.to_string();
        match create_store.create_instance(&display_name, &game_version, 4096) {
            Ok(instance) => {
                let instances = create_store.load_instances().unwrap_or_else(|error| {
                    tracing::error!(error = %error, "Cannot reload instance list");
                    vec![instance]
                });
                if let Some(app) = weak.upgrade() {
                    app.set_instances(instance_rows(instances));
                    app.set_create_dialog_open(false);
                    app.set_status_line(format!("Created Vanilla profile {}", display_name).into());
                }
            }
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.set_status_line(format!("Profile was not created: {error}").into());
                }
            }
        }
    });

    let weak = app.as_weak();
    app.on_navigate(move |page| {
        if let Some(app) = weak.upgrade() {
            app.set_active_page(page);
        }
    });

    let weak = app.as_weak();
    let startup_catalog = catalog.clone();
    runtime.handle().spawn(async move {
        match startup_catalog.manifest(true).await {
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
                        app.set_status_line(format!("Offline or catalog unavailable: {error}").into());
                    }
                });
            }
        }
    });

    let result = app.run();
    runtime.shutdown_timeout(Duration::from_secs(2));
    result?;
    Ok(())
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
