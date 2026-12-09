#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

struct PrintLane {
    home: tempfile::TempDir,
    agent_dir: PathBuf,
}

fn lane() -> PrintLane {
    let home = tempfile::TempDir::new().unwrap();
    let agent_dir = home.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    PrintLane { home, agent_dir }
}

impl PrintLane {
    fn kernel_python() -> PathBuf {
        if let Some(explicit) = std::env::var_os("PA_E2E_KERNEL_PYTHON") {
            let explicit = PathBuf::from(explicit);
            assert!(
                explicit.exists(),
                "PA_E2E_KERNEL_PYTHON {} not found",
                explicit.display()
            );
            return explicit;
        }
        let candidate = PathBuf::from(std::env::var("HOME").map_or_else(
            |_| "/home/ubuntu/.prime/agent/kernel-venv/bin/python".to_string(),
            |home| format!("{home}/.prime/agent/kernel-venv/bin/python"),
        ));
        assert!(
            candidate.exists(),
            "kernel python {} not found: set PA_E2E_KERNEL_PYTHON (the kernel-venv layout the \
             product's own bootstrap creates) — the inline-subagent e2es cannot run without one",
            candidate.display()
        );
        candidate
    }

    fn command(
        &self,
        args: &[&str],
        script: &serde_json::Value,
        kernel_python: &Path,
        env_extra: &[(&str, &str)],
    ) -> (std::process::Command, PathBuf, PathBuf) {
        let bin = env!("CARGO_BIN_EXE_prime-agent");
        let skills = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills");
        let python_paths = [skills.join("agent-message/src"), skills.join("goal/src")];
        let python_path = std::env::join_paths(python_paths).expect("skill import paths");
        #[cfg(unix)]
        let wrapper = {
            let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
            let wrapper = self.home.path().join("kernel-python-with-skills");
            std::fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\nexport PYTHONPATH={}\nexec {} \"$@\"\n",
                    quote(&python_path.to_string_lossy()),
                    quote(&kernel_python.to_string_lossy())
                ),
            )
            .unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
            wrapper
        };
        #[cfg(windows)]
        let wrapper = {
            let wrapper = self.home.path().join("kernel-python-with-skills.cmd");
            std::fs::write(
                &wrapper,
                format!(
                    "@echo off\r\nset \"PYTHONPATH={}\"\r\n\"{}\" %*\r\n",
                    python_path.to_string_lossy().replace('%', "%%"),
                    kernel_python.to_string_lossy().replace('%', "%%")
                ),
            )
            .unwrap();
            wrapper
        };
        let mut command = std::process::Command::new(bin);
        command
            .args(args)
            .env("HOME", self.home.path())
            .env("PRIME_AGENT_CODING_AGENT_DIR", &self.agent_dir)
            .env("PRIME_AGENT_FAUX_SCRIPT", script.to_string())
            .env("PRIME_AGENT_KERNEL_PYTHON", &wrapper)
            .env_remove("RLM_DEPTH")
            .env_remove("RLM_MAX_DEPTH")
            .env_remove("PRIME_AGENT_SESSION_DIR")
            .env_remove("PRIME_AGENT_CODING_AGENT_SESSION_DIR")
            .current_dir(self.home.path());
        for (key, value) in env_extra {
            command.env(key, value);
        }
        let stdout_path = self.home.path().join("stdout.log");
        let stderr_path = self.home.path().join("stderr.log");
        command
            .stdout(std::fs::File::create(&stdout_path).unwrap())
            .stderr(std::fs::File::create(&stderr_path).unwrap());
        pa_core::platform::set_new_process_group(&mut command);
        (command, stdout_path, stderr_path)
    }

    fn run(
        &self,
        args: &[&str],
        script: &serde_json::Value,
        kernel_python: &Path,
        env_extra: &[(&str, &str)],
    ) -> (String, String, i32) {
        let (command, stdout_path, stderr_path) =
            self.command(args, script, kernel_python, env_extra);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let status = runtime.block_on(async {
            let mut child = tokio::process::Command::from(command)
                .kill_on_drop(true)
                .spawn()
                .expect("binary present");
            let pid = child.id().expect("running child") as i32;
            if let Ok(status) =
                tokio::time::timeout(std::time::Duration::from_secs(120), child.wait()).await
            {
                Some(status.expect("print run exits"))
            } else {
                let _ = pa_core::platform::kill_process_group_or_pid(pid);
                let _ = child.wait().await;
                None
            }
        });
        let stdout = std::fs::read_to_string(stdout_path).unwrap();
        let stderr = std::fs::read_to_string(stderr_path).unwrap();
        let status = status.unwrap_or_else(|| {
            panic!("print run exceeded 120s; stderr: {stderr}\nstdout: {stdout}")
        });
        (stdout, stderr, status.code().unwrap_or(-1))
    }

    fn run_measuring_exit_lag(
        &self,
        args: &[&str],
        script: &serde_json::Value,
        kernel_python: &Path,
        final_answer: &str,
    ) -> (String, String, i32, Option<std::time::Duration>) {
        let (mut command, stdout_path, stderr_path) =
            self.command(args, script, kernel_python, &[]);
        let sessions = self.agent_dir.join("sessions");
        let mut child = command.spawn().expect("binary present");
        let needle = format!("\"{final_answer}\"");
        let mut answer_at = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while std::time::Instant::now() < deadline {
            if answer_at.is_none()
                && std::fs::read_dir(&sessions).is_ok_and(|entries| {
                    entries.flatten().any(|entry| {
                        entry.path().extension().and_then(|e| e.to_str()) == Some("jsonl")
                            && std::fs::read_to_string(entry.path())
                                .is_ok_and(|text| text.contains(&needle))
                    })
                })
            {
                answer_at = Some(std::time::Instant::now());
            }
            if let Some(status) = child.try_wait().expect("print run is observable") {
                let stdout = std::fs::read_to_string(&stdout_path).unwrap();
                let stderr = std::fs::read_to_string(&stderr_path).unwrap();
                let lag = answer_at.map(|at| std::time::Instant::now().duration_since(at));
                return (stdout, stderr, status.code().unwrap_or(-1), lag);
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("print run exceeded 120s; the final answer landed: {answer_at:?}");
    }

    fn parent_session_file(&self) -> PathBuf {
        let sessions = self.agent_dir.join("sessions");
        let listing = std::fs::read_dir(&sessions).unwrap_or_else(|error| {
            panic!(
                "the print run persisted its session ({}): {error}; agent dir: {:?}",
                sessions.display(),
                std::fs::read_dir(self.home.path())
                    .map(|entries| entries
                        .flatten()
                        .map(|entry| entry.path())
                        .collect::<Vec<_>>())
                    .unwrap_or_default()
            )
        });
        let mut files: Vec<PathBuf> = listing
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect();
        files.sort();
        assert_eq!(files.len(), 1, "one parent session file: {files:?}");
        files.into_iter().next().unwrap()
    }

    fn entries(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .expect("the session file is readable")
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()
            .expect("the session file is valid jsonl")
    }
}

fn spawn_cell() -> String {
    "a = await rlm.spawn(\"run the alpha task\", name=\"alpha\")\n\
     b = await rlm.spawn(\"run the beta task\", name=\"beta\")\n\
     print(\"SPAWNED\", a.rlm_child_id, b.rlm_child_id)"
        .to_string()
}

fn reply_cell(child: &str) -> String {
    format!(
        "await agent_message.send(\"{child}-RESULT\", receiver_role=\"parent\")\nprint(\"{child} REPLIED\")"
    )
}

fn combined_parent_script() -> serde_json::Value {
    serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": spawn_cell() } },
            ] },
            "WAITING",
            "COMBINED ALPHA-RESULT BETA-RESULT",
        ],
        "repeatLastResponse": true,
        "children": {
            "alpha": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": reply_cell("ALPHA") } },
                ] },
                "alpha finished",
            ] },
            "beta": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": reply_cell("BETA") } },
                ] },
                "beta finished",
            ] },
        },
    })
}

