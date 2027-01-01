use std::{
    collections::{HashMap, HashSet},
    fs::{self as std_fs, File},
    io,
    path::{Component, Path, PathBuf},
};

use futures_util::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use tokio::{fs, sync::mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zip::ZipArchive;

use crate::{
    FlmError, Result,
    downloader::{DownloadArtifact, DownloadContext, DownloadProgress, Downloader},
    mojang::{Library, LibraryArtifact, MojangCatalog},
    paths::DataPaths,
};

const MAX_NATIVE_ENTRY_SIZE: u64 = 256 * 1024 * 1024;
const MAX_NATIVE_TOTAL_SIZE: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub path: PathBuf,
    pub sha1: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledVersion {
    pub schema_version: u32,
    pub version_id: String,
    pub java_major: u32,
    pub main_class: String,
    pub client_jar: PathBuf,
    pub asset_index_id: String,
    pub asset_index_path: PathBuf,
    pub libraries: Vec<PathBuf>,
    pub natives_directory: PathBuf,
    pub logging_argument: Option<String>,
    pub logging_file: Option<PathBuf>,
    pub artifacts: Vec<ArtifactRecord>,
}

#[derive(Debug, Clone)]
pub struct InstallSummary {
    pub installed: InstalledVersion,
    pub downloaded: usize,
    pub reused: usize,
    pub assets: usize,
}

#[derive(Debug, Clone)]
pub struct ArtifactIssue {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct VerificationReport {
    pub version_id: String,
    pub expected_artifacts: usize,
    pub valid_artifacts: usize,
    pub issues: Vec<ArtifactIssue>,
}

impl VerificationReport {
    pub fn is_valid(&self) -> bool {
        self.issues.is_empty()
    }

    pub fn invalid_artifacts(&self) -> usize {
        self.issues.len()
    }
}

#[derive(Debug, Clone, Deserialize)]
struct AssetIndexDocument {
    objects: HashMap<String, AssetObject>,
}

#[derive(Debug, Clone, Deserialize)]
struct AssetObject {
    hash: String,
    size: u64,
}

#[derive(Clone)]
pub struct VanillaInstaller {
    catalog: MojangCatalog,
    downloader: Downloader,
    paths: DataPaths,
}

impl VanillaInstaller {
    pub fn new(catalog: MojangCatalog, downloader: Downloader, paths: DataPaths) -> Self {
        Self { catalog, downloader, paths }
    }

    pub async fn install(
        &self,
        version_id: &str,
        allow_network: bool,
        cancellation: CancellationToken,
        progress: Option<mpsc::UnboundedSender<DownloadProgress>>,
    ) -> Result<InstallSummary> {
        validate_identifier(version_id)?;
        if cancellation.is_cancelled() {
            return Err(FlmError::Cancelled);
        }

        let manifest = self.catalog.manifest(allow_network).await?;
        let summary =
            manifest.versions.iter().find(|version| version.id == version_id).ok_or_else(|| {
                FlmError::InvalidInput(format!(
                    "Minecraft version {version_id} is not present in the Mojang catalog"
                ))
            })?;
        let details = self.catalog.version_details(summary, allow_network).await?;
        if details.id != version_id {
            return Err(FlmError::Integrity {
                path: self.paths.versions.join(version_id),
                reason: format!("Requested metadata for {version_id}, received {}", details.id),
            });
        }

        let version_dir = self.paths.versions.join(version_id);
        fs::create_dir_all(&version_dir)
            .await
            .map_err(|error| FlmError::io(&version_dir, error))?;

        let client = details.downloads.client.as_ref().ok_or_else(|| {
            FlmError::InvalidInput(format!("Version {version_id} does not provide a client jar"))
        })?;
        validate_sha1(&client.sha1)?;
        let client_jar = version_dir.join(format!("{version_id}.jar"));

        let asset_index = details.asset_index.as_ref().ok_or_else(|| {
            FlmError::InvalidInput(format!("Version {version_id} has no asset index"))
        })?;
        validate_identifier(&asset_index.id)?;
        validate_sha1(&asset_index.sha1)?;
        let asset_index_path =
            self.paths.assets.join("indexes").join(format!("{}.json", asset_index.id));

        let mut artifacts = Vec::<DownloadArtifact>::new();
        let mut records = Vec::<ArtifactRecord>::new();
        let mut libraries = Vec::<PathBuf>::new();
        let mut native_archives = Vec::<PathBuf>::new();

        push_download(
            &mut artifacts,
            &mut records,
            client_jar.clone(),
            &client.url,
            Some(client.sha1.clone()),
            Some(client.size),
        );

        push_download(
            &mut artifacts,
            &mut records,
            asset_index_path.clone(),
            &asset_index.url,
            Some(asset_index.sha1.clone()),
            Some(asset_index.size),
        );

        for library in &details.libraries {
            if !library_allowed(library) {
                continue;
            }

            let Some(downloads) = &library.downloads else {
                continue;
            };

            if let Some(artifact) = &downloads.artifact {
                let relative = safe_relative_path(&artifact.path)?;
                let destination = self.paths.libraries.join(relative);
                libraries.push(destination.clone());
                add_library_artifact(&mut artifacts, &mut records, destination, artifact)?;
            }

            if let Some(classifier) = native_classifier(library)
                && let Some(artifact) = downloads
                    .classifiers
                    .as_ref()
                    .and_then(|classifiers| classifiers.get(&classifier))
            {
                let relative = safe_relative_path(&artifact.path)?;
                let destination = self.paths.libraries.join(relative);
                native_archives.push(destination.clone());
                add_library_artifact(&mut artifacts, &mut records, destination, artifact)?;
            }
        }

        let mut logging_argument = None;
        let mut logging_file = None;
        if let Some(logging) = details.logging.as_ref().and_then(|value| value.client.as_ref()) {
            validate_sha1(&logging.file.sha1)?;
            let relative = safe_relative_path(&format!("log_configs/{}", logging.file.id))?;
            let destination = self.paths.assets.join(relative);
            push_download(
                &mut artifacts,
                &mut records,
                destination.clone(),
                &logging.file.url,
                Some(logging.file.sha1.clone()),
                Some(logging.file.size),
            );
            logging_argument = Some(logging.argument.clone());
            logging_file = Some(destination);
        }

        let (downloaded, reused) = self
            .execute_batch(artifacts, allow_network, cancellation.clone(), progress.clone())
            .await?;

        if cancellation.is_cancelled() {
            return Err(FlmError::Cancelled);
        }

        let index_bytes = fs::read(&asset_index_path)
            .await
            .map_err(|error| FlmError::io(&asset_index_path, error))?;
        let index: AssetIndexDocument = serde_json::from_slice(&index_bytes)?;
        let mut asset_artifacts = Vec::with_capacity(index.objects.len());
        let mut asset_records = Vec::with_capacity(index.objects.len());
        for object in index.objects.values() {
            validate_sha1(&object.hash)?;
            let destination =
                self.paths.assets.join("objects").join(&object.hash[..2]).join(&object.hash);
            push_download(
                &mut asset_artifacts,
                &mut asset_records,
                destination,
                &format!(
                    "https://resources.download.minecraft.net/{}/{}",
                    &object.hash[..2],
                    object.hash
                ),
                Some(object.hash.clone()),
                Some(object.size),
            );
        }

        let (asset_downloaded, asset_reused) = self
            .execute_batch(asset_artifacts, allow_network, cancellation.clone(), progress)
            .await?;

        if cancellation.is_cancelled() {
            return Err(FlmError::Cancelled);
        }

        let natives_directory = version_dir.join("natives");
        let archive_paths = native_archives.clone();
        let extraction_target = natives_directory.clone();
        tokio::task::spawn_blocking(move || {
            extract_native_archives(&archive_paths, &extraction_target)
        })
        .await
        .map_err(|error| FlmError::Process(format!("Native extraction task failed: {error}")))??;

        let mut seen_libraries = HashSet::new();
        libraries.retain(|library| seen_libraries.insert(library.clone()));
        let mut all_records = records;
        all_records.extend(asset_records);
        all_records.sort_by(|left, right| left.path.cmp(&right.path));
        all_records.dedup_by(|left, right| left.path == right.path);

        let installed = InstalledVersion {
            schema_version: 1,
            version_id: version_id.to_owned(),
            java_major: details.java_version.as_ref().map_or(8, |java| java.major_version),
            main_class: details.main_class,
            client_jar,
            asset_index_id: asset_index.id.clone(),
            asset_index_path,
            libraries,
            natives_directory,
            logging_argument,
            logging_file,
            artifacts: all_records,
        };

        self.save_install_manifest(&installed).await?;
        Ok(InstallSummary {
            installed,
            downloaded: downloaded + asset_downloaded,
            reused: reused + asset_reused,
            assets: index.objects.len(),
        })
    }

    async fn execute_batch(
        &self,
        artifacts: Vec<DownloadArtifact>,
        allow_network: bool,
        cancellation: CancellationToken,
        progress: Option<mpsc::UnboundedSender<DownloadProgress>>,
    ) -> Result<(usize, usize)> {
        let downloader = self.downloader.clone();
        let mut downloaded = 0;
        let mut reused = 0;

        let outcomes = futures_util::stream::iter(artifacts.into_iter().map(|artifact| {
            let downloader = downloader.clone();
            let cancellation = cancellation.clone();
            let progress = progress.clone();
            async move {
                if cancellation.is_cancelled() {
                    return Err(FlmError::Cancelled);
                }

                if !allow_network {
                    let valid = if artifact.destination.is_file() {
                        let size_matches = match artifact.expected_size {
                            Some(size) => std::fs::metadata(&artifact.destination)
                                .map(|metadata| metadata.len() == size)
                                .unwrap_or(false),
                            None => true,
                        };
                        match artifact.expected_sha1.as_deref() {
                            Some(sha1) if size_matches => {
                                crate::downloader::verify_sha1(&artifact.destination, sha1).await?
                            }
                            _ => false,
                        }
                    } else {
                        false
                    };
                    if !valid {
                        return Err(FlmError::Integrity {
                            path: artifact.destination,
                            reason:
                                "Required artifact is missing or cannot be verified in offline mode"
                                    .into(),
                        });
                    }
                    return Ok(crate::downloader::DownloadState::Cached);
                }

                downloader.download(&artifact, DownloadContext { cancellation, progress }).await
            }
        }))
        .buffer_unordered(10)
        .try_collect::<Vec<_>>()
        .await?;

        for outcome in outcomes {
            match outcome {
                crate::downloader::DownloadState::Downloaded => downloaded += 1,
                crate::downloader::DownloadState::Cached => reused += 1,
            }
        }
        Ok((downloaded, reused))
    }

    async fn save_install_manifest(&self, installed: &InstalledVersion) -> Result<()> {
        let version_dir = self.paths.versions.join(&installed.version_id);
        let destination = version_dir.join("ferris-install.json");
        let temporary = version_dir.join(format!(".ferris-install.{}.tmp", Uuid::new_v4()));
        let bytes = serde_json::to_vec_pretty(installed)?;
        fs::write(&temporary, bytes).await.map_err(|error| FlmError::io(&temporary, error))?;
        if destination.exists() {
            fs::remove_file(&destination)
                .await
                .map_err(|error| FlmError::io(&destination, error))?;
        }
        fs::rename(&temporary, &destination)
            .await
            .map_err(|error| FlmError::io(&destination, error))
    }

    pub async fn load_installed(&self, version_id: &str) -> Result<InstalledVersion> {
        validate_identifier(version_id)?;
        let path = self.paths.versions.join(version_id).join("ferris-install.json");
        let bytes = fs::read(&path).await.map_err(|error| FlmError::io(&path, error))?;
        let installed: InstalledVersion = serde_json::from_slice(&bytes)?;
        if installed.version_id != version_id {
            return Err(FlmError::Integrity {
                path,
                reason: "Installed version manifest ID does not match the requested version".into(),
            });
        }
        Ok(installed)
    }

    pub async fn inspect_installed(&self, version_id: &str) -> Result<VerificationReport> {
        let installed = self.load_installed(version_id).await?;
        let mut valid_artifacts = 0;
        let mut issues = Vec::new();

        for artifact in &installed.artifacts {
            let metadata = match fs::metadata(&artifact.path).await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    issues.push(ArtifactIssue {
                        path: artifact.path.clone(),
                        reason: "Required artifact is missing".into(),
                    });
                    continue;
                }
                Err(error) => {
                    issues.push(ArtifactIssue {
                        path: artifact.path.clone(),
                        reason: format!("Cannot inspect artifact: {error}"),
                    });
                    continue;
                }
            };

            if metadata.len() != artifact.size {
                issues.push(ArtifactIssue {
                    path: artifact.path.clone(),
                    reason: format!(
                        "Size mismatch: expected {}, got {}",
                        artifact.size,
                        metadata.len()
                    ),
                });
                continue;
            }

            match crate::downloader::verify_sha1(&artifact.path, &artifact.sha1).await {
                Ok(true) => valid_artifacts += 1,
                Ok(false) => issues.push(ArtifactIssue {
                    path: artifact.path.clone(),
                    reason: format!("SHA-1 mismatch (expected {})", artifact.sha1),
                }),
                Err(error) => issues.push(ArtifactIssue {
                    path: artifact.path.clone(),
                    reason: format!("Cannot hash artifact: {error}"),
                }),
            }
        }

        if !installed.client_jar.is_file() {
            issues.push(ArtifactIssue {
                path: installed.client_jar.clone(),
                reason: "Minecraft client JAR is missing".into(),
            });
        }
        if !installed.natives_directory.is_dir() {
            issues.push(ArtifactIssue {
                path: installed.natives_directory.clone(),
                reason: "Extracted native libraries directory is missing".into(),
            });
        }

        Ok(VerificationReport {
            version_id: installed.version_id,
            expected_artifacts: installed.artifacts.len(),
            valid_artifacts,
            issues,
        })
    }

    pub async fn verify_installed(&self, version_id: &str) -> Result<InstalledVersion> {
        let report = self.inspect_installed(version_id).await?;
        if let Some(issue) = report.issues.first() {
            return Err(FlmError::Integrity {
                path: issue.path.clone(),
                reason: issue.reason.clone(),
            });
        }
        self.load_installed(version_id).await
    }
}

