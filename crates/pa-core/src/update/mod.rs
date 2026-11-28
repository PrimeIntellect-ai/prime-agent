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
#[must_use]
pub fn is_secure_update_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("https://") {
        return true;
    }
    let Some(rest) = lower.strip_prefix("http://") else {
        return false;
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('@')
        .next()
        .unwrap_or_default();
    // An IPv6 literal is bracketed (`[::1]:8080`), so its host must be read
    // from inside the brackets; only a bare host may be split on `:`.
    let host = match authority.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// The refusal a caller raises for a URL that is not secure.
pub const INSECURE_UPDATE_URL_MESSAGE: &str =
    "refusing to fetch an update over an insecure URL: https is required (plain http only to loopback)";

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
    }
}