#[test]
fn print_inline_subagents_wait_for_replies_and_combine_them() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let (stdout, stderr, code) = lane.run(
        &["-p", "delegate the work"],
        &combined_parent_script(),
        &kernel,
        &[],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(stdout.trim_end(), "COMBINED ALPHA-RESULT BETA-RESULT");

    let parent_file = lane.parent_session_file();
    let parent_entries = PrintLane::entries(&parent_file);
    let messages: Vec<&serde_json::Value> = parent_entries
        .iter()
        .filter(|entry| entry.get("type").and_then(|t| t.as_str()) == Some("custom_message"))
        .filter(|entry| entry.get("customType").and_then(|t| t.as_str()) == Some("agent_message"))
        .collect();
    let mut reply_rows: Vec<&str> = messages
        .iter()
        .filter_map(|row| row.pointer("/details/message").and_then(|m| m.as_str()))
        .filter(|message| message.ends_with("-RESULT"))
        .collect();
    reply_rows.sort_unstable();
    assert_eq!(
        reply_rows,
        ["ALPHA-RESULT", "BETA-RESULT"],
        "both child replies landed as agent_message rows"
    );
    for row in messages {
        let message = row
            .pointer("/details/message")
            .and_then(|m| m.as_str())
            .unwrap_or_default();
        if message.ends_with("-RESULT") {
            assert_eq!(
                row.pointer("/details/fromRelationship")
                    .and_then(|r| r.as_str()),
                Some("child"),
                "the reply row is labeled from the child: {row}"
            );
        }
    }

    let parent_id = Path::new(&parent_file)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .expect("the parent session id")
        .to_string();
    let artifacts = lane.agent_dir.join("session-artifacts").join(&parent_id);
    let mut child_dirs: Vec<PathBuf> = std::fs::read_dir(&artifacts)
        .expect("the parent's session-artifacts tree")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("sub-"))
        })
        .collect();
    child_dirs.sort();
    assert_eq!(
        child_dirs.len(),
        2,
        "two child session dirs: {child_dirs:?}"
    );
    for child_dir in &child_dirs {
        let child_files: Vec<PathBuf> = std::fs::read_dir(child_dir)
            .expect("the child session dir")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect();
        assert_eq!(
            child_files.len(),
            1,
            "one child session file in {child_dir:?}"
        );
        let entries = PrintLane::entries(&child_files[0]);
        let header = entries
            .iter()
            .find(|entry| entry.get("type").and_then(|t| t.as_str()) == Some("session"))
            .expect("the child header row");
        assert_eq!(
            header.get("rlmDepth").and_then(serde_json::Value::as_u64),
            Some(1),
            "the child header records depth 1: {header}"
        );
        assert_eq!(
            header.get("parentSession").and_then(|p| p.as_str()),
            Some(parent_file.display().to_string().as_str()),
            "the child header names the parent session file: {header}"
        );
        let last_assistant = entries
            .iter()
            .rev()
            .find_map(|entry| {
                (entry.get("type").and_then(|t| t.as_str()) == Some("message")
                    && entry.pointer("/message/role").and_then(|r| r.as_str()) == Some("assistant"))
                .then(|| entry.clone())
            })
            .expect("the child's terminal assistant row");
        let text = last_assistant
            .pointer("/message/content/0/text")
            .and_then(|t| t.as_str())
            .unwrap_or_default();
        assert!(
            text.contains("finished"),
            "the child finished its task: {text}"
        );
        let child_id = child_files[0]
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("the child session id")
            .to_string();
        let snapshot = artifacts
            .join("session-artifacts")
            .join(&child_id)
            .join("kernel-state.dill");
        assert!(
            snapshot.exists(),
            "the disposed kernel's final snapshot landed at {}",
            snapshot.display()
        );
    }
}

