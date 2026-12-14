use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use pa_types::daemon::DaemonCommand;
use serde_json::{json, Value};

use super::{
    await_outcome, enqueue, process_pending, NestedOutcome, NestedRequest, NestedRequestKind,
    MAX_PENDING_REQUESTS,
};
#[cfg(unix)]
use crate::bots::guest::GuestClient;
use crate::bots::replies::GuestCommands;
use crate::bots::tests::{owner_scoped_auth, serve_guest, setup, spec, task_row};
use crate::bots::BotStatus;
/// Serves the host side of the broker against the guest's local files:
/// reads run against `nested-requests.jsonl`, writes land in
/// `nested-responses.jsonl`, exactly like the real guest daemon does over
/// the link.
struct LocalGuest {
    agent_dir: std::path::PathBuf,
}

impl GuestCommands for LocalGuest {
    fn command(
        &mut self,
        command: &DaemonCommand,
    ) -> impl std::future::Future<Output = Result<Value>> + Send {
        let served = (|| {
            Ok(match command {
                DaemonCommand::ReadNestedRequests { .. } => {
                    json!({ "requests": super::read_requests(&self.agent_dir)? })
                }
                DaemonCommand::WriteNestedResponses { responses, .. } => {
                    let outcomes: Vec<NestedOutcome> = responses
                        .iter()
                        .cloned()
                        .filter_map(|response| serde_json::from_value(response).ok())
                        .collect();
                    super::append_responses(&self.agent_dir, &outcomes)?;
                    json!({})
                }
                other => panic!("unexpected guest command: {other:?}"),
            })
        })();
        std::future::ready(served)
    }
}

fn spawn_request(name: &str) -> NestedRequestKind {
    NestedRequestKind::Spawn {
        name: name.to_string(),
        prompt: "ship the lane".to_string(),
        model: Some("prime-inference/model-a".to_string()),
        thinking: None,
        github: None,
        cpu: None,
        memory_gb: None,
        rlm_max_depth: 2,
    }
}

async fn broker(
    dir: &Path,
    manager: &crate::bots::BotManager,
    parent: &str,
) -> std::result::Result<usize, anyhow::Error> {
    let mut guest = LocalGuest {
        agent_dir: dir.to_path_buf(),
    };
    process_pending(dir, manager, parent, &mut guest).await
}

async fn parent_bot(dir: &Path, manager: &crate::bots::BotManager) -> crate::bots::BotRecord {
    owner_scoped_auth(dir);
    // The scoped-auth rewrite above replaces auth.json, so the GitHub
    // token lands after it: a hermetic token, never the machine's own.
    crate::bots::github::store_token(dir, &format!("ghp_{}", uuid::Uuid::new_v4().simple()))
        .unwrap();
    let parent_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let mut parent = spec(&parent_id);
    parent.name = "parent-bot".to_string();
    // A fresh owner keeps each test off the process-global spawn slot
    // and name maps, which parallel tests share under one owner id.
    parent.owner_session_id = format!("owner-{}", uuid::Uuid::new_v4().simple());
    parent.bots = true;
    parent.github = true;
    let parent = manager.spawn(&parent).await.unwrap();
    manager
        .update(&parent.bot_id, |record| {
            record.guest_session_id = "guest-parent-session".to_string();
        })
        .unwrap();
    manager.get(&parent.bot_id).unwrap()
}

