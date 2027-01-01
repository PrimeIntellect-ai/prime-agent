mod semantic_edges_export_tests {
    use super::super::children::collect_and_fold_semantic_edges;
    use pa_core::session_engine::semantic_edges::{
        ChildCancelledReason, SemanticEdge, SemanticEdgeLedgerEvent, SEMANTIC_EDGES_LEDGER_FILENAME,
    };

    fn write_ledger(dir: &std::path::Path, events: &[SemanticEdgeLedgerEvent]) {
        std::fs::create_dir_all(dir).expect("create ledger dir");
        let body = events
            .iter()
            .map(|event| serde_json::to_string(event).expect("serialize ledger event"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(
            dir.join(SEMANTIC_EDGES_LEDGER_FILENAME),
            format!("{body}\n"),
        )
        .expect("write ledger");
    }

    #[test]
    fn export_walks_grandchildren_under_session_artifacts_and_retains_deleted_children() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let artifacts_root = tmp.path().join("session-artifacts");
        let root_dir = artifacts_root.join("root-sess");
        let child_live_dir = artifacts_root.join("root-sess").join("sub-live");
        let child_deleted_dir = artifacts_root.join("root-sess").join("sub-deleted");
        let grandchild_dir = artifacts_root
            .join("child-live-sess")
            .join("sub-grandchild");
        let great_grandchild_dir = artifacts_root
            .join("grandchild-sess")
            .join("sub-great-grandchild");
        // Non-child sibling artifact directory must be ignored cleanly.
        std::fs::create_dir_all(root_dir.join("harness")).expect("harness dir");

        let root_events = vec![
            SemanticEdgeLedgerEvent::SessionRegistered {
                session_id: "root-sess".to_string(),
                parent_session_id: None,
                spawned_by_request_id: None,
            },
            SemanticEdgeLedgerEvent::RequestStarted {
                request_id: "r1".to_string(),
                session_id: "root-sess".to_string(),
                compaction_id: None,
            },
            SemanticEdgeLedgerEvent::RequestFinished {
                request_id: "r1".to_string(),
            },
            SemanticEdgeLedgerEvent::RequestStarted {
                request_id: "r2".to_string(),
                session_id: "root-sess".to_string(),
                compaction_id: None,
            },
            SemanticEdgeLedgerEvent::RequestFinished {
                request_id: "r2".to_string(),
            },
            SemanticEdgeLedgerEvent::ChildCancelled {
                session_id: "root-sess".to_string(),
                child_session_id: "child-deleted-sess".to_string(),
                request_id: "r2".to_string(),
                reason: ChildCancelledReason::ParentDelete,
            },
        ];
        write_ledger(&root_dir, &root_events);

        write_ledger(
            &child_live_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "child-live-sess".to_string(),
                    parent_session_id: Some("root-sess".to_string()),
                    spawned_by_request_id: Some("r1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "c1".to_string(),
                    session_id: "child-live-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "c1".to_string(),
                },
            ],
        );

        write_ledger(
            &child_deleted_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "child-deleted-sess".to_string(),
                    parent_session_id: Some("root-sess".to_string()),
                    spawned_by_request_id: Some("r1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "d1".to_string(),
                    session_id: "child-deleted-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "d1".to_string(),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "d2".to_string(),
                    session_id: "child-deleted-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "d2".to_string(),
                },
            ],
        );

        write_ledger(
            &grandchild_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "grandchild-sess".to_string(),
                    parent_session_id: Some("child-live-sess".to_string()),
                    spawned_by_request_id: Some("c1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "g1".to_string(),
                    session_id: "grandchild-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "g1".to_string(),
                },
            ],
        );

        write_ledger(
            &great_grandchild_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "great-grandchild-sess".to_string(),
                    parent_session_id: Some("grandchild-sess".to_string()),
                    spawned_by_request_id: Some("g1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "gg1".to_string(),
                    session_id: "great-grandchild-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "gg1".to_string(),
                },
            ],
        );

        // Pass only the live child via `child_roots` to prove both deleted
        // sibling discovery and multi-level grandchild discovery via
        // `session-artifacts/<session_id>/<child_id>`.
        let root_ledger = root_dir.join(SEMANTIC_EDGES_LEDGER_FILENAME);
        let edge_set = collect_and_fold_semantic_edges(
            Some(root_events),
            Some(root_ledger.as_path()),
            Some("root-sess".to_string()),
            &artifacts_root,
            vec![(child_live_dir, Some("child-live-sess".to_string()))],
        );

        for expected in [
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "r2".to_string(),
                edge_type: "continuation".to_string(),
            },
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "c1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "d1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
            SemanticEdge {
                source_request_id: "d1".to_string(),
                target_request_id: "d2".to_string(),
                edge_type: "continuation".to_string(),
            },
            SemanticEdge {
                source_request_id: "r2".to_string(),
                target_request_id: "d2".to_string(),
                edge_type: "subagent_cancel".to_string(),
            },
            SemanticEdge {
                source_request_id: "c1".to_string(),
                target_request_id: "g1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
            SemanticEdge {
                source_request_id: "g1".to_string(),
                target_request_id: "gg1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
        ] {
            assert!(
                edge_set.edges.contains(&expected),
                "missing expected edge {expected:?} in {:?}",
                edge_set.edges
            );
        }
    }

    #[test]
    fn export_retains_deleted_no_session_temp_child_and_its_grandchildren() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let artifacts_root = tmp.path().join("session-artifacts");
        // In `--no-session` mode, a direct child lives outside `session-artifacts/<root>`
        // (e.g. a temp dir) and is only reachable via `child_roots` (live + deleted).
        let deleted_temp_child_dir = tmp.path().join("prime-agent-rlm-sub-temp");
        let grandchild_dir = artifacts_root.join("temp-child-sess").join("sub-gc");

        let root_events = vec![
            SemanticEdgeLedgerEvent::SessionRegistered {
                session_id: "ephemeral-root".to_string(),
                parent_session_id: None,
                spawned_by_request_id: None,
            },
            SemanticEdgeLedgerEvent::RequestStarted {
                request_id: "r1".to_string(),
                session_id: "ephemeral-root".to_string(),
                compaction_id: None,
            },
            SemanticEdgeLedgerEvent::RequestFinished {
                request_id: "r1".to_string(),
            },
            SemanticEdgeLedgerEvent::ChildCancelled {
                session_id: "ephemeral-root".to_string(),
                child_session_id: "temp-child-sess".to_string(),
                request_id: "r1".to_string(),
                reason: ChildCancelledReason::ParentDelete,
            },
        ];

        write_ledger(
            &deleted_temp_child_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "temp-child-sess".to_string(),
                    parent_session_id: Some("ephemeral-root".to_string()),
                    spawned_by_request_id: Some("r1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "tc1".to_string(),
                    session_id: "temp-child-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "tc1".to_string(),
                },
            ],
        );

        write_ledger(
            &grandchild_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "gc-sess".to_string(),
                    parent_session_id: Some("temp-child-sess".to_string()),
                    spawned_by_request_id: Some("tc1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "gc1".to_string(),
                    session_id: "gc-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "gc1".to_string(),
                },
            ],
        );

        let edge_set = collect_and_fold_semantic_edges(
            Some(root_events),
            None,
            Some("ephemeral-root".to_string()),
            &artifacts_root,
            vec![(deleted_temp_child_dir, Some("temp-child-sess".to_string()))],
        );

        for expected in [
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "tc1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "tc1".to_string(),
                edge_type: "subagent_cancel".to_string(),
            },
            SemanticEdge {
                source_request_id: "tc1".to_string(),
                target_request_id: "gc1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
        ] {
            assert!(
                edge_set.edges.contains(&expected),
                "missing expected edge {expected:?} in {:?}",
                edge_set.edges
            );
        }
    }
}

