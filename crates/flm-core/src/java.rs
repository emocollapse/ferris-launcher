use std::{
    collections::HashSet,
    env,
    fs::{self as std_fs, File},
    io,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zip::ZipArchive;

use crate::{FlmError, Result, downloader::DownloadProgress, network::NetworkClient};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaInstallation {
    /// Executable selected for game launches (javaw.exe on Windows).
    pub executable: PathBuf,
    pub major_version: u32,
    pub is_managed: bool,
}

#[derive(Debug, Clone)]
pub struct JavaManager {
    managed_root: PathBuf,
}

#[derive(Debug, Clone, Copy)]
struct RuntimeArchiveRequest<'a> {
    url: &'a str,
    destination: &'a Path,
    expected_size: u64,
    expected_sha256: &'a str,
}

#[derive(Debug, Deserialize)]
struct AdoptiumAsset {
    release_name: String,
    binary: AdoptiumBinary,
}

#[derive(Debug, Deserialize)]
struct AdoptiumBinary {
    architecture: String,
    image_type: String,
    os: String,
    download: AdoptiumDownload,
}

#[derive(Debug, Deserialize)]
struct AdoptiumDownload {
    link: String,
    name: String,
    size: u64,
    checksum: String,
}

impl JavaManager {
    pub fn new(managed_root: PathBuf) -> Self {
        Self { managed_root }
    }

