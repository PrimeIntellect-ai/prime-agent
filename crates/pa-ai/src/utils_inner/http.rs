use std::sync::OnceLock;

use tokio_util::sync::CancellationToken;

use crate::utils::stream_failure::{
    ConnectionErrorKind, ConnectionErrorProfile, ProviderConnectionError, ProviderError,
    ProviderHttpError,
};

static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static H2_ALPN_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// The HTTP/1.1 client every provider shares, pinned with `http1_only()` so that enabling the
/// reqwest `http2` feature (bedrock) cannot change the transport of any other provider.
/// Caller-owned transports outside the providers (pa-core's decision path) ride it too, reusing
/// one pool and one TLS handshake instead of paying a `ClientBuilder::build`'s trust-store reload
/// per call.
///
/// # Panics
///
/// Never: the builder sets only transport/pool options, and its certificate
/// roots were already filtered on load.
pub fn client() -> &'static reqwest::Client {
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .tls_backend_preconfigured(crate::utils_inner::tls::tls_config(&[b"http/1.1"]))
            .http1_only()
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .build()
            .expect("reqwest client")
    })
}

fn h2_alpn_client() -> &'static reqwest::Client {
    H2_ALPN_CLIENT.get_or_init(|| {
        crate::utils_inner::tls::http_client_builder()
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .build()
            .expect("reqwest h2 client")
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Http1,
    H2Alpn,
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: std::collections::HashMap<String, String>,
    body: reqwest::Response,
    signal: Option<CancellationToken>,
    utf8_tail: Vec<u8>,
    pub(crate) connection: ConnectionErrorProfile,
}

impl HttpResponse {
    pub async fn next_text(&mut self) -> Result<Option<String>, ProviderError> {
        loop {
            if self
                .signal
                .as_ref()
                .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
            {
                return Err(ProviderError::Aborted);
            }
            let signal = self.signal.clone();
            let chunk = match signal {
                Some(signal) => {
                    let next = self.body.chunk();
                    tokio::select! {
                        () = signal.cancelled() => return Err(ProviderError::Aborted),
                        result = next => result,
                    }
                }
                None => self.body.chunk().await,
            };
            let text = match chunk {
                Ok(Some(bytes)) => {
                    self.utf8_tail.extend_from_slice(&bytes);
                    match std::str::from_utf8(&self.utf8_tail) {
                        Ok(text) => {
                            let text = text.to_string();
                            self.utf8_tail.clear();
                            text
                        }
                        Err(error) if error.error_len().is_none() => {
                            let valid_up_to = error.valid_up_to();
                            let text =
                                String::from_utf8_lossy(&self.utf8_tail[..valid_up_to]).to_string();
                            self.utf8_tail.drain(..valid_up_to);
                            text
                        }
                        Err(_) => {
                            let text = String::from_utf8_lossy(&self.utf8_tail).to_string();
                            self.utf8_tail.clear();
                            text
                        }
                    }
                }
                Ok(None) if self.utf8_tail.is_empty() => return Ok(None),
                Ok(None) => {
                    let text = String::from_utf8_lossy(&self.utf8_tail).to_string();
                    self.utf8_tail.clear();
                    text
                }
                Err(error) => return Err(self.body_error(&error)),
            };
            if !text.is_empty() {
                return Ok(Some(text));
            }
        }
    }

    pub async fn next_bytes(&mut self) -> Result<Option<Vec<u8>>, ProviderError> {
        if self
            .signal
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Err(ProviderError::Aborted);
        }
        let signal = self.signal.clone();
        let chunk = match signal {
            Some(signal) => {
                let next = self.body.chunk();
                tokio::select! {
                    () = signal.cancelled() => return Err(ProviderError::Aborted),
                    result = next => result,
                }
            }
            None => self.body.chunk().await,
        };
        match chunk {
            Ok(Some(bytes)) => Ok(Some(bytes.to_vec())),
            Ok(None) => Ok(None),
            Err(error) => Err(self.body_error(&error)),
        }
    }

    fn body_error(&self, error: &reqwest::Error) -> ProviderError {
        if let ConnectionErrorProfile::AwsHttp2 { .. } = self.connection {
            let failure = crate::utils_inner::h2_classify::classify_reqwest_error(error);
            return ProviderError::Connection(ProviderConnectionError {
                kind: ConnectionErrorKind::H2MidStream(failure),
                profile: self.connection.clone(),
                cause: error.to_string(),
            });
        }
        ProviderError::Http(ProviderHttpError {
            message: format!("Failed to read provider response body: {error}"),
            status: Some(self.status),
            body: None,
            headers: self.headers.clone(),
            request_id: None,
            sdk_name: None,
            retry_after_ms: None,
            provider_error_type: None,
        })
    }

    pub async fn read_all_text(&mut self) -> Result<String, ProviderError> {
        let mut out = String::new();
        while let Some(chunk) = self.next_text().await? {
            out.push_str(&chunk);
        }
        Ok(out)
    }
}

