use super::*;
use serde_json::json;

fn author(session_id: &str) -> BoardAuthor {
    BoardAuthor {
        name: Some(format!("agent-{session_id}")),
        session_id: session_id.to_string(),
    }
}

fn board_file(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join(SWARM_BOARD_FILE_NAME);
    board_post(&path, &author("root"), "ops", "first post", None, None).unwrap();
    path
}

/// Posts append with monotonic seqs; a keyed post upserts in place with
/// a fresh seq at the tail, and a different topic's keyed post never
/// collides.
#[test]
fn post_appends_and_keyed_upserts_in_place() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    let second = board_post(&board, &author("root"), "ops", "second post", None, None).unwrap();
    assert_eq!(second["post"]["seq"], 2);
    assert_eq!(second["updated"], false);

    let keyed = board_post(
        &board,
        &author("child-1"),
        "ops",
        "the keyed status",
        Some("status"),
        Some(json!({ "step": 1 })),
    )
    .unwrap();
    assert_eq!(keyed["post"]["seq"], 3);
    assert_eq!(keyed["post"]["author_session_id"], "child-1");

    let updated = board_post(
        &board,
        &author("child-2"),
        "ops",
        "the keyed status, revised",
        Some("status"),
        Some(json!({ "step": 2 })),
    )
    .unwrap();
    assert_eq!(updated["updated"], true);
    assert_eq!(
        updated["post"]["seq"], 4,
        "the keyed upsert takes a fresh seq"
    );
    assert_eq!(updated["post"]["message"], "the keyed status, revised");
    assert_eq!(updated["post"]["author_session_id"], "child-2");

    // A since_seq poller observes the revision: seq 3 was consumed, the
    // rewrite lands as 4.
    let polled = board_read(&board, Some("ops"), 3, 10).unwrap();
    assert_eq!(polled["posts"].as_array().unwrap().len(), 1);
    assert_eq!(polled["posts"][0]["seq"], 4);
    assert_eq!(polled["posts"][0]["message"], "the keyed status, revised");
    assert_eq!(polled["latest_seq"], 4);

    // The revision moved to the tail: the log stays sorted by seq.
    let all = board_read(&board, None, 0, 10).unwrap();
    let seqs: Vec<u64> = all["posts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|post| post["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, [1, 2, 4]);

    // The same key in another topic is a different post.
    let other_topic = board_post(
        &board,
        &author("child-2"),
        "other",
        "unrelated keyed post",
        Some("status"),
        None,
    )
    .unwrap();
    assert_eq!(other_topic["updated"], false);
    assert_eq!(other_topic["post"]["seq"], 5);
}

/// An omitted `metadata` on a keyed upsert preserves the stored row's
/// metadata; a provided one overwrites it.
#[test]
fn keyed_upsert_preserves_metadata_when_omitted() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    board_post(
        &board,
        &author("root"),
        "ops",
        "the keyed status",
        Some("status"),
        Some(json!({ "step": 1 })),
    )
    .unwrap();
    // Omitted metadata: the stored metadata survives the update.
    let updated = board_post(
        &board,
        &author("root"),
        "ops",
        "revised",
        Some("status"),
        None,
    )
    .unwrap();
    assert_eq!(updated["updated"], true);
    assert_eq!(updated["post"]["metadata"], json!({ "step": 1 }));
    // Provided metadata: the stored metadata is replaced.
    let replaced = board_post(
        &board,
        &author("root"),
        "ops",
        "revised again",
        Some("status"),
        Some(json!({ "step": 2 })),
    )
    .unwrap();
    assert_eq!(replaced["post"]["metadata"], json!({ "step": 2 }));
}

/// The very first board request on a fresh root session — a read as
/// much as a write — succeeds even though the artifact directory does
/// not exist yet: the lock creates the parent before acquiring.
#[test]
fn first_request_on_a_fresh_root_creates_the_artifact_dir() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = dir
        .path()
        .join("session-artifacts")
        .join("fresh-root")
        .join(SWARM_BOARD_FILE_NAME);
    assert!(
        !board.parent().unwrap().exists(),
        "the artifact dir does not exist yet"
    );
    let read = board_read(&board, None, 0, 10).unwrap();
    assert_eq!(read["posts"].as_array().unwrap().len(), 0);
    assert_eq!(read["latest_seq"], 0);
    let posted = board_post(&board, &author("root"), "ops", "first post", None, None).unwrap();
    assert_eq!(posted["post"]["seq"], 1);
    assert_eq!(
        board_claim(&board, &author("root"), "lane-1", 60_000, "").unwrap()["acquired"],
        true
    );
    board_vote(&board, &author("root"), "p-1", "yes", "").unwrap();
    assert_eq!(
        board_tally(&board, "p-1", None).unwrap()["counts"],
        json!({ "yes": 1 })
    );
    assert!(board.is_file(), "the board file was created");
}

/// The board lock is an OS advisory lock on a sidecar file: a rival
/// open contends while the guard holds it, and the lock releases on
/// drop. There is no stale-lock reclamation to race a live holder.
#[test]
fn board_lock_is_an_os_advisory_lock_without_reclaim() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = dir.path().join(SWARM_BOARD_FILE_NAME);
    let lock_path = board_lock_path(&board);
    {
        let _lock = lock_board(&board).unwrap();
        assert!(
            lock_path.is_file(),
            "the advisory-lock sidecar exists beside the board file"
        );
        // A second open contends: the OS lock rides the guard's open
        // file description, held until the guard drops.
        let rival = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert_eq!(
            crate::platform::try_lock_exclusive(&rival)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::WouldBlock,
            "a live holder is never reclaimable: the rival must contend"
        );
    }
    // Released on drop: a fresh acquisition succeeds, and a rival
    // open no longer contends once that acquisition drops too.
    drop(lock_board(&board).unwrap());
    let rival = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    crate::platform::try_lock_exclusive(&rival).unwrap();
}

