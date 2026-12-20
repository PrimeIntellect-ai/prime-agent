//! The subscription OAuth flows: Codex, Anthropic, GitHub Copilot, and
//! xAI. Transport-agnostic: the Codex flow issues its token requests
//! through [`CodexHttp`], the other three through [`ProviderHttp`];
//! tests script the endpoints.

mod anthropic;
mod anthropic_callback;
mod callback;
mod github_copilot;
mod openai_codex;
mod pkce;
mod provider_http;
mod types;
mod xai;

pub use anthropic::{
    login_anthropic, refresh_anthropic_token, AnthropicCredentials,
    LOGIN_CANCELLED as ANTHROPIC_LOGIN_CANCELLED,
};
pub use callback::CodexCallbackServer;
pub use github_copilot::{
    get_github_copilot_base_url, login_github_copilot, refresh_github_copilot_token,
    CopilotCredentials, LOGIN_CANCELLED as COPILOT_LOGIN_CANCELLED,
};
pub use openai_codex::{
    login_openai_codex, refresh_openai_codex_token, CodexLoginUi, OAuthCredentials,
    DEFAULT_ORIGINATOR, LOGIN_CANCELLED,
};
pub use provider_http::{
    ProviderHttp, ProviderHttpMethod, ProviderHttpRequest, ProviderHttpResponse,
    ReqwestProviderHttp,
};
pub use types::{OAuthLoginUi, OAuthPrompt};
pub use xai::{
    login_xai, refresh_xai_token, XaiCredentials, LOGIN_CANCELLED as XAI_LOGIN_CANCELLED,
};

use std::future::Future;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexHttpResponse {
    pub status: u16,
    pub body: String,
}

impl CodexHttpResponse {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// The HTTP transport for the Codex flow's token requests: one form-encoded POST per call.
/// Dyn-dispatch on purpose: the product plugs in a reqwest client, tests script the responses.
pub trait CodexHttp: Send + Sync {
    /// One POST of a form-encoded body; the error string is the
    /// transport's failure.
    fn post_form<'a>(
        &'a self,
        url: &'a str,
        body: &'a str,
        timeout_ms: u64,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<CodexHttpResponse, String>> + Send + 'a>>;
}

/// The production transport: one reqwest client per request.
pub struct ReqwestCodexHttp;

impl Default for ReqwestCodexHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestCodexHttp {
    #[must_use]
    pub fn new() -> Self {
        ReqwestCodexHttp
    }
}

impl CodexHttp for ReqwestCodexHttp {
    fn post_form<'a>(
        &'a self,
        url: &'a str,
        body: &'a str,
        timeout_ms: u64,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<CodexHttpResponse, String>> + Send + 'a>>
    {
        Box::pin(async move {
            let client = crate::utils_inner::tls::http_client_builder()
                .timeout(Duration::from_millis(timeout_ms))
                .build()
                .map_err(|error| error.to_string())?;
            let response = client
                .post(url)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(body.to_string())
                .send()
                .await
                .map_err(|error| {
                    if error.is_timeout() {
                        "the token request timed out".to_string()
                    } else {
                        error.to_string()
                    }
                })?;
            let status = response.status().as_u16();
            let body = response.text().await.map_err(|error| error.to_string())?;
            Ok(CodexHttpResponse { status, body })
        })
    }
}

/// One decoded query parameter (`+` as space, percent-decoded).
#[must_use]
pub fn query_param(query: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// Read one callback request head, accumulating until the closing blank line
/// (a request split across reads stays complete), bounded at 8 KiB.
pub async fn read_request_head(stream: &mut tokio::net::TcpStream) -> Option<String> {
    use tokio::io::AsyncReadExt as _;
    let mut head = Vec::with_capacity(1024);
    let mut buffer = [0u8; 8192];
    loop {
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            return Some(String::from_utf8_lossy(&head).to_string());
        }
        if head.len() >= buffer.len() {
            // An oversized head: parse what arrived; the route checks
            // reject it.
            return Some(String::from_utf8_lossy(&head).to_string());
        }
        let read = stream.read(&mut buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        head.extend_from_slice(&buffer[..read]);
    }
}

#[cfg(test)]
mod tests {
    use super::query_param;

    #[test]
    fn query_and_percent_decoding() {
        let decoded = |query| query_param(query, "code");
        assert_eq!(decoded("code=a%20b"), Some("a b".to_string()));
        assert_eq!(decoded("code=a+b&state=2"), Some("a b".to_string()));
        assert_eq!(decoded("code=bad%2"), Some("bad%2".to_string()));
        // A `%` followed by a multi-byte character stays literal.
        assert_eq!(decoded("code=%9\u{e9}"), Some("%9\u{e9}".to_string()));
        // A bare key keeps an empty value, like TS `URLSearchParams`.
        assert_eq!(decoded("code&state=2"), Some(String::new()));
        assert_eq!(decoded("state=2"), None);
    }
}
