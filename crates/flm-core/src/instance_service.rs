use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use uuid::Uuid;

use crate::{
    FlmError, Result,
    config::{ConfigStore, InstanceConfig, validate_display_name},
    ids::{InstanceId, new_instance_id},
    paths::DataPaths,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CloneOptions {
    pub copy_saves: bool,
    pub copy_config: bool,
    pub copy_resourcepacks: bool,
    pub copy_shaderpacks: bool,
    pub copy_options: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeleteOptions {
    pub remove_game_files: bool,
}

#[derive(Debug, Clone)]
pub struct DeletedInstance {
    pub id: InstanceId,
    pub backup_path: PathBuf,
    pub game_files_removed: bool,
    pub warning: Option<String>,
}

#[derive(Clone, Default)]
pub struct InstanceLockRegistry {
    locked: Arc<Mutex<HashSet<InstanceId>>>,
}

impl InstanceLockRegistry {
    pub fn acquire(&self, id: InstanceId) -> Result<InstanceLock> {
        let mut locked = self
            .locked
            .lock()
            .map_err(|_| FlmError::Process("Instance lock registry is poisoned".into()))?;
        if !locked.insert(id) {
            return Err(FlmError::InvalidInput(format!(
                "Profile {id} is busy: stop the game or wait for the current operation"
            )));
        }
        Ok(InstanceLock { registry: self.clone(), id })
    }

    pub fn is_locked(&self, id: InstanceId) -> bool {
        self.locked.lock().map(|locked| locked.contains(&id)).unwrap_or(true)
    }
}

pub struct InstanceLock {
    registry: InstanceLockRegistry,
    id: InstanceId,
}

impl InstanceLock {
    pub fn instance_id(&self) -> InstanceId {
        self.id
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if let Ok(mut locked) = self.registry.locked.lock() {
            locked.remove(&self.id);
        }
    }
}

#[derive(Clone)]
pub struct InstanceService {
    paths: DataPaths,
    store: ConfigStore,
    locks: InstanceLockRegistry,
}

impl InstanceService {
    pub fn new(paths: DataPaths, store: ConfigStore) -> Self {
        Self { paths, store, locks: InstanceLockRegistry::default() }
    }

    pub fn lock_instance(&self, id: InstanceId) -> Result<InstanceLock> {
        self.resolve_instance_dir(id)?;
        self.locks.acquire(id)
    }

    pub fn is_locked(&self, id: InstanceId) -> bool {
        self.locks.is_locked(id)
    }

    pub fn instance_path(&self, id: InstanceId) -> PathBuf {
        self.paths.instances.join(id.to_string())
    }

    pub fn game_path(&self, id: InstanceId) -> PathBuf {
        self.instance_path(id).join("game")
    }

    pub fn rename(&self, id: InstanceId, new_name: &str) -> Result<InstanceConfig> {
        let _lock = self.lock_instance(id)?;
        let mut instance = self.store.load_instance(id)?;
        instance.display_name = validate_display_name(new_name)?;
        self.store.save_instance(&instance)?;
        Ok(instance)
    }

    pub fn clone_instance(
        &self,
        source_id: InstanceId,
        new_name: &str,
        options: CloneOptions,
    ) -> Result<InstanceConfig> {
        let _lock = self.lock_instance(source_id)?;
        let source_instance = self.store.load_instance(source_id)?;
        let display_name = validate_display_name(new_name)?;
        let source_dir = self.resolve_instance_dir(source_id)?;
        let source_game = source_dir.join("game");
        if source_game.exists() {
            let metadata = fs::symlink_metadata(&source_game)
                .map_err(|error| FlmError::io(&source_game, error))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(FlmError::Integrity {
                    path: source_game,
                    reason: "Profile game directory must be a regular directory, not a link".into(),
                });
            }
        }

        let new_id = new_instance_id();
        let destination = self.instance_path(new_id);
        let staging = self.paths.tmp.join(format!("instance-clone-{new_id}.tmp"));
        if destination.exists() || staging.exists() {
            return Err(FlmError::Integrity {
                path: destination,
                reason: "Generated profile UUID already exists".into(),
            });
        }

        fs::create_dir_all(&staging).map_err(|error| FlmError::io(&staging, error))?;
        let clone_result = (|| {
            let game_destination = staging.join("game");
            if source_game.is_dir() {
                copy_selected_game_data(&source_game, &game_destination, options)?;
            }

            let mut clone = source_instance;
            clone.id = new_id;
            clone.display_name = display_name;
            clone.created_at = unix_time();
            clone.last_played_at = None;
            let config_path = staging.join("instance.toml");
            let config_bytes = toml::to_string_pretty(&clone)?;
            write_new_file(&config_path, config_bytes.as_bytes())?;

            fs::rename(&staging, &destination)
                .map_err(|error| FlmError::io(&destination, error))?;
            Ok(clone)
        })();

        if clone_result.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        clone_result
    }

    pub fn delete_instance(
        &self,
        id: InstanceId,
        options: DeleteOptions,
    ) -> Result<DeletedInstance> {
        let _lock = self.lock_instance(id)?;
        let _instance = self.store.load_instance(id)?;
        let source = self.resolve_instance_dir(id)?;
        let deleted_root = self.paths.backups.join("deleted-instances");
        fs::create_dir_all(&deleted_root).map_err(|error| FlmError::io(&deleted_root, error))?;

        let backup_path = deleted_root.join(format!(
            "{}-{}-{}",
            id,
            unix_time(),
            Uuid::new_v4().simple()
        ));
        fs::rename(&source, &backup_path)
            .map_err(|error| FlmError::io(&backup_path, error))?;

        let mut game_files_removed = false;
        let mut warning = None;
        if options.remove_game_files {
            let game_path = backup_path.join("game");
            match remove_path_without_following_links(&game_path) {
                Ok(()) => game_files_removed = true,
                Err(error) => {
                    warning = Some(format!(
                        "Profile metadata was archived, but game data could not be removed: {error}"
                    ));
                }
            }
        }

        Ok(DeletedInstance { id, backup_path, game_files_removed, warning })
    }

    pub async fn verify_vanilla(
        &self,
        id: InstanceId,
        installer: &crate::vanilla::VanillaInstaller,
    ) -> Result<crate::vanilla::VerificationReport> {
        let _lock = self.lock_instance(id)?;
        let instance = self.store.load_instance(id)?;
        if instance.loader != crate::config::LoaderKind::Vanilla {
            return Err(FlmError::InvalidInput(
                "Stage 2 repair currently supports Vanilla profiles only".into(),
            ));
        }
        installer.inspect_installed(&instance.game_version_id).await
    }

    pub async fn repair_vanilla(
        &self,
        id: InstanceId,
        installer: &crate::vanilla::VanillaInstaller,
        allow_network: bool,
        cancellation: tokio_util::sync::CancellationToken,
        progress: Option<tokio::sync::mpsc::UnboundedSender<crate::downloader::DownloadProgress>>,
    ) -> Result<crate::vanilla::InstallSummary> {
        let _lock = self.lock_instance(id)?;
        let instance = self.store.load_instance(id)?;
        if instance.loader != crate::config::LoaderKind::Vanilla {
            return Err(FlmError::InvalidInput(
                "Stage 2 repair currently supports Vanilla profiles only".into(),
            ));
        }
        installer
            .install(&instance.game_version_id, allow_network, cancellation, progress)
            .await
    }

    pub fn open_instance_folder(&self, id: InstanceId) -> Result<PathBuf> {
        let instance_dir = self.resolve_instance_dir(id)?;
        let game_dir = instance_dir.join("game");
        let target = if game_dir.is_dir() { game_dir } else { instance_dir };
        open_with_shell(&target)?;
        Ok(target)
    }

    pub fn open_path(&self, path: &Path) -> Result<()> {
        if !path.exists() {
            return Err(FlmError::InvalidInput(format!(
                "The requested file or folder does not exist: {}",
                path.display()
            )));
        }
        open_with_shell(path)
    }

    fn resolve_instance_dir(&self, id: InstanceId) -> Result<PathBuf> {
        let path = self.instance_path(id);
        let metadata =
            fs::symlink_metadata(&path).map_err(|error| FlmError::io(&path, error))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(FlmError::Integrity {
                path,
                reason: "Profile directory is not a regular directory".into(),
            });
        }

        let canonical_root =
            fs::canonicalize(&self.paths.instances).map_err(|error| FlmError::io(&self.paths.instances, error))?;
        let canonical_path =
            fs::canonicalize(&path).map_err(|error| FlmError::io(&path, error))?;
        if !canonical_path.starts_with(&canonical_root) {
            return Err(FlmError::Integrity {
                path,
                reason: "Profile path escapes the instances directory".into(),
            });
        }
        Ok(path)
    }
}

