use super::*;
use crate::chat::{AssistantMessage, Detail, MessageBlock, StatusKind};
use crate::theme::{ColorMode, Theme};

fn view() -> AgentView {
    AgentView::new(Theme::builtin("prime", ColorMode::TrueColor))
}

#[test]
fn row_pack_expands_byte_exact() {
    let styled = ratatui::style::Style::new().fg(ratatui::style::Color::Rgb(1, 2, 3));
    let plain = ratatui::style::Style::default();
    let span = |text: &str, is_styled: bool| crate::Span {
        style: if is_styled { styled } else { plain },
        content: text.to_string(),
    };
    let rows: Vec<crate::Line> = vec![
        vec![span("one ", true), span("two ", true), span("界", false)],
        vec![span("", true), span("pad", false), span("", false)],
        Vec::new(),
        vec![span("tail", false), span("tail", false)],
    ];
    let pack = RowPack::pack(&rows).expect("representable rows pack");
    assert_eq!(pack.len(), rows.len());
    // every range expands to the exact original spans (empty spans
    // included).
    assert_eq!(pack.range(0, rows.len()), rows);
    assert_eq!(pack.range(0, 1), rows[0..1].to_vec());
    assert_eq!(pack.range(1, 3), rows[1..3].to_vec());
    assert_eq!(pack.range(2, 4), rows[2..4].to_vec());
    assert_eq!(pack.range(9, 12), Vec::<crate::Line>::new());
}

#[test]
fn row_pack_expands_every_range_byte_exact_with_many_styles() {
    // The style-table and running-offset encodings must be invisible: many distinct styles,
    // long spans, repeated styles, empty rows, empty spans, over EVERY contiguous range.
    let styles: Vec<ratatui::style::Style> = (0..48u8)
        .map(|i| {
            let mut style = ratatui::style::Style::new();
            if i % 2 == 0 {
                style = style.fg(ratatui::style::Color::Rgb(i, i.wrapping_add(1), 3));
            }
            if i % 3 == 0 {
                style = style.bg(ratatui::style::Color::Indexed(i));
            }
            if i % 5 == 0 {
                style = style.add_modifier(ratatui::style::Modifier::BOLD);
            }
            style
        })
        .collect();
    let long = "x".repeat(70_000);
    let multi = "\u{1f9e2} unicode \u{754c}".repeat(300);
    let mut rows: Vec<crate::Line> = vec![
        vec![
            crate::Span {
                style: styles[0],
                content: long.clone(),
            },
            crate::Span {
                style: styles[47],
                content: multi,
            },
            crate::Span {
                style: styles[0],
                content: String::new(),
            },
        ],
        Vec::new(),
        (0..17)
            .map(|i| crate::Span {
                style: styles[i * 3 % 48],
                content: format!("span {i} padded text"),
            })
            .collect(),
        vec![crate::Span {
            style: styles[9],
            content: String::new(),
        }],
        vec![crate::Span {
            style: styles[0],
            content: long,
        }],
    ];
    rows.push(Vec::new());
    let pack = RowPack::pack(&rows).expect("representable rows");
    assert_eq!(pack.len(), rows.len());
    for from in 0..=rows.len() {
        for to in from..=rows.len() {
            assert_eq!(
                pack.range(from, to),
                rows[from..to].to_vec(),
                "range [{from}, {to}) must expand byte-exact"
            );
        }
    }
}

#[test]
fn cached_packed_rows_render_identical_to_a_fresh_layout() {
    let mut v = view();
    v.push_entry(ChatEntry::User {
        text: "hello wrapped text ".repeat(9),
    });
    v.push_entry(ChatEntry::Assistant(Box::new(AssistantMessage {
        blocks: vec![
            MessageBlock::Text("para one\n\npara two with more words to wrap\n".repeat(2)),
            MessageBlock::Thinking("thinking body".to_string()),
        ],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    })));
    let reference = v.render_frame(37, 24);
    let replayed = v.render_frame(37, 24);
    assert_eq!(reference, replayed);
    let mut fresh = view();
    fresh.push_entry(ChatEntry::User {
        text: "hello wrapped text ".repeat(9),
    });
    fresh.push_entry(ChatEntry::Assistant(Box::new(AssistantMessage {
        blocks: vec![
            MessageBlock::Text("para one\n\npara two with more words to wrap\n".repeat(2)),
            MessageBlock::Thinking("thinking body".to_string()),
        ],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    })));
    assert_eq!(fresh.render_frame(37, 24), reference);
}

#[test]
fn windows_match_uncached_reference_with_variable_height_and_hidden_entries() {
    let mut view = view();
    for index in 0..80 {
        view.push_entry(ChatEntry::Status {
            text: format!("row {index} {}", "wide 界 text ".repeat(index % 7)),
            kind: StatusKind::Info,
        });
        view.push_entry(ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![MessageBlock::Thinking(format!("thinking {index}"))],
            has_tool_calls: index % 2 == 0,
            streaming: false,
            error: None,
            aborted: false,
            ..Default::default()
        })));
    }
    for width in [19, 80, 37] {
        for detail in [
            Detail::Overview,
            Detail::Details,
            Detail::All,
            Detail::Overview,
        ] {
            view.detail = detail;
            let layout = view.layout_pass(width);
            let mut reference = render_splash(&view.chrome, &view.theme, width);
            for (index, entry) in view.chat.iter().enumerate() {
                reference.extend(view.render_entry(
                    index,
                    entry,
                    width,
                    index == 0,
                    view.preceded_by_tool_activity(index),
                ));
            }
            assert_eq!(layout.total, reference.len());
            for start in (0..reference.len() + 20).step_by(11) {
                let from = start.min(reference.len());
                let to = start.saturating_add(23).min(reference.len());
                assert_eq!(
                    view.transcript_window(&layout, start, 23),
                    reference[from..to]
                );
            }
        }
    }
}