#[test]
fn print_inline_subagents_enforce_the_depth_limit() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let spawn_attempt = "try:\n    g = await rlm.spawn(\"run the grandkid task\", name=\"grandkid\")\n    print(\"SPAWN_OK\", g.rlm_child_id)\nexcept Exception as error:\n    print(\"SPAWN_FAILED:\", error)".to_string();
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": "kid = await rlm.spawn(\"run the kid task\", name=\"kid\")\nprint(\"KID\", kid.rlm_child_id)" } },
            ] },
            "PARENT DONE",
        ],
        "repeatLastResponse": true,
        "children": {
            "kid": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": spawn_attempt } },
                ] },
                "kid finished",
            ] },
        },
    });
    let (stdout, stderr, code) = lane.run(
        &["-p", "delegate once"],
        &script,
        &kernel,
        &[("RLM_MAX_DEPTH", "1")],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(stdout.trim_end(), "PARENT DONE");

    let parent_file = lane.parent_session_file();
    let parent_id = Path::new(&parent_file)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .expect("the parent session id")
        .to_string();
    let artifacts = lane.agent_dir.join("session-artifacts").join(&parent_id);
    let child_dirs: Vec<PathBuf> = std::fs::read_dir(&artifacts)
        .expect("the kid's session dir exists")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("sub-"))
        })
        .collect();
    assert_eq!(child_dirs.len(), 1, "one child session dir: {child_dirs:?}");
    let kid_file: Vec<PathBuf> = std::fs::read_dir(&child_dirs[0])
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    let kid_entries = PrintLane::entries(&kid_file[0]);
    let kid_text = serde_json::to_string(&kid_entries).unwrap();
    assert!(
        kid_text.contains("RLM recursion depth limit reached (RLM_DEPTH=1, RLM_MAX_DEPTH=1)"),
        "the depth-1 child's spawn carried the shared depth-limit error"
    );
    let parent_text = serde_json::to_string(&PrintLane::entries(&parent_file)).unwrap();
    assert!(
        parent_text.contains("[child-exited: no-reply child:kid]"),
        "the parent read the no-reply notice: {parent_text}"
    );
}

/// A factory state's child in print mode: the spawn's run tag carries the
/// state's output contract, so the inline child's `rlm.factory.emit`
/// checks the value and writes the accepted outputs beside its session
/// file, where the factory executor reads them.
#[test]
fn print_inline_factory_child_emits_through_its_contract() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let spawn = "from rlm import _spawn\n\
        h = await _spawn(\"write the line\", name=\"emitter\", \
        factory={\"runId\": \"run-1\", \"specId\": \"spec\", \"stateId\": \"plan\"}, \
        factory_contract={\"outputs\": [{\"name\": \"line\", \"type\": \"text\"}], \"records\": {}, \"inputs\": {\"topic\": \"tides\"}})\n\
        print(\"SPAWNED\", h.rlm_child_id)";
    let emit = "inputs = await rlm.factory.inputs()\n\
        receipt = await rlm.factory.emit(line=\"about \" + inputs[\"topic\"])\n\
        await agent_message.send(f\"EMITTED {receipt['accepted']} {receipt['missing']}\", receiver_role=\"parent\")";
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython", "arguments": { "code": spawn } },
            ] },
            "PARENT DONE",
        ],
        "repeatLastResponse": true,
        "children": {
            "emitter": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython", "arguments": { "code": emit } },
                ] },
                "emitter finished",
            ] },
        },
    });
    let (stdout, stderr, code) = lane.run(&["-p", "run the state"], &script, &kernel, &[]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");

    let parent_file = lane.parent_session_file();
    let parent_text = serde_json::to_string(&PrintLane::entries(&parent_file)).unwrap();
    assert!(
        parent_text.contains("EMITTED ['line'] []"),
        "the child's emit was accepted: {parent_text}"
    );
    let parent_id = parent_file
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap();
    let artifacts = lane.agent_dir.join("session-artifacts").join(parent_id);
    let child_dirs: Vec<PathBuf> = std::fs::read_dir(&artifacts)
        .expect("the child's session dir exists")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("sub-"))
        })
        .collect();
    assert_eq!(child_dirs.len(), 1, "one child session dir: {child_dirs:?}");
    let outputs: serde_json::Value = serde_json::from_slice(
        &std::fs::read(child_dirs[0].join("factory-outputs.json")).expect("the outputs file"),
    )
    .unwrap();
    assert_eq!(outputs, serde_json::json!({"line": "about tides"}));
}

#[test]
fn print_no_session_factory_child_emits_into_its_session_dir() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let spawn = "from rlm import _spawn\n\
        h = await _spawn(\"write the line\", name=\"emitter\", \
        factory={\"runId\": \"run-1\", \"specId\": \"spec\", \"stateId\": \"plan\"}, \
        factory_contract={\"outputs\": [{\"name\": \"line\", \"type\": \"text\"}], \"records\": {}, \"inputs\": {}})\n\
        open(\"spawned.txt\", \"w\").write(str(h.session_dir))";
    let emit = "try:\n\
        \x20   receipt = await rlm.factory.emit(line=\"no session\")\n\
        \x20   result = f\"EMITTED {receipt['accepted']} {receipt['missing']}\"\n\
        except Exception as error:\n\
        \x20   result = f\"EMIT FAILED: {error}\"\n\
        open(\"emitted.txt\", \"w\").write(result)";
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython", "arguments": { "code": spawn } },
            ] },
            "PARENT DONE",
        ],
        "repeatLastResponse": true,
        "children": {
            "emitter": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython", "arguments": { "code": emit } },
                ] },
                "emitter finished",
            ] },
        },
    });
    let (stdout, stderr, code) = lane.run(
        &["-p", "--no-session", "run the state"],
        &script,
        &kernel,
        &[],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");

    let emitted = std::fs::read_to_string(lane.home.path().join("emitted.txt"))
        .expect("the child ran its emit cell");
    assert_eq!(emitted, "EMITTED ['line'] []");
    let child_dir = PathBuf::from(
        std::fs::read_to_string(lane.home.path().join("spawned.txt"))
            .expect("the parent recorded the child's session dir"),
    );
    let outputs: serde_json::Value = serde_json::from_slice(
        &std::fs::read(child_dir.join("factory-outputs.json")).expect("the outputs file"),
    )
    .unwrap();
    std::fs::remove_dir_all(&child_dir).unwrap();
    assert_eq!(outputs, serde_json::json!({"line": "no session"}));
}