    pub fn candidates(&self) -> Vec<PathBuf> {
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();

        if let Ok(entries) = std_fs::read_dir(&self.managed_root) {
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
        self.candidates().into_iter().filter_map(|path| self.inspect(&path).ok()).collect()
    }

    pub fn select(&self, required_major: u32) -> Result<JavaInstallation> {
        self.discover()
            .into_iter()
            .filter(|runtime| runtime.major_version == required_major)
            .max_by_key(|runtime| runtime.is_managed)
            .ok_or(FlmError::JavaNotFound)
    }

    /// Uses an exact-major local runtime when available, otherwise downloads
    /// the current Eclipse Temurin JRE for Windows x64 and verifies SHA-256
    /// before extracting or publishing it into the shared runtime directory.
    pub async fn ensure_runtime(
        &self,
        required_major: u32,
        network: &NetworkClient,
        cancellation: CancellationToken,
        progress: Option<mpsc::UnboundedSender<DownloadProgress>>,
    ) -> Result<JavaInstallation> {
        if !(8..=99).contains(&required_major) {
            return Err(FlmError::InvalidInput(
                "Java major version must be between 8 and 99".into(),
            ));
        }
        if let Ok(runtime) = self.select(required_major) {
            return Ok(runtime);
        }
        if !cfg!(target_os = "windows") {
            return Err(FlmError::JavaNotFound);
        }
        if cancellation.is_cancelled() {
            return Err(FlmError::Cancelled);
        }

        fs::create_dir_all(&self.managed_root)
            .await
            .map_err(|error| FlmError::io(&self.managed_root, error))?;

        let api_url = format!(
            "https://api.adoptium.net/v3/assets/latest/{required_major}/hotspot?architecture=x64&image_type=jre&os=windows&vendor=eclipse"
        );
        let _permit = tokio::select! {
            _ = cancellation.cancelled() => return Err(FlmError::Cancelled),
            permit = network.acquire() => permit?,
        };
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(FlmError::Cancelled),
            response = network.client().get(&api_url).send() => response?,
        };
        let assets: Vec<AdoptiumAsset> = response.error_for_status()?.json().await?;
        let asset = assets
            .into_iter()
            .find(|asset| {
                asset.binary.os.eq_ignore_ascii_case("windows")
                    && asset.binary.architecture.eq_ignore_ascii_case("x64")
                    && asset.binary.image_type.eq_ignore_ascii_case("jre")
            })
            .ok_or_else(|| {
                FlmError::InvalidInput(format!(
                    "Adoptium does not publish a Windows x64 JRE for Java {required_major}"
                ))
            })?;

        validate_sha256(&asset.binary.download.checksum)?;
        validate_https_url(&asset.binary.download.link)?;
        if asset.binary.download.size == 0 || asset.binary.download.name.is_empty() {
            return Err(FlmError::InvalidInput(
                "Adoptium returned incomplete JRE archive metadata".into(),
            ));
        }

        let release = safe_release_name(&asset.release_name)?;
        let destination = self.managed_root.join(format!("temurin-{required_major}-{release}"));
        let javaw = destination.join("bin").join("javaw.exe");
        let java = destination.join("bin").join("java.exe");
        if javaw.is_file() || java.is_file() {
            let probe = if java.is_file() { &java } else { &javaw };
            if let Ok(mut installed) = self.inspect(probe)
                && installed.major_version == required_major
            {
                installed.is_managed = true;
                return Ok(installed);
            }
            fs::remove_dir_all(&destination)
                .await
                .map_err(|error| FlmError::io(&destination, error))?;
        }

        let archive_path = self
            .managed_root
            .join(format!(".temurin-{required_major}-{}.zip.download", Uuid::new_v4()));
        let stage_path =
            self.managed_root.join(format!(".temurin-{required_major}-{}.staging", Uuid::new_v4()));

        let download = self
            .download_runtime_archive(
                network,
                RuntimeArchiveRequest {
                    url: &asset.binary.download.link,
                    destination: &archive_path,
                    expected_size: asset.binary.download.size,
                    expected_sha256: &asset.binary.download.checksum,
                },
                cancellation.clone(),
                progress,
            )
            .await;

        if let Err(error) = download {
            let _ = fs::remove_file(&archive_path).await;
            return Err(error);
        }

        let extraction_archive = archive_path.clone();
        let extraction_stage = stage_path.clone();
        let extract = tokio::task::spawn_blocking(move || {
            extract_runtime_archive(&extraction_archive, &extraction_stage)
        })
        .await
        .map_err(|error| FlmError::Process(format!("JRE extraction worker failed: {error}")))?;
        let _ = fs::remove_file(&archive_path).await;

        if let Err(error) = extract {
            let _ = fs::remove_dir_all(&stage_path).await;
            return Err(error);
        }

        if cancellation.is_cancelled() {
            let _ = fs::remove_dir_all(&stage_path).await;
            return Err(FlmError::Cancelled);
        }

        let stage_home = match find_runtime_home(&stage_path) {
            Ok(path) => path,
            Err(error) => {
                let _ = fs::remove_dir_all(&stage_path).await;
                return Err(error);
            }
        };
        if destination.exists() {
            fs::remove_dir_all(&destination)
                .await
                .map_err(|error| FlmError::io(&destination, error))?;
        }
        fs::rename(&stage_home, &destination).await.map_err(|error| {
            let _ = std_fs::remove_dir_all(&stage_path);
            FlmError::io(&destination, error)
        })?;
        let _ = fs::remove_dir_all(&stage_path).await;

        let launch_executable = if javaw.is_file() { javaw } else { java };
        let mut installed = self.inspect(&launch_executable)?;
        if installed.major_version != required_major {
            let _ = fs::remove_dir_all(&destination).await;
            return Err(FlmError::Integrity {
                path: launch_executable,
                reason: format!(
                    "Adoptium archive contains Java {}, but Java {required_major} was requested",
                    installed.major_version
                ),
            });
        }
        installed.is_managed = true;
        Ok(installed)
    }

    async fn download_runtime_archive(
        &self,
        network: &NetworkClient,
        request: RuntimeArchiveRequest<'_>,
        cancellation: CancellationToken,
        progress: Option<mpsc::UnboundedSender<DownloadProgress>>,
    ) -> Result<()> {
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(FlmError::Cancelled),
            response = network.client().get(request.url).send() => response?,
        };
        let response = response.error_for_status()?;
        let total = response.content_length().unwrap_or(request.expected_size);
        let mut stream = response.bytes_stream();
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(request.destination)
            .await
            .map_err(|error| FlmError::io(request.destination, error))?;
        let mut hasher = Sha256::new();
        let mut received = 0_u64;