fn push_download(
    downloads: &mut Vec<DownloadArtifact>,
    records: &mut Vec<ArtifactRecord>,
    destination: PathBuf,
    url: &str,
    expected_sha1: Option<String>,
    expected_size: Option<u64>,
) {
    if let (Some(sha1), Some(size)) = (expected_sha1.as_ref(), expected_size) {
        records.push(ArtifactRecord { path: destination.clone(), sha1: sha1.clone(), size });
    }
    downloads.push(DownloadArtifact {
        url: url.to_owned(),
        destination,
        expected_sha1,
        expected_size,
    });
}

fn add_library_artifact(
    downloads: &mut Vec<DownloadArtifact>,
    records: &mut Vec<ArtifactRecord>,
    destination: PathBuf,
    artifact: &LibraryArtifact,
) -> Result<()> {
    if let Some(sha1) = &artifact.sha1 {
        validate_sha1(sha1)?;
    }
    push_download(
        downloads,
        records,
        destination,
        &artifact.url,
        artifact.sha1.clone(),
        artifact.size,
    );
    Ok(())
}

fn library_allowed(library: &Library) -> bool {
    let Some(rules) = &library.rules else {
        return true;
    };
    let mut allowed = false;
    for rule in rules {
        let os_matches = rule.os.as_ref().is_none_or(|os| {
            os.name.as_deref().is_none_or(|name| name == "windows")
                && os.arch.as_deref().is_none_or(|arch| {
                    (arch.contains("64") && cfg!(target_pointer_width = "64"))
                        || (arch.contains("86")
                            && !arch.contains("64")
                            && cfg!(target_pointer_width = "32"))
                })
                && os.version.is_none()
        });
        let features_match = rule
            .features
            .as_ref()
            .is_none_or(|features| features.values().all(|required| !required));
        if os_matches && features_match {
            allowed = rule.action == "allow";
        }
    }
    allowed
}

