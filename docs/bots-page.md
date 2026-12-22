# The /bots page

A bot is a standing, named subagent that runs in its own Prime VM sandbox. The sandbox runs the normal `prime-agent daemon`. The /bots page in the TUI lists every bot this daemon owns, one row each, from the daemon's `list_bots` answer.

## Open it

Type `/bots` in the composer (the command palette autocompletes it):

```sh
prime-agent   # in a session
> /bots
```

## The spawn opt-in (off by default)

The daemon admits new bot spawns only after an explicit opt-in: the global `bots.enabled` setting, default off. `/bots status` reports the setting, `/bots on` stores `true`, and `/bots off` stores `false`. Headless users edit `<agent-dir>/settings.json` directly (`{"bots":{"enabled":true}}`). The daemon reads the setting on every spawn attempt, so a change applies to the next attempt without a restart.

The setting only gates new `rlm.spawn(target="sandbox")` calls. While it is off, the daemon refuses those spawns before it creates a sandbox. Existing bots keep their full lifecycle either way. Bare `/bots` always opens the page.

## How a bot is made

Agents make bots. An agent calls `rlm.spawn(prompt, name=..., target="sandbox")`, and messages the bot with `agent_message.send(..., receiver_role="child", receiver_name=...)`. The final answer of each settled bot turn comes back once, as an agent message from the bot (`[agent-message from <bot name>]`). An answer longer than one agent message (16,384 characters) comes back whole, as numbered parts (`[bot answer part 1/3]`). Delivery is at most once: if the link drops before the bot confirms, the send is reported as uncertain and is never resent. A bot can also message its owner with `receiver_role="parent"`. Bots cannot message each other.

The `prime sandbox` CLI is the human and admin path only. A bot sandbox has the bot's name. It carries the labels `prime-agent-bot`, `prime-agent-bot:<id>`, and `prime-agent-bot-owner:<owner id>`, so an admin can find it with the CLI. Delete a bot through its owning agent (`rlm.delete_subagent`), so the daemon also removes its checkpoints.

A bot has no shared path with this machine. Its owner copies files out with `await rlm.pull_bot_files(bot, path, dest=".")`: the daemon streams a tar archive of `path` from the bot and unpacks it under `dest`, inside the owner's working directory. A paused bot is resumed for the pull. An archive over 256 MiB fails; nothing is cut. Only files and directories are copied, and an existing file is never replaced.

A bot's sandbox has a size. `rlm.spawn(..., target="sandbox", cpu=8, memory_gb=16)` asks for 8 vCPU and 16 GB of memory. Omitted sizes keep the small defaults (2 vCPU, 4 GB). The daemon refuses a size above `bots.maxCpu` (default 16) or `bots.maxMemoryGb` (default 32) in `settings.json`, before it creates anything; the defaults count as sizes too. A bot keeps its recorded size: a checkpoint restore recreates its sandbox at the size it ran, and a registry rebuilt from the sandbox's labels recovers it. A bot that spawns bots enforces the owner's caps on its children.

## What it shows

Each row shows a status dot, the bot's name and model, its version, and its last turn. Rows are grouped into `Running`, `Idle`, and `Inactive`, with the most recent activity first. `d` opens a detail pane with the pause timer, the bot id, sandbox id, checkpoint id, version, model, and timestamps. The pause timer reads `pauses in N min` while an idle bot waits out its grace, and `paused since <time>` for a paused bot. The cost line shows the bot's total running time and its estimated price. The agents page shows the same estimate in its cost column.

The Prime sandbox API does not report a price. The estimate uses Prime's published sandbox rates and the bot's size (2 vCPU and 4 GiB by default, 20 GiB disk): $0.02 per vCPU hour, $0.0125 per GiB memory hour, and $0.0002 per GiB disk hour, so $0.094 per running hour at the default size. A bot spawned with `cpu` or `memory_gb` costs proportionally more. Only running time counts. Paused time is not counted. A pause the daemon did not see (the bot paused itself while the daemon was down) ends the running time at the pause checkpoint's time.