/// The post cap keeps the newest posts and `latest_seq` keeps counting.
#[test]
fn post_cap_keeps_the_newest_posts() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = dir.path().join(SWARM_BOARD_FILE_NAME);
    for seq in 0..(SWARM_BOARD_MAX_POSTS + 25) {
        board_post(
            &board,
            &author("root"),
            "ops",
            &format!("post {seq}"),
            None,
            None,
        )
        .unwrap();
    }
    // The read page is limit-bounded; the cap itself is the store's.
    let read = board_read(&board, None, 0, SWARM_BOARD_READ_LIMIT_MAX).unwrap();
    assert_eq!(
        read["posts"].as_array().unwrap().len(),
        SWARM_BOARD_READ_LIMIT_MAX
    );
    let store: BoardStore =
        serde_json::from_str(&std::fs::read_to_string(&board).unwrap()).unwrap();
    assert_eq!(store.posts.len(), SWARM_BOARD_MAX_POSTS);
    assert_eq!(
        store.posts.first().unwrap().message,
        "post 25",
        "the oldest posts drained first"
    );
    assert_eq!(
        read["latest_seq"],
        json!((SWARM_BOARD_MAX_POSTS + 25) as u64),
        "latest_seq stays the assigned counter"
    );
}

/// Read filters by topic, honors the exclusive `since_seq` cursor, and
/// bounds the page.
#[test]
fn read_filters_topic_since_seq_and_limit() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    board_post(&board, &author("root"), "alpha", "a1", None, None).unwrap();
    board_post(&board, &author("root"), "beta", "b1", None, None).unwrap();
    board_post(&board, &author("root"), "alpha", "a2", None, None).unwrap();

    let all = board_read(&board, None, 0, 10).unwrap();
    assert_eq!(all["posts"].as_array().unwrap().len(), 4);
    assert_eq!(all["latest_seq"], 4);

    let alpha = board_read(&board, Some("alpha"), 0, 10).unwrap();
    let messages: Vec<&str> = alpha["posts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|post| post["message"].as_str().unwrap())
        .collect();
    assert_eq!(
        messages,
        ["a1", "a2"],
        "the topic filter keeps other topics out"
    );

    let since = board_read(&board, Some("alpha"), 2, 10).unwrap();
    let messages: Vec<&str> = since["posts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|post| post["message"].as_str().unwrap())
        .collect();
    assert_eq!(messages, ["a2"]);

    let page = board_read(&board, None, 0, 2).unwrap();
    assert_eq!(page["posts"].as_array().unwrap().len(), 2);

    assert!(board_read(&board, None, 0, 0).is_err());
    assert!(board_read(&board, None, 0, SWARM_BOARD_READ_LIMIT_MAX + 1).is_err());
}

/// The contribution count folds each session's posts and votes in one
/// read, and a tree without a board file answers `None`.
#[test]
fn contribution_counts_fold_posts_and_votes_per_session() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    // worker-1 posts once, worker-2 posts once and votes twice, and
    // the board_file helper's seed post belongs to root.
    board_post(&board, &author("worker-1"), "ops", "mine", None, None).unwrap();
    board_post(&board, &author("worker-2"), "ops", "theirs", None, None).unwrap();
    board_vote(&board, &author("worker-2"), "p1", "yes", "").unwrap();
    board_vote(&board, &author("worker-2"), "p2", "no", "why not").unwrap();
    board_vote(&board, &author("root"), "p1", "yes", "").unwrap();

    let counts = board_contribution_counts(&board).unwrap();
    assert_eq!(counts.get("worker-1"), Some(&1));
    assert_eq!(counts.get("worker-2"), Some(&3));
    assert_eq!(counts.get("root"), Some(&2));
    assert_eq!(counts.get("ghost"), None);

    // A re-vote replaces in place, so it never double counts.
    board_vote(&board, &author("worker-2"), "p1", "no", "").unwrap();
    let counts = board_contribution_counts(&board).unwrap();
    assert_eq!(counts.get("worker-2"), Some(&3));

    // No board file yet: the count is absent, not empty.
    let fresh = tempfile::TempDir::new().unwrap();
    assert_eq!(
        board_contribution_counts(&fresh.path().join(SWARM_BOARD_FILE_NAME)),
        None
    );
}

/// A claim is exclusive per key: the owner renews, a rival is refused
/// with the owner's claim, and only the owner releases.
#[test]
fn claim_is_exclusive_renewable_and_owner_released() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());

    let first = board_claim(&board, &author("root"), "lane-1", 60_000, "mine").unwrap();
    assert_eq!(first["acquired"], true);
    assert_eq!(first["claim"]["owner_session_id"], "root");

    let renew = board_claim(&board, &author("root"), "lane-1", 60_000, "still mine").unwrap();
    assert_eq!(renew["acquired"], true);
    assert_eq!(renew["claim"]["note"], "still mine");

    let rival = board_claim(&board, &author("child-1"), "lane-1", 60_000, "mine?").unwrap();
    assert_eq!(rival["acquired"], false);
    assert_eq!(rival["claim"]["owner_session_id"], "root");

    // A rival cannot release the owner's claim.
    let stolen = board_release(&board, "child-1", "lane-1").unwrap();
    assert_eq!(stolen["released"], false);
    let still_held = board_claim(&board, &author("child-1"), "lane-1", 60_000, "").unwrap();
    assert_eq!(still_held["acquired"], false);

    let released = board_release(&board, "root", "lane-1").unwrap();
    assert_eq!(released["released"], true);
    let taken = board_claim(&board, &author("child-1"), "lane-1", 60_000, "now mine").unwrap();
    assert_eq!(taken["acquired"], true);

    // Releasing an absent or unknown key is a clean false.
    assert_eq!(
        board_release(&board, "root", "missing").unwrap()["released"],
        false
    );
}

/// An expired lease is free for a new owner without any release.
#[test]
fn expired_claim_lease_is_taken_over() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    // A lease already in the past expires at the next mutation's clock
    // read: write it through the store directly.
    update_board(&board, |store, _| {
        store.claims.insert(
            "lane-1".to_string(),
            BoardClaim {
                key: "lane-1".to_string(),
                owner: "root".to_string(),
                owner_session_id: "root".to_string(),
                note: String::new(),
                acquired_at_ms: 0,
                expires_at_ms: 1,
            },
        );
        Ok(())
    })
    .unwrap();
    let takeover = board_claim(&board, &author("child-1"), "lane-1", 60_000, "revived").unwrap();
    assert_eq!(takeover["acquired"], true);
    assert_eq!(takeover["claim"]["owner_session_id"], "child-1");
    // The dead lease is gone: the old owner cannot release the new one.
    assert_eq!(
        board_release(&board, "root", "lane-1").unwrap()["released"],
        false
    );
}

