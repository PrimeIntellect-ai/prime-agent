use super::*;

fn temp_path(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pa-daemon-journal-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

#[test]
fn worker_journal_read_failures_are_not_empty_recovery_state() {
    let path = temp_path("unreadable.jsonl");
    fs::create_dir_all(&path).unwrap();
    let sentinel = path.join("preserve");
    fs::write(&sentinel, b"original data").unwrap();

    assert!(tail_is_torn(&path).is_err());
    assert!(parse_worker_records(&path).is_err());
    assert!(WorkerRecoveryJournal::open(&path).is_err());
    assert_eq!(fs::read(&sentinel).unwrap(), b"original data");
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn worker_journal_keeps_latest_per_session() {
    let path = temp_path("worker.recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("s1", "sess1", Some("/a.jsonl"), true, "prompt")
        .unwrap();
    journal.record("s2", "sess2", None, false, "ready").unwrap();
    journal
        .record("s1", "sess1", Some("/a.jsonl"), false, "idle")
        .unwrap();
    let latest = WorkerRecoveryJournal::read_latest(&path).unwrap();
    assert_eq!(latest.len(), 2);
    let s1 = latest.iter().find(|r| r.active_session_id == "s1").unwrap();
    assert!(!s1.busy);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn worker_journal_interrupted_evidence_tracks_latest_busy() {
    let path = temp_path("interrupted.recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("s1", "sess1", None, false, "shutdown")
        .unwrap();
    journal.record("s2", "sess2", None, false, "ready").unwrap();
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    journal
        .record("s2", "sess2", Some("/b.jsonl"), true, "create")
        .unwrap();
    assert!(WorkerRecoveryJournal::read_interrupted(&path));
    journal
        .record("s2", "sess2", None, false, "shutdown")
        .unwrap();
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn worker_journal_batched_checkpoint_matches_sequential_form() {
    let sequential_path = temp_path("sequential.recovery.jsonl");
    let batched_path = temp_path("batched.recovery.jsonl");
    let mut sequential = WorkerRecoveryJournal::open(&sequential_path).unwrap();
    let mut batched = WorkerRecoveryJournal::open(&batched_path).unwrap();
    let item = WorkerQueueItemRecord {
        message: "steer me".to_string(),
        priority: Some(crate::worker::QueuePriority::Human),
        preview: Some("preview".to_string()),
        custom_message: None,
        queue_key: None,
        queue_visible: true,
        policy: queue_policy_default(),
        forced_batch: false,
        images: Vec::new(),
    };
    sequential
        .record_queue_snapshot("s1", std::slice::from_ref(&item), &[], false)
        .unwrap();
    sequential
        .record("s1", "sess1", Some("/a.jsonl"), true, "prompt_accepted")
        .unwrap();
    sequential
        .record_queue_snapshot("s1", &[], &[], false)
        .unwrap();
    sequential
        .record("s1", "sess1", Some("/a.jsonl"), false, "turn_end")
        .unwrap();
    sequential
        .record_queue_snapshot("s1", &[], &[], false)
        .unwrap();
    sequential
        .record("s1", "sess1", Some("/a.jsonl"), false, "turn_end")
        .unwrap();
    batched
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            true,
            "prompt_accepted",
            std::slice::from_ref(&item),
            &[],
            false,
            false,
        )
        .unwrap();
    batched
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            false,
            "turn_end",
            &[],
            &[],
            false,
            false,
        )
        .unwrap();
    batched
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            false,
            "turn_end",
            &[],
            &[],
            false,
            false,
        )
        .unwrap();

    let strip_stamps = |path: &std::path::Path| -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let mut value: Value = serde_json::from_str(line).unwrap();
                if let Some(object) = value.as_object_mut() {
                    object.remove("recordedAt");
                    object.remove("recorded_at");
                }
                value
            })
            .collect()
    };
    assert_eq!(
        strip_stamps(&sequential_path),
        strip_stamps(&batched_path),
        "the batched checkpoint writes the same journal lines as the sequential form"
    );
    let latest_a = sequential.get_latest();
    let latest_b = batched.get_latest();
    assert_eq!(latest_a.len(), latest_b.len());
    assert_eq!(latest_a[0].busy, latest_b[0].busy);
    assert_eq!(latest_a[0].operation, latest_b[0].operation);
    let restored = WorkerRecoveryJournal::read_queue_snapshot(&batched_path, "s1").unwrap();
    assert_eq!(restored, Some((Vec::new(), Vec::new(), false)));
    let _ = fs::remove_dir_all(sequential_path.parent().unwrap());
    let _ = fs::remove_dir_all(batched_path.parent().unwrap());
}

