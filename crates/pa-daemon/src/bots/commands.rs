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
///
/// # Errors
///
/// Returns [`BOTS_DISABLED_MESSAGE`] while the opt-in is off, and an
/// error when the setting cannot be read.
pub async fn admit_owner_bot_spawn(agent_dir: &Path) -> Result<()> {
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

#[derive(Debug)]
struct NameReservation((String, String));

impl NameReservation {
    fn take(owner_session_id: &str, name: &str) -> Result<Self> {
        // Control characters in a bot name never reach the reservation,
        // the duplicate-name error, or any later format of the name.
        if super::has_control_chars(name) {
            bail!("bot name may not contain control characters");
        }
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
pub(super) fn reserve_owner_slot(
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
pub(super) struct OwnerSlot((String, String));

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

/// # Errors
pub async fn allow_bot_spawns(manager: &BotManager, bot: &str) -> Result<BotRecord> {
    let record = own_bot(manager, &resolve_bot(manager, bot)?)?;
    manager.allow_spawns(&record.bot_id).await
}

/// Resolve `selector` to a bot id: the id itself first, else a name
/// exactly one bot carries (a name two bots share is an error, not a
/// silent pick of whichever row listed first).
fn resolve_bot(manager: &BotManager, selector: &str) -> Result<String> {
    let bots = manager.list();
    if let Some(record) = bots.iter().find(|record| record.bot_id == selector) {
        return Ok(record.bot_id.clone());
    }
    let named: Vec<&BotRecord> = bots
        .iter()
        .filter(|record| record.name == selector)
        .collect();
    match named.as_slice() {
        [only] => Ok(only.bot_id.clone()),
        [] => bail!("No bot named {selector:?}."),
        _ => bail!(
            "{} bots are named {selector:?}; use the bot id",
            named.len()
        ),
    }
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
        if super::remote_parent::remote_parent_name().is_some() {
            return self
                .brokered_spawn(agent_dir, &spec, github, rlm_max_depth)
                .await;
        }
        admit_owner_bot_spawn(agent_dir).await?;
        let dir = agent_dir.clone();
        (spec.github, spec.git_identity) =
            tokio::task::spawn_blocking(move || super::github::for_spawn(&dir, github))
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
        let count_owner = spec.owner_session_id.clone();
        let max_bots = {
            let dir = agent_dir.clone();
            tokio::task::spawn_blocking(move || {
                pa_core::settings::SettingsManager::create(&dir, &dir).get_bots_max_bots() as usize
            })
            .await
            .context("the bots.maxBots read failed")?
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

    /// A bot inside a bot never spawns or deletes directly: the request
    /// rides the declarative queue and the owner's daemon decides. See
    /// `nested_broker.rs`.
    async fn brokered_spawn(
        self: &Arc<Self>,
        agent_dir: &Path,
        spec: &BotSpec,
        github: Option<bool>,
        rlm_max_depth: u64,
    ) -> Result<BotRecord> {
        admit_nested_spawn(agent_dir, spec.bots).await?;
        let kind = super::nested_broker::NestedRequestKind::Spawn {
            name: spec.name.clone(),
            prompt: spec.prompt.clone(),
            model: spec.model.clone(),
            thinking: spec.thinking.clone(),
            github,
            cpu: spec.cpu,
            memory_gb: spec.memory_gb,
            rlm_max_depth,
        };
        let request = tokio::task::spawn_blocking({
            let agent_dir = agent_dir.to_path_buf();
            move || super::nested_broker::enqueue(&agent_dir, kind)
        })
        .await
        .context("the nested spawn request could not be queued")??;
        let outcome =
            super::nested_broker::await_outcome(agent_dir, &request.request_id, BOT_DEADLINE)
                .await?;
        if !outcome.ok {
            bail!(
                "{}",
                outcome
                    .error
                    .as_deref()
                    .unwrap_or("the owner daemon refused the spawn")
            );
        }
        let row = outcome
            .bot
            .ok_or_else(|| anyhow::anyhow!("the owner daemon returned no bot row"))?;
        let parent = row
            .get("parentBotId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let manager = super::manager_for(agent_dir)?;
        let record = match parent.as_deref() {
            Some(parent) => manager
                .adopt_child_row(&row, parent, &spec.owner_session_id)?
                .ok_or_else(|| anyhow::anyhow!("the spawned child row was not mergeable"))?,
            None => bail!("the owner daemon returned no parent for the child"),
        };
        self.follow_bot(&record.bot_id);
        Ok(record)
    }

    /// A bot inside a bot deletes its children through the host broker.
    async fn brokered_delete(self: &Arc<Self>, agent_dir: &Path, bot_id: &str) -> Result<Value> {
        let request = tokio::task::spawn_blocking({
            let agent_dir = agent_dir.to_path_buf();
            let bot_id = bot_id.to_string();
            move || {
                super::nested_broker::enqueue(
                    &agent_dir,
                    super::nested_broker::NestedRequestKind::Delete { bot_id },
                )
            }
        })
        .await
        .context("the nested delete request could not be queued")??;
        let outcome =
            super::nested_broker::await_outcome(agent_dir, &request.request_id, BOT_DEADLINE)
                .await?;
        if !outcome.ok {
            bail!(
                "{}",
                outcome
                    .error
                    .as_deref()
                    .unwrap_or("the owner daemon refused the delete")
            );
        }
        let manager = super::manager_for(agent_dir)?;
        let row = manager.get(bot_id).map_or_else(
            || json!({ "botId": bot_id }),
            |record| bot_row(&record, false, &[], record.bots),
        );
        manager.forget_child(bot_id)?;
        Ok(row)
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
            if super::remote_parent::remote_parent_name().is_some() {
                return self.brokered_delete(&self.options.agent_dir, bot_id).await;
            }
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
            anyhow::Ok(bot_row(&record, false, &[], record.bots))
        }
        .await;
        match deleted {
            Ok(row) => response_success(Some(command_id), "delete_bot", Some(row)),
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

    /// `allow_bot_spawns`: give one running bot the ability to spawn
    /// bots. The daemon owns the registry, so the grant lands in the
    /// same writer the lifecycle uses (`prime-agent bots allow-spawns`
    /// routes here), and a brokered bot gets its nested queue wired.
    pub(crate) async fn handle_allow_bot_spawns(
        self: &Arc<Self>,
        command_id: &str,
        bot: &str,
    ) -> DaemonResponse {
        let allowed = match super::manager_for(&self.options.agent_dir) {
            Ok(manager) => allow_bot_spawns(&manager, bot)
                .await
                .map(|record| (manager, record)),
            Err(error) => Err(error),
        };
        if let Ok((_, record)) = &allowed {
            super::nested_broker::ensure_broker(&self.options.agent_dir, &record.bot_id);
        }
        match allowed {
            Ok((manager, record)) => {
                let stale = manager.login_stale(&record);
                response_success(
                    Some(command_id),
                    "allow_bot_spawns",
                    Some(bot_row(
                        &record,
                        manager.attached(&record.bot_id),
                        &stale,
                        record.bots,
                    )),
                )
            }
            Err(error) => response_failure(
                Some(command_id),
                "allow_bot_spawns",
                &format!("{error:#}"),
                None,
            ),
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
        if changed && super::registry::BotRegistry::path_in(&agent_dir).exists() {
            refresh_bot_rules(&agent_dir).await;
        }
        let dir = agent_dir.clone();
        match blocking(move || {
            Ok(super::secrets::view_rows(&super::secrets::view_plan(
                &dir,
                &owner_of(&dir),
            )?))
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

    /// `refresh_bot_rules`: send every running and paused bot its current
    /// header rules, the same pass a `/secrets` change runs. A caller that
    /// changed a credential outside the view — a provider logout, an MCP
    /// disconnect — uses it so the bots' rules drop the revoked credential.
    pub(crate) async fn handle_refresh_bot_rules(
        self: &Arc<Self>,
        command_id: &str,
    ) -> DaemonResponse {
        let agent_dir = self.options.agent_dir.clone();
        if super::registry::BotRegistry::path_in(&agent_dir).exists() {
            let _change = SECRETS_CHANGE.lock().await;
            refresh_bot_rules(&agent_dir).await;
        }
        response_success(
            Some(command_id),
            "refresh_bot_rules",
            Some(json!({ "staleBots": *lock_failures() })),
        )
    }
}

/// Serializes the `/secrets` changes, and the rules refresh passes
/// they run: one refresh pass at a time reads a stable secret state.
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
/// retries are listed by `/secrets`. A retry waits without the refresh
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
    if refresh_pass(&manager, generation, false).await {
        return;
    }
    tokio::spawn(async move {
        for (retry, delay) in RULES_RETRY_DELAYS.into_iter().enumerate() {
            tokio::time::sleep(delay).await;
            let last = retry + 1 == RULES_RETRY_DELAYS.len();
            let _change = SECRETS_CHANGE.lock().await;
            if refresh_pass(&manager, generation, last).await {
                return;
            }
        }
    });
}

/// One pass of the refresh run `generation`. True when the run is over:
/// every bot got its rules, or a newer run started.
async fn refresh_pass(manager: &BotManager, generation: u64, last: bool) -> bool {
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
    done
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
    use super::super::tests::{guest_auth, serve_guest, setup, spec, task_row};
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
    fn name_reservation_rejects_control_characters_before_reserving() {
        let owner = format!("owner-{}", uuid::Uuid::new_v4().simple());
        let err = NameReservation::take(&owner, "bad\x1b]52;c;x\x07name")
            .expect_err("a control-bearing name never reaches reservation");
        assert!(err.to_string().contains("control characters"), "{err}");
        // The refused name never took a slot, so a clean name reserves.
        let held = NameReservation::take(&owner, "clean").unwrap();
        drop(held);
    }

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
    async fn an_allow_spawns_via_the_daemon_survives_its_next_save() {
        let (dir, platform, manager) = setup();
        super::super::tests::guest_auth(dir.path());
        platform.state().key_hosts = 1;
        let bot_a = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let bot_b = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let mut spawn = spec(&bot_a);
        spawn.name = "worker-a".to_string();
        manager.spawn(&spawn).await.unwrap();

        let record = allow_bot_spawns(&manager, "worker-a").await.unwrap();
        assert!(record.bots);
        assert!(manager.get(&bot_a).unwrap().bots);
        assert!(
            crate::bots::registry::BotRegistry::load(dir.path())
                .unwrap()
                .get(&bot_a)
                .unwrap()
                .bots,
            "the file on disk carries the flag"
        );

        manager.record_turn(&bot_a).unwrap();
        assert!(
            crate::bots::registry::BotRegistry::load(dir.path())
                .unwrap()
                .get(&bot_a)
                .unwrap()
                .bots,
            "the daemon's save lost the allow-spawns flag"
        );

        let by_id = allow_bot_spawns(&manager, &bot_a).await.unwrap();
        assert!(by_id.bots);
        let mut other = spec(&bot_b);
        other.name = "worker-a".to_string();
        manager.spawn(&other).await.unwrap();
        let refused = allow_bot_spawns(&manager, "worker-a")
            .await
            .expect_err("an ambiguous name is refused");
        assert!(refused.to_string().contains("bots are named"), "{refused}");
        let unknown = allow_bot_spawns(&manager, "no-such-bot")
            .await
            .expect_err("an unknown bot is refused");
        assert!(unknown.to_string().contains("No bot named"), "{unknown}");

        manager.pause(&bot_a).await.unwrap();
        let paused = allow_bot_spawns(&manager, &bot_a)
            .await
            .expect_err("a paused bot is refused");
        assert!(
            paused.to_string().contains("only a running bot"),
            "{paused}"
        );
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