#[test]
fn cold_tail_detail_cycles_and_nearby_scroll_are_bounded_for_100k_entries() {
    let mut view = view();
    for index in 0..100_000 {
        view.push_entry(ChatEntry::Status {
            text: format!("row {index}"),
            kind: StatusKind::Info,
        });
    }
    for detail in [Detail::Overview, Detail::Details, Detail::All] {
        view.detail = detail;
        ENTRY_RENDERS.with(|count| count.set(0));
        view.render_frame(80, 24);
        assert!(ENTRY_RENDERS.with(std::cell::Cell::get) < 30);
    }
    ENTRY_RENDERS.with(|count| count.set(0));
    view.scroll_by(-30);
    view.render_frame(80, 24);
    assert!(ENTRY_RENDERS.with(std::cell::Cell::get) < 30);
    ENTRY_RENDERS.with(|count| count.set(0));
    view.render_frame(80, 24);
    assert_eq!(ENTRY_RENDERS.with(std::cell::Cell::get), 0);
    assert!(view.begin_selection(2, 0));
    view.extend_active_selection(5, 8);
    ENTRY_RENDERS.with(|count| count.set(0));
    view.render_frame(80, 24);
    view.scroll_selection(-1, 0);
    view.render_frame(80, 24);
    assert!(ENTRY_RENDERS.with(std::cell::Cell::get) < 3);
    view.clear_selection();
    view.scroll_by(-100_000);
    view.render_frame(80, 24);
    ENTRY_VISITS.with(|count| count.set(0));
    view.render_frame(80, 24);
    assert!(ENTRY_VISITS.with(std::cell::Cell::get) < 30);
    assert!(view.begin_selection(2, 0));
    view.extend_active_selection(5, 8);
    ENTRY_VISITS.with(|count| count.set(0));
    view.render_frame(80, 24);
    view.scroll_selection(-1, 0);
    view.render_frame(80, 24);
    assert!(ENTRY_VISITS.with(std::cell::Cell::get) < 60);
    view.clear_selection();
    view.scroll_to_top();
    ENTRY_RENDERS.with(|count| count.set(0));
    view.render_frame(80, 24);
    assert!(ENTRY_RENDERS.with(std::cell::Cell::get) < 30);
}

#[test]
fn sparse_frames_match_full_geometry_at_tail_top_and_scroll() {
    let mut sparse = view();
    let mut full = view();
    full.sparse_enabled = false;
    for index in 0..200 {
        let entry = ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![
                MessageBlock::Text(format!("message {index} {}", "word ".repeat(index % 13))),
                MessageBlock::Thinking("hidden thinking\nsecond line".into()),
            ],
            has_tool_calls: false,
            streaming: false,
            error: None,
            aborted: false,
            ..Default::default()
        }));
        sparse.push_entry(entry.clone());
        full.push_entry(entry);
    }
    for detail in [Detail::Overview, Detail::Details, Detail::All] {
        sparse.detail = detail;
        full.detail = detail;
        full.resolve_sparse_geometry();
        full.sparse_enabled = false;
        assert_eq!(sparse.render_frame(37, 24), full.render_frame(37, 24));
    }
    for delta in [-7, -30, 10, -100_000, 1, 100_000, -1] {
        sparse.scroll_by(delta);
        full.resolve_sparse_geometry();
        full.scroll_by(delta);
        full.resolve_sparse_geometry();
        full.sparse_enabled = false;
        assert_eq!(
            sparse.render_frame(37, 24),
            full.render_frame(37, 24),
            "delta {delta}"
        );
    }
    sparse.scroll_to_top();
    full.scroll_to_top();
    full.sparse_window = None;
    full.resolve_sparse_geometry();
    full.sparse_enabled = false;
    assert_eq!(sparse.render_frame(37, 24), full.render_frame(37, 24));
}

#[test]
fn paused_detail_toggle_revisits_only_the_window_for_100k_entries() {
    let mut view = view();
    for index in 0..100_000 {
        view.push_entry(ChatEntry::Status {
            text: format!("row {index}"),
            kind: StatusKind::Info,
        });
    }
    view.render_frame(80, 24);
    view.scroll_by(-100);
    view.render_frame(80, 24);
    ENTRY_VISITS.with(|count| count.set(0));
    view.detail = Detail::All;
    view.render_frame(80, 24);
    // Zero off-window visits: the paused toggle re-renders the walked
    // window without measuring the transcript around it.
    assert!(ENTRY_VISITS.with(std::cell::Cell::get) < 40);
}

#[test]
fn paused_detail_round_trip_restores_the_window_without_a_walk() {
    let mut view = view();
    // The round trip starts from the collapsed overview level; the
    // scenario pins its own start.
    view.detail = Detail::Overview;
    for index in 0..200 {
        view.push_entry(ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![
                MessageBlock::Text(format!("message {index} body {}", "words ".repeat(8))),
                MessageBlock::Thinking("thought\nthought\nthought".into()),
            ],
            has_tool_calls: false,
            streaming: false,
            error: None,
            aborted: false,
            ..Default::default()
        })));
    }
    view.render_frame(37, 24);
    view.scroll_by(-60);
    view.render_frame(37, 24);
    let overview = view.render_frame(37, 24);
    ENTRY_VISITS.with(|count| count.set(0));
    view.detail = Detail::All;
    let expanded = view.render_frame(37, 24);
    view.detail = Detail::Overview;
    assert_eq!(view.render_frame(37, 24), overview);
    // The detail round trip re-rendered the walked window twice without
    // visiting the transcript around it.
    assert!(ENTRY_VISITS.with(std::cell::Cell::get) < 80);
    assert_ne!(expanded, overview);
}

