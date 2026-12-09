use std::path::Path;

use pa_types::daemon::DaemonCommand;
use serde::Serialize;

use super::format::{print_reap_report, print_shutdown_report};
use super::kill::{
    force_kill_daemon, force_stop_tracked_workers, kill_daemon, remove_socket_file,
    terminate_verified_residuals,
};
use super::plan::{
    plan_reap, plan_shutdown_all, plan_shutdown_confirmation, ReapActionKind,
    ShutdownConfirmationPlan,
};
use super::{discover_daemons, is_daemon_process_listening, probe_daemon, DaemonStateRoot};

pub(crate) fn run_ps(json: bool, root: &DaemonStateRoot) {
    let daemons = discover_daemons(root);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&daemons).unwrap_or_default()
        );
        return;
    }
    if daemons.is_empty() {
        println!("No background services found.");
        return;
    }
    println!("{}", super::format_daemon_list_table(&daemons));
}

pub(crate) fn run_reap(json: bool, root: &DaemonStateRoot) -> i32 {
    let daemons = discover_daemons(root);
    let mut reaped: Vec<(String, String)> = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    for action in plan_reap(&daemons, false) {
        let socket_path = action.daemon.socket_path.display().to_string();
        let pid = action.daemon.pid;
        match action.kind {
            ReapActionKind::Skip => skipped.push((socket_path, action.reason.unwrap_or_default())),
            ReapActionKind::RemoveFile => {
                if probe_daemon(&action.daemon.socket_path).reachable {
                    skipped.push((
                        socket_path,
                        "now reachable; not removing socket file".to_string(),
                    ));
                } else if remove_socket_file(&action.daemon.socket_path) {
                    reaped.push((socket_path, "removed stale socket file".to_string()));
                } else {
                    skipped.push((socket_path, "could not remove socket file".to_string()));
                }
            }
            ReapActionKind::Kill => {
                if probe_daemon(&action.daemon.socket_path).reachable {
                    apply(
                        reap_reachable_daemon(&action.daemon.socket_path, pid),
                        &socket_path,
                        &mut reaped,
                        &mut skipped,
                    );
                } else {
                    kill_daemon(pid.unwrap_or(0));
                    remove_socket_file(&action.daemon.socket_path);
                    reaped.push((
                        socket_path,
                        format!("killed unreachable daemon (pid {})", pid.unwrap_or(0)),
                    ));
                }
            }
            ReapActionKind::Shutdown => {
                apply(
                    reap_reachable_daemon(&action.daemon.socket_path, pid),
                    &socket_path,
                    &mut reaped,
                    &mut skipped,
                );
            }
        }
    }
    if json {
        println!("{}", reap_report_json(&reaped, &skipped));
        return 0;
    }
    print_reap_report(&reaped, &skipped);
    0
}

fn reap_reachable_daemon(socket_path: &Path, pid: Option<u32>) -> StopOutcome {
    let probe = probe_daemon(socket_path);
    if !probe.reachable {
        return StopOutcome::Skipped("no longer reachable".to_string());
    }
    if probe.session_count != Some(0) {
        let count = match probe.session_count {
            Some(count) => count.to_string(),
            None => "unknown".to_string(),
        };
        return StopOutcome::Skipped(format!("now has {count} session(s)"));
    }
    if shutdown_daemon(socket_path, false) {
        StopOutcome::Reaped(format!(
            "stopped idle background service{}",
            pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
        ))
    } else {
        StopOutcome::Skipped("shutdown request failed".to_string())
    }
}

enum StopOutcome {
    Reaped(String),
    Skipped(String),
}

fn apply(
    outcome: StopOutcome,
    socket_path: &str,
    reaped: &mut Vec<(String, String)>,
    skipped: &mut Vec<(String, String)>,
) {
    match outcome {
        StopOutcome::Reaped(action) => reaped.push((socket_path.to_string(), action)),
        StopOutcome::Skipped(reason) => skipped.push((socket_path.to_string(), reason)),
    }
}

pub(crate) fn run_shutdown_all(json: bool, force: bool, root: &DaemonStateRoot) -> i32 {
    let daemons = discover_daemons(root);
    match plan_shutdown_confirmation(
        daemons.len(),
        json,
        force,
        std::io::IsTerminal::is_terminal(&std::io::stdin()),
    ) {
        ShutdownConfirmationPlan::JsonError => {
            let failed: Vec<(String, String)> = daemons
                .iter()
                .map(|daemon| {
                    (
                        daemon.socket_path.display().to_string(),
                        r#"confirmation required; use "prime-agent shutdown --force --json""#
                            .to_string(),
                    )
                })
                .collect();
            println!("{}", shutdown_report_json(&[], &failed));
            1
        }
        ShutdownConfirmationPlan::TtyError => {
            eprintln!(
                "Error: Shutdown requires confirmation in an interactive terminal. Use \"prime-agent shutdown --force\"."
            );
            1
        }
        ShutdownConfirmationPlan::Prompt => {
            if !prompt_yes_no(
                "Stop every agent and background service? Active work will be interrupted.",
            ) {
                println!("\x1b[2mShutdown cancelled.\x1b[22m");
                return 0;
            }
            run_shutdown_converging(json, force, root)
        }
        ShutdownConfirmationPlan::None => run_shutdown_converging(json, force, root),
    }
}