/// A settled factory child's collect reports its task work idle: the inline
/// settle already waits out background bash, so the executor need not pause
/// the run as unverified. An ordinary child carries no task-activity flag.
#[test]
fn print_inline_collect_reports_a_settled_factory_child_idle() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let cell = "from rlm import _spawn\n\
        f = await _spawn(\"finish the state\", name=\"stater\", \
        factory={\"runId\": \"run-1\", \"specId\": \"spec\", \"stateId\": \"plan\"})\n\
        p = await rlm.spawn(\"finish the task\", name=\"plain\")\n\
        done = await rlm.collect([f, p], timeout_ms=60000)\n\
        print(\"TASK_BUSY\", [(r.settled, r.factory_task_busy) for r in done])";
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython", "arguments": { "code": cell } },
            ] },
            "PARENT DONE",
        ],
        "repeatLastResponse": true,
        "children": {
            "stater": { "responses": ["state finished"] },
            "plain": { "responses": ["task finished"] },
        },
    });
    let (stdout, stderr, code) = lane.run(&["-p", "collect the children"], &script, &kernel, &[]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    let parent_text =
        serde_json::to_string(&PrintLane::entries(&lane.parent_session_file())).unwrap();
    assert!(
        parent_text.contains("TASK_BUSY [(True, False), (True, None)]"),
        "the settled factory child reads idle and the plain child carries no flag: {parent_text}"
    );
}

/// A print session's children live in its own process, so its factory runs
/// end with it: resuming a run this process did not start refuses and names
/// the daemon path.
#[test]
fn print_factory_resume_refuses_a_run_this_process_did_not_start() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    std::fs::write(
        lane.agent_dir.join("settings.json"),
        r#"{"factory": {"enabled": true}}"#,
    )
    .unwrap();
    let cell = "try:\n    await rlm.factory.resume(\"run-from-an-earlier-process\")\n\
        except ValueError as error:\n    print(\"REFUSED\", error)";
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython", "arguments": { "code": cell } },
            ] },
            "PARENT DONE",
        ],
        "repeatLastResponse": true,
    });
    let (stdout, stderr, code) = lane.run(&["-p", "resume the run"], &script, &kernel, &[]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    let parent_text =
        serde_json::to_string(&PrintLane::entries(&lane.parent_session_file())).unwrap();
    assert!(
        parent_text.contains("REFUSED") && parent_text.contains("run machines under the daemon"),
        "the print host refuses the resume and names the daemon: {parent_text}"
    );
}

#[test]
fn print_inline_subagents_wait_for_a_retasked_child() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let follow_up_cell = "collected = await rlm.collect([\"kid\"], timeout_ms=60000)\nprint(\"FIRST-TASK\", collected[0].status, collected[0].settled, collected[0].answer_text)\nawait agent_message.send(\"SECOND-RESULT\", receiver_role=\"child\", receiver_name=\"kid\")\nretasked = await rlm.collect([\"kid\"], timeout_ms=60000)\nprint(\"SECOND-TASK\", retasked[0].status, retasked[0].settled, retasked[0].answer_text)".to_string();
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": "kid = await rlm.spawn(\"run the kid task\", name=\"kid\")\nprint(\"KID\", kid.rlm_child_id)" } },
            ] },
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": follow_up_cell } },
            ] },
            "WAITING",
            "ALL REPLIES READ",
        ],
        "repeatLastResponse": true,
        "children": {
            "kid": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": reply_cell("FIRST") } },
                ] },
                "kid finished the first task",
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": reply_cell("SECOND") } },
                ] },
                "kid finished the second task",
            ] },
        },
    });
    let (stdout, stderr, code) = lane.run(&["-p", "delegate twice"], &script, &kernel, &[]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(
        stdout.trim_end(),
        "ALL REPLIES READ",
        "the terminal answer ran after the second reply, not the pre-replies \"WAITING\" turn"
    );

    let parent_file = lane.parent_session_file();
    let parent_entries = PrintLane::entries(&parent_file);
    let mut reply_rows: Vec<&str> = parent_entries
        .iter()
        .filter(|entry| entry.get("type").and_then(|t| t.as_str()) == Some("custom_message"))
        .filter(|entry| entry.get("customType").and_then(|t| t.as_str()) == Some("agent_message"))
        .filter_map(|row| row.pointer("/details/message").and_then(|m| m.as_str()))
        .filter(|message| message.ends_with("-RESULT"))
        .collect();
    reply_rows.sort_unstable();
    assert_eq!(
        reply_rows,
        ["FIRST-RESULT", "SECOND-RESULT"],
        "the re-tasked child processed the follow-up and replied again"
    );

    let parent_text = serde_json::to_string(&parent_entries).unwrap();
    assert!(
        parent_text.contains("FIRST-TASK done True kid finished the first task"),
        "the collect before the follow-up read the first task's settled answer: {parent_text}"
    );
    assert!(
        parent_text.contains("SECOND-TASK done True kid finished the second task"),
        "the collect after the follow-up returned the second task's answer: {parent_text}"
    );
}

