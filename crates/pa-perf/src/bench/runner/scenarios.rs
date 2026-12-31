use std::path::Path;
use std::time::Instant;

use anyhow::Context;

use super::super::pty::PtyChild;
use super::launch::Launch;
use super::{corpus, millis, Mark, Measured, RunCtx, Scenario, IDLE_WINDOW, PAGES};

/// The first paint's needle: the brand splash is the empty chat's header
/// (the corpus settings keep the TUI out of the first-run flow). Pinned
/// empirically against the real binary.
const FIRST_PAINT_NEEDLE: &[u8] = "▗▄▄█▀".as_bytes();

const PAGE_UP: &[u8] = b"\x1b[5~";
/// The product's default `tui.viewport.top` key (shift+alt+up).
const VIEWPORT_TOP: &[u8] = b"\x1b[1;4A";

/// The resume target + first needle per scenario, then the spawn.
pub(super) fn spawn_for_scenario(
    ctx: &RunCtx,
    socket: &Path,
    scenario: Scenario,
    run: usize,
) -> anyhow::Result<Launch> {
    let (resume, first_needle) = match scenario {
        Scenario::OpenSession | Scenario::TranscriptPaging | Scenario::TranscriptTop => (
            Some(ctx.manifest.markers.huge.file.clone()),
            ctx.manifest.markers.huge.needle.as_bytes().to_vec(),
        ),
        Scenario::SessionSwitch => (
            Some(ctx.manifest.markers.switch_a.file.clone()),
            ctx.manifest.markers.switch_a.needle.as_bytes().to_vec(),
        ),
        _ => (None, FIRST_PAINT_NEEDLE.to_vec()),
    };
    let dump = ctx
        .corpus_root
        .join("failed-streams")
        .join(format!("{}-run{run}.bin", crate::report::key_of(scenario)));
    let mut launch = Launch::spawn(ctx, socket, resume.as_deref(), &first_needle, dump)?;
    if matches!(
        scenario,
        Scenario::ColdStart
            | Scenario::WarmStart
            | Scenario::ColdReady
            | Scenario::WarmReady
            | Scenario::IdleCost
    ) {
        launch.wait_ready()?;
    }
    Ok(launch)
}

/// The scenario mechanics after the launch needle; a completed launch
/// never dumps its stream.
pub(super) fn launch_scenario(
    ctx: &RunCtx,
    launch: &mut Launch,
    scenario: Scenario,
    daemon_pid: Option<i32>,
) -> anyhow::Result<Measured> {
    let measured = post_launch(ctx, launch, scenario, daemon_pid)?;
    launch.completed = true;
    Ok(measured)
}

/// The scenario mechanics after the launch needle.
fn post_launch(
    ctx: &RunCtx,
    launch: &mut Launch,
    scenario: Scenario,
    daemon_pid: Option<i32>,
) -> anyhow::Result<Measured> {
    match scenario {
        Scenario::ColdStart | Scenario::WarmStart | Scenario::OpenSession => {
            Ok(Measured::single(launch.first))
        }
        Scenario::AgentsView => agents_view_populate(ctx, &mut launch.child),
        Scenario::AgentsViewWarm => {
            // The first populate warms the daemon's in-process scan cache;
            // the second TUI measures the warm path on the same daemon.
            agents_view_populate(ctx, &mut launch.child)?;
            let socket = launch.socket.clone();
            let dump = ctx
                .corpus_root
                .join("failed-streams")
                .join("agents-view-warm-second.bin");
            let mut second = Launch::spawn(ctx, &socket, None, FIRST_PAINT_NEEDLE, dump)?;
            let measured = agents_view_populate(ctx, &mut second.child)?;
            second.completed = true;
            Ok(measured)
        }
        Scenario::SessionSwitch => switch_to_target_b(ctx, &mut launch.child),
        Scenario::AtCompletion => at_completion(ctx, &mut launch.child),
        Scenario::TranscriptPaging => transcript_paging(ctx, &mut launch.child),
        Scenario::TranscriptTop => transcript_top(ctx, &mut launch.child),
        Scenario::IdleCost => idle::measure(
            &mut launch.child,
            daemon_pid.expect("launch pre-starts the idle-cost daemon"),
        ),
        Scenario::ColdReady | Scenario::WarmReady => {
            Ok(Measured::single(launch.ready.unwrap_or(launch.first)))
        }
    }
}
/// The left-arrow opens the agents view; populate completes when the
/// roster settles (see [`roster_settled`]; the heading count repaints as
/// cell diffs, so the byte stream cannot see it — the screen model does).
/// The count includes the TUI's own fresh session (rendered as one more
/// inactive row).
fn agents_view_populate(ctx: &RunCtx, child: &mut PtyChild) -> anyhow::Result<Measured> {
    let started = Instant::now();
    child.write(b"\x1b[D")?;
    child.wait_screen("the first roster row", started + ctx.liveness, |screen| {
        roster_counts(screen).is_some_and(|(loaded, _)| loaded >= 1)
    })?;
    let first_paint = millis(started.elapsed());
    wait_roster(ctx, child, ctx.manifest.markers.roster_inactive + 1)?;
    Ok(Measured {
        first_paint: Some(first_paint),
        ..Measured::single(Mark::since(child, started))
    })
}

