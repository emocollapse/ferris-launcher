use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum FlmError {
    #[error("I/O failure at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("JSON document is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("TOML document is invalid: {0}")]
    TomlDecode(#[from] toml::de::Error),
    #[error("TOML serialization failed: {0}")]
    TomlEncode(#[from] toml::ser::Error),
    #[error("Operation cancelled")]
    Cancelled,
    #[error("Unsupported configuration schema {found}; this build supports up to {supported}")]
    UnsupportedSchema { found: u32, supported: u32 },
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    #[error("Integrity check failed for {path}: {reason}")]
    Integrity { path: PathBuf, reason: String },
    #[error("No compatible Java runtime was found")]
    JavaNotFound,
    #[error("Process operation failed: {0}")]
    Process(String),
    #[error("Archive operation failed: {0}")]
    Archive(String),
}

impl FlmError {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }
}

pub type Result<T> = std::result::Result<T, FlmError>;