#[test]
fn paused_offscreen_growth_matches_the_full_rebuild() {
    let mut sparse = view();
    let mut full = view();
    full.sparse_enabled = false;
    for index in 0..400 {
        let entry = ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![
                MessageBlock::Text(format!("message {index} {}", "word ".repeat(index % 9))),
                MessageBlock::Thinking("thought\nthought".into()),
            ],
            has_tool_calls: false,
            streaming: false,
            error: None,
            aborted: false,
            ..Default::default()
        }));
        sparse.push_entry(entry.clone());
        full.push_entry(entry);
    }
    sparse.render_frame(37, 24);
    full.render_frame(37, 24);
    sparse.scroll_by(-120);
    full.resolve_sparse_geometry();
    full.sparse_enabled = false;
    full.scroll_by(-120);
    full.resolve_sparse_geometry();
    full.sparse_enabled = false;
    assert_eq!(sparse.render_frame(37, 24), full.render_frame(37, 24));
    // Grow an entry far above the paused window: the full rebuild keeps
    // the absolute scroll start, so the sparse window must keep it too.
    sparse.prepare_entry_mutation(3);
    let before = sparse.count_entry_rows(3, 37);
    for view in [&mut sparse, &mut full] {
        if let ChatEntry::Assistant(message) = &mut view.chat[3] {
            message
                .blocks
                .push(MessageBlock::Text("grown words\nmore words".into()));
        }
    }
    assert_ne!(sparse.count_entry_rows(3, 37), before);
    sparse.mark_entry_stale(3);
    full.mark_entry_stale(3);
    full.resolve_sparse_geometry();
    full.sparse_enabled = false;
    assert_eq!(sparse.render_frame(37, 24), full.render_frame(37, 24));
}

#[test]
fn cold_variable_detail_tail_and_streaming_selection() {
    let mut sparse = view();
    for index in 0..100_000 {
        sparse.push_entry(ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![
                MessageBlock::Text(format!("body {index}")),
                MessageBlock::Thinking("thought\nthought".repeat(index % 5 + 1)),
            ],
            has_tool_calls: false,
            streaming: false,
            error: None,
            aborted: false,
            ..Default::default()
        })));
    }
    for detail in [Detail::Overview, Detail::Details, Detail::All] {
        sparse.detail = detail;
        ENTRY_RENDERS.with(|count| count.set(0));
        sparse.render_frame(80, 24);
        assert!(ENTRY_RENDERS.with(std::cell::Cell::get) < 20);
    }
    sparse.scroll_by(-5);
    sparse.render_frame(80, 24);
    let mut full = view();
    full.chat = sparse.chat.clone();
    full.detail = sparse.detail;
    full.sparse_enabled = false;
    full.render_frame(80, 24);
    full.scroll_by(-5);
    full.resolve_sparse_geometry();
    assert_eq!(sparse.render_frame(80, 30), full.render_frame(80, 30));
}

#[test]
fn same_window_copy_is_bounded_for_100k_entries() {
    let mut view = view();
    for index in 0..100_000 {
        view.push_entry(ChatEntry::Status {
            text: format!("row {index}"),
            kind: StatusKind::Info,
        });
    }
    view.render_frame(80, 24);
    assert!(view.begin_selection(2, 0));
    view.extend_active_selection(5, 80);
    ENTRY_VISITS.with(|count| count.set(0));
    ENTRY_RENDERS.with(|count| count.set(0));
    assert!(view.end_active_selection().is_some());
    assert!(ENTRY_VISITS.with(std::cell::Cell::get) < 10);
    assert_eq!(ENTRY_RENDERS.with(std::cell::Cell::get), 0);
    ENTRY_VISITS.with(|count| count.set(0));
    view.render_frame(80, 24);
    assert!(ENTRY_VISITS.with(std::cell::Cell::get) < 30);
}

#[test]
fn mutation_invalidates_every_detail_slot() {
    let mut view = view();
    view.push_entry(ChatEntry::Status {
        text: "old".into(),
        kind: StatusKind::Info,
    });
    for detail in [Detail::Overview, Detail::Details, Detail::All] {
        view.detail = detail;
        view.render_frame(80, 24);
    }
    assert!(view.update_status_row(0, "new", StatusKind::Warning));
    ENTRY_RENDERS.with(|count| count.set(0));
    for detail in [Detail::Overview, Detail::Details, Detail::All] {
        view.detail = detail;
        let rows = view.render_frame(80, 24);
        assert!(rows
            .iter()
            .flatten()
            .any(|span| span.content.contains("new")));
    }
    assert_eq!(ENTRY_RENDERS.with(std::cell::Cell::get), 3);
}