fn run_shutdown_converging(json: bool, force: bool, root: &DaemonStateRoot) -> i32 {
    let mut stopped: Vec<(String, String)> = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    let mut handled_pids: std::collections::HashSet<u32> = std::collections::HashSet::new();

    let daemons = discover_daemons(root);
    let action_order = |kind: &ReapActionKind| match kind {
        ReapActionKind::Shutdown => 0,
        ReapActionKind::RemoveFile => 1,
        ReapActionKind::Kill => 2,
        ReapActionKind::Skip => 3,
    };
    let mut actions = plan_shutdown_all(&daemons, force);
    actions.sort_by_key(|action| action_order(&action.kind));

    for action in actions {
        let socket_path = action.daemon.socket_path.display().to_string();
        let pid = action.daemon.pid;
        if let Some(pid) = pid {
            if handled_pids.contains(&pid) {
                remove_socket_file(&action.daemon.socket_path);
                stopped.push((
                    socket_path.clone(),
                    format!("background service already stopped (pid {pid})"),
                ));
                if force {
                    for reason in
                        force_stop_tracked_workers(&action.daemon.socket_path, &root.agent_dir)
                    {
                        failed.push((socket_path.clone(), reason));
                    }
                }
                continue;
            }
        }
        match action.kind {
            ReapActionKind::Skip => {
                failed.push((socket_path.clone(), action.reason.unwrap_or_default()));
            }
            ReapActionKind::RemoveFile => {
                if probe_daemon(&action.daemon.socket_path).reachable {
                    apply_stop(
                        stop_background_service(
                            &action.daemon.socket_path,
                            pid,
                            &mut handled_pids,
                            force,
                        ),
                        &socket_path,
                        &mut stopped,
                        &mut failed,
                    );
                } else if remove_socket_file(&action.daemon.socket_path) {
                    stopped.push((socket_path.clone(), "removed stale socket file".to_string()));
                } else {
                    failed.push((
                        socket_path.clone(),
                        "could not remove socket file".to_string(),
                    ));
                }
            }
            ReapActionKind::Kill => {
                if probe_daemon(&action.daemon.socket_path).reachable {
                    apply_stop(
                        stop_background_service(
                            &action.daemon.socket_path,
                            pid,
                            &mut handled_pids,
                            force,
                        ),
                        &socket_path,
                        &mut stopped,
                        &mut failed,
                    );
                } else if let Some(pid) = pid.filter(|pid| {
                    is_daemon_process_listening(*pid, &action.daemon.socket_path, root)
                }) {
                    apply_stop(
                        verified_force_kill(
                            pid,
                            &action.daemon.socket_path,
                            format!("killed unreachable background service (pid {pid})"),
                            &mut handled_pids,
                        ),
                        &socket_path,
                        &mut stopped,
                        &mut failed,
                    );
                } else {
                    remove_socket_file(&action.daemon.socket_path);
                    stopped.push((
                        socket_path.clone(),
                        "background service already stopped".to_string(),
                    ));
                }
            }
            ReapActionKind::Shutdown => {
                apply_stop(
                    stop_background_service(
                        &action.daemon.socket_path,
                        pid,
                        &mut handled_pids,
                        force,
                    ),
                    &socket_path,
                    &mut stopped,
                    &mut failed,
                );
            }
        }
        if force && action.kind != ReapActionKind::Skip {
            for reason in force_stop_tracked_workers(&action.daemon.socket_path, &root.agent_dir) {
                failed.push((socket_path.clone(), reason));
            }
        }
    }

    if force {
        terminate_verified_residuals(root, &mut stopped, &mut failed, &handled_pids);
    }

    if json {
        println!("{}", shutdown_report_json(&stopped, &failed));
        return i32::from(!failed.is_empty());
    }
    print_shutdown_report(&stopped, &failed);
    i32::from(!failed.is_empty())
}

fn apply_stop(
    outcome: StopOutcome,
    socket_path: &str,
    stopped: &mut Vec<(String, String)>,
    failed: &mut Vec<(String, String)>,
) {
    match outcome {
        StopOutcome::Reaped(action) => stopped.push((socket_path.to_string(), action)),
        StopOutcome::Skipped(reason) => failed.push((socket_path.to_string(), reason)),
    }
}

