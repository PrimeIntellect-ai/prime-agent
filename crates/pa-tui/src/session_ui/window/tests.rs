use super::*;
use crate::daemon_client::DaemonClient;
use crate::interactive::SessionSelection;
use crate::session_ui::ActivityUpdates;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

#[tokio::test]
async fn a_rebuild_rejects_an_already_queued_backfill_note() {
    tokio::time::timeout(Duration::from_secs(10), async {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("backfill.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        write.write_all(b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7},\"serverCapabilities\":[],\"clientId\":\"mock\"}\n").await.unwrap();
        let mut lines = BufReader::new(read).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let request: Value = serde_json::from_str(&line).unwrap();
            let kind = request["command"]["type"].as_str().unwrap();
            let data = match kind {
                "attach" => json!({
                    "activeSessionId": "s1", "snapshot": {
                        "activeSessionId": "s1", "summary": {"id": "s1", "cwd": "/tmp"},
                        "state": {"sessionId": "s1", "cwd": "/tmp", "isStreaming": false, "leafId": "leaf"},
                        "messages": [], "historyBeforeEntryId": "e1", "lastEventSequence": 0,
                    }, "replay": {"status": "complete", "toSequence": 0},
                    "lastEventSequence": 0,
                }),
                "get_messages" => {
                    json!({
                        "messages": [{"role": "user", "content": "rebuilt transcript", "timestamp": 1}],
                        "firstEntryId": "e2", "lastEntryId": "e2", "more": false,
                        "historyLeafId": "leaf",
                    })
                }
                _ => json!({}),
            };
            let mut reply = serde_json::to_vec(&json!({
                "type": "response", "id": request["id"], "command": kind,
                "success": true, "data": data,
            }))
            .unwrap();
            reply.push(b'\n');
            write.write_all(&reply).await.unwrap();
        }
    });
        let mut options =
            crate::interactive::tests::options(crate::interactive::ModelSelection::default());
    options.socket_path = socket.clone();
    options.session = SessionSelection::Attach("s1".to_string());
    let (client, _events) = DaemonClient::connect(&socket).await.unwrap();
    let (page_tx, mut page_rx) = mpsc::unbounded_channel();
    let mut session = SessionUi::open(
        client,
        &options,
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
        ActivityUpdates {
            heartbeats: mpsc::unbounded_channel().0,
            bash: mpsc::unbounded_channel().0,
            factory: mpsc::unbounded_channel().0,
            library: mpsc::unbounded_channel().0,
            commands: mpsc::unbounded_channel().0,
            command_outcomes: mpsc::unbounded_channel().0,
        },
        page_tx.clone(),
    )
    .await
    .unwrap();
    let old_epoch = session.window.epoch;
    assert!(page_tx
        .send(TranscriptPageNote {
            epoch: old_epoch,
            kind: PageKind::Older,
            request: TranscriptPage::End {
                before: Some("e1".to_string()),
                limit: CHUNK_MESSAGES,
            },
            page: Ok(LoadedPage {
                entries: crate::snapshot::transcript_to_entries(&[
                    json!({"role": "user", "content": "stale history", "timestamp": 0}),
                ]),
                seam: BackfillSeam::Preserve,
                first_id: Some("e0".to_string()),
                last_id: Some("e0".to_string()),
                more: false,
            }),
        })
        .is_ok());
    let mut view = AgentView::new(crate::theme::Theme::builtin(
        "prime",
        crate::theme::ColorMode::TrueColor,
    ));
    session.rebuild_transcript(&mut view).await;
    assert_ne!(session.window.epoch, old_epoch);
    assert_eq!(view.chat.len(), 1, "rebuild applied the current transcript");
    let expected = view.chat.clone();
    // Deliver the note that was demonstrably queued before the real rebuild.
    session.apply_transcript_page(page_rx.try_recv().unwrap(), &mut view);
    assert_eq!(
        view.chat, expected,
        "an obsolete queued page cannot prepend rows after rebuild"
    );
    drop(session);
    server.abort();
    }).await.expect("mock session open, rebuild and stale-note delivery complete within ten seconds");
}

#[test]
fn an_empty_anchor_page_restores_nothing() {
    let mut window = TranscriptWindow::default();
    window.reset(
        Some("leaf".to_string()),
        Some("tail".to_string()),
        BackfillSeam::Preserve,
    );
    let mut view = AgentView::new(crate::theme::Theme::builtin(
        "prime",
        crate::theme::ColorMode::TrueColor,
    ));
    let empty = LoadedPage {
        entries: Vec::new(),
        seam: BackfillSeam::Preserve,
        first_id: None,
        last_id: None,
        more: false,
    };
    let page = TranscriptPage::End {
        before: Some("tail".to_string()),
        limit: CHUNK_MESSAGES,
    };
    assert!(
        window
            .restore_chunk(page, empty, Some("tail"), false, &mut view)
            .is_none(),
        "the reader follows the tail instead of scrolling to a chunk that never came back"
    );
    assert!(view.chat.is_empty() && window.chunks.is_empty());
}

#[test]
fn only_a_tail_with_an_older_history_anchor_restores_a_reader() {
    let mut window = TranscriptWindow::default();
    window.reset(Some("leaf".to_string()), None, BackfillSeam::Preserve);
    assert!(
        window.reader_anchor(3, 0).is_none(),
        "a whole-session tail cannot tell its rebuilt successor from another branch"
    );
    window.reset(
        Some("leaf".to_string()),
        Some("tail".to_string()),
        BackfillSeam::Preserve,
    );
    assert!(matches!(
        window.reader_anchor(3, 0),
        Some(ReaderAnchor::Tail { entry: 3, .. })
    ));
}