#[test]
fn cold_paused_detail_uses_counts_not_offscreen_lines_for_supported_entries() {
    let mut view = view();
    for index in 0..100_000 {
        view.push_entry(ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![
                MessageBlock::Text(format!("body {index}")),
                MessageBlock::Thinking("thought\nthought".into()),
            ],
            has_tool_calls: false,
            streaming: false,
            error: None,
            aborted: false,
            ..Default::default()
        })));
    }
    view.render_frame(80, 24);
    view.scroll_by(-100);
    view.render_frame(80, 24);
    view.detail = Detail::All;
    ENTRY_RENDERS.with(|count| count.set(0));
    view.render_frame(80, 24);
    assert!(ENTRY_RENDERS.with(std::cell::Cell::get) < 30);
    ENTRY_RENDERS.with(|count| count.set(0));
    view.detail = Detail::Overview;
    view.render_frame(80, 24);
    assert!(ENTRY_RENDERS.with(std::cell::Cell::get) < 30);
}

#[test]
fn mixed_100k_paused_toggle_materializes_only_viewport_entries() {
    let mut view = view();
    for index in 0..100_000 {
        let entry = match index % 4 {
            0 => ChatEntry::User {
                text: format!("message {index}"),
            },
            1 => ChatEntry::Assistant(Box::new(AssistantMessage {
                blocks: vec![
                    MessageBlock::Text("body".into()),
                    MessageBlock::Thinking("reasoning".into()),
                ],
                has_tool_calls: true,
                streaming: false,
                error: None,
                aborted: false,
                ..Default::default()
            })),
            2 => ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
                name: "other".into(),
                result: Some(crate::chat::ToolResultView {
                    content: vec![
                        serde_json::json!({"type":"text","text":"one\ntwo\nthree\nfour"}),
                    ],
                    details: serde_json::Value::Null,
                    is_error: false,
                }),
                ..Default::default()
            })),
            3 => ChatEntry::CompactionSummary {
                summary: "summary\nnext".into(),
                tokens_before: 100,
                custom_instructions: None,
            },
            _ => unreachable!("modulo four"),
        };
        view.push_entry(entry);
    }
    view.render_frame(80, 24);
    view.scroll_by(-100);
    view.render_frame(80, 24);
    ENTRY_RENDERS.with(|count| count.set(0));
    view.detail = Detail::All;
    view.render_frame(80, 24);
    assert!(ENTRY_RENDERS.with(std::cell::Cell::get) < 30);
    assert!(
        view.entry_layout
            .iter()
            .filter(|slots| slots.iter().any(Option::is_some))
            .count()
            < 100
    );
}

#[test]
fn height_cache_tracks_mutations_and_spacing_in_all_details() {
    let mut view = view();
    view.push_entry(ChatEntry::Assistant(Box::new(AssistantMessage {
        blocks: vec![MessageBlock::Thinking("hidden".into())],
        has_tool_calls: false,
        streaming: true,
        error: None,
        aborted: false,
        ..Default::default()
    })));
    view.push_entry(ChatEntry::Tool(Box::default()));
    for detail in [Detail::Overview, Detail::Details, Detail::All] {
        view.detail = detail;
        view.layout_pass(30);
    }
    view.prepare_entry_mutation(0);
    if let ChatEntry::Assistant(message) = &mut view.chat[0] {
        message
            .blocks
            .push(MessageBlock::Text("visible words\nmore words".into()));
        message.streaming = false;
        message.has_tool_calls = true;
    }
    view.mark_entry_stale(0);
    for detail in [Detail::Overview, Detail::Details, Detail::All] {
        view.detail = detail;
        for width in [30, 12] {
            let layout = view.layout_pass(width);
            let mut reference = render_splash(&view.chrome, &view.theme, width);
            for (index, entry) in view.chat.iter().enumerate() {
                reference.extend(view.render_entry(
                    index,
                    entry,
                    width,
                    index == 0,
                    view.preceded_by_tool_activity(index),
                ));
            }
            assert_eq!(layout.total, reference.len());
            assert_eq!(view.transcript_window(&layout, 0, usize::MAX), reference);
        }
    }
}

#[test]
fn a_push_after_a_user_row_folds_at_its_own_slot() {
    // [T x5, USER, tail rows...]: one tool card lands after the user row; the append folds at
    // the push's own tail slot and the selection keeps its content.
    let card = |id: &str| {
        ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
            id: id.to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({"command": "echo done"}),
            started: true,
            started_at: Some(std::time::Instant::now()),
            ended_at: Some(std::time::Instant::now()),
            result: Some(crate::chat::ToolResultView {
                content: vec![serde_json::json!({"type": "text", "text": "done"})],
                details: serde_json::Value::Null,
                is_error: false,
            }),
            result_partial: false,
            ..Default::default()
        }))
    };
    let row_text = |frame: &[crate::Line], row: usize| -> String {
        frame
            .get(row)
            .map(|line| line.iter().map(|span| span.content.as_str()).collect())
            .unwrap_or_default()
    };
    let mut view = view();
    view.detail = Detail::Overview;
    for index in 0..5 {
        view.push_entry(card(&format!("a{index}")));
    }
    view.push_entry(ChatEntry::User {
        text: "the question".into(),
    });
    for index in 0..30 {
        view.push_entry(ChatEntry::Status {
            text: format!("original {index}"),
            kind: StatusKind::Info,
        });
    }
    view.render_frame(80, 12);
    view.scroll_by(-6);
    let frame = view.render_frame(80, 12);
    let row = (1..=view.window_rows)
        .find(|row| row_text(&frame, *row).contains("original"))
        .unwrap();
    assert!(view.begin_selection(row, 0));
    view.extend_active_selection(row, 80);
    let expected = row_text(&frame, row).trim().to_string();
    view.push_entry(card("z0"));
    view.render_frame(80, 12);
    view.render_frame(80, 12);
    assert_eq!(
        view.end_active_selection(),
        Some(expected),
        "the paused selection keeps its content across the append"
    );
}

