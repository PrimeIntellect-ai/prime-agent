#![allow(clippy::large_futures, clippy::too_many_lines)]

use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(PathBuf::from)
        .expect("worktree root")
}

fn workflow_yaml() -> (serde_yaml::Value, serde_yaml::Value) {
    let text = fs::read_to_string(repo_root().join(".github/workflows/windows-runtime-triage.yml"))
        .expect("read .github/workflows/windows-runtime-triage.yml");
    let workflow: serde_yaml::Value =
        serde_yaml::from_str(&text).expect("windows-runtime-triage.yml parses as YAML");
    let triggers = workflow
        .get("on")
        .or_else(|| workflow.get("true"))
        .cloned()
        .expect("the workflow declares its triggers");
    (workflow, triggers)
}

fn job(workflow: &serde_yaml::Value, name: &str) -> serde_yaml::Value {
    workflow
        .get("jobs")
        .and_then(|jobs| jobs.get(name))
        .cloned()
        .unwrap_or_else(|| panic!("the workflow carries the {name:?} job"))
}

fn step_runs(job: &serde_yaml::Value) -> Vec<String> {
    job.get("steps")
        .and_then(serde_yaml::Value::as_sequence)
        .map(|steps| {
            steps
                .iter()
                .map(|step| {
                    step.get("run")
                        .and_then(serde_yaml::Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default()
}

const SCENARIO_TESTS: [&str; 3] = [
    "tui_reopen_renders_the_old_history",
    "subagent_session_stays_a_distinct_store_entry",
    "agent_message_rows_dump_their_glyphs",
];

#[test]
fn the_battery_source_defines_the_three_scenarios() {
    let battery =
        fs::read_to_string(repo_root().join("crates/pa-cli/tests/windows_runtime_triage_e2e.rs"))
            .expect("read the battery source");
    for scenario in SCENARIO_TESTS {
        assert!(
            battery.contains(&format!("async fn {scenario}")),
            "the battery defines the {scenario} test"
        );
    }
    assert!(
        !battery.contains("#![cfg(unix)]"),
        "the battery is the Windows surface: a whole-file unix gate would skip it on windows"
    );
}

#[test]
fn the_pr_wave_runs_on_windows_touched_paths() {
    let (_, triggers) = workflow_yaml();
    let pull_request = triggers
        .get("pull_request")
        .expect("the workflow carries the pull_request trigger");
    let branches = pull_request
        .get("branches")
        .and_then(serde_yaml::Value::as_sequence)
        .expect("the pull_request trigger names its branches");
    assert!(
        branches
            .iter()
            .any(|branch| branch.as_str() == Some("main")),
        "the PR wave gates main: {branches:?}"
    );
    let paths = pull_request
        .get("paths")
        .and_then(serde_yaml::Value::as_sequence)
        .expect("the pull_request trigger carries a Windows-touched paths filter");
    let paths: Vec<&str> = paths.iter().filter_map(serde_yaml::Value::as_str).collect();
    assert!(
        paths.contains(&"crates/**"),
        "every crate-source PR is Windows-touched: {paths:?}"
    );
    assert!(
        paths
            .iter()
            .any(|path| path.ends_with("windows-runtime-triage.yml")),
        "workflow edits re-run the workflow: {paths:?}"
    );
    assert!(
        paths.contains(&"install.ps1"),
        "the Windows installer is Windows-touched: {paths:?}"
    );
}

#[test]
fn the_nightly_wave_runs_on_main() {
    let (_, triggers) = workflow_yaml();
    let schedule = triggers
        .get("schedule")
        .and_then(serde_yaml::Value::as_sequence)
        .expect("the workflow carries the nightly schedule");
    assert!(
        schedule.iter().any(|entry| entry.get("cron").is_some()),
        "a nightly cron entry exists: {schedule:?}"
    );
}

#[test]
fn the_dispatch_loop_stays_available() {
    let (_, triggers) = workflow_yaml();
    assert!(
        triggers.get("workflow_dispatch").is_some(),
        "the on-demand triage dispatch stays (the fast fix->push->dispatch loop)"
    );
}

#[test]
fn the_tui_battery_job_boots_the_binary_and_dumps_the_panes() {
    let (workflow, _) = workflow_yaml();
    let job = job(&workflow, "windows-runtime-tui-battery");

    let runs_on = job
        .get("runs-on")
        .and_then(serde_yaml::Value::as_str)
        .expect("the job pins its runner");
    assert_eq!(
        runs_on, "windows-2022",
        "the battery runs on the pinned image, not the mutable label"
    );

    let needs = job
        .get("needs")
        .map(|needs| match needs {
            serde_yaml::Value::Sequence(entries) => entries
                .iter()
                .filter_map(serde_yaml::Value::as_str)
                .collect::<Vec<_>>(),
            serde_yaml::Value::String(single) => vec![single.as_str()],
            _ => Vec::new(),
        })
        .unwrap_or_default();
    assert!(
        needs.contains(&"trust"),
        "the battery job needs the trust gate: {needs:?}"
    );
    let condition = job
        .get("if")
        .and_then(serde_yaml::Value::as_str)
        .expect("the job gates itself on the trust verdict");
    assert!(
        condition.contains("outputs.allowed == 'true'"),
        "the job runs only for allowed authors: {condition}"
    );
    assert!(
        condition.contains("draft"),
        "draft PRs do not bill the runner: {condition}"
    );

    let runs = step_runs(&job);
    let build = runs
        .iter()
        .find(|run| run.contains("cargo build --locked -p pa-cli --bin prime-agent"))
        .expect("the job builds the freshly-built binary");
    assert!(
        build.contains("--target x86_64-pc-windows-msvc")
            || build.contains("-p pa-cli --bin prime-agent"),
        "the build step names the binary: {build}"
    );

    runs.iter()
        .find(|run| run.contains("cargo test --locked -p pa-types --lib console"))
        .expect("the job runs the pa-types console battery on the runner");

    let battery = runs
        .iter()
        .find(|run| run.contains("--test windows_runtime_triage_e2e"))
        .expect("the job runs the windows_runtime_triage_e2e battery");
    assert!(
        battery.contains("cargo test --locked -p pa-cli"),
        "the battery runs locked: {battery}"
    );
    assert!(
        battery.contains("WINDOWS_RUNTIME_TRIAGE_DUMP_DIR"),
        "the battery writes its pane dumps to the artifact dir: {battery}"
    );

    let steps = job
        .get("steps")
        .and_then(serde_yaml::Value::as_sequence)
        .expect("the job carries steps");
    let upload = steps
        .iter()
        .find(|step| {
            step.get("uses")
                .and_then(serde_yaml::Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/upload-artifact"))
        })
        .expect("the job uploads the pane dumps");
    let upload_if = upload
        .get("if")
        .and_then(serde_yaml::Value::as_str)
        .expect("the upload step carries its condition");
    assert!(
        upload_if.contains("always()"),
        "the dumps upload on red runs too: {upload_if}"
    );
    let upload_name = upload
        .get("with")
        .and_then(|with| with.get("name"))
        .and_then(serde_yaml::Value::as_str)
        .expect("the upload names its artifact");
    assert!(
        upload_name.starts_with("windows-tui-dumps-"),
        "the artifact is the windows-tui-dumps set: {upload_name}"
    );
    let upload_path = upload
        .get("with")
        .and_then(|with| with.get("path"))
        .and_then(serde_yaml::Value::as_str)
        .expect("the upload names its path");
    assert!(
        upload_path.contains("win-tui-dumps"),
        "the upload carries the dump dir: {upload_path}"
    );
}

#[test]
fn the_deep_battery_stays_off_the_pr_wave() {
    let (workflow, _) = workflow_yaml();
    let job = job(&workflow, "windows-battery");
    let condition = job
        .get("if")
        .and_then(serde_yaml::Value::as_str)
        .expect("the deep battery job keeps its dispatch/nightly gating");
    assert!(
        condition.contains("github.event_name != 'pull_request'"),
        "the deep battery (the multi-hour debug loop) must not bill on every PR: {condition}"
    );
}