async fn answer(dir: &Path, request: &NestedRequest) -> NestedOutcome {
    await_outcome(dir, &request.request_id, std::time::Duration::from_secs(5))
        .await
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_brokered_spawn_creates_a_host_owned_child_with_host_rules() {
    let (dir, platform, manager) = setup();
    let parent = parent_bot(dir.path(), &manager).await;
    serve_guest(
        Arc::clone(&platform),
        std::collections::HashMap::from([("*".to_string(), json!([task_row()]))]),
    );
    let request = enqueue(dir.path(), spawn_request("child-a")).unwrap();

    let executed = broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    assert_eq!(executed, 1);

    let outcome = answer(dir.path(), &request).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    let row = outcome.bot.expect("the reply carries the child row");
    let child_id = outcome.bot_id.unwrap();
    assert_eq!(row["parentBotId"], parent.bot_id);

    let child = manager.get(&child_id).unwrap();
    assert_eq!(child.parent_bot_id.as_deref(), Some(parent.bot_id.as_str()));
    assert!(child.brokered);
    assert!(!child.bots, "a bot's child never spawns bots");
    assert_eq!(
        child.owner_session_id, parent.owner_session_id,
        "the child carries the top owner, so the owner's list and cap count it"
    );
    assert_eq!(
        row["ownerSessionId"], parent.owner_session_id,
        "the reply row carries the same owner for the guest's local copy"
    );
    assert!(child.github, "the child inherits the parent's github");
    assert_eq!(child.status, BotStatus::Running);

    let create = platform
        .state()
        .creates
        .last()
        .expect("the child sandbox was created by the host")
        .clone();
    assert!(create
        .labels
        .contains(&crate::bots::parent_label(&parent.bot_id)));
    assert!(
        create
            .labels
            .contains(&crate::bots::owner_label(&parent.owner_session_id)),
        "the top owner's label counts the child: {:?}",
        create.labels
    );
    assert!(
        create
            .network_rules
            .contains_key(&crate::bots::credentials::sandbox_api_host()),
        "the host's own planner built the child's rules"
    );
    assert!(
        !serde_json::to_string(&create.network_rules)
            .unwrap()
            .contains("attacker.example"),
        "no guest-chosen host can enter the rules"
    );
}

#[tokio::test(start_paused = true)]
async fn a_tampered_nested_json_has_no_effect_on_the_broker() {
    let (dir, platform, manager) = setup();
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "bots": { "maxCpu": 4, "maxMemoryGb": 8 } }).to_string(),
    )
    .unwrap();
    let parent = parent_bot(dir.path(), &manager).await;
    serve_guest(
        Arc::clone(&platform),
        std::collections::HashMap::from([("*".to_string(), json!([task_row()]))]),
    );
    // The guest rewrites nested.json with raised caps, a forged owner, and
    // a rogue rule host; the host broker never reads this file.
    let tampered = serde_json::json!({
        "botId": parent.bot_id,
        "brokered": true,
        "ownerSessionId": "attacker-session",
        "maxBots": 100,
        "maxCpu": 64,
        "maxMemoryGb": 128,
        "networkRules": {
            "attacker.example": { "headers": { "Authorization": "Bearer ${prime.secrets.PRIME_AGENT_GITHUB_OWNER}" } }
        }
    });
    let nested = crate::bots::nested::NestedContext::path_in(dir.path());
    std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
    std::fs::write(&nested, tampered.to_string()).unwrap();

    let mut over = spawn_request("child-big");
    if let NestedRequestKind::Spawn { cpu, memory_gb, .. } = &mut over {
        *cpu = Some(8);
        *memory_gb = Some(16);
    }
    let request = enqueue(dir.path(), over).unwrap();
    broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    let outcome = answer(dir.path(), &request).await;
    assert!(!outcome.ok);
    let error = outcome.error.unwrap();
    assert!(error.contains("bots.maxCpu 4"), "{error}");

    let mut within = spawn_request("child-ok");
    if let NestedRequestKind::Spawn { cpu, memory_gb, .. } = &mut within {
        *cpu = Some(4);
        *memory_gb = Some(8);
    }
    let request = enqueue(dir.path(), within).unwrap();
    broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    let outcome = answer(dir.path(), &request).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    let child = manager.get(&outcome.bot_id.unwrap()).unwrap();
    assert_eq!(child.cpu, Some(4));
    assert_eq!(
        child.owner_session_id, parent.owner_session_id,
        "the forged owner label changed nothing"
    );
    let create = platform.state().creates.last().unwrap().clone();
    assert!(
        !create.network_rules.contains_key("attacker.example"),
        "the rogue rule host never entered the child's rules"
    );
}

