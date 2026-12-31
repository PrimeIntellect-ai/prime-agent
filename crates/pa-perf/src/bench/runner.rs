//! The scenario runner: pty harness, daemon lifecycle, per-run corpus
//! restore, and the scenario mechanics. Unix-only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;

use crate::bench::{BenchCorpus, BenchOptions, BenchResult, RunOptions, Scenario, Series};
use crate::corpus::{self, CacheMode, CorpusOptions, Manifest, Profile};

use self::launch::launch;
use super::pty::PtyChild;

mod launch;
mod scenarios;

/// Few enough pages to stay inside the attach tail (TUI-local scrolling).
const PAGES: usize = 20;

const IDLE_WINDOW: Duration = Duration::from_secs(30);

/// One run's measurements (transcript-paging settles once per page).
#[derive(Debug, Default)]
struct Measured {
    settled: Vec<f64>,
    first_paint: Option<f64>,
    worst_gap: Option<f64>,
    wakeups: Option<u64>,
}

impl Measured {
    fn single(mark: Mark) -> Self {
        Self {
            settled: vec![mark.ms],
            worst_gap: Some(mark.gap_ms),
            ..Self::default()
        }
    }
}

/// A trigger -> mark interval and its longest no-output gap.
#[derive(Debug, Clone, Copy)]
struct Mark {
    ms: f64,
    gap_ms: f64,
}

