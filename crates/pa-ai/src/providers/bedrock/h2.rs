use std::future::Future;

use bytes::Bytes;
use tokio_util::sync::CancellationToken;

use crate::utils_inner::h2_classify::classify_h2_error;
use crate::utils_inner::stream_failure::{
    ConnectionErrorKind, ConnectionErrorProfile, H2Failure, ProviderConnectionError, ProviderError,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BedrockTransport {
    Http1Handler,
    H2Cleartext,
    H2TlsAlpn,
}

pub(crate) fn select_transport(
    scheme: &str,
    force_http1: bool,
    proxy_configured: bool,
) -> BedrockTransport {
    if force_http1 || proxy_configured {
        return BedrockTransport::Http1Handler;
    }
    if scheme.eq_ignore_ascii_case("https") {
        BedrockTransport::H2TlsAlpn
    } else {
        BedrockTransport::H2Cleartext
    }
}

pub(crate) struct H2RequestOptions {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub signal: Option<CancellationToken>,
    pub timeout_ms: Option<u64>,
    pub connection: ConnectionErrorProfile,
}

pub(crate) struct H2Response {
    pub status: u16,
    pub headers: std::collections::HashMap<String, String>,
    body: h2::RecvStream,
    observer: crate::providers::bedrock::goaway::GoAwayObserver,
    signal: Option<CancellationToken>,
    connection: ConnectionErrorProfile,
}

impl H2Response {
    pub(crate) async fn next_bytes(&mut self) -> Result<Option<Vec<u8>>, ProviderError> {
        if self
            .signal
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Err(ProviderError::Aborted);
        }
        let chunk = match &self.signal {
            Some(signal) => {
                let next = futures::StreamExt::next(&mut self.body);
                tokio::select! {
                    () = signal.cancelled() => return Err(ProviderError::Aborted),
                    chunk = next => chunk,
                }
            }
            None => futures::StreamExt::next(&mut self.body).await,
        };
        match chunk {
            Some(Ok(bytes)) => {
                // h2 flow control: the connection window must be released or long event streams
                // stall once the default window drains.
                let _ = self.body.flow_control().release_capacity(bytes.len());
                Ok(Some(bytes.to_vec()))
            }
            Some(Err(error)) => Err(self.body_error(&error)),
            None => Ok(None),
        }
    }

    pub(crate) async fn read_all_text(&mut self) -> Result<String, ProviderError> {
        let mut out = String::new();
        while let Some(chunk) = self.next_bytes().await? {
            out.push_str(&String::from_utf8_lossy(&chunk));
        }
        Ok(out)
    }

    fn body_error(&self, error: &h2::Error) -> ProviderError {
        // A peer GOAWAY does not fail streams at or below its last-stream-id; the stream only dies
        // when the socket then closes — and a reset can clobber the h2 crate's pending GOAWAY error
        // before it is observed; the wire observer (see `goaway`) keeps the session error.
        let failure = self.observer.classify_mid_body(error);
        ProviderError::Connection(ProviderConnectionError {
            kind: ConnectionErrorKind::H2MidStream(failure),
            profile: self.connection.clone(),
            cause: error.to_string(),
        })
    }
}

async fn select_cancel(
    future: impl Future<Output = Result<H2Response, ProviderError>>,
    signal: Option<CancellationToken>,
) -> Result<H2Response, ProviderError> {
    match signal {
        Some(signal) => {
            tokio::select! {
                () = signal.cancelled() => Err(ProviderError::Aborted),
                result = future => result,
            }
        }
        None => future.await,
    }
}

fn h2_request_error(error: &h2::Error, connection: &ConnectionErrorProfile) -> ProviderError {
    ProviderError::Connection(ProviderConnectionError {
        kind: ConnectionErrorKind::H2Request(classify_h2_error(error)),
        profile: connection.clone(),
        cause: error.to_string(),
    })
}

fn connect_error(error: &std::io::Error, connection: &ConnectionErrorProfile) -> ProviderError {
    let kind = if error.kind() == std::io::ErrorKind::ConnectionRefused {
        ConnectionErrorKind::Connect
    } else {
        ConnectionErrorKind::H2Request(H2Failure::Canceled)
    };
    ProviderError::Connection(ProviderConnectionError {
        kind,
        profile: connection.clone(),
        cause: error.to_string(),
    })
}

fn timeout_error(connection: &ConnectionErrorProfile, timeout_ms: u64) -> ProviderError {
    ProviderError::Connection(ProviderConnectionError {
        kind: ConnectionErrorKind::Timeout,
        profile: connection.clone(),
        cause: format!("request exceeded the {timeout_ms}ms timeout"),
    })
}

// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
pub(crate) async fn send_h2(options: H2RequestOptions) -> Result<H2Response, ProviderError> {
    let H2RequestOptions {
        url,
        headers,
        body,
        signal,
        timeout_ms,
        connection,
    } = options;

    if signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }

    let outer_signal = signal.clone();
    let outer_connection = connection.clone();
    let request_future = async {
        let url = url::Url::parse(&url).map_err(|error| {
            ProviderError::Message(format!("Invalid Bedrock endpoint: {url} ({error})"))
        })?;
        let host = url.host_str().ok_or_else(|| {
            ProviderError::Message(format!("Invalid Bedrock endpoint host: {url}"))
        })?;
        // Bracket IPv6 literals for the connect authority.
        let connect_host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        let port = url.port_or_known_default().unwrap_or(80);
        let authority = format!("{connect_host}:{port}");

        let tcp = tokio::net::TcpStream::connect(&authority)
            .await
            .map_err(|error| connect_error(&error, &connection))?;
        let _ = tcp.set_nodelay(true);
        let (read_half, write_half) = tcp.into_split();
        let (tracked_read, observer) =
            crate::providers::bedrock::goaway::TrackedReadHalf::new(read_half);
        let io = crate::providers::bedrock::goaway::TrackedStream::new(tracked_read, write_half);

        // Handshake sends the h2 connection preface; the peer's answer is validated by the codec
        // when frames are read (an HTTP/1.1 answer fails the first frame decode).
        let (mut send_request, connection_drive) = h2::client::handshake(io)
            .await
            .map_err(|error| h2_request_error(&error, &connection))?;
        tokio::spawn(async move {
            let _ = connection_drive.await;
        });

        futures::future::poll_fn(|cx| send_request.poll_ready(cx))
            .await
            .map_err(|error| h2_request_error(&error, &connection))?;

        let request = http::Request::builder()
            .method(http::Method::POST)
            .uri(url.as_str())
            .body(())
            .map_err(|error| ProviderError::Message(format!("Invalid Bedrock request: {error}")))?;
        let mut request = request;
        for (name, value) in &headers {
            request.headers_mut().insert(
                http::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                    ProviderError::Message(format!("Invalid Bedrock header {name}: {error}"))
                })?,
                http::HeaderValue::from_str(value).map_err(|error| {
                    ProviderError::Message(format!(
                        "Invalid Bedrock header value for {name}: {error}"
                    ))
                })?,
            );
        }

        let (response, mut send_stream) = send_request
            .send_request(request, false)
            .map_err(|error| h2_request_error(&error, &connection))?;
        send_stream
            .send_data(Bytes::from(body), true)
            .map_err(|error| h2_request_error(&error, &connection))?;
        let response = response
            .await
            .map_err(|error| h2_request_error(&error, &connection))?;

        let status = response.status().as_u16();
        let mut response_headers = std::collections::HashMap::new();
        for (name, value) in response.headers() {
            if let Ok(value) = value.to_str() {
                response_headers.insert(name.as_str().to_ascii_lowercase(), value.to_string());
            }
        }

        Ok(H2Response {
            status,
            headers: response_headers,
            body: response.into_body(),
            observer,
            signal,
            connection,
        })
    };

    let response = match timeout_ms {
        Some(timeout_ms) => tokio::time::timeout(
            std::time::Duration::from_millis(timeout_ms),
            select_cancel(request_future, outer_signal),
        )
        .await
        .map_err(|_| timeout_error(&outer_connection, timeout_ms))??,
        None => select_cancel(request_future, outer_signal).await?,
    };
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_selection_matches_ts() {
        assert_eq!(
            select_transport("http", false, false),
            BedrockTransport::H2Cleartext
        );
        assert_eq!(
            select_transport("https", false, false),
            BedrockTransport::H2TlsAlpn
        );
        assert_eq!(
            select_transport("http", true, false),
            BedrockTransport::Http1Handler
        );
        assert_eq!(
            select_transport("https", false, true),
            BedrockTransport::Http1Handler
        );
    }
}