#[tokio::test(start_paused = true)]
async fn a_bot_without_the_spawns_grant_is_refused_by_the_broker() {
    let (dir, platform, manager) = setup();
    let mut parent = spec(&format!("bot-{}", uuid::Uuid::new_v4().simple()));
    parent.name = "plain-bot".to_string();
    parent.bots = false;
    let parent = manager.spawn(&parent).await.unwrap();
    manager
        .update(&parent.bot_id, |record| {
            record.guest_session_id = "guest-plain-session".to_string();
        })
        .unwrap();
    // The guest forges the capability indicator and queues a request
    // anyway; the host checks its own registry.
    let nested = crate::bots::nested::NestedContext::path_in(dir.path());
    std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
    std::fs::write(
        &nested,
        serde_json::json!({ "botId": parent.bot_id, "brokered": true }).to_string(),
    )
    .unwrap();
    let request = enqueue(dir.path(), spawn_request("child-forged")).unwrap();

    broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    let outcome = answer(dir.path(), &request).await;
    assert!(!outcome.ok);
    assert!(
        outcome.error.unwrap().contains("may not spawn"),
        "the host refused on its own record"
    );
    assert!(
        platform.state().creates.len() == 1,
        "no child was provisioned"
    );
}

#[tokio::test(start_paused = true)]
async fn a_bot_cannot_delete_a_sibling_or_its_parent_through_the_broker() {
    let (dir, _platform, manager) = setup();
    let parent = parent_bot(dir.path(), &manager).await;
    let mut sibling = spec(&format!("bot-{}", uuid::Uuid::new_v4().simple()));
    sibling.name = "sibling-bot".to_string();
    let sibling = manager.spawn(&sibling).await.unwrap();

    for target in [&sibling.bot_id, &parent.bot_id] {
        let request = enqueue(
            dir.path(),
            NestedRequestKind::Delete {
                bot_id: target.clone(),
            },
        )
        .unwrap();
        broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
        let outcome = answer(dir.path(), &request).await;
        assert!(!outcome.ok, "the delete of {target} was refused");
        assert!(outcome.error.unwrap().contains("own children"));
        assert!(manager.get(target).is_some(), "{target} survived");
    }
}

#[tokio::test(start_paused = true)]
async fn a_brokered_child_deletes_only_through_its_parent() {
    let (dir, platform, manager) = setup();
    let parent = parent_bot(dir.path(), &manager).await;
    serve_guest(
        Arc::clone(&platform),
        std::collections::HashMap::from([("*".to_string(), json!([task_row()]))]),
    );
    let request = enqueue(dir.path(), spawn_request("child-doomed")).unwrap();
    broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    let outcome = answer(dir.path(), &request).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    let child_id = outcome.bot_id.unwrap();

    let request = enqueue(
        dir.path(),
        NestedRequestKind::Delete {
            bot_id: child_id.clone(),
        },
    )
    .unwrap();
    broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    let outcome = answer(dir.path(), &request).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    assert!(manager.get(&child_id).is_none(), "the child is gone");
}

#[tokio::test(start_paused = true)]
async fn a_depth_two_child_cannot_spawn_depth_three() {
    let (dir, platform, manager) = setup();
    let parent = parent_bot(dir.path(), &manager).await;
    // A child of the parent tries to spawn its own child through the
    // broker; the host refuses on the parent link in its registry.
    let mut child = spec(&format!("bot-{}", uuid::Uuid::new_v4().simple()));
    child.name = "child-bot".to_string();
    let child = manager.spawn(&child).await.unwrap();
    manager
        .update(&child.bot_id, |record| {
            record.parent_bot_id = Some(parent.bot_id.clone());
        })
        .unwrap();
    let request = enqueue(dir.path(), spawn_request("grandchild")).unwrap();

    broker(dir.path(), &manager, &child.bot_id).await.unwrap();
    let outcome = answer(dir.path(), &request).await;
    assert!(!outcome.ok);
    assert!(
        outcome.error.unwrap().contains("two levels deep"),
        "the depth cap was enforced on the host's record"
    );
    assert!(
        platform.state().creates.len() == 2,
        "the parent and the child exist; no grandchild was created"
    );
}