/// Votes are one per session per proposal (idempotent update), and the
/// tally reports counts, quorum, leader, and ties.
#[test]
fn vote_is_idempotent_and_tally_reports_quorum_leader_and_ties() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());

    board_vote(&board, &author("root"), "p-1", "red", "cheap").unwrap();
    board_vote(&board, &author("child-1"), "p-1", "blue", "safe").unwrap();
    // child-1 changes its mind: the update replaces the vote.
    let changed = board_vote(&board, &author("child-1"), "p-1", "red", "actually cheap").unwrap();
    assert_eq!(changed["vote"]["choice"], "red");
    assert_eq!(changed["tally"]["counts"], json!({ "red": 2 }));
    assert_eq!(changed["tally"]["total_voters"], 2);

    let quorum_met = board_tally(&board, "p-1", Some(2)).unwrap();
    assert_eq!(quorum_met["quorum"], 2);
    assert_eq!(quorum_met["quorum_met"], true);
    assert_eq!(quorum_met["leader"], "red");
    assert_eq!(quorum_met["tied"], false);

    let quorum_unmet = board_tally(&board, "p-1", Some(3)).unwrap();
    assert_eq!(quorum_unmet["quorum_met"], false);

    board_vote(&board, &author("child-2"), "p-1", "blue", "").unwrap();
    let tied = board_tally(&board, "p-1", None).unwrap();
    assert_eq!(tied["counts"], json!({ "blue": 1, "red": 2 }));
    board_vote(&board, &author("child-3"), "p-1", "blue", "").unwrap();
    let tied = board_tally(&board, "p-1", None).unwrap();
    assert_eq!(tied["counts"], json!({ "blue": 2, "red": 2 }));
    assert_eq!(tied["tied"], true);
    assert_eq!(tied["leader"], Value::Null, "a split top has no leader");

    let empty = board_tally(&board, "p-2", None).unwrap();
    assert_eq!(empty["total_voters"], 0);
    assert_eq!(empty["leader"], Value::Null);
    assert_eq!(empty["tied"], false);
    assert_eq!(empty["votes"].as_array().unwrap().len(), 0);
}

/// The vote store stays bounded: a proposal at its voter cap refuses a
/// new voter with an explicit error, while an existing voter's re-vote
/// still updates in place.
#[test]
fn vote_voter_cap_refuses_new_voters_and_keeps_re_votes() {
    let dir = tempfile::tempdir().unwrap();
    let board = board_file(dir.path());
    let mut full: BTreeMap<String, BoardVote> = BTreeMap::new();
    for n in 0..SWARM_BOARD_MAX_VOTERS_PER_PROPOSAL {
        full.insert(
            format!("voter-{n}"),
            BoardVote {
                voter: format!("voter-{n}"),
                voter_session_id: format!("voter-{n}"),
                choice: "yes".to_string(),
                rationale: String::new(),
                voted_at_ms: 5,
            },
        );
    }
    let mut store = BoardStore::default();
    store.votes.insert("p".to_string(), full);
    std::fs::write(&board, serde_json::to_string(&store).unwrap()).unwrap();

    // A new voter past the cap is refused, never silently recorded.
    let error = board_vote(&board, &author("newcomer"), "p", "no", "")
        .unwrap_err()
        .to_string();
    assert!(error.contains("voter cap"), "{error}");

    // An existing voter's re-vote still updates in place.
    let re_vote = board_vote(&board, &author("voter-0"), "p", "no", "").unwrap();
    assert_eq!(re_vote["vote"]["choice"], "no");
    let tally = board_tally(&board, "p", None).unwrap();
    assert_eq!(
        tally["counts"],
        json!({ "yes": SWARM_BOARD_MAX_VOTERS_PER_PROPOSAL - 1, "no": 1 })
    );
}

/// A new proposal past the proposal cap evicts the least-recently-voted
/// proposal, and an evicted proposal simply tallies zero (a later vote
/// recreates it).
#[test]
fn new_proposals_evict_the_least_recently_voted_past_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let board = board_file(dir.path());
    let mut store = BoardStore::default();
    for n in 0..SWARM_BOARD_MAX_PROPOSALS {
        let voted_at = if n == 0 { 1 } else { 2 + n as i64 };
        store.votes.insert(
            format!("proposal-{n}"),
            BTreeMap::from([(
                "voter".to_string(),
                BoardVote {
                    voter: "voter".to_string(),
                    voter_session_id: "voter".to_string(),
                    choice: "yes".to_string(),
                    rationale: String::new(),
                    voted_at_ms: voted_at,
                },
            )]),
        );
    }
    std::fs::write(&board, serde_json::to_string(&store).unwrap()).unwrap();

    // proposal-0 is the least recently voted: the new proposal evicts it.
    let voted = board_vote(&board, &author("voter"), "fresh", "yes", "").unwrap();
    assert_eq!(voted["tally"]["counts"], json!({ "yes": 1 }));
    let on_disk: BoardStore =
        serde_json::from_str(&std::fs::read_to_string(&board).unwrap()).unwrap();
    assert_eq!(on_disk.votes.len(), SWARM_BOARD_MAX_PROPOSALS);
    assert!(
        !on_disk.votes.contains_key("proposal-0"),
        "the stale one went"
    );
    assert!(on_disk.votes.contains_key("fresh"), "the new one stayed");
    assert!(
        on_disk.votes.contains_key("proposal-1"),
        "recent ones stayed"
    );

    // The evicted proposal tallies zero; a later vote recreates it.
    let tally = board_tally(&board, "proposal-0", None).unwrap();
    assert_eq!(tally["total_voters"], 0);
    board_vote(&board, &author("voter"), "proposal-0", "no", "").unwrap();
    let tally = board_tally(&board, "proposal-0", None).unwrap();
    assert_eq!(tally["counts"], json!({ "no": 1 }));
}

/// A bare Windows drive prefix is not a root: `..` after it stays
/// drive-relative instead of being dropped (a drive root like `C:\`
/// still drops it — `..` at a real root is the root itself).
#[cfg(windows)]
#[test]
fn normalize_path_keeps_parent_dirs_after_a_bare_drive_prefix() {
    assert_eq!(normalize_path(Path::new("C:foo/..")), Path::new("C:"));
    assert_eq!(normalize_path(Path::new("C:foo/../..")), Path::new("C:.."));
    assert_eq!(normalize_path(Path::new("C:/a/../..")), Path::new("C:/"));
}