impl Mark {
    fn since(child: &PtyChild, started: Instant) -> Self {
        Self {
            ms: millis(started.elapsed()),
            gap_ms: millis(child.longest_gap_since(started)),
        }
    }
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// One bench run's anchored paths.
struct RunCtx {
    binary: PathBuf,
    manifest: Manifest,
    corpus_root: PathBuf,
    project_dir: PathBuf,
    agent_dir: PathBuf,
    liveness: Duration,
}

impl RunCtx {
    /// The manifest's agent dir paths, from the corpus at `root`.
    fn load(binary: &Path, corpus_root: &Path, liveness: Duration) -> anyhow::Result<Self> {
        let manifest_path = corpus_root.join("corpus.json");
        let manifest: Manifest = serde_json::from_str(
            &std::fs::read_to_string(&manifest_path)
                .with_context(|| format!("read {}", manifest_path.display()))?,
        )
        .with_context(|| format!("parse {}", manifest_path.display()))?;
        Ok(Self {
            // Spawns run in the generated project directory. Resolve the
            // caller's path before changing cwd (including `make perf`).
            binary: binary
                .canonicalize()
                .with_context(|| format!("resolve benchmark binary {}", binary.display()))?,
            project_dir: manifest.paths.project_dir.clone(),
            agent_dir: manifest.paths.agent_dir.clone(),
            corpus_root: corpus_root
                .canonicalize()
                .with_context(|| format!("resolve corpus root {}", corpus_root.display()))?,
            manifest,
            liveness,
        })
    }
}
// The single-scenario entry (`pa-perf bench`): one scenario over the given
// corpus — the debugging/investigation path.

/// Run one scenario `options.runs` times (plus one discarded warm-up), then
/// write the result JSON.
///
/// # Errors
///
/// Propagates spawn, needle-timeout, daemon, and IO failures.
pub(super) fn run(options: &BenchOptions) -> anyhow::Result<BenchResult> {
    anyhow::ensure!(options.runs > 0, "sampled runs must be positive");
    let ctx = RunCtx::load(
        &options.binary,
        &options.corpus,
        Duration::from_secs(options.liveness_secs),
    )?;
    let runs = sample_runs(&ctx, options.runs, |index| {
        Ok(launch(&ctx, options.scenario, index)?.0)
    })?;
    let result = build_result(&ctx, options.scenario, runs);
    write_result(&result, &options.json)?;
    Ok(result)
}

/// Restore the manifest baseline before every standalone launch, including
/// its discarded warm-up. The scenario callback keeps this loop testable
/// with filesystem mutations instead of running the product.
fn sample_runs(
    ctx: &RunCtx,
    runs: usize,
    mut scenario: impl FnMut(usize) -> anyhow::Result<Measured>,
) -> anyhow::Result<Vec<Measured>> {
    let mut measured = Vec::with_capacity(runs);
    let total = runs + 1;
    for index in 0..total {
        restore(ctx)?;
        let started = Instant::now();
        let outcome = scenario(index);
        if index == 0 {
            outcome?;
            continue;
        }
        let run = outcome.context("a sampled run failed")?;
        println!(
            "run {index}/{runs}: {:.1?}ms (wall {:.1}s)",
            run.settled,
            started.elapsed().as_secs_f32()
        );
        measured.push(run);
    }
    Ok(measured)
}
// The whole-suite driver (`pa-perf run`): generates the cold and warm
// corpora and runs every scenario on the corpus state it needs.

/// Run the full scenario schedule on freshly generated corpora, writing one
/// result JSON per scenario under `<out>/results/`.
///
/// # Errors
///
/// Propagates corpus-generation, spawn, needle-timeout, daemon, and IO
/// failures.
pub(super) fn run_suite(options: &RunOptions) -> anyhow::Result<Vec<BenchResult>> {
    anyhow::ensure!(options.runs > 0, "sampled runs must be positive");
    let liveness = Duration::from_secs(options.liveness_secs);
    let knobs = || CorpusOptions {
        seed: options.seed,
        ..options.profile.defaults()
    };
    println!("=== generating the cold corpus");
    corpus::regenerate_for_suite(&CorpusOptions {
        out: options.out.join("corpus-cold"),
        ..knobs()
    })?;
    println!("=== generating the warm corpus");
    corpus::regenerate_for_suite(&CorpusOptions {
        out: options.out.join("corpus-warm"),
        cache: CacheMode::Warm,
        ..knobs()
    })?;
    let cold_ctx = RunCtx::load(&options.binary, &options.out.join("corpus-cold"), liveness)?;
    let warm_ctx = RunCtx::load(&options.binary, &options.out.join("corpus-warm"), liveness)?;

    let mut samples: BTreeMap<Scenario, Vec<Measured>> = BTreeMap::new();
    // Each scenario's share of the suite's wall time (the CI budget).
    let mut wall: BTreeMap<Scenario, Duration> = BTreeMap::new();
    let total = options.runs + 1;
    for index in 0..total {
        let started = Instant::now();
        // The schedule: cold scenarios on the cold corpus, warm-* on the
        // warm corpus. `launch_cold`/`launch_warm` below run one scenario
        // per launch; the cold-start/cold-ready (and warm-*) pairs share
        // one launch each.
        restore(&cold_ctx)?;
        let (start, launched) = launch(&cold_ctx, Scenario::ColdStart, index)?;
        let ready = launched.ready.context("the cold launch never attached")?;
        push(&mut samples, index, Scenario::ColdStart, start);
        push(
            &mut samples,
            index,
            Scenario::ColdReady,
            Measured::single(ready),
        );
        for scenario in [
            Scenario::AgentsView,
            Scenario::AgentsViewWarm,
            Scenario::OpenSession,
            Scenario::SessionSwitch,
            Scenario::AtCompletion,
            Scenario::TranscriptPaging,
            Scenario::TranscriptTop,
        ] {
            let launched = Instant::now();
            restore(&cold_ctx)?;
            let (measured, _) = launch(&cold_ctx, scenario, index)?;
            push(&mut samples, index, scenario, measured);
            *wall.entry(scenario).or_default() += launched.elapsed();
        }
        restore(&warm_ctx)?;
        let (start, launched) = launch(&warm_ctx, Scenario::WarmStart, index)?;
        let ready = launched.ready.context("the warm launch never attached")?;
        push(&mut samples, index, Scenario::WarmStart, start);
        push(
            &mut samples,
            index,
            Scenario::WarmReady,
            Measured::single(ready),
        );
        println!(
            "run {index}/{} complete ({:.1}s)",
            options.runs,
            started.elapsed().as_secs_f32()
        );
    }
    // One idle window per suite on one profile: an idle ready session's
    // cost is per process, not per corpus size, so one leg pays the window.
    if options.profile == Profile::Medium {
        if cfg!(target_os = "linux") {
            let launched = Instant::now();
            restore(&cold_ctx)?;
            let (measured, _) = launch(&cold_ctx, Scenario::IdleCost, total)?;
            samples.insert(Scenario::IdleCost, vec![measured]);
            wall.insert(Scenario::IdleCost, launched.elapsed());
        } else {
            println!("idle-cost skipped: it reads /proc (Linux-only)");
        }
    }
    for (scenario, spent) in &wall {
        println!(
            "wall {}: {:.1}s",
            crate::report::key_of(*scenario),
            spent.as_secs_f32()
        );
    }

    let results_dir = options.out.join("results");
    std::fs::create_dir_all(&results_dir)?;
    let mut results = Vec::new();
    for (scenario, runs) in samples {
        let expected = if scenario == Scenario::IdleCost {
            1
        } else {
            options.runs
        };
        if runs.len() != expected {
            anyhow::bail!(
                "{scenario:?} collected {} runs, expected {expected}",
                runs.len(),
            );
        }
        let ctx = corpus_for(scenario, &cold_ctx, &warm_ctx);
        let result = build_result(ctx, scenario, runs);
        let name = crate::report::key_of(scenario);
        // Per-profile unique names: the CI legs merge their artifacts into
        // one results dir, and same-named files would overwrite each other.
        let profile = crate::report::profile_key(options.profile);
        write_result(&result, &results_dir.join(format!("{profile}-{name}.json")))?;
        println!(
            "scenario={name} profile={} median={:.1}ms p95={:.1}ms",
            crate::report::profile_key(options.profile),
            result.median_ms,
            result.p95_ms
        );
        results.push(result);
    }
    Ok(results)
}

/// Keep result provenance paired with the corpus used by the schedule.
fn corpus_for<'a>(scenario: Scenario, cold: &'a RunCtx, warm: &'a RunCtx) -> &'a RunCtx {
    match scenario {
        Scenario::WarmStart | Scenario::WarmReady => warm,
        Scenario::ColdStart
        | Scenario::ColdReady
        | Scenario::AgentsView
        | Scenario::AgentsViewWarm
        | Scenario::OpenSession
        | Scenario::SessionSwitch
        | Scenario::AtCompletion
        | Scenario::TranscriptPaging
        | Scenario::TranscriptTop
        | Scenario::IdleCost => cold,
    }
}

/// Push a run unless this is the discarded warm-up run.
fn push(
    samples: &mut BTreeMap<Scenario, Vec<Measured>>,
    index: usize,
    scenario: Scenario,
    measured: Measured,
) {
    if index > 0 {
        samples.entry(scenario).or_default().push(measured);
    }
}
/// Restore the corpus's exact generated state: delete every file under the
/// agent dir that the manifest does not list (the product's new session
/// files, sidecars, logs, leases), then prune the emptied dirs.
fn restore(ctx: &RunCtx) -> anyhow::Result<()> {
    let baseline: std::collections::HashSet<&str> =
        ctx.manifest.files.iter().map(String::as_str).collect();
    let mut dirs = Vec::new();
    let mut stack = vec![ctx.agent_dir.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            // Never follow product-created links outside the owned corpus.
            if entry.file_type()?.is_dir() {
                dirs.push(path.clone());
                stack.push(path);
            } else if !baseline.contains(path.to_string_lossy().as_ref()) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    for dir in dirs.iter().rev() {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

/// The result object for one scenario's runs (settled marks pooled).
fn build_result(ctx: &RunCtx, scenario: Scenario, runs: Vec<Measured>) -> BenchResult {
    let mut samples: Vec<f64> = runs.iter().flat_map(|run| run.settled.clone()).collect();
    samples.sort_by(f64::total_cmp);
    let (median_ms, p95_ms, _) = stats(&samples);
    BenchResult {
        schema: 1,
        scenario,
        profile: crate::report::profile_key(ctx.manifest.profile),
        runs: runs.len(),
        median_ms,
        p95_ms,
        samples_ms: samples,
        needle: needle_of(scenario, ctx),
        binary: ctx.binary.display().to_string(),
        corpus: BenchCorpus {
            root: ctx.corpus_root.clone(),
            sessions: ctx.manifest.counts.sessions,
            total_rows: ctx.manifest.counts.total_rows,
            child_sessions: ctx.manifest.counts.child_sessions,
            archive: ctx.manifest.counts.archive,
        },
        first_paint: series(runs.iter().map(|run| run.first_paint).collect()),
        worst_gap: series(runs.iter().map(|run| run.worst_gap).collect()),
        wakeups: runs.iter().map(|run| run.wakeups).collect(),
    }
}

/// The series when every run measured it.
fn series(samples: Option<Vec<f64>>) -> Option<Series> {
    let mut samples = samples?;
    samples.sort_by(f64::total_cmp);
    let (median_ms, p95_ms, max_ms) = stats(&samples);
    Some(Series {
        samples_ms: samples,
        median_ms,
        p95_ms,
        max_ms,
    })
}

/// Median, p95, and max over the samples.
fn stats(samples: &[f64]) -> (f64, f64, f64) {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let median = if sorted.len() % 2 == 1 {
        sorted[sorted.len() / 2]
    } else {
        (sorted[sorted.len() / 2 - 1] + sorted[sorted.len() / 2]) / 2.0
    };
    let p95_index = ((sorted.len() as f64 - 1.0) * 0.95).ceil() as usize;
    (
        median,
        sorted[p95_index.min(sorted.len() - 1)],
        sorted[sorted.len() - 1],
    )
}

fn needle_of(scenario: Scenario, ctx: &RunCtx) -> String {
    match scenario {
        Scenario::ColdStart | Scenario::WarmStart => {
            "first paint (the brand splash over the empty new session)".to_string()
        }
        Scenario::ColdReady | Scenario::WarmReady => {
            "the attach pill (the tray's session-usage row)".to_string()
        }
        Scenario::AgentsView | Scenario::AgentsViewWarm => format!(
            "the settled roster (Inactive + not-yet-loaded = {})",
            ctx.manifest.markers.roster_inactive + 1
        ),
        Scenario::OpenSession => {
            format!(
                "the huge session marker {}",
                ctx.manifest.markers.huge.needle
            )
        }
        Scenario::SessionSwitch => format!(
            "the enter drill-in to switch-b (its transcript marker {})",
            ctx.manifest.markers.switch_b.needle
        ),
        Scenario::AtCompletion => "the first @ completion menu row".to_string(),
        Scenario::TranscriptPaging => format!(
            "per PageUp ({PAGES} per run) on the huge session: the first frame whose topmost block ordinal is above the previous frame's"
        ),
        Scenario::TranscriptTop => {
            "the top key on the huge session -> the first frame showing its first block (ordinal 0)"
                .to_string()
        }
        Scenario::IdleCost => format!(
            "CPU ms of the owned daemon, its descendants, and the TUI over a {}s idle window after ready",
            IDLE_WINDOW.as_secs()
        ),
    }
}

fn write_result(result: &BenchResult, path: &Path) -> anyhow::Result<()> {
    let json = serde_json::to_string_pretty(result)?;
    std::fs::write(path, json).with_context(|| format!("write {}", path.display()))
}
#[cfg(test)]
mod tests;
