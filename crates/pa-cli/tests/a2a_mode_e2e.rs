//! End-to-end `--mode a2a`: the real binary serves the A2A JSON-RPC
//! binding over a sandboxed supervisor hosting scripted faux workers.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct A2a {
    child: Child,
    home: Option<tempfile::TempDir>,
    socket: std::path::PathBuf,
    addr: String,
    token: String,
    token_file: Option<std::path::PathBuf>,
    shutdown_daemon: bool,
}

impl A2a {
    /// Start the mode on port 0 with a scripted worker (and scripted RLM
    /// children); readiness is the listening line.
    fn start(script: &Value, child_script: Option<&Value>, env: &[(&str, &str)]) -> Self {
        Self::start_full(script, child_script, env, &[])
    }

    fn start_with_args(script: &Value, args: &[&str]) -> Self {
        Self::start_full(script, None, &[], args)
    }

    fn start_full(
        script: &Value,
        child_script: Option<&Value>,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Self {
        let home = tempfile::TempDir::new().unwrap();
        Self::spawn_in_home(home, script, child_script, env, args)
    }

    fn spawn_in_home(
        home: tempfile::TempDir,
        script: &Value,
        child_script: Option<&Value>,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Self {
        Self::spawn_at_path(Some(home), None, script, child_script, env, args, true)
    }

    /// Spawn a second concurrent A2A server sharing this server's `HOME`,
    /// daemon socket, and `a2a-contexts.json` without shutting the daemon down
    /// when the peer drops.
    fn spawn_peer(&self, script: &Value, env: &[(&str, &str)], args: &[&str]) -> Self {
        Self::spawn_at_path(
            None,
            Some(self.home_path().to_path_buf()),
            script,
            None,
            env,
            args,
            false,
        )
    }

    fn spawn_at_path(
        owned_home: Option<tempfile::TempDir>,
        shared_home: Option<std::path::PathBuf>,
        script: &Value,
        child_script: Option<&Value>,
        env: &[(&str, &str)],
        args: &[&str],
        shutdown_daemon: bool,
    ) -> Self {
        let home_dir = owned_home
            .as_ref()
            .map(|dir| dir.path().to_path_buf())
            .or(shared_home)
            .expect("home path");
        let agent_dir = home_dir.join(".prime/agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let socket = home_dir.join("daemon.sock");
        std::fs::write(home_dir.join("script.json"), script.to_string()).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_prime-agent"));
        command
            .args(["--mode", "a2a", "--a2a-port", "0", "--daemon-socket"])
            .arg(&socket)
            .args(args)
            .env("HOME", &home_dir)
            .env("PRIME_AGENT_CODING_AGENT_DIR", &agent_dir)
            .env_remove("PRIME_AGENT_SESSION_DIR")
            .env_remove("PRIME_AGENT_A2A_TOKEN")
            .env("PRIME_AGENT_FAUX_SCRIPT", home_dir.join("script.json"))
            .envs(env.iter().copied())
            .current_dir(&home_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(child_script) = child_script {
            let path = home_dir.join("child-script.json");
            std::fs::write(&path, child_script.to_string()).unwrap();
            command.env("PRIME_AGENT_FAUX_CHILD_SCRIPT", path);
        }
        let kernel_python = std::env::var_os("PA_E2E_KERNEL_PYTHON").unwrap_or_else(|| {
            format!(
                "{}/.prime/agent/kernel-venv/bin/python",
                std::env::var("HOME").unwrap_or_default()
            )
            .into()
        });
        if std::path::Path::new(&kernel_python).exists() {
            command.env("PRIME_AGENT_KERNEL_PYTHON", kernel_python);
        }
        let mut child = command.spawn().expect("the binary starts");
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let (mut addr, mut token_file, mut lines) = (None, None, Vec::new());
        while addr.is_none() {
            let mut line = String::new();
            assert!(
                stderr.read_line(&mut line).unwrap_or(0) > 0,
                "the mode exited: {lines:?}"
            );
            if let Some(rest) = line.strip_prefix("a2a: listening on http://") {
                addr = Some(rest.trim().to_string());
            }
            if let Some(rest) = line.strip_prefix("a2a: minted a bearer token for this run in ") {
                token_file = rest.split(" (send").next().map(std::path::PathBuf::from);
            }
            lines.push(line);
        }
        std::thread::spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));
        // An `--a2a-clients` run has no single token: its test picks one.
        let token = env
            .iter()
            .find(|(name, _)| *name == "PRIME_AGENT_A2A_TOKEN")
            .map(|(_, token)| (*token).to_string())
            .or_else(|| {
                token_file
                    .as_ref()
                    .map(|path| std::fs::read_to_string(path).unwrap())
            })
            .unwrap_or_default()
            .trim()
            .to_string();
        A2a {
            child,
            home: owned_home,
            socket,
            addr: addr.unwrap(),
            token,
            token_file,
            shutdown_daemon,
        }
    }

    fn home_path(&self) -> &std::path::Path {
        self.home.as_ref().expect("home dir").path()
    }

    /// Stop only the A2A server process (leaving the daemon, sessions, and
    /// `<agent_dir>/a2a-contexts.json` intact) and start a fresh server in the
    /// same home directory.
    fn restart(mut self, script: &Value, env: &[(&str, &str)], args: &[&str]) -> Self {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.shutdown_daemon = false;
        let home = self.home.take().expect("home dir");
        drop(self);
        Self::spawn_in_home(home, script, None, env, args)
    }

    /// One HTTP/1.0 exchange (the server closes after the reply, so an SSE
    /// body reads to its end): status, lowercase headers, body.
    fn http(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, Vec<(String, String)>, String) {
        let mut stream = TcpStream::connect(&self.addr).unwrap();
        let mut lines = vec![
            format!("{method} {path} HTTP/1.0"),
            format!("Content-Length: {}", body.len()),
        ];
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("host"))
        {
            lines.push(format!("Host: {}", self.addr));
        }
        lines.extend(
            headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}")),
        );
        let head = lines.join("\r\n") + "\r\n";
        stream
            .write_all(format!("{head}\r\n{body}").as_bytes())
            .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .unwrap()
            .parse()
            .unwrap();
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        (status, headers, body.to_string())
    }

    fn post(&self, method: &str, params: &Value) -> (u16, String) {
        self.post_as(&self.token, method, params)
    }

    fn post_as(&self, token: &str, method: &str, params: &Value) -> (u16, String) {
        let auth = format!("Bearer {token}");
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let (status, _, body) = self.http(
            "POST",
            "/",
            &[
                ("Authorization", &auth),
                ("A2A-Version", "1.0"),
                ("Content-Type", "application/json"),
            ],
            &body.to_string(),
        );
        (status, body)
    }