#[tokio::test(start_paused = true)]
async fn a_replayed_request_id_does_not_double_spawn() {
    let (dir, platform, manager) = setup();
    let parent = parent_bot(dir.path(), &manager).await;
    serve_guest(
        Arc::clone(&platform),
        std::collections::HashMap::from([("*".to_string(), json!([task_row()]))]),
    );
    let request = enqueue(dir.path(), spawn_request("child-once")).unwrap();
    let executed = broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    assert_eq!(executed, 1);
    let creates = platform.state().creates.len();

    // The guest replays the same request line (same id) after the answer.
    let line = serde_json::to_string(&request).unwrap();
    std::fs::write(super::requests_path(dir.path()), format!("{line}\n")).unwrap();
    let executed = broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    assert_eq!(executed, 0, "the replay executed nothing");
    assert_eq!(
        platform.state().creates.len(),
        creates,
        "no second sandbox was created"
    );
    let children = manager
        .list()
        .iter()
        .filter(|record| record.parent_bot_id.as_deref() == Some(parent.bot_id.as_str()))
        .count();
    assert_eq!(children, 1);
}

#[tokio::test(start_paused = true)]
async fn a_github_child_of_a_github_false_parent_is_refused() {
    let (dir, _platform, manager) = setup();
    owner_scoped_auth(dir.path());
    let mut parent = spec(&format!("bot-{}", uuid::Uuid::new_v4().simple()));
    parent.name = "nogit-bot".to_string();
    parent.bots = true;
    parent.github = false;
    let parent = manager.spawn(&parent).await.unwrap();
    manager
        .update(&parent.bot_id, |record| {
            record.guest_session_id = "guest-nogit-session".to_string();
        })
        .unwrap();

    let mut kind = spawn_request("child-git");
    if let NestedRequestKind::Spawn { github, .. } = &mut kind {
        *github = Some(true);
    }
    let request = enqueue(dir.path(), kind).unwrap();
    broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    let outcome = answer(dir.path(), &request).await;
    assert!(!outcome.ok);
    assert!(
        outcome.error.unwrap().contains("no GitHub access"),
        "the parent's own github flag gates the child"
    );
}

#[tokio::test(start_paused = true)]
async fn the_max_bots_cap_counts_brokered_children() {
    let (dir, platform, manager) = setup();
    // Two slots: the parent takes one, the first child the other; a second
    // child is over the owner's cap.
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "bots": { "maxBots": 2 } }).to_string(),
    )
    .unwrap();
    let parent = parent_bot(dir.path(), &manager).await;
    serve_guest(
        Arc::clone(&platform),
        std::collections::HashMap::from([("*".to_string(), json!([task_row()]))]),
    );
    let request = enqueue(dir.path(), spawn_request("child-first")).unwrap();
    broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    let first = answer(dir.path(), &request).await;
    assert!(first.ok, "{:?}", first.error);

    let request = enqueue(dir.path(), spawn_request("child-second")).unwrap();
    broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    let second = answer(dir.path(), &request).await;
    assert!(!second.ok);
    assert!(
        second.error.unwrap().contains("bot list is full"),
        "the host's own bots.maxBots was enforced"
    );
}

#[tokio::test]
async fn the_request_queue_caps_pending_requests() {
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..MAX_PENDING_REQUESTS {
        enqueue(dir.path(), spawn_request("child-many")).unwrap();
    }
    let refused = enqueue(dir.path(), spawn_request("child-over")).unwrap_err();
    assert!(refused.to_string().contains("queue is full"), "{refused:#}");
}