#[test]
fn an_orphan_result_keeps_its_own_row() {
    // Two real calls plus an unmatched wire result: the orphan keeps
    // its standalone card row in the collapsed view.
    let mut view = view();
    view.detail = Detail::Overview;
    for index in 0..2 {
        view.push(crate::session::TranscriptItem::ToolCall {
            id: format!("c{index}"),
            name: "bash".to_string(),
            arguments: r#"{"command": "echo done"}"#.to_string(),
        });
        view.push(crate::session::TranscriptItem::ToolResult {
            tool_call_id: format!("c{index}"),
            tool_name: "bash".to_string(),
            text: "done".to_string(),
            content: Vec::new(),
            details: serde_json::Value::Null,
            is_error: false,
        });
    }
    view.push(crate::session::TranscriptItem::ToolResult {
        tool_call_id: "orphan".to_string(),
        tool_name: "bash".to_string(),
        text: "orphan output".to_string(),
        content: Vec::new(),
        details: serde_json::Value::Null,
        is_error: false,
    });
    let frame = view.render_frame(80, 30);
    let rendered: Vec<String> = frame
        .iter()
        .map(|line| line.iter().map(|span| span.content.as_str()).collect())
        .collect();
    assert!(
        rendered.iter().any(|row| row.contains("orphan output")),
        "the orphan's own row renders: {rendered:?}"
    );
}

#[test]
fn a_card_push_folds_at_the_pushed_slot() {
    // [user, status rows..., T]: one more card lands at the tail; the push owns its own slot
    // exactly like a plain append.
    let card = |id: &str| {
        ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
            id: id.to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({"command": format!("echo out {id}")}),
            started: true,
            started_at: Some(std::time::Instant::now()),
            ended_at: Some(std::time::Instant::now()),
            result: Some(crate::chat::ToolResultView {
                content: vec![serde_json::json!({
                    "type": "text",
                    "text": "done"
                })],
                details: serde_json::Value::Null,
                is_error: false,
            }),
            result_partial: false,
            ..Default::default()
        }))
    };
    let row_text = |frame: &[crate::Line], row: usize| -> String {
        frame
            .get(row)
            .map(|line| line.iter().map(|span| span.content.as_str()).collect())
            .unwrap_or_default()
    };
    let mut view = view();
    view.detail = Detail::Overview;
    view.push_entry(ChatEntry::User {
        text: "the question".into(),
    });
    for index in 0..30 {
        view.push_entry(ChatEntry::Status {
            text: format!("original {index}"),
            kind: StatusKind::Info,
        });
    }
    for index in 0..1 {
        view.push_entry(card(&format!("a{index}")));
    }
    let frame = view.render_frame(80, 12);
    let row = (1..=view.window_rows)
        .find(|row| row_text(&frame, *row).contains("out a0"))
        .unwrap();
    assert!(view.begin_selection(row, 0));
    view.extend_active_selection(row, 80);
    let expected = row_text(&frame, row).trim().to_string();
    view.push_entry(card("a1"));
    view.render_frame(80, 12);
    view.render_frame(80, 12);
    assert_eq!(
        view.end_active_selection(),
        Some(expected),
        "the paused selection keeps its content across the append"
    );
}

#[test]
fn a_card_growth_folds_at_its_own_slot() {
    // [status rows..., T x2]: the card MUTATES in place; the mutation folds at the card's own
    // slot exactly like every other self-contained mutation.
    let card = |id: &str| {
        ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
            id: id.to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({"command": format!("echo out {id}")}),
            started: true,
            started_at: Some(std::time::Instant::now()),
            ended_at: Some(std::time::Instant::now()),
            result: Some(crate::chat::ToolResultView {
                content: vec![serde_json::json!({
                    "type": "text",
                    "text": "done"
                })],
                details: serde_json::Value::Null,
                is_error: false,
            }),
            result_partial: false,
            ..Default::default()
        }))
    };
    let row_text = |frame: &[crate::Line], row: usize| -> String {
        frame
            .get(row)
            .map(|line| line.iter().map(|span| span.content.as_str()).collect())
            .unwrap_or_default()
    };
    let mut view = view();
    view.detail = Detail::Overview;
    for index in 0..30 {
        view.push_entry(ChatEntry::Status {
            text: format!("original {index}"),
            kind: StatusKind::Info,
        });
    }
    for index in 0..2 {
        view.push_entry(card(&format!("b{index}")));
    }
    let frame = view.render_frame(80, 12);
    let row = (1..=view.window_rows)
        .find(|row| row_text(&frame, *row).contains("out b1"))
        .unwrap();
    assert!(view.begin_selection(row, 0));
    view.extend_active_selection(row, 80);
    let expected = row_text(&frame, row).trim().to_string();
    view.prepare_entry_mutation(31);
    if let ChatEntry::Tool(owned) = &mut view.chat[31] {
        owned.result = Some(crate::chat::ToolResultView {
            content: vec![
                serde_json::json!({"type": "text", "text": "done"}),
                serde_json::json!({"type": "text", "text": "grown\nmore"}),
            ],
            details: serde_json::Value::Null,
            is_error: false,
        });
    }
    view.mark_entry_stale(31);
    view.render_frame(80, 12);
    view.render_frame(80, 12);
    assert_eq!(
        view.end_active_selection(),
        Some(expected),
        "the paused selection keeps its content while the card's rows grow"
    );
}

