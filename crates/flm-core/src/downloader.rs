use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use futures_util::StreamExt;
use sha1::{Digest, Sha1};
use tokio::{
    fs::{self, OpenOptions},
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{FlmError, Result, network::NetworkClient};

#[derive(Debug, Clone)]
pub struct DownloadArtifact {
    pub url: String,
    pub destination: PathBuf,
    pub expected_sha1: Option<String>,
    pub expected_size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadState {
    Cached,
    Downloaded,
}

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub destination: PathBuf,
    pub received_bytes: u64,
    pub expected_bytes: Option<u64>,
}

#[derive(Clone)]
pub struct DownloadContext {
    pub cancellation: CancellationToken,
    pub progress: Option<mpsc::UnboundedSender<DownloadProgress>>,
}

impl Default for DownloadContext {
    fn default() -> Self {
        Self {
            cancellation: CancellationToken::new(),
            progress: None,
        }
    }
}

#[derive(Clone)]
pub struct Downloader {
    network: NetworkClient,
}

impl Downloader {
    pub fn new(network: NetworkClient) -> Self {
        Self { network }
    }

    pub async fn download(
        &self,
        artifact: &DownloadArtifact,
        context: DownloadContext,
    ) -> Result<DownloadState> {
        validate_https_url(&artifact.url)?;
        if let Some(expected) = &artifact.expected_sha1 {
            if artifact.destination.is_file()
                && verify_sha1(&artifact.destination, expected).await?
                && size_matches(&artifact.destination, artifact.expected_size).await?
            {
                return Ok(DownloadState::Cached);
            }
        }

        let parent = artifact
            .destination
            .parent()
            .ok_or_else(|| FlmError::InvalidInput("Artifact destination has no parent".into()))?;
        fs::create_dir_all(parent)
            .await
            .map_err(|error| FlmError::io(parent, error))?;

        let _permit = self.network.acquire().await?;
        if context.cancellation.is_cancelled() {
            return Err(FlmError::Cancelled);
        }

        let response = self
            .network
            .client()
            .get(&artifact.url)
            .send()
            .await?
            .error_for_status()?;
        let response_size = response.content_length().or(artifact.expected_size);
        let temporary = parent.join(format!(
            ".{}.{}.download",
            artifact
                .destination
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            Uuid::new_v4()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await
            .map_err(|error| FlmError::io(&temporary, error))?;
        let mut hasher = Sha1::new();
        let mut received = 0_u64;
        let mut stream = response.bytes_stream();

        loop {
            let next = tokio::select! {
                _ = context.cancellation.cancelled() => {
                    drop(file);
                    let _ = fs::remove_file(&temporary).await;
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
                    let _ = fs::remove_file(&temporary).await;
                    return Err(FlmError::Http(error));
                }
            };
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|error| FlmError::io(&temporary, error))?;
            received += chunk.len() as u64;
            if let Some(sender) = &context.progress {
                let _ = sender.send(DownloadProgress {
                    destination: artifact.destination.clone(),
                    received_bytes: received,
                    expected_bytes: response_size,
                });
            }
        }

        file.sync_all()
            .await
            .map_err(|error| FlmError::io(&temporary, error))?;
        drop(file);

        if let Some(expected) = artifact.expected_size {
            if received != expected {
                let _ = fs::remove_file(&temporary).await;
                return Err(FlmError::Integrity {
                    path: artifact.destination.clone(),
                    reason: format!("Size mismatch: expected {expected}, received {received}"),
                });
            }
        }

        let actual_sha1 = hex::encode(hasher.finalize());
        if let Some(expected) = &artifact.expected_sha1 {
            if !actual_sha1.eq_ignore_ascii_case(expected) {
                let _ = fs::remove_file(&temporary).await;
                return Err(FlmError::Integrity {
                    path: artifact.destination.clone(),
                    reason: format!("SHA-1 mismatch: expected {expected}, got {actual_sha1}"),
                });
            }
        }

        if artifact.destination.exists() {
            fs::remove_file(&artifact.destination)
                .await
                .map_err(|error| FlmError::io(&artifact.destination, error))?;
        }
        if let Err(error) = fs::rename(&temporary, &artifact.destination).await {
            let _ = fs::remove_file(&temporary).await;
            return Err(FlmError::io(&artifact.destination, error));
        }
        Ok(DownloadState::Downloaded)
    }
}

pub async fn verify_sha1(path: &Path, expected: &str) -> Result<bool> {
    let mut file = fs::File::open(path)
        .await
        .map_err(|error| FlmError::io(path, error))?;
    let mut hasher = Sha1::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| FlmError::io(path, error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()).eq_ignore_ascii_case(expected))
}

async fn size_matches(path: &Path, expected: Option<u64>) -> Result<bool> {
    let Some(expected) = expected else {
        return Ok(true);
    };
    let metadata = fs::metadata(path)
        .await
        .map_err(|error| FlmError::io(path, error))?;
    Ok(metadata.len() == expected)
}

fn validate_https_url(value: &str) -> Result<()> {
    let url = reqwest::Url::parse(value)
        .map_err(|error| FlmError::InvalidInput(format!("Invalid download URL: {error}")))?;
    if url.scheme() != "https" {
        return Err(FlmError::InvalidInput(
            "Downloads require HTTPS outside local test fixtures".into(),
        ));
    }
    if url.host_str().is_none() {
        return Err(FlmError::InvalidInput("Download URL has no host".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verifies_sha1_incrementally() {
        let temp = tempfile::NamedTempFile::new().expect("temporary file");
        std::fs::write(temp.path(), b"abc").expect("write fixture");
        assert!(
            verify_sha1(temp.path(), "a9993e364706816aba3e25717850c26c9cd0d89d")
                .await
                .expect("hash")
        );
        assert!(!verify_sha1(temp.path(), "0000000000000000000000000000000000000000")
            .await
            .expect("hash"));
    }

    #[test]
    fn rejects_plain_http_downloads() {
        assert!(validate_https_url("http://example.com/file.jar").is_err());
        assert!(validate_https_url("https://example.com/file.jar").is_ok());
    }
}