## Attach

`↑/↓` move the selection, `Enter` attaches to the selected bot, `p` pauses a running bot or resumes a paused bot, `r` refreshes, and `Esc` closes the page. The daemon refuses to pause a bot that has an attached view. A resumed bot pauses again 2 minutes after it goes idle.

Attach opens the normal session view against the bot's daemon. Prompts, steering, scroll, and the model and effort pickers go to the bot unchanged. Slash commands that act on this machine (for example `/new`, `/fork`, `/login`, `/mcp`, `/update`) are refused with a clear message. Leaving the view closes the connection to the bot.

## GitHub access

A bot reaches GitHub with its owner's token, and the token never enters the sandbox. The daemon stores the token as two Prime secrets, one per Prime account: the token, and the git Basic credential. The sandbox's header rules set them on its HTTPS requests to `api.github.com` (`Authorization: Bearer`) and `github.com` (`Authorization: Basic`). In the bot, `GH_TOKEN` and the git credential hold a placeholder, which the platform replaces. The bot image gets a pinned `gh`.

- `prime-agent bots github set` reads a token from stdin and stores it on this machine. A fine-grained token with only the repositories the bots need is the safest choice.
- Without a stored token, the daemon uses the `gh` CLI login (`gh auth token`).
- `prime-agent bots github clear` removes the stored token and deletes the Prime secrets, so running bots lose access within a minute. With a `gh` CLI login, the next GitHub bot spawn or wake writes that token back for every GitHub bot, so revoking also needs `gh auth logout` (or deleting the GitHub bots).
- `prime-agent bots github status` shows the token source, the setting, and the git author.

GitHub is on by default. Set `bots.github` to `false` in `settings.json`, or spawn with `rlm.spawn(..., target="sandbox", github=False)`, to turn it off. `github=True` with no token fails the spawn with the command to run. The daemon writes the current token to the secrets each time it creates a bot sandbox. Running bots get the new value within a minute. A bot commits as the owner's git author (`git config --global user.name` and `user.email`); `bots.gitIdentity` (`{"name": ..., "email": ...}`) overrides it. The /bots detail pane shows `github on` or `off`.

## Version match

A bot runs the same prime-agent version as the daemon that owns it. The sandbox boots the public `python:3.12-bookworm` base, which every Prime account can pull, and the daemon installs its own exact release into it at create, and again on resume when the bot's version differs. A local tarball uploads over the gateway transfer endpoint straight to the guest's durable copy, so a retried install and a nested spawn both find it. An internal machine can set `PRIME_AGENT_BOT_IMAGE` to boot the prebuilt team image instead; that image already carries the pinned Node.js, the GitHub CLI, uv, the kernel venv and a prime-agent release, so a bot on that release skips the install. `make bot-image` rebuilds and republishes it. If the versions still differ, attach and messaging are refused with a message that says which side to upgrade. After the install, the daemon checks that the bot's build has the bot guest side; a release without it refuses the spawn with a clear message.

A local build (no published release) installs a linux-x64 tarball of its own build. Run `make bot-tarball` in its checkout on Linux: it puts the tarball next to `target/debug/prime-agent` and `target/release/prime-agent`, where the daemon finds it. Or set `PRIME_AGENT_BOT_TARBALL` to the tarball. The tarball must carry the daemon's exact version.

## Bots that spawn bots

A bot can spawn its own bots: `rlm.spawn(..., target="sandbox", bots=True)`. The flag is off by default and is stored on the bot's record. The /bots page indents a bot's children under it and marks the bots that spawn bots.