        loop {
            let next = tokio::select! {
                _ = cancellation.cancelled() => {
                    drop(file);
                    let _ = fs::remove_file(request.destination).await;
                    return Err(FlmError::Cancelled);
                }
                chunk = stream.next() => chunk,
            };
            let Some(chunk) = next else {
                break;
            };
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    drop(file);
                    let _ = fs::remove_file(request.destination).await;
                    return Err(FlmError::Http(error));
                }
            };
            hasher.update(&chunk);
            if let Err(error) = file.write_all(&chunk).await {
                drop(file);
                let _ = fs::remove_file(request.destination).await;
                return Err(FlmError::io(request.destination, error));
            }
            received += chunk.len() as u64;
            if let Some(sender) = &progress {
                let _ = sender.send(DownloadProgress {
                    destination: request.destination.to_path_buf(),
                    received_bytes: received,
                    expected_bytes: Some(total),
                });
            }
        }

        if let Err(error) = file.sync_all().await {
            drop(file);
            let _ = fs::remove_file(request.destination).await;
            return Err(FlmError::io(request.destination, error));
        }
        drop(file);

        let actual = hex::encode(hasher.finalize());
        if received != request.expected_size
            || !actual.eq_ignore_ascii_case(request.expected_sha256)
        {
            let _ = fs::remove_file(request.destination).await;
            return Err(FlmError::Integrity {
                path: request.destination.to_path_buf(),
                reason: format!(
                    "Adoptium JRE archive validation failed: expected {} bytes and SHA-256 {}; received {received} bytes and SHA-256 {actual}",
                    request.expected_size,
                    request.expected_sha256
                ),
            });
        }
        Ok(())
    }

    fn inspect(&self, executable: &Path) -> Result<JavaInstallation> {
        let file_name = executable.file_name().map(|name| name.to_string_lossy());
        let probe_executable = if cfg!(windows)
            && file_name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case("javaw.exe"))
        {
            let sibling = executable.with_file_name("java.exe");
            if sibling.is_file() { sibling } else { executable.to_path_buf() }
        } else {
            executable.to_path_buf()
        };

        let mut command = Command::new(&probe_executable);
        command.arg("-version").stdout(Stdio::null()).stderr(Stdio::piped());
        configure_no_console(&mut command);
        let output = command.output().map_err(|error| {
            FlmError::Process(format!("Cannot execute {}: {error}", probe_executable.display()))
        })?;
        if !output.status.success() {
            return Err(FlmError::Process(format!(
                "{} returned exit code {}",
                probe_executable.display(),
                output.status
            )));
        }

        let text = String::from_utf8_lossy(&output.stderr);
        let major_version = parse_java_major(&text).ok_or_else(|| {
            FlmError::Process(format!(
                "Cannot parse Java version from {}",
                probe_executable.display()
            ))
        })?;
        let launch_executable = if cfg!(windows) {
            let javaw = probe_executable.with_file_name("javaw.exe");
            if javaw.is_file() { javaw } else { probe_executable }
        } else {
            probe_executable
        };
        let is_managed = launch_executable.starts_with(&self.managed_root);
        Ok(JavaInstallation { executable: launch_executable, major_version, is_managed })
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
    if cfg!(windows) { vec!["java.exe", "javaw.exe"] } else { vec!["java"] }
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
            lower.split_whitespace().find(|token| {
                token.chars().next().is_some_and(|character| character.is_ascii_digit())
            })
        })?;
    let first = version.split('.').next()?.parse::<u32>().ok()?;
    if first == 1 { version.split('.').nth(1)?.parse().ok() } else { Some(first) }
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

