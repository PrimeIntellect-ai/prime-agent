//! The supervisor's bot commands: `spawn_bot`, `delete_bot`, `list_bots`,
//! `refresh_bots`. Workers send them over their supervisor link; the bot
//! manager lives only in the supervisor process.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use pa_types::daemon::DaemonCommand;
use serde_json::{json, Value};

use super::{BotManager, BotRecord, BotRefresh, BotSpec, BotStatus};
use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::supervisor::Supervisor;

/// The refusal while the `bots.enabled` opt-in is off. It addresses the
/// model that called `rlm.spawn`: the opt-in is the user's choice.
pub const BOTS_DISABLED_MESSAGE: &str = "hosted sandbox spawns are off until the user opts in; \
     ask the user to run /bots on or set bots.enabled in the daemon settings.json; \
     do not change this setting yourself";

/// The refusal inside a bot that was not spawned with `bots=True`.
pub const BOT_MAY_NOT_SPAWN_MESSAGE: &str = "this bot may not spawn bots: its owner spawned it \
     without bots=True, and bots nest two levels deep (owner -> bot -> bot). Ask the owner to \
     respawn it with rlm.spawn(..., target=\"sandbox\", bots=True), or to run \
     `prime-agent bots allow-spawns <bot>` on it";

/// The spawn gate. Inside a bot, the nested-spawn context decides (see
/// [`admit_nested_spawn`]); everywhere else, a fresh, strict read of the
/// global `bots.enabled` setting per attempt (unset, malformed, and
/// unreadable settings all refuse).
///
/// # Errors
///
/// Returns [`BOT_MAY_NOT_SPAWN_MESSAGE`] inside a bot that may not spawn
/// bots, and [`BOTS_DISABLED_MESSAGE`] while the opt-in is off.
pub async fn admit_bot_spawn(agent_dir: &Path, bots: bool) -> Result<()> {
    if super::remote_parent::remote_parent_name().is_some() {
        return admit_nested_spawn(agent_dir, bots).await;
    }
    admit_owner_bot_spawn(agent_dir).await
}

/// The gate inside a bot: the nested-spawn context decides.
///
/// # Errors
///
/// Returns [`BOT_MAY_NOT_SPAWN_MESSAGE`] for a bot without the context,
/// and the refusal for a spawn that tries to pass `bots=True` on.
pub async fn admit_nested_spawn(agent_dir: &Path, bots: bool) -> Result<()> {
    let agent_dir = agent_dir.to_path_buf();
    let nested =
        tokio::task::spawn_blocking(move || super::nested::NestedContext::read(&agent_dir))
            .await
            .context("the nested-spawn gate read failed")?;
    if nested.is_none() {
        bail!(BOT_MAY_NOT_SPAWN_MESSAGE);
    }
    if bots {
        bail!(
            "a bot cannot pass bots=True on: bots nest two levels deep \
             (owner -> bot -> bot), so a bot's children never spawn bots"
        );
    }
    Ok(())
}

/// The `bots.enabled` opt-in gate outside a bot.
async fn admit_owner_bot_spawn(agent_dir: &Path) -> Result<()> {
    let agent_dir = agent_dir.to_path_buf();
    let enabled = tokio::task::spawn_blocking(move || {
        pa_core::settings::SettingsManager::create(&agent_dir, &agent_dir).get_bots_enabled()
    })
    .await
    .context("the bots.enabled gate read failed")?;
    if !enabled {
        bail!(BOTS_DISABLED_MESSAGE);
    }
    Ok(())
}

/// The supervisor's own deadline for a bot spawn, send, or delete, inside the
/// worker's wait, so work the worker gave up on never keeps running.
pub const BOT_DEADLINE: std::time::Duration = std::time::Duration::from_mins(13);

/// How long a spawn waits for its task row to show in the bot session's
/// transcript, and how often it re-reads.
const TASK_CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
const TASK_CONFIRM_POLL: std::time::Duration = std::time::Duration::from_secs(2);
/// How many transcript rows the spawn confirmation reads: the task row
/// is the session's first user row, so a tail page always holds it.
const TASK_CONFIRM_ROWS: u64 = 100;

/// Owner and name pairs with a spawn in flight: two concurrent spawns
/// of one name for one owner never both provision.
static SPAWNING: std::sync::Mutex<std::collections::BTreeSet<(String, String)>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

struct NameReservation((String, String));

impl NameReservation {
    fn take(owner_session_id: &str, name: &str) -> Result<Self> {
        let key = (owner_session_id.to_string(), name.to_string());
        let mut spawning = SPAWNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !spawning.insert(key.clone()) {
            bail!("a bot named \"{name}\" is already starting for this session");
        }
        Ok(Self(key))
    }
}