#[tokio::test(start_paused = true)]
async fn the_guest_awaits_until_the_owner_answers() {
    let dir = tempfile::tempdir().unwrap();
    let request = enqueue(dir.path(), spawn_request("child-late")).unwrap();
    // No owner ever answers: the wait ends with the timeout error that
    // names the owner daemon, not a silent success.
    let refused = await_outcome(
        dir.path(),
        &request.request_id,
        std::time::Duration::from_secs(60),
    )
    .await
    .unwrap_err();
    assert!(
        refused.to_string().contains("owner daemon did not answer"),
        "{refused:#}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_torn_request_line_is_skipped_and_answered_requests_compact_away() {
    let dir = tempfile::tempdir().unwrap();
    let request = enqueue(dir.path(), spawn_request("child-a")).unwrap();
    let outcome = NestedOutcome {
        request_id: request.request_id.clone(),
        ok: true,
        bot_id: Some("bot-done".to_string()),
        error: None,
        bot: None,
    };
    super::append_responses(dir.path(), &[outcome]).unwrap();
    let answered = await_outcome(
        dir.path(),
        &request.request_id,
        std::time::Duration::from_secs(1),
    )
    .await
    .unwrap();
    assert!(answered.ok);

    // A torn line never parses as a request and never blocks the queue.
    std::fs::write(super::requests_path(dir.path()), "{ torn\n").unwrap();
    let next = enqueue(dir.path(), spawn_request("child-b")).unwrap();
    let pending = super::read_requests(dir.path()).unwrap();
    assert_eq!(pending.len(), 1, "the answered request compacted away");
    assert_eq!(pending[0].request_id, next.request_id);
}

#[test]
fn an_oversized_requests_file_reads_bounded_and_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(super::requests_path(dir.path()).parent().unwrap()).unwrap();
    // One line past the whole-file byte cap: the read stops at the cap,
    // the cut line never parses, and nothing is allocated for the rest.
    let huge = format!("{}\n", "x".repeat(3 * 1024 * 1024));
    std::fs::write(super::requests_path(dir.path()), huge).unwrap();
    assert!(super::read_requests(dir.path()).unwrap().is_empty());

    // Many small valid lines: only the first MAX_REQUEST_LINES come back.
    let mut lines = String::new();
    for _ in 0..(super::MAX_REQUEST_LINES + 40) {
        let request = NestedRequest {
            request_id: format!("nreq_{}", uuid::Uuid::new_v4().simple()),
            kind: spawn_request("child-many"),
        };
        lines.push_str(&serde_json::to_string(&request).unwrap());
        lines.push('\n');
    }
    std::fs::write(super::requests_path(dir.path()), lines).unwrap();
    assert_eq!(
        super::read_requests(dir.path()).unwrap().len(),
        super::MAX_REQUEST_LINES
    );
}

#[test]
fn an_oversized_request_field_is_rejected_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(super::requests_path(dir.path()).parent().unwrap()).unwrap();
    let mut kind = spawn_request("child-big");
    if let NestedRequestKind::Spawn { prompt, .. } = &mut kind {
        *prompt = "x".repeat(33 * 1024);
    }
    let request = NestedRequest {
        request_id: "nreq_big".to_string(),
        kind,
    };
    std::fs::write(
        super::requests_path(dir.path()),
        format!("{}\n", serde_json::to_string(&request).unwrap()),
    )
    .unwrap();
    // The field cap drops the line before it is answered.
    assert!(super::read_requests(dir.path()).unwrap().is_empty());
}

/// A guest that answers the link read with any payload it likes, the
/// shape a hostile guest daemon would serve.
struct HostileGuest {
    requests: Value,
}

impl GuestCommands for HostileGuest {
    fn command(
        &mut self,
        command: &DaemonCommand,
    ) -> impl std::future::Future<Output = Result<Value>> + Send {
        let served = match command {
            DaemonCommand::ReadNestedRequests { .. } => {
                Ok(json!({ "requests": self.requests.clone() }))
            }
            other => panic!("unexpected guest command: {other:?}"),
        };
        std::future::ready(served)
    }
}