/// The agents view's roster accounting: the `Inactive (N)` heading counts
/// the loaded rows and the `M older sessions not loaded` footer the rest
/// (an unpaged roster has no footer). `None` while no roster is on screen.
fn roster_counts(screen: &str) -> Option<(usize, usize)> {
    let loaded = screen
        .split_once("Inactive (")
        .and_then(|(_, rest)| rest.split_once(')'))
        .and_then(|(number, _)| number.parse::<usize>().ok())?;
    let unloaded = screen
        .lines()
        .find_map(|line| {
            let (number, _) = line.trim_start().split_once(" older sessions not loaded")?;
            number.parse::<usize>().ok()
        })
        .unwrap_or(0);
    Some((loaded, unloaded))
}

/// The first catalog page is settled once the loaded and not-yet-loaded
/// counts account for every expected session.
fn roster_settled(screen: &str, expected: usize) -> bool {
    roster_counts(screen).is_some_and(|(loaded, unloaded)| loaded + unloaded == expected)
}

fn wait_roster(ctx: &RunCtx, child: &mut PtyChild, expected: usize) -> anyhow::Result<Instant> {
    child.wait_screen(
        "the agents view roster",
        Instant::now() + ctx.liveness,
        |screen| roster_settled(screen, expected),
    )
}

pub(super) fn switch_picker_settled(screen: &str, query: &str, row: &str) -> bool {
    let query = query.trim();
    let prompt_matched = screen.lines().any(|line| {
        line.trim_start()
            .strip_prefix('>')
            .is_some_and(|rest| rest.trim() == query)
    });
    let has_section_heading = screen.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("Running (")
            || trimmed.starts_with("Idle (")
            || trimmed.starts_with("Inactive (")
    });
    if !prompt_matched || has_section_heading {
        return false;
    }
    let mut rows = screen
        .lines()
        .filter(|line| line.trim_start().starts_with('\u{2022}'));
    rows.next().is_some_and(|line| line.contains(row)) && rows.next().is_none()
}

/// From the opened session A: open the agents view, uniquely filter to
/// switch-b, and time enter -> B's transcript marker. The `zq` token in
/// switch-b's name matches no other row (no generated text carries the
/// letter z), so Enter always drills THE row. (No first-paint mark: the
/// agents view stays up until B's first chat frame, which already carries
/// the marker.)
fn switch_to_target_b(ctx: &RunCtx, child: &mut PtyChild) -> anyhow::Result<Measured> {
    child.write(b"\x1b[D")?;
    // Wait the settled roster before typing: keys racing the scan flood
    // were the CI-runner failure (the query echoed nothing). The resumed
    // session A renders as one IDLE row, so the settled roster counts the
    // remaining sessions.
    wait_roster(ctx, child, ctx.manifest.markers.roster_inactive - 1)?;
    child.write(ctx.manifest.markers.switch_query.as_bytes())?;
    child.wait_screen(
        "the switch-b picker row",
        Instant::now() + ctx.liveness,
        |screen| {
            switch_picker_settled(
                screen,
                &ctx.manifest.markers.switch_query,
                &ctx.manifest.markers.switch_row,
            )
        },
    )?;
    let mark = child.mark();
    let started = Instant::now();
    child.write(b"\r")?;
    child.wait_from(
        mark,
        ctx.manifest.markers.switch_b.needle.as_bytes(),
        "the switch-b transcript",
        Instant::now() + ctx.liveness,
    )?;
    Ok(Measured::single(Mark::since(child, started)))
}

