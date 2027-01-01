use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha1::Digest;
use tokio::fs;

use crate::{FlmError, Result, network::NetworkClient};

pub const VERSION_MANIFEST_URL: &str =
    "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionManifest {
    pub latest: LatestVersions,
    pub versions: Vec<VersionSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatestVersions {
    pub release: String,
    pub snapshot: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionSummary {
    pub id: String,
    #[serde(rename = "type")]
    pub version_type: String,
    pub url: String,
    pub time: String,
    pub release_time: String,
    pub sha1: Option<String>,
    pub compliance_level: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionDetails {
    pub id: String,
    pub main_class: String,
    pub java_version: Option<JavaVersion>,
    pub asset_index: Option<AssetIndex>,
    pub downloads: VersionDownloads,
    pub libraries: Vec<Library>,
    pub arguments: Option<VersionArguments>,
    pub minecraft_arguments: Option<String>,
    pub logging: Option<LoggingConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingConfig {
    pub client: Option<LoggingClient>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingClient {
    pub argument: String,
    pub file: LoggingFile,
    #[serde(rename = "type")]
    pub log_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingFile {
    pub id: String,
    pub sha1: String,
    pub size: u64,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JavaVersion {
    pub component: String,
    pub major_version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetIndex {
    pub id: String,
    pub url: String,
    pub sha1: String,
    pub size: u64,
    pub total_size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionDownloads {
    pub client: Option<DownloadInfo>,
    pub server: Option<DownloadInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadInfo {
    pub sha1: String,
    pub size: u64,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Library {
    pub name: String,
    pub downloads: Option<LibraryDownloads>,
    pub rules: Option<Vec<LibraryRule>>,
    pub natives: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryDownloads {
    pub artifact: Option<LibraryArtifact>,
    pub classifiers: Option<std::collections::HashMap<String, LibraryArtifact>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryArtifact {
    pub path: String,
    pub sha1: Option<String>,
    pub size: Option<u64>,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryRule {
    pub action: String,
    pub os: Option<LibraryRuleOs>,
    pub features: Option<std::collections::HashMap<String, bool>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryRuleOs {
    pub name: Option<String>,
    pub version: Option<String>,
    pub arch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionArguments {
    pub game: Vec<serde_json::Value>,
    pub jvm: Option<Vec<serde_json::Value>>,
}

#[derive(Clone)]
pub struct MojangCatalog {
    network: NetworkClient,
    cache_dir: PathBuf,
}

impl MojangCatalog {
    pub fn new(network: NetworkClient, cache_dir: PathBuf) -> Self {
        Self { network, cache_dir }
    }

    pub async fn manifest(&self, allow_network: bool) -> Result<VersionManifest> {
        fs::create_dir_all(&self.cache_dir)
            .await
            .map_err(|error| FlmError::io(&self.cache_dir, error))?;

        let cache_path = self.cache_dir.join("version_manifest_v2.json");
        let etag_path = self.cache_dir.join("version_manifest_v2.etag");
        let cached = match fs::read(&cache_path).await {
            Ok(bytes) => Some(serde_json::from_slice::<VersionManifest>(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(FlmError::io(&cache_path, error)),
        };

        if !allow_network {
            return cached.ok_or_else(|| {
                FlmError::InvalidInput(
                    "No cached Mojang version catalog is available offline".into(),
                )
            });
        }

        let _permit = self.network.acquire().await?;
        let mut request = self.network.client().get(VERSION_MANIFEST_URL);
        if let Ok(etag) = fs::read_to_string(&etag_path).await
            && !etag.trim().is_empty()
        {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag.trim());
        }

        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                if let Some(manifest) = cached {
                    tracing::warn!(error = %error, "Mojang catalog refresh failed; using last-good cache");
                    return Ok(manifest);
                }
                return Err(FlmError::Http(error));
            }
        };

        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            return cached.ok_or_else(|| {
                FlmError::InvalidInput("Mojang returned 304 but no local catalog exists".into())
            });
        }

        let response = response.error_for_status()?;
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = response.bytes().await?;
        let manifest: VersionManifest = serde_json::from_slice(&bytes)?;
        atomic_cache_write(&cache_path, &bytes).await?;
        if let Some(etag) = etag {
            atomic_cache_write(&etag_path, etag.as_bytes()).await?;
        }
        Ok(manifest)
    }

    pub async fn version_details(
        &self,
        summary: &VersionSummary,
        allow_network: bool,
    ) -> Result<VersionDetails> {
        let version_dir = self.cache_dir.join("versions");
        fs::create_dir_all(&version_dir)
            .await
            .map_err(|error| FlmError::io(&version_dir, error))?;
        let cache_path = version_dir.join(format!("{}.json", safe_cache_id(&summary.id)?));

        match fs::read(&cache_path).await {
            Ok(bytes) if !allow_network => return Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(FlmError::io(&cache_path, error)),
            _ => {}
        }

        if !allow_network {
            return Err(FlmError::InvalidInput(format!(
                "Version metadata for {} is not cached",
                summary.id
            )));
        }

        let _permit = self.network.acquire().await?;
        let response = self.network.client().get(&summary.url).send().await?.error_for_status()?;
        let bytes = response.bytes().await?;
        if let Some(expected) = &summary.sha1 {
            let actual = hex::encode(sha1::Sha1::digest(&bytes));
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(FlmError::Integrity {
                    path: cache_path,
                    reason: format!(
                        "Mojang metadata SHA-1 mismatch: expected {expected}, got {actual}"
                    ),
                });
            }
        }
        let details: VersionDetails = serde_json::from_slice(&bytes)?;
        atomic_cache_write(&cache_path, &bytes).await?;
        Ok(details)
    }
}

fn safe_cache_id(value: &str) -> Result<&str> {
    if value.is_empty()
        || value.len() > 64
        || value.chars().any(|c| c.is_control() || c == '/' || c == '\\')
    {
        return Err(FlmError::InvalidInput("Unsafe Minecraft version ID".into()));
    }
    Ok(value)
}

async fn atomic_cache_write(path: &Path, bytes: &[u8]) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    use uuid::Uuid;

    let parent =
        path.parent().ok_or_else(|| FlmError::InvalidInput("Cache path has no parent".into()))?;
    fs::create_dir_all(parent).await.map_err(|error| FlmError::io(parent, error))?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        Uuid::new_v4()
    ));
    let mut file =
        fs::File::create(&temporary).await.map_err(|error| FlmError::io(&temporary, error))?;
    file.write_all(bytes).await.map_err(|error| FlmError::io(&temporary, error))?;
    file.sync_all().await.map_err(|error| FlmError::io(&temporary, error))?;
    drop(file);
    replace_cache_file(&temporary, path)
}

fn replace_cache_file(source: &Path, destination: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };

        let source_wide = source.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
        let destination_wide =
            destination.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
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
    {
        std::fs::rename(source, destination).map_err(|error| FlmError::io(destination, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_historical_manifest_entries_without_normalizing_ids() {
        let json = r#"{
            "latest": {"release": "1.21.4", "snapshot": "24w14a"},
            "versions": [{
                "id": "1.7.10",
                "type": "release",
                "url": "https://example.invalid/version.json",
                "time": "2014-06-26T00:00:00+00:00",
                "releaseTime": "2014-06-26T00:00:00+00:00",
                "sha1": "0000000000000000000000000000000000000000",
                "complianceLevel": 0
            }]
        }"#;
        let manifest: VersionManifest = serde_json::from_str(json).expect("manifest fixture");
        assert_eq!(manifest.versions[0].id, "1.7.10");
        assert_eq!(manifest.latest.release, "1.21.4");
    }
}