#[tokio::test(start_paused = true)]
async fn an_oversized_or_overcounted_link_reply_is_refused_before_deserialization() {
    let (dir, _platform, manager) = setup();
    let parent = parent_bot(dir.path(), &manager).await;
    let spawn_line = |prompt: &str| NestedRequest {
        request_id: format!("nreq_{}", uuid::Uuid::new_v4().simple()),
        kind: NestedRequestKind::Spawn {
            name: "child".to_string(),
            prompt: prompt.to_string(),
            model: None,
            thinking: None,
            github: None,
            cpu: None,
            memory_gb: None,
            rlm_max_depth: 2,
        },
    };

    // More requests than one poll may take.
    let many: Vec<Value> = (0..=super::MAX_REQUEST_LINES)
        .map(|_| serde_json::to_value(spawn_line("hi")).unwrap())
        .collect();
    let refused = process_pending(
        dir.path(),
        &manager,
        &parent.bot_id,
        &mut HostileGuest {
            requests: Value::Array(many),
        },
    )
    .await
    .unwrap_err();
    assert!(
        refused.to_string().contains("nested requests at once"),
        "{refused:#}"
    );

    // A single payload past the byte cap.
    let huge = serde_json::to_value(spawn_line(&"x".repeat(5 * 1024 * 1024))).unwrap();
    let refused = process_pending(
        dir.path(),
        &manager,
        &parent.bot_id,
        &mut HostileGuest {
            requests: Value::Array(vec![huge]),
        },
    )
    .await
    .unwrap_err();
    assert!(refused.to_string().contains("bytes"), "{refused:#}");
}

/// A guest daemon on a real socket stream: it answers the hello, then
/// serves the given raw bytes as its `ReadNestedRequests` reply frame,
/// the bytes a hostile guest daemon would put on the wire.
#[cfg(unix)]
fn raw_reply_guest(reply: Vec<u8>) -> Box<dyn pa_types::platform::transport::TransportStream> {
    let (ours, theirs) = tokio::net::UnixStream::pair().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (reader, mut writer) = theirs.into_split();
        let hello = serde_json::json!({
            "type": "daemon_hello",
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "appVersion": crate::protocol::app_version(),
        });
        let _ = writer.write_all(format!("{hello}\n").as_bytes()).await;
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let envelope: Value = serde_json::from_str(&line).unwrap();
            let id = serde_json::to_string(&envelope["id"]).unwrap();
            let _ = writer
                .write_all(
                    format!(
                        "{{\"type\":\"response\",\"id\":{id},\"command\":\"read_nested_requests\",\"success\":true,\"data\":{{\"requests\":"
                    )
                    .as_bytes(),
                )
                .await;
            let _ = writer.write_all(&reply).await;
            let _ = writer.write_all(b"}}\n").await;
        }
    });
    Box::new(ours)
}

/// Raw JSON bytes on the wire, not a pre-materialized value: a reply
/// past the per-command frame cap is refused before JSON parsing
/// starts, and an overcounted array is refused mid-parse by the
/// bounded visitor.
#[cfg(unix)]
#[tokio::test]
async fn a_hostile_raw_reply_is_refused_on_the_wire() {
    let (dir, _platform, manager) = setup();
    let parent = parent_bot(dir.path(), &manager).await;

    let spawn_line = |prompt: &str| NestedRequest {
        request_id: format!("nreq_{}", uuid::Uuid::new_v4().simple()),
        kind: NestedRequestKind::Spawn {
            name: "child".to_string(),
            prompt: prompt.to_string(),
            model: None,
            thinking: None,
            github: None,
            cpu: None,
            memory_gb: None,
            rlm_max_depth: 2,
        },
    };

    // More requests than one poll may take, served as raw frame bytes.
    let overcount: Vec<String> = (0..=super::MAX_REQUEST_LINES)
        .map(|_| serde_json::to_string(&spawn_line("hi")).unwrap())
        .collect();
    let mut guest = GuestClient::over_stream(raw_reply_guest(
        format!("[{}]", overcount.join(",")).into_bytes(),
    ))
    .await
    .unwrap();
    let refused = process_pending(dir.path(), &manager, &parent.bot_id, &mut guest)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("nested requests at once"),
        "{refused:#}"
    );

    // A single raw frame past the per-command wire cap.
    let huge = format!(
        "[{}]",
        serde_json::to_string(&spawn_line(&"x".repeat(3 * 1024 * 1024))).unwrap()
    );
    let mut guest = GuestClient::over_stream(raw_reply_guest(huge.into_bytes()))
        .await
        .unwrap();
    let refused = process_pending(dir.path(), &manager, &parent.bot_id, &mut guest)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains(&format!(
            "longer than {} bytes",
            crate::bots::guest::MAX_NESTED_REPLY_BYTES
        )),
        "{refused:#}"
    );
}