    fn rpc(&self, method: &str, params: &Value) -> Value {
        self.rpc_as(&self.token, method, params)
    }

    fn rpc_as(&self, token: &str, method: &str, params: &Value) -> Value {
        let (status, body) = self.post_as(token, method, params);
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    fn post_with_extensions(
        &self,
        method: &str,
        params: &Value,
        extensions: Option<&str>,
    ) -> (u16, std::collections::HashMap<String, String>, String) {
        let auth = format!("Bearer {}", self.token);
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut headers = vec![
            ("Authorization", auth.as_str()),
            ("A2A-Version", "1.0"),
            ("Content-Type", "application/json"),
        ];
        if let Some(ext) = extensions {
            headers.push(("A2A-Extensions", ext));
        }
        let (status, resp_headers, resp_body) = self.http("POST", "/", &headers, &body.to_string());
        (status, resp_headers.into_iter().collect(), resp_body)
    }

    /// A streaming method: every SSE frame's JSON-RPC result.
    fn sse(&self, method: &str, params: &Value) -> Vec<Value> {
        let (_, body) = self.post(method, params);
        body.split("\n\n")
            .filter_map(|frame| frame.strip_prefix("data: "))
            .map(|frame| serde_json::from_str::<Value>(frame).unwrap()["result"].clone())
            .collect()
    }

    fn sse_with_extensions(
        &self,
        method: &str,
        params: &Value,
        extensions: Option<&str>,
    ) -> (std::collections::HashMap<String, String>, Vec<Value>) {
        let (status, headers, body) = self.post_with_extensions(method, params, extensions);
        assert_eq!(status, 200, "{body}");
        let frames = body
            .split("\n\n")
            .filter_map(|frame| frame.strip_prefix("data: "))
            .map(|frame| serde_json::from_str::<Value>(frame).unwrap()["result"].clone())
            .collect();
        (headers, frames)
    }

    fn send(&self, text: &str, context: Option<&str>, configuration: &Value) -> Value {
        self.rpc("SendMessage", &send_params(text, context, configuration))
    }

    /// Follow the task's `SubscribeToTask` stream until a frame satisfies
    /// `until` (the observable readiness); a task that already finished
    /// answers an error instead of a stream. Returns the task's snapshot.
    fn wait_task(&self, id: &str, until: impl Fn(&Value) -> bool) -> Value {
        let mut stream = TcpStream::connect(&self.addr).unwrap();
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "SubscribeToTask", "params": { "id": id } })
            .to_string();
        write!(
            stream,
            "POST / HTTP/1.0\r\nHost: {}\r\nAuthorization: Bearer {}\r\nA2A-Version: 1.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.addr,
            self.token,
            body.len()
        )
        .unwrap();
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if let Some(frame) = line.strip_prefix("data: ") {
                if until(&serde_json::from_str::<Value>(frame).unwrap()["result"]) {
                    break;
                }
            }
        }
        self.rpc("GetTask", &json!({ "id": id }))["result"].clone()
    }

    fn daemon(&self, command: &Value) -> Value {
        let mut stream = pa_types::platform::transport::connect_blocking(&self.socket).unwrap();
        let frame = json!({
            "type": "command",
            "id": "probe",
            "protocol": { "name": "prime-agent.daemon", "version": pa_types::daemon::DAEMON_PROTOCOL_VERSION },
            "command": command,
        });
        writeln!(stream, "{frame}").unwrap();
        BufReader::new(stream)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
            .find(|value| value["type"] == "response")
            .expect("the daemon answers")
    }

    /// The daemon sessions the A2A contexts host (not their child agents).
    fn sessions(&self) -> Vec<Value> {
        self.daemon(&json!({ "type": "list", "all": true }))["data"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["runtimeKind"] != "subagent")
            .cloned()
            .collect()
    }
}

impl Drop for A2a {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if self.shutdown_daemon {
            let _ = self.daemon(&json!({ "type": "shutdown" }));
        }
    }
}

fn send_params(text: &str, context: Option<&str>, configuration: &Value) -> Value {
    let mut message =
        json!({ "messageId": "m-1", "role": "ROLE_USER", "parts": [{ "text": text }] });
    if let Some(context) = context {
        message["contextId"] = json!(context);
    }
    json!({ "message": message, "configuration": configuration })
}

fn frame_state(frame: &Value) -> &str {
    frame["task"]["status"]["state"]
        .as_str()
        .or_else(|| frame["statusUpdate"]["status"]["state"].as_str())
        .unwrap_or_default()
}

fn state(task: &Value) -> &str {
    task["status"]["state"].as_str().unwrap_or_default()
}

fn artifact_text(task: &Value) -> &str {
    task["artifacts"][0]["parts"][0]["text"]
        .as_str()
        .unwrap_or_default()
}