fn validate_sha256(value: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(FlmError::InvalidInput("Adoptium returned an invalid SHA-256 checksum".into()));
    }
    Ok(())
}

fn validate_https_url(value: &str) -> Result<()> {
    let url = reqwest::Url::parse(value)
        .map_err(|error| FlmError::InvalidInput(format!("Invalid JRE download URL: {error}")))?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err(FlmError::InvalidInput("JRE downloads require an HTTPS URL".into()));
    }
    Ok(())
}

fn safe_release_name(value: &str) -> Result<String> {
    if value.is_empty()
        || value.len() > 80
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'+' | b'.' | b'_'))
    {
        return Err(FlmError::InvalidInput(
            "Adoptium release name is not a safe path component".into(),
        ));
    }
    Ok(value.to_owned())
}

fn extract_runtime_archive(archive_path: &Path, destination: &Path) -> Result<()> {
    const MAX_ENTRIES: usize = 100_000;
    const MAX_TOTAL_SIZE: u64 = 2 * 1024 * 1024 * 1024;
    const MAX_ENTRY_SIZE: u64 = 512 * 1024 * 1024;

    std_fs::create_dir_all(destination).map_err(|error| FlmError::io(destination, error))?;
    let archive_file =
        File::open(archive_path).map_err(|error| FlmError::io(archive_path, error))?;
    let mut archive =
        ZipArchive::new(archive_file).map_err(|error| FlmError::Archive(error.to_string()))?;
    if archive.len() > MAX_ENTRIES {
        return Err(FlmError::Archive("Adoptium archive contains too many entries".into()));
    }

    let mut total_size = 0_u64;
    for index in 0..archive.len() {
        let mut entry =
            archive.by_index(index).map_err(|error| FlmError::Archive(error.to_string()))?;
        let name = entry.name().map_err(|error| FlmError::Archive(error.to_string()))?.into_owned();
        let relative = Path::new(&name);
        if relative.is_absolute()
            || relative.components().any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(FlmError::Archive(format!("Unsafe JRE archive path: {name}")));
        }
        if entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
            continue;
        }

        let size = entry.size();
        if size > MAX_ENTRY_SIZE || total_size.saturating_add(size) > MAX_TOTAL_SIZE {
            return Err(FlmError::Archive("Adoptium archive exceeded extraction limits".into()));
        }
        total_size += size;

        let output = destination.join(relative);
        if entry.is_dir() {
            std_fs::create_dir_all(&output).map_err(|error| FlmError::io(&output, error))?;
            continue;
        }
        if let Some(parent) = output.parent() {
            std_fs::create_dir_all(parent).map_err(|error| FlmError::io(parent, error))?;
        }
        let mut file = File::create(&output).map_err(|error| FlmError::io(&output, error))?;
        let copied =
            io::copy(&mut entry, &mut file).map_err(|error| FlmError::io(&output, error))?;
        if copied != size {
            return Err(FlmError::Archive(format!("JRE archive entry {name} was truncated")));
        }
    }

    find_runtime_home(destination)?;
    Ok(())
}

fn find_runtime_home(root: &Path) -> Result<PathBuf> {
    let direct = root.join("bin");
    if direct.join("java.exe").is_file() || direct.join("javaw.exe").is_file() {
        return Ok(root.to_path_buf());
    }

    let entries = std_fs::read_dir(root).map_err(|error| FlmError::io(root, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| FlmError::io(root, error))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let bin = path.join("bin");
        if bin.join("java.exe").is_file() || bin.join("javaw.exe").is_file() {
            return Ok(path);
        }
    }
    Err(FlmError::JavaNotFound)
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

    #[test]
    fn release_name_and_digest_are_validated() {
        assert!(safe_release_name("jdk-21.0.2+13").is_ok());
        assert!(safe_release_name("../outside").is_err());
        assert!(validate_sha256(&"a".repeat(64)).is_ok());
        assert!(validate_sha256("invalid").is_err());
    }
}