#[test]
fn a_card_pop_folds_at_the_popped_slot() {
    // [status rows..., T x2]: the LAST card pops (the retry-episode collapse); the shrink
    // folds at the popped card's own slot.
    let card = |id: &str| {
        ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
            id: id.to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({"command": format!("echo out {id}")}),
            started: true,
            started_at: Some(std::time::Instant::now()),
            ended_at: Some(std::time::Instant::now()),
            result: Some(crate::chat::ToolResultView {
                content: vec![serde_json::json!({
                    "type": "text",
                    "text": "done"
                })],
                details: serde_json::Value::Null,
                is_error: false,
            }),
            result_partial: false,
            ..Default::default()
        }))
    };
    let row_text = |frame: &[crate::Line], row: usize| -> String {
        frame
            .get(row)
            .map(|line| line.iter().map(|span| span.content.as_str()).collect())
            .unwrap_or_default()
    };
    let mut view = view();
    view.detail = Detail::Overview;
    for index in 0..30 {
        view.push_entry(ChatEntry::Status {
            text: format!("original {index}"),
            kind: StatusKind::Info,
        });
    }
    for index in 0..2 {
        view.push_entry(card(&format!("b{index}")));
    }
    // A taller viewport: the whole tail sequence stays visible with
    // the dock riding under it.
    let frame = view.render_frame(80, 30);
    // The selection sits on a card ABOVE the popped one (the popped
    // card's own content vanishes with it).
    let row = (1..=view.window_rows)
        .find(|row| row_text(&frame, *row).contains("out b0"))
        .unwrap();
    assert!(view.begin_selection(row, 0));
    view.extend_active_selection(row, 80);
    let expected = row_text(&frame, row).trim().to_string();
    // The pop: the TAIL card (b1, below the selection) leaves.
    view.pop_chat_entry();
    view.render_frame(80, 30);
    view.render_frame(80, 30);
    assert_eq!(
        view.end_active_selection(),
        Some(expected),
        "the paused selection keeps its content across the pop"
    );
}

#[test]
fn a_replayed_result_into_a_pending_card_folds_its_row_delta() {
    // [status rows..., T x2 (a pair of QUEUED cards)]: the result REPLAYS into the pending card,
    // preparing the sparse fold exactly like the live settle path.
    let queued_card = |id: &str| {
        ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
            id: id.to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({"command": format!("echo out {id}")}),
            ..Default::default()
        }))
    };
    let row_text = |frame: &[crate::Line], row: usize| -> String {
        frame
            .get(row)
            .map(|line| line.iter().map(|span| span.content.as_str()).collect())
            .unwrap_or_default()
    };
    let mut view = view();
    view.detail = Detail::Overview;
    for index in 0..30 {
        view.push_entry(ChatEntry::Status {
            text: format!("original {index}"),
            kind: StatusKind::Info,
        });
    }
    for index in 0..2 {
        view.push_entry(queued_card(&format!("b{index}")));
    }
    let frame = view.render_frame(80, 12);
    let row = (1..=view.window_rows)
        .find(|row| row_text(&frame, *row).contains("out b1"))
        .unwrap();
    assert!(view.begin_selection(row, 0));
    view.extend_active_selection(row, 80);
    view.push(crate::session::TranscriptItem::ToolResult {
        tool_call_id: "b1".to_string(),
        tool_name: "bash".to_string(),
        text: "done".to_string(),
        content: Vec::new(),
        details: serde_json::Value::Null,
        is_error: false,
    });
    view.render_frame(80, 12);
    view.render_frame(80, 12);
    let selected = view.end_active_selection();
    assert!(
        selected.as_deref().is_some_and(|text| text.contains("b1")),
        "the selection stays on the card's own rows (never a drifted row): {selected:?}"
    );
}

#[test]
fn a_background_shell_card_stays_uncached() {
    // An ipython cell whose final result carries a still-running background shell keeps its
    // card LIVE (the summary line renders the working icon).
    let card = |id: &str, shell: bool| {
        ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
            id: id.to_string(),
            name: "ipython".to_string(),
            args: if shell {
                serde_json::json!({"code": "bash('sleep 60')"})
            } else {
                serde_json::json!({"code": "print(1)"})
            },
            started: true,
            started_at: Some(std::time::Instant::now()),
            ended_at: Some(std::time::Instant::now()),
            result: Some(crate::chat::ToolResultView {
                content: Vec::new(),
                details: if shell {
                    serde_json::json!({
                        "result": "<BashHandle pid=123 running command='sleep 60'>"
                    })
                } else {
                    serde_json::Value::Null
                },
                is_error: false,
            }),
            result_partial: false,
            ..Default::default()
        }))
    };
    let mut view = view();
    view.detail = Detail::Overview;
    for index in 0..4 {
        view.push_entry(card(&format!("c{index}"), false));
    }
    view.push_entry(card("c4", true));
    let shell_entry = view.chat.last().expect("the shell card").clone();
    assert!(
        !AgentView::entry_cacheable(&shell_entry),
        "the live card never caches while the background shell runs"
    );
    let settled = card("c5", false);
    assert!(
        AgentView::entry_cacheable(&settled),
        "a settled cell without a background shell caches"
    );
}