fn copy_selected_game_data(
    source_game: &Path,
    destination_game: &Path,
    options: CloneOptions,
) -> Result<()> {
    let source_metadata =
        fs::symlink_metadata(source_game).map_err(|error| FlmError::io(source_game, error))?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_dir() {
        return Err(FlmError::Integrity {
            path: source_game.to_path_buf(),
            reason: "Clone source must be a regular game directory".into(),
        });
    }
    let source_root =
        fs::canonicalize(source_game).map_err(|error| FlmError::io(source_game, error))?;
    let selected = [
        ("saves", options.copy_saves),
        ("config", options.copy_config),
        ("resourcepacks", options.copy_resourcepacks),
        ("shaderpacks", options.copy_shaderpacks),
        ("options.txt", options.copy_options),
    ];

    for (name, enabled) in selected {
        if !enabled {
            continue;
        }
        let source = source_game.join(name);
        if !source.exists() {
            continue;
        }
        let metadata =
            fs::symlink_metadata(&source).map_err(|error| FlmError::io(&source, error))?;
        if metadata.file_type().is_symlink() {
            return Err(FlmError::Integrity {
                path: source,
                reason: "Clone refuses to follow symbolic links in profile data".into(),
            });
        }

        let canonical_source =
            fs::canonicalize(&source).map_err(|error| FlmError::io(&source, error))?;
        if !canonical_source.starts_with(&source_root) {
            return Err(FlmError::Integrity {
                path: source,
                reason: "Selected profile data resolves outside the game directory".into(),
            });
        }

        let destination = destination_game.join(name);
        copy_tree_without_links(&source, &destination, &source_root)?;
    }
    Ok(())
}

