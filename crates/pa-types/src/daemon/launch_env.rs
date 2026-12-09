use std::collections::BTreeMap;

pub const INTERNAL_ENV_PREFIX: &str = "PRIME_AGENT_INTERNAL_";

#[must_use]
pub fn collect_launch_env(
    source: impl IntoIterator<Item = (String, String)>,
) -> BTreeMap<String, String> {
    source
        .into_iter()
        .filter(|(key, _)| !key.starts_with(INTERNAL_ENV_PREFIX))
        .collect()
}

#[must_use]
pub fn collect_process_launch_env() -> BTreeMap<String, String> {
    collect_launch_env(
        std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_collects_everything_but_the_internal_vars() {
        let env = collect_launch_env([
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("SSL_CERT_FILE".to_string(), "/certs/ca.pem".to_string()),
            ("PA_MARKER".to_string(), "a-1".to_string()),
            (
                "PRIME_AGENT_INTERNAL_DAEMON_WORKER".to_string(),
                "1".to_string(),
            ),
            (
                "PRIME_AGENT_INTERNAL_DAEMON_WORKER_TOKEN".to_string(),
                "secret-token".to_string(),
            ),
            (
                "PRIME_AGENT_INTERNAL_".to_string(),
                "bare-prefix".to_string(),
            ),
        ]);
        assert_eq!(
            env,
            BTreeMap::from([
                ("PATH".to_string(), "/usr/bin".to_string()),
                ("SSL_CERT_FILE".to_string(), "/certs/ca.pem".to_string()),
                ("PA_MARKER".to_string(), "a-1".to_string()),
            ])
        );
    }
}