A bot's sandbox carries the platform's sandbox API header rule only when a dedicated scoped `prime-bots` key is configured. Configure it as `PRIME_AGENT_BOTS_API_KEY`, or as an `auth.json` entry named `prime-bots`. The platform then sets `Authorization: Bearer <key>` on the bot's HTTPS requests to `api.primeintellect.ai`, so `prime train`, `prime factory`, `prime eval`, and `prime whoami` work inside the bot, at any depth. The key value never enters the sandbox: the guest's `~/.prime/config.json` holds only `api_key: "injected-by-platform"` (plus the owner's non-secret fields), which the platform swaps for the real key outside the VM.

The owner's own `prime-inference` key (`PRIME_API_KEY`) is never injected into a guest. It keeps its full-admin authority for this machine, and the host daemon keeps using it for its own sandbox management. Without a `prime-bots` key — the fail-closed default — a bot gets no sandbox API rule, no platform secret, and no `~/.prime/config.json`, whether or not it spawns bots. It still spawns and runs inference, GitHub, and MCP; it just holds no Prime API authority. A configured `prime-bots` key byte-identical to the owner's `prime-inference` key refuses the spawn with a clear error. Set `bots.inject.prime-bots` to `false` in `settings.json` to keep the key out of bots; the next `/secrets` refresh strips the rule from running bots.

A bot that spawns bots additionally gets the Prime Inference placeholder record in its guest auth, so its own daemon creates, pauses, and deletes its children directly through the sandbox API, keeping them working while this Mac sleeps. A bot's children inherit the same header rule; only the per-bot pause relay rule is stripped, since each child gets its own pause token.

Bots nest two levels deep: owner, bot, bot. A bot at the second level cannot spawn another one, and `rlm.spawn(target="sandbox")` inside a bot that was not spawned with `bots=True` fails fast with "this bot may not spawn bots" instead of calling the platform. Children count toward the owner's bot list and its `bots.maxBots` cap (default 10, in `settings.json`), checked before each create. A child's sandbox carries the owner's label and a `prime-agent-bot-parent:<id>` label, so the owner's daemon lists them, shows them in the tree, prices them, and deletes them: deleting a bot deletes its descendants first.

`prime-agent bots allow-spawns <bot>` gives one running bot the same rule, guest settings, and flag without a respawn (it replaces the sandbox's whole network policy, keeping its current rules). A running daemon takes the change itself, so its registry keeps the flag. `rlm.spawn(..., bots=True)` on a new bot is the cleaner path.

**Security note.** A bot never holds the owner's full-admin Prime API key: the sandbox API rule injects only the dedicated scoped `prime-bots` key. Scope that key to inference, evals, training, and sandboxes, without sandbox-lifecycle, `/api/v1/secrets/*`, or `egress-policy` permissions, so it can be disabled alone — nested spawns need none of those, since the host broker runs them. Review what runs in bots. The spawn permission itself stays narrower: only a bot spawned with `bots=True` (or granted `bots allow-spawns`) can spawn children, and bots nest two levels deep.

## Harness sync

The owner's global harness state travels into a bot at spawn and wake, and the bot's own refinements merge back after each settled turn. What merges back is quarantined: a bot is untrusted prompt input.

A bot's factual `memory` entries are the only ones that merge into the owner's global state. Each is forced into a `bots/<bot name>` path, tagged with `source_bot_id` provenance, capped at 64 entries and 256 KiB per bot, and never overwrites an entry the owner authored. A bot's `prompt`, `skill`, `subagent`, and `factory` entries never enter the owner's state, so they can never render into an owner session's system prompt. They wait in an inactive per-bot review queue (`<agent-dir>/bots/pending-harness/`), and the bot's own refinement history never enters the owner's either.

The owner reviews the queue with the CLI:

- `prime-agent bots harness-queue list [bot]` shows every queued entry: its kind, id, title, and a content preview, with the queue file's path.
- `prime-agent bots harness-queue approve <bot> <id>` promotes one reviewed entry into the global harness and removes it from the queue. Prefix the id with the kind (`prompt/<id>`) when one id is pending in more than one kind.
- `prime-agent bots harness-queue reject <bot> <id>` drops one entry and records the dismissal, so the same unchanged revision is not queued again. A changed revision queues again.

The bot keeps its own copy of a pending entry in its sandbox, so a review never wipes the bot's own work. Deleting a bot removes its queue.

## Pause policy

The daemon pauses a bot 2 minutes after a settled turn. It does not pause a bot while a message is queued, a turn is running, or a TUI is attached. A pause keeps the bot's state. The next message or attach resumes it:

1. Resume the sandbox if it is paused.
2. Use it as it is if it is already running.
3. Otherwise restore it from its newest durable checkpoint.
4. Otherwise boot a new sandbox.

When the daemon starts, it rebuilds its bot list from the sandbox labels, deletes duplicates (the newest wins), and pauses stray running bots.

With this machine offline, the daemon cannot pause anything. The bot's guest daemon then pauses its own sandbox after `bots.selfPauseMinutes` idle minutes (default 10; `0` disables it): no running turn, no attached client, and no inbound message for that long means nothing can need the bot. It asks an always-on relay to run the pause, named by the `bots.relay.url` setting; with the setting unset the guest never pauses itself. The relay holds the platform key. The bot holds a per-bot token instead, which the platform injects on its pause request through a header rule scoped to the relay's host alone, so no Prime API key ever enters the sandbox. The token and the sandbox id are registered with the relay at every wake (the daemon presents the relay's own token: ask the relay's operator for it and store it with `prime-agent bots relay set`; it stays in the auth storage, not in settings.json). A relay configured after the spawn reaches the bot at its next wake: the daemon then pushes the sandbox's rules too. A resume, by this daemon or by the relay, continues the guest daemon with its sessions intact and re-arms the timer; a sandbox the guest paused is treated like any paused bot.

`rlm_heartbeat` jobs also survive a pause. With `bots.relay.url` set, the guest daemon mirrors every heartbeat's next run time to the relay, using the same per-bot token on the relay host only. The relay resumes a paused bot when one is due. The guest then fires the heartbeat with its normal scheduler, so local timers remain the only firing path and a wake never duplicates a prompt. The guest mirrors the set on boot, after each change and fire, and just before it pauses. Deleting a bot clears its relay schedules.

## Model logins

A bot can run on its owner's subscription logins: Anthropic, OpenAI Codex, GitHub Copilot, and xAI. Every login this machine holds goes into new bots by default, next to the API keys. The tokens never enter the sandbox. Each login's access token is one Prime secret per Prime account (`PRIME_AGENT_LOGIN_<PROVIDER>_<account>`). A header rule sets it on the provider's API host. Codex also sends its account id from a second secret on the same rule. In the bot, the login record holds a placeholder token with no refresh token, so the bot never refreshes.

This machine refreshes a login while at least one running bot uses it. It refreshes when less than 10 minutes or a quarter of the token's life remains. It uses the same auth storage and lock as its own sessions, then updates the secret. Running bots get the new token within a minute, with no restart. A bot that resumes gets a fresh token first.

If a refresh fails, bots keep the current token until it expires, and the daemon logs one warning. The /bots page shows `login stale: <provider>`. After the login expires, a bot turn on it ends with "the owner's <provider> login expired; log in again on the Mac".

MCP server logins go in the same way, after every other credential. Each remote HTTP MCP server with a stored bearer token (an OAuth login or a pasted token) gets one header rule on its endpoint's host, and the bot holds a placeholder bound to that endpoint. A server that the user declared in `mcpServers` is declared in the bot too, with only its URL. A server with `enabled: false` stays out of the bot. A catalog connection (an alias such as `linear-2` too) gets its connection record, which holds no token. The platform allows 32 rule hosts per sandbox: past that limit, MCP logins are left out first, and the daemon logs one warning that names them. OAuth MCP logins refresh like the subscription logins.

Set `bots.inject.<provider>` to `false` in `settings.json` to keep a login or API key out of new bots. For an MCP server, the name is `mcp:<server>`.
