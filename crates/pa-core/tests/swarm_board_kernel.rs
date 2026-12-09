#![allow(clippy::too_many_lines)]

use std::path::PathBuf;

use pa_core::kernel::shared::HostRequestPayload;
use pa_core::session::manager::{NewSessionOptions, SessionManager};
use pa_core::session_engine::runtime_wiring::{wire_session_runtime, RlmWiring};
use pa_core::session_engine::swarm_board::{swarm_board_path, SWARM_BOARD_FILE_NAME};
use serde_json::{json, Value};

struct Session {
    manager: SessionManager,
    log_path: Option<PathBuf>,
}

fn session_in(
    cwd: &std::path::Path,
    session_dir: &std::path::Path,
    parent: Option<&std::path::Path>,
    depth: Option<u64>,
) -> Session {
    std::fs::create_dir_all(session_dir).expect("session dir");
    let mut manager = SessionManager::persisted(cwd, session_dir);
    manager.new_session(&NewSessionOptions {
        parent_session: parent.map(|path| path.display().to_string()),
        rlm_depth: depth,
        ..Default::default()
    });
    manager
        .flush_now()
        .expect("the durable session file exists");
    Session {
        log_path: manager.get_session_file().map(PathBuf::from),
        manager,
    }
}

fn wired(session: Session) -> pa_core::session_engine::runtime_wiring::SessionKernelWiring {
    wire_session_runtime(
        session.manager,
        std::path::Path::new("/tmp"),
        RlmWiring {
            board_log_path: session.log_path,
            ..Default::default()
        },
        None,
        None,
    )
}

async fn call(
    wiring: &pa_core::session_engine::runtime_wiring::SessionKernelWiring,
    request_type: &str,
    data: Value,
) -> Value {
    let handler = wiring
        .handlers
        .get(request_type)
        .unwrap_or_else(|| panic!("{request_type} handler registered"))
        .clone();
    handler(HostRequestPayload { data })
        .await
        .unwrap_or_else(|error| panic!("{request_type} failed: {error}"))
}

#[tokio::test]
async fn parent_child_and_grandchild_share_one_board() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent = dir.path().join("agent");
    let sessions = agent.join("sessions");

    let parent = session_in(dir.path(), &sessions, None, None);
    let parent_file = parent.log_path.clone().expect("parent session file");
    let parent_id = parent.manager.get_session_id().to_string();
    let parent = wired(parent);

    let child_dir = agent
        .join("session-artifacts")
        .join(&parent_id)
        .join("sub-1");
    let child_durable = session_in(dir.path(), &child_dir, Some(&parent_file), Some(1));
    let child_file = child_durable.log_path.clone().expect("child session file");
    let child_id = child_durable.manager.get_session_id().to_string();
    let mut child_manager = SessionManager::in_memory_in_session_dir(dir.path(), &child_dir);
    child_manager.new_session(&NewSessionOptions {
        id: Some(child_id.clone()),
        ..Default::default()
    });
    let child = wired(Session {
        manager: child_manager,
        log_path: Some(child_file.clone()),
    });

    let grandchild_dir = agent
        .join("session-artifacts")
        .join(&child_id)
        .join("sub-2");
    let grandchild = wired(session_in(
        dir.path(),
        &grandchild_dir,
        Some(&child_file),
        Some(2),
    ));

    let expected = agent
        .join("session-artifacts")
        .join(&parent_id)
        .join(SWARM_BOARD_FILE_NAME);
    assert_eq!(swarm_board_path(Some(&parent_file)), Some(expected.clone()));

    let posted = call(
        &parent,
        "rlm.board.post",
        json!({ "topic": "ops", "message": "parent kick-off", "key": "status", "metadata": { "phase": 1 } }),
    )
    .await;
    assert_eq!(posted["post"]["seq"], 1);
    assert!(
        expected.is_file(),
        "the board file exists at {}",
        expected.display()
    );
    for (label, reader) in [("child", &child), ("grandchild", &grandchild)] {
        let read = call(
            reader,
            "rlm.board.read",
            json!({ "topic": "ops", "since_seq": 0, "limit": 10 }),
        )
        .await;
        assert_eq!(
            read["posts"][0]["message"], "parent kick-off",
            "{label} sees the parent's post"
        );
        assert_eq!(read["latest_seq"], 1);
    }

    let claimed = call(
        &child,
        "rlm.board.claim",
        json!({ "key": "build-lane", "ttl_ms": 60_000, "note": "child owns the lane" }),
    )
    .await;
    assert_eq!(claimed["acquired"], true);
    assert_eq!(claimed["claim"]["owner_session_id"], child_id);
    for (label, rival) in [("parent", &parent), ("grandchild", &grandchild)] {
        let refused = call(
            rival,
            "rlm.board.claim",
            json!({ "key": "build-lane", "ttl_ms": 60_000 }),
        )
        .await;
        assert_eq!(refused["acquired"], false, "{label} is refused");
        assert_eq!(refused["claim"]["owner_session_id"], child_id);
        let stolen = call(rival, "rlm.board.release", json!({ "key": "build-lane" })).await;
        assert_eq!(stolen["released"], false, "{label} cannot release it");
    }
    let renewed = call(
        &child,
        "rlm.board.claim",
        json!({ "key": "build-lane", "ttl_ms": 60_000 }),
    )
    .await;
    assert_eq!(renewed["acquired"], true, "the owner renews");

    call(
        &parent,
        "rlm.board.vote",
        json!({ "proposal_id": "p-1", "choice": "red" }),
    )
    .await;
    call(
        &child,
        "rlm.board.vote",
        json!({ "proposal_id": "p-1", "choice": "blue" }),
    )
    .await;
    call(
        &grandchild,
        "rlm.board.vote",
        json!({ "proposal_id": "p-1", "choice": "red" }),
    )
    .await;
    let tally = call(
        &grandchild,
        "rlm.board.tally",
        json!({ "proposal_id": "p-1", "quorum": 3 }),
    )
    .await;
    assert_eq!(tally["counts"], json!({ "blue": 1, "red": 2 }));
    assert_eq!(tally["total_voters"], 3);
    assert_eq!(tally["quorum_met"], true);
    assert_eq!(tally["leader"], "red");
    assert_eq!(tally["tied"], false);

    let store: Value = serde_json::from_str(&std::fs::read_to_string(&expected).unwrap()).unwrap();
    assert_eq!(store["posts"].as_array().unwrap().len(), 1);
    assert_eq!(store["votes"]["p-1"].as_object().unwrap().len(), 3);
    assert_eq!(store["claims"]["build-lane"]["owner_session_id"], child_id);
}

