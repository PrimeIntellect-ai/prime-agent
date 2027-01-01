use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use pa_ai::types::{Context, Model, StopReason, StreamOptions, Transport};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::PrivateKeyDer;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message;

struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, previous) in self.0.drain(..) {
            match previous {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

fn set_env_vars(pairs: &[(&'static str, Option<&str>)]) -> EnvGuard {
    let mut saved = Vec::with_capacity(pairs.len());
    for (name, value) in pairs {
        saved.push((*name, std::env::var_os(name)));
        match value {
            Some(v) => std::env::set_var(name, v),
            None => std::env::remove_var(name),
        }
    }
    EnvGuard(saved)
}

async fn read_connect_headers(stream: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await.expect("read proxy byte");
        assert!(n > 0, "unexpected EOF reading CONNECT");
        buf.push(byte[0]);
    }
    String::from_utf8(buf).expect("UTF-8 CONNECT")
}

fn build_tls_fixture() -> (String, TlsAcceptor) {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).expect("CA params");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().expect("CA key");
    let ca_cert = ca_params.self_signed(&ca_key).expect("CA cert");
    let leaf_params = CertificateParams::new(vec!["127.0.0.1".to_string()]).expect("leaf params");
    let leaf_key = KeyPair::generate().expect("leaf key");
    let leaf_cert = leaf_params
        .signed_by(&leaf_key, &Issuer::from_params(&ca_params, &ca_key))
        .expect("leaf cert");

    let mut config = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("server protocol versions")
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf_cert.der().clone()],
        PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
    )
    .expect("TLS config");
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    (ca_cert.pem(), TlsAcceptor::from(Arc::new(config)))
}

async fn spawn_tls_origin(
    acceptor: TlsAcceptor,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let origin_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let origin_addr = origin_listener.local_addr().expect("origin addr");
    let origin_task = tokio::spawn(async move {
        let (socket, _) = origin_listener.accept().await.expect("origin accept");
        let tls = acceptor.accept(socket).await.expect("TLS handshake");
        let mut ws = tokio_tungstenite::accept_async(tls)
            .await
            .expect("WS upgrade");
        let req = ws.next().await.expect("frame").expect("request");
        let body: serde_json::Value =
            serde_json::from_str(req.to_text().expect("text")).expect("JSON");
        assert_eq!(body["type"], "response.create");
        for event in [
            json!({"type": "response.created", "response": {"id": "resp-proxy"}}),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "message", "id": "msg-proxy", "role": "assistant", "status": "in_progress", "content": []}
            }),
            json!({
                "type": "response.content_part.added",
                "output_index": 0,
                "content_index": 0,
                "part": {"type": "output_text", "text": ""}
            }),
            json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "content_index": 0,
                "delta": "proxied-wss-ok"
            }),
            json!({
                "type": "response.completed",
                "response": {"id": "resp-proxy", "status": "completed", "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}
            }),
        ] {
            ws.send(Message::Text(event.to_string().into()))
                .await
                .expect("send event");
        }
        let _ = ws.next().await;
    });
    (origin_addr, origin_task)
}

#[tokio::test]
async fn codex_wss_routes_through_https_proxy_with_end_to_end_tls() {
    let (ca_pem, acceptor) = build_tls_fixture();
    let (origin_addr, origin_task) = spawn_tls_origin(acceptor).await;

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let proxy_addr = proxy_listener.local_addr().expect("proxy addr");
    let expected_auth = base64::engine::general_purpose::STANDARD.encode("proxyuser:proxypass");
    let (saw_connect_tx, saw_connect_rx) = tokio::sync::oneshot::channel();
    let proxy_task = tokio::spawn(async move {
        let (mut client, _) = proxy_listener.accept().await.expect("proxy accept");
        let headers = read_connect_headers(&mut client).await;
        assert!(
            headers.starts_with(&format!("CONNECT {origin_addr} HTTP/1.1\r\n")),
            "unexpected CONNECT request: {headers}"
        );
        assert!(
            headers.contains(&format!("Proxy-Authorization: Basic {expected_auth}\r\n")),
            "missing Proxy-Authorization header: {headers}"
        );
        let _ = saw_connect_tx.send(());
        let mut upstream = TcpStream::connect(origin_addr)
            .await
            .expect("proxy dial origin");
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .expect("write 200");
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let ca_file = dir.path().join("extra-ca.pem");
    std::fs::write(&ca_file, ca_pem).expect("write CA");
    let proxy_url = format!("http://proxyuser:proxypass@{proxy_addr}");
    let _env = set_env_vars(&[
        ("NODE_EXTRA_CA_CERTS", Some(ca_file.to_str().unwrap())),
        ("HTTPS_PROXY", Some(&proxy_url)),
        ("https_proxy", None),
        ("NO_PROXY", None),
        ("no_proxy", None),
    ]);

    let token_payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"fixture-account"}}"#);
    let model: Model = serde_json::from_value(json!({
        "id": "gpt-5.2",
        "name": "Fixture Codex",
        "api": "openai-codex-responses",
        "provider": "openai-codex",
        "baseUrl": format!("https://{origin_addr}"),
        "reasoning": false,
        "input": ["text"],
        "contextWindow": 128_000,
        "maxTokens": 4_096,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }
    }))
    .expect("model");
    let options = StreamOptions {
        api_key: Some(format!("hdr.{token_payload}.sig")),
        transport: Some(Transport::Websocket),
        ..Default::default()
    };

    let stream = pa_ai::stream(&model, &Context::default(), Some(options)).expect("Codex provider");
    let message = tokio::time::timeout(Duration::from_secs(10), stream.result())
        .await
        .expect("stream timed out");
    assert_eq!(message.stop_reason, StopReason::Stop, "{message:?}");
    let text: String = message
        .content
        .iter()
        .filter_map(|block| match block {
            pa_ai::types::AssistantContent::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "proxied-wss-ok");
    saw_connect_rx
        .await
        .expect("CONNECT must have passed through proxy");
    origin_task.await.expect("origin task");
    proxy_task.abort();
}