/// N concurrent contenders on one key: exactly one winner, every loser
/// sees the winner's claim, and the board file stays parseable. The
/// handles are collected before any join, and a barrier starts every
/// contender together, so the workers truly contend for the lock.
#[test]
fn concurrent_claims_have_exactly_one_winner() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    let contenders = 16;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(contenders));
    let handles: Vec<_> = (0..contenders)
        .map(|n| {
            let board = board.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                board_claim(
                    &board,
                    &author(&format!("session-{n}")),
                    "race-key",
                    60_000,
                    "",
                )
                .unwrap()
            })
        })
        .collect();
    let results: Vec<Value> = handles
        .into_iter()
        .map(|handle| handle.join().expect("contender thread"))
        .collect();
    let winners: Vec<&Value> = results
        .iter()
        .filter(|result| result["acquired"] == true)
        .collect();
    assert_eq!(winners.len(), 1, "exactly one contender won: {results:?}");
    let winner_id = winners[0]["claim"]["owner_session_id"].as_str().unwrap();
    for result in &results {
        if result["acquired"] == false {
            assert_eq!(
                result["claim"]["owner_session_id"].as_str().unwrap(),
                winner_id,
                "every loser sees the winner's claim"
            );
        }
    }
    // The store on disk is consistent JSON with the one claim.
    let store: BoardStore =
        serde_json::from_str(&std::fs::read_to_string(&board).unwrap()).unwrap();
    assert_eq!(store.claims.len(), 1);
    assert_eq!(store.claims["race-key"].owner_session_id, winner_id);
}

/// Concurrent posts from many processes never lose an update: every
/// post lands with its own seq. The handles are collected before any
/// join, and a barrier starts every writer together, so the workers
/// truly contend for the lock.
#[test]
fn concurrent_posts_never_lose_an_update() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    let writers = 8;
    let per_writer = 10;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(writers));
    let handles: Vec<_> = (0..writers)
        .map(|n| {
            let board = board.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                for i in 0..per_writer {
                    board_post(
                        &board,
                        &author(&format!("session-{n}")),
                        "fan-in",
                        &format!("post {n}-{i}"),
                        None,
                        None,
                    )
                    .unwrap();
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("writer thread");
    }
    let read = board_read(&board, Some("fan-in"), 0, SWARM_BOARD_READ_LIMIT_MAX).unwrap();
    let posts = read["posts"].as_array().unwrap();
    assert_eq!(posts.len(), writers * per_writer);
    let seqs: Vec<u64> = posts
        .iter()
        .map(|post| post["seq"].as_u64().unwrap())
        .collect();
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), posts.len(), "every post has a unique seq");
    assert_eq!(seqs, sorted, "the page is in seq order");
}

/// The tree-root resolution: a root, its child, and its grandchild all
/// resolve the same board file (the daemon layout: children live under
/// `session-artifacts/<parent id>/<child id>/`, grandchildren under the
/// child's own id).
#[test]
fn root_child_and_grandchild_resolve_the_same_board() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent = dir.path().join("agent");
    let sessions = agent.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();

    // The root session's durable file.
    let mut root_manager =
        crate::session::manager::SessionManager::persisted(dir.path(), &sessions);
    root_manager.new_session(&crate::session::manager::NewSessionOptions::default());
    root_manager.flush_now().unwrap();
    let root_file = root_manager.get_session_file().unwrap();

    // The child: its dir under the root's artifacts tree, its header
    // carrying the parent edge and depth 1.
    let root_id = root_manager.get_session_id();
    let child_dir = agent.join("session-artifacts").join(root_id).join("sub-1");
    let mut child_manager =
        crate::session::manager::SessionManager::persisted(dir.path(), &child_dir);
    child_manager.new_session(&crate::session::manager::NewSessionOptions {
        parent_session: Some(root_file.display().to_string()),
        rlm_depth: Some(1),
        ..Default::default()
    });
    child_manager.flush_now().unwrap();
    let child_file = child_manager.get_session_file().unwrap();

    // The grandchild: keyed by the CHILD's session id (the daemon's
    // `rlm_child_session_dir` rule), parent edge to the child, depth 2.
    let child_id = child_manager.get_session_id();
    let grandchild_dir = agent.join("session-artifacts").join(child_id).join("sub-2");
    let mut grandchild_manager =
        crate::session::manager::SessionManager::persisted(dir.path(), &grandchild_dir);
    grandchild_manager.new_session(&crate::session::manager::NewSessionOptions {
        parent_session: Some(child_file.display().to_string()),
        rlm_depth: Some(2),
        ..Default::default()
    });
    grandchild_manager.flush_now().unwrap();
    let grandchild_file = grandchild_manager.get_session_file().unwrap();

    let expected = agent
        .join("session-artifacts")
        .join(root_id)
        .join(SWARM_BOARD_FILE_NAME);
    assert_eq!(swarm_board_path(Some(root_file)), Some(expected.clone()));
    assert_eq!(swarm_board_path(Some(child_file)), Some(expected.clone()));
    assert_eq!(
        swarm_board_path(Some(grandchild_file)),
        Some(expected),
        "the grandchild walks the child's parent edge to the root"
    );
    // An unpersisted session has no board.
    assert_eq!(swarm_board_path(None), None);
}

/// A depth-0 fork keeps its own board: the fork's `parentSession` points
/// at its source, but a depth-0 header never walks up.
#[test]
fn forked_depth_zero_session_keeps_its_own_board() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent = dir.path().join("agent");
    let sessions = agent.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let mut source = crate::session::manager::SessionManager::persisted(dir.path(), &sessions);
    source.new_session(&crate::session::manager::NewSessionOptions::default());
    source.flush_now().unwrap();
    let source_file = source.get_session_file().unwrap();
    let source_id = source.get_session_id().to_string();

    let fork =
        crate::session::manager::SessionManager::fork_from(source_file, dir.path(), &sessions)
            .unwrap();
    let fork_file = fork.get_session_file().unwrap();
    let fork_id = fork.get_session_id().to_string();
    assert_eq!(
        swarm_board_path(Some(fork_file)),
        Some(
            agent
                .join("session-artifacts")
                .join(fork_id)
                .join(SWARM_BOARD_FILE_NAME)
        ),
        "the fork resolves its own artifact dir, not the source's"
    );
    assert_eq!(
        swarm_board_path(Some(source_file)),
        Some(
            agent
                .join("session-artifacts")
                .join(source_id)
                .join(SWARM_BOARD_FILE_NAME)
        )
    );
}