#[test]
fn print_inline_subagents_report_a_failed_child_then_a_clean_retry() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let retask_cell = "collected = await rlm.collect([\"flaky\"], timeout_ms=60000)\nprint(\"FIRST-COLLECT\", collected[0].status, collected[0].error)\nawait agent_message.send(\"retry the task\", receiver_role=\"child\", receiver_name=\"flaky\")".to_string();
    let second_collect_cell =
        "collected = await rlm.collect([\"flaky\"], timeout_ms=60000)\nprint(\"SECOND-COLLECT\", collected[0].status, collected[0].error)".to_string();
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": "kid = await rlm.spawn(\"run the kid task\", name=\"flaky\")\nprint(\"KID\", kid.rlm_child_id)" } },
            ] },
            "WAITING",
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": retask_cell } },
            ] },
            "RETASKED",
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": second_collect_cell } },
            ] },
            "RETRY CLEAN",
        ],
        "repeatLastResponse": true,
        "children": {
            "flaky": { "responses": [
                { "text": "the provider exploded mid-task", "stopReason": "error",
                  "errorMessage": "faux provider exploded", "delayMs": 3000 },
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": reply_cell("SECOND") } },
                ] },
                "kid finished the retry",
            ] },
        },
    });
    let (stdout, stderr, code) =
        lane.run(&["-p", "delegate the flaky task"], &script, &kernel, &[]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(stdout.trim_end(), "RETRY CLEAN");

    let parent_file = lane.parent_session_file();
    let entries = PrintLane::entries(&parent_file);
    let parent_text = serde_json::to_string(&entries).unwrap();
    let failure_at = entries
        .iter()
        .position(|entry| {
            entry.get("type").and_then(|t| t.as_str()) == Some("custom_message")
                && entry.get("customType").and_then(|t| t.as_str()) == Some("rlm_child_failure")
        })
        .expect("the parent read the failed child's failure row");
    assert_eq!(
        entries[failure_at]
            .pointer("/details/error")
            .and_then(|e| e.as_str()),
        Some("faux provider exploded"),
        "the failure row carries the terminal error: {}",
        entries[failure_at]
    );
    assert!(
        !parent_text.contains("no-reply child:"),
        "the failed run never read as a completed-without-reply notice: {parent_text}"
    );
    assert!(
        parent_text.contains("FIRST-COLLECT error faux provider exploded"),
        "the collect after the failure read the error status: {parent_text}"
    );
    let reply_at = custom_row_at(&entries, "agent_message", Some("SECOND-RESULT"))
        .expect("the re-tasked child replied again");
    assert!(
        failure_at < reply_at,
        "the failure row (row {failure_at}) landed before the second reply (row {reply_at})"
    );
    assert!(
        parent_text.contains("SECOND-COLLECT done None"),
        "the retry collected done with no stale error: {parent_text}"
    );
}

fn custom_row_at(
    entries: &[serde_json::Value],
    custom_type: &str,
    message: Option<&str>,
) -> Option<usize> {
    entries.iter().position(|entry| {
        entry.get("type").and_then(|t| t.as_str()) == Some("custom_message")
            && entry.get("customType").and_then(|t| t.as_str()) == Some(custom_type)
            && message.is_none_or(|expected| {
                entry.pointer("/details/message").and_then(|m| m.as_str()) == Some(expected)
            })
    })
}

fn goal_context_positions(entries: &[serde_json::Value]) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            entry.get("type").and_then(|t| t.as_str()) == Some("custom_message")
                && entry.get("customType").and_then(|t| t.as_str()) == Some("goal_context")
        })
        .map(|(at, _)| at)
        .collect()
}

fn autonomous_continuation_row_at(entries: &[serde_json::Value]) -> Option<usize> {
    entries.iter().position(|entry| {
        if entry.get("type").and_then(|t| t.as_str()) != Some("message")
            || entry.pointer("/message/role").and_then(|r| r.as_str()) != Some("user")
        {
            return false;
        }
        serde_json::to_string(entry)
            .unwrap_or_default()
            .contains("[autonomous-continuation")
    })
}

#[test]
fn print_inline_goal_continuation_waits_for_the_child_reply() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let complete_cell = "done = await goal.complete()\nprint(\"GOAL COMPLETED\")".to_string();
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": "kid = await rlm.spawn(\"run the kid task\", name=\"kid\")\nprint(\"KID\", kid.rlm_child_id)" } },
            ] },
            "WAITING",
            "READ THE REPLY",
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": complete_cell } },
            ] },
            "GOAL DONE AFTER REPLY",
        ],
        "repeatLastResponse": true,
        "children": {
            "kid": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": reply_cell("KID") } },
                ], "delayMs": 3000 },
                "kid done",
            ] },
        },
    });
    let (stdout, stderr, code) = lane.run(
        &[
            "--goal",
            "finish the delegated work",
            "-p",
            "delegate then finish",
        ],
        &script,
        &kernel,
        &[],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(
        stdout.trim_end(),
        "GOAL DONE AFTER REPLY",
        "the terminal answer is the post-reply goal continuation turn"
    );

    let parent_file = lane.parent_session_file();
    let entries = PrintLane::entries(&parent_file);
    let goal_rows = goal_context_positions(&entries);
    assert!(
        goal_rows.len() >= 2,
        "the seeded continuation and the owed delivery landed: {goal_rows:?}"
    );
    let reply_at = custom_row_at(&entries, "agent_message", Some("KID-RESULT"))
        .expect("the child reply row landed in the parent transcript");
    assert!(
        goal_rows[1] > reply_at,
        "the owed goal continuation (row {}) landed after the child reply (row {})",
        goal_rows[1],
        reply_at
    );
}

#[test]
fn print_inline_autonomous_continuation_waits_for_the_child_reply() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let marker_cell = "open(\"gate-marker\", \"w\").write(\"done\")\nprint(\"MARKED\")".to_string();
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": "kid = await rlm.spawn(\"run the kid task\", name=\"kid\")\nprint(\"KID\", kid.rlm_child_id)" } },
            ] },
            "WAITING",
            "READ THE REPLY",
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": marker_cell } },
            ] },
            "AUTONOMOUS CONTINUES",
        ],
        "repeatLastResponse": true,
        "children": {
            "kid": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": reply_cell("KID") } },
                ], "delayMs": 3000 },
                "kid done",
            ] },
        },
    });
    let (stdout, stderr, code) = lane.run(
        &[
            "--autonomous",
            "--autonomous-gate",
            "test -f gate-marker",
            "-p",
            "delegate then keep going",
        ],
        &script,
        &kernel,
        &[],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(
        stdout.trim_end(),
        "AUTONOMOUS CONTINUES",
        "the terminal answer is the post-reply autonomous continuation turn"
    );

    let parent_file = lane.parent_session_file();
    let entries = PrintLane::entries(&parent_file);
    let reply_at = custom_row_at(&entries, "agent_message", Some("KID-RESULT"))
        .expect("the child reply row landed in the parent transcript");
    let continuation_at = autonomous_continuation_row_at(&entries)
        .expect("the autonomous continuation row landed in the parent transcript");
    assert!(
        continuation_at > reply_at,
        "the held autonomous continuation (row {continuation_at}) landed after the child reply (row {reply_at})"
    );
}