#[test]
fn worker_journal_batched_checkpoint_is_all_or_nothing() {
    let path = temp_path("allornothing.recovery.jsonl");
    fs::write(&path, "").unwrap();
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal.record("s1", "sess1", None, false, "ready").unwrap();
    // Replace the journal with a directory: every append open now fails.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let result = journal.record_queue_checkpoint(
        "s1",
        "sess1",
        None,
        true,
        "prompt_accepted",
        &[],
        &[],
        false,
        false,
    );
    assert!(result.is_err());
    assert!(journal.latest.get("s1").is_some_and(|record| !record.busy));
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// TS parity oracle: TS compacts at every changed-idle record, and so
/// does the port.
#[test]
fn worker_journal_settle_compacts_single_session() {
    let path = temp_path("settle-compacts.recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("s1", "sess1", Some("/a.jsonl"), true, "prompt_accepted")
        .unwrap();
    journal
        .record("s1", "sess1", Some("/a.jsonl"), false, "turn_end")
        .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap().lines().count(),
        1,
        "the first settle compacted to the latest record"
    );
    journal
        .record("s1", "sess1", Some("/a.jsonl"), true, "prompt_accepted")
        .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap().lines().count(),
        2,
        "the second admission grows the compacted file"
    );
    journal
        .record("s1", "sess1", Some("/a.jsonl"), false, "turn_end")
        .unwrap();
    let content = fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "the settle compacts to the latest record");
    let record: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(record["busy"], false);
    assert_eq!(record["operation"], "turn_end");
    drop(journal);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    let latest = reopened.get_latest();
    assert_eq!(latest.len(), 1);
    assert!(!latest[0].busy);
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn worker_journal_batched_settle_compacts_and_restores() {
    let path = temp_path("batched-settle.recovery.jsonl");
    let item = WorkerQueueItemRecord {
        message: "steer me".to_string(),
        priority: Some(crate::worker::QueuePriority::Human),
        preview: Some("preview".to_string()),
        custom_message: None,
        queue_key: None,
        queue_visible: true,
        policy: queue_policy_default(),
        forced_batch: false,
        images: Vec::new(),
    };
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            true,
            "prompt_accepted",
            std::slice::from_ref(&item),
            &[],
            false,
            false,
        )
        .unwrap();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            false,
            "turn_end",
            &[],
            &[],
            false,
            false,
        )
        .unwrap();
    let after_first_settle = fs::read_to_string(&path).unwrap().lines().count();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            true,
            "prompt_accepted",
            std::slice::from_ref(&item),
            &[],
            false,
            false,
        )
        .unwrap();
    let after_second_admission = fs::read_to_string(&path).unwrap().lines().count();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            false,
            "turn_end",
            &[],
            &[],
            false,
            false,
        )
        .unwrap();
    let content = fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 2, "the settle compacts to verdict + snapshot");
    assert_eq!(after_first_settle, 2, "the first settle compacted");
    assert_eq!(
        after_second_admission, 4,
        "the second admission grew the file"
    );
    let verdict: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(verdict["busy"], false);
    assert_eq!(verdict["operation"], "turn_end");
    let snapshot: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(snapshot["type"], "queue_snapshot");
    // the compact keeps the LATEST snapshot per session: the
    // settle's (empty) lanes, not the admission's parked row.
    assert_eq!(snapshot["steering"].as_array().map(Vec::len), Some(0));
    drop(journal);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    let restored = reopened.latest_queue_snapshot("s1").unwrap();
    assert_eq!(restored.0, Vec::new());
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

