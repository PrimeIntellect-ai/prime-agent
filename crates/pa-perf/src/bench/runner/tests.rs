use super::launch::{protocol_shutdown, run_socket, DaemonChild};
use super::scenarios::switch_picker_settled;

use super::*;

fn tiny_context(root: &Path) -> RunCtx {
    corpus::generate(&CorpusOptions {
        out: root.to_path_buf(),
        sessions: 3,
        rows: 100,
        huge_rows: 100,
        tree_parents: 0,
        archive: 0,
        cwd_files: 1,
        ..crate::corpus::Profile::Small.defaults()
    })
    .expect("generate the tiny corpus");
    // A relative file is sufficient: loading does not execute it.
    RunCtx::load(Path::new("Cargo.toml"), root, Duration::ZERO).expect("load corpus")
}

#[test]
fn the_binary_path_is_anchored_before_entering_the_corpus_project() {
    let dir = tempfile::tempdir().expect("temp dir");
    let ctx = tiny_context(dir.path());
    let binary = Path::new("Cargo.toml");
    assert_eq!(
        ctx.binary,
        binary.canonicalize().expect("anchor the binary")
    );
}

#[test]
fn relative_corpus_paths_anchor_the_socket_before_changing_project() {
    let dir = tempfile::tempdir_in(".").expect("relative corpus directory");
    // TempDir may return an absolute path even for a relative parent.
    // The directory lives in cwd, so its name is the caller's relative path.
    let relative_root = Path::new(dir.path().file_name().expect("temporary directory name"));
    assert!(
        relative_root.is_relative(),
        "exercise a relative caller path"
    );
    let ctx = tiny_context(relative_root);
    assert!(run_socket(&ctx, 0).is_absolute());
    assert_eq!(
        ctx.corpus_root,
        dir.path().canonicalize().expect("absolute root")
    );
    assert_ne!(ctx.project_dir, ctx.corpus_root);
}

#[test]
fn restore_removes_links_without_traversing_external_targets() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().expect("corpus directory");
    let ctx = tiny_context(directory.path());
    let external = tempfile::tempdir().expect("external directory");
    let sentinel = external.path().join("sentinel");
    std::fs::write(&sentinel, b"external data").expect("external sentinel");
    let directory_link = ctx.agent_dir.join("outside-dir");
    let file_link = ctx.agent_dir.join("outside-file");
    symlink(external.path(), &directory_link).expect("directory link");
    symlink(&sentinel, &file_link).expect("file link");
    restore(&ctx).expect("restore without following links");
    assert_eq!(
        std::fs::read(&sentinel).expect("external file retained"),
        b"external data"
    );
    assert!(external.path().is_dir());
    assert!(std::fs::symlink_metadata(directory_link).is_err());
    assert!(std::fs::symlink_metadata(file_link).is_err());
    for file in &ctx.manifest.files {
        assert!(Path::new(file).exists(), "baseline file missing: {file}");
    }
}

#[test]
fn every_standalone_sample_restores_the_manifest_baseline() {
    let dir = tempfile::tempdir().expect("temp dir");
    let ctx = tiny_context(dir.path());
    let sidecar = ctx.agent_dir.join("sessions/mock.window-cache.json");
    // Even the discarded warm-up starts from the original baseline.
    std::fs::write(&sidecar, "previous invocation").expect("old sidecar");
    let mut launches = Vec::new();
    let samples = sample_runs(&ctx, 2, |index| {
        assert!(
            !sidecar.exists(),
            "sample {index} inherited a prior sidecar"
        );
        for file in &ctx.manifest.files {
            assert!(Path::new(file).exists(), "baseline file missing: {file}");
        }
        std::fs::write(&sidecar, "written by the mock scenario")?;
        launches.push(index);
        Ok(Measured {
            settled: vec![index as f64],
            ..Measured::default()
        })
    })
    .expect("sample the mock scenario");
    let samples: Vec<Vec<f64>> = samples.into_iter().map(|run| run.settled).collect();
    assert_eq!(
        (launches, samples),
        (vec![0, 1, 2], vec![vec![1.0], vec![2.0]])
    );
}

#[test]
fn a_daemon_startup_timeout_kills_and_reaps_its_owned_child() {
    let dir = tempfile::tempdir().expect("temp dir");
    let child = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .expect("spawn the mock daemon, never the product");
    let pid = nix::unistd::Pid::from_raw(child.id() as i32);
    let result = DaemonChild { child }.wait_until_ready(&dir.path().join("s"), Instant::now());
    assert!(result.is_err());
    assert_eq!(
        nix::sys::signal::kill(pid, None),
        Err(nix::errno::Errno::ESRCH)
    );
}