mod subagent_effort_resolution_tests {
    use super::super::children::resolve_session_subagent_effort;
    use crate::agent_engine::{AgentEngineConfig, AgentSessionEngine};
    use crate::engine::SessionEngine as _;
    use pa_core::settings::{Settings, SettingsManager};
    use pa_types::ai::SubagentEffort;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    fn settings_with_default(effort: Option<SubagentEffort>) -> SettingsManager {
        SettingsManager::in_memory(&Settings {
            default_subagent_effort: effort,
            ..Settings::default()
        })
    }

    fn poll_once<F: Future + Unpin>(fut: &mut F) -> Poll<F::Output> {
        Pin::new(fut).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn an_ordinary_session_falls_back_to_the_settings_default() {
        let settings = settings_with_default(Some(SubagentEffort::High));
        assert_eq!(
            resolve_session_subagent_effort(None, false, &settings),
            Some(SubagentEffort::High)
        );
        assert_eq!(
            resolve_session_subagent_effort(Some(SubagentEffort::Low), false, &settings),
            Some(SubagentEffort::Low)
        );
    }

    #[test]
    fn a_refinement_child_never_receives_the_settings_default() {
        let settings = settings_with_default(Some(SubagentEffort::High));
        assert_eq!(resolve_session_subagent_effort(None, true, &settings), None);
        // Even an explicitly carried effort is dropped: the refinement
        // prompt has no delegation layer.
        assert_eq!(
            resolve_session_subagent_effort(Some(SubagentEffort::High), true, &settings),
            None
        );
    }

    #[test]
    fn switch_subagent_effort_serializes_with_session_build_and_reload_lock() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let engine = AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir,
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: Some(true),
            cron_store: None,
            queued_steering_probe: None,
        })
        .expect("engine");

        let build_guard = engine.session_build.try_lock().unwrap();
        let mut switch = Box::pin(engine.switch_subagent_effort_async(SubagentEffort::High));
        assert!(
            poll_once(&mut switch).is_pending(),
            "switch_subagent_effort must wait for session_build"
        );
        assert_eq!(
            engine.effective_subagent_effort(),
            None,
            "switch_subagent_effort must wait for session_build before updating effort"
        );
        drop(build_guard);
        assert_eq!(poll_once(&mut switch), Poll::Ready(true));
        assert_eq!(
            engine.effective_subagent_effort(),
            Some(SubagentEffort::High)
        );

        let reload_guard = engine.reload_lock.try_lock().unwrap();
        let mut switch = Box::pin(engine.switch_subagent_effort_async(SubagentEffort::Low));
        assert!(
            poll_once(&mut switch).is_pending(),
            "switch_subagent_effort must wait for reload_lock"
        );
        assert!(
            engine.session_build.try_lock().is_err(),
            "session_build must be held while waiting on reload_lock"
        );
        assert_eq!(
            engine.effective_subagent_effort(),
            Some(SubagentEffort::High),
            "switch_subagent_effort must wait for reload_lock before updating effort"
        );
        drop(reload_guard);
        assert_eq!(poll_once(&mut switch), Poll::Ready(true));
        assert_eq!(
            engine.effective_subagent_effort(),
            Some(SubagentEffort::Low)
        );

        let session_guard = engine.session.try_lock().unwrap();
        let mut switch = Box::pin(engine.switch_subagent_effort_async(SubagentEffort::Medium));
        assert!(
            poll_once(&mut switch).is_pending(),
            "switch_subagent_effort must wait for session lookup"
        );
        assert_eq!(
            engine.effective_subagent_effort(),
            Some(SubagentEffort::Medium)
        );
        assert!(
            engine.session_build.try_lock().is_err(),
            "session_build must remain held across live-core lookup"
        );
        assert!(
            engine.reload_lock.try_lock().is_err(),
            "reload_lock must remain held across live-core lookup"
        );
        drop(session_guard);
        assert_eq!(poll_once(&mut switch), Poll::Ready(true));

        assert!(engine.switch_subagent_effort(SubagentEffort::Off));
        assert_eq!(
            engine.effective_subagent_effort(),
            Some(SubagentEffort::Off)
        );
    }
}
