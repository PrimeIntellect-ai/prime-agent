use super::*;

#[tokio::test]
async fn ephemeral_board_path_counts_contributions_without_a_durable_session_file() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir
        .path()
        .join(pa_core::session_engine::swarm_board::SWARM_BOARD_FILE_NAME);
    let author = pa_core::session_engine::swarm_board::BoardAuthor {
        name: Some("child-1".to_string()),
        session_id: "sess-child-ephemeral".to_string(),
    };
    pa_core::session_engine::swarm_board::board_post(&board, &author, "eval", "done", None, None)
        .expect("post to ephemeral board");

    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    sessions.set_identity(ParentIdentity {
        session_file: None,
        ..ParentIdentity::with_default_depth()
    });
    assert!(
        sessions.inner.board_contributions().await.is_none(),
        "without session_file or board_path no contributions resolve"
    );

    sessions.set_board_path(Some(board));
    let counts = sessions
        .inner
        .board_contributions()
        .await
        .expect("ephemeral board_path must resolve contributions");
    assert_eq!(counts.get("sess-child-ephemeral"), Some(&1));
}
