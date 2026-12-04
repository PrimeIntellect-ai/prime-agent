<p align="center">
  <a href="https://primeintellect.ai">
    <picture>
      <source media="(prefers-color-scheme: light)" srcset="https://github.com/user-attachments/assets/40c36e38-c5bd-4c5a-9cb3-f7b902cd155d">
      <source media="(prefers-color-scheme: dark)" srcset="https://github.com/user-attachments/assets/6414bc9b-126b-41ca-9307-9e982430cde8">
      <img alt="Prime Intellect" src="https://github.com/user-attachments/assets/6414bc9b-126b-41ca-9307-9e982430cde8" width="312" style="max-width: 100%;">
    </picture>
  </a>
</p>

<h3 align="center">
Prime Agent: A Self-Improving RLM Harness
</h3>

<p align="center">
  <a href="#install">Documentation</a> &bull;
  <a href="https://github.com/PrimeIntellect-ai/verifiers">Verifiers</a> &bull;
  <a href="https://github.com/PrimeIntellect-ai/prime-rl">PRIME-RL</a>
</p>

<p align="center">
  <a href="https://github.com/PrimeIntellect-ai/prime-agent/actions/workflows/ci.yml">
    <img src="https://github.com/PrimeIntellect-ai/prime-agent/actions/workflows/ci.yml/badge.svg" alt="CI" />
  </a>
  <a href="https://arxiv.org/abs/2608.23552">
    <img src="https://img.shields.io/badge/arXiv-2608.23552-b31b1b.svg" alt="arXiv" />
  </a>
</p>

<p align="center">
  <a href="https://trendshift.io/repositories/104249?utm_source=repository-badge&amp;utm_medium=badge&amp;utm_campaign=badge-repository-104249" target="_blank" rel="noopener noreferrer">
    <img src="https://trendshift.io/api/badge/repositories/104249" alt="PrimeIntellect-ai%2Fprime-agent | Trendshift" width="250" height="55" />
  </a>
</p>

Prime Agent is an open-source coding and research agent for general and long-running work. It is designed around two core abstractions:

