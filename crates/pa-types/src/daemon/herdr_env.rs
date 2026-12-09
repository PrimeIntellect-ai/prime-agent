use std::collections::BTreeMap;

pub const HERDR_CLIENT_ENV_KEYS: [&str; 7] = [
    "HERDR_ENV",
    "HERDR_PANE_ID",
    "HERDR_SOCKET_PATH",
    "HERDR_TAB_ID",
    "HERDR_WORKSPACE_ID",
    "HERDR_PI_IDLE_DEBOUNCE_MS",
    "HERDR_PI_RETRY_GRACE_MS",
];

#[must_use]
pub fn collect_client_env(source: impl Fn(&str) -> Option<String>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for key in HERDR_CLIENT_ENV_KEYS {
        if let Some(value) = source(key).filter(|value| !value.is_empty()) {
            env.insert(key.to_string(), value);
        }
    }
    env
}

#[must_use]
pub fn filter_client_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(key, value)| HERDR_CLIENT_ENV_KEYS.contains(&key.as_str()) && !value.is_empty())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_collects_only_the_allowlist() {
        let env = collect_client_env(|key| match key {
            "HERDR_ENV" => Some("1".to_string()),
            "HERDR_SOCKET_PATH" => Some("/tmp/herdr.sock".to_string()),
            "HERDR_PANE_ID" => Some("w1:payload".to_string()),
            "HERDR_TAB_ID" => Some("t1".to_string()),
            "HERDR_WORKSPACE_ID" => Some("ws1".to_string()),
            "HERDR_PI_IDLE_DEBOUNCE_MS" => Some("10".to_string()),
            "HERDR_PI_RETRY_GRACE_MS" => Some("30".to_string()),
            "SOMETHING_ELSE" => Some("never travels".to_string()),
            _ => None,
        });
        assert_eq!(
            env,
            BTreeMap::from([
                ("HERDR_ENV".to_string(), "1".to_string()),
                (
                    "HERDR_SOCKET_PATH".to_string(),
                    "/tmp/herdr.sock".to_string()
                ),
                ("HERDR_PANE_ID".to_string(), "w1:payload".to_string()),
                ("HERDR_TAB_ID".to_string(), "t1".to_string()),
                ("HERDR_WORKSPACE_ID".to_string(), "ws1".to_string()),
                ("HERDR_PI_IDLE_DEBOUNCE_MS".to_string(), "10".to_string()),
                ("HERDR_PI_RETRY_GRACE_MS".to_string(), "30".to_string()),
            ])
        );
    }

    #[test]
    fn the_client_skips_empty_values() {
        let env = collect_client_env(|key| match key {
            "HERDR_ENV" => Some("1".to_string()),
            "HERDR_PANE_ID" => Some(String::new()),
            _ => None,
        });
        assert_eq!(
            env,
            BTreeMap::from([("HERDR_ENV".to_string(), "1".to_string())])
        );
    }

    #[test]
    fn the_daemon_re_filters_to_the_allowlist() {
        let received = BTreeMap::from([
            ("HERDR_PANE_ID".to_string(), "w1:payload".to_string()),
            ("PRIME_API_KEY".to_string(), "leak".to_string()),
            ("HERDR_ENV".to_string(), String::new()),
            ("HERDR_PI_IDLE_DEBOUNCE_MS".to_string(), "10".to_string()),
            ("HERDR_PI_RETRY_GRACE_MS".to_string(), "30".to_string()),
        ]);
        assert_eq!(
            filter_client_env(&received),
            BTreeMap::from([
                ("HERDR_PANE_ID".to_string(), "w1:payload".to_string()),
                ("HERDR_PI_IDLE_DEBOUNCE_MS".to_string(), "10".to_string()),
                ("HERDR_PI_RETRY_GRACE_MS".to_string(), "30".to_string()),
            ])
        );
    }
}