/// The `@` completion: the trigger is the `@` keystroke alone; the needle
/// is the first painted completion menu row (the menu lists the project
/// tree's entries — `src/` is a top-level dir of the generated project
/// that the pre-menu screen never contains).
fn at_completion(ctx: &RunCtx, child: &mut PtyChild) -> anyhow::Result<Measured> {
    let started = Instant::now();
    child.write(b"@")?;
    // The menu lists the project tree's entries — `src/` is a top-level
    // dir of the generated project that the pre-menu screen never contains
    // (the visible first rows are dirs, not the .rs files).
    child.wait_screen_contains(
        "src/",
        "the completion menu row",
        Instant::now() + ctx.liveness,
    )?;
    Ok(Measured::single(Mark::since(child, started)))
}

/// From the resumed tail: PAGES PageUps, each timed to the first frame whose
/// topmost block ordinal is above the previous frame's.
fn transcript_paging(ctx: &RunCtx, child: &mut PtyChild) -> anyhow::Result<Measured> {
    wait_ordinal_frame(ctx, child)?;
    let first = topmost_ordinal(&child.screen_text());
    let mut pages = Vec::with_capacity(PAGES);
    for page in 1..=PAGES {
        let before = topmost_ordinal(&child.screen_text())
            .with_context(|| format!("no block ordinal on screen before page {page}"))?;
        let started = Instant::now();
        child.write(PAGE_UP)?;
        child.wait_screen(
            &format!("page {page} above block ordinal {before}"),
            started + ctx.liveness,
            |screen| topmost_ordinal(screen).is_some_and(|top| top < before),
        )?;
        pages.push(Mark::since(child, started));
    }
    println!(
        "transcript-paging: topmost block ordinal {first:?} -> {:?}",
        topmost_ordinal(&child.screen_text())
    );
    Ok(Measured {
        settled: pages.iter().map(|page| page.ms).collect(),
        worst_gap: pages.iter().map(|page| page.gap_ms).reduce(f64::max),
        ..Measured::default()
    })
}

/// The top key -> the first frame showing block ordinal 0. The head is never
/// in the attach tail, so the TUI fetches it from the daemon.
fn transcript_top(ctx: &RunCtx, child: &mut PtyChild) -> anyhow::Result<Measured> {
    wait_ordinal_frame(ctx, child)?;
    let started = Instant::now();
    child.write(VIEWPORT_TOP)?;
    child.wait_screen(
        "the session's first block",
        started + ctx.liveness,
        |screen| topmost_ordinal(screen) == Some(0),
    )?;
    Ok(Measured::single(Mark::since(child, started)))
}

fn wait_ordinal_frame(ctx: &RunCtx, child: &mut PtyChild) -> anyhow::Result<Instant> {
    child.wait_screen(
        "an ordinal-tagged transcript frame",
        Instant::now() + ctx.liveness,
        |screen| topmost_ordinal(screen).is_some(),
    )
}

/// The smallest block ordinal on screen is the topmost block.
fn topmost_ordinal(screen: &str) -> Option<u64> {
    screen
        .match_indices(corpus::ORDINAL_PREFIX)
        .filter_map(|(at, prefix)| {
            let digits = &screen[at + prefix.len()..];
            let end = digits
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(digits.len());
            digits[..end].parse().ok()
        })
        .min()
}
/// idle-cost: processes are found from the owned pids down (/proc
/// children), never by name.
#[cfg(target_os = "linux")]
mod idle {
    use std::collections::BTreeMap;
    use std::time::Instant;

