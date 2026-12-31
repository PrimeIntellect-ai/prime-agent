use super::*;

fn supervision_with_run(reason: &str) -> CompactionSupervision {
    let supervision = CompactionSupervision::default();
    supervision.arm("session-a", reason);
    supervision
}

#[test]
fn armed_run_settles_on_its_own_end() {
    let supervision = supervision_with_run("manual");
    let epoch = supervision.request_abort().expect("armed run");
    supervision.observe_end();
    assert_eq!(supervision.declare_terminal_if_unresolved(epoch), None);
}

#[test]
fn unresolved_abort_declares_terminal() {
    let supervision = supervision_with_run("threshold");
    let epoch = supervision.request_abort().expect("armed run");
    assert_eq!(
        supervision.declare_terminal_if_unresolved(epoch),
        Some(TerminalCompaction {
            active_session_id: "session-a".to_string(),
            reason: "threshold".to_string(),
        })
    );
    // Terminal is one-shot: a late second watch must not redeclare.
    assert_eq!(supervision.declare_terminal_if_unresolved(epoch), None);
}

#[test]
fn a_newer_run_escapes_an_older_watch() {
    let supervision = supervision_with_run("manual");
    let first = supervision.request_abort().expect("armed run");
    supervision.arm("session-a", "threshold");
    let second = supervision.request_abort().expect("re-armed run");
    assert_ne!(first, second);
    assert_eq!(supervision.declare_terminal_if_unresolved(first), None);
    assert_eq!(
        supervision
            .declare_terminal_if_unresolved(second)
            .map(|declared| declared.reason),
        Some("threshold".to_string())
    );
}

#[test]
fn abort_without_a_run_supervises_nothing() {
    let supervision = CompactionSupervision::default();
    assert_eq!(supervision.request_abort(), None);
}

#[test]
fn worker_gone_declares_only_aborted_runs() {
    let plain = supervision_with_run("manual");
    assert_eq!(plain.observe_worker_gone(), None);
    assert_eq!(plain.request_abort(), None, "the slot cleared");

    let aborted = supervision_with_run("manual");
    let epoch = aborted.request_abort().expect("armed run");
    assert_eq!(
        aborted
            .observe_worker_gone()
            .map(|declared| declared.active_session_id),
        Some("session-a".to_string())
    );
    assert_eq!(
        aborted.declare_terminal_if_unresolved(epoch),
        None,
        "the watch never redeclares a worker-gone declaration"
    );
}

#[test]
fn fallback_arm_is_abort_requested_manual() {
    let supervision = CompactionSupervision::default();
    let epoch = supervision
        .arm_aborted_fallback("session-a")
        .expect("empty slot arms");
    assert_eq!(
        supervision.declare_terminal_if_unresolved(epoch),
        Some(TerminalCompaction {
            active_session_id: "session-a".to_string(),
            reason: "manual".to_string(),
        })
    );
}

#[test]
fn fallback_arm_respects_a_live_run() {
    let supervision = supervision_with_run("threshold");
    let epoch = supervision
        .arm_aborted_fallback("session-a")
        .expect("live run takes the abort");
    assert_eq!(
        supervision
            .declare_terminal_if_unresolved(epoch)
            .map(|declared| declared.reason),
        Some("threshold".to_string())
    );
    assert_eq!(
        supervision.arm_aborted_fallback("session-a"),
        None,
        "a terminal leftover arms nothing"
    );
}

#[test]
fn a_delayed_start_frame_carries_the_fallback_abort() {
    let supervision = CompactionSupervision::default();
    let fallback_epoch = supervision
        .arm_aborted_fallback("session-a")
        .expect("empty slot arms");
    let carried = supervision
        .arm("session-a", "threshold")
        .expect("the pending fallback abort carries");
    assert_ne!(fallback_epoch, carried);
    assert_eq!(
        supervision.declare_terminal_if_unresolved(fallback_epoch),
        None,
        "the old watcher never matches again"
    );
    assert_eq!(
        supervision.declare_terminal_if_unresolved(carried),
        Some(TerminalCompaction {
            active_session_id: "session-a".to_string(),
            reason: "threshold".to_string(),
        })
    );
}

