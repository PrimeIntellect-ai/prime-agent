use std::net::IpAddr;
use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::handshake::client::{Request, Response};
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use url::Url;

const PROXY_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PROXY_RESPONSE_BYTES: usize = 16 * 1024;

pub(crate) type ProxiedWsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug)]
pub(crate) enum WsConnectError {
    Proxy(String),
    WebSocket(WsError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpProxyConfig {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) basic_auth: Option<String>,
}

impl HttpProxyConfig {
    fn display_endpoint(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

pub(crate) async fn connect_websocket(
    request: Request,
) -> Result<(ProxiedWsStream, Response), WsConnectError> {
    let proxy = resolve_proxy_from_env(request.uri(), |key| std::env::var(key).ok())
        .map_err(WsConnectError::Proxy)?;
    connect_websocket_with_proxy(request, proxy.as_ref()).await
}

pub(crate) async fn connect_websocket_with_proxy(
    request: Request,
    proxy: Option<&HttpProxyConfig>,
) -> Result<(ProxiedWsStream, Response), WsConnectError> {
    let Some(proxy) = proxy else {
        return tokio_tungstenite::connect_async_tls_with_config(
            request,
            None,
            false,
            Some(crate::utils_inner::tls::websocket_connector()),
        )
        .await
        .map_err(WsConnectError::WebSocket);
    };

    let target_authority =
        target_connect_authority(request.uri()).map_err(WsConnectError::Proxy)?;
    let tunnel = tokio::time::timeout(
        PROXY_HANDSHAKE_TIMEOUT,
        open_http_connect_tunnel(proxy, &target_authority),
    )
    .await
    .map_err(|_| {
        WsConnectError::Proxy(format!(
            "Proxy {} CONNECT handshake timed out after {}s",
            proxy.display_endpoint(),
            PROXY_HANDSHAKE_TIMEOUT.as_secs()
        ))
    })?
    .map_err(WsConnectError::Proxy)?;

    tokio_tungstenite::client_async_tls_with_config(
        request,
        tunnel,
        None,
        Some(crate::utils_inner::tls::websocket_connector()),
    )
    .await
    .map_err(WsConnectError::WebSocket)
}

fn target_connect_authority(uri: &http::Uri) -> Result<String, String> {
    let scheme = uri.scheme_str().unwrap_or("");
    let default_port = match scheme {
        "wss" | "https" => 443,
        "ws" | "http" => 80,
        other => return Err(format!("Unsupported WebSocket target scheme '{other}'")),
    };
    let host = uri
        .host()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "WebSocket URL is missing a target host".to_string())?;
    if host
        .bytes()
        .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\r' || byte == b'\n')
    {
        return Err(
            "WebSocket target host contains invalid control or whitespace characters".to_string(),
        );
    }
    let port = uri.port_u16().unwrap_or(default_port);
    if host.contains(':') && !host.starts_with('[') {
        Ok(format!("[{host}]:{port}"))
    } else {
        Ok(format!("{host}:{port}"))
    }
}

async fn open_http_connect_tunnel(
    proxy: &HttpProxyConfig,
    target_authority: &str,
) -> Result<TcpStream, String> {
    let endpoint = proxy.display_endpoint();
    let dial_host = proxy.host.trim_start_matches('[').trim_end_matches(']');
    let mut stream = TcpStream::connect((dial_host, proxy.port))
        .await
        .map_err(|error| format!("Failed to connect to proxy {endpoint}: {error}"))?;

    let mut request = format!(
        "CONNECT {target_authority} HTTP/1.1\r\nHost: {target_authority}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if let Some(auth) = &proxy.basic_auth {
        request.push_str("Proxy-Authorization: Basic ");
        request.push_str(auth);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");

    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|error| format!("Failed to send CONNECT request to proxy {endpoint}: {error}"))?;

    let response = read_proxy_response_headers(&mut stream, &endpoint).await?;
    validate_proxy_connect_response(&response, &endpoint)?;
    Ok(stream)
}

async fn read_proxy_response_headers(
    stream: &mut TcpStream,
    endpoint: &str,
) -> Result<Vec<u8>, String> {
    let mut buffer = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while buffer.len() < MAX_PROXY_RESPONSE_BYTES {
        let read = stream.read(&mut byte).await.map_err(|error| {
            format!("Failed to read CONNECT response from proxy {endpoint}: {error}")
        })?;
        if read == 0 {
            return Err(format!(
                "Proxy {endpoint} closed the connection before completing CONNECT handshake"
            ));
        }
        buffer.push(byte[0]);
        if buffer.ends_with(b"\r\n\r\n") {
            return Ok(buffer);
        }
    }
    Err(format!(
        "Proxy {endpoint} CONNECT response headers exceeded {MAX_PROXY_RESPONSE_BYTES} bytes"
    ))
}

fn validate_proxy_connect_response(response: &[u8], endpoint: &str) -> Result<(), String> {
    let header_end = response
        .windows(2)
        .position(|window| window == b"\r\n")
        .ok_or_else(|| format!("Proxy {endpoint} returned a malformed CONNECT response"))?;
    let status_line = std::str::from_utf8(&response[..header_end])
        .map_err(|_| format!("Proxy {endpoint} returned a non-UTF-8 CONNECT status line"))?;
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| format!("Proxy {endpoint} returned an empty CONNECT status line"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(format!(
            "Proxy {endpoint} returned an invalid HTTP version in CONNECT response"
        ));
    }
    let code_str = parts.next().ok_or_else(|| {
        format!("Proxy {endpoint} returned a CONNECT response without a status code")
    })?;
    let status = code_str
        .parse::<u16>()
        .ok()
        .filter(|code| (100..=599).contains(code))
        .ok_or_else(|| format!("Proxy {endpoint} returned an invalid CONNECT status code"))?;
    if (200..=299).contains(&status) {
        return Ok(());
    }
    Err(format!(
        "Proxy {endpoint} rejected CONNECT tunnel with HTTP {status}"
    ))
}

pub(crate) fn resolve_proxy_from_env(
    uri: &http::Uri,
    get_env: impl Fn(&str) -> Option<String>,
) -> Result<Option<HttpProxyConfig>, String> {
    let scheme = uri.scheme_str().unwrap_or("");
    let default_port = match scheme {
        "wss" | "https" => 443,
        "ws" | "http" => 80,
        _ => return Ok(None),
    };
    let Some(target_host) = uri.host().filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let target_port = uri.port_u16().unwrap_or(default_port);

    if let Some(no_proxy) = first_non_empty_env(&get_env, &["no_proxy", "NO_PROXY"]) {
        if matches_no_proxy(target_host, target_port, &no_proxy) {
            return Ok(None);
        }
    }

    let candidates: &[&str] = match scheme {
        "wss" | "https" => &["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"],
        "ws" | "http" => &["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"],
        _ => return Ok(None),
    };
    let Some(raw_proxy) = first_non_empty_env(&get_env, candidates) else {
        return Ok(None);
    };
    parse_proxy_url(&raw_proxy).map(Some)
}

fn first_non_empty_env(
    get_env: &impl Fn(&str) -> Option<String>,
    names: &[&str],
) -> Option<String> {
    for name in names {
        if let Some(value) = get_env(name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_proxy_url(raw: &str) -> Result<HttpProxyConfig, String> {
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let parsed = Url::parse(&with_scheme)
        .map_err(|_| "Configured WebSocket proxy URL is invalid".to_string())?;
    let scheme = parsed.scheme();
    if scheme != "http" {
        return Err(format!(
            "Unsupported WebSocket proxy scheme '{scheme}' (only http:// proxies are supported)"
        ));
    }
    let host = parsed
        .host_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Configured WebSocket proxy URL is missing a host".to_string())?
        .to_string();
    let port = parsed.port_or_known_default().unwrap_or(80);
    let basic_auth = if !parsed.username().is_empty() || parsed.password().is_some() {
        let user = percent_decode(parsed.username());
        let pass = parsed.password().map(percent_decode).unwrap_or_default();
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        Some(encoded)
    } else {
        None
    };
    Ok(HttpProxyConfig {
        host,
        port,
        basic_auth,
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn matches_no_proxy(target_host: &str, target_port: u16, no_proxy: &str) -> bool {
    let clean_target = target_host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if clean_target.is_empty() {
        return false;
    }
    let target_ip = clean_target.parse::<IpAddr>().ok();

    for raw_entry in no_proxy.split(',') {
        let entry = raw_entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let (rule_host, rule_port) = split_no_proxy_entry(entry);
        if let Some(port) = rule_port {
            if port != target_port {
                continue;
            }
        }
        let clean_rule = rule_host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if clean_rule.is_empty() {
            continue;
        }
        if let Some((network, prefix)) = clean_rule.split_once('/') {
            if let (Some(ip), Ok(net_ip), Ok(bits)) =
                (target_ip, network.parse::<IpAddr>(), prefix.parse::<u8>())
            {
                if ip_in_cidr(ip, net_ip, bits) {
                    return true;
                }
            }
            continue;
        }
        if let (Some(ip), Ok(rule_ip)) = (target_ip, clean_rule.parse::<IpAddr>()) {
            if ip == rule_ip {
                return true;
            }
            continue;
        }
        let domain = clean_rule.trim_start_matches('.');
        if domain.is_empty() {
            continue;
        }
        if clean_target == domain
            || (clean_target.len() > domain.len()
                && clean_target.ends_with(domain)
                && clean_target.as_bytes()[clean_target.len() - domain.len() - 1] == b'.')
        {
            return true;
        }
    }
    false
}

fn split_no_proxy_entry(entry: &str) -> (&str, Option<u16>) {
    if let Some(rest) = entry.strip_prefix('[') {
        if let Some((host, after)) = rest.split_once(']') {
            if let Some(port_str) = after.strip_prefix(':') {
                if let Ok(port) = port_str.parse::<u16>() {
                    return (host, Some(port));
                }
            }
            return (host, None);
        }
    }
    // Unbracketed IPv6 literals or CIDRs contain multiple colons and have no :port suffix.
    if entry.matches(':').count() == 1 && !entry.contains('/') {
        if let Some((host, port_str)) = entry.rsplit_once(':') {
            if let Ok(port) = port_str.parse::<u16>() {
                return (host, Some(port));
            }
        }
    }
    (entry, None)
}

fn ip_in_cidr(ip: IpAddr, network: IpAddr, prefix: u8) -> bool {
    match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(net)) if prefix <= 32 => {
            if prefix == 0 {
                return true;
            }
            let mask = u32::MAX << (32 - prefix);
            (u32::from(ip) & mask) == (u32::from(net) & mask)
        }
        (IpAddr::V6(ip), IpAddr::V6(net)) if prefix <= 128 => {
            if prefix == 0 {
                return true;
            }
            let mask = u128::MAX << (128 - prefix);
            (u128::from(ip) & mask) == (u128::from(net) & mask)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use futures::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    fn env_lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn resolves_scheme_specific_proxy_and_all_proxy_fallback() {
        let wss: http::Uri = "wss://chatgpt.com/backend-api/codex/responses"
            .parse()
            .unwrap();
        let ws: http::Uri = "ws://example.com/socket".parse().unwrap();

        let lookup = env_lookup(&[
            ("HTTPS_PROXY", "http://proxy.internal:8443"),
            ("HTTP_PROXY", "http://plain.internal:8080"),
        ]);
        let resolved_wss = resolve_proxy_from_env(&wss, &lookup).unwrap().unwrap();
        assert_eq!(resolved_wss.host, "proxy.internal");
        assert_eq!(resolved_wss.port, 8443);

        let resolved_ws = resolve_proxy_from_env(&ws, &lookup).unwrap().unwrap();
        assert_eq!(resolved_ws.host, "plain.internal");
        assert_eq!(resolved_ws.port, 8080);

        let all_only = env_lookup(&[("ALL_PROXY", "proxy-all.internal:3128")]);
        let resolved_all = resolve_proxy_from_env(&wss, &all_only).unwrap().unwrap();
        assert_eq!(resolved_all.host, "proxy-all.internal");
        assert_eq!(resolved_all.port, 3128);

        let unsupported =
            env_lookup(&[("HTTPS_PROXY", "socks5://user:secret-pass@127.0.0.1:1080")]);
        let err = resolve_proxy_from_env(&wss, &unsupported).unwrap_err();
        assert!(err.contains("socks5"), "{err}");
        assert!(!err.contains("secret-pass"), "credentials leaked: {err}");
        assert!(!err.contains("user"), "username leaked: {err}");
    }

    #[test]
    fn basic_auth_decodes_percent_encoded_userinfo() {
        let cfg = parse_proxy_url("http://alice%40corp:p%3Ass%2Fword@proxy.local:8080").unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(cfg.basic_auth.unwrap())
            .unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "alice@corp:p:ss/word");
    }

    #[test]
    fn no_proxy_rules_match_exact_suffix_wildcard_port_and_cidr() {
        assert!(matches_no_proxy("chatgpt.com", 443, "chatgpt.com"));
        assert!(matches_no_proxy("api.chatgpt.com", 443, ".chatgpt.com"));
        assert!(matches_no_proxy("chatgpt.com", 443, ".chatgpt.com"));
        assert!(matches_no_proxy("api.chatgpt.com", 443, "chatgpt.com"));
        assert!(!matches_no_proxy("notchatgpt.com", 443, "chatgpt.com"));
        assert!(matches_no_proxy("anything.example", 443, "foo.com, *"));
        assert!(matches_no_proxy("chatgpt.com", 443, "chatgpt.com:443"));
        assert!(!matches_no_proxy("chatgpt.com", 8443, "chatgpt.com:443"));
        assert!(matches_no_proxy("127.0.0.1", 8080, "127.0.0.0/8"));
        assert!(!matches_no_proxy("10.0.0.1", 8080, "127.0.0.0/8"));
        assert!(matches_no_proxy("[::1]", 443, "::1"));
        assert!(matches_no_proxy("[::1]", 443, "[::1]:443"));
        assert!(!matches_no_proxy("[::1]", 8443, "[::1]:443"));
        assert!(matches_no_proxy("[fd00::1]", 443, "fd00::/8"));
        assert!(!matches_no_proxy("chatgpt.com", 443, "."));
    }

    #[test]
    fn target_authority_formats_ipv6_and_rejects_control_chars() {
        let ipv6: http::Uri = "wss://[::1]:9443/ws".parse().unwrap();
        assert_eq!(target_connect_authority(&ipv6).unwrap(), "[::1]:9443");
        let default_wss: http::Uri = "wss://chatgpt.com/ws".parse().unwrap();
        assert_eq!(
            target_connect_authority(&default_wss).unwrap(),
            "chatgpt.com:443"
        );
    }

    async fn read_connect_block(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte).await.unwrap();
            assert!(n > 0, "unexpected EOF reading CONNECT");
            buf.push(byte[0]);
        }
        String::from_utf8(buf).unwrap()
    }

    #[tokio::test]
    async fn connects_through_http_proxy_with_basic_auth_and_transfers_frames() {
        let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_task = tokio::spawn(async move {
            let (sock, _) = origin_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            let msg = ws.next().await.unwrap().unwrap();
            assert_eq!(msg.into_text().unwrap(), "ping-over-proxy");
            ws.send(Message::Text("pong-over-proxy".into()))
                .await
                .unwrap();
        });

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let expected_auth = base64::engine::general_purpose::STANDARD.encode("bob:s3cr3t");
        let proxy_task = tokio::spawn(async move {
            let (mut client, _) = proxy_listener.accept().await.unwrap();
            let req = read_connect_block(&mut client).await;
            assert!(
                req.starts_with(&format!("CONNECT {origin_addr} HTTP/1.1\r\n")),
                "{req}"
            );
            assert!(
                req.contains(&format!("Proxy-Authorization: Basic {expected_auth}\r\n")),
                "{req}"
            );
            let mut upstream = TcpStream::connect(origin_addr).await.unwrap();
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        });

        let proxy = parse_proxy_url(&format!("http://bob:s3cr3t@{proxy_addr}")).unwrap();
        let req = format!("ws://{origin_addr}/responses")
            .into_client_request()
            .unwrap();
        let (mut ws, _) = connect_websocket_with_proxy(req, Some(&proxy))
            .await
            .expect("proxied websocket connect");
        ws.send(Message::Text("ping-over-proxy".into()))
            .await
            .unwrap();
        let reply = ws.next().await.unwrap().unwrap();
        assert_eq!(reply.into_text().unwrap(), "pong-over-proxy");
        let _ = ws.close(None).await;
        origin_task.await.unwrap();
        proxy_task.abort();
    }

    #[tokio::test]
    async fn proxy_rejection_surfaces_status_without_leaking_credentials() {
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_task = tokio::spawn(async move {
            let (mut client, _) = proxy_listener.accept().await.unwrap();
            let _ = read_connect_block(&mut client).await;
            client
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .await
                .unwrap();
        });

        let proxy = parse_proxy_url(&format!("http://alice:top-secret-pw@{proxy_addr}")).unwrap();
        let req = "wss://chatgpt.com/backend-api/codex/responses"
            .into_client_request()
            .unwrap();
        let err = connect_websocket_with_proxy(req, Some(&proxy))
            .await
            .expect_err("407 must fail");
        let WsConnectError::Proxy(message) = err else {
            panic!("expected proxy error, got {err:?}");
        };
        assert!(message.contains("407"), "{message}");
        assert!(message.contains(&proxy_addr.to_string()), "{message}");
        assert!(
            !message.contains("top-secret-pw"),
            "password leaked: {message}"
        );
        assert!(!message.contains("alice"), "username leaked: {message}");
        assert!(
            !message.contains(proxy.basic_auth.as_deref().unwrap()),
            "base64 auth leaked: {message}"
        );
        proxy_task.await.unwrap();
    }

    #[tokio::test]
    async fn no_proxy_and_unset_proxy_connect_directly() {
        let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_task = tokio::spawn(async move {
            let (sock, _) = origin_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            let msg = ws.next().await.unwrap().unwrap();
            assert_eq!(msg.into_text().unwrap(), "direct-hello");
            ws.send(Message::Text("direct-ack".into())).await.unwrap();
        });

        let url = format!("ws://{origin_addr}/responses");
        let uri: http::Uri = url.parse().unwrap();
        let lookup = env_lookup(&[
            ("HTTP_PROXY", "http://127.0.0.1:1"),
            ("NO_PROXY", "127.0.0.1"),
        ]);
        let proxy = resolve_proxy_from_env(&uri, &lookup).unwrap();
        assert!(proxy.is_none(), "NO_PROXY must bypass proxy");

        let req = url.into_client_request().unwrap();
        let (mut ws, _) = connect_websocket_with_proxy(req, proxy.as_ref())
            .await
            .expect("direct connect");
        ws.send(Message::Text("direct-hello".into())).await.unwrap();
        let reply = ws.next().await.unwrap().unwrap();
        assert_eq!(reply.into_text().unwrap(), "direct-ack");
        let _ = ws.close(None).await;
        origin_task.await.unwrap();
    }
}