impl Drop for NameReservation {
    fn drop(&mut self) {
        SPAWNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// Each owner's in-flight create bot ids. Held with [`SPAWNING`] under
/// one lock, so the `bots.maxBots` cap counts existing bots plus creates
/// that have not landed in the registry yet: concurrent spawns of one
/// owner all reserve instead of refusing each other, and only the cap
/// turns the extra ones away.
static SPAWNING_OWNERS: std::sync::Mutex<
    std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Reserve one in-flight create (`bot_id`) for `owner_session_id`, then
/// check the owner's `bots.maxBots` cap against the union of `owned`
/// live bot ids and every in-flight create, this one included. A landed
/// bot that still holds its reservation counts once. Concurrent spawns
/// of one owner are all allowed; only the cap refuses.
///
/// # Errors
///
/// Returns an error when the owner is at the cap. The failed reservation
/// is freed again, so it never counts.
fn reserve_owner_slot(
    owner_session_id: &str,
    bot_id: &str,
    owned: &BTreeSet<String>,
    max_bots: usize,
) -> Result<OwnerSlot> {
    let mut owners = SPAWNING_OWNERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let in_flight = owners.entry(owner_session_id.to_string()).or_default();
    in_flight.insert(bot_id.to_string());
    // A landed bot can still hold its reservation: its spawn stays in
    // the hand-off while its registry row already counts as live. The
    // union of the two sets is the cap's count, so a sibling spawn
    // never counts such a bot twice.
    let mut counted = owned.clone();
    counted.extend(in_flight.iter().cloned());
    if counted.len() > max_bots {
        in_flight.remove(bot_id);
        drop(owners);
        bail!(
            "the owner's bot list is full: {} live and {} starting, of \
             bots.maxBots {max_bots} (children a bot spawned count too). Delete a \
             bot or raise bots.maxBots in the daemon settings.json.",
            owned.len(),
            counted.len() - owned.len() - 1
        );
    }
    Ok(OwnerSlot((
        owner_session_id.to_string(),
        bot_id.to_string(),
    )))
}

/// One reserved in-flight create; dropping it frees the slot.
#[derive(Debug)]
struct OwnerSlot((String, String));

impl Drop for OwnerSlot {
    fn drop(&mut self) {
        let mut owners = SPAWNING_OWNERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let empty = owners
            .get_mut(&self.0 .0)
            .is_some_and(|ids| ids.remove(&self.0 .1) && ids.is_empty());
        if empty {
            owners.remove(&self.0 .0);
        }
    }
}

/// One bot as a `list_bots` row. `login_stale` names the owner logins
/// whose refresh failed or that expired.
#[must_use]
pub fn bot_row(
    record: &BotRecord,
    attached: bool,
    login_stale: &[String],
    spawns_bots: bool,
) -> Value {
    let running_ms = record.running_ms_at(super::manager::now_ms());
    json!({
        "botId": record.bot_id,
        "name": record.name,
        "ownerSessionId": record.owner_session_id,
        "sandboxId": record.sandbox_id,
        "status": record.status.as_str(),
        "model": record.model,
        "version": record.version,
        "checkpointId": record.checkpoint_id,
        "createdAt": record.created_at,
        "lastTurnAt": record.last_turn_at,
        "guestSessionId": record.guest_session_id,
        "attached": attached,
        "github": record.github,
        "loginStale": login_stale,
        // The bot may spawn its own bots, or already has children.
        "spawnsBots": spawns_bots,
        "parentBotId": record.parent_bot_id,
        "statusSince": record.status_since,
        // A merged child row carries its own daemon's pause time.
        "pauseAt": super::replies::pause_at(&record.bot_id).or(record.pause_at),
        // The follower's last verdict held the idle pause on background
        // work: the page says so instead of a countdown that resets. A
        // merged child's verdict is its own daemon's, cached in the row.
        "pauseHeld": super::replies::pause_held(&record.bot_id) || record.pause_held,
        "runningMs": running_ms,
        // The closed running intervals: a parent daemon adds the open one itself.
        "closedRunningMs": record.running_ms,
        // An estimate from the bot's size and Prime's published rates.
        "costUsd": running_ms as f64 / 3_600_000.0
            * super::platform::bot_hourly_usd_estimate(record.cpu, record.memory_gb),
        // The bot's size, so a parent daemon merges a nested child's
        // record with the size it runs at.
        "cpu": record.cpu,
        "memoryGb": record.memory_gb,
    })
}

/// The `refresh_bots` reply: one row per bot the registry said ran, and
/// the version a refreshed bot now runs.
fn refresh_reply(rows: &[Value]) -> Value {
    json!({
        "bots": rows,
        "version": super::version::local_version(),
    })
}

/// A bot this daemon manages. A bot that another bot spawned is only a
/// mirror here, unless this daemon runs in that parent bot: the parent
/// bot's daemon owns its lifecycle.
fn own_bot(manager: &BotManager, bot_id: &str) -> Result<BotRecord> {
    let record = manager
        .get(bot_id)
        .ok_or_else(|| anyhow::anyhow!("Unknown bot: {bot_id}"))?;
    if !manager.manages(&record) {
        bail!(
            "the bot {} belongs to another bot; its parent bot pauses and resumes it",
            record.name
        );
    }
    Ok(record)
}

/// Pause a running bot now. Refuses a bot a TUI is attached to.
///
/// # Errors
/// Returns an error for an unknown, attached, or not running bot, a bot
/// another bot spawned, or a failed pause.
pub async fn pause_bot(manager: &BotManager, bot_id: &str) -> Result<BotRecord> {
    let record = own_bot(manager, bot_id)?;
    if manager.attached(bot_id) {
        bail!(
            "the bot {} has an attached view; leave that view to pause it",
            record.name
        );
    }
    if record.status != BotStatus::Running {
        bail!(
            "the bot {} is {}; only a running bot pauses",
            record.name,
            record.status.as_str()
        );
    }
    manager.pause(bot_id).await
}

/// Make a paused bot run again.
///
/// # Errors
/// Returns an error for an unknown bot, a bot another bot spawned, or a failed resume.
pub async fn resume_bot(manager: &BotManager, bot_id: &str) -> Result<BotRecord> {
    own_bot(manager, bot_id)?;
    manager.ensure_running(bot_id).await
}

/// `refresh_bots`: bring every bot the registry says runs to this
/// daemon's prime-agent version, in place. Bots that do not run are not
/// selected, and a bot that pauses while the refresh waits for its lock
/// is skipped, never woken: it installs the version on its next wake.
/// Mirrored children another bot's daemon owns are not selected either:
/// they upgrade on their next wake. The bots refresh concurrently, each
/// inside the manager's own operation budget, so one slow sandbox cannot
/// stretch the pass by more than one budget. Each row reports one bot:
/// refreshed to a version, skipped with its status, or failed with the
/// error.
pub async fn refresh_bots(manager: &BotManager) -> Vec<Value> {
    let running: Vec<BotRecord> = manager
        .list()
        .into_iter()
        .filter(|record| record.status == BotStatus::Running && manager.manages(record))
        .collect();
    futures::future::join_all(running.into_iter().map(|record| async move {
        let (bot_id, name) = (record.bot_id.clone(), record.name.clone());
        match manager.refresh_running(&bot_id).await {
            Ok(BotRefresh::Refreshed(record)) => json!({
                "botId": record.bot_id,
                "name": record.name,
                "outcome": "refreshed",
                "status": record.status.as_str(),
                "version": record.version,
            }),
            Ok(BotRefresh::Skipped(record, status)) => json!({
                "botId": record.bot_id,
                "name": record.name,
                "outcome": "skipped",
                "status": status,
            }),
            Err(error) => json!({
                "botId": bot_id,
                "name": name,
                "outcome": "failed",
                "error": format!("{error:#}"),
            }),
        }
    }))
    .await
}

/// Hand a freshly spawned bot its task: open the link, set the
/// owner's depth limit, deliver the initial prompt, and confirm the
/// prompt reached the guest session's transcript. The send's receipt
/// only proves the guest daemon admitted the command; the
/// confirmation proves the session kept the task. A spawn whose task
/// row never lands fails, so no bot starts as a silent empty session.
///
/// # Errors
///
/// Returns an error when the link, the depth limit, the send, or the
/// confirmation fails; the caller deletes the bot.
pub(crate) async fn hand_off_task(
    manager: &BotManager,
    record: &BotRecord,
    prompt: &str,
    rlm_max_depth: u64,
) -> Result<()> {
    let mut client = super::guest::GuestClient::connect(manager, record)
        .await
        .context("the bot did not get its task")?;
    // The owner's depth limit holds inside the bot's own daemon.
    client
        .command(&DaemonCommand::SetRlmMaxDepth {
            id: None,
            active_session_id: record.guest_session_id.clone(),
            max_depth: rlm_max_depth,
            global: None,
            rest: serde_json::Map::default(),
        })
        .await
        .map_err(|error| anyhow::anyhow!("the bot did not take its depth limit: {error}"))?;
    super::send::send_task(&mut client, &record.guest_session_id, prompt)
        .await
        .map_err(|error| anyhow::anyhow!("the bot did not get its task: {error}"))?;
    confirm_task_row(manager, &mut client, record).await
}

/// Confirm the spawn's task row reached the bot session's transcript.
/// The session id is re-read every poll, so a session swapped under
/// the spawn (a wake that replaced the sandbox and opened a new
/// session) cannot hide a lost task: the row must sit in the session
/// the record names now.
///
/// # Errors
///
/// Returns an error when the row does not appear within
/// [`TASK_CONFIRM_TIMEOUT`].
async fn confirm_task_row(
    manager: &BotManager,
    client: &mut super::guest::GuestClient,
    record: &BotRecord,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + TASK_CONFIRM_TIMEOUT;
    loop {
        let session = manager.get(&record.bot_id).map_or_else(
            || record.guest_session_id.clone(),
            |current| current.guest_session_id,
        );
        let read = client
            .command(&DaemonCommand::GetSessionMessages {
                id: None,
                active_session_id: session,
                start: -i64::try_from(TASK_CONFIRM_ROWS)?,
                limit: TASK_CONFIRM_ROWS,
                roles: vec!["user".to_string()],
                session_file: None,
                rest: serde_json::Map::default(),
            })
            .await;
        if let Ok(page) = read {
            let landed = page["messages"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| {
                    crate::types::message_text(&row["message"])
                        .starts_with(super::send::TASK_PROMPT_PREFIX)
                })
            });
            if landed {
                return Ok(());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "the bot session never showed its task row within {TASK_CONFIRM_TIMEOUT:?}; \
                 the spawn is refused"
            );
        }
        tokio::time::sleep(TASK_CONFIRM_POLL).await;
    }
}

