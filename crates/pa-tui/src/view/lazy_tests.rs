use super::*;
use crate::chat::{ChatEntry, StatusKind, WorkingState};
use crate::theme::{ColorMode, Theme};

fn view() -> AgentView {
    AgentView::new(Theme::builtin("prime", ColorMode::TrueColor))
}

fn filled(turns: usize) -> AgentView {
    let mut view = view();
    for index in 0..turns {
        view.push_entry(ChatEntry::Status {
            text: format!("row {index}"),
            kind: StatusKind::Info,
        });
    }
    view.working = Some(WorkingState {
        activity: "Thinking",
        message: None,
        download: true,
        tokens: 3,
        elapsed_secs: 0,
    });
    view
}

fn text_of(frame: &[Line]) -> Vec<String> {
    frame
        .iter()
        .map(|line| line.iter().map(|span| span.content.as_str()).collect())
        .collect()
}

fn reset_section_counters() {
    SPLASH_RENDERS.with(|count| count.set(0));
    TAIL_RENDERS.with(|count| count.set(0));
}

#[test]
fn mid_transcript_scroll_frames_render_neither_end_section() {
    let mut sparse = filled(400);
    let mut full = filled(400);
    sparse.render_frame(37, 24);
    full.sparse_enabled = false;
    full.render_frame(37, 24);
    sparse.scroll_by(-60);
    sparse.render_frame(37, 24);
    full.resolve_sparse_geometry();
    full.scroll_by(-63);
    full.resolve_sparse_geometry();
    full.sparse_enabled = false;
    sparse.scroll_by(-3);
    reset_section_counters();
    let frame = sparse.render_frame(37, 24);
    assert_eq!(SPLASH_RENDERS.with(std::cell::Cell::get), 0);
    assert_eq!(TAIL_RENDERS.with(std::cell::Cell::get), 0);
    assert_eq!(frame, full.render_frame(37, 24));
}

#[test]
fn suspend_flush_keeps_the_following_viewport_on_new_output() {
    let mut view = view();
    for index in 0..400 {
        view.push_entry(ChatEntry::Status {
            text: format!("row {index}"),
            kind: StatusKind::Info,
        });
    }
    view.render_frame(37, 24);
    let mut sink: Vec<u8> = Vec::new();
    view.stream_flush_to(&mut sink, 37, 24)
        .expect("the suspend flush streams");
    view.push_entry(ChatEntry::Status {
        text: "post-resume reply".to_string(),
        kind: StatusKind::Info,
    });
    let rows = text_of(&view.render_frame(37, 24));
    assert!(
        rows.iter().any(|row| row.contains("post-resume reply")),
        "the resumed viewport follows the new entry: {rows:?}"
    );
}

#[test]
fn frames_render_an_end_section_only_when_the_window_reaches_it() {
    let mut view = filled(400);
    view.render_frame(37, 24);
    view.scroll_to_top();
    reset_section_counters();
    let top = view.render_frame(37, 24);
    assert_eq!(SPLASH_RENDERS.with(std::cell::Cell::get), 1);
    assert_eq!(TAIL_RENDERS.with(std::cell::Cell::get), 0);
    let rows = text_of(&top);
    assert!(rows.iter().any(|row| row.contains("prime agent")));
    assert!(!rows.iter().any(|row| row.contains("Thinking")));
    view.scroll_to_bottom();
    reset_section_counters();
    let tail = view.render_frame(37, 24);
    assert_eq!(SPLASH_RENDERS.with(std::cell::Cell::get), 0);
    assert_eq!(TAIL_RENDERS.with(std::cell::Cell::get), 1);
    let rows = text_of(&tail);
    assert!(rows.iter().any(|row| row.contains("Thinking")));
}