fn native_classifier(library: &Library) -> Option<String> {
    let natives = library.natives.as_ref()?;
    let template = natives.get("windows").or_else(|| natives.get("windows-x86_64"))?;
    Some(template.replace("${arch}", "64"))
}

fn validate_identifier(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || value == "."
        || value == ".."
        || value
            .chars()
            .any(|character| character.is_control() || matches!(character, '/' | '\\' | ':'))
    {
        return Err(FlmError::InvalidInput(format!("Unsafe Minecraft identifier: {value}")));
    }
    Ok(())
}

fn validate_sha1(value: &str) -> Result<()> {
    if value.len() != 40 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(FlmError::InvalidInput("Invalid SHA-1 digest in Mojang metadata".into()));
    }
    Ok(())
}

fn safe_relative_path(value: &str) -> Result<PathBuf> {
    if value.is_empty() || value.contains('\\') || value.contains(':') {
        return Err(FlmError::InvalidInput(format!("Unsafe relative artifact path: {value}")));
    }
    let mut output = PathBuf::new();
    for component in value.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(FlmError::InvalidInput(format!("Unsafe relative artifact path: {value}")));
        }
        output.push(component);
    }
    if output.is_absolute()
        || output.components().any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(FlmError::InvalidInput(format!("Unsafe relative artifact path: {value}")));
    }
    Ok(output)
}