fn copy_tree_without_links(source: &Path, destination: &Path, source_root: &Path) -> Result<()> {
    let metadata =
        fs::symlink_metadata(source).map_err(|error| FlmError::io(source, error))?;
    if metadata.file_type().is_symlink() {
        return Err(FlmError::Integrity {
            path: source.to_path_buf(),
            reason: "Clone refuses to follow symbolic links in profile data".into(),
        });
    }

    let canonical =
        fs::canonicalize(source).map_err(|error| FlmError::io(source, error))?;
    if !canonical.starts_with(source_root) {
        return Err(FlmError::Integrity {
            path: source.to_path_buf(),
            reason: "Profile data resolves outside the source game directory".into(),
        });
    }

    if metadata.is_dir() {
        fs::create_dir_all(destination).map_err(|error| FlmError::io(destination, error))?;
        for entry in fs::read_dir(source).map_err(|error| FlmError::io(source, error))? {
            let entry = entry.map_err(|error| FlmError::io(source, error))?;
            let name = entry.file_name();
            if is_transient_entry(&name) {
                continue;
            }
            let target = destination.join(name);
            copy_tree_without_links(&entry.path(), &target, source_root)?;
        }
    } else if metadata.is_file() {
        let parent = destination.parent().ok_or_else(|| {
            FlmError::InvalidInput("Clone destination has no parent directory".into())
        })?;
        fs::create_dir_all(parent).map_err(|error| FlmError::io(parent, error))?;
        fs::copy(source, destination).map_err(|error| FlmError::io(destination, error))?;
    } else {
        return Err(FlmError::Integrity {
            path: source.to_path_buf(),
            reason: "Clone encountered an unsupported filesystem object".into(),
        });
    }
    Ok(())
}