impl Supervisor {
    /// `spawn_bot`: gate, provision, then hand the bot its first prompt.
    /// A first prompt that does not certainly arrive deletes the bot, so
    /// a failed spawn leaves nothing billing.
    pub(crate) async fn handle_spawn_bot(
        self: &Arc<Self>,
        command_id: &str,
        command: &DaemonCommand,
    ) -> DaemonResponse {
        let DaemonCommand::SpawnBot {
            name,
            owner_session_id,
            model,
            thinking,
            prompt,
            rlm_max_depth,
            github,
            bots,
            cpu,
            memory_gb,
            ..
        } = command
        else {
            return response_failure(Some(command_id), "spawn_bot", "invalid command", None);
        };
        let spec = BotSpec {
            bot_id: uuid::Uuid::new_v4().to_string(),
            name: name.clone(),
            owner_session_id: owner_session_id.clone(),
            model: model.clone(),
            thinking: thinking.clone(),
            prompt: prompt.clone(),
            github: false,
            git_identity: None,
            bots: *bots,
            cpu: *cpu,
            memory_gb: *memory_gb,
        };
        match self.spawn_bot(spec, *github, *rlm_max_depth).await {
            Ok(record) => response_success(
                Some(command_id),
                "spawn_bot",
                Some(bot_row(&record, false, &[], record.bots)),
            ),
            Err(error) => {
                response_failure(Some(command_id), "spawn_bot", &format!("{error:#}"), None)
            }
        }
    }