#[test]
fn send_stream_get_and_list() {
    let server = A2a::start(
        &json!({ "engine": "faux", "tokensPerSecond": 40, "responses": [
            "first reply",
            "the second reply streams in several chunks over a little while",
        ] }),
        None,
        &[],
    );
    let (status, headers, card) = server.http("GET", "/.well-known/agent-card.json", &[], "");
    assert_eq!(status, 200, "the card is public");
    let card: Value = serde_json::from_str(&card).unwrap();
    assert_eq!(
        card["supportedInterfaces"][0]["url"],
        format!("http://{}/", server.addr)
    );
    let etag = &headers.iter().find(|(name, _)| name == "etag").unwrap().1;
    assert_eq!(
        server
            .http(
                "GET",
                "/.well-known/agent-card.json",
                &[("If-None-Match", etag)],
                ""
            )
            .0,
        304
    );

    let blocking = server.send("hello", None, &json!({}))["result"]["task"].clone();
    assert_eq!(state(&blocking), "TASK_STATE_COMPLETED", "{blocking}");
    assert_eq!(artifact_text(&blocking), "first reply");
    assert_eq!(blocking["history"][1]["parts"][0]["text"], "first reply");
    let context = blocking["contextId"].as_str().unwrap();

    // The second task continues the same conversation, streamed.
    let frames = server.sse(
        "SendStreamingMessage",
        &send_params("again", Some(context), &json!({})),
    );
    assert_eq!(
        state(&frames[0]["task"]),
        "TASK_STATE_SUBMITTED",
        "{frames:?}"
    );
    let chunks: Vec<&Value> = frames
        .iter()
        .filter_map(|frame| frame.get("artifactUpdate"))
        .collect();
    assert!(chunks.len() > 2, "the reply streams in chunks: {frames:?}");
    assert_eq!(
        chunks.last().unwrap()["artifact"]["parts"][0]["text"],
        "the second reply streams in several chunks over a little while"
    );
    let terminal = frames.last().unwrap();
    assert_eq!(
        terminal["statusUpdate"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    let streamed_id = terminal["statusUpdate"]["taskId"].as_str().unwrap();

    let got = server.rpc("GetTask", &json!({ "id": streamed_id }))["result"].clone();
    assert!(artifact_text(&got).starts_with("the second reply"));
    let listed = server.rpc(
        "ListTasks",
        &json!({ "contextId": context, "includeArtifacts": true }),
    )["result"]
        .clone();
    assert_eq!(listed["totalSize"], 2);
    assert_eq!(listed["tasks"][0]["id"], streamed_id, "newest first");
    assert!(listed["tasks"][0]["artifacts"].is_array());
    assert_eq!(
        server.rpc("GetTask", &json!({ "id": "nope" }))["error"]["code"],
        -32001
    );

    // A taskId message takes its context from the task; a task takes one
    // message; a client message has the user role.
    let on_task = |task_context: Option<&str>| {
        let mut message = json!({ "messageId": "m", "role": "ROLE_USER", "taskId": streamed_id, "parts": [{ "text": "x" }] });
        if let Some(task_context) = task_context {
            message["contextId"] = json!(task_context);
        }
        server.rpc("SendMessage", &json!({ "message": message }))
    };
    let continued = on_task(None);
    assert_eq!(continued["error"]["code"], -32004);
    assert_eq!(
        continued["error"]["data"][0]["metadata"]["contextId"],
        context
    );
    assert_eq!(on_task(Some("another-context"))["error"]["code"], -32602);
    let as_agent = server.rpc(
        "SendMessage",
        &json!({ "message": { "messageId": "m", "role": "ROLE_AGENT", "parts": [{ "text": "x" }] } }),
    );
    assert_eq!(as_agent["error"]["code"], -32602);
}

#[test]
fn the_gates_refuse_bad_credentials_origins_hosts_and_versions() {
    let server = A2a::start(
        &json!({ "engine": "faux", "responses": ["ok"] }),
        None,
        &[("PRIME_AGENT_A2A_TOKEN", "secret-token")],
    );
    let body =
        json!({ "jsonrpc": "2.0", "id": 1, "method": "ListTasks", "params": {} }).to_string();
    let json_headers = [("A2A-Version", "1.0"), ("Content-Type", "application/json")];
    let (status, headers, _) = server.http("POST", "/", &json_headers, &body);
    assert_eq!(status, 401);
    assert!(headers
        .iter()
        .any(|(name, value)| name == "www-authenticate" && value == "Bearer"));
    let with = |auth: &str, extra: &[(&str, &str)]| {
        let mut headers = vec![("Authorization", auth)];
        headers.extend_from_slice(&json_headers);
        headers.extend_from_slice(extra);
        server.http("POST", "/", &headers, &body)
    };
    assert_eq!(with("Bearer wrong", &[]).0, 401);
    assert_eq!(with("bearer secret-token", &[]).0, 200);
    assert_eq!(
        with("Bearer secret-token", &[("Origin", "https://evil.example")]).0,
        403
    );
    assert_eq!(
        with("Bearer secret-token", &[("Host", "evil.example:7800")]).0,
        403
    );
    let (_, _, no_version) = server.http(
        "POST",
        "/",
        &[
            ("Authorization", "Bearer secret-token"),
            ("Content-Type", "application/json"),
        ],
        &body,
    );
    assert!(no_version.contains("-32009"), "{no_version}");
    let (_, _, query_version) = server.http(
        "POST",
        "/?A2A-Version=1.0",
        &[
            ("Authorization", "Bearer secret-token"),
            ("Content-Type", "application/json"),
        ],
        &body,
    );
    assert!(query_version.contains("\"result\""), "{query_version}");
    let (_, _, form) = server.http(
        "POST",
        "/",
        &[
            ("Authorization", "Bearer secret-token"),
            ("A2A-Version", "1.0"),
            ("Content-Type", "text/plain"),
        ],
        &body,
    );
    assert!(form.contains("-32005"), "{form}");
}

#[test]
fn a_minted_token_is_owner_only_and_leaves_with_the_server() {
    let server = A2a::start(&json!({ "engine": "faux", "responses": ["ok"] }), None, &[]);
    let path = server
        .token_file
        .clone()
        .expect("no configured token mints one");
    assert!(path.exists());
    assert!(server.rpc("ListTasks", &json!({})).get("result").is_some());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut server = server;
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(server.child.id()).unwrap()),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        assert!(server.child.wait().unwrap().success());
        assert!(!path.exists(), "the token file leaves at exit");
    }
}