    use anyhow::Context;

    use super::{Measured, PtyChild, IDLE_WINDOW};

    /// utime+stime (clock ticks) and context switches summed over threads.
    #[derive(Debug, Clone, Copy, Default)]
    struct Usage {
        ticks: u64,
        switches: u64,
    }

    pub(super) fn measure(child: &mut PtyChild, daemon: i32) -> anyhow::Result<Measured> {
        let roots = [daemon, child.pid()];
        let before = snapshot(&roots);
        child.drain_until(Instant::now() + IDLE_WINDOW)?;
        let after = snapshot(&roots);
        anyhow::ensure!(
            after.contains_key(&daemon),
            "the daemon exited inside the idle window"
        );
        // A process that exited inside the window is gone from `after`, so
        // its share is not counted.
        let delta = after.iter().fold(Usage::default(), |sum, (pid, end)| {
            let start = before.get(pid).copied().unwrap_or_default();
            Usage {
                ticks: sum.ticks + end.ticks.saturating_sub(start.ticks),
                switches: sum.switches + end.switches.saturating_sub(start.switches),
            }
        });
        let ticks_per_second = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)?
            .context("CLK_TCK is defined on Linux")?;
        let cpu_ms = delta.ticks as f64 * 1000.0 / ticks_per_second as f64;
        println!(
            "idle-cost: {cpu_ms:.0}ms CPU, {} context switches, {} processes",
            delta.switches,
            after.len()
        );
        Ok(Measured {
            settled: vec![cpu_ms],
            wakeups: Some(delta.switches),
            ..Measured::default()
        })
    }

    /// Every live process under `roots` (inclusive) with its counters.
    fn snapshot(roots: &[i32]) -> BTreeMap<i32, Usage> {
        let mut usage = BTreeMap::new();
        let mut stack = roots.to_vec();
        while let Some(pid) = stack.pop() {
            let Some(counters) = read_usage(pid) else {
                continue;
            };
            usage.insert(pid, counters);
            stack.extend(children(pid));
        }
        usage
    }

    fn read_usage(pid: i32) -> Option<Usage> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        Some(Usage {
            ticks: live_ticks(&stat)?,
            switches: tasks(pid)
                .filter_map(|tid| {
                    std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/status")).ok()
                })
                .map(|status| status_switches(&status))
                .sum(),
        })
    }

    /// utime + stime (stat fields 14 and 15, counted after the comm, which
    /// may contain spaces and parentheses); `None` for an unreaped zombie,
    /// whose stat file outlives it.
    fn live_ticks(stat: &str) -> Option<u64> {
        let (_, fields) = stat.rsplit_once(')')?;
        let mut fields = fields.split_whitespace();
        if fields.next()? == "Z" {
            return None;
        }
        let mut fields = fields.skip(10);
        let utime: u64 = fields.next()?.parse().ok()?;
        let stime: u64 = fields.next()?.parse().ok()?;
        Some(utime + stime)
    }

    fn status_switches(status: &str) -> u64 {
        status
            .lines()
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                matches!(
                    key,
                    "voluntary_ctxt_switches" | "nonvoluntary_ctxt_switches"
                )
                .then(|| value.trim().parse::<u64>().ok())?
            })
            .sum()
    }

    fn tasks(pid: i32) -> impl Iterator<Item = String> {
        std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned()))
    }

    /// The direct children of every thread of `pid`.
    fn children(pid: i32) -> Vec<i32> {
        tasks(pid)
            .filter_map(|tid| {
                std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/children")).ok()
            })
            .flat_map(|list| {
                list.split_whitespace()
                    .filter_map(|child| child.parse().ok())
                    .collect::<Vec<i32>>()
            })
            .collect()
    }
}

#[cfg(not(target_os = "linux"))]
mod idle {
    use super::{Measured, PtyChild};

    pub(super) fn measure(_child: &mut PtyChild, _daemon: i32) -> anyhow::Result<Measured> {
        anyhow::bail!("idle-cost reads /proc and runs on Linux only")
    }
}