/// The parent walk is unbounded: a valid tree deeper than any fixed hop
/// count resolves its true root, and a malformed cycle terminates.
#[test]
fn deep_chains_resolve_the_true_root_and_cycles_terminate() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent = dir.path().join("agent");
    let sessions = agent.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();

    // A chain of 100 sessions, each parented at the previous one. The
    // chain's root lives in the top-level sessions dir (the artifact
    // dir the board resolves for it), each link in its own dir.
    let mut file = None;
    let mut root_file = None;
    let mut root_id = None;
    for depth in 0..100u64 {
        let manager_dir = if depth == 0 {
            sessions.clone()
        } else {
            agent
                .join("session-artifacts")
                .join(format!("link-{depth}"))
        };
        let mut manager =
            crate::session::manager::SessionManager::persisted(dir.path(), &manager_dir);
        manager.new_session(&crate::session::manager::NewSessionOptions {
            parent_session: file.clone(),
            rlm_depth: Some(depth),
            ..Default::default()
        });
        manager.flush_now().unwrap();
        let this_file = manager.get_session_file().unwrap().display().to_string();
        if depth == 0 {
            root_file = Some(this_file.clone());
            root_id = Some(manager.get_session_id().to_string());
        }
        file = Some(this_file);
    }
    let root_file = PathBuf::from(root_file.unwrap());
    let root_id = root_id.unwrap();
    let expected = agent
        .join("session-artifacts")
        .join(&root_id)
        .join(SWARM_BOARD_FILE_NAME);
    assert_eq!(swarm_board_path(Some(&root_file)), Some(expected.clone()));
    assert_eq!(
        swarm_board_path(Some(&PathBuf::from(file.unwrap()))),
        Some(expected),
        "the deep leaf resolves the chain's true root"
    );

    // A malformed cycle (a session parented at itself) terminates
    // instead of looping.
    let cycle_dir = agent.join("session-artifacts").join("cycle");
    let cycle_file = cycle_dir.join("cycle-self.jsonl");
    let mut cycle = crate::session::manager::SessionManager::persisted(dir.path(), &cycle_dir);
    cycle.new_session(&crate::session::manager::NewSessionOptions {
        id: Some("cycle-self".to_string()),
        parent_session: Some(cycle_file.display().to_string()),
        rlm_depth: Some(1),
    });
    cycle.flush_now().unwrap();
    // The walk terminates (no hang) and still answers a path.
    assert!(swarm_board_path(Some(&cycle_file)).is_some());
}

/// The fallback (in-memory) header applies only to the starting
/// file: once any file's own header reads, it is dropped, so an
/// unreadable LATER ancestor breaks the walk where it stands instead
/// of rewinding it onto a stale parent link.
#[test]
fn fallback_header_never_rewinds_the_walk() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent = dir.path().join("agent");
    let sessions = agent.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();

    // root -> child -> grandchild, all flushed; then the ROOT's file
    // disappears (an unreadable ancestor two hops up).
    let mut root = crate::session::manager::SessionManager::persisted(dir.path(), &sessions);
    root.new_session(&crate::session::manager::NewSessionOptions::default());
    root.flush_now().unwrap();
    let root_file = root.get_session_file().unwrap();
    let root_id = root.get_session_id().to_string();

    let child_dir = agent.join("session-artifacts").join(&root_id).join("sub");
    let mut child = crate::session::manager::SessionManager::persisted(dir.path(), &child_dir);
    child.new_session(&crate::session::manager::NewSessionOptions {
        parent_session: Some(root_file.display().to_string()),
        rlm_depth: Some(1),
        ..Default::default()
    });
    child.flush_now().unwrap();
    let child_file = child.get_session_file().unwrap();
    let child_id = child.get_session_id().to_string();

    let grandchild_dir = agent.join("session-artifacts").join(&child_id).join("sub");
    let mut grandchild =
        crate::session::manager::SessionManager::persisted(dir.path(), &grandchild_dir);
    grandchild.new_session(&crate::session::manager::NewSessionOptions {
        parent_session: Some(child_file.display().to_string()),
        rlm_depth: Some(2),
        ..Default::default()
    });
    grandchild.flush_now().unwrap();
    let grandchild_file = grandchild.get_session_file().unwrap();
    let grandchild_header = crate::session::manager::read_session_header(grandchild_file);

    std::fs::remove_file(root_file).unwrap();

    // The walk breaks at the (deleted) root, not the child: the stale
    // in-memory header never re-points the walk at the grandchild's
    // own parent link.
    assert_eq!(
        swarm_board_path_with_header(grandchild_file, grandchild_header),
        Some(
            agent
                .join("session-artifacts")
                .join(&root_id)
                .join(SWARM_BOARD_FILE_NAME)
        ),
        "the unreadable ancestor breaks the walk at the root, not the child"
    );
}

/// Consecutive `..` components stack (the second never cancels the
/// first), `.` drops, and a `..` at the filesystem root is the root.
#[test]
fn normalize_path_stacks_consecutive_parent_dirs() {
    assert_eq!(normalize_path(Path::new("../..")), Path::new("../.."));
    assert_eq!(normalize_path(Path::new("a/../../b")), Path::new("../b"));
    assert_eq!(
        normalize_path(Path::new("/a/b/../../../c")),
        Path::new("/c")
    );
    assert_eq!(normalize_path(Path::new("a/./b/../c")), Path::new("a/c"));
}

/// A relative `parentSession` link resolves against the child's own
/// directory, not the process working directory, so the child still
/// resolves the root's board.
#[test]
fn relative_parent_links_resolve_against_the_session_directory() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent = dir.path().join("agent");
    let sessions = agent.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let mut root = crate::session::manager::SessionManager::persisted(dir.path(), &sessions);
    root.new_session(&crate::session::manager::NewSessionOptions::default());
    root.flush_now().unwrap();
    let root_id = root.get_session_id().to_string();

    let child_dir = agent.join("session-artifacts").join(&root_id).join("sub");
    let mut child = crate::session::manager::SessionManager::persisted(dir.path(), &child_dir);
    // A RELATIVE parent link: correct only from the child's directory
    // (child dir -> root id -> session-artifacts -> agent, then into
    // sessions/<root id>.jsonl).
    let relative = format!("../../../sessions/{root_id}.jsonl");
    child.new_session(&crate::session::manager::NewSessionOptions {
        parent_session: Some(relative),
        rlm_depth: Some(1),
        ..Default::default()
    });
    child.flush_now().unwrap();
    assert_eq!(
        swarm_board_path(child.get_session_file()),
        Some(
            agent
                .join("session-artifacts")
                .join(&root_id)
                .join(SWARM_BOARD_FILE_NAME)
        ),
        "the relative link resolves against the child's directory, not the cwd"
    );
}

