use std::{
    collections::HashSet,
    env,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::{FlmError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaInstallation {
    pub executable: PathBuf,
    pub major_version: u32,
    pub is_managed: bool,
}

#[derive(Debug, Clone)]
pub struct JavaManager {
    managed_root: PathBuf,
}

impl JavaManager {
    pub fn new(managed_root: PathBuf) -> Self {
        Self { managed_root }
    }

    pub fn candidates(&self) -> Vec<PathBuf> {
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();

        if let Ok(entries) = std::fs::read_dir(&self.managed_root) {
            for entry in entries.flatten() {
                for executable in java_executables(&entry.path()) {
                    push_unique(&mut candidates, &mut seen, executable);
                }
            }
        }

        if let Some(path) = env::var_os("PATH") {
            for directory in env::split_paths(&path) {
                for name in java_binary_names() {
                    let executable = directory.join(name);
                    if executable.is_file() {
                        push_unique(&mut candidates, &mut seen, executable);
                    }
                }
            }
        }

        candidates
    }

    pub fn discover(&self) -> Vec<JavaInstallation> {
        self.candidates()
            .into_iter()
            .filter_map(|path| self.inspect(&path).ok())
            .collect()
    }

    pub fn select(&self, required_major: u32) -> Result<JavaInstallation> {
        self.discover()
            .into_iter()
            .filter(|runtime| runtime.major_version == required_major)
            .max_by_key(|runtime| runtime.is_managed)
            .ok_or(FlmError::JavaNotFound)
    }

    fn inspect(&self, executable: &Path) -> Result<JavaInstallation> {
        let mut command = Command::new(executable);
        command.arg("-version").stdout(Stdio::null()).stderr(Stdio::piped());
        configure_no_console(&mut command);
        let output = command
            .output()
            .map_err(|error| FlmError::Process(format!("Cannot execute {}: {error}", executable.display())))?;
        if !output.status.success() {
            return Err(FlmError::Process(format!(
                "{} returned exit code {}",
                executable.display(),
                output.status
            )));
        }

        let text = String::from_utf8_lossy(&output.stderr);
        let major_version = parse_java_major(&text).ok_or_else(|| {
            FlmError::Process(format!("Cannot parse Java version from {}", executable.display()))
        })?;
        let is_managed = executable.starts_with(&self.managed_root);
        Ok(JavaInstallation {
            executable: executable.to_path_buf(),
            major_version,
            is_managed,
        })
    }
}

fn java_executables(runtime_dir: &Path) -> Vec<PathBuf> {
    let bin = runtime_dir.join("bin");
    java_binary_names()
        .into_iter()
        .map(|name| bin.join(name))
        .filter(|path| path.is_file())
        .collect()
}

fn java_binary_names() -> Vec<&'static str> {
    if cfg!(windows) {
        vec!["javaw.exe", "java.exe"]
    } else {
        vec!["java"]
    }
}

fn push_unique(candidates: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: PathBuf) {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
    if seen.insert(canonical) {
        candidates.push(path);
    }
}

fn parse_java_major(text: &str) -> Option<u32> {
    let lower = text.to_ascii_lowercase();
    let version_start = lower.find("version ").map(|index| index + 8);
    let version = version_start
        .and_then(|start| lower[start..].trim_start_matches('"').split(['"', ' ', '\n']).next())
        .or_else(|| {
            lower
                .split_whitespace()
                .find(|token| token.chars().next().is_some_and(|character| character.is_ascii_digit()))
        })?;
    let first = version.split('.').next()?.parse::<u32>().ok()?;
    if first == 1 {
        version.split('.').nth(1)?.parse().ok()
    } else {
        Some(first)
    }
}

fn configure_no_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    let _ = command;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_and_modern_java_versions() {
        assert_eq!(parse_java_major(r#"java version "1.8.0_402""#), Some(8));
        assert_eq!(parse_java_major(r#"openjdk version "21.0.2" 2024-01-16"#), Some(21));
        assert_eq!(parse_java_major("openjdk 17.0.10 2024-01-16"), Some(17));
    }

    #[test]
    fn unknown_version_is_rejected() {
        assert_eq!(parse_java_major("no version information"), None);
    }
}