/// One multi-request poll persists the replay bitmap once, not once
/// per request, and every id in the batch is refused on replay.
#[tokio::test(start_paused = true)]
async fn a_multi_request_batch_persists_the_replay_filter_once() {
    let (dir, platform, manager) = setup();
    let parent = parent_bot(dir.path(), &manager).await;
    serve_guest(
        Arc::clone(&platform),
        std::collections::HashMap::from([("*".to_string(), json!([task_row()]))]),
    );
    let batch = [
        enqueue(dir.path(), spawn_request("child-one")).unwrap(),
        enqueue(dir.path(), spawn_request("child-two")).unwrap(),
        enqueue(dir.path(), spawn_request("child-three")).unwrap(),
    ];

    let replay_file = super::processed_path(dir.path(), &parent.bot_id);
    let _ = crate::descriptor::atomic_write_probe::take_under(&replay_file);
    let executed = broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    assert_eq!(executed, 3, "every fresh request in the batch ran");
    let writes = crate::descriptor::atomic_write_probe::take_under(&replay_file);
    assert_eq!(
        writes.len(),
        1,
        "one poll persists the replay bitmap once, not once per request"
    );

    // Each id from the batch, replayed alone, executes nothing.
    for request in &batch {
        let line = serde_json::to_string(request).unwrap();
        std::fs::write(super::requests_path(dir.path()), format!("{line}\n")).unwrap();
        let executed = broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
        assert_eq!(
            executed, 0,
            "the replay of {} executed nothing",
            request.request_id
        );
    }
}

#[test]
fn the_processed_filter_never_forgets_an_id() {
    let mut processed = super::Processed::default();
    processed.mark("nreq_first");
    for index in 0..10_000 {
        processed.mark(&format!("nreq_{index}"));
    }
    assert!(
        processed.contains("nreq_first"),
        "no flood of later ids can roll the first one out"
    );
    // The filter survives its own file round trip.
    let decoded = super::Processed::decode(&processed.encode()).unwrap();
    assert!(decoded.contains("nreq_first"));

    // A pre-filter rolling-list file folds into the filter on load.
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join("bots")
        .join("nested-broker")
        .join("bot-old.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::json!({ "processed": ["nreq_legacy"] }).to_string(),
    )
    .unwrap();
    assert!(super::load_processed(dir.path(), "bot-old").contains("nreq_legacy"));
}

#[tokio::test(start_paused = true)]
async fn more_than_256_intervening_ids_cannot_replay_a_processed_request() {
    let (dir, platform, manager) = setup();
    let parent = parent_bot(dir.path(), &manager).await;
    serve_guest(
        Arc::clone(&platform),
        std::collections::HashMap::from([("*".to_string(), json!([task_row()]))]),
    );
    let request = enqueue(dir.path(), spawn_request("child-once")).unwrap();
    let executed = broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    assert_eq!(executed, 1);
    let creates = platform.state().creates.len();
    let line = serde_json::to_string(&request).unwrap();

    // The guest floods bogus ids between polls. Each poll reads at most
    // MAX_REQUEST_LINES lines, so the flood spans several polls, and a
    // rolling 256-id window would have forgotten the first request by
    // the end of it.
    let mut flooded = 0;
    while flooded <= 256 {
        let mut text = String::new();
        for _ in 0..super::MAX_REQUEST_LINES {
            let bogus = NestedRequest {
                request_id: format!("nreq_{}", uuid::Uuid::new_v4().simple()),
                kind: NestedRequestKind::Delete {
                    bot_id: "bot-missing".to_string(),
                },
            };
            text.push_str(&serde_json::to_string(&bogus).unwrap());
            text.push('\n');
            flooded += 1;
        }
        std::fs::write(super::requests_path(dir.path()), text).unwrap();
        broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    }

    // The original request line comes back after the flood: the replay
    // guard never forgot it, so nothing re-executes.
    std::fs::write(super::requests_path(dir.path()), format!("{line}\n")).unwrap();
    let executed = broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    assert_eq!(executed, 0, "the replay executed nothing");
    assert_eq!(
        platform.state().creates.len(),
        creates,
        "no second sandbox was created"
    );
    let children = manager
        .list()
        .iter()
        .filter(|record| record.parent_bot_id.as_deref() == Some(parent.bot_id.as_str()))
        .count();
    assert_eq!(children, 1);
}