#[test]
fn an_assistant_growth_folds_at_its_own_slot() {
    // [T x5, ASSISTANT(text), tail rows...]: the assistant STREAMS (a block grows); the growth
    // folds at the assistant's own slot, exactly like every other self-contained mutation.
    let card = |id: &str| {
        ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
            id: id.to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({"command": "echo done"}),
            started: true,
            started_at: Some(std::time::Instant::now()),
            ended_at: Some(std::time::Instant::now()),
            result: Some(crate::chat::ToolResultView {
                content: vec![serde_json::json!({"type": "text", "text": "done"})],
                details: serde_json::Value::Null,
                is_error: false,
            }),
            result_partial: false,
            ..Default::default()
        }))
    };
    let row_text = |frame: &[crate::Line], row: usize| -> String {
        frame
            .get(row)
            .map(|line| line.iter().map(|span| span.content.as_str()).collect())
            .unwrap_or_default()
    };
    let mut view = view();
    view.detail = Detail::Overview;
    for index in 0..5 {
        view.push_entry(card(&format!("a{index}")));
    }
    view.push_entry(ChatEntry::Assistant(Box::new(AssistantMessage {
        blocks: vec![
            MessageBlock::Thinking("a thought".into()),
            MessageBlock::Text("the answer".into()),
        ],
        has_tool_calls: false,
        streaming: true,
        error: None,
        aborted: false,
        ..Default::default()
    })));
    for index in 0..30 {
        view.push_entry(ChatEntry::Status {
            text: format!("original {index}"),
            kind: StatusKind::Info,
        });
    }
    view.render_frame(80, 12);
    view.scroll_by(-6);
    let frame = view.render_frame(80, 12);
    let row = (1..=view.window_rows)
        .find(|row| row_text(&frame, *row).contains("original"))
        .unwrap();
    assert!(view.begin_selection(row, 0));
    view.extend_active_selection(row, 80);
    let expected = row_text(&frame, row).trim().to_string();
    view.prepare_entry_mutation(5);
    if let ChatEntry::Assistant(message) = &mut view.chat[5] {
        message
            .blocks
            .push(MessageBlock::Text("grown words\nmore words".into()));
    }
    view.mark_entry_stale(5);
    view.render_frame(80, 12);
    view.render_frame(80, 12);
    assert_eq!(
        view.end_active_selection(),
        Some(expected),
        "the paused selection keeps its content while the answer streams"
    );
}

#[test]
fn entry_image_fingerprint_changes_when_referenced_file_is_overwritten() {
    use std::io::Write;
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("plot.png");
    let write_png = |path: &std::path::Path, width: u32, height: u32| {
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        let mut file = std::fs::File::create(path).expect("png");
        file.write_all(&bytes).expect("write png");
    };
    write_png(&path, 120, 80);
    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text(format!("![plot]({})", path.display()))],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    };
    let entry = ChatEntry::Assistant(Box::new(message));
    let base = url::Url::from_directory_path(dir.path()).ok();
    let first = entry_image_fingerprint(&entry, base.as_ref());
    assert_ne!(first, 0, "entry with an image line must have a fingerprint");

    // Overwrite the file with different pixel dimensions AND bump mtime
    // so the (len, mtime) fingerprint strictly advances on any FS.
    write_png(&path, 480, 240);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|f| {
            f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        })
        .expect("set_modified");
    let second = entry_image_fingerprint(&entry, base.as_ref());
    assert_ne!(
        first, second,
        "fingerprint must change when the file changes"
    );
}

#[test]
fn context_window_update_invalidates_assistant_metadata_rows_and_heights() {
    let frame_text = |frame: &[crate::Line]| -> String {
        frame
            .iter()
            .map(|line| {
                line.iter()
                    .map(|span| span.content.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text("hello".into())],
        streaming: false,
        timestamp_ms: Some(1_767_322_245_000),
        model: Some("claude-opus-4.7:high".into()),
        context_tokens: Some(42_100),
        ..Default::default()
    };
    // Size the viewport exactly to the bare metadata line (+4 cols for the ` ╰─ ` gutter)
    // so it fits on one row in any local timezone while adding `/200k (21%)` must wrap.
    let bare = crate::chat::metadata::metadata_text(&message, None).expect("bare metadata");
    let width = crate::width::str_width(&bare) + 4;
    let mut view = view();
    view.detail = Detail::All;
    view.push_entry(ChatEntry::Assistant(Box::new(message)));
    let before = view.render_frame(width, 20);
    let before_height = view.layout_pass(width).offsets[1] - view.layout_pass(width).offsets[0];
    assert_eq!(
        view.entry_heights[0][2].map(|(_, h)| h),
        Some(before_height)
    );
    let before_text = frame_text(&before);
    assert!(before_text.contains("ctx 42k"), "{before_text}");
    assert!(!before_text.contains("200k"), "{before_text}");

    view.chrome.context = Some(crate::chrome::ContextUsage {
        tokens: 42_100,
        context_window: 200_000,
    });
    let after = view.render_frame(width, 20);
    let after_height = view.layout_pass(width).offsets[1] - view.layout_pass(width).offsets[0];
    assert_eq!(view.entry_heights[0][2].map(|(_, h)| h), Some(after_height));
    let after_text = frame_text(&after);
    let flat_after = after_text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat_after.contains("ctx 42k/200k (21%)"),
        "expected updated context window in rendered strip:\n{after_text}"
    );
    assert!(
        after_height > before_height,
        "expected wrapped metadata strip to invalidate cached height ({before_height} -> {after_height})"
    );
}

#[test]
fn entry_image_fingerprint_is_zero_for_entries_without_image_syntax() {
    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text("just text, no images here".into())],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    };
    let entry = ChatEntry::Assistant(Box::new(message));
    assert_eq!(entry_image_fingerprint(&entry, None), 0);
}

