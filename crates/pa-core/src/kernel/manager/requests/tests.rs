use super::{append_truncated, HeadTailBuffer};

#[cfg(unix)]
#[tokio::test]
async fn bounded_execute_settles_when_kernel_stops_reading_stdin() {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::TempDir::new().expect("temp dir");
    let python = dir.path().join("ready-but-not-reading");
    std::fs::write(
            &python,
            "#!/usr/bin/env python3\nimport json, time\nprint(json.dumps({'event': 'ready', 'protocol': 3, 'python': '3.13.0'}), flush=True)\ntime.sleep(30)\n",
        )
        .expect("write fake kernel");
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake kernel");
    let manager = ReplKernelManager::new(crate::kernel::shared::KernelManagerOptions {
        python: Some(python),
        ..Default::default()
    });
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("ready handshake");
    // Larger than the stdin pipe: the request writer holds its mutex while
    // waiting for this non-reader, so the interrupt write cannot acquire it.
    let code = "x".repeat(1024 * 1024);
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        manager.execute_bounded(&code, ExecuteOptions::default(), Some(100)),
    )
    .await;
    let result = result
        .expect("timeout must settle even when the interrupt cannot write")
        .expect("bounded execute returns a result");
    assert_eq!(result.status, ExecuteStatus::Aborted);
    let stdin = manager
        .inner
        .child
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .expect("child exists")
        .stdin
        .clone();
    assert!(
        stdin.try_lock().is_ok(),
        "the aborted request must release the stdin writer lock"
    );
    manager.kill();
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_request_write_retires_the_kernel() {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // Protocol v3: ready, then idles without reading stdin until the
    // sibling "go" file appears, then answers execute frames, ignores
    // glued garbage (a torn prefix makes any next line invalid), and
    // never answers interrupts (that would settle the aborted execution).
    const TORN_FRAME_RUNTIME: &str = r#"#!/usr/bin/env python3
import json
import os
import sys
import time

print(json.dumps({"event": "ready", "protocol": 3, "python": "3.13.0"}), flush=True)
go = os.path.join(os.path.dirname(os.path.abspath(__file__)), "go")
while not os.path.exists(go):
    time.sleep(0.01)
for line in sys.stdin:
    try:
        req = json.loads(line)
    except Exception:
        continue
    if req.get("type") == "execute":
        print(json.dumps({"event": "done", "id": req.get("id"), "status": "ok"}), flush=True)
"#;

    let dir = tempfile::TempDir::new().expect("temp dir");
    let python = dir.path().join("torn-frame-kernel");
    std::fs::write(&python, TORN_FRAME_RUNTIME).expect("write fake kernel");
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake kernel");
    let manager = ReplKernelManager::new(crate::kernel::shared::KernelManagerOptions {
        python: Some(python),
        ..Default::default()
    });
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("ready handshake");
    // Larger than the stdin pipe, so the 100ms bound force-aborts while
    // the request write is still mid-flight and tears the frame.
    let code = "x".repeat(1024 * 1024);
    let first = tokio::time::timeout(
        Duration::from_secs(4),
        manager.execute_bounded(&code, ExecuteOptions::default(), Some(100)),
    )
    .await
    .expect("the bounded execute must settle")
    .expect("bounded execute returns a result");
    assert_eq!(first.status, ExecuteStatus::Aborted);
    // Let the fake kernel read: EOF (retired stream) exits it, while
    // glued garbage keeps the unfixed kernel Running. The request below
    // observes the outcome: shutdown error or busy after the 5s window.
    std::fs::write(dir.path().join("go"), b"").expect("write go file");
    // Only the wait matters here; is_defunct() below discriminates.
    let _ = tokio::time::timeout(
        Duration::from_secs(10),
        manager.execute_bounded("1+1", ExecuteOptions::default(), None),
    )
    .await
    .expect("the next request must settle");
    assert!(
        manager.is_defunct(),
        "a cancelled request write must retire the kernel"
    );
    manager.kill();
}