/// The host surface: registration, payload validation, the authoring
/// identity, and the no-board refusal.
#[tokio::test]
async fn host_requests_validate_and_record_the_session_identity() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = dir.path().join(SWARM_BOARD_FILE_NAME);
    let mut handlers = HostRequestHandlers::default();
    let resolutions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted: BoardAuthorResolver = {
        let resolutions = std::sync::Arc::clone(&resolutions);
        Arc::new(move || {
            let resolutions = std::sync::Arc::clone(&resolutions);
            Box::pin(async move {
                resolutions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                BoardAuthor {
                    name: Some("root-session".to_string()),
                    session_id: "sess-root".to_string(),
                }
            })
        })
    };
    register_board_host_handlers(Some(&board), "sess-root", &counted, &mut handlers);
    let call = |request_type: &str, data: Value| {
        let handler = handlers.get(request_type).unwrap().clone();
        let payload = crate::kernel::shared::HostRequestPayload { data };
        Box::pin(async move { handler(payload).await })
            as std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<Value>> + Send>>
    };

    let posted = call(
        "rlm.board.post",
        json!({ "topic": "ops", "message": "hello board", "metadata": { "n": 1 } }),
    )
    .await
    .unwrap();
    assert_eq!(posted["post"]["author"], "root-session");
    assert_eq!(posted["post"]["author_session_id"], "sess-root");
    assert_eq!(posted["post"]["metadata"], json!({ "n": 1 }));

    let read = call("rlm.board.read", json!({ "topic": "ops" }))
        .await
        .unwrap();
    assert_eq!(read["posts"].as_array().unwrap().len(), 1);

    let claimed = call("rlm.board.claim", json!({ "key": "lane", "ttl_ms": 5000 }))
        .await
        .unwrap();
    assert_eq!(claimed["acquired"], true);
    assert_eq!(claimed["claim"]["owner"], "root-session");

    let released = call("rlm.board.release", json!({ "key": "lane" }))
        .await
        .unwrap();
    assert_eq!(released["released"], true);

    let voted = call(
        "rlm.board.vote",
        json!({ "proposal_id": "p", "choice": "yes" }),
    )
    .await
    .unwrap();
    assert_eq!(voted["tally"]["counts"], json!({ "yes": 1 }));
    let tallied = call(
        "rlm.board.tally",
        json!({ "proposal_id": "p", "quorum": 1 }),
    )
    .await
    .unwrap();
    assert_eq!(tallied["quorum_met"], true);

    // Validation: the shapes the Python side already rejects fail on
    // the host too (a foreign caller cannot bypass them).
    let error = call("rlm.board.post", json!({ "topic": " ", "message": "x" }))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("topic"));
    let error = call("rlm.board.claim", json!({ "key": "lane", "ttl_ms": 0 }))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("ttl"));
    let error = call("rlm.board.read", json!({ "limit": 10_000 }))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("limit"));

    // No board (an unpersisted session): the instructive refusal.
    let mut refusal = HostRequestHandlers::default();
    let ephemeral = BoardAuthor {
        name: None,
        session_id: "sess-ephemeral".to_string(),
    };
    register_board_host_handlers(
        None,
        "sess-ephemeral",
        &ephemeral.fixed_resolver(),
        &mut refusal,
    );
    let handler = refusal.get("rlm.board.read").unwrap().clone();
    let error = handler(crate::kernel::shared::HostRequestPayload { data: json!({}) })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no durable session file"));

    // Only the authoring requests resolved the author: the reads,
    // tallies, and releases above never did (a polling reader never
    // re-resolves the session name).
    assert_eq!(
        resolutions.load(std::sync::atomic::Ordering::SeqCst),
        5,
        "the three valid authoring calls plus the two invalid authoring calls resolved \
         the author; read, tally, and release never did"
    );
}

#[test]
fn ephemeral_swarm_board_path_sanitizes_tree_id_and_stays_under_temp_dir() {
    let path = ephemeral_swarm_board_path("../evil/tree:id");
    assert!(path.starts_with(std::env::temp_dir()));
    assert_eq!(
        path.file_name().and_then(std::ffi::OsStr::to_str),
        Some(SWARM_BOARD_FILE_NAME)
    );
    let parent_name = path
        .parent()
        .and_then(Path::file_name)
        .and_then(std::ffi::OsStr::to_str)
        .unwrap();
    // The per-user prefix (uid on Unix, fixed on Windows) keeps users from
    // colliding; the sanitized tree id keeps traversal out.
    #[cfg(unix)]
    let expected_prefix = format!(
        "prime-agent-board-{}-",
        crate::platform::process::current_user_id()
    );
    #[cfg(not(unix))]
    let expected_prefix = "prime-agent-board-user-".to_string();
    assert!(
        parent_name.starts_with(&expected_prefix) && parent_name.ends_with("___evil_tree_id"),
        "the board dir name must name the user and the sanitized tree id: {parent_name}"
    );
}

#[cfg(unix)]
#[test]
fn ephemeral_board_use_creates_an_owner_only_directory_and_sidecar() {
    use std::os::unix::fs::PermissionsExt;
    let tree_id = format!("t0335-owner-only-{}", uuid::Uuid::new_v4().simple());
    let board = ephemeral_swarm_board_path(&tree_id);
    let dir = board.parent().expect("board dir").to_path_buf();
    assert!(
        !dir.exists(),
        "ephemeral board directory must be created lazily on first use"
    );
    read_board(&board, |_| Ok(())).expect("first board use");
    let mode = |path: &Path| std::fs::metadata(path).expect("stat").permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700, "the board dir must be owner-only");
    assert_eq!(
        mode(&board_lock_path(&board)),
        0o600,
        "the lock sidecar must be owner-only"
    );
}

#[cfg(unix)]
#[test]
fn a_pre_created_board_directory_stand_in_is_refused_before_the_lock() {
    let tree_id = format!("t0335-stand-in-{}", uuid::Uuid::new_v4().simple());
    let board = ephemeral_swarm_board_path(&tree_id);
    let dir = board.parent().expect("board dir").to_path_buf();
    let real = dir.with_extension("real");
    std::fs::create_dir_all(&real).expect("real dir");
    std::os::unix::fs::symlink(&real, &dir).expect("symlink stand-in");
    let error = read_board(&board, |_| Ok(())).expect_err("a symlink stand-in must be refused");
    assert!(
        error.to_string().contains("symlink or not a directory"),
        "the refusal reason: {error:#}"
    );
}