#[test]
fn a_normal_replacement_arms_unaborted() {
    let supervision = supervision_with_run("manual");
    let aborted = supervision.request_abort().expect("armed run");
    assert_eq!(supervision.arm("session-a", "threshold"), None);
    assert_eq!(
        supervision.declare_terminal_if_unresolved(aborted),
        None,
        "the old watcher never matches the fresh run"
    );
    let fresh = supervision.request_abort().expect("re-armed run");
    assert_ne!(aborted, fresh);
    assert_eq!(
        supervision
            .declare_terminal_if_unresolved(fresh)
            .map(|declared| declared.reason),
        Some("threshold".to_string())
    );
}

#[test]
fn epochs_stay_monotonic_across_clears() {
    let supervision = supervision_with_run("manual");
    let first = supervision.request_abort().expect("armed run");
    supervision.observe_end();
    supervision.arm("session-a", "manual");
    let second = supervision.request_abort().expect("re-armed run");
    assert_ne!(first, second);
    assert_eq!(supervision.declare_terminal_if_unresolved(first), None);
}

#[test]
fn journal_survives_restart_until_consumed_or_cleared() {
    let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("compaction-supervision.jsonl");
    {
        let mut journal = TerminalCompactionJournal::open(&path).unwrap();
        journal
            .declare(TerminalCompactionRecord {
                version: 1,
                r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
                active_session_id: "session-a".to_string(),
                session_file: Some("/sessions/a.jsonl".to_string()),
                reason: "threshold".to_string(),
                declared_at: "2026-09-23T00:00:00Z".to_string(),
            })
            .unwrap();
        let pending = journal
            .pending("session-a")
            .unwrap()
            .expect("declared record");
        assert_eq!(pending.reason, "threshold");
    }
    // A supervisor restart: the record is still pending.
    {
        let mut journal = TerminalCompactionJournal::open(&path).unwrap();
        assert!(journal.pending("session-a").unwrap().is_some());
        journal.consume("session-a").unwrap();
        assert_eq!(journal.pending("session-a").unwrap(), None, "consumed");
    }
    {
        let mut journal = TerminalCompactionJournal::open(&path).unwrap();
        assert_eq!(journal.pending("session-a").unwrap(), None);
    }
    // A settled end clears even a pending record.
    {
        let mut journal = TerminalCompactionJournal::open(&path).unwrap();
        journal
            .declare(TerminalCompactionRecord {
                version: 1,
                r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
                active_session_id: "session-b".to_string(),
                session_file: None,
                reason: "manual".to_string(),
                declared_at: "2026-09-23T00:00:01Z".to_string(),
            })
            .unwrap();
        journal.clear("session-b").unwrap();
        drop(journal);
        let mut reopened = TerminalCompactionJournal::open(&path).unwrap();
        assert_eq!(reopened.pending("session-b").unwrap(), None);
    }
}

