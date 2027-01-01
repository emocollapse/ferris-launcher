use std::sync::Arc;
use std::time::Duration;

use reqwest::{Client, Proxy, StatusCode};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{FlmError, Result, config::ProxySettings};

const USER_AGENT: &str = "FerrisLauncher/0.1.0 (Windows; x86_64)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointStatus {
    pub name: &'static str,
    pub reachable: bool,
    pub status_code: Option<u16>,
    pub detail: String,
}

#[derive(Clone)]
pub struct NetworkClient {
    client: Client,
    semaphore: Arc<Semaphore>,
}

impl NetworkClient {
    pub fn new(proxy: ProxySettings, max_parallel: usize) -> Result<Self> {
        if !(1..=64).contains(&max_parallel) {
            return Err(FlmError::InvalidInput(
                "Network concurrency must be between 1 and 64".into(),
            ));
        }

        let mut builder = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(45))
            .pool_idle_timeout(Duration::from_secs(90))
            .https_only(true);

        match proxy {
            ProxySettings::Direct => {
                builder = builder.no_proxy();
            }
            ProxySettings::System => {}
            ProxySettings::Manual { url } => {
                let parsed = reqwest::Url::parse(&url).map_err(|error| {
                    FlmError::InvalidInput(format!("Invalid proxy URL: {error}"))
                })?;
                if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") {
                    return Err(FlmError::InvalidInput(
                        "Proxy scheme must be http, https, socks5 or socks5h".into(),
                    ));
                }
                builder = builder.proxy(Proxy::all(parsed.as_str())?);
            }
        }

        let client = builder.build()?;
        Ok(Self { client, semaphore: Arc::new(Semaphore::new(max_parallel)) })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit> {
        self.semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FlmError::Process("Network semaphore was closed".into()))
    }

    pub async fn test_connection(&self) -> Vec<EndpointStatus> {
        let endpoints = [
            (
                "Mojang version catalog",
                "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json",
            ),
            ("Modrinth API", "https://api.modrinth.com/v2/"),
        ];

        let checks = endpoints.into_iter().map(|(name, url)| {
            let client = self.client.clone();
            async move {
                match client.get(url).send().await {
                    Ok(response) => {
                        let status = response.status();
                        EndpointStatus {
                            name,
                            reachable: status.is_success() || status == StatusCode::NOT_FOUND,
                            status_code: Some(status.as_u16()),
                            detail: if status.is_success() {
                                "Connection established".into()
                            } else {
                                format!("HTTP {}", status.as_u16())
                            },
                        }
                    }
                    Err(error) => EndpointStatus {
                        name,
                        reachable: false,
                        status_code: None,
                        detail: error.to_string(),
                    },
                }
            }
        });

        futures_util::future::join_all(checks).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_proxy_requires_supported_scheme() {
        let result =
            NetworkClient::new(ProxySettings::Manual { url: "ftp://127.0.0.1:8080".into() }, 10);
        assert!(result.is_err());
    }

    #[test]
    fn direct_client_can_be_constructed() {
        assert!(NetworkClient::new(ProxySettings::Direct, 10).is_ok());
    }
}
