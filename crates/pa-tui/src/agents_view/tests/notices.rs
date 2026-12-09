use super::*;

fn mode_with_notice(notice: &str) -> AgentsViewMode {
    let mut mode = AgentsViewMode::new(AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "prime".to_string(),
        theme_context: crate::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: Some(notice.to_string()),
        keybindings: crate::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        create_config: serde_json::json!({}),
    });
    mode.rebuild_rows();
    mode
}

#[test]
fn a_multiline_refusal_notice_renders_as_a_dismissible_panel() {
    let refusal = "This session is currently open in another Rust build of Prime Agent \
(active in 6b558be357e3) — another daemon or window of this product holds the file's \
runtime lease.\n\n• Continue where you left off:\n  prime-agent --daemon-socket \
<socket> --resume 'sess-1'\n  (<socket> is that instance's daemon socket, from the \
shell where you started it — that daemon owns this session)\n\n• Take over on this \
daemon:\n  kill 4242 # the holder is prime-agent\n  Then retry — the file unlocks when \
the holder exits.";
    let render = |mode: &mut AgentsViewMode| {
        let (lines, _) = mode.render_frame(120, 40);
        lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|span| span.content.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut mode = mode_with_notice(refusal);
    let shown = render(&mut mode);
    for way_out in [
        "Continue where you left off",
        "--daemon-socket <socket> --resume 'sess-1'",
        "Take over on this daemon",
        "kill 4242 # the holder is prime-agent",
    ] {
        assert!(
            shown.contains(way_out),
            "the panel shows {way_out:?} in full:\n{shown}"
        );
    }
    mode.handle_key("down");
    let dismissed = render(&mut mode);
    assert!(
        !dismissed.contains("Take over on this daemon"),
        "the panel leaves the frame on any key:\n{dismissed}"
    );
}

#[test]
fn a_single_line_notice_keeps_the_status_line() {
    let mode = mode_with_notice("Saved sessions unavailable: no such directory");
    assert!(mode.notice.is_none());
    assert_eq!(
        mode.status_text(),
        Some("Saved sessions unavailable: no such directory")
    );
}

#[test]
fn the_status_line_carries_its_tone() {
    let mut mode = mode_with_parent_and_child();
    mode.set_status("Renamed to new");
    assert_eq!(
        mode.status.as_ref().map(Status::tone),
        Some(StatusTone::Muted)
    );
    mode.set_status("Failed to rename agent: nope");
    assert_eq!(
        mode.status.as_ref().map(Status::tone),
        Some(StatusTone::Error)
    );
    mode.set_status_tone("Saved sessions\n   unavailable", StatusTone::Error);
    assert_eq!(mode.status_text(), Some("Saved sessions unavailable"));
    assert_eq!(
        mode.status.as_ref().map(Status::tone),
        Some(StatusTone::Error)
    );
    mode.set_status("Renaming agent...");
    let span = mode
        .render_hints(120, None)
        .last()
        .expect("the status span")
        .clone();
    assert_eq!(span.content, "Renaming agent...");
    assert_eq!(span.style, mode.theme.fg_style(StatusTone::Muted.color()));
    mode.set_status_tone("Saved sessions unavailable: gone", StatusTone::Error);
    let span = mode
        .render_hints(120, None)
        .last()
        .expect("the status span")
        .clone();
    assert_eq!(span.style, mode.theme.fg_style(StatusTone::Error.color()));
}

#[test]
fn the_status_expires_through_the_loop_deadline() {
    let mut mode = mode_with_parent_and_child();
    mode.set_status("Reply sent");
    let now = std::time::Instant::now();
    assert!(
        mode.status_expiry(now).is_some(),
        "a fresh line arms its timer"
    );
    assert!(
        !mode.expire_status(now),
        "before the deadline the line holds"
    );
    assert_eq!(mode.status_text(), Some("Reply sent"));
    let after = now + std::time::Duration::from_millis(4500);
    assert!(mode.status_expiry(after).is_none(), "the deadline passed");
    assert!(mode.expire_status(after), "the expired line clears");
    assert_eq!(mode.status_text(), None, "the cleared line renders nothing");
    mode.set_status("Reply sent again");
    assert!(
        !mode.expire_status(after),
        "the replacement keeps its own new window"
    );
    assert_eq!(mode.status_text(), Some("Reply sent again"));
}