/// A cell's streamed output past the cap keeps the head and the tail: a
/// long run's printed verdict (tracebacks, summaries, exit status arrive
/// last) must survive the buffer, not just the first `max_chars` chars.
#[cfg(unix)]
#[tokio::test]
async fn long_cell_output_keeps_head_and_tail() {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // Protocol v3: ready, then one execute answered by stdout frames of
    // filler past the cap (multi-byte text, so cut points can land inside
    // a char run) with a printed traceback LAST, then done.
    const TRACEBACK_RUNTIME: &str = r#"#!/usr/bin/env python3
import json
import sys

print(json.dumps({"event": "ready", "protocol": 3, "python": "3.13.0"}), flush=True)
for line in sys.stdin:
    try:
        req = json.loads(line)
    except Exception:
        continue
    if req.get("type") == "execute":
        rid = req.get("id")
        filler = "é🍁xyz" * 20_000
        for start in range(0, len(filler), 4_096):
            chunk = filler[start:start + 4_096]
            print(json.dumps({"event": "stdout", "id": rid, "text": chunk}), flush=True)
        traceback = "Traceback (most recent call last):\n ...\nAssertionError: t1-traceback-sentinel\n"
        print(json.dumps({"event": "stdout", "id": rid, "text": traceback}), flush=True)
        print(json.dumps({"event": "done", "id": rid, "status": "ok"}), flush=True)
"#;

    let dir = tempfile::TempDir::new().expect("temp dir");
    let python = dir.path().join("traceback-kernel");
    std::fs::write(&python, TRACEBACK_RUNTIME).expect("write fake kernel");
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake kernel");
    let manager = ReplKernelManager::new(crate::kernel::shared::KernelManagerOptions {
        python: Some(python),
        ..Default::default()
    });
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("ready handshake");
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        manager.execute_bounded("1+1", ExecuteOptions::default(), None),
    )
    .await
    .expect("the execute must settle")
    .expect("execute returns a result");
    assert_eq!(result.status, ExecuteStatus::Ok);
    let stdout = result.stdout;
    let filler = "é🍁xyz".repeat(20_000);
    let traceback =
        "Traceback (most recent call last):\n ...\nAssertionError: t1-traceback-sentinel\n";
    assert!(
        stdout.starts_with("é🍁xyz"),
        "the head must keep the stream's first chars"
    );
    assert!(
        stdout.ends_with(traceback),
        "the tail must keep the verdict printed last"
    );
    let omitted = filler.chars().count() + traceback.chars().count() - DEFAULT_MAX_OUTPUT_CHARS;
    let marker = format!("\n[... {omitted} chars omitted ...]\n");
    let marker_at = stdout
        .find(&marker)
        .expect("the dropped middle must be named by a marker");
    assert!(
        marker_at + marker.len() <= stdout.len() - traceback.len(),
        "the marker must sit between head and tail"
    );
    assert!(stdout.chars().count() <= DEFAULT_MAX_OUTPUT_CHARS + marker.chars().count());
    manager.kill();
}

#[test]
fn capped_stream_matches_original_unicode_and_frame_semantics() {
    let frames = ["", "a", "é", "🍁", "xy", "é🍁abc", "", "tail"];
    for cap in [0, 1, 2, 3, 4, 7, 65_536] {
        let mut actual = String::new();
        let mut count = 0;
        let mut truncated = false;
        let mut expected = String::new();
        let mut expected_truncated = false;
        for text in frames {
            append_truncated(&mut actual, &mut truncated, &mut count, text, cap);
            if expected.chars().count() < cap {
                expected.push_str(text);
                if expected.chars().count() > cap {
                    expected = expected.chars().take(cap).collect();
                    expected_truncated = true;
                }
            } else if !text.is_empty() {
                // The buffer filled exactly on an earlier frame; the dropped
                // remainder still counts as truncation (TS #2423).
                expected_truncated = true;
            }
            assert_eq!(
                (actual.as_str(), truncated, count),
                (
                    expected.as_str(),
                    expected_truncated,
                    expected.chars().count()
                )
            );
        }
    }
}