fn is_transient_entry(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    let lower = name.to_ascii_lowercase();
    name.starts_with('.')
        || lower == "session.lock"
        || lower.ends_with(".lock")
        || lower.ends_with(".tmp")
        || lower.ends_with(".temp")
        || lower.ends_with('~')
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| FlmError::io(path, error))?;
    file.write_all(bytes).map_err(|error| FlmError::io(path, error))?;
    file.sync_all().map_err(|error| FlmError::io(path, error))
}

fn remove_path_without_following_links(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(FlmError::io(path, error)),
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path).map_err(|error| FlmError::io(path, error))
    } else {
        fs::remove_file(path).map_err(|error| FlmError::io(path, error))
    }
}

fn unix_time() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(windows)]
fn open_with_shell(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        UI::{
            Shell::ShellExecuteW,
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    };

    let operation = "open".encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let target = path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        return Err(FlmError::Process(format!(
            "Windows ShellExecute failed for {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

#[cfg(not(windows))]
fn open_with_shell(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    let command = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let command = "xdg-open";
    #[cfg(not(any(unix, target_os = "macos")))]
    let command = {
        let _ = path;
        return Err(FlmError::Process("Opening folders is only supported on Windows, macOS and Linux".into()));
    };

    std::process::Command::new(command)
        .arg(path)
        .spawn()
        .map_err(|error| FlmError::Process(format!("Unable to open {}: {error}", path.display())))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::{DataMode, DataPaths};

    fn service() -> (tempfile::TempDir, InstanceService) {
        let temp = tempfile::tempdir().expect("temporary root");
        let paths = DataPaths::from_root(
            DataMode::Standard,
            temp.path().to_path_buf(),
            temp.path().join("FerrisLauncher"),
        );
        paths.ensure_layout().expect("layout");
        let store = ConfigStore::new(paths.clone());
        (temp, InstanceService::new(paths, store))
    }

    #[test]
    fn rename_keeps_uuid_and_updates_display_name() {
        let (_temp, service) = service();
        let instance = service.store.create_instance("Original", "1.21.4", 4096).expect("profile");
        let renamed = service.rename(instance.id, "Renamed").expect("rename");
        assert_eq!(renamed.id, instance.id);
        assert_eq!(renamed.display_name, "Renamed");
        assert!(service.store.instance_path(instance.id).join("instance.toml").is_file());
    }

    #[test]
    fn clone_uses_new_uuid_and_copies_only_selected_game_data() {
        let (_temp, service) = service();
        let source = service.store.create_instance("Source", "1.21.4", 4096).expect("profile");
        let game = service.game_path(source.id);
        fs::create_dir_all(game.join("saves/world")).expect("save directory");
        fs::create_dir_all(game.join("config")).expect("config directory");
        fs::create_dir_all(game.join("logs")).expect("logs directory");
        fs::write(game.join("saves/world/level.dat"), b"world").expect("save");
        fs::write(game.join("config/mods.toml"), b"configuration").expect("config");
        fs::write(game.join("logs/latest.log"), b"log").expect("log");
        fs::write(game.join("saves/session.lock"), b"lock").expect("session lock");
        fs::write(game.join("saves/.incomplete.tmp"), b"temporary").expect("temporary file");
        fs::create_dir_all(game.join("crash-reports")).expect("crash reports");
        fs::write(game.join("crash-reports/crash.txt"), b"crash").expect("crash report");
        fs::write(game.join("options.txt"), b"options").expect("options");

        let clone = service
            .clone_instance(
                source.id,
                "Clone",
                CloneOptions {
                    copy_saves: true,
                    copy_config: true,
                    copy_resourcepacks: false,
                    copy_shaderpacks: false,
                    copy_options: true,
                },
            )
            .expect("clone");

        assert_ne!(clone.id, source.id);
        assert_eq!(clone.display_name, "Clone");
        assert_eq!(clone.last_played_at, None);
        let cloned_game = service.game_path(clone.id);
        assert_eq!(fs::read(cloned_game.join("saves/world/level.dat")).expect("cloned save"), b"world");
        assert_eq!(fs::read(cloned_game.join("config/mods.toml")).expect("cloned config"), b"configuration");
        assert_eq!(fs::read(cloned_game.join("options.txt")).expect("cloned options"), b"options");
        assert!(!cloned_game.join("saves/session.lock").exists());
        assert!(!cloned_game.join("saves/.incomplete.tmp").exists());
        assert!(!cloned_game.join("logs").exists());
        assert!(!cloned_game.join("crash-reports").exists());
    }

    #[test]
    fn clone_defaults_do_not_copy_user_data_or_shared_directories() {
        let (_temp, service) = service();
        let source = service.store.create_instance("Source", "1.21.4", 4096).expect("profile");
        let game = service.game_path(source.id);
        fs::create_dir_all(game.join("saves")).expect("saves");
        fs::write(game.join("saves/world.dat"), b"world").expect("world");
        let clone = service
            .clone_instance(source.id, "Clone", CloneOptions::default())
            .expect("clone");
        assert!(!service.game_path(clone.id).join("saves").exists());
        assert!(!service.instance_path(clone.id).join("runtime").exists());
        assert!(!service.instance_path(clone.id).join("cache").exists());
    }

    #[test]
    fn delete_archives_profile_and_never_touches_shared_cache() {
        let (_temp, service) = service();
        let instance = service.store.create_instance("Delete", "1.21.4", 4096).expect("profile");
        let game = service.game_path(instance.id);
        fs::create_dir_all(&game).expect("game directory");
        fs::write(game.join("user.dat"), b"user data").expect("user data");
        fs::create_dir_all(&service.paths.assets).expect("assets");
        fs::write(service.paths.assets.join("shared-object"), b"shared").expect("shared object");

        let deleted = service
            .delete_instance(instance.id, DeleteOptions::default())
            .expect("delete");
        assert!(!service.instance_path(instance.id).exists());
        assert!(deleted.backup_path.join("instance.toml").is_file());
        assert!(deleted.backup_path.join("game/user.dat").is_file());
        assert!(service.paths.assets.join("shared-object").is_file());
        assert!(!deleted.game_files_removed);
    }

    #[test]
    fn delete_can_remove_game_data_but_keeps_recovery_metadata() {
        let (_temp, service) = service();
        let instance = service.store.create_instance("Delete", "1.21.4", 4096).expect("profile");
        fs::create_dir_all(service.game_path(instance.id)).expect("game directory");
        let deleted = service
            .delete_instance(instance.id, DeleteOptions { remove_game_files: true })
            .expect("delete");
        assert!(deleted.game_files_removed);
        assert!(deleted.backup_path.join("instance.toml").is_file());
        assert!(!deleted.backup_path.join("game").exists());
    }

    #[test]
    fn operation_lock_blocks_mutating_operations_until_guard_is_dropped() {
        let (_temp, service) = service();
        let instance = service.store.create_instance("Locked", "1.21.4", 4096).expect("profile");
        let lock = service.lock_instance(instance.id).expect("lock profile");
        assert!(service.is_locked(instance.id));
        assert!(service.rename(instance.id, "Blocked").is_err());
        drop(lock);
        assert!(!service.is_locked(instance.id));
        assert!(service.rename(instance.id, "Allowed").is_ok());
    }
}
