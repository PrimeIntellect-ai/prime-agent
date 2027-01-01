use super::*;

#[test]
fn failed_new_session_prepare_preserves_the_live_trace_registration() {
    let _env = crate::trace_test_env::lock_env();
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("not-a-directory");
    std::fs::write(&blocked, "synthetic blocker").unwrap();
    let old_path = blocked.join("old.jsonl");
    let agent_dir = dir.path().join("agent");
    let (_, consent) =
        pa_core::agent_traces::ContinuousTraceUpload::load_settings(dir.path(), &agent_dir);
    let controller = pa_core::agent_traces::ContinuousTraceUpload::install(
        dir.path(),
        &agent_dir,
        Some(&old_path),
        consent,
    )
    .unwrap();
    let mut store = SessionFile::create(dir.path().to_str().unwrap(), None, 0);
    store.set_path(old_path.clone());
    store.trace_upload = Some(controller.clone());
    let core = Arc::new(Mutex::new(SessionCore::test_core(
        Some(store),
        dir.path().to_string_lossy().into_owned(),
    )));
    let navigation = SessionNavigation::new(
        Arc::new(crate::engine::ScriptedEngine::default()),
        core.clone(),
    );
    assert!(navigation.prepare_new_session(&json!({})).is_err());
    let live = core.lock().unwrap();
    assert_eq!(live.store.as_ref().unwrap().path, old_path);
    assert!(Arc::ptr_eq(
        live.store.as_ref().unwrap().trace_upload.as_ref().unwrap(),
        &controller
    ));
    drop(live);
    // A cancelled predecessor cannot transfer its registry slot again.
    assert!(controller
        .rebind(dir.path(), &dir.path().join("probe.jsonl"))
        .is_some());
    assert!(!agent_dir.join("agent-traces-outbox").exists());
}
