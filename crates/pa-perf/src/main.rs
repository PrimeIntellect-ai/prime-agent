use std::path::PathBuf;

use clap::{Parser, Subcommand};
use pa_perf::bench::{BenchOptions, RunOptions, Scenario};
use pa_perf::corpus::{self, CacheMode, CorpusOptions, Profile};
use pa_perf::report::{self, Baseline};

#[derive(Parser)]
#[command(name = "pa-perf", about = "prime-agent performance tooling", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Corpus(CorpusArgs),
    Bench(BenchArgs),
    Run(RunArgs),
    Report(ReportArgs),
}

#[derive(clap::Args)]
struct CorpusArgs {
    #[arg(long, value_enum, default_value_t = Profile::Small)]
    profile: Profile,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 7)]
    seed: u64,
    #[arg(long)]
    sessions: Option<usize>,
    #[arg(long)]
    rows: Option<usize>,
    #[arg(long)]
    child_rows: Option<usize>,
    #[arg(long)]
    huge_rows: Option<usize>,
    #[arg(long)]
    fanout: Option<usize>,
    #[arg(long)]
    depth: Option<u32>,
    #[arg(long)]
    tree_parents: Option<usize>,
    #[arg(long)]
    wide_children: Option<usize>,
    #[arg(long)]
    archive: Option<usize>,
    #[arg(long)]
    cwd_files: Option<usize>,
    #[arg(long, default_value_t = true)]
    artifacts: bool,
    #[arg(long, value_enum, default_value_t = CacheMode::Cold)]
    cache: CacheMode,
}

#[derive(clap::Args)]
struct BenchArgs {
    #[arg(long, default_value = "target/release/prime-agent")]
    binary: PathBuf,
    #[arg(long)]
    corpus: PathBuf,
    #[arg(long, value_enum)]
    scenario: Scenario,
    #[arg(long, default_value_t = 10)]
    runs: usize,
    #[arg(long)]
    json: PathBuf,
    #[arg(long, default_value_t = 180)]
    liveness_secs: u64,
}

#[derive(clap::Args)]
struct RunArgs {
    #[arg(long, default_value = "target/release/prime-agent")]
    binary: PathBuf,
    #[arg(long, value_enum, default_value_t = Profile::Small)]
    profile: Profile,
    #[arg(long, default_value = "target/perf")]
    out: PathBuf,
    #[arg(long, default_value_t = 7)]
    seed: u64,
    #[arg(long, default_value_t = 10)]
    runs: usize,
    #[arg(long, default_value_t = 180)]
    liveness_secs: u64,
}

#[derive(clap::Args)]
struct ReportArgs {
    #[arg(long, num_args = 1..)]
    results: Vec<PathBuf>,
    #[arg(long, default_value = "crates/pa-perf/baseline.json")]
    baseline: PathBuf,
    #[arg(long)]
    markdown: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Corpus(args) => corpus_command(args),
        Command::Bench(args) => bench_command(args),
        Command::Run(args) => run_command(args),
        Command::Report(args) => report_command(args),
    }
}

fn corpus_command(args: CorpusArgs) -> anyhow::Result<()> {
    let mut options = CorpusOptions {
        out: args.out.clone(),
        ..args.profile.defaults()
    };
    options.seed = args.seed;
    if let Some(value) = args.sessions {
        options.sessions = value;
    }
    if let Some(value) = args.rows {
        options.rows = value;
    }
    if let Some(value) = args.child_rows {
        options.child_rows = value;
    }
    if let Some(value) = args.huge_rows {
        options.huge_rows = value;
    }
    if let Some(value) = args.fanout {
        options.fanout = value;
    }
    if let Some(value) = args.depth {
        options.depth = value;
    }
    if let Some(value) = args.tree_parents {
        options.tree_parents = value;
    }
    if let Some(value) = args.wide_children {
        options.wide_children = value;
    }
    if let Some(value) = args.archive {
        options.archive = value;
    }
    if let Some(value) = args.cwd_files {
        options.cwd_files = value;
    }
    options.artifacts = args.artifacts;
    options.cache = args.cache;
    let manifest = corpus::generate(&options)?;
    println!(
        "corpus: profile={} sessions={} rows={} total_rows={} child_sessions={} archive={} cache={}",
        report::profile_key(options.profile),
        manifest.counts.sessions,
        options.rows,
        manifest.counts.total_rows,
        manifest.counts.child_sessions,
        manifest.counts.archive,
        report::profile_key_cache(options.cache),
    );
    println!("huge needle: {}", manifest.markers.huge.needle);
    println!("manifest: {}", manifest.paths.manifest_file.display());
    Ok(())
}

fn bench_command(args: BenchArgs) -> anyhow::Result<()> {
    let options = BenchOptions {
        binary: args.binary,
        corpus: args.corpus,
        scenario: args.scenario,
        runs: args.runs,
        json: args.json,
        liveness_secs: args.liveness_secs,
    };
    let result = pa_perf::bench::run(&options)?;
    println!(
        "scenario={} profile={} median={:.1}ms p95={:.1}ms runs={}",
        report::key_of(result.scenario),
        result.profile,
        result.median_ms,
        result.p95_ms,
        result.runs,
    );
    Ok(())
}

fn run_command(args: RunArgs) -> anyhow::Result<()> {
    let options = RunOptions {
        binary: args.binary,
        profile: args.profile,
        out: args.out,
        seed: args.seed,
        runs: args.runs,
        liveness_secs: args.liveness_secs,
    };
    pa_perf::bench::run_suite(&options)?;
    Ok(())
}

fn report_command(args: ReportArgs) -> anyhow::Result<()> {
    let mut results = Vec::new();
    for path in &args.results {
        let result: pa_perf::bench::BenchResult =
            serde_json::from_str(&std::fs::read_to_string(path)?)?;
        results.push(result);
    }
    let baseline: Baseline = serde_json::from_str(&std::fs::read_to_string(&args.baseline)?)?;
    let report = report::report(&results, &baseline);
    match &args.markdown {
        Some(path) => std::fs::write(path, &report.markdown)?,
        None => println!("{}", report.markdown),
    }
    if report.regressions.is_empty() {
        println!("no >2x regressions against the baseline");
        Ok(())
    } else {
        anyhow::bail!("regressions over 2x: {}", report.regressions.join(", "));
    }
}