#[test]
fn a_manual_declaration_never_displaces_a_pending_record() {
    let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("compaction-supervision.jsonl");
    let record = |reason: &str| TerminalCompactionRecord {
        version: 1,
        r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
        active_session_id: "session-a".to_string(),
        session_file: Some("/sessions/a.jsonl".to_string()),
        reason: reason.to_string(),
        declared_at: "2026-09-23T00:00:00Z".to_string(),
    };

    // Durable displacement: the manual fallback leaves the auto record pending.
    let mut journal = TerminalCompactionJournal::open(&path).unwrap();
    journal.declare(record("threshold")).unwrap();
    journal.declare(record("manual")).unwrap();
    assert_eq!(
        journal.pending("session-a").unwrap().expect("kept").reason,
        "threshold"
    );
    // The manual record is not on disk either.
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert!(on_disk.contains("\"threshold\""));
    assert!(!on_disk.contains("\"manual\""));

    // Retryable displacement: a failed auto write keeps its slot; a fresh auto retires it.
    let path2 = dir.join("compaction-supervision-2.jsonl");
    let mut failing = TerminalCompactionJournal::open(&path2).unwrap();
    std::fs::create_dir_all(&path2).unwrap();
    assert!(failing.declare(record("threshold")).is_err());
    failing.declare(record("manual")).unwrap();
    assert!(
        failing.pending("session-a").is_err(),
        "the threshold retry still fails"
    );
    std::fs::remove_dir(&path2).unwrap();
    let pending = failing.pending("session-a").unwrap().expect("retried");
    assert_eq!(
        pending.reason, "threshold",
        "the manual record never landed"
    );
    failing.declare(record("overflow")).unwrap();
    assert_eq!(
        failing
            .pending("session-a")
            .unwrap()
            .expect("overflow record")
            .reason,
        "overflow",
        "a fresh auto declaration supersedes the retryable predecessor"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_durable_write_stays_retryable_until_the_replay() {
    let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("compaction-supervision.jsonl");
    let record = || TerminalCompactionRecord {
        version: 1,
        r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
        active_session_id: "session-a".to_string(),
        session_file: Some("/sessions/a.jsonl".to_string()),
        reason: "threshold".to_string(),
        declared_at: "2026-09-23T00:00:00Z".to_string(),
    };
    // A journal whose writes fail (a directory stands where the file must be).
    let mut failing = TerminalCompactionJournal::open(&path).unwrap();
    std::fs::create_dir_all(&path).unwrap();
    assert!(failing.declare(record()).is_err());
    assert!(
        failing.pending("session-a").is_err(),
        "the retry failed too"
    );
    // The storage heals: the replay's retry lands the record.
    std::fs::remove_dir(&path).unwrap();
    let pending = failing.pending("session-a").unwrap().expect("retried");
    assert_eq!(pending.reason, "threshold");
    drop(failing);
    let reloaded = TerminalCompactionJournal::open(&path).unwrap();
    assert!(reloaded.latest.contains_key("session-a"));

    // A settled end drops a retryable declaration like a pending one.
    let path2 = dir.join("compaction-supervision-2.jsonl");
    let mut journal = TerminalCompactionJournal::open(&path2).unwrap();
    std::fs::create_dir_all(&path2).unwrap();
    assert!(journal.declare(record()).is_err());
    journal.clear("session-a").unwrap();
    std::fs::remove_dir(&path2).unwrap();
    assert!(
        journal.pending("session-a").unwrap().is_none(),
        "the cleared record never reappears"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn terminal_journal_read_failure_stops_recovery() {
    let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
    let path = dir.join("unreadable.jsonl");
    std::fs::create_dir_all(&path).unwrap();
    let sentinel = path.join("preserve");
    std::fs::write(&sentinel, b"original data").unwrap();

    assert!(TerminalCompactionJournal::open(&path).is_err());
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"original data");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn terminal_journal_open_heals_torn_utf8_tail() {
    let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("compaction-supervision.jsonl");
    let mut torn: Vec<u8> = br#"{"version":1,"type":"terminal_compaction","activeSessionId":"session-a","sessionFile":"/sessions/a.jsonl","reason":"threshold","declaredAt":"2026-09-23T00:00:00Z"}"#.to_vec();
    torn.push(b'\n');
    let whole = r#"{"activeSessionId":"session-b","reason":"shütdown"}"#;
    torn.extend_from_slice(&whole.as_bytes()[..=whole.find('ü').unwrap()]);
    assert!(std::str::from_utf8(&torn).is_err());
    std::fs::write(&path, torn).unwrap();

    {
        let mut journal = TerminalCompactionJournal::open(&path).unwrap();
        assert!(journal.pending("session-a").unwrap().is_some());
        journal
            .declare(TerminalCompactionRecord {
                version: 1,
                r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
                active_session_id: "session-b".to_string(),
                session_file: None,
                reason: "threshold".to_string(),
                declared_at: "2026-09-23T00:00:01Z".to_string(),
            })
            .unwrap();
    }
    let mut reopened = TerminalCompactionJournal::open(&path).unwrap();
    assert!(
        reopened.pending("session-b").unwrap().is_some(),
        "the record appended after the reopened journal must survive a reload"
    );
    assert!(reopened.pending("session-a").unwrap().is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_complete_terminal_identifiers_are_preserved_before_recovery_fails() {
    for newline_terminated in [true, false] {
        let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("compaction-supervision.jsonl");
        let mut journal = TerminalCompactionJournal::open(&path).unwrap();
        journal
            .declare(TerminalCompactionRecord {
                version: 1,
                r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
                active_session_id: "badXsession".to_string(),
                session_file: None,
                reason: "threshold".to_string(),
                declared_at: "2026-10-11T00:00:00Z".to_string(),
            })
            .unwrap();
        drop(journal);
        let mut bytes = std::fs::read(&path).unwrap();
        let marker = b"badXsession";
        let offset = bytes
            .windows(marker.len())
            .position(|part| part == marker)
            .unwrap();
        bytes[offset + 3] = 0xff;
        if newline_terminated {
            bytes.extend_from_slice(br#"{"activeSessionId":"torn"#);
        } else {
            assert_eq!(bytes.pop(), Some(b'\n'));
        }
        std::fs::write(&path, &bytes).unwrap();
        assert!(TerminalCompactionJournal::open(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_competing_terminal_writer_cannot_replace_an_active_append() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("compaction-supervision.jsonl");
    let first = TerminalCompactionRecord {
        version: 1,
        r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
        active_session_id: "session-a".to_string(),
        session_file: None,
        reason: "threshold".to_string(),
        declared_at: "2026-10-11T00:00:00Z".to_string(),
    };
    let second = TerminalCompactionRecord {
        active_session_id: "session-b".to_string(),
        declared_at: "2026-10-11T00:00:01Z".to_string(),
        ..first.clone()
    };
    let mut owner = TerminalCompactionJournal::open(&path).unwrap();
    owner.declare(first.clone()).unwrap();
    let mut bytes = serde_json::to_vec(&second).unwrap();
    bytes.push(b'\n');
    let split = bytes.len() / 2;
    let mut active_append = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    active_append.write_all(&bytes[..split]).unwrap();
    let expected = std::fs::read(&path).unwrap();
    let competing = TerminalCompactionJournal::open(&path);
    assert_eq!(std::fs::read(&path).unwrap(), expected);
    assert!(
        competing.is_err(),
        "a rival writer must not acquire the active journal"
    );
    active_append.write_all(&bytes[split..]).unwrap();
    active_append.sync_all().unwrap();
    drop(active_append);
    drop(owner);
    let mut reopened = TerminalCompactionJournal::open(&path).unwrap();
    assert_eq!(reopened.pending("session-a").unwrap(), Some(&first));
    assert_eq!(reopened.pending("session-b").unwrap(), Some(&second));
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_competing_supervisor_does_not_heal_before_socket_admission() {
    use std::io::Write;
    let dir = std::path::PathBuf::from("/tmp").join(format!("pa-c-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // `bind_transport` refuses group-writable socket parents, and a
    // umask such as 0002 would otherwise leave this dir at 0o775.
    pa_core::platform::perms::restrict_dir(&dir).unwrap();
    let options = crate::supervisor::SupervisorOptions {
        socket_path: dir.join("supervisor.sock"),
        agent_dir: dir.join("agent"),
    };
    let descriptor_dir =
        crate::descriptor::descriptor_dir(&options.agent_dir, &options.socket_path);
    std::fs::create_dir_all(&descriptor_dir).unwrap();
    let path = descriptor_dir.join("compaction-supervision.jsonl");
    let first = TerminalCompactionRecord {
        version: 1,
        r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
        active_session_id: "session-a".to_string(),
        session_file: None,
        reason: "threshold".to_string(),
        declared_at: "2026-10-11T00:00:00Z".to_string(),
    };
    let second = TerminalCompactionRecord {
        active_session_id: "session-b".to_string(),
        declared_at: "2026-10-11T00:00:01Z".to_string(),
        ..first.clone()
    };
    let mut original = serde_json::to_vec(&first).unwrap();
    original.push(b'\n');
    std::fs::write(&path, original).unwrap();
    let listener = pa_types::platform::transport::bind_transport(&options.socket_path)
        .await
        .unwrap();
    // A legacy writer does not take the proposed journal sidecar lock.
    let mut active_append = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    let mut bytes = serde_json::to_vec(&second).unwrap();
    bytes.push(b'\n');
    let split = bytes.len() / 2;
    active_append.write_all(&bytes[..split]).unwrap();
    let expected = std::fs::read(&path).unwrap();
    let contender = crate::supervisor::Supervisor::new(options).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), expected);
    assert!(std::sync::Arc::new(contender).run().await.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), expected);
    active_append.write_all(&bytes[split..]).unwrap();
    active_append.sync_all().unwrap();
    drop(active_append);
    let mut reopened = TerminalCompactionJournal::open(&path).unwrap();
    assert_eq!(reopened.pending("session-a").unwrap(), Some(&first));
    assert_eq!(reopened.pending("session-b").unwrap(), Some(&second));
    drop(reopened);
    drop(listener);
    std::fs::remove_dir_all(dir).unwrap();
}
