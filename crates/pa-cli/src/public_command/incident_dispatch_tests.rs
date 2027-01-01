use super::*;

fn args(values: &[&str]) -> Vec<String> {
    values
        .iter()
        .map(std::string::ToString::to_string)
        .collect()
}

#[test]
fn routes_the_incident_command_with_parsed_window_options() {
    // The routed dispatch parses the options, resolves the window once, and
    // runs the command; a routed run never fails with a usage error.
    let result = handle_public_command(&args(&[
        "incident",
        "--since",
        "20:02",
        "--until=21:00",
        "--session",
        "abc",
    ]));
    assert!(result.handled);
    assert_eq!(result.exit_code, None);
    assert!(result.args.is_empty());
}

#[test]
fn rejects_unknown_incident_options_with_usage_guidance() {
    let result = handle_public_command(&args(&["incident", "--json"]));
    assert!(result.handled);
    assert_eq!(result.exit_code, Some(1));
}

#[test]
fn rejects_an_unordered_incident_window_with_usage_guidance() {
    let result = handle_public_command(&args(&[
        "incident",
        "--since",
        "2026-09-10T20:30",
        "--until",
        "2026-09-10T20:00",
    ]));
    assert!(result.handled);
    assert_eq!(result.exit_code, Some(1));
}

#[test]
fn rejects_a_bad_incident_time_with_usage_guidance() {
    let result = handle_public_command(&args(&["incident", "--since", "yesterday"]));
    assert!(result.handled);
    assert_eq!(result.exit_code, Some(1));
}

#[test]
fn shows_incident_in_the_top_level_command_list() {
    assert!(format_top_level_help().contains("incident"));
}

#[test]
fn the_incident_help_matches_the_ts_spec() {
    let help = format_command_help(&["incident"]).expect("the incident spec");
    assert!(
        help.contains("Reconstruct a daemon incident from its logs"),
        "{help}"
    );
    assert!(
        help.contains(
            "--since <time>  Window start (ISO date/time, date, or HH:MM today; default: 24h ago)"
        ),
        "{help}"
    );
    assert!(
        help.contains("Times without a timezone are read as UTC"),
        "{help}"
    );
}