    async fn spawn_bot(
        self: &Arc<Self>,
        mut spec: BotSpec,
        github: Option<bool>,
        rlm_max_depth: u64,
    ) -> Result<BotRecord> {
        let agent_dir = &self.options.agent_dir;
        admit_bot_spawn(agent_dir, spec.bots).await?;
        let dir = agent_dir.clone();
        let nested = tokio::task::spawn_blocking({
            let dir = dir.clone();
            move || super::nested::NestedContext::read(&dir)
        })
        .await
        .context("the nested-spawn context read failed")?;
        let nested_for_github = nested.clone();
        (spec.github, spec.git_identity) = tokio::task::spawn_blocking(move || {
            // Inside a bot, GitHub access is what the bot's own sandbox
            // rule can pass on, not this daemon's settings.
            if let Some(context) = nested_for_github.as_ref() {
                let inherited = context.network_rules.contains_key(super::github::GIT_HOST);
                return match github {
                    Some(true) if !inherited => Err(anyhow::anyhow!(
                        "this bot has no GitHub access to pass on: its sandbox has no \
                         GitHub header rule. Spawn the child without github."
                    )),
                    Some(true) => Ok((true, super::github::git_identity(&dir))),
                    Some(false) => Ok((false, super::github::git_identity(&dir))),
                    None => Ok((inherited, super::github::git_identity(&dir))),
                };
            }
            super::github::for_spawn(&dir, github)
        })
        .await
        .context("the GitHub settings read failed")??;
        let spec = &spec;
        let manager = super::manager_for(agent_dir)?;
        let _reservation = NameReservation::take(&spec.owner_session_id, &spec.name)?;
        if manager
            .list()
            .iter()
            .any(|bot| bot.owner_session_id == spec.owner_session_id && bot.name == spec.name)
        {
            bail!(
                "a bot named \"{}\" already exists for this session",
                spec.name
            );
        }
        // The owner's bot list cap, children included. Inside a bot, the
        // context's owner label names every bot of the same owner, so the
        // count covers the owner's own bots too.
        let (count_owner, max_bots) = if let Some(context) = nested.as_ref() {
            (context.owner_session_id.clone(), context.max_bots)
        } else {
            let dir = agent_dir.clone();
            let owner = spec.owner_session_id.clone();
            let max = tokio::task::spawn_blocking(move || {
                pa_core::settings::SettingsManager::create(&dir, &dir).get_bots_max_bots() as usize
            })
            .await
            .context("the bots.maxBots read failed")?;
            (owner, max)
        };
        // The cap counts this owner's live bots plus its in-flight
        // creates, this one included, so concurrent spawns under
        // different names cannot both pass it — and no longer refuse
        // each other.
        let owned = manager.owner_bot_ids(&count_owner).await?;
        let _owner_slot = reserve_owner_slot(&count_owner, &spec.bot_id, &owned, max_bots)?;
        let started = tokio::time::timeout(BOT_DEADLINE, async {
            let record = manager.spawn(spec).await?;
            // A create another daemon started for the same owner can land
            // between the cap read and ours. The platform list is the
            // truth, so an owner the race pushed past the cap loses this
            // new bot rather than keeping one too many.
            let owned_now = manager.owner_bot_ids(&count_owner).await?;
            if owned_now.len() > max_bots {
                bail!(
                    "the owner's bot list filled while this bot started: {} of \
                     bots.maxBots {max_bots}",
                    owned_now.len()
                );
            }
            hand_off_task(&manager, &record, &spec.prompt, rlm_max_depth).await?;
            anyhow::Ok(record)
        })
        .await
        .unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "the bot did not start within {BOT_DEADLINE:?}"
            ))
        });
        match started {
            // The bot now runs a turn; follow it to deliver its reply.
            Ok(record) => {
                self.follow_bot(&record.bot_id);
                Ok(record)
            }
            // A failed spawn leaves nothing billing, whatever step it reached.
            Err(error) => {
                let cleanup = match manager.delete(&spec.bot_id).await {
                    Ok(()) => "the failed bot was deleted".to_string(),
                    Err(delete_error) => {
                        let same = error.chain().last().map(ToString::to_string)
                            == delete_error.chain().last().map(ToString::to_string);
                        if same {
                            "the failed bot could not be deleted (the same error)".to_string()
                        } else {
                            format!("the failed bot could not be deleted: {delete_error:#}")
                        }
                    }
                };
                Err(anyhow::anyhow!(
                    "the bot did not start: {error:#}; {cleanup}"
                ))
            }
        }
    }

    /// `allow_bot_spawns`: give one running bot the ability to spawn bots.
    /// The daemon owns the registry, so the grant lands in the same writer
    /// the lifecycle uses (`prime-agent bots allow-spawns` routes here).
    pub(crate) async fn handle_allow_bot_spawns(
        self: &Arc<Self>,
        command_id: &str,
        command: &DaemonCommand,
    ) -> DaemonResponse {
        let DaemonCommand::AllowBotSpawns { bot, .. } = command else {
            return response_failure(
                Some(command_id),
                "allow_bot_spawns",
                "invalid command",
                None,
            );
        };
        let granted = async {
            let manager = super::manager_for(&self.options.agent_dir)?;
            let bot_id = manager
                .list()
                .into_iter()
                .find(|record| &record.bot_id == bot)
                .or_else(|| {
                    let named: Vec<_> = manager
                        .list()
                        .into_iter()
                        .filter(|record| &record.name == bot)
                        .collect();
                    (named.len() == 1).then(|| named[0].clone())
                })
                .map(|record| record.bot_id)
                .ok_or_else(|| anyhow::anyhow!("No bot named {bot:?}."))?;
            let record = tokio::time::timeout(BOT_DEADLINE, manager.allow_spawns(&bot_id))
                .await
                .map_err(|_| {
                    anyhow::anyhow!("the bot was not granted spawns within {BOT_DEADLINE:?}")
                })??;
            anyhow::Ok(record)
        }
        .await;
        match granted {
            Ok(record) => response_success(
                Some(command_id),
                "allow_bot_spawns",
                Some(bot_row(&record, false, &[], record.bots)),
            ),
            Err(error) => response_failure(
                Some(command_id),
                "allow_bot_spawns",
                &format!("{error:#}"),
                None,
            ),
        }
    }

    /// `delete_bot`: delete one bot its owner names.
    pub(crate) async fn handle_delete_bot(
        self: &Arc<Self>,
        command_id: &str,
        command: &DaemonCommand,
    ) -> DaemonResponse {
        let DaemonCommand::DeleteBot {
            bot_id,
            owner_session_id,
            ..
        } = command
        else {
            return response_failure(Some(command_id), "delete_bot", "invalid command", None);
        };
        let deleted = async {
            let manager = super::manager_for(&self.options.agent_dir)?;
            let record = manager
                .list()
                .into_iter()
                .find(|bot| &bot.bot_id == bot_id && &bot.owner_session_id == owner_session_id)
                .ok_or_else(|| anyhow::anyhow!("Unknown bot: {bot_id}"))?;
            tokio::time::timeout(BOT_DEADLINE, manager.delete(&record.bot_id))
                .await
                .map_err(|_| {
                    anyhow::anyhow!("the bot was not deleted within {BOT_DEADLINE:?}")
                })??;
            anyhow::Ok(record)
        }
        .await;
        match deleted {
            Ok(record) => response_success(
                Some(command_id),
                "delete_bot",
                Some(bot_row(&record, false, &[], record.bots)),
            ),
            Err(error) => {
                response_failure(Some(command_id), "delete_bot", &format!("{error:#}"), None)
            }
        }
    }

    /// `pause_bot`: pause one bot now (the `/bots` page's `p`).
    pub(crate) async fn handle_pause_bot(
        self: &Arc<Self>,
        command_id: &str,
        bot_id: &str,
    ) -> DaemonResponse {
        let paused = match super::manager_for(&self.options.agent_dir) {
            Ok(manager) => pause_bot(&manager, bot_id).await.map(|record| {
                let stale = manager.login_stale(&record);
                (record, stale)
            }),
            Err(error) => Err(error),
        };
        match paused {
            Ok((record, stale)) => response_success(
                Some(command_id),
                "pause_bot",
                Some(bot_row(&record, false, &stale, record.bots)),
            ),
            Err(error) => {
                response_failure(Some(command_id), "pause_bot", &format!("{error:#}"), None)
            }
        }
    }

    /// `resume_bot`: make one bot run; the follower pauses it again after the idle grace.
    pub(crate) async fn handle_resume_bot(
        self: &Arc<Self>,
        command_id: &str,
        bot_id: &str,
    ) -> DaemonResponse {
        let manager = match super::manager_for(&self.options.agent_dir) {
            Ok(manager) => manager,
            Err(error) => {
                return response_failure(
                    Some(command_id),
                    "resume_bot",
                    &format!("{error:#}"),
                    None,
                )
            }
        };
        let resumed = resume_bot(&manager, bot_id).await;
        // A resume can wake the sandbox and fail later (the install): the
        // follower then still pauses the running bot after the idle grace.
        if manager
            .get(bot_id)
            .is_some_and(|record| record.status == BotStatus::Running && manager.manages(&record))
        {
            self.follow_bot(bot_id);
        }
        match resumed {
            Ok(record) => {
                let stale = manager.login_stale(&record);
                response_success(
                    Some(command_id),
                    "resume_bot",
                    Some(bot_row(
                        &record,
                        manager.attached(bot_id),
                        &stale,
                        record.bots,
                    )),
                )
            }
            Err(error) => {
                response_failure(Some(command_id), "resume_bot", &format!("{error:#}"), None)
            }
        }
    }

    /// `refresh_bots`: bring every running bot to this daemon's version,
    /// in place.
    pub(crate) async fn handle_refresh_bots(self: &Arc<Self>, command_id: &str) -> DaemonResponse {
        let type_name = "refresh_bots";
        // No registry: no bot was ever spawned here, so skip the credential
        // read and answer empty (the caller prints "no running bots").
        if !super::registry::BotRegistry::path_in(&self.options.agent_dir).exists() {
            let empty = refresh_reply(&[]);
            return response_success(Some(command_id), type_name, Some(empty));
        }
        let manager = match super::manager_for(&self.options.agent_dir) {
            Ok(manager) => manager,
            Err(error) => {
                return response_failure(Some(command_id), type_name, &format!("{error:#}"), None)
            }
        };
        let rows = refresh_bots(&manager).await;
        response_success(Some(command_id), type_name, Some(refresh_reply(&rows)))
    }

    /// `list_bots`: every bot, or one owner's.
    pub(crate) fn handle_list_bots(
        self: &Arc<Self>,
        command_id: &str,
        command: &DaemonCommand,
    ) -> DaemonResponse {
        let DaemonCommand::ListBots {
            owner_session_id, ..
        } = command
        else {
            return response_failure(Some(command_id), "list_bots", "invalid command", None);
        };
        // No registry: no bot was ever spawned here, so skip the credential
        // read. The empty answer is marked, so a caller cannot mistake a
        // lost guest registry for "this bot deleted its children".
        if !super::registry::BotRegistry::path_in(&self.options.agent_dir).exists() {
            return response_success(
                Some(command_id),
                "list_bots",
                Some(json!({ "bots": [], "registry": false })),
            );
        }
        let manager = match super::manager_for(&self.options.agent_dir) {
            Ok(manager) => manager,
            Err(error) => {
                return response_failure(Some(command_id), "list_bots", &format!("{error:#}"), None)
            }
        };
        let bots = manager.list();
        // The bots that have children (a merged child row names its parent).
        let parents: std::collections::BTreeSet<&str> = bots
            .iter()
            .filter_map(|bot| bot.parent_bot_id.as_deref())
            .collect();
        let rows: Vec<Value> = bots
            .iter()
            .filter(|bot| {
                owner_session_id
                    .as_ref()
                    .is_none_or(|owner| &bot.owner_session_id == owner)
            })
            .map(|bot| {
                bot_row(
                    bot,
                    manager.attached(&bot.bot_id),
                    &manager.login_stale(bot),
                    bot.bots || parents.contains(bot.bot_id.as_str()),
                )
            })
            .collect();
        response_success(Some(command_id), "list_bots", Some(json!({ "bots": rows })))
    }

    /// The bot a `send_message` target names, if any.
    pub(crate) fn bot_target(&self, target: &str) -> Option<BotRecord> {
        let agent_dir = &self.options.agent_dir;
        if !super::registry::BotRegistry::path_in(agent_dir).exists() {
            return None;
        }
        super::manager_for(agent_dir).ok()?.get(target)
    }
}