fn stop_background_service(
    socket_path: &Path,
    pid: Option<u32>,
    handled_pids: &mut std::collections::HashSet<u32>,
    force: bool,
) -> StopOutcome {
    if shutdown_daemon(socket_path, force) {
        if let Some(pid) = pid {
            handled_pids.insert(pid);
        }
        return StopOutcome::Reaped(format!(
            "stopped background service{}",
            pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
        ));
    }
    if !probe_daemon(socket_path).reachable {
        remove_socket_file(socket_path);
        return StopOutcome::Reaped("background service already stopped".to_string());
    }
    let Some(pid) = pid else {
        return StopOutcome::Skipped("still listening but no pid to kill".to_string());
    };
    if !force {
        return StopOutcome::Skipped("did not stop gracefully; retry with --force".to_string());
    }
    verified_force_kill(
        pid,
        socket_path,
        format!("force-killed unresponsive background service (pid {pid})"),
        handled_pids,
    )
}

fn verified_force_kill(
    pid: u32,
    socket_path: &Path,
    success_action: String,
    handled_pids: &mut std::collections::HashSet<u32>,
) -> StopOutcome {
    if !force_kill_daemon(pid) {
        return StopOutcome::Skipped(format!(
            "could not safely stop daemon (pid {pid}); it survived SIGKILL"
        ));
    }
    handled_pids.insert(pid);
    remove_socket_file(socket_path);
    StopOutcome::Reaped(success_action)
}

fn shutdown_daemon(socket_path: &Path, force: bool) -> bool {
    let Ok(mut client) = crate::daemon_client::DaemonClient::connect_probe(socket_path) else {
        return false;
    };
    let shutdown = DaemonCommand::Shutdown {
        id: None,
        force: Some(force),
        rest: serde_json::Map::default(),
    };
    let _ = client.request_with_timeout(shutdown, 1_500);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if !probe_daemon(socket_path).reachable {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

pub(crate) fn prompt_yes_no(message: &str) -> bool {
    use std::io::Write as _;
    print!("{message} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    let normalized = answer.trim().to_ascii_lowercase();
    normalized == "y" || normalized == "yes"
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ActionEntry {
    socket_path: String,
    action: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReasonEntry {
    socket_path: String,
    reason: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReapReport {
    reaped: Vec<ActionEntry>,
    skipped: Vec<ReasonEntry>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShutdownReport {
    stopped: Vec<ActionEntry>,
    failed: Vec<ReasonEntry>,
}

fn action_entries(rows: &[(String, String)]) -> Vec<ActionEntry> {
    rows.iter()
        .map(|(socket_path, action)| ActionEntry {
            socket_path: socket_path.clone(),
            action: action.clone(),
        })
        .collect()
}

fn reason_entries(rows: &[(String, String)]) -> Vec<ReasonEntry> {
    rows.iter()
        .map(|(socket_path, reason)| ReasonEntry {
            socket_path: socket_path.clone(),
            reason: reason.clone(),
        })
        .collect()
}

fn reap_report_json(reaped: &[(String, String)], skipped: &[(String, String)]) -> String {
    serde_json::to_string_pretty(&ReapReport {
        reaped: action_entries(reaped),
        skipped: reason_entries(skipped),
    })
    .unwrap_or_default()
}

fn shutdown_report_json(stopped: &[(String, String)], failed: &[(String, String)]) -> String {
    serde_json::to_string_pretty(&ShutdownReport {
        stopped: action_entries(stopped),
        failed: reason_entries(failed),
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_force_kill_reports_confirmed_death_and_removes_the_socket() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let socket_path = tmp.path().join("daemon.sock");
        std::fs::write(&socket_path, b"").expect("create the socket file");
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn a sleep child");
        let pid = child.id();
        let mut handled_pids = std::collections::HashSet::new();

        let outcome = verified_force_kill(
            pid,
            &socket_path,
            "killed unreachable background service".to_string(),
            &mut handled_pids,
        );

        match outcome {
            StopOutcome::Reaped(action) => {
                assert_eq!(action, "killed unreachable background service");
            }
            StopOutcome::Skipped(reason) => panic!("expected a reaped outcome, got {reason}"),
        }
        assert!(handled_pids.contains(&pid));
        assert!(
            !socket_path.exists(),
            "a confirmed death removes the socket file"
        );
        let _ = child.wait();
    }

    #[test]
    fn shutdown_report_json_pins_the_failure_shape() {
        let report = serde_json::from_str::<serde_json::Value>(&shutdown_report_json(
            &[],
            &[(
                "/tmp/r6-shape.sock".to_string(),
                "could not safely stop daemon (pid 4242); it survived SIGKILL".to_string(),
            )],
        ))
        .expect("well-formed JSON");
        assert_eq!(
            report,
            serde_json::json!({
                "stopped": [],
                "failed": [
                    {
                        "socketPath": "/tmp/r6-shape.sock",
                        "reason": "could not safely stop daemon (pid 4242); it survived SIGKILL"
                    }
                ]
            })
        );
    }
}