#[tokio::test]
async fn unflushed_child_wires_the_trees_board() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent = dir.path().join("agent");
    let sessions = agent.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();

    let parent = session_in(dir.path(), &sessions, None, None);
    let parent_file = parent.log_path.clone().expect("parent session file");
    let parent_id = parent.manager.get_session_id().to_string();
    let parent = wired(parent);

    let child_dir = agent
        .join("session-artifacts")
        .join(&parent_id)
        .join("sub-1");
    std::fs::create_dir_all(&child_dir).unwrap();
    let mut child_manager = SessionManager::persisted(dir.path(), &child_dir);
    child_manager.new_session(&NewSessionOptions {
        parent_session: Some(parent_file.display().to_string()),
        rlm_depth: Some(1),
        ..Default::default()
    });
    assert!(
        !child_manager.get_session_file().unwrap().exists(),
        "the child's file is not flushed yet"
    );
    let child = wired(Session {
        manager: child_manager,
        log_path: None,
    });

    let posted = call(
        &child,
        "rlm.board.post",
        json!({ "topic": "ops", "message": "from the unflushed child" }),
    )
    .await;
    assert_eq!(posted["post"]["seq"], 1);
    let expected = agent
        .join("session-artifacts")
        .join(&parent_id)
        .join(SWARM_BOARD_FILE_NAME);
    assert!(
        expected.is_file(),
        "the post landed on the tree's board at {}",
        expected.display()
    );
    let read = call(&parent, "rlm.board.read", json!({ "topic": "ops" })).await;
    assert_eq!(read["posts"][0]["message"], "from the unflushed child");
}

/// A session without a durable file (an unpersisted print root) answers the
/// instructive refusal instead of writing a board elsewhere.
#[tokio::test]
async fn unpersisted_session_refuses_board_requests() {
    let wiring = wired(Session {
        manager: SessionManager::in_memory(std::path::Path::new("/tmp")),
        log_path: None,
    });
    let handler = wiring
        .handlers
        .get("rlm.board.read")
        .expect("the board handlers register regardless")
        .clone();
    let error = handler(HostRequestPayload { data: json!({}) })
        .await
        .expect_err("no durable session tree");
    assert!(error.to_string().contains("no durable session file"));
}