impl Supervisor {
    /// The `/secrets` commands. Each answers with the current list; a
    /// change first sends running and paused bots their new header rules
    /// (retries run in the background).
    pub(crate) async fn handle_bot_secrets(
        self: &Arc<Self>,
        command_id: &str,
        command: &DaemonCommand,
    ) -> DaemonResponse {
        let type_name = crate::protocol::command_type_name(command);
        let agent_dir = self.options.agent_dir.clone();
        let changed = !matches!(command, DaemonCommand::ListBotSecrets { .. });
        // One change at a time: each one reads the settings and the auth
        // storage fresh, so no change saves over another one's.
        let _change = SECRETS_CHANGE.lock().await;
        let result = match command {
            DaemonCommand::ListBotSecrets { .. } => Ok(()),
            DaemonCommand::SetBotSecretInject { name, inject, .. } => {
                let (name, inject) = (name.clone(), *inject);
                let dir = agent_dir.clone();
                blocking(move || {
                    pa_core::settings::SettingsManager::create(&dir, &dir)
                        .set_bots_inject(&name, inject)
                })
                .await
            }
            DaemonCommand::AddBotSecret {
                name,
                host,
                header,
                scheme,
                value,
                ..
            } => {
                let new = super::secrets::NewSecret {
                    name: name.clone(),
                    host: host.clone(),
                    header: header.clone(),
                    scheme: scheme.clone(),
                    value: value.clone(),
                };
                let dir = agent_dir.clone();
                blocking(move || super::secrets::add(&dir, &owner_of(&dir), &new)).await
            }
            DaemonCommand::RemoveBotSecret { name, .. } => {
                super::secrets::remove(&agent_dir, name).await
            }
            _ => Err(anyhow::anyhow!("invalid command")),
        };
        if let Err(error) = result {
            return response_failure(Some(command_id), type_name, &format!("{error:#}"), None);
        }
        if changed {
            if super::registry::BotRegistry::path_in(&agent_dir).exists() {
                refresh_bot_rules(&agent_dir).await;
            } else {
                delete_unused_secrets(&agent_dir).await;
            }
        }
        let dir = agent_dir.clone();
        match blocking(move || {
            Ok(super::secrets::view_rows(&super::secrets::view_plan(
                &dir,
                &owner_of(&dir),
            )))
        })
        .await
        {
            Ok(mut rows) => {
                rows["staleBots"] = json!(*lock_failures());
                response_success(Some(command_id), type_name, Some(rows))
            }
            Err(error) => {
                response_failure(Some(command_id), type_name, &format!("{error:#}"), None)
            }
        }
    }
}

/// Serializes the `/secrets` changes and the rules refresh passes they
/// start.
static SECRETS_CHANGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// The newest refresh run: an older run stops retrying once a newer one starts.
static RULES_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The bots that kept old header rules after the last refresh, with why.
static RULES_FAILURES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// How long the refresh waits before each retry of a failed bot.
const RULES_RETRY_DELAYS: [std::time::Duration; 2] = [
    std::time::Duration::from_secs(15),
    std::time::Duration::from_secs(60),
];

fn lock_failures() -> std::sync::MutexGuard<'static, Vec<String>> {
    RULES_FAILURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Send every bot its new header rules; while some bot kept its old ones,
/// retry in the background. The first pass runs before the change
/// answers, so the answer reports it. The bots still failing after the
/// retries are listed by `/secrets`. A retry waits without the change
/// lock, and a newer change ends the older run's retries, so a new change
/// reaches the bots at once.
async fn refresh_bot_rules(agent_dir: &Path) {
    use std::sync::atomic::Ordering;
    let generation = RULES_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let manager = match super::manager_for(agent_dir) {
        Ok(manager) => manager,
        Err(error) => {
            *lock_failures() = vec![format!("all bots: {error:#}")];
            return;
        }
    };
    if refresh_pass(&manager, agent_dir, generation, false).await {
        return;
    }
    let agent_dir = agent_dir.to_path_buf();
    tokio::spawn(async move {
        for (retry, delay) in RULES_RETRY_DELAYS.into_iter().enumerate() {
            tokio::time::sleep(delay).await;
            let last = retry + 1 == RULES_RETRY_DELAYS.len();
            // Like the first pass, under the change lock: a change cannot
            // write new settings while this pass deletes the secrets they
            // leave unused.
            let _change = SECRETS_CHANGE.lock().await;
            if refresh_pass(&manager, &agent_dir, generation, last).await {
                return;
            }
        }
    });
}

/// One pass of the refresh run `generation`. True when the run is over:
/// every bot got its rules (then no bot names a replaced or turned-off
/// custom secret, so those are deleted), or a newer run started. Runs
/// under [`SECRETS_CHANGE`], so the settings stay the ones it applied.
async fn refresh_pass(manager: &BotManager, agent_dir: &Path, generation: u64, last: bool) -> bool {
    use std::sync::atomic::Ordering;
    if RULES_GENERATION.load(Ordering::SeqCst) != generation {
        return true;
    }
    let failures = manager.refresh_network_rules().await;
    let done = failures.is_empty();
    if done || last {
        for failure in &failures {
            eprintln!("bot secrets: kept the old header rules for {failure}");
        }
    }
    *lock_failures() = failures;
    // Rules this refresh did not reach keep naming the old secrets, so
    // those stay while such rules are live: a child bot keeps the rules
    // its parent gave it, and a paused bot that spawns bots keeps the
    // nested context its next children inherit (rewritten only while it
    // runs).
    let unreached = manager.list().iter().any(|bot| match bot.status {
        BotStatus::Running => !manager.manages(bot),
        BotStatus::Paused => !manager.manages(bot) || bot.bots,
        _ => false,
    });
    if done && !unreached {
        delete_unused_secrets(agent_dir).await;
    }
    done
}

/// Delete the custom platform secrets no bot names any more. Best effort:
/// a failure leaves them for the next change.
async fn delete_unused_secrets(agent_dir: &Path) {
    if let Err(error) = super::secrets::delete_unused(agent_dir).await {
        eprintln!("bot secrets: unused platform secrets were not deleted: {error:#}");
    }
}

/// The Prime account fingerprint that names its GitHub secrets; empty
/// without a Prime credential (the view then lists no GitHub secret names).
fn owner_of(agent_dir: &Path) -> String {
    super::prime_client(agent_dir)
        .map(|(_, owner)| owner)
        .unwrap_or_default()
}

/// Run blocking settings and auth storage work off the runtime.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("the secrets task failed")?
}

#[cfg(test)]
mod tests {
    use super::super::tests::{guest_auth, setup, spec};
    use super::super::version;
    use super::*;

    /// Concurrent spawns of one owner reserve instead of refusing each
    /// other; only the `bots.maxBots` cap turns extra ones away, counting
    /// live bots plus in-flight creates. A dropped or refused reservation
    /// frees its count.
    #[test]
    fn concurrent_spawns_of_one_owner_run_up_to_the_cap() {
        let owner = "owner-concurrent";
        let none = std::collections::BTreeSet::new();
        // Three concurrent spawns fit a cap of three.
        let _first = super::reserve_owner_slot(owner, "bot-1", &none, 3).unwrap();
        let second = super::reserve_owner_slot(owner, "bot-2", &none, 3).unwrap();
        let third = super::reserve_owner_slot(owner, "bot-3", &none, 3).unwrap();
        let refused = super::reserve_owner_slot(owner, "bot-4", &none, 3)
            .expect_err("the fourth spawn is past the cap");
        assert!(
            refused.to_string().contains("bot list is full"),
            "{refused}"
        );
        // A dropped reservation frees its count.
        drop(second);
        super::reserve_owner_slot(owner, "bot-5", &none, 3).unwrap();
        // The live count adds in: an owner at the cap has no room left.
        let full = ["bot-x", "bot-y", "bot-z"]
            .into_iter()
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>();
        let refused = super::reserve_owner_slot(owner, "bot-6", &full, 3)
            .expect_err("the live bots fill the cap");
        assert!(
            refused.to_string().contains("bot list is full"),
            "{refused}"
        );
        // A refused reservation never counts: a freed slot still fits.
        drop(third);
        super::reserve_owner_slot(owner, "bot-7", &none, 3).unwrap();
    }