pub struct RequestOptions {
    pub method: reqwest::Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub signal: Option<CancellationToken>,
    pub timeout_ms: Option<u64>,
    pub connection: ConnectionErrorProfile,
    pub transport: Transport,
}

impl RequestOptions {
    pub fn new(method: reqwest::Method, url: String) -> Self {
        Self {
            method,
            url,
            headers: Vec::new(),
            body: None,
            signal: None,
            timeout_ms: None,
            connection: ConnectionErrorProfile::Sdk,
            transport: Transport::Http1,
        }
    }
}

pub async fn send(request: RequestOptions) -> Result<HttpResponse, ProviderError> {
    let signal = request.signal.clone();
    if signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }

    let client = match request.transport {
        Transport::Http1 => client(),
        Transport::H2Alpn => h2_alpn_client(),
    };
    let mut builder = client.request(request.method, &request.url);
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    // A JSON request body carries `content-type: application/json` —
    // strict OpenAI-compatible frontends (self-hosted vLLM) validate the
    // media type and 400 a label-less body. A caller-supplied label
    // (bedrock's signed set, mistral's, a user's `model.headers`/
    // options override) always wins.
    if request.body.is_some()
        && !request
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        builder = builder.header("content-type", "application/json");
    }
    if let Some(body) = &request.body {
        builder = builder.body(body.clone());
    }

    let send_future = builder.send();
    let response = match (&signal, request.timeout_ms) {
        (Some(signal), _) => {
            tokio::select! {
                () = signal.cancelled() => return Err(ProviderError::Aborted),
                result = send_future => result,
            }
        }
        (None, Some(timeout_ms)) => {
            match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), send_future)
                .await
            {
                Ok(result) => result,
                Err(_) => {
                    return Err(ProviderError::Connection(ProviderConnectionError {
                        kind: ConnectionErrorKind::Timeout,
                        profile: request.connection.clone(),
                        cause: format!("request exceeded the {timeout_ms}ms timeout"),
                    }))
                }
            }
        }
        (None, None) => send_future.await,
    };

    // The TS SDKs surface request-send failures as their fixed connection error texts: the
    // openai/anthropic SDK family throws `APIConnectionError` ("Connection error.") /
    // `APIConnectionTimeoutError` ("Request timed out.") for every fetch failure; providers whose
    // SDK appends the raw cause (mistral) or surfaces undici's raw text (codex, bedrock, google:
    // "fetch failed") rewrite it at their catch site.
    let response = response.map_err(|error| {
        let kind = if error.is_timeout() {
            ConnectionErrorKind::Timeout
        } else if error.is_connect() {
            ConnectionErrorKind::Connect
        } else if matches!(request.connection, ConnectionErrorProfile::AwsHttp2 { .. }) {
            // Pre-response http2 failure on the bedrock https transport: the h2 failure detail (no
            // deserialization hint — no response yet).
            ConnectionErrorKind::H2Request(crate::utils_inner::h2_classify::classify_reqwest_error(
                &error,
            ))
        } else {
            // The peer closed or reset after the connection was established but before the response
            // arrived (only distinguishable from refused connects on the AWS handler surfaces).
            ConnectionErrorKind::Reset
        };
        ProviderError::Connection(ProviderConnectionError {
            kind,
            profile: request.connection.clone(),
            cause: error.to_string(),
        })
    })?;

    let status = response.status().as_u16();
    let mut headers = std::collections::HashMap::new();
    for (name, value) in response.headers() {
        if let Ok(value) = value.to_str() {
            headers.insert(name.as_str().to_ascii_lowercase(), value.to_string());
        }
    }

    Ok(HttpResponse {
        status,
        headers,
        body: response,
        signal,
        utf8_tail: Vec::new(),
        connection: request.connection,
    })
}