#[tokio::test]
async fn no_session_root_and_child_share_one_ephemeral_board_via_fallback_resolver() {
    let tree_id = format!("t0335-test-{}", uuid::Uuid::new_v4().simple());
    let shared = ephemeral_swarm_board_path(&tree_id);
    let shared_dir = shared.parent().unwrap().to_path_buf();
    assert!(
        !shared_dir.exists(),
        "ephemeral board directory must be created lazily on first use"
    );

    let root_board = resolve_board_path_with_fallback(None, None, None, Some(&tree_id));
    let child_board =
        resolve_board_path_with_fallback(Some(shared.clone()), None, None, Some("child"));
    assert_eq!(root_board.as_ref(), Some(&shared));
    assert_eq!(child_board.as_ref(), Some(&shared));

    let root_author: BoardAuthorResolver = Arc::new(|| {
        Box::pin(async {
            BoardAuthor {
                name: Some("root".to_string()),
                session_id: "sess-root".to_string(),
            }
        })
    });
    let child_author: BoardAuthorResolver = Arc::new(|| {
        Box::pin(async {
            BoardAuthor {
                name: Some("worker-1".to_string()),
                session_id: "sess-child".to_string(),
            }
        })
    });
    let mut root_handlers = HostRequestHandlers::default();
    register_board_host_handlers(
        root_board.as_deref(),
        "sess-root",
        &root_author,
        &mut root_handlers,
    );
    let mut child_handlers = HostRequestHandlers::default();
    register_board_host_handlers(
        child_board.as_deref(),
        "sess-child",
        &child_author,
        &mut child_handlers,
    );

    let root_post = root_handlers.get("rlm.board.post").unwrap();
    root_post(crate::kernel::shared::HostRequestPayload {
        data: json!({"topic": "eval", "message": "kickoff", "key": "status"}),
    })
    .await
    .expect("root post on ephemeral board");
    let root_claim = root_handlers.get("rlm.board.claim").unwrap();
    let claimed = root_claim(crate::kernel::shared::HostRequestPayload {
        data: json!({"key": "task-1", "ttl_s": 60}),
    })
    .await
    .expect("root claim");
    assert_eq!(claimed["acquired"], true);

    let child_read = child_handlers.get("rlm.board.read").unwrap();
    let read = child_read(crate::kernel::shared::HostRequestPayload {
        data: json!({"topic": "eval"}),
    })
    .await
    .expect("child read on shared ephemeral board");
    assert_eq!(read["posts"][0]["message"], "kickoff");
    assert_eq!(read["posts"][0]["author"], "root");

    let child_claim = child_handlers.get("rlm.board.claim").unwrap();
    let contested = child_claim(crate::kernel::shared::HostRequestPayload {
        data: json!({"key": "task-1", "ttl_s": 60}),
    })
    .await
    .expect("child contested claim");
    assert_eq!(contested["acquired"], false);

    let child_vote = child_handlers.get("rlm.board.vote").unwrap();
    child_vote(crate::kernel::shared::HostRequestPayload {
        data: json!({"proposal_id": "p1", "choice": "yes"}),
    })
    .await
    .expect("child vote");

    let counts = board_contribution_counts(&shared).expect("ephemeral board contributions");
    assert_eq!(counts.get("sess-root"), Some(&1));
    assert_eq!(counts.get("sess-child"), Some(&1));

    let _ = std::fs::remove_dir_all(&shared_dir);
}

#[test]
fn oversized_fields_are_refused() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    let big = "x".repeat(SWARM_BOARD_MAX_FIELD_BYTES + 1);
    let author = author("root");
    assert!(board_post(&board, &author, &big, "m", None, None).is_err());
    assert!(board_post(&board, &author, "t", &big, None, None).is_err());
    assert!(board_post(&board, &author, "t", "m", Some(&big), None).is_err());
    assert!(board_claim(&board, &author, &big, 1_000, "").is_err());
    assert!(board_claim(&board, &author, "k", 1_000, &big).is_err());
    assert!(board_vote(&board, &author, &big, "c", "").is_err());
    assert!(board_vote(&board, &author, "p", &big, "").is_err());
    assert!(board_vote(&board, &author, "p", "c", &big).is_err());
    assert!(board_tally(&board, &big, None).is_err());
    assert!(board_read(&board, Some(&big), 0, 10).is_err());
    // A field at exactly the cap still lands.
    let exact = "x".repeat(SWARM_BOARD_MAX_FIELD_BYTES);
    assert!(board_post(&board, &author, "caps", &exact, None, None).is_ok());
}

/// Serialized metadata is capped in bytes and nesting depth.
#[test]
fn oversized_or_deep_metadata_is_refused() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    let author = author("root");
    let big = json!({ "blob": "x".repeat(SWARM_BOARD_MAX_METADATA_BYTES) });
    assert!(board_post(&board, &author, "caps", "m", None, Some(big)).is_err());
    let mut deep = json!({ "leaf": 1 });
    for _ in 0..=SWARM_BOARD_MAX_METADATA_DEPTH {
        deep = json!({ "wrap": deep });
    }
    assert!(
        board_post(&board, &author, "caps", "m", None, Some(deep)).is_err(),
        "deeply nested metadata must be refused"
    );
    let flat = json!({ "step": 1 });
    assert!(board_post(&board, &author, "caps", "m", None, Some(flat)).is_ok());
}

/// The host-side claim TTL ceiling matches the runtime client's 30-day
/// cap, so a raw host request cannot mint a longer lease.
#[test]
fn claim_ttl_is_capped_at_thirty_days() {
    assert_eq!(SWARM_BOARD_MAX_CLAIM_TTL_MS, 2_592_000_000);
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    let author = author("root");
    assert!(
        board_claim(&board, &author, "k", SWARM_BOARD_MAX_CLAIM_TTL_MS, "").is_ok(),
        "the ceiling itself is acquirable"
    );
    assert!(board_claim(&board, &author, "k2", SWARM_BOARD_MAX_CLAIM_TTL_MS + 1, "").is_err());
}

/// The claim store refuses new keys past its live-claim cap; renewing an
/// owned key and replacing an expired lease still work at the cap.
#[test]
fn claims_are_capped_at_the_live_claim_count() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    let author = author("root");
    for i in 0..SWARM_BOARD_MAX_CLAIMS {
        board_claim(&board, &author, &format!("key-{i}"), 60_000, "").unwrap();
    }
    let refused = board_claim(&board, &author, "one-too-many", 60_000, "").unwrap_err();
    assert!(
        refused.to_string().contains("cap"),
        "the refusal names the cap: {refused}"
    );
    // Renewal of an owned key is not a new claim.
    assert!(board_claim(&board, &author, "key-0", 60_000, "").is_ok());
}