    /// A landed bot that still holds its reservation (its spawn is in
    /// the hand-off) counts once, not twice: the cap counts the union of
    /// live and in-flight ids, so a sibling spawn is not refused under
    /// the cap.
    #[test]
    fn a_landed_bot_still_holding_its_slot_counts_once() {
        let owner = "owner-concurrent-landed";
        let none = std::collections::BTreeSet::new();
        let _landed = super::reserve_owner_slot(owner, "bot-landed", &none, 2).unwrap();
        let live = ["bot-landed"]
            .into_iter()
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>();
        super::reserve_owner_slot(owner, "bot-next", &live, 2)
            .expect("the landed bot counts once, so the second spawn fits");
    }

    #[tokio::test(start_paused = true)]
    async fn pause_refuses_an_attached_bot_and_resume_runs_it_again() {
        let (_dir, _platform, manager) = setup();
        manager.spawn(&spec("bot-a")).await.unwrap();

        let guard = manager.attach_guard("bot-a");
        assert!(
            pause_bot(&manager, "bot-a").await.is_err(),
            "an attached bot does not pause"
        );
        assert_eq!(manager.get("bot-a").unwrap().status, BotStatus::Running);
        drop(guard);

        let paused = pause_bot(&manager, "bot-a").await.unwrap();
        assert_eq!(paused.status, BotStatus::Paused);
        let paused_since = manager.get("bot-a").unwrap().status_since;
        assert!(paused_since.is_some());
        assert!(
            pause_bot(&manager, "bot-a").await.is_err(),
            "a paused bot does not pause"
        );

        let resumed = resume_bot(&manager, "bot-a").await.unwrap();
        assert_eq!(resumed.status, BotStatus::Running);
    }

