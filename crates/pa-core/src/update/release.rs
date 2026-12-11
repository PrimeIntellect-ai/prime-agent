//! The release manifest fetch: the channel manifest at the download base URL,
//! validated with the same rules so a malformed manifest can never stage a wrong binary.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::install::{current_platform_alias, KNOWN_PLATFORMS};
use super::version::{normalize_release_version, UpdateChannel};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseArtifact {
    pub platform: String,
    pub file: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LatestRelease {
    pub version: String,
    pub artifacts: Vec<ReleaseArtifact>,
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    version: String,
    #[serde(default)]
    binaries: Option<Vec<RawArtifact>>,
    /// The v2 schema (TS prefers it, v1 as fallback).
    #[serde(default)]
    binaries_v2: Option<Vec<RawArtifact>>,
    /// Unknown fields are ignored; TS reads `package`/`tarball` only for the
    /// npm path, which the Rust port does not serve.
    #[serde(flatten)]
    _rest: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct RawArtifact {
    platform: String,
    file: String,
    sha256: String,
}

/// The `User-Agent` of update requests (TS `getPiUserAgent` shape, with the
/// Rust runtime in the runtime slot).
#[must_use]
pub fn update_user_agent(version: &str) -> String {
    format!(
        "prime-agent/{version} ({}; rust/{}; {})",
        std::env::consts::OS,
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH
    )
}

/// `PI_SKIP_VERSION_CHECK` skips the update check by presence (even `=0`).
/// The single spelling of that predicate so callers cannot drift from
/// [`latest_release`]'s short-circuit.
#[must_use]
pub fn version_check_skipped() -> bool {
    std::env::var("PI_SKIP_VERSION_CHECK").is_ok()
}

/// Fetch and validate the channel's latest release.
/// `PI_SKIP_VERSION_CHECK`/`PI_OFFLINE` short-circuit to `None`; a missing or
/// malformed manifest is `None`, never an error - `Planning` decides skip.
///
/// # Errors
///
/// Returns an error when the manifest URL is not secure
/// ([`super::is_secure_update_url`]), or when the manifest body cannot be
/// read after a successful fetch.
///
/// # Panics
///
/// Panics if the HTTP client cannot be built.
pub async fn latest_release(
    current_version: &str,
    channel: Option<UpdateChannel>,
    base_url: &str,
    timeout: Duration,
) -> Result<Option<LatestRelease>> {
    if version_check_skipped() || pa_models::offline::is_catalog_offline() {
        return Ok(None);
    }
    let manifest_path =
        super::version::resolve_update_channel(current_version, channel).manifest_path();
    let url = format!("{}/{manifest_path}", base_url.trim_end_matches('/'));
    // The manifest carries the archive digests: fetching it over plaintext
    // would let the same party serve the archive and vouch for it.
    anyhow::ensure!(
        super::is_secure_update_url(&url),
        super::INSECURE_UPDATE_URL_MESSAGE
    );
    let response = super::update_client()
        .get(&url)
        .header("User-Agent", update_user_agent(current_version))
        .header("accept", "application/json")
        .timeout(timeout)
        .send()
        .await;
    let response = match response {
        Ok(response) if response.status().is_success() => response,
        // Network, timeout, and malformed-manifest failures all mean the
        // same thing here: nothing to install.
        _ => return Ok(None),
    };
    let body = response
        .bytes()
        .await
        .context("read the release manifest")?;
    Ok(parse_channel_manifest(&body))
}

/// Parse and validate one channel-manifest body — the manifest half of [`latest_release`] without
/// the fetch (the producer's byte contract): the v2 `binaries_v2` list wins over the v1 fallback,
/// an unverifiable artifact row empties the artifacts (never the release), and a non-manifest body
/// without a version is `None`.
#[must_use]
pub fn parse_channel_manifest(body: &[u8]) -> Option<LatestRelease> {
    let manifest: ManifestFile = match serde_json::from_slice(body) {
        Ok(manifest) => manifest,
        Err(_) => return None,
    };
    let version = normalize_release_version(&manifest.version).to_string();
    if version.is_empty() {
        return None;
    }
    let Some(raw) = manifest.binaries_v2.or(manifest.binaries) else {
        return Some(LatestRelease {
            version,
            artifacts: Vec::new(),
        });
    };
    let mut artifacts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for artifact in raw {
        if !KNOWN_PLATFORMS.contains(&artifact.platform.as_str()) {
            continue;
        }
        let file = format!("prime-agent-{version}-{}.tar.gz", artifact.platform);
        let sha_valid =
            artifact.sha256.len() == 64 && artifact.sha256.bytes().all(|b| b.is_ascii_hexdigit());
        if artifact.file != file || !sha_valid || !seen.insert(artifact.platform.clone()) {
            return Some(LatestRelease {
                version,
                artifacts: Vec::new(),
            });
        }
        artifacts.push(ReleaseArtifact {
            platform: artifact.platform,
            file: artifact.file,
            sha256: artifact.sha256,
        });
    }
    Some(LatestRelease { version, artifacts })
}

/// The artifact row for this platform, if the release carries one.
///
/// # Errors
///
/// Returns an error when the release carries no verified archive for the running platform.
pub fn artifact_for_platform(release: &LatestRelease) -> Result<&ReleaseArtifact> {
    let platform = current_platform_alias();
    release
        .artifacts
        .iter()
        .find(|artifact| artifact.platform == platform)
        .ok_or_else(|| anyhow!("No verified compiled archive is available for {platform}."))
}

#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().fold(String::new(), |mut output, b| {
        let _ = write!(output, "{b:02x}");
        output
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_artifact_rows_like_ts() {
        let release = LatestRelease {
            version: "1.2.3".into(),
            artifacts: vec![ReleaseArtifact {
                platform: "linux-x64".into(),
                file: "prime-agent-1.2.3-linux-x64.tar.gz".into(),
                sha256: "a".repeat(64),
            }],
        };
        assert!(artifact_for_platform(&release).is_ok() || current_platform_alias() != "linux-x64");
        let unknown = LatestRelease {
            version: "1.2.3".into(),
            artifacts: vec![ReleaseArtifact {
                platform: "future-platform".into(),
                file: "whatever".into(),
                sha256: "a".repeat(64),
            }],
        };
        assert!(artifact_for_platform(&unknown).is_err());
    }

    #[test]
    fn parse_channel_manifest_accepts_the_producer_shape() {
        // The shape release.yml's promote job emits: a v1 `binaries` list plus the
        // full `binaries_v2` list whose rows are exactly the read-side contract.
        let sha = "a".repeat(64);
        let row = |platform: &str| {
            serde_json::json!({
                "platform": platform,
                "file": format!("prime-agent-1.2.3-{platform}.tar.gz"),
                "sha256": sha,
            })
        };
        let manifest = serde_json::json!({
            "version": "v1.2.3",
            "binaries": [row("linux-x64"), row("darwin-arm64")],
            "binaries_v2": [row("linux-x64"), row("darwin-arm64"), row("linux-arm64")],
        });
        let release = parse_channel_manifest(manifest.to_string().as_bytes()).unwrap();
        assert_eq!(release.version, "1.2.3");
        assert_eq!(release.artifacts.len(), 3);
        assert!(release
            .artifacts
            .iter()
            .any(|artifact| artifact.platform == "linux-arm64"));
    }

    #[test]
    fn parse_channel_manifest_keeps_the_reader_guards() {
        // A row the reader cannot verify empties the artifacts (TS parity).
        let lying_row = serde_json::json!({
            "version": "v1.2.3",
            "binaries": [{
                "platform": "linux-x64",
                "file": "prime-agent-1.2.3-x86_64-unknown-linux-gnu.tar.gz",
                "sha256": "b".repeat(64),
            }],
        });
        let release = parse_channel_manifest(lying_row.to_string().as_bytes()).unwrap();
        assert_eq!(release.version, "1.2.3");
        assert!(release.artifacts.is_empty());
        assert!(parse_channel_manifest(b"{").is_none());
        assert!(parse_channel_manifest(br#"{"binaries": []}"#).is_none());
        let version_only = parse_channel_manifest(br#"{"version": "v1.2.3"}"#).unwrap();
        assert_eq!(version_only.version, "1.2.3");
        assert!(version_only.artifacts.is_empty());
    }

    #[test]
    fn user_agent_keeps_the_ts_shape() {
        let agent = update_user_agent("1.2.3");
        assert!(agent.starts_with("prime-agent/1.2.3 ("));
        assert!(agent.contains("; rust/"));
    }

    /// Serve one HTTP request from a fake local release endpoint and return the
    /// endpoint's base URL plus a channel carrying what the client sent (the request head).
    async fn fake_release_endpoint(
        status: &'static str,
        body: String,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().unwrap().port();
        let (head_tx, head_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = [0u8; 4096];
            let mut read = 0usize;
            let head = loop {
                let Ok(n) = socket.read(&mut buffer[read..]).await else {
                    return;
                };
                read += n;
                let head = String::from_utf8_lossy(&buffer[..read]).to_string();
                if head.contains("\r\n\r\n") {
                    break head;
                }
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = head_tx.send(head);
        });
        (format!("http://127.0.0.1:{port}"), head_rx)
    }

    /// Serializes `PI_OFFLINE` / `PI_SKIP_VERSION_CHECK` env access with the
    /// crate's other env-mutating tests and restores the prior values on drop.
    struct ReleaseEnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
        _env_lock: std::sync::MutexGuard<'static, ()>,
    }

    impl ReleaseEnvGuard {
        fn clean() -> Self {
            let env_lock = crate::packages::test_support::ENV_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let saved = ["PI_OFFLINE", "PI_SKIP_VERSION_CHECK"]
                .into_iter()
                .map(|var| {
                    let prev = std::env::var(var).ok();
                    std::env::remove_var(var);
                    (var, prev)
                })
                .collect();
            Self {
                saved,
                _env_lock: env_lock,
            }
        }
    }

    impl Drop for ReleaseEnvGuard {
        fn drop(&mut self) {
            for (var, value) in self.saved.drain(..) {
                match value {
                    Some(value) => std::env::set_var(var, value),
                    None => std::env::remove_var(var),
                }
            }
        }
    }

    fn run_async<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current-thread runtime")
            .block_on(future)
    }

    #[test]
    fn an_insecure_manifest_url_is_refused_with_the_reason() {
        let _env = ReleaseEnvGuard::clean();
        run_async(async {
            let error = latest_release(
                "1.2.2",
                None,
                "http://example.com",
                std::time::Duration::from_secs(5),
            )
            .await
            .expect_err("a plaintext manifest URL is refused");
            assert_eq!(
                error.to_string(),
                crate::update::INSECURE_UPDATE_URL_MESSAGE
            );
        });
    }

    #[test]
    fn latest_release_fetches_the_channel_manifest_over_http() {
        let _env = ReleaseEnvGuard::clean();
        run_async(async {
            let manifest = serde_json::json!({
                "version": "1.2.3",
                "binaries_v2": [{
                    "platform": "linux-x64",
                    "file": "prime-agent-1.2.3-linux-x64.tar.gz",
                    "sha256": "a".repeat(64),
                }],
            })
            .to_string();
            let (base_url, head_rx) = fake_release_endpoint("200 OK", manifest).await;
            let release = latest_release(
                "1.2.2",
                Some(UpdateChannel::Stable),
                &base_url,
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("the endpoint answered")
            .expect("the manifest parses");
            assert_eq!(release.version, "1.2.3");
            assert_eq!(release.artifacts.len(), 1);
            assert_eq!(release.artifacts[0].platform, "linux-x64");
            let head = head_rx.await.expect("the head was captured").to_lowercase();
            assert!(
                head.starts_with("get /latest.json http/1.1"),
                "the fetch hits the stable manifest path: {head}"
            );
            assert!(
                head.contains(&format!("user-agent: {}", update_user_agent("1.2.2"))),
                "the request identifies the release updater: {head}"
            );
        });
    }

    #[test]
    fn an_endpoint_error_is_no_release_never_a_planning_failure() {
        let _env = ReleaseEnvGuard::clean();
        run_async(async {
            let (base_url, _) =
                fake_release_endpoint("500 Internal Server Error", String::new()).await;
            let release =
                latest_release("1.2.2", None, &base_url, std::time::Duration::from_secs(5))
                    .await
                    .expect("the fetch resolves");
            assert!(release.is_none(), "a failed endpoint is nothing to install");
        });
    }

    #[test]
    fn latest_release_parses_pi_offline_with_catalog_boolean_rules() {
        let _env = ReleaseEnvGuard::clean();
        run_async(async {
            let manifest = serde_json::json!({ "version": "999.0.0" }).to_string();

            // Falsy and empty values must NOT disable the release manifest fetch.
            for raw in ["0", "false", "FALSE", "no", "off", "", "   "] {
                std::env::set_var("PI_OFFLINE", raw);
                let (base_url, head_rx) = fake_release_endpoint("200 OK", manifest.clone()).await;
                let release = latest_release(
                    "1.2.2",
                    Some(UpdateChannel::Stable),
                    &base_url,
                    std::time::Duration::from_secs(5),
                )
                .await
                .expect("the endpoint answered");
                assert_eq!(
                    release.as_ref().map(|r| r.version.as_str()),
                    Some("999.0.0"),
                    "PI_OFFLINE={raw:?} must not skip the release check"
                );
                let head = head_rx
                    .await
                    .expect("falsy PI_OFFLINE must send an HTTP request")
                    .to_lowercase();
                assert!(
                    head.starts_with("get /latest.json http/1.1"),
                    "PI_OFFLINE={raw:?} should fetch /latest.json: {head}"
                );
            }

            // Truthy values (trimmed, ASCII case-insensitive) must short-circuit without HTTP.
            for raw in ["1", "true", "TRUE", "yes", "YES", "on", " ON ", " yes "] {
                std::env::set_var("PI_OFFLINE", raw);
                let (base_url, mut head_rx) =
                    fake_release_endpoint("200 OK", manifest.clone()).await;
                let release = latest_release(
                    "1.2.2",
                    Some(UpdateChannel::Stable),
                    &base_url,
                    std::time::Duration::from_secs(5),
                )
                .await
                .expect("offline short-circuit resolves");
                assert!(
                    release.is_none(),
                    "PI_OFFLINE={raw:?} must short-circuit the release check"
                );
                assert!(
                    head_rx.try_recv().is_err(),
                    "PI_OFFLINE={raw:?} must not contact the release endpoint"
                );
            }

            // PI_SKIP_VERSION_CHECK keeps its presence-based short-circuit semantics.
            std::env::remove_var("PI_OFFLINE");
            std::env::set_var("PI_SKIP_VERSION_CHECK", "0");
            let (base_url, mut head_rx) = fake_release_endpoint("200 OK", manifest).await;
            let release = latest_release(
                "1.2.2",
                Some(UpdateChannel::Stable),
                &base_url,
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("skip-check short-circuit resolves");
            assert!(
                release.is_none(),
                "PI_SKIP_VERSION_CHECK must keep presence-based short-circuit"
            );
            assert!(
                head_rx.try_recv().is_err(),
                "PI_SKIP_VERSION_CHECK must not contact the release endpoint"
            );
        });
    }
}