/// An unchanged verdict appends the snapshot alone and never compacts
/// (TS `record` early-returns before its compaction check).
#[test]
fn worker_journal_unchanged_verdict_does_not_compact() {
    let path = temp_path("unchanged-nocompact.recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            None,
            true,
            "prompt_accepted",
            &[],
            &[],
            false,
            false,
        )
        .unwrap();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            None,
            false,
            "turn_end",
            &[],
            &[],
            false,
            false,
        )
        .unwrap();
    let lines_after_settle = fs::read_to_string(&path).unwrap().lines().count();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            None,
            false,
            "turn_end",
            &[],
            &[],
            false,
            false,
        )
        .unwrap();
    let lines_after_unchanged = fs::read_to_string(&path).unwrap().lines().count();
    assert_eq!(lines_after_unchanged, lines_after_settle + 1);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn worker_journal_missing_or_unreadable_file_is_not_interrupted() {
    let path = temp_path("missing.recovery.jsonl");
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    std::fs::write(&path, "not json").unwrap();
    assert!(!WorkerRecoveryJournal::read_interrupted(&path));
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn worker_journal_open_skips_torn_utf8_tail() {
    let path = temp_path("torn-utf8-tail.recovery.jsonl");
    let item = WorkerQueueItemRecord {
        message: "steer ünïcode".to_string(),
        priority: Some(crate::worker::QueuePriority::Human),
        preview: Some("preview".to_string()),
        custom_message: None,
        queue_key: None,
        queue_visible: true,
        policy: queue_policy_default(),
        forced_batch: false,
        images: Vec::new(),
    };
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record_queue_checkpoint(
            "s1",
            "sess1",
            Some("/a.jsonl"),
            true,
            "prompt_accepted",
            std::slice::from_ref(&item),
            &[],
            /*suspended*/ false,
            false,
        )
        .unwrap();
    let whole = serde_json::to_string(&WorkerRecoveryRecord {
        active_session_id: "s2".to_string(),
        session_id: "sess2".to_string(),
        session_file: None,
        busy: false,
        operation: "shütdown".to_string(),
        recorded_at: "2026-10-07T00:00:00Z".to_string(),
    })
    .unwrap();
    let torn = &whole.as_bytes()[..=whole.find('ü').unwrap()];
    assert!(std::str::from_utf8(torn).is_err());
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(torn).unwrap();
    drop(file);

    drop(journal);
    let mut healed = WorkerRecoveryJournal::open(&path).unwrap();
    // Reload after a fresh append so the assertions exercise the healed
    // file, rather than only the state loaded before the rewrite.
    healed
        .record("s1", "sess1", Some("/a.jsonl"), true, "resumed")
        .unwrap();
    drop(healed);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    assert!(WorkerRecoveryJournal::read_interrupted(&path));
    let latest = reopened.get_latest();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].active_session_id, "s1");
    assert!(latest[0].busy);
    let restored = reopened.latest_queue_snapshot("s1").unwrap();
    assert_eq!(restored.0, vec![item]);
    assert!(restored.1.is_empty());
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn worker_journal_open_heals_torn_ascii_tail() {
    let path = temp_path("torn-ascii-tail.recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("s1", "sess1", Some("/a.jsonl"), true, "prompt_accepted")
        .unwrap();
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(br#"{"activeSessionId":"s3","sessionId":"ses"#)
        .unwrap();
    drop(file);

    drop(journal);
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal.record("s2", "sess2", None, false, "ready").unwrap();
    drop(journal);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    assert!(WorkerRecoveryJournal::read_interrupted(&path));
    assert_eq!(
        reopened
            .get_latest()
            .iter()
            .filter(|record| record.active_session_id == "s2")
            .count(),
        1,
        "the record appended after the reopened journal must survive a reload"
    );
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn corrupt_complete_queue_bytes_are_preserved_before_recovery_fails() {
    for newline_terminated in [true, false] {
        let path = temp_path("corrupt-complete-queue.recovery.jsonl");
        let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
        let item = WorkerQueueItemRecord {
            message: "safeXinstruction".to_string(),
            priority: None,
            preview: None,
            custom_message: None,
            queue_key: None,
            queue_visible: true,
            policy: queue_policy_default(),
            forced_batch: false,
            images: Vec::new(),
        };
        journal
            .record_queue_snapshot("s1", &[item], &[], /*suspended*/ false)
            .unwrap();
        drop(journal);
        let mut bytes = fs::read(&path).unwrap();
        let marker = b"safeXinstruction";
        let offset = bytes
            .windows(marker.len())
            .position(|part| part == marker)
            .unwrap();
        bytes[offset + 4] = 0xff;
        if newline_terminated {
            bytes.extend_from_slice(br#"{"activeSessionId":"torn"#);
        } else {
            assert_eq!(bytes.pop(), Some(b'\n'));
        }
        fs::write(&path, &bytes).unwrap();
        let result = WorkerRecoveryJournal::open(&path);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(
            result.is_err(),
            "complete corrupt queued prompts must block recovery"
        );
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

#[test]
fn corrupt_complete_worker_identifiers_are_preserved_before_recovery_fails() {
    for newline_terminated in [true, false] {
        let path = temp_path("corrupt-complete-verdict.recovery.jsonl");
        let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
        journal
            .record("badXsession", "sess1", None, true, "prompt_accepted")
            .unwrap();
        drop(journal);
        let mut bytes = fs::read(&path).unwrap();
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
        fs::write(&path, &bytes).unwrap();
        assert!(WorkerRecoveryJournal::read_latest(&path).is_err());
        assert!(WorkerRecoveryJournal::open(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

#[test]
fn a_complete_worker_record_without_newline_survives_healing() {
    let path = temp_path("complete-eof.recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    journal
        .record("s1", "sess1", None, true, "prompt_accepted")
        .unwrap();
    let expected = journal.get_latest();
    drop(journal);
    let mut bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.pop(), Some(b'\n'));
    fs::write(&path, bytes).unwrap();
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    assert_eq!(reopened.get_latest(), expected);
    assert_eq!(fs::read(&path).unwrap().last(), Some(&b'\n'));
    drop(reopened);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn competing_worker_writers_cannot_replace_an_active_append() {
    for contender in ["open", "settle"] {
        let path = temp_path("active-append.recovery.jsonl");
        let mut owner = WorkerRecoveryJournal::open(&path).unwrap();
        owner
            .record("s1", "sess1", None, true, "prompt_accepted")
            .unwrap();
        let first = owner.get_latest().pop().unwrap();
        let record = WorkerRecoveryRecord {
            active_session_id: "s2".to_string(),
            session_id: "sess2".to_string(),
            session_file: None,
            busy: true,
            operation: "prompt_accepted".to_string(),
            recorded_at: "2026-10-11T00:00:01Z".to_string(),
        };
        let mut bytes = serde_json::to_vec(&record).unwrap();
        bytes.push(b'\n');
        let split = bytes.len() / 2;
        let mut active_append = OpenOptions::new().append(true).open(&path).unwrap();
        active_append.write_all(&bytes[..split]).unwrap();
        let expected = fs::read(&path).unwrap();
        let result = match contender {
            "open" => WorkerRecoveryJournal::open(&path).map(drop),
            "settle" => WorkerRecoveryJournal::settle_busy_records(&path, "worker_gave_up"),
            _ => unreachable!("known contender"),
        };
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert!(
            result.is_err(),
            "a rival writer must not acquire the active journal"
        );
        active_append.write_all(&bytes[split..]).unwrap();
        active_append.sync_all().unwrap();
        drop(active_append);
        drop(owner);
        let reopened = WorkerRecoveryJournal::open(&path).unwrap();
        let mut latest = reopened.get_latest();
        latest.sort_by(|left, right| left.active_session_id.cmp(&right.active_session_id));
        assert_eq!(latest, vec![first, record]);
        drop(reopened);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

#[cfg(unix)]
#[test]
#[allow(clippy::used_underscore_binding)] // Intentionally duplicate the private lifetime guard to model an inherited descriptor.
fn dropping_a_journal_releases_ownership_while_a_duplicate_handle_survives() {
    let path = temp_path("duplicate-owner.recovery.jsonl");
    let mut owner = WorkerRecoveryJournal::open(&path).unwrap();
    owner
        .record("s1", "sess1", None, true, "prompt_accepted")
        .unwrap();
    let expected = owner.get_latest();
    let inherited = owner._write_owner.file.try_clone().unwrap();
    assert!(WorkerRecoveryJournal::open(&path).is_err());

    drop(owner);
    let successor = WorkerRecoveryJournal::open(&path)
        .expect("logical owner drop releases its lock even while a duplicate handle survives");
    assert_eq!(successor.get_latest(), expected);
    assert!(WorkerRecoveryJournal::open(&path).is_err());

    drop(inherited);
    assert!(
        WorkerRecoveryJournal::open(&path).is_err(),
        "closing the old handle must not release the successor's ownership",
    );
    drop(successor);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    assert_eq!(reopened.get_latest(), expected);
    drop(reopened);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