    #[tokio::test(start_paused = true)]
    async fn the_row_prices_only_the_running_time() {
        let (_dir, _platform, manager) = setup();
        manager.spawn(&spec("bot-a")).await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let ran = pause_bot(&manager, "bot-a").await.unwrap().running_ms;
        assert_eq!(
            ran,
            manager.get("bot-a").unwrap().running_ms,
            "the reply matches the registry"
        );
        assert!(ran >= 50, "{ran}");

        std::thread::sleep(std::time::Duration::from_millis(50));
        let row = bot_row(&manager.get("bot-a").unwrap(), false, &[], false);
        assert_eq!(row["runningMs"], ran, "a paused bot adds no time");
        let cost = row["costUsd"].as_f64().unwrap();
        let expected = ran as f64 / 3_600_000.0 * super::super::platform::BOT_HOURLY_USD_ESTIMATE;
        assert!(cost > 0.0 && (cost - expected).abs() < 1e-12, "{cost}");

        resume_bot(&manager, "bot-a").await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let row = bot_row(&manager.get("bot-a").unwrap(), false, &[], false);
        assert!(row["runningMs"].as_i64().unwrap() >= ran + 50, "{row}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_row_prices_the_requested_size() {
        let (_dir, _platform, manager) = setup();
        // Prime's published rates recomputed here as the oracle.
        let sized_hourly = 4.0 * 0.02 + 8.0 * 0.0125 + 20.0 * 0.0002;
        let default_hourly = 2.0 * 0.02 + 4.0 * 0.0125 + 20.0 * 0.0002;
        let mut sized = spec("bot-a");
        sized.cpu = Some(4);
        sized.memory_gb = Some(8);
        manager.spawn(&sized).await.unwrap();
        // `running_ms` reads the wall clock, so seed a measurable
        // interval: a pause in the spawn's own millisecond would price
        // the bot at a valid zero.
        std::thread::sleep(std::time::Duration::from_millis(50));
        pause_bot(&manager, "bot-a").await.unwrap();
        let record = manager.get("bot-a").unwrap();
        let row = bot_row(&record, false, &[], false);
        let cost = row["costUsd"].as_f64().unwrap();
        let expected = record.running_ms as f64 / 3_600_000.0 * sized_hourly;
        assert!(cost > 0.0 && (cost - expected).abs() < 1e-12, "{cost}");

        // An omitted size prices at the default estimate.
        manager.spawn(&spec("bot-b")).await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        pause_bot(&manager, "bot-b").await.unwrap();
        let record = manager.get("bot-b").unwrap();
        let row = bot_row(&record, false, &[], false);
        let cost = row["costUsd"].as_f64().unwrap();
        let expected = record.running_ms as f64 / 3_600_000.0 * default_hourly;
        assert!(cost > 0.0 && (cost - expected).abs() < 1e-12, "{cost}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_off_process_ends_the_running_time_at_its_checkpoint() {
        let (dir, platform, manager) = setup();
        let mut bot = manager.spawn(&spec("bot-a")).await.unwrap();
        // The bot ran from an hour ago and paused itself ten minutes in,
        // while this daemon was down; the pause took a checkpoint then.
        let since = bot.status_since.unwrap() - 3_600_000;
        bot.status_since = Some(since);
        let mut registry = super::super::registry::BotRegistry::load(dir.path()).unwrap();
        registry.put(bot.clone()).unwrap();
        let sandbox = bot.sandbox_id.clone().unwrap();
        platform.state().sandboxes.get_mut(&sandbox).unwrap().status = BotStatus::Paused;
        let paused_at = since + 600_000;
        let stamp = crate::util::iso_from_unix_ms(u64::try_from(paused_at).unwrap());
        platform.external_checkpoint_at(&sandbox, true, &stamp);
        let platform: std::sync::Arc<dyn super::super::platform::BotPlatform> = platform;
        let manager = BotManager::new(dir.path(), platform).unwrap();

        let resumed = manager.ensure_running("bot-a").await.unwrap();
        assert_eq!(
            resumed.running_ms, 600_000,
            "only the time up to the pause counts"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_bots_upgrades_the_running_bot_and_skips_the_paused_one() {
        let (_dir, platform, manager) = setup();
        manager.spawn(&spec("bot-a")).await.unwrap();
        manager.spawn(&spec("bot-b")).await.unwrap();
        pause_bot(&manager, "bot-b").await.unwrap();
        // The Mac upgraded while one bot ran and the other slept: both
        // guests report an older version than this binary.
        let sandboxes: Vec<String> = ["bot-a", "bot-b"]
            .into_iter()
            .map(|bot| manager.get(bot).unwrap().sandbox_id.unwrap())
            .collect();
        for sandbox in &sandboxes {
            platform
                .state()
                .guest_versions
                .insert(sandbox.clone(), "0.0.1".into());
        }
        // The running bot's guest daemon answers an idle session: only
        // that report lets the in-place refresh run.
        platform.state().guest_states.insert(
            sandboxes[0].clone(),
            serde_json::json!({ "isStreaming": false, "sessionActions": { "queuedCount": 0 } }),
        );
        let installs = platform.state().installs;

        let rows = refresh_bots(&manager).await;
        assert_eq!(rows.len(), 1, "only the running bot was selected: {rows:?}");
        assert_eq!(rows[0]["name"], "helper");
        assert_eq!(rows[0]["outcome"], "refreshed");
        assert_eq!(rows[0]["version"], version::local_version());
        assert_eq!(platform.state().installs, installs + 1);
        assert_eq!(
            platform.state().guest_versions[&sandboxes[0]],
            version::local_version()
        );
        // The paused bot slept through the refresh: old guest, still paused.
        assert_eq!(platform.state().guest_versions[&sandboxes[1]], "0.0.1");
        assert_eq!(manager.get("bot-b").unwrap().status, BotStatus::Paused);

        // A bot that no longer runs is skipped, never woken: it installs
        // the version on its next wake.
        pause_bot(&manager, "bot-a").await.unwrap();
        let BotRefresh::Skipped(skipped, status) = manager.refresh_running("bot-a").await.unwrap()
        else {
            panic!("a bot that paused meanwhile is skipped");
        };
        assert_eq!(status, "paused");
        assert_eq!(skipped.status, BotStatus::Paused);
        assert_eq!(platform.state().installs, installs + 1, "no upgrade ran");

        // An unknown bot is an error, not a silent skip.
        assert!(manager.refresh_running("bot-x").await.is_err());
    }

    /// A guest that runs a turn or background work is skipped as busy:
    /// the install stops its daemon, so a running answer must not be
    /// killed mid-flight. The bot installs the version on its next wake.
    #[tokio::test(start_paused = true)]
    async fn refresh_skips_a_busy_guest_instead_of_killing_its_turn() {
        let (_dir, platform, manager) = setup();
        // A runtime id, never a literal: the pause secret name derives
        // from it through an HMAC, and a literal would read as a
        // hard-coded key to the scanner.
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox = manager.get(&bot_id).unwrap().sandbox_id.unwrap();
        platform
            .state()
            .guest_versions
            .insert(sandbox.clone(), "0.0.1".into());
        // The guest's own daemon says the session streams a turn.
        platform.state().guest_states.insert(
            sandbox,
            serde_json::json!({ "isStreaming": true, "sessionActions": { "queuedCount": 0 } }),
        );
        let installs = platform.state().installs;

        let BotRefresh::Skipped(record, status) = manager.refresh_running(&bot_id).await.unwrap()
        else {
            panic!("a busy bot is skipped");
        };
        assert_eq!(status, "busy");
        assert_eq!(record.status, BotStatus::Running, "the bot keeps running");
        assert_eq!(platform.state().installs, installs, "no upgrade ran");
        assert_eq!(
            platform.state().guest_versions[&record.sandbox_id.clone().unwrap()],
            "0.0.1"
        );

        // Once the turn settles, the same refresh upgrades it in place.
        platform.state().guest_states.insert(
            record.sandbox_id.clone().unwrap(),
            serde_json::json!({ "isStreaming": false, "sessionActions": { "queuedCount": 0 } }),
        );
        let BotRefresh::Refreshed(record) = manager.refresh_running(&bot_id).await.unwrap() else {
            panic!("the idle bot upgrades");
        };
        assert_eq!(record.version, version::local_version());
        assert_eq!(platform.state().installs, installs + 1);
    }

    /// A refresh with the relay configured only after the spawn still
    /// arms the guest's idle self-pause: the token is minted with its
    /// platform secret, and the sandbox's rules carry the relay pause
    /// rule, without which every pause request would authenticate with
    /// the placeholder and fail.
    #[tokio::test(start_paused = true)]
    async fn a_refresh_arms_the_relay_pause_rule() {
        let (dir, platform, manager) = setup();
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let spawned = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox = spawned.sandbox_id.clone().unwrap();
        assert!(spawned.pause_token.is_none(), "no relay, no token");
        platform
            .state()
            .guest_versions
            .insert(sandbox.clone(), "0.0.1".into());
        platform.state().guest_states.insert(
            sandbox.clone(),
            serde_json::json!({ "isStreaming": false, "sessionActions": { "queuedCount": 0 } }),
        );
        // The relay is configured only now, after the spawn's rules were
        // set: the refresh must arm what the wake would have.
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::json!({
                "bots": { "relay": { "url": "https://relay.example" }, "selfPauseMinutes": 3 }
            })
            .to_string(),
        )
        .unwrap();

        let BotRefresh::Refreshed(record) = manager.refresh_running(&bot_id).await.unwrap() else {
            panic!("the idle bot upgrades");
        };
        assert!(record.pause_token.is_some(), "the refresh minted a token");
        let name = format!(
            "PRIME_AGENT_BOT_PAUSE_{}",
            super::super::credentials::key_fingerprint(&bot_id)
        );
        assert!(platform.state().secrets.contains_key(&name));
        assert!(
            platform
                .state()
                .rule_updates
                .iter()
                .any(|(id, hosts)| id == &sandbox && hosts.contains(&"relay.example".to_string())),
            "the pause rule reached the sandbox: {:?}",
            platform.state().rule_updates
        );
    }

    /// A refresh of a bot the platform answer did not resolve reports
    /// `unknown`, never `stopped`: an empty listing does not prove the
    /// bot is down, and an operator must not read a live bot as one.
    #[tokio::test(start_paused = true)]
    async fn refresh_reports_an_unresolved_bot_as_unknown() {
        let (dir, platform, manager) = setup();
        // A runtime id, never a literal: the pause secret name derives
        // from it through an HMAC, and a literal would read as a
        // hard-coded key to the scanner.
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox = manager.get(&bot_id).unwrap().sandbox_id.unwrap();
        let creates = platform.state().creates.len();
        let installs = platform.state().installs;
        drop(manager);
        // The registry loses the cached sandbox id while the row still
        // says Running, and the platform's listing shows nothing either:
        // a partial answer, not an observed end.
        let path = super::super::registry::BotRegistry::path_in(dir.path());
        let mut file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        file["bots"][bot_id.as_str()]["sandboxId"] = serde_json::Value::Null;
        std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
        platform.state().sandboxes.remove(&sandbox);
        let manager = BotManager::new(
            dir.path(),
            std::sync::Arc::clone(&platform)
                as std::sync::Arc<dyn super::super::platform::BotPlatform>,
        )
        .unwrap();

        let BotRefresh::Skipped(record, status) = manager.refresh_running(&bot_id).await.unwrap()
        else {
            panic!("an unresolved bot is skipped");
        };
        assert_eq!(status, "unknown");
        assert_eq!(record.status, BotStatus::Running);
        assert_eq!(platform.state().creates.len(), creates, "nothing recreated");
        assert_eq!(platform.state().installs, installs, "nothing installed");
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_bots_leaves_mirrored_children_to_their_parent() {
        let (dir, platform, manager) = setup();
        guest_auth(dir.path());
        let mut parent = spec("bot-a");
        parent.bots = true;
        manager.spawn(&parent).await.unwrap();
        // A mirrored child of a bot's own daemon: running in this
        // registry, but this daemon does not own its lifecycle.
        let row = serde_json::json!({
            "botId": "bot-c", "name": "helper", "ownerSessionId": "guest-session",
            "sandboxId": "sbx-9", "status": "running", "createdAt": 1_i64,
            "guestSessionId": "guest-sbx-9", "statusSince": 1_i64, "closedRunningMs": 1000_i64,
            "github": false, "pauseHeld": true,
        });
        manager.merge_children("bot-a", &[row]).await.unwrap();
        // The child's own follower verdict is cached in its row.
        assert!(manager.get("bot-c").unwrap().pause_held);
        // The Mac upgraded while the daemon's own bot ran.
        let sandbox = manager.get("bot-a").unwrap().sandbox_id.unwrap();
        platform
            .state()
            .guest_versions
            .insert(sandbox.clone(), "0.0.1".into());
        // The guest daemon answers an idle session: only that report
        // lets the in-place refresh run.
        platform.state().guest_states.insert(
            sandbox,
            serde_json::json!({ "isStreaming": false, "sessionActions": { "queuedCount": 0 } }),
        );
        let installs = platform.state().installs;

        let rows = refresh_bots(&manager).await;
        assert_eq!(
            rows.len(),
            1,
            "only the daemon's own bot was selected: {rows:?}"
        );
        assert_eq!(rows[0]["botId"], "bot-a");
        assert_eq!(rows[0]["outcome"], "refreshed");
        assert_eq!(platform.state().installs, installs + 1);
        // The mirror was left exactly as it was.
        let mirrored = manager.get("bot-c").unwrap();
        assert_eq!(mirrored.sandbox_id.as_deref(), Some("sbx-9"));
        assert_eq!(mirrored.status, BotStatus::Running);

        // A direct refresh of the mirror is refused, like pause and resume.
        let refused = manager.refresh_running("bot-c").await.unwrap_err();
        assert!(
            refused.to_string().contains("belongs to another bot"),
            "{refused:#}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_bots_skips_stale_running_rows() {
        let (_dir, platform, manager) = setup();
        manager.spawn(&spec("bot-a")).await.unwrap();
        manager.spawn(&spec("bot-b")).await.unwrap();
        let a = manager.get("bot-a").unwrap().sandbox_id.unwrap();
        let b = manager.get("bot-b").unwrap().sandbox_id.unwrap();
        // The guests self-paused and one sandbox ended, while the registry
        // rows still say Running.
        platform.state().sandboxes.get_mut(&a).unwrap().status = BotStatus::Paused;
        platform.state().sandboxes.remove(&b);
        let installs = platform.state().installs;
        let creates = platform.state().creates.len();

        let rows = refresh_bots(&manager).await;
        assert_eq!(rows.len(), 2, "both stale rows are reported: {rows:?}");
        assert_eq!(rows[0]["botId"], "bot-a");
        assert_eq!(rows[0]["outcome"], "skipped");
        assert_eq!(rows[0]["status"], "paused");
        assert_eq!(rows[1]["botId"], "bot-b");
        assert_eq!(rows[1]["outcome"], "skipped");
        assert_eq!(rows[1]["status"], "stopped");
        // Nothing was woken, recreated, or installed: the platform keeps
        // the paused sandbox and no new sandbox was created.
        assert_eq!(platform.state().installs, installs);
        assert_eq!(platform.state().creates.len(), creates);
        assert_eq!(
            platform.state().sandboxes.get(&a).unwrap().status,
            BotStatus::Paused
        );
        assert!(!platform.state().sandboxes.contains_key(&b));
    }

    /// Serve the guest daemon on every link the platform opens: answer
    /// the depth limit and the task prompt with receipts, and answer
    /// `get_session_messages` with the rows recorded for that session.
    /// A session with no entry answers an empty transcript: the receipt
    /// came back while the row never landed, the exact silent drop the
    /// spawn confirmation exists to catch.
    fn serve_guest(
        platform: Arc<super::super::tests::FakePlatform>,
        transcripts: std::collections::HashMap<String, Value>,
    ) {
        tokio::spawn(async move {
            loop {
                let pair = platform.state().links.pop();
                let Some((mut stdout, mut stdin)) = pair else {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    continue;
                };
                let transcripts = transcripts.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                    let mut lines = BufReader::new(&mut stdin).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let envelope: Value = serde_json::from_str(&line).unwrap();
                        let kind = envelope["command"]["type"].as_str().unwrap_or_default();
                        let data = match kind {
                            "set_rlm_max_depth" | "prompt" => json!({}),
                            "get_session_messages" => {
                                let session = envelope["command"]["activeSessionId"]
                                    .as_str()
                                    .unwrap_or_default();
                                let rows = transcripts
                                    .get(session)
                                    .cloned()
                                    .unwrap_or_else(|| json!([]));
                                json!({ "messages": rows })
                            }
                            other => {
                                panic!("unexpected guest command: {other}");
                            }
                        };
                        let response = json!({
                            "type": "response",
                            "id": envelope["id"],
                            "command": kind,
                            "success": true,
                            "data": data,
                        });
                        if stdout
                            .write_all(format!("{response}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
    }

    fn task_row() -> Value {
        json!({
            "id": "r1",
            "message": {
                "role": "user",
                "content": "[task from parent]\n\nship the lane",
                "timestamp": 1_u64,
            },
        })
    }

    /// A spawn whose task row never reaches the guest session's
    /// transcript fails the hand-off, even though the guest answered the
    /// prompt with a receipt: the receipt alone is not delivery.
    #[tokio::test(start_paused = true)]
    async fn a_spawn_whose_task_row_never_lands_fails_loudly() {
        let (_dir, platform, manager) = setup();
        let record = manager.spawn(&spec("bot-task-lost")).await.unwrap();
        serve_guest(platform, std::collections::HashMap::new());

        let error = super::hand_off_task(&manager, &record, "ship the lane", 3)
            .await
            .expect_err("the empty transcript refuses the hand-off");
        assert!(
            error.to_string().contains("never showed its task row"),
            "{error:#}"
        );
    }

    /// The hand-off passes once the task row sits in the session the
    /// record names.
    #[tokio::test(start_paused = true)]
    async fn a_spawn_confirms_its_task_row_in_the_guest_transcript() {
        let (_dir, platform, manager) = setup();
        let record = manager.spawn(&spec("bot-task-ok")).await.unwrap();
        let session = record.guest_session_id.clone();
        let transcripts = std::collections::HashMap::from([(session, json!([task_row()]))]);
        serve_guest(platform, transcripts);

        super::hand_off_task(&manager, &record, "ship the lane", 3)
            .await
            .expect("the task row confirmed the hand-off");
    }

    /// A session swapped under the spawn (a wake that replaced the
    /// sandbox and opened a new session) cannot hide a lost task: the
    /// confirmation reads the session the record names now, not the one
    /// the prompt was sent to.
    #[tokio::test(start_paused = true)]
    async fn a_session_swapped_under_the_spawn_still_refuses() {
        let (_dir, platform, manager) = setup();
        let record = manager.spawn(&spec("bot-task-swapped")).await.unwrap();
        // The prompt lands in the session the spawn record names, but a
        // concurrent re-bootstrap already moved the record to a fresh,
        // empty session.
        let landed = record.guest_session_id.clone();
        manager
            .update(&record.bot_id, |current| {
                current.guest_session_id = "guest-swapped".to_string();
            })
            .unwrap();
        let transcripts = std::collections::HashMap::from([(landed, json!([task_row()]))]);
        serve_guest(platform, transcripts);

        let error = super::hand_off_task(&manager, &record, "ship the lane", 3)
            .await
            .expect_err("the swapped session refuses the hand-off");
        assert!(
            error.to_string().contains("never showed its task row"),
            "{error:#}"
        );
    }
}