#[test]
fn exact_fill_remainder_counts_as_truncation() {
    // The buffer filled exactly on an earlier frame; a later non-empty
    // frame is dropped but still marks the stream truncated (TS #2423).
    let mut buffer = String::from("abcd");
    let mut truncated = false;
    let mut count = 4;
    append_truncated(&mut buffer, &mut truncated, &mut count, "ef", 4);
    assert!(truncated);
    assert_eq!(buffer, "abcd");
    assert_eq!(count, 4);

    // Empty frames never flip the flag.
    let mut empty = String::new();
    let mut never = false;
    let mut zero = 0;
    append_truncated(&mut empty, &mut never, &mut zero, "", 4);
    assert!(!never);
}

#[test]
fn head_tail_buffer_matches_oracle() {
    let long_z = "z".repeat(40);
    let long_multi = "é🍁".repeat(30);
    // Multi-byte frames long enough to roll the tail window several times.
    let frames = [
        "",
        "a",
        "é",
        "🍁",
        "xy",
        "é🍁abc",
        long_z.as_str(),
        "",
        "tail",
        long_multi.as_str(),
    ];
    for cap in [0usize, 1, 2, 3, 4, 7, 8, 16] {
        let mut buffer = HeadTailBuffer::default();
        let mut all = String::new();
        for text in frames {
            buffer.push(text, cap);
            all.push_str(text);
        }
        let expected = oracle(&all, cap);
        assert_eq!(buffer.finish(cap), expected, "cap {cap}");
    }
}

/// The oracle: verbatim when everything fits, else the first
/// `head_cap` chars, the named elision, and the last `tail_cap` chars.
/// The ratio itself comes from `split_cap`, its one owner.
fn oracle(all: &str, cap: usize) -> String {
    let (head_cap, tail_cap) = HeadTailBuffer::split_cap(cap);
    let chars: Vec<char> = all.chars().collect();
    if chars.len() <= cap {
        return all.to_string();
    }
    let head: String = chars[..head_cap].iter().collect();
    let tail: String = chars[chars.len() - tail_cap..].iter().collect();
    let omitted = chars.len() - head_cap - tail_cap;
    format!("{head}\n[... {omitted} chars omitted ...]\n{tail}")
}

#[test]
fn one_oversized_frame_keeps_the_tail_window_small() {
    // `print(big_string)` arrives as ONE stdout frame; buffering it whole
    // would keep the frame's allocation resident until settle.
    let frame = "é".repeat(1_000_000);
    let mut buffer = HeadTailBuffer::default();
    buffer.push(&frame, 16);
    assert!(
        buffer.tail.capacity() < 1_024,
        "the tail window must not retain the frame's allocation"
    );
    assert_eq!(buffer.finish(16), oracle(&frame, 16));
}

#[cfg(unix)]
#[tokio::test]
async fn invalid_utf8_on_kernel_stdout_fails_active_execution_instead_of_hanging() {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::TempDir::new().expect("temp dir");
    let python = dir.path().join("bad-utf8-kernel");
    std::fs::write(
        &python,
        r#"#!/usr/bin/env python3
import json, sys

sys.stdout.buffer.write((json.dumps({"event": "ready", "protocol": 3}) + "\n").encode("utf-8"))
sys.stdout.buffer.flush()

for line in sys.stdin:
    req = json.loads(line)
    if req.get("type") == "execute":
        sys.stdout.buffer.write(b"\xff\xfeinvalid-utf8\n")
        sys.stdout.buffer.flush()
"#,
    )
    .expect("write fake kernel");
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake kernel");

    let manager = ReplKernelManager::new(crate::kernel::shared::KernelManagerOptions {
        python: Some(python),
        cwd: Some(dir.path().to_path_buf()),
        ..Default::default()
    });
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("ready handshake");
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        manager.execute("1 + 1", ExecuteOptions::default()),
    )
    .await
    .expect("invalid UTF-8 on kernel stdout must fail the active execution, not hang");
    let err = outcome.expect_err("protocol failure must return Err");
    assert!(
        err.to_string().contains("invalid UTF-8"),
        "unexpected error: {err:#}"
    );
    manager.kill();
}
