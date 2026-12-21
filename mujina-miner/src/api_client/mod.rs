//! API client library.
//!
//! Provides a Rust client for the miner's HTTP API, shared by the CLI
//! and TUI binaries.

pub mod types;

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{Client as HttpClient, redirect::Policy};

use types::MinerTelemetry;

/// Default API base URL.
///
/// Port 7785 = ASCII 'M' (77) + 'U' (85).
const DEFAULT_BASE_URL: &str = "http://127.0.0.1:7785";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

fn build_http_client() -> HttpClient {
    // Explicit timeouts and disabled redirects prevent hanging or following
    // unexpected redirect targets when talking to a local or LAN miner API.
    HttpClient::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(Policy::none())
        .build()
        .expect("static reqwest client configuration is valid")
}

fn validate_endpoint_path(path: &str) -> Result<&str> {
    let trimmed = path.trim_start_matches('/');
    if trimmed.contains("..")
        || trimmed.contains('\\')
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        bail!("invalid API path");
    }
    Ok(trimmed)
}

/// HTTP client for the miner API.
pub struct Client {
    http: HttpClient,
    base_url: String,
}

impl Client {
    /// Create a client connecting to the default local address.
    pub fn new() -> Self {
        Self {
            http: build_http_client(),
            base_url: DEFAULT_BASE_URL.to_string(),
        }
    }

    /// Create a client connecting to a specific base URL.
    pub fn with_base_url(base_url: String) -> Self {
        Self {
            http: build_http_client(),
            base_url: base_url.trim_end_matches('/').to_owned(),
        }
    }

    fn endpoint_url(&self, path: &str) -> Result<String> {
        if !(self.base_url.starts_with("http://") || self.base_url.starts_with("https://")) {
            bail!("API base URL must use http:// or https://");
        }
        let clean = validate_endpoint_path(path)?;
        Ok(self.url(clean))
    }

    /// Fetch the current miner state snapshot.
    pub async fn get_miner(&self) -> Result<MinerTelemetry> {
        self.get_json("miner").await
    }

    /// GET a v0 API endpoint and deserialize the JSON response.
    pub async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = self.endpoint_url(path)?;
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .context("failed to connect to miner API")?;
        let status = response.status();
        if !status.is_success() {
            bail!("API request failed: {}", status);
        }
        response
            .json()
            .await
            .context("failed to parse API response")
    }

    /// GET a v0 API endpoint and return the raw response body.
    pub async fn get_raw(&self, path: &str) -> Result<String> {
        let url = self.endpoint_url(path)?;
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .context("failed to connect to miner API")?;
        let status = response.status();
        if !status.is_success() {
            bail!("API request failed: {}", status);
        }
        response.text().await.context("failed to read API response")
    }

    /// Build the URL of a v0 API endpoint.
    fn url(&self, path: &str) -> String {
        format!("{}/api/v0/{}", self.base_url, path)
    }
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::Client;

    #[test]
    fn base_url_accepts_a_trailing_slash() {
        for suffix in ["", "/"] {
            let client = Client::with_base_url(format!("http://127.0.0.1:7785/mujina{suffix}"));
            assert_eq!(
                client.url("miner"),
                "http://127.0.0.1:7785/mujina/api/v0/miner"
            );
        }
    }
}
