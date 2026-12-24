//! Command specs and help formatting.

use crate::config::APP_NAME;

#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub path: &'static [&'static str],
    pub usage: &'static str,
    pub summary: &'static str,
    pub description: Option<&'static str>,
    pub options: &'static [&'static str],
    pub examples: &'static [&'static str],
}

impl CommandSpec {
    const fn new(
        path: &'static [&'static str],
        usage: &'static str,
        summary: &'static str,
    ) -> Self {
        CommandSpec {
            path,
            usage,
            summary,
            description: None,
            options: &[],
            examples: &[],
        }
    }

    const fn description(mut self, description: &'static str) -> Self {
        self.description = Some(description);
        self
    }

    const fn options(mut self, options: &'static [&'static str]) -> Self {
        self.options = options;
        self
    }

    const fn examples(mut self, examples: &'static [&'static str]) -> Self {
        self.examples = examples;
        self
    }
}

/// All public command specs, in registry order.
pub const COMMAND_SPECS: &[CommandSpec] = &[
    CommandSpec::new(&["help"], "help [command]", "Show command help"),
    CommandSpec::new(&["agents"], "agents", "Search and open sessions"),
    CommandSpec::new(
        &["list"],
        "list [--all] [--json]",
        "List agents",
    )
    .options(&[
        "-a, --all  Include saved agents",
        "--json      Print JSON",
    ]),
    CommandSpec::new(
        &["sessions"],
        "sessions [--all] [--json]",
        "Show agent status, activity, and usage",
    )
    .options(&[
        "-a, --all  Include saved agents",
        "--json      Print JSON",
    ]),
    CommandSpec::new(
        &["attach"],
        "attach <agent>",
        "Attach the interactive UI to an agent",
    ),
    CommandSpec::new(&["stop"], "stop <agent> [--json]", "Stop an agent"),
    CommandSpec::new(
        &["rename"],
        "rename <agent> <name> [--json]",
        "Rename an agent",
    ),
    CommandSpec::new(
        &["send"],
        "send [--from <agent>] <agent> <message>",
        "Send a message to an agent",
    )
    .options(&[
        "--from <agent>  Identify the sending agent",
        "--steer         Deliver as steering when the agent is busy",
        "--follow-up     Queue the message after the current turn",
        "--json          Print JSON",
    ]),
    CommandSpec::new(
        &["schedule"],
        "schedule <list|add|cancel>",
        "Manage prompts that run later or on a recurring schedule",
    ),
    CommandSpec::new(
        &["schedule", "list"],
        "schedule list [--all] [agent] [--json]",
        "List scheduled prompts",
    ),
    CommandSpec::new(
        &["schedule", "add"],
        "schedule add <agent> <schedule> -- <message>",
        "Schedule a prompt",
    )
    .description("The schedule may be a cron expression or a supported one-time schedule.")
    .examples(&["schedule add worker \"0 9 * * 1-5\" -- \"Check open work\""]),
    CommandSpec::new(
        &["schedule", "cancel"],
        "schedule cancel <job-id>",
        "Cancel a scheduled prompt",
    ),
    CommandSpec::new(
        &["status"],
        "status [--json]",
        "Show background service status",
    ),
    CommandSpec::new(
        &["telemetry"],
        "telemetry [status|on|off]",
        "Show or change usage telemetry",
    )
    .description(
        "Prime Agent sends pseudonymous usage and performance metrics, never prompts, responses, tool content, file paths, or repository data. status (the default) shows whether telemetry is on and why, where it sends, and the installation id; on and off save the choice in settings.",
    ),
    CommandSpec::new(
        &["doctor"],
        "doctor [--fix] [--json]",
        "Inspect and safely clean up background services",
    )
    .options(&[
        "--fix   Remove stale sockets and stop idle orphaned services",
        "--json  Print JSON",
    ]),
    CommandSpec::new(
        &["incident"],
        "incident [--since <time>] [--until <time>] [--session <id>]",
        "Reconstruct a daemon incident from its logs",
    )
    .description(
        "Summarizes the daemon logs for a time window into an operator timeline: supervisor and worker events, session anomalies, and recovery actions. Times without a timezone are read as UTC, matching the log; the default window is the last 24 hours.",
    )
    .options(&[
        "--since <time>  Window start (ISO date/time, date, or HH:MM today; default: 24h ago)",
        "--until <time>  Window end (default: now)",
        "--session <id>  Only events naming this session id, worker id, or session name (prefix match)",
    ])
    .examples(&[
        "incident --since \"2026-09-16T20:02\" --until \"2026-09-16T20:21\"",
        "incident --session 2339fb7da605",
    ]),
    CommandSpec::new(
        &["shutdown"],
        "shutdown [--force] [--json]",
        "Stop every agent and background service",
    )
    .description(
        "Without --force, an interactive confirmation is required. --force also kills unresponsive workers.",
    )
    .options(&[
        "--force  Skip confirmation and kill unresponsive processes",
        "--json   Print JSON",
    ]),
    CommandSpec::new(
        &["mcp"],
        "mcp <add|list|get|remove>",
        "Manage user MCP servers",
    ),
    CommandSpec::new(
        &["mcp", "add"],
        "mcp add <name> --url <url> [--bearer-token-env-var <env>|--oauth] [--force]",
        "Add an HTTP or stdio MCP server",
    )
    .description("For stdio, use: mcp add <name> [--cwd <dir>] [--env CHILD=SOURCE] -- <command> [args...]"),
    CommandSpec::new(&["mcp", "list"], "mcp list", "List user MCP servers"),
    CommandSpec::new(&["mcp", "get"], "mcp get <name>", "Show a user MCP server"),
    CommandSpec::new(&["mcp", "remove"], "mcp remove <name>", "Remove a user MCP server"),
    CommandSpec::new(
        &["package"],
        "package <install|remove|list|update>",
        "Manage capability packages",
    )
    .description("Packages can provide skills, prompts, and themes."),
    CommandSpec::new(
        &["package", "install"],
        "package install <source> [--local]",
        "Install a capability package",
    )
    .options(&["--local  Install into the current project instead of the user configuration"]),
    CommandSpec::new(
        &["package", "remove"],
        "package remove <source> [--local]",
        "Remove a capability package",
    )
    .options(&["--local  Remove from the current project configuration"]),
    CommandSpec::new(
        &["package", "list"],
        "package list",
        "List installed capability packages",
    ),
    CommandSpec::new(
        &["package", "update"],
        "package update [source]",
        "Update capability packages",
    ),
    CommandSpec::new(
        &["update"],
        "update [--check] [--nightly|--stable]",
        "Update to the latest version (sessions preserved)",
    )
    .options(&[
        "--check  Print the update channel's latest release vs the running version, without installing",
        "--force     Reinstall the latest build of the channel",
        "--rollback  Restore the previous version the last update kept",
        "--nightly   Switch updates to the nightly channel (the latest main build)",
        "--stable    Return updates to the stable channel",
        "--archive <path>  Install a local release archive",
        "--source <url>     The https:// origin recorded as the release's install source (managed installs; required there with --archive)",
    ])
    .description(
        "`prime-agent update` fetches the update channel's installer (stable: \
         https://app.primeintellect.ai/prime-agent/install.sh; nightly: install-beta.sh from the \
         release download base — never a GitHub raw or workflow URL) and runs it, which installs \
         the latest Prime Agent build; your sessions and configuration (~/.prime/agent) are never \
         touched. Restart prime-agent after the update to run the new build.",
    ),
    CommandSpec::new(&["model"], "model list [search]", "Inspect available models"),
    CommandSpec::new(&["model", "list"], "model list [search]", "List available models"),
    CommandSpec::new(
        &["session"],
        "session export <file> [output]",
        "Manage saved sessions",
    ),
    CommandSpec::new(
        &["session", "export"],
        "session export <file> [output]",
        "Export a saved session to HTML",
    ),
    CommandSpec::new(&["config"], "config", "Configure package resources"),
    CommandSpec::new(
        &["factory"],
        "factory <list|validate|compile|convert|import|export>",
        "Share and run factory machines from the machine library",
    )
    .description(
        "Machine directories use machine.toml, Markdown prompts, and Python states; \
MACHINE.md templates remain supported. Use validate and compile to check a directory \
before converting or running a machine.",
    ),
    CommandSpec::new(
        &["factory", "list"],
        "factory list [--json]",
        "List the machine library",
    )
    .description(
        "Lists the bundled machines and the personal machines with their descriptions; \
files that fail the parser skip with a warning.",
    )
    .options(&["--json  Print JSON"]),
    CommandSpec::new(&["factory", "validate"], "factory validate <dir> [--json]", "Check a machine directory")
        .description("Loads machine.toml and every file it names, then checks types, ports, routes, joins, reachability, and prompt placeholders.")
        .options(&["--json  Print JSON"]),
    CommandSpec::new(&["factory", "compile"], "factory compile <dir> [--param name=value]...", "Print the canonical spec for a machine directory")
        .options(&["--param <name=value>  A start parameter; repeat for each"]),
    CommandSpec::new(&["factory", "convert"], "factory convert <MACHINE.md|name> --out <dir> [--json]", "Convert a MACHINE.md machine into a directory"),
    CommandSpec::new(
        &["factory", "import"],
        "factory import <path> [--json]",
        "Validate and import a MACHINE.md into the personal library",
    )
    .description(
        "The machine's spec passes the kernel's write-time validator; an invalid spec \
never persists and the exact errors print verbatim.",
    )
    .options(&["--json  Print JSON"]),
    CommandSpec::new(
        &["factory", "export"],
        "factory export <name> --out <path> [--json]",
        "Export a machine to a MACHINE.md file",
    )
    .description(
        "Resolves the library machine named <name> (bundled first, then the personal \
library) and copies its MACHINE.md to the output path; an existing target is \
refused, never overwritten.",
    )
    .options(&[
        "--out <path>  Destination MACHINE.md path",
        "--json        Print JSON",
    ])
    .examples(&["factory export review-sweep --out shared-review-sweep.MACHINE.md"]),
    CommandSpec::new(
        &["eval"],
        "eval <validate|run>",
        "Validate and run held-out harness evaluation suites",
    )
    .description(
        "Suites are JSON files (or directories with suite.json) whose tasks pair a prompt \
with a shell verifier. The opt-in harnessEval settings gate scores refinement commits \
against the suite and rejects measured regressions.",
    ),
    CommandSpec::new(
        &["eval", "validate"],
        "eval validate <suite> [--json]",
        "Check an evaluation suite file without running it",
    )
    .options(&["--json  Print JSON"]),
    CommandSpec::new(
        &["eval", "run"],
        "eval run <suite> [--state <file>] [--timeout-secs <n>] [--provider <id> --model <id>] [--no-record] [--json]",
        "Score the current harness state against a suite",
    )
    .description(
        "Runs every task through a headless session with the harness state staged \
in an isolated agent directory, then appends the report to eval_history.jsonl.",
    )
    .options(&[
        "--state <file>  Evaluate a harness state file instead of the current global state",
        "--timeout-secs <n>  Default per-task timeout in seconds",
        "--provider <id>  Provider for task sessions",
        "--model <id>  Model for task sessions",
        "--no-record  Do not append the run to eval_history.jsonl",
        "--json  Print the report as JSON",
    ]),
    CommandSpec::new(
        &["prompt"],
        "prompt [--model <selector>] [--cwd <dir>] [--json]",
        "Print the assembled system prompt with its layer breakdown",
    )
    .description(
        "Assembles the effective system prompt the way a fresh root session does \
and prints the per-layer breakdown (cached static layers, then the dynamic tail) followed by the full prompt text.",
    )
    .options(&[
        "--model <selector>  Preview the per-model additions (model-prompts.toml) for a selector",
        "--cwd <dir>         Assemble for this working directory (default: current)",
        "--json              Print segments and prompt as JSON",
    ]),
    CommandSpec::new(
        &["skills"],
        "skills [--cwd <dir>] [--json]",
        "List discovered skills and why each is or is not active",
    )
    .description(
        "Resolves skills the way a fresh root session does and prints each discovered \
skill with its state: active, hidden (callable via /skill:<name>), shadowed by another skill, \
ignored because a bundled skill has the same name, disabled, invalid, or active as markdown \
without its project Python code.",
    )
    .options(&[
        "--cwd <dir>  Resolve for this working directory (default: current)",
        "--json       Print the skills as JSON",
    ]),
];

