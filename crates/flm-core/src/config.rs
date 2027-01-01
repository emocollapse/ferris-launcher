use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    FlmError, Result,
    ids::{InstanceId, new_instance_id},
    paths::DataPaths,
};

pub const SETTINGS_SCHEMA_VERSION: u32 = 1;
pub const INSTANCE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub schema_version: u32,
    pub max_parallel_downloads: usize,
    pub minimum_memory_mb: u32,
    pub maximum_memory_mb: u32,
    pub offline_mode: bool,
    pub offline_username: String,
    pub offline_uuid: String,
    pub proxy: ProxySettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            max_parallel_downloads: 10,
            minimum_memory_mb: 1024,
            maximum_memory_mb: 8192,
            offline_mode: false,
            offline_username: "Player".into(),
            offline_uuid: Uuid::new_v4().to_string(),
            proxy: ProxySettings::System,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        if !(1..=64).contains(&self.max_parallel_downloads) {
            return Err(FlmError::InvalidInput(
                "max_parallel_downloads must be between 1 and 64".into(),
            ));
        }
        if !(512..=131_072).contains(&self.minimum_memory_mb)
            || !(512..=131_072).contains(&self.maximum_memory_mb)
            || self.minimum_memory_mb > self.maximum_memory_mb
        {
            return Err(FlmError::InvalidInput(
                "Memory limits must satisfy 512 <= minimum <= maximum <= 131072 MiB".into(),
            ));
        }
        if !(3..=16).contains(&self.offline_username.len())
            || !self
                .offline_username
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(FlmError::InvalidInput(
                "Offline username must be 3–16 ASCII letters, digits or underscores".into(),
            ));
        }
        Uuid::parse_str(&self.offline_uuid).map_err(|error| {
            FlmError::InvalidInput(format!("Invalid offline player UUID: {error}"))
        })?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ProxySettings {
    Direct,
    #[default]
    System,
    Manual {
        url: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoaderKind {
    Vanilla,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceConfig {
    pub schema_version: u32,
    pub id: InstanceId,
    pub display_name: String,
    pub game_version_id: String,
    pub loader: LoaderKind,
    pub memory_mb: u32,
    pub created_at: u64,
    pub last_played_at: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ConfigStore {
    paths: DataPaths,
}

impl ConfigStore {
    pub fn new(paths: DataPaths) -> Self {
        Self { paths }
    }

    pub fn settings_path(&self) -> PathBuf {
        self.paths.root.join("settings.toml")
    }

    pub fn load_settings(&self) -> Result<Settings> {
        let path = self.settings_path();
        if !path.exists() {
            let settings = Settings::default();
            self.save_settings(&settings)?;
            return Ok(settings);
        }

        let source = fs::read_to_string(&path).map_err(|error| FlmError::io(&path, error))?;
        let mut settings: Settings = match toml::from_str(&source) {
            Ok(value) => value,
            Err(error) => {
                let broken = quarantine_file(&path)?;
                tracing::warn!(path = %broken.display(), "Corrupted settings were preserved");
                if let Some(mut recovered) = self.read_settings_backup()? {
                    recovered.schema_version = SETTINGS_SCHEMA_VERSION;
                    self.save_settings(&recovered)?;
                    return Ok(recovered);
                }
                let defaults = Settings::default();
                self.save_settings(&defaults)?;
                tracing::warn!(error = %error, "Using default settings after parse failure");
                return Ok(defaults);
            }
        };

        if settings.schema_version > SETTINGS_SCHEMA_VERSION {
            return Err(FlmError::UnsupportedSchema {
                found: settings.schema_version,
                supported: SETTINGS_SCHEMA_VERSION,
            });
        }

        if let Err(error) = settings.validate() {
            let broken = quarantine_file(&path)?;
            tracing::warn!(
                path = %broken.display(),
                error = %error,
                "Invalid settings were quarantined"
            );
            if let Some(mut recovered) = self.read_settings_backup()? {
                recovered.schema_version = SETTINGS_SCHEMA_VERSION;
                self.save_settings(&recovered)?;
                return Ok(recovered);
            }
            let defaults = Settings::default();
            self.save_settings(&defaults)?;
            tracing::warn!("Using default settings after invalid settings were quarantined");
            return Ok(defaults);
        }

        if settings.schema_version < SETTINGS_SCHEMA_VERSION {
            settings.schema_version = SETTINGS_SCHEMA_VERSION;
            self.save_settings(&settings)?;
        }

        Ok(settings)
    }

    fn read_settings_backup(&self) -> Result<Option<Settings>> {
        let path = self.settings_path().with_extension("toml.bak");
        if !path.is_file() {
            return Ok(None);
        }
        let source = fs::read_to_string(&path).map_err(|error| FlmError::io(&path, error))?;
        match toml::from_str::<Settings>(&source) {
            Ok(settings)
                if settings.schema_version <= SETTINGS_SCHEMA_VERSION
                    && settings.validate().is_ok() =>
            {
                Ok(Some(settings))
            }
            Ok(settings) if settings.schema_version <= SETTINGS_SCHEMA_VERSION => {
                tracing::warn!(path = %path.display(), "Settings backup contains invalid values");
                Ok(None)
            }
            Ok(settings) => Err(FlmError::UnsupportedSchema {
                found: settings.schema_version,
                supported: SETTINGS_SCHEMA_VERSION,
            }),
            Err(error) => {
                tracing::warn!(path = %path.display(), error = %error, "Settings backup is invalid");
                Ok(None)
            }
        }
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        settings.validate()?;
        let contents = toml::to_string_pretty(settings)?;
        atomic_write(&self.settings_path(), contents.as_bytes())
    }

    pub fn create_instance(
        &self,
        display_name: &str,
        game_version_id: &str,
        memory_mb: u32,
    ) -> Result<InstanceConfig> {
        let display_name = validate_display_name(display_name)?;
        let game_version_id = validate_game_version_id(game_version_id)?;
        validate_instance_memory(memory_mb)?;

        let config = InstanceConfig {
            schema_version: INSTANCE_SCHEMA_VERSION,
            id: new_instance_id(),
            display_name,
            game_version_id,
            loader: LoaderKind::Vanilla,
            memory_mb,
            created_at: unix_time(),
            last_played_at: None,
        };
        self.save_instance(&config)?;
        Ok(config)
    }

    pub fn save_instance(&self, config: &InstanceConfig) -> Result<()> {
        if config.schema_version > INSTANCE_SCHEMA_VERSION {
            return Err(FlmError::UnsupportedSchema {
                found: config.schema_version,
                supported: INSTANCE_SCHEMA_VERSION,
            });
        }
        validate_instance_memory(config.memory_mb)?;
        let directory = self.paths.instances.join(config.id.to_string());
        fs::create_dir_all(&directory).map_err(|error| FlmError::io(&directory, error))?;
        let contents = toml::to_string_pretty(config)?;
        atomic_write(&directory.join("instance.toml"), contents.as_bytes())
    }

    pub fn load_instance(&self, id: InstanceId) -> Result<InstanceConfig> {
        let path = self.paths.instances.join(id.to_string()).join("instance.toml");
        let source = fs::read_to_string(&path).map_err(|error| FlmError::io(&path, error))?;
        let instance: InstanceConfig = toml::from_str(&source)?;
        if instance.id != id {
            return Err(FlmError::Integrity {
                path,
                reason: "Instance ID does not match its UUID directory".into(),
            });
        }
        if instance.schema_version > INSTANCE_SCHEMA_VERSION {
            return Err(FlmError::UnsupportedSchema {
                found: instance.schema_version,
                supported: INSTANCE_SCHEMA_VERSION,
            });
        }
        validate_instance_memory(instance.memory_mb)?;
        Ok(instance)
    }

    pub fn update_last_played(&self, id: InstanceId, timestamp: u64) -> Result<InstanceConfig> {
        let mut instance = self.load_instance(id)?;
        instance.last_played_at = Some(timestamp);
        self.save_instance(&instance)?;
        Ok(instance)
    }

    pub fn load_instances(&self) -> Result<Vec<InstanceConfig>> {
        if !self.paths.instances.exists() {
            return Ok(Vec::new());
        }

        let entries = fs::read_dir(&self.paths.instances)
            .map_err(|error| FlmError::io(&self.paths.instances, error))?;
        let mut instances = Vec::new();

        for entry in entries {
            let entry = entry.map_err(|error| FlmError::io(&self.paths.instances, error))?;
            let path = entry.path().join("instance.toml");
            if !path.is_file() {
                continue;
            }

            let source = match fs::read_to_string(&path) {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!(path = %path.display(), error = %error, "Cannot read instance config");
                    continue;
                }
            };
            match toml::from_str::<InstanceConfig>(&source) {
                Ok(instance) if instance.schema_version > INSTANCE_SCHEMA_VERSION => {
                    tracing::warn!(
                        path = %path.display(),
                        schema = instance.schema_version,
                        "Instance config schema is newer than this launcher"
                    );
                }
                Ok(instance) if validate_instance_memory(instance.memory_mb).is_err() => {
                    tracing::warn!(
                        path = %path.display(),
                        "Skipping instance config with invalid memory allocation"
                    );
                }
                Ok(instance) => instances.push(instance),
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "Skipping invalid instance config without modifying it"
                ),
            }
        }

        instances.sort_by(|left, right| {
            right
                .last_played_at
                .unwrap_or(0)
                .cmp(&left.last_played_at.unwrap_or(0))
                .then_with(|| right.created_at.cmp(&left.created_at))
                .then_with(|| {
                    left.display_name.to_lowercase().cmp(&right.display_name.to_lowercase())
                })
        });
        Ok(instances)
    }

    pub fn instance_path(&self, id: InstanceId) -> PathBuf {
        self.paths.instances.join(id.to_string())
    }
}

fn validate_instance_memory(memory_mb: u32) -> Result<()> {
    if !(512..=131_072).contains(&memory_mb) {
        return Err(FlmError::InvalidInput(
            "Memory allocation must be between 512 and 131072 MiB".into(),
        ));
    }
    Ok(())
}

pub fn validate_display_name(value: &str) -> Result<String> {
    let normalized = value.trim().to_owned();
    if normalized.is_empty() || normalized.chars().count() > 64 {
        return Err(FlmError::InvalidInput(
            "Profile name must contain between 1 and 64 characters".into(),
        ));
    }
    if normalized.chars().any(char::is_control)
        || normalized.chars().any(|c| "<>:\"/\\|?*".contains(c))
    {
        return Err(FlmError::InvalidInput(
            "Profile name contains a character that Windows does not allow".into(),
        ));
    }

    let stem = normalized.split('.').next().unwrap_or("").trim().to_ascii_uppercase();
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&stem.as_str()) {
        return Err(FlmError::InvalidInput(
            "Profile name is a reserved Windows device name".into(),
        ));
    }
    Ok(normalized)
}

pub fn validate_game_version_id(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 64
        || value.chars().any(|c| c.is_control() || c == '/' || c == '\\')
        || value == "."
        || value == ".."
    {
        return Err(FlmError::InvalidInput("Invalid Minecraft version identifier".into()));
    }
    Ok(value.to_owned())
}

fn unix_time() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn quarantine_file(path: &Path) -> Result<PathBuf> {
    let timestamp = unix_time();
    let target = path.with_file_name(format!(
        "{}.broken.{timestamp}",
        path.file_name().and_then(|name| name.to_str()).unwrap_or("config")
    ));
    fs::rename(path, &target).map_err(|error| FlmError::io(&target, error))?;
    Ok(target)
}

fn atomic_write(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| FlmError::InvalidInput("Configuration path has no parent".into()))?;
    fs::create_dir_all(parent).map_err(|error| FlmError::io(parent, error))?;

    let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("config");
    let temporary = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| FlmError::io(&temporary, error))?;

    let write_result = (|| {
        file.write_all(contents).map_err(|error| FlmError::io(&temporary, error))?;
        file.sync_all().map_err(|error| FlmError::io(&temporary, error))?;
        drop(file);

        if path.is_file() {
            let backup = path.with_extension("toml.bak");
            fs::copy(path, &backup).map_err(|error| FlmError::io(&backup, error))?;
        }
        replace_file(&temporary, path)
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

#[cfg(windows)]
fn replace_file(source: &Path, destination: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let source_wide = source.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let destination_wide = destination.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();

    let result = unsafe {
        MoveFileExW(
            source_wide.as_ptr(),
            destination_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        return Err(FlmError::io(destination, std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(source: &Path, destination: &Path) -> Result<()> {
    fs::rename(source, destination).map_err(|error| FlmError::io(destination, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::{DataMode, DataPaths};

    fn store() -> (tempfile::TempDir, ConfigStore) {
        let temp = tempfile::tempdir().expect("temporary directory");
        let paths = DataPaths::from_root(
            DataMode::Standard,
            temp.path().to_path_buf(),
            temp.path().join("data"),
        );
        paths.ensure_layout().expect("layout");
        (temp, ConfigStore::new(paths))
    }

    #[test]
    fn settings_reject_inconsistent_memory_limits() {
        let (_temp, store) = store();
        let settings = Settings {
            minimum_memory_mb: 8192,
            maximum_memory_mb: 4096,
            ..Settings::default()
        };
        assert!(store.save_settings(&settings).is_err());
    }

    #[test]
    fn invalid_memory_settings_are_quarantined_and_recovered() {
        let (_temp, store) = store();
        let settings = Settings {
            minimum_memory_mb: 8192,
            maximum_memory_mb: 4096,
            ..Settings::default()
        };
        let contents = toml::to_string(&settings).expect("serialize settings");
        fs::write(store.settings_path(), contents).expect("write invalid settings");

        let recovered = store.load_settings().expect("recover defaults");
        assert_eq!(recovered.minimum_memory_mb, 1024);
        assert_eq!(recovered.maximum_memory_mb, 8192);
        assert!(
            fs::read_dir(store.paths.root.clone())
                .expect("root entries")
                .filter_map(std::result::Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().contains(".broken."))
        );
    }

    #[test]
    fn settings_round_trip_and_default_are_stable() {
        let (_temp, store) = store();
        let initial = store.load_settings().expect("default settings");
        assert_eq!(initial.max_parallel_downloads, 10);

        let mut changed = initial.clone();
        changed.max_parallel_downloads = 4;
        store.save_settings(&changed).expect("save settings");
        assert_eq!(store.load_settings().expect("reload").max_parallel_downloads, 4);
    }

    #[test]
    fn corrupt_settings_are_quarantined_not_overwritten_silently() {
        let (_temp, store) = store();
        fs::write(store.settings_path(), "this is not valid TOML").expect("corrupt file");

        let settings = store.load_settings().expect("recovery to defaults");
        assert_eq!(settings.schema_version, SETTINGS_SCHEMA_VERSION);
        assert!(
            fs::read_dir(store.paths.root.clone())
                .expect("root entries")
                .filter_map(std::result::Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().contains(".broken."))
        );
    }

    #[test]
    fn instance_uses_uuid_directory_and_validates_display_name() {
        let (_temp, store) = store();
        let config =
            store.create_instance("  Test Profile  ", "1.21.4", 4096).expect("create profile");
        assert_eq!(config.display_name, "Test Profile");
        assert!(store.instance_path(config.id).join("instance.toml").is_file());
        assert_eq!(store.load_instances().expect("load").len(), 1);
    }

    #[test]
    fn windows_reserved_names_are_rejected() {
        assert!(validate_display_name("CON").is_err());
        assert!(validate_display_name("My Profile").is_ok());
    }
}
