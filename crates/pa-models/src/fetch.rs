use std::sync::OnceLock;
use std::time::Duration;

use thiserror::Error;

pub const MODEL_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/PrimeIntellect-ai/prime-agent-catalog/main/models/catalog.v1.json";

pub const MCP_SERVICE_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/PrimeIntellect-ai/prime-agent-catalog/main/plugins/catalog.v2.json";

pub const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("Catalog request failed with status {status}")]
    Status { status: u16 },
    #[error("{message}")]
    Transport { message: String },
}

impl FetchError {
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            FetchError::Status { status } => Some(*status),
            FetchError::Transport { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum FetchOutcome {
    Fresh { body: Vec<u8>, etag: Option<String> },
    NotModified,
}

#[derive(Debug)]
pub struct CatalogFetcher {
    client: OnceLock<reqwest::Client>,
    timeout: Duration,
    max_bytes: usize,
}

impl Default for CatalogFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl CatalogFetcher {
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(FETCH_TIMEOUT, MAX_RESPONSE_BYTES)
    }

    #[must_use]
    pub fn with_limits(timeout: Duration, max_bytes: usize) -> Self {
        Self {
            client: OnceLock::new(),
            timeout,
            max_bytes,
        }
    }

    fn client(&self) -> &reqwest::Client {
        self.client.get_or_init(|| {
            pa_ai::utils::tls::http_client_builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("catalog reqwest client")
        })
    }

    /// GET `url` with catalog headers and the optional cached `ETag`.
    ///
    /// # Panics
    ///
    /// Panics on the first request if the reqwest client fails to build.
    ///
    /// # Errors
    ///
    /// Returns `FetchError::Transport` on request failure, refused redirects
    /// (any 3xx besides 304), or a body over the byte cap; `FetchError::Status`
    /// on any other non-2xx status (304 returns `Ok(FetchOutcome::NotModified)`).
    pub async fn fetch(&self, url: &str, etag: Option<&str>) -> Result<FetchOutcome, FetchError> {
        self.fetch_with(url, etag, &[]).await
    }

    /// [`CatalogFetcher::fetch`] plus extra request headers (credentials for
    /// the credentialed Prime Inference fetch).
    ///
    /// # Panics
    ///
    /// Panics on the first request if the reqwest client fails to build.
    ///
    /// # Errors
    ///
    /// Returns `FetchError::Transport` on request failure, refused redirects
    /// (any 3xx besides 304), or a body over the byte cap; `FetchError::Status`
    /// on any other non-2xx status (304 returns `Ok(FetchOutcome::NotModified)`).
    pub async fn fetch_with(
        &self,
        url: &str,
        etag: Option<&str>,
        extra_headers: &[(String, String)],
    ) -> Result<FetchOutcome, FetchError> {
        let mut request = self
            .client()
            .get(url)
            .timeout(self.timeout)
            .header("accept", "application/json")
            .header("cache-control", "no-cache");
        for (name, value) in extra_headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(etag) = etag {
            request = request.header("if-none-match", etag);
        }
        let response = request
            .send()
            .await
            .map_err(|error| FetchError::Transport {
                message: format!("Catalog request failed: {error}"),
            })?;
        let status = response.status().as_u16();
        if status == 304 {
            return Ok(FetchOutcome::NotModified);
        }
        if (300..400).contains(&status) {
            // Redirects are refused: a moved catalog must be a client
            return Err(FetchError::Transport {
                message: "Catalog request refused a redirect".into(),
            });
        }
        if !(200..300).contains(&status) {
            return Err(FetchError::Status { status });
        }
        if let Some(length) = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
        {
            if length > self.max_bytes {
                return Err(FetchError::Transport {
                    message: "Catalog is too large".into(),
                });
            }
        }
        let mut body = Vec::new();
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| FetchError::Transport {
                message: format!("Catalog request failed: {error}"),
            })?
        {
            body.extend_from_slice(&chunk);
            if body.len() > self.max_bytes {
                return Err(FetchError::Transport {
                    message: "Catalog is too large".into(),
                });
            }
        }
        Ok(FetchOutcome::Fresh {
            body,
            etag: response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_bounds_match_the_contract() {
        let fetcher = CatalogFetcher::new();
        assert_eq!(fetcher.timeout, FETCH_TIMEOUT);
        assert_eq!(fetcher.max_bytes, MAX_RESPONSE_BYTES);
    }
}