#[test]
fn a_page_reaching_the_tail_joins_its_retry_seam() {
    let attempt = json!({
        "role": "assistant", "content": [], "stopReason": "error",
        "errorMessage": "attempt failed", "timestamp": 2,
    });
    let (entries, seam) = crate::snapshot::transcript_with_backfill_seam(&[
        json!({"role": "user", "content": "run", "timestamp": 1}),
        attempt,
    ]);
    let mut window = TranscriptWindow::default();
    window.reset(
        Some("leaf".to_string()),
        Some("tail".to_string()),
        BackfillSeam::RetryOutcome,
    );
    let mut view = AgentView::new(crate::theme::Theme::builtin(
        "prime",
        crate::theme::ColorMode::TrueColor,
    ));
    let page = LoadedPage {
        entries,
        seam,
        first_id: Some("e0".to_string()),
        last_id: Some("e1".to_string()),
        more: false,
    };
    let request = TranscriptPage::Start {
        after: None,
        until: Some("tail".to_string()),
        limit: CHUNK_MESSAGES,
    };
    window.apply(PageKind::Head, request, page, &mut view);
    assert_eq!(
        view.chat,
        vec![ChatEntry::User {
            text: "run".to_string()
        }],
        "the tail's retry outcome supersedes the attempt the head page ends with"
    );
}

#[test]
fn a_newer_page_supersedes_the_failed_attempt_a_restored_chunk_ends_with() {
    let user = |text: &str| json!({"role": "user", "content": text, "timestamp": 1});
    let attempt = json!({
        "role": "assistant", "content": [], "stopReason": "error",
        "errorMessage": "attempt failed", "timestamp": 2,
    });
    let outcome = json!({
        "role": "custom", "customType": "provider_retry_outcome",
        "content": "Recovered after retries", "display": true,
        "details": { "success": true }, "timestamp": 3,
    });
    let answer = json!({
        "role": "assistant", "content": [{"type": "text", "text": "done"}], "timestamp": 4,
    });
    let page = |messages: &[Value], first: &str, last: &str| {
        let (entries, seam) = crate::snapshot::transcript_with_backfill_seam(messages);
        LoadedPage {
            entries,
            seam,
            first_id: Some(first.to_string()),
            last_id: Some(last.to_string()),
            more: false,
        }
    };
    let mut window = TranscriptWindow::default();
    window.reset(
        Some("leaf".to_string()),
        Some("tail".to_string()),
        BackfillSeam::Preserve,
    );
    let mut view = AgentView::new(crate::theme::Theme::builtin(
        "prime",
        crate::theme::ColorMode::TrueColor,
    ));
    view.push_entry(crate::snapshot::transcript_to_entries(&[user("later")]).remove(0));
    let anchor_page = TranscriptPage::End {
        before: Some("e2".to_string()),
        limit: CHUNK_MESSAGES,
    };
    let loaded = page(&[user("run"), attempt.clone()], "e0", "e1");
    let mut grown = window
        .restore_chunk(anchor_page, loaded, None, true, &mut view)
        .expect("a non-empty anchor page restores");
    let request = TranscriptPage::Start {
        after: Some("e1".to_string()),
        until: Some("tail".to_string()),
        limit: CHUNK_MESSAGES,
    };
    let newer = page(&[outcome.clone(), answer.clone()], "e2", "e3");
    grown += window.apply(PageKind::Newer, request, newer, &mut view);
    let full = crate::snapshot::transcript_to_entries(&[
        user("run"),
        attempt,
        outcome,
        answer,
        user("later"),
    ]);
    assert_eq!(
        view.chat, full,
        "the newer page's retry outcome supersedes the attempt the restored chunk ends with"
    );
    assert_eq!(grown, full.len() as isize - 1, "the rows above the tail");
    assert_eq!(window.tail_start(), full.len() - 1);
}

#[test]
fn a_page_up_owed_to_the_older_page_moves_the_view_one_page() {
    let entries = |prefix: &str| -> Vec<ChatEntry> {
        (0..30)
            .map(|index| ChatEntry::User {
                text: format!("{prefix} {index}"),
            })
            .collect()
    };
    let land = |paint_before_apply: bool| {
        let mut window = TranscriptWindow::default();
        window.reset(
            Some("leaf".to_string()),
            Some("t0".to_string()),
            BackfillSeam::Preserve,
        );
        let mut view = AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ));
        view.splash_suppressed = true;
        for entry in entries("tail") {
            view.push_entry(entry);
        }
        view.render_frame(40, 16);
        while !view.viewport_at_top() {
            window.scroll(-(view.page_size() as isize), &mut view);
            view.render_frame(40, 16);
        }
        window.scroll(-(view.page_size() as isize), &mut view);
        if paint_before_apply {
            view.render_frame(40, 16);
        }
        let page = LoadedPage {
            entries: entries("older"),
            seam: BackfillSeam::Preserve,
            first_id: Some("o0".to_string()),
            last_id: Some("o29".to_string()),
            more: true,
        };
        let request = TranscriptPage::End {
            before: Some("t0".to_string()),
            limit: CHUNK_MESSAGES,
        };
        window.apply(PageKind::Older, request, page, &mut view);
        crate::app::render_frame_text(&mut view, 40, 16).join("\n")
    };
    let painted = land(true);
    assert!(
        painted.contains("older 29"),
        "the press at the top scrolls one page into the older rows:\n{painted}"
    );
    assert_eq!(
        land(false),
        painted,
        "a page that lands before the next paint completes the press once"
    );
}