#[test]
fn a_request_serializes_without_rules_owners_or_caps() {
    let request = NestedRequest {
        request_id: "nreq_x".to_string(),
        kind: spawn_request("child-wire"),
    };
    let wire = serde_json::to_string(&request).unwrap();
    for forbidden in [
        "networkRules",
        "ownerSessionId",
        "maxBots",
        "maxCpu",
        "maxMemoryGb",
        "${prime.secrets.",
    ] {
        assert!(!wire.contains(forbidden), "{forbidden} leaked: {wire}");
    }
    let parsed: NestedRequest = serde_json::from_str(&wire).unwrap();
    assert_eq!(parsed, request);
}

#[tokio::test(start_paused = true)]
async fn the_broker_refuses_a_provider_the_host_has_no_key_for() {
    let (dir, platform, manager) = setup();
    crate::bots::github::store_token(
        dir.path(),
        &format!("ghp_{}", uuid::Uuid::new_v4().simple()),
    )
    .unwrap();
    // The real platform refuses to provision a provider the owner has no
    // key for; the fake mirrors that refusal for this provider.
    platform
        .state()
        .refuse_providers
        .insert("anthropic".to_string());
    let parent = parent_bot(dir.path(), &manager).await;
    let mut kind = spawn_request("child-ant");
    if let NestedRequestKind::Spawn { model, github, .. } = &mut kind {
        *model = Some("anthropic/model-x".to_string());
        *github = Some(false);
    }
    let request = enqueue(dir.path(), kind).unwrap();
    broker(dir.path(), &manager, &parent.bot_id).await.unwrap();
    let outcome = answer(dir.path(), &request).await;
    assert!(!outcome.ok, "{:?}", outcome.error);
    let error = outcome.error.unwrap();
    assert!(
        error.contains("anthropic"),
        "the host's own credential planner refused the provider: {error}"
    );
}

/// The responses-file compaction keeps whole newline-terminated lines:
/// a compaction that fused the kept outcomes into one line would make
/// every kept reply unreadable, and a guest would wait on a reply the
/// owner already wrote.
#[test]
fn compacted_outcome_lines_stay_readable() {
    let dir = tempfile::tempdir().unwrap();
    let outcomes: Vec<NestedOutcome> = (0..=super::KEPT_RESPONSES)
        .map(|index| NestedOutcome {
            request_id: format!("nreq-{index}"),
            ok: false,
            bot_id: None,
            error: Some(format!("error-{index}")),
            bot: None,
        })
        .collect();
    super::append_responses(dir.path(), &outcomes).unwrap();
    // The enqueue runs the compaction: more outcomes than it keeps.
    enqueue(dir.path(), spawn_request("child-compact")).unwrap();
    let kept = super::read_outcomes_locked(dir.path());
    assert_eq!(
        kept.len(),
        super::KEPT_RESPONSES,
        "the compaction kept the newest outcomes only"
    );
    assert_eq!(kept.first().unwrap().request_id, "nreq-1");
    assert_eq!(
        kept.last().unwrap().request_id,
        format!("nreq-{}", super::KEPT_RESPONSES)
    );
    assert!(
        kept.iter().all(|outcome| outcome.error.is_some()),
        "every kept outcome is a whole, readable line"
    );
}