#[cfg(test)]
mod h2_wire_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

    fn frame(ftype: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(9 + payload.len());
        // Test frames are tiny; the HTTP/2 length prefix is 24 bits (u32 wire with the top byte dropped).
        #[allow(clippy::cast_possible_truncation)]
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        out.push(ftype);
        out.push(flags);
        out.extend_from_slice(&stream_id.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn response_headers() -> Vec<u8> {
        let content_type = b"application/vnd.amazon.eventstream";
        // HPACK literal lengths are u8; the fixed test content-type is 33 bytes.
        #[allow(clippy::cast_possible_truncation)]
        let mut block = vec![0x88, 0x0f, 0x10, content_type.len() as u8];
        block.extend_from_slice(content_type);
        block
    }

    enum MockAction {
        RstStream,
        GoAway,
        Close,
    }

    async fn read_client_preface(socket: &mut tokio::net::TcpStream) {
        let mut preface = vec![0u8; PREFACE.len()];
        socket.read_exact(&mut preface).await.unwrap();
        assert_eq!(&preface[..], PREFACE);
        loop {
            let mut header = [0u8; 9];
            socket.read_exact(&mut header).await.unwrap();
            let length = (u32::from_be_bytes([0, header[0], header[1], header[2]])) as usize;
            let ftype = header[3];
            let flags = header[4];
            let mut payload = vec![0u8; length];
            if length > 0 {
                socket.read_exact(&mut payload).await.unwrap();
            }
            if ftype == 0x4 && flags & 0x1 == 0 {
                socket.write_all(&frame(0x4, 0x1, 0, &[])).await.unwrap();
            }
            if ftype == 0x1 && flags & 0x4 != 0 {
                return;
            }
        }
    }

    async fn spawn_h2_mock(action: MockAction) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_client_preface(&mut socket).await;
            socket
                .write_all(&frame(0x1, 0x4, 1, &response_headers()))
                .await
                .unwrap();
            socket
                .write_all(&frame(0x0, 0x0, 1, &[0u8; 16]))
                .await
                .unwrap();
            match action {
                MockAction::RstStream => {
                    socket
                        .write_all(&frame(0x3, 0x0, 1, &2u32.to_be_bytes()))
                        .await
                        .unwrap();
                }
                MockAction::GoAway => {
                    let mut payload = Vec::new();
                    payload.extend_from_slice(&1u32.to_be_bytes());
                    payload.extend_from_slice(&1u32.to_be_bytes());
                    socket
                        .write_all(&frame(0x7, 0x0, 0, &payload))
                        .await
                        .unwrap();
                }
                MockAction::Close => {}
            }
            socket.shutdown().await.ok();
            socket.shutdown().await.ok();
            let _ = socket.flush().await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        });
        let addr = addr.port();
        format!("127.0.0.1:{addr}")
    }

    fn options(url: String) -> H2RequestOptions {
        let parsed = url::Url::parse(&url).unwrap();
        let host = parsed.host_str().unwrap().to_string();
        let port = parsed.port_or_known_default().unwrap_or(80);
        H2RequestOptions {
            url,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: b"{}".to_vec(),
            signal: None,
            timeout_ms: None,
            connection: ConnectionErrorProfile::AwsHttp2 { host, port },
        }
    }

    async fn mid_stream_error(action: MockAction) -> String {
        let url = format!(
            "http://{}/model/m/converse-stream",
            spawn_h2_mock(action).await
        );
        let mut response = send_h2(options(url)).await.unwrap();
        assert_eq!(response.status, 200);
        assert!(matches!(response.next_bytes().await, Ok(Some(_))));
        match response.next_bytes().await {
            Ok(None) => panic!("mid-stream failure did not surface"),
            Ok(Some(_)) => panic!("expected the transport failure"),
            Err(error) => error.to_string(),
        }
    }

    /// A mid-body `RST_STREAM`, GOAWAY or clean close surfaces as its own transport error, never as
    /// a clean end of the body. pa-core retries on these prefixes; a GOAWAY stays the session
    /// error even when a reset follows it.
    #[tokio::test]
    async fn a_mid_body_failure_surfaces_as_an_error() {
        for (action, prefix) in [
            (MockAction::RstStream, "Stream closed with error code"),
            (MockAction::GoAway, "Session closed with error code 1"),
            (MockAction::Close, "The pending stream has been canceled"),
        ] {
            let error = mid_stream_error(action).await;
            assert!(error.starts_with(prefix), "{error}");
        }
    }

    #[tokio::test]
    async fn http1_answer_is_protocol_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_http1 = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_client_preface(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            socket.shutdown().await.ok();
            // request DATA (a close over unread data resets, and Windows would discard the queued
            // answer on the reset) and holds the socket until the client - which closes once the
            let mut rest = Vec::new();
            let _ = socket.read_to_end(&mut rest).await;
        });
        let url = format!("http://{addr_http1}/model/m/converse-stream");
        let error = match send_h2(options(url.clone())).await {
            Ok(_) => panic!("expected the http1 answer to fail the h2 preface"),
            Err(error) => error.to_string(),
        };
        assert_eq!(error, "Protocol error");
    }
}
