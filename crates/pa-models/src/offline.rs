//! Offline mode (`PI_OFFLINE`): no network at all, serve cache/bundled/compiled.

/// Whether a raw `PI_OFFLINE` value enables offline mode.
///
/// Accepts `1`, `true`, `yes`, and `on` (trimmed, ASCII case-insensitive).
/// Unset, empty, `0`, `false`, `no`, `off`, and unrecognized values return `false`.
#[must_use]
pub fn is_offline_env_value(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        let normalized = raw.trim();
        normalized == "1"
            || normalized.eq_ignore_ascii_case("true")
            || normalized.eq_ignore_ascii_case("yes")
            || normalized.eq_ignore_ascii_case("on")
    })
}

/// Whether `PI_OFFLINE` disables network requests.
#[must_use]
pub fn is_catalog_offline() -> bool {
    is_offline_env_value(std::env::var("PI_OFFLINE").ok().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_offline_boolean_values() {
        for raw in [
            "1", "true", "TRUE", "yes", "YES", "on", "ON", " Yes ", " on\t",
        ] {
            assert!(
                is_offline_env_value(Some(raw)),
                "expected PI_OFFLINE={raw:?} to enable offline mode"
            );
        }
        assert!(!is_offline_env_value(None));
        for raw in [
            "", "   ", "0", "false", "FALSE", "no", "NO", "off", "OFF", "maybe", "2",
        ] {
            assert!(
                !is_offline_env_value(Some(raw)),
                "expected PI_OFFLINE={raw:?} to keep network enabled"
            );
        }
    }
}