#[allow(dead_code)]
pub async fn post_json(
    url: &str,
    headers: Vec<(String, String)>,
    body: serde_json::Value,
    signal: Option<CancellationToken>,
) -> Result<(u16, serde_json::Value), ProviderError> {
    let mut response = send(RequestOptions {
        headers,
        body: Some(body.to_string()),
        signal,
        timeout_ms: Some(30_000),
        ..RequestOptions::new(reqwest::Method::POST, url.to_string())
    })
    .await?;
    let status = response.status;
    let text = response.read_all_text().await?;
    let parsed = if text.trim().is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str(&text)
            .map_err(|error| ProviderError::Message(format!("Invalid JSON response: {error}")))?
    };
    Ok((status, parsed))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn serve_split_body(
        first: Vec<u8>,
        second: Vec<u8>,
        hold: tokio::sync::oneshot::Receiver<()>,
    ) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = String::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = socket.read(&mut buffer).await.unwrap();
                if read == 0 {
                    return;
                }
                head.push_str(&String::from_utf8_lossy(&buffer[..read]));
                if head.contains("\r\n\r\n") {
                    break;
                }
            }
            let content_length = first.len() + second.len();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&first).await.unwrap();
            hold.await.unwrap();
            socket.write_all(&second).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn next_text_rejoins_a_multi_byte_character_split_across_body_chunks() {
        for (first, rest, expected) in [
            (&b"hi \xE4"[..], &b"\xBD\xA0!"[..], "hi 你!"),
            (&b"cut \xE4"[..], &b"\xBD"[..], "cut \u{FFFD}"),
        ] {
            let (hold_tx, hold_rx) = tokio::sync::oneshot::channel();
            let addr = serve_split_body(first.to_vec(), rest.to_vec(), hold_rx).await;
            let mut response = send(RequestOptions::new(
                reqwest::Method::GET,
                format!("http://{addr}/"),
            ))
            .await
            .unwrap();
            let mut text = String::new();
            if let Some(chunk) = response.next_text().await.unwrap() {
                text.push_str(&chunk);
                let _ = hold_tx.send(());
            }
            while let Some(chunk) = response.next_text().await.unwrap() {
                text.push_str(&chunk);
            }
            assert_eq!(text, expected);
        }
    }

    #[tokio::test]
    async fn each_transport_offers_its_own_alpn_protocols() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut offered = Vec::new();
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let start = tokio_rustls::LazyConfigAcceptor::new(
                    rustls::server::Acceptor::default(),
                    socket,
                )
                .await
                .unwrap();
                let alpn = start
                    .client_hello()
                    .alpn()
                    .map(|protocols| protocols.map(<[u8]>::to_vec).collect::<Vec<_>>());
                offered.push(alpn);
            }
            offered
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        for transport in [Transport::Http1, Transport::H2Alpn] {
            let mut request = RequestOptions::new(reqwest::Method::GET, url.clone());
            request.transport = transport;
            assert!(
                tokio::time::timeout_at(deadline, send(request))
                    .await
                    .expect("request did not finish before the ALPN test deadline")
                    .is_err(),
                "the server never finishes the handshake"
            );
        }
        assert_eq!(
            tokio::time::timeout_at(deadline, server)
                .await
                .expect("server did not receive both ClientHellos before the ALPN test deadline")
                .unwrap(),
            vec![
                Some(vec![b"http/1.1".to_vec()]),
                Some(vec![b"h2".to_vec(), b"http/1.1".to_vec()]),
            ]
        );
    }
}
