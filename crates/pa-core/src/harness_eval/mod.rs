//! Held-out evaluation suites for the continual harness.
//!
//! A suite is a JSON document listing tasks with a prompt and an objective
//! verifier command. Running a suite scores a [`crate::refinement::HarnessState`]
//! by staging that state into an isolated agent directory and running each task
//! through a headless `prime-agent` session. The refinement gate compares the
//! baseline state against the candidate state and rejects regressions.

pub mod gate;
pub mod history;
pub mod runner;
pub mod suite;

#[cfg(test)]
mod tests;

pub use gate::{
    compare_no_regression, evaluate_gate, gate_config, GateConfig, GateOutcome, GateRequest,
    GateVerdict,
};
pub use history::{
    append_eval_history, eval_history_path, generate_eval_id, load_eval_history, EvalHistoryRecord,
    EvalRunReport, EvalTaskResult,
};
pub use runner::{
    run_suite, AgentRunOutcome, AgentTaskRunner, EvalTaskContext, ProcessTaskRunner,
    SuiteRunRequest,
};
pub use suite::{
    harness_state_fingerprint, load_suite, suite_fingerprint, suite_summary, validate_suite,
    EvalSuite, EvalTask, LoadedSuite, DEFAULT_TASK_TIMEOUT_SECS, SUITE_FILE_NAME, SUITE_VERSION,
};