#[test]
fn print_inline_budget_steer_from_a_drained_reply_runs_after_it() {
    let warm_lane = lane();
    let kernel = PrintLane::kernel_python();
    let complete_cell = "done = await goal.complete()\nprint(\"GOAL COMPLETED\")".to_string();
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": "kid = await rlm.spawn(\"run the kid task\", name=\"kid\")\nprint(\"KID\", kid.rlm_child_id)" } },
            ] },
            "WAITING",
            "READ THE REPLY",
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": complete_cell } },
            ] },
            "GOAL WRAPPED UP",
        ],
        "repeatLastResponse": true,
        "children": {
            "kid": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": reply_cell("KID") } },
                ], "delayMs": 3000 },
                "kid done",
            ] },
        },
    });

    let (_, _, warm) = warm_lane.run(
        &[
            "--goal",
            "finish the delegated work",
            "--goal-token-budget",
            "4000000000",
            "-p",
            "delegate then finish",
        ],
        &script,
        &kernel,
        &[],
    );
    assert_eq!(warm, 0);
    let warm_file = warm_lane.parent_session_file();
    let warm_entries = PrintLane::entries(&warm_file);
    let usage: Vec<u64> = warm_entries
        .iter()
        .filter(|entry| entry.get("type").and_then(|t| t.as_str()) == Some("message"))
        .filter(|entry| {
            entry.pointer("/message/role").and_then(|r| r.as_str()) == Some("assistant")
        })
        .map(|entry| {
            let usage = entry
                .pointer("/message/usage")
                .expect("the faux row carries usage");
            let input = usage
                .get("input")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let output = usage
                .get("output")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            input + output
        })
        .collect();
    assert!(usage.len() >= 3, "the warm run's assistant rows: {usage:?}");
    let spawn_turn: u64 = usage[0] + usage[1];
    let reply_turn: u64 = usage[2];
    assert!(
        reply_turn > 0,
        "the reply turn's usage is positive: {usage:?}"
    );
    let budget = spawn_turn + reply_turn / 2;

    let lane = lane();
    let (stdout, stderr, code) = lane.run(
        &[
            "--goal",
            "finish the delegated work",
            "--goal-token-budget",
            &budget.to_string(),
            "-p",
            "delegate then finish",
        ],
        &script,
        &kernel,
        &[],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(
        stdout.trim_end(),
        "GOAL WRAPPED UP",
        "the budget steer's wrap-up turn ran after the reply drained"
    );

    let parent_file = lane.parent_session_file();
    let entries = PrintLane::entries(&parent_file);
    let reply_at = custom_row_at(&entries, "agent_message", Some("KID-RESULT"))
        .expect("the child reply row landed in the parent transcript");
    let steer_at = entries
        .iter()
        .position(|entry| {
            entry.get("type").and_then(|t| t.as_str()) == Some("custom_message")
                && entry.get("customType").and_then(|t| t.as_str()) == Some("goal_context")
                && entry
                    .pointer("/content")
                    .and_then(|c| c.as_str())
                    .is_some_and(|text| text.starts_with("[goal: budget-limit]"))
        })
        .expect("the budget steer row landed in the parent transcript");
    assert!(
        steer_at > reply_at,
        "the budget steer (row {steer_at}) landed after the child reply (row {reply_at})"
    );
}

#[test]
fn print_inline_rename_rejects_sibling_collisions_and_preserves_routing() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let parent_cell = r#"
alpha = await rlm.spawn("answer alpha", name="alpha")
beta = await rlm.spawn("check self rename", name="beta")
first = await rlm.collect([beta], timeout_ms=60000)
assert first[0].settled and first[0].answer_text == "beta checked"
try:
    await rlm.rename("alpha", session_id=beta)
except Exception as error:
    assert "unavailable" in str(error), str(error)
else:
    raise AssertionError("parent rename accepted a duplicate sibling name")
rows = await rlm.list_subagents()
assert {row.rlm_child_id: row.session_name for row in rows} == {alpha.rlm_child_id: "alpha", beta.rlm_child_id: "beta"}
results = await rlm.collect(["alpha", "beta"], timeout_ms=60000)
assert [(result.session_name, result.answer_text) for result in results] == [("alpha", "alpha answered"), ("beta", "beta checked")]
assert await rlm.rename("beta", session_id=beta) == "beta"
assert await rlm.rename("gamma", session_id=beta) == "gamma"
renamed = await rlm.collect(["gamma"], timeout_ms=60000)
assert renamed[0].rlm_child_id == beta.rlm_child_id
print("RENAME ROUTING VERIFIED")
"#;
    let child_cell = r#"
try:
    await rlm.rename("alpha")
except Exception as error:
    assert "unavailable" in str(error), str(error)
else:
    raise AssertionError("self rename accepted a duplicate sibling name")
print("SELF RENAME REJECTED")
"#;
    let script = serde_json::json!({
        "responses": [
            { "content": [{ "type": "toolCall", "name": "ipython",
                "arguments": { "code": parent_cell } }] },
            "RENAMES CHECKED",
        ],
        "repeatLastResponse": true,
        "children": {
            "alpha": { "responses": ["alpha answered"] },
            "beta": { "responses": [
                { "content": [{ "type": "toolCall", "name": "ipython",
                    "arguments": { "code": child_cell } }] },
                "beta checked",
            ] },
        },
    });
    let (stdout, stderr, code) = lane.run(&["-p", "check rename routing"], &script, &kernel, &[]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    let entries = PrintLane::entries(&lane.parent_session_file());
    let tool_output: String = entries
        .iter()
        .filter(|entry| {
            entry
                .pointer("/message/role")
                .and_then(|role| role.as_str())
                == Some("toolResult")
        })
        .map(serde_json::Value::to_string)
        .collect();
    assert!(
        tool_output.contains("RENAME ROUTING VERIFIED"),
        "rename checks completed without a tool error: {tool_output}"
    );
}

#[test]
fn print_inline_delete_cancels_an_executing_child_and_removes_it() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let parent_cell = r#"
import asyncio
from pathlib import Path
ready = asyncio.get_running_loop().create_future()
async def accept_ready(reader, writer):
    try:
        assert await reader.readline() == b"ready\n"
        ready.set_result(None)
    finally:
        writer.close()
        await writer.wait_closed()