/// Command names that print guidance to the replacement command instead of
/// starting a session.
pub const REMOVED_COMMAND_NAMES: &[&str] = &[
    "app",
    "daemon",
    "install",
    "machine",
    "manage",
    "remove",
    "uninstall",
];

pub fn public_command_names() -> Vec<&'static str> {
    COMMAND_SPECS
        .iter()
        .filter(|spec| spec.path.len() == 1)
        .map(|spec| spec.path[0])
        .collect()
}

struct OptionGroup {
    heading: &'static str,
    options: &'static [(&'static str, &'static str)],
}

const TOP_LEVEL_OPTION_GROUPS: &[OptionGroup] = &[
    OptionGroup {
        heading: "Run options",
        options: &[
            ("-p, --print", "Print a response and exit"),
            (
                "--mode <text|json|rpc|acp|a2a|daemon>",
                "Select the output mode (default: text)",
            ),
            ("--cwd <dir>", "Use a specific working directory"),
            ("--offline", "Disable startup network operations"),
            ("--verbose", "Force verbose startup"),
            ("--daemon-socket <path>", "Use a specific daemon socket"),
            (
                "--a2a-host <host>",
                "Bind address for --mode a2a (default: 127.0.0.1)",
            ),
            ("--a2a-port <port>", "Port for --mode a2a (default: 7800)"),
            (
                "--a2a-max-contexts <n>",
                "Most live --mode a2a conversations (default: 64)",
            ),
            (
                "--a2a-public-url <url>",
                "Public URL of a TLS front for --mode a2a",
            ),
            (
                "--a2a-clients <file>",
                "JSON file of --mode a2a client names to tokens",
            ),
        ],
    },
    OptionGroup {
        heading: "Model options",
        options: &[
            ("--provider <name>", "Select a model provider"),
            ("--model <id>", "Select a model"),
            ("--api-key <key>", "Use an API key for this run"),
            (
                "--thinking <level>",
                "Set reasoning: off, minimal, low, medium, high, xhigh, max",
            ),
            (
                "--subagent-effort <level>",
                "Set subagent delegation: off, low, medium, high",
            ),
        ],
    },
    OptionGroup {
        heading: "Session options",
        options: &[
            ("-c, --continue", "Continue the previous session"),
            (
                "-r, --resume [path|id]",
                "Open the agents view, or resume a saved session",
            ),
            (
                "--fork <path|id>",
                "Fork a saved session into a new session",
            ),
            ("--session-dir <dir>", "Use a custom session directory"),
            ("--no-session", "Do not save the session"),
            (
                "--goal <objective>",
                "Seed a persistent goal for a new root session",
            ),
            (
                "--goal-token-budget <n>",
                "Set a positive token budget for --goal",
            ),
        ],
    },
    OptionGroup {
        heading: "Resource options",
        options: &[
            ("--skill <path>", "Load a skill (repeatable)"),
            ("-ns, --no-skills", "Disable skill discovery"),
            (
                "--prompt-template <path>",
                "Load a prompt template (repeatable)",
            ),
            (
                "-np, --no-prompt-templates",
                "Disable prompt template discovery",
            ),
            ("--theme <path>", "Load a theme (repeatable)"),
            ("--no-themes", "Disable theme discovery"),
            (
                "-nc, --no-context-files",
                "Disable AGENTS.md and CLAUDE.md discovery",
            ),
        ],
    },
    OptionGroup {
        heading: "Prompt options",
        options: &[
            (
                "--system-prompt <text>",
                "Replace the default system prompt",
            ),
            (
                "--append-system-prompt <text>",
                "Append to the system prompt (repeatable)",
            ),
            ("--", "Treat all following arguments as messages"),
        ],
    },
    OptionGroup {
        heading: "Autonomous options",
        options: &[
            (
                "--autonomous",
                "Continue until gates pass or a limit is reached",
            ),
            (
                "--autonomous-gate <command>",
                "Run a completion gate (repeatable)",
            ),
            (
                "--autonomous-gate-retries <n>",
                "Set positive retries per failed gate (default: 3)",
            ),
            (
                "--autonomous-gate-timeout-ms <n>",
                "Set positive per-gate timeout in ms (default: 300000)",
            ),
            (
                "--autonomous-max-continuations <n>",
                "Set positive follow-up limit (default: 3)",
            ),
            (
                "--autonomous-max-turns <n>",
                "Set positive assistant-turn limit (default: 12)",
            ),
            (
                "--autonomous-max-tokens <n>",
                "Set positive token limit (default: 80000)",
            ),
            (
                "--autonomous-timeout-ms <n>",
                "Set positive wall-clock limit in ms (default: 1800000)",
            ),
        ],
    },
    OptionGroup {
        heading: "Help",
        options: &[
            ("-v, --version", "Show version and exit"),
            ("-h, --help", "Show this help"),
        ],
    },
];

