pub const BUILTIN_THEME_NAMES: [&str; 3] = ["prime", "dark", "light"];

pub const PRIME_THEME_JSON: &str = include_str!("../themes/prime.json");
pub const DARK_THEME_JSON: &str = include_str!("../themes/dark.json");
pub const LIGHT_THEME_JSON: &str = include_str!("../themes/light.json");

#[must_use]
pub fn builtin_theme_json(name: &str) -> Option<&'static str> {
    match name {
        "prime" => Some(PRIME_THEME_JSON),
        "dark" => Some(DARK_THEME_JSON),
        "light" => Some(LIGHT_THEME_JSON),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_theme_files_parse_and_match_their_names() {
        for name in BUILTIN_THEME_NAMES {
            let raw = builtin_theme_json(name).unwrap();
            let value: serde_json::Value = serde_json::from_str(raw).expect("valid JSON");
            assert_eq!(value["name"], *name);
            assert!(value["colors"].is_object(), "{name} has colors");
        }
    }
}