fn extract_native_archives(archives: &[PathBuf], destination: &Path) -> Result<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| FlmError::InvalidInput("Natives destination has no parent".into()))?;
    std_fs::create_dir_all(parent).map_err(|error| FlmError::io(parent, error))?;
    let staging = parent.join(format!(".natives.{}.tmp", Uuid::new_v4()));
    std_fs::create_dir(&staging).map_err(|error| FlmError::io(&staging, error))?;

    let extraction = (|| {
        let mut total_size = 0_u64;
        for archive_path in archives {
            let archive_file =
                File::open(archive_path).map_err(|error| FlmError::io(archive_path, error))?;
            let mut archive = ZipArchive::new(archive_file)
                .map_err(|error| FlmError::Archive(error.to_string()))?;

            if archive.len() > 50_000 {
                return Err(FlmError::Archive(format!(
                    "Native archive {} contains too many entries",
                    archive_path.display()
                )));
            }

            for index in 0..archive.len() {
                let mut entry = archive
                    .by_index(index)
                    .map_err(|error| FlmError::Archive(error.to_string()))?;
                if entry.is_dir() {
                    continue;
                }

                let entry_name = entry
                    .name()
                    .map_err(|error| FlmError::Archive(error.to_string()))?
                    .into_owned();
                let relative = Path::new(&entry_name);
                if relative.is_absolute()
                    || relative
                        .components()
                        .any(|component| !matches!(component, Component::Normal(_)))
                {
                    return Err(FlmError::Archive(format!(
                        "Native archive contains an unsafe path: {entry_name}"
                    )));
                }

                if relative.components().next().is_some_and(|component| {
                    component.as_os_str().to_string_lossy().eq_ignore_ascii_case("META-INF")
                }) {
                    continue;
                }

                if entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
                    continue;
                }

                let entry_size = entry.size();
                if entry_size > MAX_NATIVE_ENTRY_SIZE
                    || total_size.saturating_add(entry_size) > MAX_NATIVE_TOTAL_SIZE
                {
                    return Err(FlmError::Archive(
                        "Native archive exceeded extraction size limits".into(),
                    ));
                }
                total_size += entry_size;

                let output = staging.join(relative);
                if let Some(directory) = output.parent() {
                    std_fs::create_dir_all(directory)
                        .map_err(|error| FlmError::io(directory, error))?;
                }
                let mut file =
                    File::create(&output).map_err(|error| FlmError::io(&output, error))?;
                let copied = io::copy(&mut entry, &mut file)
                    .map_err(|error| FlmError::io(&output, error))?;
                if copied != entry_size {
                    return Err(FlmError::Archive(format!(
                        "Native archive entry {entry_name} was truncated"
                    )));
                }
            }
        }
        Ok(())
    })();

    if extraction.is_err() {
        let _ = std_fs::remove_dir_all(&staging);
        return extraction;
    }

    if destination.exists() {
        std_fs::remove_dir_all(destination).map_err(|error| FlmError::io(destination, error))?;
    }
    std_fs::rename(&staging, destination).map_err(|error| {
        let _ = std_fs::remove_dir_all(&staging);
        FlmError::io(destination, error)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_ids_and_sha1_values_are_validated() {
        assert!(validate_identifier("1.21.4").is_ok());
        assert!(validate_identifier("../evil").is_err());
        assert!(validate_identifier("a/b").is_err());
        assert!(validate_sha1("a9993e364706816aba3e25717850c26c9cd0d89d").is_ok());
        assert!(validate_sha1("not-a-hash").is_err());
    }

    #[test]
    fn maven_paths_reject_traversal_and_absolute_names() {
        assert!(safe_relative_path("com/mojang/client/1.0/client-1.0.jar").is_ok());
        assert!(safe_relative_path("../../outside.jar").is_err());
        assert!(safe_relative_path("C:/outside.jar").is_err());
        assert!(safe_relative_path("com\\mojang\\evil.jar").is_err());
    }

    #[test]
    fn native_classifier_substitutes_windows_architecture() {
        let library: Library = serde_json::from_str(
            r#"{
                "name": "org.example:native:1.0",
                "natives": {"windows": "natives-windows-${arch}"}
            }"#,
        )
        .expect("native fixture");
        assert_eq!(native_classifier(&library).as_deref(), Some("natives-windows-64"));
    }
}
