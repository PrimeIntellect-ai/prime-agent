use super::*;

fn input(title: &str) -> TaskCreateInput {
    TaskCreateInput {
        title: title.to_string(),
        description: "Done when the PR is merged".to_string(),
        worker_session_id: Some("durable-worker".to_string()),
        ..Default::default()
    }
}

#[test]
fn commitments_survive_reopen_and_only_explicit_completion_hides_them() {
    let dir = tempfile::tempdir().unwrap();
    let store = TaskStore::new(dir.path());
    assert_eq!(store.list(false).unwrap(), Vec::new());
    assert!(!dir.path().join("tasks.json").exists());
    let task = store.create(input("Merge PR")).unwrap();
    let waiting = store
        .update(
            &task.id,
            TaskUpdateInput {
                status: Some(TaskStatus::Waiting),
                next_action: Some("Wait for reviewer approval".to_string()),
                blocker: Some("Approval required".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    let reopened = TaskStore::new(dir.path());
    assert_eq!(reopened.list(false).unwrap(), vec![waiting]);
    let noted = reopened
        .update(
            &task.id,
            TaskUpdateInput {
                completion_note: Some("An earlier note is not completion evidence".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(reopened
        .update(
            &task.id,
            TaskUpdateInput {
                status: Some(TaskStatus::Done),
                ..Default::default()
            }
        )
        .is_err());
    assert_eq!(reopened.get(&task.id).unwrap(), noted);
    let before = fs::read(dir.path().join("tasks.json")).unwrap();
    assert!(reopened
        .update(
            &task.id,
            TaskUpdateInput {
                status: Some(TaskStatus::Done),
                completion_note: Some("  ".to_string()),
                ..Default::default()
            }
        )
        .is_err());
    assert_eq!(fs::read(dir.path().join("tasks.json")).unwrap(), before);
    let done = reopened
        .update(
            &task.id,
            TaskUpdateInput {
                status: Some(TaskStatus::Done),
                completion_note: Some("PR merged at the linked commit".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(reopened.list(false).unwrap(), Vec::new());
    assert!(reopened
        .update(
            &task.id,
            TaskUpdateInput {
                completion_note: Some(String::new()),
                ..Default::default()
            }
        )
        .is_err());
    assert_eq!(TaskStore::new(dir.path()).list(true).unwrap(), vec![done]);
    assert!(
        reopened
            .update(
                &task.id,
                TaskUpdateInput {
                    status: Some(TaskStatus::Active),
                    completion_note: Some("should not survive reopen".to_string()),
                    ..Default::default()
                },
            )
            .is_err(),
        "reopening a terminal task rejects a nonblank completion_note instead of discarding it"
    );
    let active = reopened
        .update(
            &task.id,
            TaskUpdateInput {
                status: Some(TaskStatus::Active),
                worker_session_id: Some(String::new()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(active.completion_note, "");
    assert_eq!(active.worker_session_id, None);
    assert_eq!(reopened.list(false).unwrap(), vec![active]);
    assert!(
        reopened
            .update(
                &task.id,
                TaskUpdateInput {
                    status: Some(TaskStatus::Done),
                    ..Default::default()
                }
            )
            .is_err(),
        "a reopened task needs new completion evidence"
    );
}

#[test]
fn open_view_retains_paused_and_waiting_and_all_view_retains_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let store = TaskStore::new(dir.path());
    let mut expected_open = Vec::new();
    let mut expected_all = Vec::new();
    for status in [
        TaskStatus::Inbox,
        TaskStatus::Queued,
        TaskStatus::Active,
        TaskStatus::Waiting,
        TaskStatus::Paused,
        TaskStatus::Done,
        TaskStatus::Cancelled,
    ] {
        let task = store.create(input("Commitment")).unwrap();
        let task = store
            .update(
                &task.id,
                TaskUpdateInput {
                    status: Some(status),
                    completion_note: Some("Achieved requested outcome".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        if !matches!(status, TaskStatus::Done | TaskStatus::Cancelled) {
            expected_open.push(task.clone());
        }
        expected_all.push(task);
    }
    assert_eq!(store.list(false).unwrap(), expected_open);
    assert_eq!(store.list(true).unwrap(), expected_all);
}

#[test]
fn stale_edits_fail_without_overwriting_other_fields() {
    let dir = tempfile::tempdir().unwrap();
    let store = TaskStore::new(dir.path());
    let task = store.create(input("Review PR")).unwrap();
    let updated = store
        .update(
            &task.id,
            TaskUpdateInput {
                expected_revision: Some(task.revision),
                next_action: Some("Read the updated diff".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(store
        .update(
            &task.id,
            TaskUpdateInput {
                expected_revision: Some(task.revision),
                status: Some(TaskStatus::Cancelled),
                ..Default::default()
            }
        )
        .is_err());
    assert_eq!(store.get(&task.id).unwrap(), updated);
    assert!(store.update("missing", TaskUpdateInput::default()).is_err());
    assert!(store.create(input(" ")).is_err());
    assert_eq!(store.list(true).unwrap(), vec![updated]);
}

#[test]
fn malformed_or_unreadable_register_never_becomes_an_empty_success() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.json");
    let store = TaskStore::new(dir.path());
    for raw in ["{partial", r#"{"version":2,"nextId":1,"tasks":[]}"#] {
        fs::write(&path, raw).unwrap();
        assert!(store.list(true).is_err());
        assert!(store
            .create(input("Must not replace existing data"))
            .is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    }
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(store.list(false).is_err());
    assert!(store.create(input("Must not report success")).is_err());
}

#[test]
fn concurrent_writers_keep_all_acknowledged_tasks_and_partial_updates() {
    let dir = tempfile::tempdir().unwrap();
    let store = TaskStore::new(dir.path());
    let shared = store.create(input("Shared task")).unwrap();
    let threads: Vec<_> = (0..4)
        .map(|writer| {
            let store = store.clone();
            let shared_id = shared.id.clone();
            std::thread::spawn(move || {
                for item in 0..4 {
                    store
                        .create(input(&format!("Writer {writer} item {item}")))
                        .unwrap();
                }
                let patch = match writer {
                    0 => TaskUpdateInput {
                        title: Some("New title".to_string()),
                        ..Default::default()
                    },
                    1 => TaskUpdateInput {
                        area: Some("Reviews".to_string()),
                        ..Default::default()
                    },
                    2 => TaskUpdateInput {
                        next_action: Some("Read diff".to_string()),
                        ..Default::default()
                    },
                    _ => TaskUpdateInput {
                        blocker: Some("CI pending".to_string()),
                        ..Default::default()
                    },
                };
                store.update(&shared_id, patch).unwrap();
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let tasks = TaskStore::new(dir.path()).list(true).unwrap();
    assert_eq!(tasks.len(), 17);
    let ids: std::collections::HashSet<_> = tasks.iter().map(|task| &task.id).collect();
    assert_eq!(ids.len(), tasks.len());
    let updated = store.get(&shared.id).unwrap();
    assert_eq!(
        (
            updated.title.as_str(),
            updated.area.as_str(),
            updated.next_action.as_str(),
            updated.blocker.as_str()
        ),
        ("New title", "Reviews", "Read diff", "CI pending")
    );
    assert_eq!(updated.revision, 5);
    #[cfg(unix)]
    assert_eq!(
        crate::platform::perms::file_mode(&dir.path().join("tasks.json")),
        Some(0o600)
    );
}
