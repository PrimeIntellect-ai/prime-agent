mod common;

use common::{not_modified, ok_json, redirect, status};
use pa_models::fetch::{CatalogFetcher, FetchOutcome};
use std::time::Duration;

#[tokio::test]
async fn serves_200_bodies_with_etags_and_sends_catalog_headers() {
    let server = common::MockServer::start(vec![ok_json(
        "{\"schemaVersion\":1,\"models\":[]}",
        Some("\"v-1\""),
    )])
    .await;
    let fetcher = CatalogFetcher::new();
    let url = server.url("/models/catalog.v1.json");
    let outcome = fetcher.fetch(&url, None).await.expect("fresh");
    let FetchOutcome::Fresh { body, etag } = outcome else {
        panic!("expected fresh body");
    };
    assert_eq!(body, b"{\"schemaVersion\":1,\"models\":[]}");
    assert_eq!(etag.as_deref(), Some("\"v-1\""));

    let recorded = &server.recorded_requests()[0];
    assert!(
        recorded.contains("GET /models/catalog.v1.json HTTP/1.1"),
        "{recorded}"
    );
    assert!(recorded.contains("accept: application/json"), "{recorded}");
    assert!(recorded.contains("cache-control: no-cache"), "{recorded}");

    let server2 = common::MockServer::start(vec![not_modified()]).await;
    let outcome = fetcher
        .fetch(&server2.url("/models/catalog.v1.json"), Some("\"v-1\""))
        .await
        .expect("outcome");
    assert!(matches!(outcome, FetchOutcome::NotModified));
    assert!(
        server2.recorded_requests()[0].contains("if-none-match: \"v-1\""),
        "etag echoed"
    );
}

#[tokio::test]
async fn redirects_are_refused() {
    let server = common::MockServer::start(vec![redirect()]).await;
    let fetcher = CatalogFetcher::new();
    let error = fetcher
        .fetch(&server.url("/models/catalog.v1.json"), None)
        .await
        .expect_err("redirect refused");
    assert!(error.status().is_none(), "redirects are transport errors");
}

#[tokio::test]
async fn fetch_errors_carry_the_status_or_none_for_transport() {
    let server = common::MockServer::start(vec![status(404, "Not Found")]).await;
    let fetcher = CatalogFetcher::new();
    let error = fetcher
        .fetch(&server.url("/x"), None)
        .await
        .expect_err("status error");
    assert_eq!(error.status(), Some(404));
    let server = common::MockServer::start(vec![status(401, "Unauthorized")]).await;
    let error = fetcher
        .fetch(&server.url("/x"), None)
        .await
        .expect_err("status");
    assert_eq!(error.status(), Some(401));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let error = fetcher
        .fetch(&format!("http://127.0.0.1:{port}/x"), None)
        .await
        .expect_err("connection refused");
    assert!(error.status().is_none());
}

#[tokio::test]
async fn bodies_past_the_cap_fail_before_or_mid_read() {
    let server = common::MockServer::start(vec![common::oversized_header()]).await;
    assert!(CatalogFetcher::new()
        .fetch(&server.url("/x"), None)
        .await
        .is_err());

    let server = common::MockServer::start(vec![common::oversized_stream()]).await;
    let fetcher = CatalogFetcher::with_limits(Duration::from_secs(5), 64 * 1024);
    let error = fetcher
        .fetch(&server.url("/x"), None)
        .await
        .expect_err("stream cap enforced");
    assert!(error.status().is_none(), "transport failure, not a status");
}

#[tokio::test]
async fn hard_timeout_aborts_unresponsive_servers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((_socket, _)) = listener.accept().await else {
                return;
            };
        }
    });
    let fetcher = CatalogFetcher::with_limits(Duration::from_millis(300), 1024);
    let started = std::time::Instant::now();
    let error = fetcher
        .fetch(&format!("http://127.0.0.1:{port}/x"), None)
        .await
        .expect_err("timeout");
    assert!(error.status().is_none());
    assert!(started.elapsed() < Duration::from_secs(2), "hard abort");
}
