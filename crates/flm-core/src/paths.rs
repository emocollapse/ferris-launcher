use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

#[cfg(not(windows))]
use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{FlmError, Result};

pub const PORTABLE_FLAG_FILE: &str = "portable.flag";
pub const PORTABLE_DATA_DIR: &str = "FerrisLauncherData";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataMode {
    Standard,
    Portable,
}

#[derive(Debug, Clone)]
pub struct DataPaths {
    pub mode: DataMode,
    pub executable_dir: PathBuf,
    pub root: PathBuf,
    pub instances: PathBuf,
    pub assets: PathBuf,
    pub libraries: PathBuf,
    pub versions: PathBuf,
    pub runtimes: PathBuf,
    pub logs: PathBuf,
    pub tmp: PathBuf,
    pub backups: PathBuf,
    pub cache: PathBuf,
}

#[cfg(windows)]
fn standard_data_root() -> Result<PathBuf> {
    std::env::var_os("APPDATA").filter(|value| !value.is_empty()).map(PathBuf::from).ok_or_else(
        || FlmError::InvalidInput("Windows APPDATA environment variable is unavailable".into()),
    )
}

#[cfg(not(windows))]
fn standard_data_root() -> Result<PathBuf> {
    let base_dirs = BaseDirs::new().ok_or_else(|| {
        FlmError::InvalidInput("Application data directory is unavailable".into())
    })?;
    Ok(base_dirs.data_dir().to_path_buf())
}

impl DataPaths {
    pub fn resolve(executable: &Path) -> Result<Self> {
        let executable_dir = executable
            .parent()
            .ok_or_else(|| {
                FlmError::InvalidInput("Executable path has no parent directory".into())
            })?
            .to_path_buf();

        let portable_flag = executable_dir.join(PORTABLE_FLAG_FILE);
        let mode = if portable_flag.is_file() { DataMode::Portable } else { DataMode::Standard };

        let root = match mode {
            DataMode::Portable => {
                let root = executable_dir.join(PORTABLE_DATA_DIR);
                Self::probe_writable(&root)?;
                root
            }
            DataMode::Standard => standard_data_root()?.join("FerrisLauncher"),
        };

        Ok(Self::from_root(mode, executable_dir, root))
    }

    pub fn from_root(mode: DataMode, executable_dir: PathBuf, root: PathBuf) -> Self {
        Self {
            mode,
            executable_dir,
            instances: root.join("instances"),
            assets: root.join("assets"),
            libraries: root.join("libraries"),
            versions: root.join("versions"),
            runtimes: root.join("runtimes"),
            logs: root.join("logs"),
            tmp: root.join("tmp"),
            backups: root.join("backups"),
            cache: root.join("cache"),
            root,
        }
    }

    pub fn ensure_layout(&self) -> Result<()> {
        for directory in [
            &self.root,
            &self.instances,
            &self.assets,
            &self.libraries,
            &self.versions,
            &self.runtimes,
            &self.logs,
            &self.tmp,
            &self.backups,
            &self.cache,
        ] {
            fs::create_dir_all(directory).map_err(|error| FlmError::io(directory, error))?;
        }

        Self::probe_writable(&self.root)
    }

    fn probe_writable(directory: &Path) -> Result<()> {
        fs::create_dir_all(directory).map_err(|error| FlmError::io(directory, error))?;
        let probe = directory.join(format!(".write-probe-{}.tmp", Uuid::new_v4()));
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
                .map_err(|error| FlmError::io(&probe, error))?;
            file.write_all(b"Ferris Launcher write probe")
                .map_err(|error| FlmError::io(&probe, error))?;
            file.sync_all().map_err(|error| FlmError::io(&probe, error))?;
            drop(file);
            fs::remove_file(&probe).map_err(|error| FlmError::io(&probe, error))?;
            Ok(())
        })();

        if result.is_err() {
            let _ = fs::remove_file(&probe);
        }
        result
    }

    pub fn display_path(path: &Path) -> String {
        let text = path.to_string_lossy();
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_idempotent_and_creates_shared_directories() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let paths = DataPaths::from_root(
            DataMode::Standard,
            temp.path().to_path_buf(),
            temp.path().join("FerrisLauncher"),
        );

        paths.ensure_layout().expect("first layout");
        paths.ensure_layout().expect("second layout");

        assert!(paths.instances.is_dir());
        assert!(paths.assets.is_dir());
        assert!(paths.libraries.is_dir());
        assert!(paths.versions.is_dir());
        assert!(paths.runtimes.is_dir());
        assert!(paths.logs.is_dir());
        assert!(paths.tmp.is_dir());
        assert!(paths.backups.is_dir());
    }

    #[test]
    fn display_path_removes_windows_extended_prefix() {
        let path = Path::new(r"\\?\C:\Users\Player\FerrisLauncher");
        assert_eq!(DataPaths::display_path(path), r"C:\Users\Player\FerrisLauncher");
    }
}