server = await asyncio.start_server(accept_ready, "127.0.0.1", 0)
try:
    Path("cancel-port").write_text(str(server.sockets[0].getsockname()[1]))
    child = await rlm.spawn("wait until cancelled", name="waiting")
    await asyncio.wait_for(ready, timeout=30)
    deleted = await rlm.delete_subagent(child)
    assert deleted.status == "cancelled", deleted
    assert await rlm.list_subagents() == []
    try:
        await rlm.collect([child], timeout_ms=0)
    except Exception as error:
        assert "No direct RLM child matches" in str(error), str(error)
    else:
        raise AssertionError("deleted child remained collectable")
    Path("cancel-verified").write_text("done")
finally:
    server.close()
    await server.wait_closed()
"#;
    let child_cell = r#"
import asyncio, os
from pathlib import Path
Path("cancel-child-pid").write_text(str(os.getpid()))
reader, writer = await asyncio.open_connection("127.0.0.1", int(Path("cancel-port").read_text()))
writer.write(b"ready\n")
await writer.drain()
writer.close()
await writer.wait_closed()
await asyncio.Event().wait()
Path("cancel-child-finished").write_text("unexpected")
"#;
    let script = serde_json::json!({
        "responses": [
            { "content": [{ "type": "toolCall", "name": "ipython",
                "arguments": { "code": parent_cell } }] },
            "CHILD CANCELLED",
        ],
        "repeatLastResponse": true,
        "children": {
            "waiting": { "responses": [
                { "content": [{ "type": "toolCall", "name": "ipython",
                    "arguments": { "code": child_cell } }] },
                "unexpected completion",
            ] },
        },
    });
    let (stdout, stderr, code) = lane.run(&["-p", "cancel the child"], &script, &kernel, &[]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        lane.home.path().join("cancel-verified").exists(),
        "deletion and routing checks completed; stderr: {stderr}\nstdout: {stdout}"
    );
    assert!(!lane.home.path().join("cancel-child-finished").exists());
    let child_pid = std::fs::read_to_string(lane.home.path().join("cancel-child-pid"))
        .unwrap()
        .parse::<u32>()
        .unwrap();
    assert!(
        !pa_core::platform::pid_exists(child_pid),
        "cancelled child's Python process {child_pid} outlived the print run"
    );
}

fn bash_done_row(entries: &[serde_json::Value]) -> serde_json::Value {
    entries
        .iter()
        .find(|entry| {
            entry.get("type").and_then(|t| t.as_str()) == Some("custom_message")
                && entry.get("customType").and_then(|t| t.as_str()) == Some("async_bash_completion")
        })
        .cloned()
        .unwrap_or_else(|| panic!("the [bash-done] completion row: {entries:?}"))
}

#[test]
fn print_root_wakes_on_a_background_bash_completion() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": "h = bash(\"sleep 2; echo BG_DONE\")\nkid = await rlm.spawn(\"hold the run open\", name=\"holder\")\nprint(\"STARTED\", h.pid, kid.rlm_child_id)" } },
            ] },
            "WAITING",
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": "print(\"WOKEN\", \"BG_DONE\" in h.output())" } },
            ] },
            "COMPLETED WOKEN",
        ],
        "repeatLastResponse": true,
        "children": {
            "holder": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": "import asyncio\nawait asyncio.sleep(4)\nprint(\"HOLDER DONE\")" } },
                ] },
                "holder finished",
            ] },
        },
    });
    let (stdout, stderr, code) = lane.run(
        &["-p", "delegate and run the long command in the background"],
        &script,
        &kernel,
        &[],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(
        stdout.trim_end(),
        "COMPLETED WOKEN",
        "the completion row ran as the second turn, not the pre-completion \"WAITING\" answer"
    );

    let entries = PrintLane::entries(&lane.parent_session_file());
    let row = bash_done_row(&entries);
    assert_eq!(
        row.pointer("/details/exitCode")
            .and_then(serde_json::Value::as_i64),
        Some(0),
        "the row carries the finished exit code: {row}"
    );
    let transcript = serde_json::to_string(&entries).unwrap();
    assert!(
        transcript.contains("WOKEN True"),
        "the wake turn read the completed output: {transcript}"
    );
}
#[test]
fn print_mode_exits_promptly_when_a_lingering_background_bash_outlives_the_answer() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": "h = bash(\"sleep 120\")\nprint(\"BG_PID\", h.pid)" } },
            ] },
            "DONE FAST",
        ],
        "repeatLastResponse": true,
    });
    let (stdout, stderr, code, exit_lag) = lane.run_measuring_exit_lag(
        &["-p", "start the server in the background and finish"],
        &script,
        &kernel,
        "DONE FAST",
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(
        stdout.trim_end(),
        "DONE FAST",
        "the final answer is the model's text, not a background wait"
    );
    let exit_lag =
        exit_lag.unwrap_or_else(|| panic!("the final answer must land before the exit: {stderr}"));
    assert!(
        exit_lag < std::time::Duration::from_secs(5),
        "the run must not wait out the lingering background command after its final answer \
         (took {exit_lag:?}): {stderr}"
    );

    let entries = PrintLane::entries(&lane.parent_session_file());
    let transcript = serde_json::to_string(&entries).unwrap();
    let marker = transcript
        .find("BG_PID ")
        .and_then(|at| transcript[at + "BG_PID ".len()..].parse::<u32>().ok())
        .or_else(|| {
            let tail = &transcript[transcript.find("BG_PID ")? + "BG_PID ".len()..];
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        });
    let pid =
        marker.unwrap_or_else(|| panic!("the started pid is in the transcript: {transcript}"));
    #[cfg(not(unix))]
    let _ = pid;

    // The exit teardown killed the lingering process group: poll for the
    // pid to leave the live set (a zombie counts as gone — its group was
    // reaped, only the reparented corpse awaits the init sweep). Linux
    #[cfg(unix)]
    {
        let gone = |pid: u32| match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state.starts_with('Z')),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if Path::new("/proc").exists() {
                    true
                } else {
                    matches!(
                        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None),
                        Err(nix::errno::Errno::ESRCH)
                    )
                }
            }
            Err(_) => false,
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !gone(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "the lingering background command must be reaped at exit: pid {pid} still live"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

#[test]
fn print_inline_child_wakes_on_a_background_bash_completion() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let script = serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": "kid = await rlm.spawn(\"run the background task\", name=\"bgkid\")\nprint(\"KID\", kid.rlm_child_id)" } },
            ] },
            "WAITING",
            "COMBINED KID-BG-RESULT",
        ],
        "repeatLastResponse": true,
        "children": {
            "bgkid": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": "h = bash(\"sleep 2; echo KID_BG\")\nimport asyncio\nawait asyncio.sleep(4)\nprint(\"KID STARTED\")" } },
                ] },
                "kid waiting",
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": "await agent_message.send(\"KID-BG-RESULT\", receiver_role=\"parent\")\nprint(\"KID WOKEN\", \"KID_BG\" in h.output())" } },
                ] },
                "kid finished",
            ] },
        },
    });
    let (stdout, stderr, code) = lane.run(
        &["-p", "delegate the background work"],
        &script,
        &kernel,
        &[],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(
        stdout.trim_end(),
        "COMBINED KID-BG-RESULT",
        "the child's completion woke its driver and the reply drained before the exit"
    );

    let parent_file = lane.parent_session_file();
    let parent_text = serde_json::to_string(&PrintLane::entries(&parent_file)).unwrap();
    assert!(
        parent_text.contains("KID-BG-RESULT"),
        "the woken child's reply reached the parent: {parent_text}"
    );
    let parent_id = Path::new(&parent_file)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .expect("the parent session id")
        .to_string();
    let artifacts = lane.agent_dir.join("session-artifacts").join(&parent_id);
    let child_dirs: Vec<PathBuf> = std::fs::read_dir(&artifacts)
        .expect("the child's session dir exists")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("sub-"))
        })
        .collect();
    assert_eq!(child_dirs.len(), 1, "one child session dir: {child_dirs:?}");
    let kid_file: Vec<PathBuf> = std::fs::read_dir(&child_dirs[0])
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    let row = bash_done_row(&PrintLane::entries(&kid_file[0]));
    assert_eq!(
        row.pointer("/details/exitCode")
            .and_then(serde_json::Value::as_i64),
        Some(0),
        "the child's row carries the finished exit code: {row}"
    );
}