pub fn get_command_spec(path: &[&str]) -> Option<&'static CommandSpec> {
    COMMAND_SPECS.iter().find(|spec| {
        spec.path.len() == path.len() && spec.path.iter().zip(path).all(|(a, b)| a == b)
    })
}

pub fn get_child_command_specs(path: &[&str]) -> Vec<&'static CommandSpec> {
    COMMAND_SPECS
        .iter()
        .filter(|spec| {
            spec.path.len() == path.len() + 1
                && path
                    .iter()
                    .enumerate()
                    .all(|(index, segment)| spec.path[index] == *segment)
        })
        .collect()
}

/// True when a `help <path>` request resolves to help rather than a message.
pub fn is_help_command_request(path: &[&str]) -> bool {
    if path.is_empty() || get_command_spec(path).is_some() {
        return true;
    }
    if REMOVED_COMMAND_NAMES.contains(&path[0]) {
        return true;
    }
    if get_command_spec(&path[..1]).is_some() {
        return true;
    }
    let parent = &path[..path.len() - 1];
    let candidates: Vec<&str> = get_child_command_specs(parent)
        .into_iter()
        .map(|spec| spec.path[spec.path.len() - 1])
        .collect();
    find_command_suggestion(path[path.len() - 1], &candidates).is_some()
}

