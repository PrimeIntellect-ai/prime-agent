//! The update flow's client-side support (spec §4 coordinator `Planning`
//! through `Staged`): release-manifest fetch, semver/channel policy, the
//! managed install-root layout, and candidate staging. The coordinator
//! driver lives in pa-cli; everything here is the mechanism it drives, kept
//! daemon-free so pa-core stays the shared client/service layer. The
//! `installer` module is the other update body: the installer-takeover
//! funnel `prime-agent update` and the TUI's `/update` run — the update
//! channel's installer (never a GitHub raw or workflow URL) owns the whole
//! move, exec'd through the trusted absolute `/bin/sh` (never a
//! `PATH`-resolved interpreter), kept beside the staged flow the
//! `package update` self target still serves. The `homebrew` detector
//! lets CLI and TUI refuse package-manager installs before that funnel.

pub mod download;
pub mod homebrew;
pub mod install;
pub mod installer;
pub mod release;
pub mod version;

/// Whether an update/installer URL is safe to fetch: `https`, or plain
/// `http` to a LOOPBACK host (the test servers and a local mirror). The
/// manifest the updater trusts carries the archive digests, so a plaintext
/// manifest is a full compromise - the digest check cannot help when the
/// document that names the digest arrived over the same channel.
///
/// The URL is read with the parser the HTTP client uses, so the checked host
/// is the host the request reaches (`http://example.com\@localhost/` is
/// `example.com`).
#[must_use]
pub fn is_secure_update_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    match parsed.scheme() {
        "https" => true,
        "http" => match parsed.host() {
            Some(url::Host::Domain(domain)) => domain == "localhost",
            Some(url::Host::Ipv4(address)) => address == std::net::Ipv4Addr::LOCALHOST,
            Some(url::Host::Ipv6(address)) => address == std::net::Ipv6Addr::LOCALHOST,
            None => false,
        },
        _ => false,
    }
}

/// The refusal a caller raises for a URL that is not secure.
pub const INSECURE_UPDATE_URL_MESSAGE: &str =
    "refusing to fetch an update over an insecure URL: https is required (plain http only to loopback)";

/// The HTTP client for every update fetch: each redirect hop must pass
/// [`is_secure_update_url`] too, so an https URL cannot hand the fetch to a
/// plaintext one; the hop limit stays reqwest's default of ten.
fn update_client() -> reqwest::Client {
    pa_ai::utils::tls::http_client_builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects")
            } else if is_secure_update_url(attempt.url().as_str()) {
                attempt.follow()
            } else {
                attempt.error(INSECURE_UPDATE_URL_MESSAGE)
            }
        }))
        .build()
        .expect("update client")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_urls_must_be_https_or_loopback_http() {
        assert!(is_secure_update_url(
            "https://pub.example.r2.dev/latest.json"
        ));
        assert!(is_secure_update_url(
            "https://app.primeintellect.ai/prime-agent/install.sh"
        ));
        // A local mirror and the tests' own servers stay usable.
        assert!(is_secure_update_url("http://127.0.0.1:8080/latest.json"));
        assert!(is_secure_update_url("http://localhost:9/install.sh"));
        assert!(is_secure_update_url("http://[::1]:8080/beta.json"));
        // A remote plaintext URL is refused in any spelling.
        assert!(!is_secure_update_url(
            "http://pub.example.r2.dev/latest.json"
        ));
        assert!(!is_secure_update_url("HTTP://Example.COM/x"));
        assert!(!is_secure_update_url("http://user:pw@example.com/x"));
        assert!(!is_secure_update_url("ftp://example.com/x"));
        assert!(!is_secure_update_url("file:///tmp/install.sh"));
        assert!(!is_secure_update_url("http://127.0.0.1.evil.com/x"));
        // The client's parser reads `\` as `/`: the host here is example.com.
        assert!(!is_secure_update_url(
            "http://example.com\\@localhost/install.sh"
        ));
    }

    #[tokio::test]
    async fn an_update_fetch_never_follows_a_redirect_to_plaintext() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            let mut buffer = [0u8; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                match socket.read(&mut buffer).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => head.extend_from_slice(&buffer[..n]),
                }
            }
            let _ = socket
                .write_all(
                    b"HTTP/1.1 302 Found\r\nlocation: http://example.com/install.sh\r\ncontent-length: 0\r\n\r\n",
                )
                .await;
        });
        let error = update_client()
            .get(format!("http://127.0.0.1:{port}/install.sh"))
            .send()
            .await
            .expect_err("the plaintext hop is refused");
        assert!(error.is_redirect(), "{error:?}");
        assert!(
            format!("{error:?}").contains(INSECURE_UPDATE_URL_MESSAGE),
            "{error:?}"
        );
    }
}
