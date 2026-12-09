use serde_json::Value;

use super::types::Settings;

const KNOWN_FIELDS: &[&str] = &[
    "onboardingShown",
    "onboardingCompleted",
    "defaultProvider",
    "defaultModel",
    "subagentDefaultModel",
    "updateChannel",
    "recentModels",
    "auxiliaryModel",
    "defaultThinkingLevel",
    "defaultServiceTier",
    "rlmMaxDepth",
    "idleEvictionMinutes",
    "transport",
    "steeringMode",
    "followUpMode",
    "theme",
    "compaction",
    "autoRefine",
    "harnessRefinements",
    "agentTraces",
    "factory",
    "telemetry",
    "branchSummary",
    "retry",
    "providerBackupModel",
    "imageModel",
    "decisionModel",
    "autonomous",
    "shellPath",
    "quietStartup",
    "shellCommandPrefix",
    "npmCommand",
    "mcpServers",
    "mcpCatalogSources",
    "packages",
    "skills",
    "prompts",
    "themes",
    "enableSkillCommands",
    "bundledSkills",
    "webSearchProvider",
    "enableBuiltinSkills",
    "terminal",
    "images",
    "allowedModels",
    "treeFilterMode",
    "chatDetail",
    "thinkingBudgets",
    "editorPaddingX",
    "autocompleteMaxVisible",
    "showHardwareCursor",
    "emojiShortcodes",
    "markdown",
    "warnings",
    "sessionDir",
    "requestTiming",
    "pythonCellTimeoutMs",
];

pub fn from_value_lenient(value: &Value) -> Settings {
    if let Ok(settings) = serde_json::from_value::<Settings>(value.clone()) {
        return settings;
    }
    let Some(obj) = value.as_object() else {
        return Settings::default();
    };
    let mut map = serde_json::Map::new();
    for (key, field) in obj {
        let mut single = serde_json::Map::new();
        single.insert(key.clone(), field.clone());
        let document = Value::Object(single);
        if let Ok(partial) = serde_json::from_value::<Settings>(document) {
            if KNOWN_FIELDS.contains(&key.as_str()) && partial.extra.contains_key(key) {
                continue;
            }
            let merged = serde_json::to_value(partial).unwrap_or_default();
            if let Some(merged_obj) = merged.as_object() {
                for (k, v) in merged_obj {
                    if v.is_null() {
                        continue;
                    }
                    map.insert(k.clone(), v.clone());
                }
            }
        }
    }
    serde_json::from_value::<Settings>(Value::Object(map)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_typed_fields_load_as_none() {
        let value: Value = serde_json::json!({
            "defaultProvider": 42,
            "steeringMode": "all",
            "recentModels": "not-an-array",
            "unknownKey": { "kept": true }
        });
        let settings = from_value_lenient(&value);
        assert_eq!(settings.default_provider, None);
        assert_eq!(
            settings.steering_mode,
            Some(super::super::types::QueueModeSetting::All)
        );
        assert_eq!(settings.recent_models, None);
        assert_eq!(
            settings.extra.get("unknownKey"),
            Some(&serde_json::json!({ "kept": true }))
        );
    }

    #[test]
    fn wrong_typed_python_cell_timeout_loads_as_unset() {
        let value: Value = serde_json::json!({
            "pythonCellTimeoutMs": "sixty seconds",
            "pythonCellTimeoutValid": 30_000
        });
        let settings = from_value_lenient(&value);
        assert_eq!(settings.python_cell_timeout_ms, None);
        assert!(
            !settings.extra.contains_key("pythonCellTimeoutMs"),
            "a wrong-typed known field never rides extra into a save"
        );
        assert_eq!(
            settings.extra.get("pythonCellTimeoutValid"),
            Some(&serde_json::json!(30_000)),
            "genuine unknown keys keep flowing through extra"
        );
    }

    #[test]
    fn clean_document_strict_parses() {
        let value: Value = serde_json::json!({ "theme": "prime", "rlmMaxDepth": 4 });
        let settings = from_value_lenient(&value);
        assert_eq!(settings.theme.as_deref(), Some("prime"));
        assert_eq!(settings.rlm_max_depth, Some(4));
    }

    #[test]
    fn removed_extensions_key_loads_gracefully() {
        let value: Value = serde_json::json!({
            "extensions": ["~/my-ext/index.ts"],
            "skills": ["~/my-skill"]
        });
        let settings = from_value_lenient(&value);
        assert_eq!(settings.skills, Some(vec!["~/my-skill".to_string()]));
        assert_eq!(
            settings.extra.get("extensions"),
            Some(&serde_json::json!(["~/my-ext/index.ts"])),
            "the dead key is preserved untouched in extra, never parsed"
        );
    }

    #[test]
    fn wrong_typed_request_timing_loads_as_none() {
        let value: Value = serde_json::json!({ "requestTiming": "yes" });
        let settings = from_value_lenient(&value);
        assert_eq!(settings.request_timing, None);
        assert!(
            settings.extra.get("requestTiming").is_none(),
            "the wrong-typed known field drops out entirely: {:?}",
            settings.extra
        );
        let settings = from_value_lenient(&serde_json::json!({ "requestTiming": true }));
        assert_eq!(settings.request_timing, Some(true));
    }
}