/// Suggest the closest candidate command name (the shared edit-distance
/// heuristic in `pa_types::slash_commands`).
pub fn find_command_suggestion<'a>(input: &str, candidates: &[&'a str]) -> Option<&'a str> {
    pa_types::slash_commands::find_slash_command_suggestion(input, candidates)
}

fn pad_end(value: &str, width: usize) -> String {
    let len = value.chars().count();
    if len >= width {
        value.to_string()
    } else {
        format!("{value}{}", " ".repeat(width - len))
    }
}

/// The full `--help` output.
pub fn format_top_level_help() -> String {
    let commands: Vec<&CommandSpec> = COMMAND_SPECS
        .iter()
        .filter(|spec| spec.path.len() == 1)
        .collect();
    let command_width = commands
        .iter()
        .map(|spec| spec.path[0].len())
        .max()
        .unwrap_or(0);
    let options = TOP_LEVEL_OPTION_GROUPS
        .iter()
        .map(|group| {
            let width = group
                .options
                .iter()
                .map(|(option, _)| option.chars().count())
                .max()
                .unwrap_or(0);
            let lines: Vec<String> = group
                .options
                .iter()
                .map(|(option, summary)| format!("  {}  {}", pad_end(option, width), summary))
                .collect();
            format!("{}:\n{}", group.heading, lines.join("\n"))
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let command_lines: Vec<String> = commands
        .iter()
        .map(|spec| {
            format!(
                "  {}  {}",
                pad_end(spec.path[0], command_width),
                spec.summary
            )
        })
        .collect();
    format!(
        "{APP_NAME} - AI coding assistant with a Python REPL tool\n\
         \n\
         Usage:\n\
         \x20 {APP_NAME} [options] [@files...] [message...]\n\
         \x20 {APP_NAME} <command> [args...]\n\
         \n\
         Options:\n\
         {options}\n\
         \n\
         Commands:\n\
         {}\n\
         \n\
         Run \"{APP_NAME} help <command>\" for command details.",
        command_lines.join("\n")
    )
}

/// Per-command help output.
pub fn format_command_help(path: &[&str]) -> Option<String> {
    let spec = get_command_spec(path)?;
    let children = get_child_command_specs(path);
    let mut sections = vec![
        format!("Usage:\n  {APP_NAME} {}", spec.usage),
        String::new(),
        format!("{}.", spec.summary),
    ];
    if let Some(description) = spec.description {
        sections.push(String::new());
        sections.push(description.to_string());
    }
    if !children.is_empty() {
        let width = children
            .iter()
            .map(|child| child.path[child.path.len() - 1].len())
            .max()
            .unwrap_or(0);
        sections.push(String::new());
        sections.push("Commands:".to_string());
        for child in children {
            sections.push(format!(
                "  {}  {}",
                pad_end(child.path[child.path.len() - 1], width),
                child.summary
            ));
        }
    }
    if !spec.options.is_empty() {
        sections.push(String::new());
        sections.push("Options:".to_string());
        for option in spec.options {
            sections.push(format!("  {option}"));
        }
    }
    if !spec.examples.is_empty() {
        sections.push(String::new());
        sections.push("Examples:".to_string());
        for example in spec.examples {
            sections.push(format!("  {APP_NAME} {example}"));
        }
    }
    Some(sections.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestion_thresholds() {
        assert_eq!(
            find_command_suggestion("schedul", &["schedule", "list"]),
            Some("schedule")
        );
        // Two-character tolerance would let "tmp" masquerade as "mcp", so
        // short tokens allow a single-character typo only.
        assert_eq!(find_command_suggestion("tmp", &["mcp"]), None);
        assert_eq!(find_command_suggestion("bogus", &["list"]), None);
    }

    #[test]
    fn help_command_request() {
        assert!(is_help_command_request(&["schedule", "bogus"]));
        assert!(!is_help_command_request(&["bogus"]));
        assert!(is_help_command_request(&[]));
        assert!(is_help_command_request(&["daemon"]));
    }
}