- The **[Recursive Language Model (RLM)](https://www.primeintellect.ai/blog/rlm)** treats context as variables (*prompt-as-a-variable*) and tools like recursive subagents as function calls (*programmatic tool /sub-agent calling*) inside a persistent REPL.
- The **[Continual Harness](https://arxiv.org/abs/2605.09998)** stores supplemental prompts, memories, skill descriptions, and reusable subagent specifications as durable state that Prime Agent can refine through small, evidence-backed updates, local to the session by default.

## Install

Install the latest stable version with the one-command installer:

```bash
curl -fsSL https://app.primeintellect.ai/prime-agent/install.sh | sh
```

On Windows, install from PowerShell:

```powershell
irm https://app.primeintellect.ai/prime-agent/install.ps1 | iex
```

The Windows installer downloads the latest stable Windows x64 build and verifies its checksum before installation.

### Install from GitHub Releases

On macOS and Linux, or in Git Bash on Windows:

```sh
curl -fsSL https://github.com/PrimeIntellect-ai/prime-agent/releases/latest/download/install.sh | sh
```

In Windows PowerShell:

```powershell
irm https://github.com/PrimeIntellect-ai/prime-agent/releases/latest/download/install.ps1 | iex
```

Set `PRIME_AGENT_VERSION` for the installer process to install an older stable release that publishes a binary for your platform:

```sh
curl -fsSL https://github.com/PrimeIntellect-ai/prime-agent/releases/latest/download/install.sh | PRIME_AGENT_VERSION=v0.10.5 sh
```

Each tagged release that includes an installer also has its own URL, `/releases/download/vX.Y.Z/install.sh` (or `install.ps1`), which installs that tag by default. The pin applies to the install itself. Future stable updates and update checks from a GitHub install use GitHub Releases on builds that support this installer source. Nightly builds use the Prime Agent download service.

For a direct archive, use one of the stable download links below or choose a versioned archive and its `SHA256SUMS` from [the release for that tag](https://github.com/PrimeIntellect-ai/prime-agent/releases). For example, `/releases/download/v0.10.5/prime-agent-0.10.5-linux-x64.tar.gz` downloads Linux x64 for v0.10.5.

| Platform | Latest stable archive |
| --- | --- |
| macOS Apple Silicon | [darwin-arm64](https://github.com/PrimeIntellect-ai/prime-agent/releases/latest/download/prime-agent-darwin-arm64.tar.gz) |
| macOS Intel | [darwin-x64](https://github.com/PrimeIntellect-ai/prime-agent/releases/latest/download/prime-agent-darwin-x64.tar.gz) |
| Linux ARM64 | [linux-arm64](https://github.com/PrimeIntellect-ai/prime-agent/releases/latest/download/prime-agent-linux-arm64.tar.gz) |
| Linux x64 | [linux-x64](https://github.com/PrimeIntellect-ai/prime-agent/releases/latest/download/prime-agent-linux-x64.tar.gz) |
| Windows x64 | [win32-x64](https://github.com/PrimeIntellect-ai/prime-agent/releases/latest/download/prime-agent-win32-x64.tar.gz) |

The stable archive names are listed in [SHA256SUMS-unversioned](https://github.com/PrimeIntellect-ai/prime-agent/releases/latest/download/SHA256SUMS-unversioned). When verifying a download, get the archive and checksum from the same tag.

## Why Prime Agent

Prime Agent combines a persistent Python control environment with durable harness state, so useful working context and reusable operating patterns can outlive a single chat window.

- **Everything is programmatic:** a persistent Python REPL is the built-in model tool; file operations, shell commands, tool use, subagents, and context management happen through code.
- **Subagents are built in:** `rlm.spawn(...)` spawns real child agents for parallel or background work and returns their results programmatically.
- **The harness can improve:** `/refine` reviews the current trajectory and can apply small, evidence-backed updates to supplemental harness state. It never rewrites the immutable base system prompt, and recorded snapshots support rollback.
- **Skills can be executable:** Python skills in your user configuration are imported into the kernel; repository skills provide Markdown instructions without automatic code execution.
- **Sessions run in the background:** daemon-backed agents keep running when the terminal disconnects and can be reattached later.
- **Agents communicate directly:** running agents can exchange messages and orchestrate one another without routing everything through the user.
- **Long tasks keep moving:** automatic compaction, persistent goals, heartbeats, schedules, autonomous mode, and retained subagents preserve progress across turns and terminal sessions.

## Getting Started

Start Prime Agent from the repository or directory you want it to work in:

```bash
cd /path/to/project
prime-agent
```

On first launch, run `/login` to choose a subscription or API-key provider. Prime Agent works in the current directory and can run commands and modify files there. Use a disposable clone, clean worktree, or another checkpoint you can inspect and restore.

> [!WARNING]
> Prime Agent executes model-generated Python and project commands with your user permissions. Its worker and kernel processes improve lifecycle isolation and recovery; they are **not** a security sandbox. Review changes and use trusted repositories, instructions, and skills only. Run untrusted code or instructions in an external sandbox or restricted environment.

Useful commands:

```bash
prime-agent agents                   # Browse running, idle, and saved sessions
prime-agent attach <agent>           # Reattach to a running session
prime-agent --resume [path|id]       # Browse sessions or resume one directly
prime-agent status                   # Inspect background service state
prime-agent doctor [--fix]           # Inspect or repair background services
prime-agent update [--force]         # Update Prime Agent
prime-agent shutdown [--force]       # Stop every agent, worker, and background service
```

Prime Agent can also serve the Agent2Agent (A2A) 1.0 protocol, so any A2A client can drive it:

```bash
prime-agent --mode a2a                                    # Serve A2A on http://127.0.0.1:7800
PRIME_AGENT_A2A_TOKEN=<secret> prime-agent --mode a2a --a2a-port 7800
curl http://127.0.0.1:7800/.well-known/agent-card.json    # Public agent card
```

Each A2A `contextId` gets its own Prime Agent session, and its tasks run one at a time. A task is one prompt turn, plus the follow-up turns of the work it started (subagents, goal and autonomous continuations); replies stream over SSE. Every route except the agent card requires `Authorization: Bearer <token>`. Without `PRIME_AGENT_A2A_TOKEN`, the mode mints a token for the run, writes it to an owner-only file in the agent dir, and prints the path. To serve several clients, pass `--a2a-clients <file>` instead: a JSON object mapping each client name to its own token, such as `{"ci": "<token>", "dashboard": "<token>"}`. Each client sees only the tasks and contexts it created; another client's task answers like an unknown one, and the same `contextId` from two clients is two conversations. A message whose `acceptedOutputModes` excludes the card's output mode (`text/markdown`) is refused. `CancelTask` stops the task's turn, its queued input, its subagents, and any goal or autonomous loop. `--a2a-max-contexts` (default 64) caps the conversations that hold a live worker; a new `contextId` beyond it is refused. Behind a TLS front, `--a2a-public-url` sets the URL the card advertises. Contexts and tasks live in the server's memory: after a restart, a reused `contextId` starts a new conversation.

## Built for Long-Running Work
Prime Agent is built for long-running work, especially for evaluations in research. These features are available in the TUI, and when run autonomously.

- **Continual Harness:** `/refine` can persist focused, reviewable lessons as supplemental prompts, memories, reusable skill descriptions, or subagent specifications, with recorded refinement history. It does not replace packaging and reviewing new executable skills.
- **Direct agent-to-agent communication:** running agents and retained subagents can discover one another, exchange messages, and steer active work.
- **Daemon-backed continuity:** active sessions, Python REPL state, schedules, and subagents keep running when the terminal detaches and can be reattached later.
- **Heartbeats and schedules:** `/heartbeat`, `rlm_heartbeat`, and `prime-agent schedule` can re-enter a session periodically or at a specific time.
- **Persistent goals:** `/goal` keeps an objective and its progress active across turns until it is completed, paused, or cleared.
- **Bounded autonomous mode:** `/autonomous` continues within configured turn, token, and time budgets and can run user-defined quality gates. A passed gate checks only what that gate verifies; reaching a limit does not imply task success.

## Contributing

Start with a GitHub Discussion for [general questions](https://github.com/PrimeIntellect-ai/prime-agent/discussions/categories/general), [bug reports](https://github.com/PrimeIntellect-ai/prime-agent/discussions/categories/bug-reports), and [feature requests](https://github.com/PrimeIntellect-ai/prime-agent/discussions/categories/feature-requests). Maintainers promote accepted work into Issues, and pull requests are reviewed from maintainers and vouched contributors.

## License

Prime Agent is fully open source and released under the [MIT License](LICENSE).

## Citation

If you use this codebase in your research, please cite Prime Agent:

```bibtex
@article{karten2026prime,
  title={Prime Agent: A Self-Improving RLM Harness},
  author={Karten, Seth and Zhang, Alex L. and Thomas, Kevin and Müller, Sebastian and Bakouch, Elie and Auras, Daniel and Senghaas, Mika and Obeid, Fares and Dunas, Konstantin and Hagemann, Johannes and Jaghouar, Sami},
  journal={arXiv preprint arXiv:2608.23552},
  year={2026}
}
```

Available at [https://arxiv.org/abs/2608.23552](https://arxiv.org/abs/2608.23552).