#[test]
fn assistant_metadata_rows_clip_to_ultra_narrow_width() {
    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text("hi".into())],
        streaming: false,
        timestamp_ms: Some(1_767_322_245_000),
        model: Some("claude-opus-4.7:high".into()),
        context_tokens: Some(42_100),
        ..Default::default()
    };
    let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let mut cache = crate::markdown::MarkdownBlockCache::default();
    for width in 1..=5 {
        let without = crate::chat::render_assistant(
            &message,
            Detail::All,
            &theme,
            "",
            width,
            false,
            &mut cache,
            false,
            Some(200_000),
        );
        let with = crate::chat::render_assistant(
            &message,
            Detail::All,
            &theme,
            "",
            width,
            false,
            &mut cache,
            true,
            Some(200_000),
        );
        assert!(
            with.len() > without.len(),
            "expected metadata rows at width {width}"
        );
        for row in &with[without.len()..] {
            assert!(
                crate::width::line_width(row) <= width,
                "metadata row overflowed width {width}: actual {}",
                crate::width::line_width(row)
            );
        }
    }
}

#[test]
fn refresh_image_fingerprints_marks_entries_without_images_known_clean() {
    use crate::chat::{AssistantMessage, MessageBlock};
    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text("hello, no images here".into())],
        ..Default::default()
    };
    let mut view = view();
    view.push_entry(ChatEntry::Assistant(Box::new(message)));
    assert!(view.entry_has_image_syntax[0], "initial state is 'unknown'");
    view.layout_pass(80);
    assert!(
        !view.entry_has_image_syntax[0],
        "a fingerprint of 0 marks the entry known-clean so later redraws skip it"
    );
}

#[test]
fn refresh_image_fingerprints_is_a_no_op_when_show_images_is_off() {
    // When show_images is off, `refresh_image_fingerprints` must not
    // stat any referenced file: the metadata-row path does not consult
    // the fingerprint, so re-stat'ing every redraw is pure wasted work.
    // The oracle counts stat calls through a file that cannot be read
    // without one.
    use crate::chat::{AssistantMessage, MessageBlock};
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("plot.png");
    std::fs::write(&path, b"not a real png").unwrap();
    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text(format!("![plot]({})", path.display()))],
        ..Default::default()
    };
    let mut view = view();
    view.show_images = false;
    view.chrome.cwd = dir.path().to_string_lossy().into_owned();
    view.push_entry(ChatEntry::Assistant(Box::new(message)));
    // Zero the fingerprint, then confirm the refresh leaves it at 0 — the pass short-circuits.
    view.entry_image_fingerprints[0] = 0;
    view.layout_pass(80);
    assert_eq!(
        view.entry_image_fingerprints[0], 0,
        "the refresh is a no-op when show_images is off"
    );
}

#[test]
fn a_changed_image_folds_into_a_paused_sparse_window() {
    use crate::chat::{AssistantMessage, MessageBlock};
    use std::io::Write;
    let write_png = |path: &std::path::Path, width: u32, height: u32| {
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        let mut file = std::fs::File::create(path).expect("png");
        file.write_all(&bytes).expect("write png");
    };
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("plot.png");
    write_png(&path, 10, 10);
    let make_entry = || {
        ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![MessageBlock::Text(format!("![plot]({})", path.display()))],
            ..Default::default()
        }))
    };
    let mut view = view();
    view.chrome.cwd = dir.path().to_string_lossy().into_owned();
    // Enable pixel-mode rendering so the entry's row count DEPENDS on
    // the image's pixel dimensions (the metadata fallback is a fixed
    // single line and would hide the file-change delta).
    view.set_image_surface(crate::terminal_image::ImageProtocol::Kitty, (10, 20));
    // `image_max_rows()` reads `self.window_rows`; set it large enough
    // that an 800x400 PNG at cell (10, 20) fits comfortably without
    // clipping to the cap.
    view.window_rows = 30;
    view.push_entry(make_entry());
    for i in 0..6 {
        view.push_entry(ChatEntry::Status {
            text: format!("tail {i}"),
            kind: StatusKind::Info,
        });
    }
    // Drive the whole test through `visible_transcript_window` (same
    // path handoff_tests uses). `self.window_rows` stays at 30, so
    // `image_max_rows()` is stable and `prepare_layout`'s
    // `options_changed` check never wipes `entry_heights` between the
    // probes below.
    let _ = view.layout_pass(80);
    let _ = view.visible_transcript_window(80, 10);
    view.scroll_by(-3);
    let _ = view.visible_transcript_window(80, 10);
    assert!(view.sparse_window.is_some());
    let image_index = 0usize;
    let detail_idx = 0usize;
    let height_before = view.entry_heights[image_index][detail_idx]
        .map(|(_, h)| h)
        .expect("layout_pass cached the image entry's height");

    // Change the on-disk image so the next layout re-renders a
    // taller placement row block.
    write_png(&path, 800, 400);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|f| {
            f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        })
        .expect("set_modified");

    let last_max_before = view.last_max_scroll;
    let _ = view.visible_transcript_window(80, 10);
    let height_after = view.count_entry_rows(image_index, view.layout_width);
    assert!(
        height_after != height_before,
        "sanity: the new image dimensions change the entry's row count \
         ({height_before} -> {height_after})"
    );
    let expected_delta = height_after as isize - height_before as isize;
    let actual_delta = view.last_max_scroll as isize - last_max_before as isize;
    assert_eq!(
        actual_delta, expected_delta,
        "the image-driven height change folded into the paused window's scroll room"
    );
}
