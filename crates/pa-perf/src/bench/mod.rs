use std::path::PathBuf;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Scenario {
    ColdStart,
    ColdReady,
    WarmStart,
    WarmReady,
    AgentsView,
    AgentsViewWarm,
    OpenSession,
    SessionSwitch,
    AtCompletion,
    TranscriptPaging,
    TranscriptTop,
    IdleCost,
}

#[derive(Debug, Clone)]
pub struct BenchOptions {
    pub binary: PathBuf,
    pub corpus: PathBuf,
    pub scenario: Scenario,
    pub runs: usize,
    pub json: PathBuf,
    pub liveness_secs: u64,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub binary: PathBuf,
    pub profile: crate::corpus::Profile,
    pub out: PathBuf,
    pub seed: u64,
    pub runs: usize,
    pub liveness_secs: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BenchResult {
    pub schema: u32,
    pub scenario: Scenario,
    pub profile: String,
    pub runs: usize,
    pub samples_ms: Vec<f64>,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub needle: String,
    pub binary: String,
    pub corpus: BenchCorpus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_paint: Option<Series>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_gap: Option<Series>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wakeups: Option<Vec<u64>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Series {
    pub samples_ms: Vec<f64>,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BenchCorpus {
    pub root: PathBuf,
    pub sessions: usize,
    pub total_rows: usize,
    pub child_sessions: usize,
    pub archive: usize,
}

/// # Errors
///
/// Propagates spawn, needle-timeout, daemon, and IO failures; errors
/// immediately on non-unix platforms.
#[cfg(unix)]
pub fn run(options: &BenchOptions) -> anyhow::Result<BenchResult> {
    runner::run(options)
}

/// # Errors
///
/// Propagates corpus-generation, spawn, needle-timeout, daemon, and IO
/// failures; errors immediately on non-unix platforms.
#[cfg(unix)]
pub fn run_suite(options: &RunOptions) -> anyhow::Result<Vec<BenchResult>> {
    runner::run_suite(options)
}

#[cfg(not(unix))]
pub fn run(_options: &BenchOptions) -> anyhow::Result<BenchResult> {
    anyhow::bail!("the bench harness is unix-only")
}

#[cfg(not(unix))]
pub fn run_suite(_options: &RunOptions) -> anyhow::Result<Vec<BenchResult>> {
    anyhow::bail!("the bench harness is unix-only")
}

#[cfg(unix)]
mod pty;
#[cfg(unix)]
mod runner;