/// The board file itself is size-capped on read and write: an oversized
/// file is refused before its bytes are read, and a mutation whose
/// serialized result would exceed the cap is refused before the write.
#[test]
fn the_board_file_is_size_capped_on_read_and_write() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    let stat = std::fs::metadata(&board).unwrap();
    let tiny_cap = stat.len();
    assert!(load_board_capped(&board, tiny_cap).is_ok());
    let refused = load_board_capped(&board, tiny_cap - 1).unwrap_err();
    assert!(
        refused.to_string().contains("size cap"),
        "the read refusal names the cap: {refused}"
    );
    let big_message = "x".repeat(4_096);
    let write = update_board_capped(&board, tiny_cap, |store, now| {
        store.posts.push(BoardPost {
            seq: store.next_seq,
            topic: "caps".to_string(),
            author: "root".to_string(),
            author_session_id: "root".to_string(),
            message: big_message,
            key: None,
            metadata: None,
            created_at_ms: now,
        });
        store.next_seq = store.next_seq.saturating_add(1);
        Ok(())
    });
    assert!(write.is_err(), "an over-cap write must be refused");
    // The refused write never landed: the board still reads clean.
    assert!(load_board_capped(&board, tiny_cap).is_ok());
}

#[test]
fn mention_parsing_matches_names_and_ignores_emails() {
    assert_eq!(
        parse_board_mentions("hey @verifier-1 please check"),
        vec!["verifier-1".to_string()]
    );
    assert_eq!(
        parse_board_mentions("@alpha and @beta agree"),
        vec!["alpha".to_string(), "beta".to_string()]
    );
    assert!(parse_board_mentions("mail me at user@example.com").is_empty());
    assert!(parse_board_mentions("a@b is not a mention").is_empty());
    assert!(parse_board_mentions("@@alpha").is_empty());
    assert_eq!(
        parse_board_mentions("ping @worker_2! now"),
        vec!["worker_2".to_string()]
    );
    assert_eq!(
        parse_board_mentions("(@lead) said @lead twice"),
        vec!["lead".to_string()]
    );
    assert!(parse_board_mentions("@ @").is_empty());
    assert!(parse_board_mentions("no mentions here").is_empty());
}

#[test]
fn mention_parsing_dedupes_and_caps_per_post() {
    let message: Vec<String> = (0..(SWARM_BOARD_MAX_MENTIONS_PER_POST + 10))
        .map(|index| format!("@worker-{index} "))
        .collect();
    let mentions = parse_board_mentions(&message.join(""));
    assert_eq!(mentions.len(), SWARM_BOARD_MAX_MENTIONS_PER_POST);
    assert_eq!(mentions[0], "worker-0");
    assert_eq!(
        mentions.last().unwrap(),
        &format!("worker-{}", SWARM_BOARD_MAX_MENTIONS_PER_POST - 1)
    );
    assert_eq!(
        parse_board_mentions("@same @same @same"),
        vec!["same".to_string()]
    );
}

#[tokio::test]
async fn the_post_hook_fires_only_for_successful_posts() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = dir.path().join(SWARM_BOARD_FILE_NAME);
    let mut handlers = HostRequestHandlers::default();
    let events: std::sync::Arc<std::sync::Mutex<Vec<BoardPostEvent>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook: BoardPostHook = {
        let events = std::sync::Arc::clone(&events);
        Arc::new(move |event| {
            let events = std::sync::Arc::clone(&events);
            Box::pin(async move {
                events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event);
            })
        })
    };
    let counted = BoardAuthor {
        name: Some("root-session".to_string()),
        session_id: "sess-root".to_string(),
    }
    .fixed_resolver();
    register_board_host_handlers_with_hook(
        Some(&board),
        "sess-root",
        &counted,
        Some(&hook),
        &mut handlers,
    );
    let call = |request_type: &str, data: Value| {
        let handler = handlers.get(request_type).unwrap().clone();
        let payload = crate::kernel::shared::HostRequestPayload { data };
        Box::pin(async move { handler(payload).await })
            as std::pin::Pin<
                Box<dyn std::future::Future<Output = anyhow::Result<Value>> + Send>,
            >
    };

    call(
        "rlm.board.post",
        json!({ "topic": "ops", "message": "ping @worker-1" }),
    )
    .await
    .unwrap();
    call("rlm.board.read", json!({ "topic": "ops" }))
        .await
        .unwrap();
    call("rlm.board.claim", json!({ "key": "lane" }))
        .await
        .unwrap();
    let _ = call("rlm.board.post", json!({ "topic": " ", "message": "x" })).await;

    let events = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(events.len(), 1, "only the successful post fired the hook");
    assert_eq!(events[0].topic, "ops");
    assert_eq!(events[0].message, "ping @worker-1");
    assert_eq!(events[0].author, "root-session");
    assert_eq!(events[0].author_session_id, "sess-root");
    assert_eq!(events[0].seq, 1);
}

#[test]
fn board_snapshot_serves_reads_and_tallies_consistently() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = board_file(dir.path());
    for index in 0..100 {
        let claimed = board_claim(
            &board,
            &author(&format!("worker-{index}")),
            &format!("lane-{index}"),
            60_000,
            "",
        )
        .unwrap();
        assert_eq!(claimed["acquired"], true, "claim {index}");
        let voted = board_vote(
            &board,
            &author(&format!("worker-{index}")),
            "the-proposal",
            if index % 2 == 0 { "yes" } else { "no" },
            "",
        )
        .unwrap();
        assert_eq!(voted["vote"]["voter_session_id"], format!("worker-{index}"));
        board_post(
            &board,
            &author(&format!("worker-{index}")),
            "status",
            &format!("status report {index}"),
            None,
            None,
        )
        .unwrap();
    }
    let snapshot = load_board_snapshot(&board).unwrap();
    let read =
        board_read_from_snapshot(&snapshot, Some("status"), 0, SWARM_BOARD_READ_LIMIT_MAX)
            .unwrap();
    assert_eq!(read["posts"].as_array().unwrap().len(), 100);
    let tally = board_tally_from_snapshot(&snapshot, "the-proposal", Some(100)).unwrap();
    assert_eq!(tally["total_voters"], 100);
    assert_eq!(tally["quorum_met"], true);
    assert_eq!(tally["counts"], json!({ "no": 50, "yes": 50 }));
    assert_eq!(tally["leader"], Value::Null);
}