#[test]
fn a_measured_ui_disconnects_before_waiting_for_daemon_exit() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("temp dir");
    let mut ctx = tiny_context(dir.path());
    let binary = dir.path().join("mock-product.py");
    std::fs::write(
        &binary,
        include_str!("../../../tests/fixtures/draining_daemon.py"),
    )
    .expect("write the mock modes");
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700))
        .expect("make the mock executable");
    ctx.binary = binary;
    ctx.liveness = Duration::from_secs(10);
    let (sample, launched) = launch(&ctx, Scenario::WarmStart, 0)
        .expect("the daemon must drain its measured UI connection before exit");
    assert!(sample.settled[0] >= 0.0);
    assert!(launched.ready.is_some(), "the actual mock paint/attach ran");
    assert_eq!(
        std::fs::read_to_string(run_socket(&ctx, 0).with_extension("drained"))
            .expect("the mock daemon reached normal drain completion"),
        "all UI/control connections closed\n"
    );
}

#[test]
fn a_daemon_that_never_sends_hello_cannot_hang_shutdown() {
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().expect("temp dir");
    // Keep the Unix socket path short on macOS too.
    let socket = dir.path().join("s");
    let listener = UnixListener::bind(&socket).expect("mock listener");
    let (release, released) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (_stream, _) = listener.accept().expect("accept shutdown client");
        // The bounded watchdog also lets this test terminate on the
        // old implementation, where hello has no read timeout.
        let _ = released.recv_timeout(Duration::from_secs(8));
    });
    let started = Instant::now();
    protocol_shutdown(&socket);
    let elapsed = started.elapsed();
    let _ = release.send(());
    peer.join().expect("mock peer exited");
    assert!(
        elapsed < Duration::from_secs(7),
        "hello blocked for {elapsed:?}"
    );
}

#[test]
fn switch_picker_settled_recognizes_differential_repaints_and_rejects_partial_frames() {
    let query = "target zqmark";
    let row = "switch target zqmark";
    let mut parser = vt100::Parser::new(36, 120, 0);

    let initial = concat!(
        "\x1b[2J",
        "\x1b[10;1H >   Search sessions",
        "\x1b[14;1HIdle (1)",
        "\x1b[15;1H\u{2022} switch target a",
        "\x1b[17;1HInactive (9)",
        "\x1b[18;1H\u{2022} huge corpus session",
        "\x1b[19;1H\u{2022}\x1b[19;3Hswitch\x1b[19;10Htarget\x1b[19;17Hzqmark"
    );
    parser.process(initial.as_bytes());
    assert!(
        !switch_picker_settled(parser.screen().contents().trim_end(), query, row),
        "unfiltered roster already showing switch-b must not settle before typing"
    );

    let mut after_mark = Vec::new();
    let mut feed = |chunk: &str| {
        after_mark.extend_from_slice(chunk.as_bytes());
        parser.process(chunk.as_bytes());
        parser.screen().contents().trim_end().to_string()
    };

    let screen = feed(concat!(
        "\x1b[10;5Htarget          ",
        "\x1b[14;1H\u{2022} switch target a    ",
        "\x1b[15;1H\u{2022}\x1b[15;17Hzqmark",
        "\x1b[17;1H            ",
        "\x1b[18;1H                      ",
        "\x1b[19;1H                       "
    ));
    assert!(
        !switch_picker_settled(&screen, query, row),
        "partial query with switch-a still selected must not settle"
    );

    let screen = feed(concat!(
        "\x1b[10;12Hz",
        "\x1b[14;17Hzqmark",
        "\x1b[15;1H                       "
    ));
    assert!(
        !switch_picker_settled(&screen, query, row),
        "incomplete query must wait for the remaining typed characters"
    );

    let screen = feed("\x1b[10;13Hqmark");
    assert!(
        !after_mark
            .windows(row.len())
            .any(|window| window == row.as_bytes()),
        "differential repaint stream never emitted the contiguous row needle"
    );
    assert!(
        switch_picker_settled(&screen, query, row),
        "decoded screen settled on switch-b as the sole filtered row"
    );

    let mut split = vt100::Parser::new(36, 120, 0);
    split.process(initial.as_bytes());
    split.process(b"\x1b[10;5Htarget zqmark   ");
    assert!(
        !switch_picker_settled(split.screen().contents().trim_end(), query, row),
        "prompt update alone must not settle while unfiltered rows remain on screen"
    );
}
