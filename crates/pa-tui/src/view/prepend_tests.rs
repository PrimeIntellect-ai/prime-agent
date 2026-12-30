use super::*;
use crate::chat::{AssistantMessage, MessageBlock};
use crate::theme::{ColorMode, Theme};

fn view() -> AgentView {
    AgentView::new(Theme::builtin("prime", ColorMode::TrueColor))
}

fn assistant_entry(text: &str) -> ChatEntry {
    ChatEntry::Assistant(Box::new(AssistantMessage {
        blocks: vec![MessageBlock::Text(text.to_string())],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    }))
}

fn body(prefix: &str, index: usize) -> ChatEntry {
    assistant_entry(&format!(
        "{prefix} body {index} {}",
        "words ".repeat(index % 9)
    ))
}

fn frame_text(frame: &[crate::Line]) -> String {
    frame
        .iter()
        .map(|line| {
            line.iter()
                .map(|span| span.content.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn prepended_history_keeps_a_paused_tail_window() {
    let mut sparse = view();
    sparse.splash_suppressed = true;
    let mut full = view();
    full.sparse_enabled = false;
    full.splash_suppressed = true;
    let head: Vec<ChatEntry> = (0..120).map(|index| body("head", index)).collect();
    for entry in head.iter().cloned() {
        full.push_entry(entry);
    }
    for index in 0..300 {
        let entry = body("tail", index);
        sparse.push_entry(entry.clone());
        full.push_entry(entry);
    }
    let card = super::expansion::tests::finished_tool_card("card-b", "beta");
    sparse.push_entry(card.clone());
    full.push_entry(card);
    sparse.toggle_card_expansion(300);
    full.toggle_card_expansion(300 + head.len());

    sparse.render_frame(37, 24);
    full.render_frame(37, 24);
    sparse.scroll_by(-120);
    full.resolve_sparse_geometry();
    full.sparse_enabled = false;
    full.scroll_by(-120);
    full.resolve_sparse_geometry();
    full.sparse_enabled = false;
    assert_eq!(
        sparse.render_frame(37, 24),
        full.render_frame(37, 24),
        "the paused window matches the full rebuild before the prepend"
    );

    let mut dense = view();
    dense.splash_suppressed = true;
    for index in 0..300 {
        dense.push_entry(body("tail", index));
    }
    dense.push_entry(super::expansion::tests::finished_tool_card(
        "card-b", "beta",
    ));
    dense.toggle_card_expansion(300);
    dense.render_frame(37, 24);
    dense.scroll_by(-120);
    dense.resolve_sparse_geometry();
    dense.sparse_enabled = false;
    dense.prepend_entries((0..120).map(|index| body("head", index)).collect());
    assert_eq!(
        dense.render_frame(37, 24),
        full.render_frame(37, 24),
        "a resolved dense window keeps its content across the prepend"
    );

    sparse.prepend_entries(head);
    assert_eq!(
        sparse.render_frame(37, 24),
        full.render_frame(37, 24),
        "the paused window and the toggled card keep their content across the prepend"
    );

    sparse.scroll_to_top();
    full.scroll_to_top();
    full.sparse_window = None;
    full.resolve_sparse_geometry();
    full.sparse_enabled = false;
    assert_eq!(
        sparse.render_frame(37, 24),
        full.render_frame(37, 24),
        "the true top renders after the prepend"
    );
    assert!(
        frame_text(&sparse.render_frame(37, 24)).contains("head body 0"),
        "the prepended head's first row is reachable"
    );

    let mut empty = view();
    empty.render_frame(37, 24);
    empty.prepend_entries(vec![body("head", 0)]);
    assert_eq!(
        empty.chat_len(),
        1,
        "a prepend into an empty chat lands without a seam panic"
    );
}

#[test]
fn prepended_history_keeps_a_top_anchored_window() {
    let mut sparse = view();
    sparse.splash_suppressed = true;
    let head: Vec<ChatEntry> = (0..80).map(|index| body("head", index)).collect();
    sparse.push_entry(ChatEntry::User {
        text: "the tail opens\nwith a user row".to_string(),
    });
    for index in 0..200 {
        sparse.push_entry(body("tail", index));
    }
    sparse.render_frame(37, 24);
    sparse.scroll_to_top();
    let home = sparse.render_frame(37, 24);
    assert!(
        frame_text(&home).contains("the tail opens"),
        "the home window renders the tail's first row: {home:?}"
    );

    sparse.prepend_entries(head);
    assert_eq!(
        sparse.render_frame(37, 24),
        home,
        "the home window keeps its content across the prepend"
    );

    sparse.scroll_to_top();
    let true_top = frame_text(&sparse.render_frame(37, 24));
    assert!(
        true_top.contains("head body 0"),
        "the true top renders the head's first row: {true_top}"
    );
    assert!(
        !true_top.contains("the tail opens"),
        "the top row is the head's first row: {true_top}"
    );

    let mut tool_first = view();
    tool_first.splash_suppressed = true;
    let mut tool_head: Vec<ChatEntry> = (0..80).map(|index| body("head", index)).collect();
    tool_head.push(super::expansion::tests::finished_tool_card(
        "card-a", "alpha",
    ));
    tool_first.push_entry(super::expansion::tests::finished_tool_card(
        "card-b", "beta",
    ));
    for index in 0..200 {
        tool_first.push_entry(body("tail", index));
    }
    tool_first.render_frame(37, 24);
    tool_first.scroll_to_top();
    tool_first.scroll_by(2);
    let tool_home = tool_first.render_frame(37, 24);
    assert!(
        frame_text(&tool_home).contains("echo hi"),
        "the tool-first tail renders from its top: {tool_home:?}"
    );
    tool_first.prepend_entries(tool_head);
    assert_eq!(
        tool_first.render_frame(37, 24),
        tool_home,
        "a shrinking seam entry keeps the paused window's content"
    );
}

#[test]
fn prepended_history_keeps_a_paused_tool_after_hidden_entries() {
    let mut paused = view();
    paused.splash_suppressed = true;
    // Empty assistant entries occupy no rows, but make the visible tool a
    // later entry rather than the first entry handled by seam bookkeeping.
    for _ in 0..3 {
        paused.push_entry(assistant_entry(""));
    }
    paused.push_entry(super::expansion::tests::finished_tool_card(
        "visible-tool",
        "visible result",
    ));
    for index in 0..200 {
        paused.push_entry(body("tail", index));
    }
    paused.render_frame(37, 24);
    paused.scroll_to_top();
    paused.scroll_by(2);
    let before = paused.render_frame(37, 24);
    assert!(frame_text(&before).contains("echo hi"));

    paused.prepend_entries(vec![super::expansion::tests::finished_tool_card(
        "older-tool",
        "older result",
    )]);
    assert_eq!(
        paused.render_frame(37, 24),
        before,
        "removing a leading spacer must preserve the visible tool's content row"
    );
}

#[test]
fn spliced_rows_off_screen_keep_a_paused_window_through_a_geometry_resolve() {
    let mut sparse = view();
    sparse.splash_suppressed = true;
    for index in 0..300 {
        sparse.push_entry(body("row", index));
    }
    sparse.render_frame(37, 24);
    sparse.scroll_by(-120);
    let paused = sparse.render_frame(37, 24);
    let (first, last) = sparse.visible_entries().expect("visible entries");
    assert!(
        first > 40 && last + 20 < 300,
        "the window sits mid-transcript"
    );

    // Below the window: the evicted rows leave a status row in their place.
    let gap = ChatEntry::Status {
        text: "gap".to_string(),
        kind: crate::chat::StatusKind::Info,
    };
    sparse.replace_entries(last + 5..last + 15, vec![gap]);
    // Above the window: the oldest rows drop.
    sparse.drop_leading_entries(30);
    assert_eq!(
        sparse.render_frame(37, 24),
        paused,
        "the walked window keeps its rows"
    );
    sparse.resolve_sparse_geometry();
    sparse.sparse_enabled = false;
    assert_eq!(
        sparse.render_frame(37, 24),
        paused,
        "the exact geometry places the window on the same rows"
    );

    // A top-anchored window: rows dropped above it move its absolute offset.
    let mut top = view();
    top.splash_suppressed = true;
    for index in 0..300 {
        top.push_entry(body("row", index));
    }
    top.render_frame(37, 24);
    top.scroll_to_top();
    top.render_frame(37, 24);
    top.scroll_by(120);
    let paused = top.render_frame(37, 24);
    top.drop_leading_entries(30);
    assert_eq!(
        top.render_frame(37, 24),
        paused,
        "the walked window keeps its rows"
    );
    top.resolve_sparse_geometry();
    top.sparse_enabled = false;
    assert_eq!(
        top.render_frame(37, 24),
        paused,
        "the exact geometry places the top-anchored window on the same rows"
    );
}