fn board_parent_script() -> serde_json::Value {
    serde_json::json!({
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": concat!(
                    "import json\n",
                    "claim = await rlm.board.claim(\"lane\", ttl_s=60, note=\"parent owns it\")\n",
                    "vote = await rlm.board.vote(\"ship\", \"green\")\n",
                    "kid = await rlm.spawn(\"use the board\", name=\"kid\")\n",
                    "open(\"board-parent.json\", \"w\").write(json.dumps({\"claim\": claim, \"vote\": vote}))\n",
                    "print(\"CLAIMED\", claim[\"acquired\"])"
                  ) } },
            ] },
            "WAITING",
            { "content": [
                { "type": "toolCall", "name": "ipython",
                  "arguments": { "code": concat!(
                    "import json\n",
                    "read = await rlm.board.read(topic=\"ops\")\n",
                    "tally = await rlm.board.tally(\"ship\", quorum=2)\n",
                    "release = await rlm.board.release(\"lane\")\n",
                    "open(\"board-parent-read.json\", \"w\").write(json.dumps({\"read\": read, \"tally\": tally, \"release\": release}))\n",
                    "print(\"BOARD READ\", len(read[\"posts\"]), tally[\"total_voters\"])"
                  ) } },
            ] },
            "COMBINED BOARD DONE",
        ],
        "repeatLastResponse": true,
        "children": {
            "kid": { "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": concat!(
                        "import json\n",
                        "posted = await rlm.board.post(\"ops\", \"child checked in\", key=\"status\")\n",
                        "steal = await rlm.board.claim(\"lane\", ttl_s=60)\n",
                        "vote = await rlm.board.vote(\"ship\", \"green\")\n",
                        "open(\"board-child.json\", \"w\").write(json.dumps({\"posted\": posted, \"steal\": steal, \"vote\": vote}))\n",
                        "print(\"CHILD POSTED\")"
                      ) } },
                ] },
                "kid finished",
            ] },
        },
    })
}

#[test]
fn print_inline_subagents_share_the_swarm_board() {
    let lane = lane();
    let kernel = PrintLane::kernel_python();
    let (stdout, stderr, code) = lane.run(
        &["-p", "coordinate on the board"],
        &board_parent_script(),
        &kernel,
        &[],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(stdout.trim_end(), "COMBINED BOARD DONE");

    let parent_file = lane.parent_session_file();
    let parent_id = Path::new(&parent_file)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .expect("the parent session id")
        .to_string();

    let home = lane.home.path();
    let child: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(home.join("board-child.json")).expect("child receipt"),
    )
    .expect("child receipt json");
    assert_eq!(
        child["steal"]["acquired"], false,
        "the child could not steal the parent's claim: {child}"
    );
    let parent: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(home.join("board-parent.json")).expect("parent receipt"),
    )
    .expect("parent receipt json");
    assert_eq!(parent["claim"]["acquired"], true);

    let read: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(home.join("board-parent-read.json")).expect("parent read receipt"),
    )
    .expect("parent read receipt json");
    let posts = read["read"]["posts"].as_array().expect("posts");
    assert!(
        posts
            .iter()
            .any(|post| post["message"] == "child checked in"),
        "the parent sees the child's post: {read}"
    );
    assert_eq!(read["tally"]["counts"], serde_json::json!({ "green": 2 }));
    assert_eq!(read["tally"]["quorum_met"], true);
    assert_eq!(read["release"]["released"], true);

    let board_path = lane
        .agent_dir
        .join("session-artifacts")
        .join(&parent_id)
        .join("swarm-board.json");
    let board: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&board_path)
            .unwrap_or_else(|_| panic!("board file at {}", board_path.display())),
    )
    .expect("board json");
    assert_eq!(board["votes"]["ship"].as_object().unwrap().len(), 2);
    assert_eq!(board["claims"].as_object().unwrap().len(), 0, "released");
}
