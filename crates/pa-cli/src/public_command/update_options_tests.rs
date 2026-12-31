use super::*;

fn parse(args: &[&str]) -> Option<crate::self_update::SelfUpdateOptions> {
    let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
    parse_update_options(&args)
}

/// The staged parse keeps its TS shape exactly.
#[test]
fn the_bare_and_check_invocations_short_circuit_the_staged_parse() {
    let check = ["--check"];
    let version = ["--version"];
    for args in [&check, &version] {
        let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
        // The staged parse rejects the new flag: only the dispatch accepts it.
        assert!(parse_update_options(&args).is_none(), "{args:?}");
    }
    // The staged flags still parse (the managed-install flow keeps its surface).
    assert!(parse(&["--force"]).is_some());
}

#[test]
fn check_combines_with_one_channel_flag() {
    use pa_core::update::version::UpdateChannel;
    let channel = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
        check_invocation(&args).map(|options| options.channel)
    };
    assert_eq!(channel(&["--check"]), Some(None));
    assert_eq!(
        channel(&["--nightly", "--version"]),
        Some(Some(UpdateChannel::Nightly))
    );
    assert_eq!(
        channel(&["--check", "--stable"]),
        Some(Some(UpdateChannel::Stable))
    );
    assert_eq!(channel(&[]), None);
    assert_eq!(channel(&["--nightly"]), None);
    assert_eq!(channel(&["--check", "--nightly", "--stable"]), None);
    assert_eq!(channel(&["--check", "--force"]), None);
    assert_eq!(channel(&["--check", "--rollback"]), None);
}

#[test]
fn invalid_restart_coordinator_preserves_the_failure_exit_code() {
    let args = vec![
        "update".to_string(),
        DAEMON_UPDATE_RESTART_COORDINATOR_FLAG.to_string(),
    ];
    let result = handle_public_command(&args);
    assert!(result.handled);
    assert_eq!(result.exit_code, Some(1));
}

#[test]
fn parses_the_ts_booleans() {
    let invocation = parse(&["--force"]).unwrap();
    assert!(invocation.force && !invocation.rollback);
    assert_eq!(invocation.channel, None);
    assert_eq!(invocation.archive, None);
    let invocation = parse(&["--nightly"]).unwrap();
    assert_eq!(
        invocation.channel,
        Some(pa_core::update::version::UpdateChannel::Nightly)
    );
    assert!(parse(&["--nightly", "--stable"]).is_none());
    assert!(parse(&["--unknown"]).is_none());
}

#[test]
fn parses_the_direct_install_pair() {
    let invocation = parse(&[
        "--archive",
        "/tmp/payload",
        "--source",
        "https://example.com",
    ])
    .unwrap();
    assert_eq!(
        invocation.archive,
        Some(std::path::PathBuf::from("/tmp/payload"))
    );
    assert_eq!(invocation.source.as_deref(), Some("https://example.com"));
    // An installer install takes the archive alone (the managed flow's
    // --source requirement is checked once the install type is known).
    let invocation = parse(&["--archive", "/tmp/payload"]).unwrap();
    assert_eq!(invocation.source, None);
    // The source must be an https URL and must not appear alone.
    assert!(parse(&[
        "--archive",
        "/tmp/payload",
        "--source",
        "file:///tmp/payload"
    ])
    .is_none());
    assert!(parse(&[
        "--archive",
        "/tmp/payload",
        "--source",
        "http://mirror.example.com"
    ])
    .is_none());
    assert!(parse(&["--source", "https://example.com"]).is_none());
    // The direct install is exclusive with the channel and rollback.
    assert!(parse(&[
        "--archive",
        "/tmp/payload",
        "--source",
        "https://example.com",
        "--nightly"
    ])
    .is_none());
    assert!(parse(&[
        "--archive",
        "/tmp/payload",
        "--source",
        "https://example.com",
        "--rollback"
    ])
    .is_none());
    // A missing value fails.
    assert!(parse(&["--archive"]).is_none());
    assert!(parse(&["--archive", "--source"]).is_none());
}
