use super::saved::saved_session_wake_config;
use super::*;

/// The saved-session wake replays the row's delegation effort: a
/// revived child keeps its prompt layer instead of falling back to
/// the settings default (the pre-fix exposure).
#[test]
fn the_saved_session_wake_config_replays_the_effort() {
    let config = saved_session_wake_config(
        "/c",
        1,
        false,
        Some(pa_types::ai::SubagentEffort::Low),
        true,
        "/agent/sessions/parent.jsonl",
    );
    assert_eq!(config["subagentEffort"], json!("low"));
    assert_eq!(
        config["parentSessionPath"],
        json!("/agent/sessions/parent.jsonl")
    );
    // A row without the effort (a session that never pinned one) sends
    // no key: the revived child resolves the current settings default.
    let config = saved_session_wake_config("/c", 0, false, None, false, "");
    assert!(config.get("subagentEffort").is_none());
    assert!(config.get("parentSessionPath").is_none());
    // The parent edge stays child-gated.
    let config =
        saved_session_wake_config("/c", 0, false, None, false, "/agent/sessions/parent.jsonl");
    assert!(config.get("parentSessionPath").is_none());
}