#[test]
fn subscribe_reconnects_to_a_running_task() {
    let server = A2a::start(
        &json!({ "engine": "faux", "tokensPerSecond": 8, "responses": ["a reply slow enough to subscribe to while it streams"] }),
        None,
        &[],
    );
    let task =
        server.send("go", None, &json!({ "returnImmediately": true }))["result"]["task"].clone();
    let id = task["id"].as_str().unwrap();
    server.wait_task(id, |frame| frame_state(frame) == "TASK_STATE_WORKING");
    let frames = server.sse("SubscribeToTask", &json!({ "id": id }));
    assert_eq!(frames[0]["task"]["id"], id);
    assert_eq!(state(&frames[0]["task"]), "TASK_STATE_WORKING");
    assert_eq!(
        frames.last().unwrap()["statusUpdate"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    let done = server.rpc("SubscribeToTask", &json!({ "id": id }));
    assert_eq!(
        done["error"]["code"], -32004,
        "a terminal task has no stream"
    );
}

#[test]
fn contexts_run_in_parallel_and_tasks_in_one_context_in_order() {
    let server = A2a::start(
        &json!({ "engine": "faux", "tokensPerSecond": 10, "responses": ["the slow reply of one context", "next"] }),
        None,
        &[],
    );
    let config = json!({ "returnImmediately": true });
    let first = server.send("one", Some("ctx-a"), &config)["result"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    server.wait_task(&first, |frame| frame_state(frame) == "TASK_STATE_WORKING");
    // A second task on the same context, streamed: its frames show when it
    // started working.
    let (queued_frames, other) = std::thread::scope(|scope| {
        let queued = scope.spawn(|| {
            server.sse(
                "SendStreamingMessage",
                &send_params("two", Some("ctx-a"), &json!({})),
            )
        });
        let other = server.send("three", Some("ctx-b"), &config)["result"]["task"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        (queued.join().unwrap(), other)
    });
    let a = server.wait_task(&first, |frame| frame_state(frame) == "TASK_STATE_COMPLETED");
    let b = server.wait_task(&other, |frame| frame_state(frame) == "TASK_STATE_COMPLETED");
    assert_eq!(
        artifact_text(&a),
        artifact_text(&b),
        "each context has its own session"
    );
    assert_eq!(state(&queued_frames[0]["task"]), "TASK_STATE_SUBMITTED");
    let working_at = queued_frames
        .iter()
        .find(|frame| frame["statusUpdate"]["status"]["state"] == "TASK_STATE_WORKING")
        .and_then(|frame| frame["statusUpdate"]["status"]["timestamp"].as_str())
        .expect("the queued task worked");
    let first_done_at = a["status"]["timestamp"].as_str().unwrap();
    assert!(
        working_at >= first_done_at,
        "the queued task started ({working_at}) only after the first settled ({first_done_at})"
    );
    let last = queued_frames.last().unwrap();
    assert_eq!(
        last["statusUpdate"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    let queued_id = last["statusUpdate"]["taskId"].as_str().unwrap();
    let second = server.rpc("GetTask", &json!({ "id": queued_id }))["result"].clone();
    assert_eq!(artifact_text(&second), "next");
    assert_eq!(server.sessions().len(), 2, "one daemon session per context");
}

#[test]
fn cancel_stops_the_turn_and_the_child_agents() {
    // The parent spawns a child agent that holds its turn, so the task
    // waits for the child; a cancel must stop it.
    let spawn =
        "handle = await rlm.spawn(\"run the child task\", name=\"kid\")\nprint(\"SPAWNED\")";
    let server = A2a::start(
        &json!({ "engine": "faux", "responses": [
            { "content": [
                { "type": "text", "text": "Delegating." },
                { "type": "toolCall", "name": "ipython", "arguments": { "code": spawn } },
            ] },
            "waiting for the child",
            { "text": "a turn that holds", "delayMs": 120_000 },
        ], "repeatLastResponse": true }),
        Some(
            &json!({ "engine": "faux", "responses": [{ "text": "child done", "delayMs": 120_000 }] }),
        ),
        &[],
    );
    let task = server.send("delegate", None, &json!({ "returnImmediately": true }))["result"]
        ["task"]
        .clone();
    let id = task["id"].as_str().unwrap();
    // The parent's answer streams after its spawn call returned: the child
    // exists and the task now waits for it.
    let streamed = std::cell::RefCell::new(String::new());
    server.wait_task(id, |frame| {
        let mut streamed = streamed.borrow_mut();
        streamed.push_str(
            frame["artifactUpdate"]["artifact"]["parts"][0]["text"]
                .as_str()
                .unwrap_or_default(),
        );
        streamed.contains("waiting for the child")
    });
    let session = server.sessions()[0]["activeSessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let children = |server: &A2a| {
        server.daemon(&json!({ "type": "get_rlm_children", "activeSessionId": session }))["data"]
            ["children"]
            .clone()
    };
    assert_eq!(
        children(&server).as_array().map(Vec::len),
        Some(1),
        "the child agent exists"
    );
    let canceled = server.rpc("CancelTask", &json!({ "id": id }))["result"].clone();
    assert_eq!(state(&canceled), "TASK_STATE_CANCELED", "{canceled}");
    let stopped = children(&server);
    assert!(
        stopped
            .as_array()
            .unwrap()
            .iter()
            .all(|child| child["status"] != "running" && child["status"] != "queued"),
        "the cancel stopped the child agents: {stopped}"
    );
    assert_eq!(
        server.rpc("CancelTask", &json!({ "id": id }))["error"]["code"],
        -32002
    );

    // A turn canceled mid-flight stops too, and the context serves on.
    let context = canceled["contextId"].as_str().unwrap();
    let held = server.send(
        "again",
        Some(context),
        &json!({ "returnImmediately": true }),
    )["result"]["task"]
        .clone();
    let held_id = held["id"].as_str().unwrap();
    server.wait_task(held_id, |frame| frame_state(frame) == "TASK_STATE_WORKING");
    let started = Instant::now();
    // Two cancels at once: both answer the canceled task.
    let canceled = std::thread::scope(|scope| {
        let other = scope.spawn(|| server.rpc("CancelTask", &json!({ "id": held_id })));
        let canceled = server.rpc("CancelTask", &json!({ "id": held_id }));
        let other = other.join().unwrap();
        assert_eq!(state(&other["result"]), "TASK_STATE_CANCELED", "{other}");
        canceled["result"].clone()
    });
    assert_eq!(state(&canceled), "TASK_STATE_CANCELED", "{canceled}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the stop did not wait out the held turn"
    );
    let row = server
        .sessions()
        .into_iter()
        .find(|row| row["activeSessionId"] == session.as_str());
    assert_ne!(
        row.map(|row| row["isStreaming"].clone()),
        Some(json!(true)),
        "the turn stopped"
    );
}

#[test]
fn another_clients_turn_stays_out_of_the_reply() {
    let server = A2a::start(
        &json!({ "engine": "faux", "responses": [
            "ready",
            { "text": "FOREIGN reply", "delayMs": 2000 },
            "the task's own reply",
        ] }),
        None,
        &[],
    );
    let warm = server.send("warm up", None, &json!({}))["result"]["task"].clone();
    let context = warm["contextId"].as_str().unwrap();
    let session = server.sessions()[0]["activeSessionId"]
        .as_str()
        .unwrap()
        .to_string();
    // Another daemon client's turn is running when the task arrives: the
    // task's prompt waits behind it instead of joining it.
    let queued = server
        .daemon(&json!({ "type": "prompt", "activeSessionId": session, "message": "foreign" }));
    assert_eq!(queued["success"], true, "{queued}");
    let task = server.send("go", Some(context), &json!({}))["result"]["task"].clone();
    assert_eq!(state(&task), "TASK_STATE_COMPLETED", "{task}");
    assert_eq!(artifact_text(&task), "the task's own reply", "{task}");
}

#[test]
fn a_failed_goal_continuation_fails_the_task() {
    let server = A2a::start(
        &json!({ "engine": "faux", "responses": [
            "working on it",
            { "text": "", "stopReason": "error", "errorMessage": "the provider failed" },
        ] }),
        None,
        &[],
    );
    let task = server.send("/goal finish the work", None, &json!({}))["result"]["task"].clone();
    assert_eq!(state(&task), "TASK_STATE_FAILED", "{task}");
}

#[test]
fn cancel_retires_the_goal_loop() {
    let server = A2a::start(
        &json!({ "engine": "faux", "tokensPerSecond": 20, "responses": [
            "the goal's first step streams slowly enough to cancel it in the middle of the run",
            "a plain answer",
        ] }),
        None,
        &[],
    );
    let task = server.send(
        "/goal do many steps",
        None,
        &json!({ "returnImmediately": true }),
    )["result"]["task"]
        .clone();
    let id = task["id"].as_str().unwrap();
    server.wait_task(id, |frame| frame.get("artifactUpdate").is_some());
    let canceled = server.rpc("CancelTask", &json!({ "id": id }))["result"].clone();
    assert_eq!(state(&canceled), "TASK_STATE_CANCELED", "{canceled}");
    // A goal that resumed would mint another turn after this one and fail it
    // (the script has no answer left).
    let next =
        server.send("hello", canceled["contextId"].as_str(), &json!({}))["result"]["task"].clone();
    assert_eq!(state(&next), "TASK_STATE_COMPLETED", "{next}");
    assert_eq!(artifact_text(&next), "a plain answer");
}

#[test]
fn the_context_cap_refuses_new_conversations_and_the_public_url_serves() {
    let server = A2a::start_with_args(
        &json!({ "engine": "faux", "responses": ["one", "two"] }),
        &[
            "--a2a-max-contexts",
            "1",
            "--a2a-public-url",
            "https://agent.example.com/a2a",
        ],
    );
    let first = server.send("hi", Some("ctx-1"), &json!({}))["result"]["task"].clone();
    assert_eq!(state(&first), "TASK_STATE_COMPLETED", "{first}");
    let refused = server.send("hi", Some("ctx-2"), &json!({}));
    assert_eq!(
        refused["error"]["data"][0]["reason"], "CONTEXT_LIMIT_REACHED",
        "{refused}"
    );
    let again = server.send("again", Some("ctx-1"), &json!({}))["result"]["task"].clone();
    assert_eq!(state(&again), "TASK_STATE_COMPLETED", "{again}");
    // Behind the TLS front: its Host passes the loopback gate and the card
    // advertises its URL.
    let (status, _, card) = server.http(
        "GET",
        "/.well-known/agent-card.json",
        &[("Host", "agent.example.com")],
        "",
    );
    assert_eq!(status, 200);
    let card: Value = serde_json::from_str(&card).unwrap();
    assert_eq!(
        card["supportedInterfaces"][0]["url"],
        "https://agent.example.com/a2a"
    );
}

#[test]
fn a_child_agents_notice_turn_belongs_to_the_task() {
    let spawn =
        "handle = await rlm.spawn(\"run the child task\", name=\"kid\")\nprint(\"SPAWNED\")";
    let server = A2a::start(
        &json!({ "engine": "faux", "responses": [
            { "content": [
                { "type": "text", "text": "Delegating." },
                { "type": "toolCall", "name": "ipython", "arguments": { "code": spawn } },
            ] },
            "waiting for the child",
            "the child's result is in",
        ] }),
        Some(&json!({ "engine": "faux", "responses": ["child done"] })),
        &[],
    );
    let task = server.send("delegate", None, &json!({}))["result"]["task"].clone();
    assert_eq!(state(&task), "TASK_STATE_COMPLETED", "{task}");
    assert!(
        artifact_text(&task).ends_with("the child's result is in"),
        "{task}"
    );
}

#[test]
fn a_client_sees_only_its_own_tasks_and_contexts() {
    let dir = tempfile::TempDir::new().unwrap();
    let clients = dir.path().join("clients.json");
    std::fs::write(
        &clients,
        json!({ "alice": "alice-token", "bob": "bob-token" }).to_string(),
    )
    .unwrap();
    let mut server = A2a::start_with_args(
        &json!({ "engine": "faux", "tokensPerSecond": 8, "responses": ["a reply slow enough to probe while it streams"] }),
        &["--a2a-clients", clients.to_str().unwrap()],
    );
    server.token = "alice-token".to_string();
    let task = server.send("go", Some("ctx"), &json!({ "returnImmediately": true }))["result"]
        ["task"]
        .clone();
    let id = task["id"].as_str().unwrap();
    server.wait_task(id, |frame| frame_state(frame) == "TASK_STATE_WORKING");

    // Alice's running task answers Bob exactly like an unknown task.
    let bob = |method: &str, params: &Value| server.rpc_as("bob-token", method, params);
    let unknown = bob("GetTask", &json!({ "id": "unknown" }))["error"].clone();
    let same_as_unknown = |answer: &Value| {
        (&answer["error"]["code"], &answer["error"]["message"])
            == (&unknown["code"], &unknown["message"])
    };
    for method in ["GetTask", "SubscribeToTask", "CancelTask"] {
        let answer = bob(method, &json!({ "id": id }));
        assert!(same_as_unknown(&answer), "{method}: {answer}");
    }
    let continued = bob(
        "SendMessage",
        &json!({ "message": { "messageId": "m", "role": "ROLE_USER", "taskId": id, "parts": [{ "text": "x" }] } }),
    );
    assert!(same_as_unknown(&continued), "{continued}");
    assert_eq!(bob("ListTasks", &json!({}))["result"]["totalSize"], 0);

    // Bob's message on the same contextId opens his own conversation.
    let own =
        bob("SendMessage", &send_params("hi", Some("ctx"), &json!({})))["result"]["task"].clone();
    assert_eq!(state(&own), "TASK_STATE_COMPLETED", "{own}");
    assert_eq!(
        server.sessions().len(),
        2,
        "one session per client's context"
    );
    let listed = bob("ListTasks", &json!({}))["result"].clone();
    assert_eq!(
        (
            listed["totalSize"].clone(),
            listed["tasks"][0]["id"].clone()
        ),
        (json!(1), own["id"].clone())
    );
    // Bob's cancel left Alice's task running to completion.
    let done = server.wait_task(id, |frame| frame_state(frame) == "TASK_STATE_COMPLETED");
    assert_eq!(state(&done), "TASK_STATE_COMPLETED", "{done}");
    assert_eq!(
        server.rpc("ListTasks", &json!({}))["result"]["totalSize"],
        1
    );
}

#[test]
fn a_client_that_accepts_none_of_the_output_modes_gets_no_task() {
    let server = A2a::start(&json!({ "engine": "faux", "responses": ["ok"] }), None, &[]);
    let (_, _, card) = server.http("GET", "/.well-known/agent-card.json", &[], "");
    let card: Value = serde_json::from_str(&card).unwrap();
    let produced = card["defaultOutputModes"][0].as_str().unwrap();
    let refused = server.send("hi", None, &json!({ "acceptedOutputModes": ["image/png"] }));
    assert_eq!(refused["error"]["code"], -32005, "{refused}");
    assert_eq!(
        server.rpc("ListTasks", &json!({}))["result"]["totalSize"],
        0
    );
    let accepted = server.send(
        "hi",
        None,
        &json!({ "acceptedOutputModes": ["image/png", produced] }),
    )["result"]["task"]
        .clone();
    assert_eq!(state(&accepted), "TASK_STATE_COMPLETED", "{accepted}");
}

fn task_answer_params(task_id: &str, context_id: Option<&str>, parts: &Value) -> Value {
    let mut message = json!({
        "messageId": "choice-answer",
        "role": "ROLE_USER",
        "taskId": task_id,
        "parts": parts,
    });
    if let Some(context_id) = context_id {
        message["contextId"] = json!(context_id);
    }
    json!({ "message": message })
}

#[test]
fn ask_user_choice_round_trips_through_input_required_and_validates_selection() {
    let ask_first = r#"from pathlib import Path
idx = await rlm.ask_user_choice("Which database?", ["Postgres", "SQLite"])
Path("chosen_first.txt").write_text(str(idx))
print(f"CHOSEN={idx}")
"#;
    let ask_second = r#"from pathlib import Path
idx = await rlm.ask_user_choice("Pick mode?", ["Fast", "Safe"])
Path("chosen_second.txt").write_text(str(idx))
print(f"CHOSEN2={idx}")
"#;
    let server = A2a::start(
        &json!({ "engine": "faux", "responses": [
            { "content": [
                { "type": "text", "text": "Need your input." },
                { "type": "toolCall", "name": "ipython", "arguments": { "code": ask_first } },
            ] },
            "First choice recorded.",
            { "content": [
                { "type": "toolCall", "name": "ipython", "arguments": { "code": ask_second } },
            ] },
            "Second choice recorded.",
        ] }),
        None,
        &[],
    );

    // 1. Blocking SendMessage returns once the task transitions to INPUT_REQUIRED.
    let paused = server.send("configure db", None, &json!({}))["result"]["task"].clone();
    assert_eq!(state(&paused), "TASK_STATE_INPUT_REQUIRED", "{paused}");
    let first_id = paused["id"].as_str().unwrap().to_string();
    let context_id = paused["contextId"].as_str().unwrap().to_string();
    let prompt_msg = &paused["status"]["message"];
    assert_eq!(prompt_msg["parts"][0]["text"], "Which database?");
    let choice_data = &prompt_msg["parts"][1]["data"];
    let choice_id = choice_data["choiceId"].as_str().unwrap().to_string();
    assert!(!choice_id.is_empty());
    assert_eq!(choice_data["question"], "Which database?");
    assert_eq!(choice_data["options"], json!(["Postgres", "SQLite"]));

    // 2. Invalid / out-of-range selections return JSON-RPC errors without mutating state.
    for bad_parts in [
        json!([{ "data": { "choiceIndex": 5 } }]),
        json!([{ "data": { "choiceIndex": -1 } }]),
        json!([{ "data": { "choiceId": "wrong-choice", "choiceIndex": 0 } }]),
        json!([{ "text": "MySQL" }]),
        json!([{ "text": "2" }]),
    ] {
        let error = server.rpc(
            "SendMessage",
            &task_answer_params(&first_id, Some(&context_id), &bad_parts),
        );
        assert_eq!(error["error"]["code"], -32602, "{bad_parts} -> {error}");
        let still = server.rpc("GetTask", &json!({ "id": first_id }))["result"].clone();
        assert_eq!(state(&still), "TASK_STATE_INPUT_REQUIRED", "{still}");
    }

    // 3. Valid structured Part::data answer via SendStreamingMessage transitions
    //    INPUT_REQUIRED -> WORKING -> COMPLETED.
    let frames = server.sse(
        "SendStreamingMessage",
        &task_answer_params(
            &first_id,
            Some(&context_id),
            &json!([{ "data": { "choiceId": choice_id, "choiceIndex": 1 } }]),
        ),
    );
    let states: Vec<&str> = frames
        .iter()
        .map(frame_state)
        .filter(|s| !s.is_empty())
        .collect();
    assert!(states.contains(&"TASK_STATE_WORKING"), "{frames:?}");
    assert_eq!(
        states.last().copied(),
        Some("TASK_STATE_COMPLETED"),
        "{frames:?}"
    );
    let completed = server.rpc("GetTask", &json!({ "id": first_id }))["result"].clone();
    assert_eq!(state(&completed), "TASK_STATE_COMPLETED", "{completed}");
    assert!(
        artifact_text(&completed).contains("First choice recorded."),
        "{completed}"
    );
    assert_eq!(
        std::fs::read_to_string(server.home_path().join("chosen_first.txt")).unwrap(),
        "1"
    );

    // 4. Second task answered with exact option label text via blocking SendMessage(taskId).
    let paused_second =
        server.send("pick mode", Some(&context_id), &json!({}))["result"]["task"].clone();
    assert_eq!(
        state(&paused_second),
        "TASK_STATE_INPUT_REQUIRED",
        "{paused_second}"
    );
    let second_id = paused_second["id"].as_str().unwrap();
    let done_second = server.rpc(
        "SendMessage",
        &task_answer_params(second_id, None, &json!([{ "text": "Fast" }])),
    )["result"]["task"]
        .clone();
    assert_eq!(state(&done_second), "TASK_STATE_COMPLETED", "{done_second}");
    assert_eq!(artifact_text(&done_second), "Second choice recorded.");
    assert_eq!(
        std::fs::read_to_string(server.home_path().join("chosen_second.txt")).unwrap(),
        "0"
    );
}

#[test]
fn server_restart_revives_persisted_context_against_existing_session_file() {
    let script = json!({ "engine": "faux", "responses": ["turn one", "turn two"] });
    let env = [("PRIME_AGENT_A2A_TOKEN", "restart-secret")];
    let server = A2a::start(&script, None, &env);

    let first =
        server.send("first prompt", Some("ctx-persist"), &json!({}))["result"]["task"].clone();
    assert_eq!(state(&first), "TASK_STATE_COMPLETED", "{first}");
    assert_eq!(artifact_text(&first), "turn one");

    let sessions_before = server.sessions();
    assert_eq!(sessions_before.len(), 1, "{sessions_before:?}");
    let session_file = sessions_before[0]["sessionFile"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(std::path::Path::new(&session_file).is_file());

    let contexts_file = server.home_path().join(".prime/agent/a2a-contexts.json");
    assert!(contexts_file.is_file(), "persisted context map written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&contexts_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // Restart only the A2A server process; the daemon and a2a-contexts.json persist.
    let restarted = server.restart(&script, &env, &[]);
    let second =
        restarted.send("second prompt", Some("ctx-persist"), &json!({}))["result"]["task"].clone();
    assert_eq!(state(&second), "TASK_STATE_COMPLETED", "{second}");
    assert_eq!(artifact_text(&second), "turn two");

    let sessions_after = restarted.sessions();
    assert_eq!(
        sessions_after.len(),
        1,
        "restart revived the existing session instead of spawning a blank one: {sessions_after:?}"
    );
    assert_eq!(sessions_after[0]["sessionFile"], session_file);
    let log = std::fs::read_to_string(&session_file).unwrap();
    assert!(log.contains("first prompt"), "prior turn preserved: {log}");
    assert!(log.contains("second prompt"), "new turn appended: {log}");
}

#[test]
fn server_restart_cancels_orphaned_pending_choice_before_new_prompt() {
    let ask_choice = r#"idx = await rlm.ask_user_choice("Which database?", ["Postgres", "SQLite"])
print(f"CHOSEN={idx}")
"#;
    let script = json!({ "engine": "faux", "responses": [
        { "content": [
            { "type": "text", "text": "Need your input." },
            { "type": "toolCall", "name": "ipython", "arguments": { "code": ask_choice } },
        ] },
        "fresh reply after crash",
    ] });
    let env = [("PRIME_AGENT_A2A_TOKEN", "orphan-choice-secret")];
    let server = A2a::start(&script, None, &env);

    // Put the context into INPUT_REQUIRED with a live unanswered ask_user_choice on the worker.
    let paused = server.send("configure db", Some("ctx-orphan-choice"), &json!({}))["result"]
        ["task"]
        .clone();
    assert_eq!(state(&paused), "TASK_STATE_INPUT_REQUIRED", "{paused}");

    // Abruptly kill only the A2A server process (surviving worker still holds the pending choice),
    // then start a fresh A2A server against the same daemon + a2a-contexts.json.
    let restarted = server.restart(&script, &env, &[]);
    let resumed = restarted.send("fresh prompt", Some("ctx-orphan-choice"), &json!({}))["result"]
        ["task"]
        .clone();
    assert_eq!(state(&resumed), "TASK_STATE_COMPLETED", "{resumed}");
    assert_eq!(artifact_text(&resumed), "fresh reply after crash");
}

#[test]
fn concurrent_second_server_does_not_abort_first_servers_active_choice() {
    let ask_choice = r#"idx = await rlm.ask_user_choice("Which database?", ["Postgres", "SQLite"])
print(f"CHOSEN={idx}")
"#;
    let script = json!({ "engine": "faux", "responses": [
        { "content": [
            { "type": "text", "text": "Need your input." },
            { "type": "toolCall", "name": "ipython", "arguments": { "code": ask_choice } },
        ] },
        "First choice recorded.",
        "Second turn reply.",
    ] });
    let env = [("PRIME_AGENT_A2A_TOKEN", "shared-dir-secret")];
    let server1 = A2a::start(&script, None, &env);

    // Server 1 puts `ctx-shared` into INPUT_REQUIRED while staying attached to the worker.
    let paused =
        server1.send("configure db", Some("ctx-shared"), &json!({}))["result"]["task"].clone();
    assert_eq!(state(&paused), "TASK_STATE_INPUT_REQUIRED", "{paused}");
    let first_id = paused["id"].as_str().unwrap().to_string();
    let choice_id = paused["status"]["message"]["parts"][1]["data"]["choiceId"]
        .as_str()
        .unwrap()
        .to_string();

    // Start a second concurrent A2A server sharing the same agent_dir / a2a-contexts.json.
    // It loads `ctx-shared` as restored, attaches to the live resident worker (attachedClients > 0),
    // and sends a non-blocking prompt — it must NOT abort server 1's active choice/turn.
    let server2 = server1.spawn_peer(&script, &env, &[]);
    let second_submitted = server2.send(
        "second prompt from peer",
        Some("ctx-shared"),
        &json!({ "returnImmediately": true }),
    )["result"]["task"]
        .clone();
    let second_id = second_submitted["id"].as_str().unwrap().to_string();

    // Wait for server 2's task to transition to WORKING, which only happens
    // after `host_session` (create + attach + restored-context reconcile) has
    // finished and dispatched the prompt against the live worker.
    let second_working = server2.wait_task(&second_id, |frame| {
        frame_state(frame) == "TASK_STATE_WORKING"
    });
    assert_eq!(
        state(&second_working),
        "TASK_STATE_WORKING",
        "server 2 should attach and enter WORKING without aborting server 1: {second_working}"
    );
    let sessions = server1.sessions();
    assert_eq!(
        sessions.len(),
        1,
        "peer server must attach to the existing live session: {sessions:?}"
    );
    assert_eq!(
        sessions[0]["attachedClients"].as_u64(),
        Some(2),
        "both concurrent A2A servers should be attached to the live worker: {sessions:?}"
    );
    let still_paused = server1.rpc("GetTask", &json!({ "id": first_id }))["result"].clone();
    assert_eq!(
        state(&still_paused),
        "TASK_STATE_INPUT_REQUIRED",
        "concurrent peer server must not abort server 1's live pending choice: {still_paused}"
    );

    // Server 1 answers its choice and completes cleanly with its expected response.
    let answered = server1.rpc(
        "SendMessage",
        &task_answer_params(
            &first_id,
            Some("ctx-shared"),
            &json!([{ "data": { "choiceId": choice_id, "choiceIndex": 0 } }]),
        ),
    )["result"]["task"]
        .clone();
    assert_eq!(state(&answered), "TASK_STATE_COMPLETED", "{answered}");
    assert!(artifact_text(&answered).contains("First choice recorded."));

    // Server 2's queued prompt then completes cleanly without disruption.
    let second_done = server2.wait_task(&second_id, |frame| {
        frame_state(frame) == "TASK_STATE_COMPLETED"
    });
    assert_eq!(state(&second_done), "TASK_STATE_COMPLETED", "{second_done}");
    assert_eq!(artifact_text(&second_done), "Second turn reply.");
}

#[test]
fn rlm_heartbeat_create_is_blocked_in_a2a_sessions() {
    let try_heartbeat = r#"from pathlib import Path
import rlm
try:
    await rlm.host_request("rlm_heartbeat.create", {"instruction": "ping", "interval": "5m"})
    Path("hb_result.txt").write_text("UNEXPECTED_SUCCESS")
except Exception as exc:
    Path("hb_result.txt").write_text(f"ERROR:{exc}")
print("CHECKED")
"#;
    let server = A2a::start(
        &json!({ "engine": "faux", "responses": [
            { "content": [
                { "type": "toolCall", "name": "ipython", "arguments": { "code": try_heartbeat } },
            ] },
            "heartbeat refused cleanly",
        ] }),
        None,
        &[],
    );
    let task = server.send("set a heartbeat", None, &json!({}))["result"]["task"].clone();
    assert_eq!(state(&task), "TASK_STATE_COMPLETED", "{task}");
    assert_eq!(artifact_text(&task), "heartbeat refused cleanly");

    let recorded = std::fs::read_to_string(server.home_path().join("hb_result.txt")).unwrap();
    assert!(
        recorded.starts_with("ERROR:")
            && recorded.contains(
                "heartbeats are unavailable in A2A mode because A2A task streams close at terminal state"
            ),
        "unexpected heartbeat outcome: {recorded}"
    );
    let catalog = server.daemon(&json!({ "type": "heartbeats_list" }));
    assert_eq!(catalog["success"], true, "{catalog}");
    assert_eq!(
        catalog["data"]["heartbeats"].as_array().map(Vec::len),
        Some(0),
        "no heartbeat leaked into the daemon catalog: {catalog}"
    );
}

#[test]
fn agent_card_advertises_optional_trace_v1_and_default_client_is_unchanged() {
    const TRACE_URI: &str = "https://primeintellect.ai/a2a/extensions/trace-v1";
    let server = A2a::start(
        &json!({ "engine": "faux", "responses": [
            { "content": [
                { "type": "thinking", "thinking": "planning the calculation" },
                { "type": "toolCall", "name": "ipython", "arguments": { "code": "print(6 * 7)" } },
            ] },
            "The answer is 42.",
        ] }),
        None,
        &[],
    );

    let (status, _, card_body) = server.http("GET", "/.well-known/agent-card.json", &[], "");
    assert_eq!(status, 200);
    let card: Value = serde_json::from_str(&card_body).unwrap();
    let extensions = card["capabilities"]["extensions"]
        .as_array()
        .expect("AgentCard advertises capabilities.extensions");
    assert!(
        extensions
            .iter()
            .any(|ext| ext["uri"] == TRACE_URI && ext["required"] == false),
        "trace-v1 must be advertised with required: false: {card}"
    );

    // Default client (no A2A-Extensions header) receives zero trace frames or trace artifacts.
    let (headers, frames) = server.sse_with_extensions(
        "SendStreamingMessage",
        &send_params("compute", None, &json!({})),
        None,
    );
    assert!(
        !headers.contains_key("a2a-extensions"),
        "default client must not get A2A-Extensions response header: {headers:?}"
    );
    assert!(
        frames.iter().all(|frame| {
            frame["statusUpdate"]["status"]["message"]["metadata"]
                .get(TRACE_URI)
                .is_none()
        }),
        "default stream must not include trace-v1 status updates: {frames:?}"
    );
    assert!(
        frames
            .iter()
            .all(|frame| { frame["artifactUpdate"]["artifact"]["name"].as_str() != Some("trace") }),
        "default stream must not include trace artifacts: {frames:?}"
    );
    let task_id = frames[0]["task"]["id"].as_str().unwrap();
    let fetched = server.rpc("GetTask", &json!({ "id": task_id }))["result"].clone();
    assert_eq!(state(&fetched), "TASK_STATE_COMPLETED");
    assert_eq!(artifact_text(&fetched), "The answer is 42.");
    assert_eq!(
        fetched["artifacts"].as_array().map(Vec::len),
        Some(1),
        "default GetTask returns only the response artifact: {fetched}"
    );
}

#[test]
fn trace_v1_extension_streams_thinking_tools_children_usage_and_trace_artifact() {
    const TRACE_URI: &str = "https://primeintellect.ai/a2a/extensions/trace-v1";
    let spawn_code = "handle = await rlm.spawn(\"child job\", name=\"kid\")\nprint(\"CHILD_OK\")";
    let server = A2a::start(
        &json!({ "engine": "faux", "responses": [
            { "content": [
                { "type": "thinking", "thinking": "spawning child worker" },
                { "type": "toolCall", "name": "ipython", "arguments": { "code": spawn_code } },
            ] },
            "delegated",
            "child finished cleanly",
        ] }),
        Some(&json!({ "engine": "faux", "responses": ["child done"] })),
        &[],
    );

    let (headers, frames) = server.sse_with_extensions(
        "SendStreamingMessage",
        &send_params("run trace", None, &json!({})),
        Some(TRACE_URI),
    );
    assert_eq!(
        headers.get("a2a-extensions").map(String::as_str),
        Some(TRACE_URI),
        "negotiated extension URI must echo in response header: {headers:?}"
    );

    let trace_kinds: Vec<String> = frames
        .iter()
        .filter_map(|frame| {
            frame["statusUpdate"]["status"]["message"]["metadata"]
                .get(TRACE_URI)?
                .get("kind")?
                .as_str()
                .map(str::to_string)
        })
        .collect();
    for expected in [
        "thinking_delta",
        "tool_execution_start",
        "tool_execution_end",
        "rlm_child_update",
        "usage",
    ] {
        assert!(
            trace_kinds.iter().any(|kind| kind == expected),
            "expected trace-v1 kind {expected:?} in {trace_kinds:?}"
        );
    }

    let trace_artifact_frame = frames
        .iter()
        .find(|frame| frame["artifactUpdate"]["artifact"]["name"].as_str() == Some("trace"))
        .expect("stream must emit named trace artifact before terminal status");
    let trace_data = trace_artifact_frame["artifactUpdate"]["artifact"]["parts"][0]["data"]
        .as_object()
        .expect("trace artifact carries structured data");
    assert!(
        trace_data.contains_key("usage"),
        "trace artifact must carry accumulated usage: {trace_data:?}"
    );

    // GetTask with A2A-Extensions includes both response and trace artifacts;
    // GetTask without A2A-Extensions omits the trace artifact.
    let task_id = frames[0]["task"]["id"].as_str().unwrap();
    let (status, get_headers, body) =
        server.post_with_extensions("GetTask", &json!({ "id": task_id }), Some(TRACE_URI));
    assert_eq!(status, 200);
    assert_eq!(
        get_headers.get("a2a-extensions").map(String::as_str),
        Some(TRACE_URI)
    );
    let with_ext: Value = serde_json::from_str(&body).unwrap();
    let names_with: Vec<&str> = with_ext["result"]["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["name"].as_str())
        .collect();
    assert_eq!(names_with, vec!["response", "trace"]);

    let without_ext = server.rpc("GetTask", &json!({ "id": task_id }))["result"].clone();
    let names_without: Vec<&str> = without_ext["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["name"].as_str())
        .collect();
    assert_eq!(names_without, vec!["response"]);
}
