use super::prompt_may_have_been_sent;

#[test]
fn distinguishes_ambiguous_delivery_from_definitive_failure() {
    for message in [
        "the daemon connection closed",
        "the session connection closed",
        "Connection to the Prime Agent daemon closed. Socket: fixture.",
        "Timed out after 100ms waiting for the Prime Agent daemon response",
    ] {
        assert!(prompt_may_have_been_sent(&anyhow::anyhow!(message)));
    }
    assert!(!prompt_may_have_been_sent(&anyhow::anyhow!(
        "the daemon connection is closed"
    )));
    let refusal = crate::daemon_client::RequestRejected {
        command: "prompt".to_string(),
        message: "the daemon connection closed".to_string(),
        error_info: None,
    };
    assert!(!prompt_may_have_been_sent(&anyhow::Error::new(refusal)));
}
