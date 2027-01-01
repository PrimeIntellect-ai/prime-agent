//! The Prime Inference login: the browser challenge raced against the pasted-key
//! prompt (a manual key drops the browser poll mid-flight; a failed browser
//! re-arms the paste under the fallback text), the access check, team selection,
//! and credential write through the panel.

use std::path::{Path, PathBuf};
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use pa_core::auth::{
    check_prime_inference_access, fetch_prime_teams, login_prime_inference, AuthStorage,
    PrimeAccessError, PrimeAuthInfo, PrimeHttp, PrimeInferenceAuthConfig,
    PrimeInferenceLoginCallbacks, PrimeInferenceLoginOptions, PrimeInferenceLoginResult,
    PrimeTeamAssignment, PrimeTeamCredential, StoredPrimeTeam, DEFAULT_REQUEST_TIMEOUT_MS,
};
use pa_tui::auth_panel::{PastePromptTone, PasteStyle, PrimeTeamOption, PrimeTeamPick};
use pa_tui::provider_auth::ProviderAuthOutcome;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TeamChoice {
    Team(PrimeTeamCredential),
    PersonalAccount,
    /// The stored selection stays untouched.
    Cancelled,
}

const BROWSER_PROMPT: &str = "Complete the sign-in in your browser, or paste an API key below:";
const FALLBACK_PROMPT: &str = "Paste a Prime API key below:";

/// The login's terminal surface: progress lines, the auth URL, the paste
/// prompt, and the team selection. `Send + Sync` for the boxed arms.
pub(crate) trait PrimeLoginUi: Send + Sync {
    /// Step chatter, suppressed during onboarding.
    fn progress(&self, message: &str);
    /// A progress line rendered on every surface, onboarding included.
    fn direct_progress(&self, message: &str) {
        self.progress(message);
    }
    /// `true` once the pane that mounted the login exited; checked before
    /// auth-store writes (a `JoinHandle::abort` cannot reach a `spawn_blocking` body).
    fn is_cancelled(&self) -> bool {
        false
    }
    /// The auth URL + code line; implementations open the browser.
    fn on_auth(&self, url: &str, instructions: &str);
    /// One paste prompt (TS `armManualInput`): an empty line re-prompts,
    /// `None` (the input surface went away) cancels the login.
    fn prompt_line(
        &self,
        prompt: &str,
    ) -> Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + '_>>;
    /// The team selection; `current` is the stored team id to preselect.
    fn select_team(
        &self,
        teams: &[PrimeTeamCredential],
        current: Option<&str>,
    ) -> Pin<Box<dyn std::future::Future<Output = TeamChoice> + Send + '_>>;
}

pub(crate) struct PrimeLoginInputs<'a> {
    pub agent_dir: &'a Path,
    pub provider_name: &'a str,
    pub config: &'a PrimeInferenceAuthConfig,
    pub http: &'a dyn PrimeHttp,
    pub prime_cli_config_path: Option<&'a Path>,
    pub prime_team_id: Option<&'a str>,
    /// The challenge poll interval (the product's 5s default; tests use
    /// milliseconds so the race's arms resolve deterministically).
    pub poll_interval_ms: Option<u64>,
}

pub(crate) async fn run_prime_inference_login(
    inputs: PrimeLoginInputs<'_>,
    ui: &dyn PrimeLoginUi,
) -> ProviderAuthOutcome {
    // The prime-cli reuse rides the core's own candidate pass, so the
    // prelude is the challenge race alone.
    let mut options = PrimeInferenceLoginOptions::new(inputs.prime_cli_config_path);
    options.poll_interval_ms = inputs.poll_interval_ms;
    // The paste prompt arms when the browser URL shows, and again
    // under the fallback text when the browser flow fails before it does.
    let (arm_tx, mut arm_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let armed = Arc::new(AtomicBool::new(false));
    let on_auth = {
        let armed = armed.clone();
        let arm_tx = arm_tx.clone();
        move |info: &PrimeAuthInfo| {
            ui.on_auth(&info.url, &info.instructions);
            if !armed.swap(true, Ordering::SeqCst) {
                let _ = arm_tx.send(BROWSER_PROMPT.to_string());
            }
        }
    };
    let on_progress = |message: &str| ui.progress(message);
    let callbacks = PrimeInferenceLoginCallbacks {
        on_auth: &on_auth,
        on_progress: Some(&on_progress),
    };
    let mut login = pin!(login_prime_inference(
        inputs.http,
        inputs.config,
        &options,
        &callbacks
    ));
    // The local sender keeps the arm channel open for the fallback arm
    // (the login future's own sender dies with it).
    let _keep_arm_open = arm_tx;

    let mut manual: Option<Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + '_>>> =
        None;
    // Whether the arm signal has been consumed (the armed flag inside
    // the closure guards the double-send; this one gates the select arm).
    let mut arm_seen = false;
    let mut login_dead = false;
    loop {
        // Whichever arm settles first wins; the loser is dropped (the browser
        // poll on a manual key, the paste read on a browser key).
        enum Step {
            Login(Result<PrimeInferenceLoginResult, String>),
            Armed,
            Manual(Option<String>),
        }
        let step = tokio::select! {
            result = &mut login, if !login_dead => Step::Login(result),
            _ = arm_rx.recv(), if !arm_seen => Step::Armed,
            line = async { manual.as_mut().expect("the manual read is armed").as_mut().await }, if manual.is_some() => Step::Manual(line),
        };
        match step {
            Step::Login(Ok(result)) => {
                // The result carries the team the credential write binds: the cli
                // candidate's, or the browser arm's preserve-when-key-matches.
                return complete_login(&inputs, &result.api_key, result.prime_team, ui).await;
            }
            Step::Login(Err(error)) => {
                // The browser-unavailable fallback: keep the dialog open
                // and fall back to plain API key entry.
                login_dead = true;
                // The fallback's direct progress line survives the
                // onboarding narration (it explains the paste prompt).
                ui.direct_progress(&format!("Browser sign-in unavailable ({error})."));
                if manual.is_none() {
                    arm_seen = true;
                    manual = Some(Box::pin(prompt_non_empty(ui, FALLBACK_PROMPT)));
                }
            }
            Step::Armed => {
                arm_seen = true;
                manual = Some(Box::pin(prompt_non_empty(ui, BROWSER_PROMPT)));
            }
            Step::Manual(line) => {
                let Some(api_key) = line else {
                    return ProviderAuthOutcome::Cancelled;
                };
                if ui.is_cancelled() {
                    return ProviderAuthOutcome::Cancelled;
                }
                ui.progress("Checking Prime Inference access...");
                match check_prime_inference_access(
                    inputs.http,
                    &inputs.config.base_url,
                    &api_key,
                    DEFAULT_REQUEST_TIMEOUT_MS,
                )
                .await
                {
                    Ok(()) => {}
                    Err(PrimeAccessError::Denied(failure)) => {
                        return ProviderAuthOutcome::Error(format!(
                            "Failed to login to {}: Prime API key does not have Prime Inference access ({})",
                            inputs.provider_name,
                            failure.format()
                        ));
                    }
                    Err(PrimeAccessError::Failed(message)) => {
                        return ProviderAuthOutcome::Error(format!(
                            "Failed to login to {}: {message}",
                            inputs.provider_name
                        ));
                    }
                }
                return complete_login(
                    &inputs,
                    &api_key,
                    // A manual entry carries no team — the stored
                    // selection of the same key survives.
                    PrimeTeamAssignment::PreserveWhenKeyMatches,
                    ui,
                )
                .await;
            }
        }
    }
}

async fn prompt_non_empty(ui: &dyn PrimeLoginUi, prompt: &str) -> Option<String> {
    loop {
        let line = ui.prompt_line(prompt).await?;
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
}

async fn complete_login(
    inputs: &PrimeLoginInputs<'_>,
    api_key: &str,
    team: PrimeTeamAssignment,
    ui: &dyn PrimeLoginUi,
) -> ProviderAuthOutcome {
    // The pane exited while the login ran: no credential write lands.
    if ui.is_cancelled() {
        return ProviderAuthOutcome::Cancelled;
    }
    let mut auth = AuthStorage::create(inputs.agent_dir);
    auth.set_prime_inference_api_key(api_key, team);
    if let Some(error) = auth.drain_errors().pop() {
        return ProviderAuthOutcome::Error(format!(
            "Failed to login to {}: {error}",
            inputs.provider_name
        ));
    }
    let team_status = select_team(&mut auth, inputs, api_key, ui).await;
    // A fresh install's startup refresh ran before auth.json existed, so
    // the shared catalog's Prime Inference layer never populated (and a
    // team switch changes the header the layer fetches under): refresh
    // under the just-written credentials, awaited so the models are there
    // when the login panel closes — no restart or hourly tick needed.
    pa_core::models::catalog_for(Some(&inputs.agent_dir.join("models.json")))
        .refresh_with_credentials(
            true,
            pa_core::models::prime_credentials_for_dir(inputs.agent_dir).as_ref(),
        )
        .await;
    ProviderAuthOutcome::Status(format!(
        "Saved API key for {}. Credentials saved to {}. {team_status}",
        inputs.provider_name,
        inputs.agent_dir.join("auth.json").display()
    ))
}

/// Bind the stored key's team and report its status line; a failed
/// fetch or write leaves the stored selection.
async fn select_team(
    auth: &mut AuthStorage,
    inputs: &PrimeLoginInputs<'_>,
    api_key: &str,
    ui: &dyn PrimeLoginUi,
) -> String {
    // A pinned PRIME_TEAM_ID wins: nothing is stored.
    if inputs
        .prime_team_id
        .map(str::trim)
        .as_ref()
        .is_some_and(|value| !value.is_empty())
    {
        auth.reload();
        return "Using team from PRIME_TEAM_ID.".to_string();
    }
    // The pane exited: the stored key keeps its standing selection.
    if ui.is_cancelled() {
        return default_team_status(auth, inputs.prime_team_id);
    }
    ui.progress("Loading Prime teams...");
    let Ok(teams) = fetch_prime_teams(
        inputs.http,
        &inputs.config.base_url,
        api_key,
        DEFAULT_REQUEST_TIMEOUT_MS,
    )
    .await
    else {
        return default_team_status(auth, inputs.prime_team_id);
    };
    if ui.is_cancelled() {
        return default_team_status(auth, inputs.prime_team_id);
    }
    if teams.is_empty() {
        auth.set_prime_inference_team_selection(None, Some(api_key));
        return match auth.drain_errors().pop() {
            Some(_) => default_team_status(auth, inputs.prime_team_id),
            None => "Using personal account.".to_string(),
        };
    }
    let current = match auth.get_prime_inference_team_selection() {
        StoredPrimeTeam::Team(team) => Some(team.team_id),
        _ => None,
    };
    let picked = ui.select_team(&teams, current.as_deref()).await;
    if ui.is_cancelled() {
        return default_team_status(auth, inputs.prime_team_id);
    }
    let chosen = match picked {
        TeamChoice::Team(team) => {
            auth.set_prime_inference_team_selection(Some(team.clone()), Some(api_key));
            Some(format!("Using team \"{}\".", team.name))
        }
        TeamChoice::PersonalAccount => {
            auth.set_prime_inference_team_selection(None, Some(api_key));
            Some("Using personal account.".to_string())
        }
        TeamChoice::Cancelled => None,
    };
    match auth.drain_errors().pop() {
        Some(_) => default_team_status(auth, inputs.prime_team_id),
        None => chosen.unwrap_or_else(|| default_team_status(auth, inputs.prime_team_id)),
    }
}

fn default_team_status(auth: &AuthStorage, prime_team_id: Option<&str>) -> String {
    if prime_team_id
        .map(str::trim)
        .as_ref()
        .is_some_and(|value| !value.is_empty())
    {
        return "Using team from PRIME_TEAM_ID.".to_string();
    }
    match auth.get_prime_inference_team_selection() {
        StoredPrimeTeam::Team(team) => format!("Using team \"{}\".", team.name),
        StoredPrimeTeam::PersonalAccount | StoredPrimeTeam::NotSelected => {
            "Using personal account.".to_string()
        }
    }
}

/// The login's inline-panel surface: the prompts and the picker drive
/// the auth panel through the request channel.
pub(crate) struct PanelPrimeLoginUi {
    panel: pa_tui::auth_panel::AuthPanelHandle,
}

impl PanelPrimeLoginUi {
    pub(crate) fn new(panel: pa_tui::auth_panel::AuthPanelHandle) -> Self {
        PanelPrimeLoginUi { panel }
    }
}

impl PrimeLoginUi for PanelPrimeLoginUi {
    fn progress(&self, message: &str) {
        self.panel.progress(message);
    }

    fn direct_progress(&self, message: &str) {
        self.panel.progress_line(message);
    }

    fn on_auth(&self, url: &str, instructions: &str) {
        self.panel.auth_url(url, Some(instructions));
        pa_core::platform::browser::open_in_browser(url);
    }

    fn is_cancelled(&self) -> bool {
        self.panel.cancelled()
    }

    fn prompt_line(
        &self,
        prompt: &str,
    ) -> Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + '_>> {
        let panel = self.panel.clone();
        let prompt = prompt.to_string();
        Box::pin(async move {
            panel
                .paste_prompt(&prompt, PastePromptTone::Muted, PasteStyle::Visible)
                .await
        })
    }

    fn select_team(
        &self,
        teams: &[PrimeTeamCredential],
        current: Option<&str>,
    ) -> Pin<Box<dyn std::future::Future<Output = TeamChoice> + Send + '_>> {
        let options = teams
            .iter()
            .map(|team| PrimeTeamOption {
                team_id: team.team_id.clone(),
                name: team.name.clone(),
                slug: team.slug.clone(),
                role: team.role.clone(),
                created_at: team.created_at.clone(),
            })
            .collect::<Vec<_>>();
        let panel = self.panel.clone();
        let current = current.map(str::to_string);
        Box::pin(async move {
            match panel.select_team(options, current.as_deref()).await {
                PrimeTeamPick::Team(team) => TeamChoice::Team(PrimeTeamCredential {
                    team_id: team.team_id,
                    name: team.name,
                    slug: team.slug,
                    role: team.role,
                    created_at: team.created_at,
                }),
                PrimeTeamPick::PersonalAccount => TeamChoice::PersonalAccount,
                PrimeTeamPick::Cancelled => TeamChoice::Cancelled,
            }
        })
    }
}

/// The prime CLI config is consulted only when the agent dir is the
/// resolved default.
pub(crate) fn prime_cli_config_path(agent_dir: &Path) -> Option<PathBuf> {
    (agent_dir == crate::config::get_agent_dir()).then(pa_core::auth::default_prime_cli_config_path)
}

#[cfg(test)]
mod tests;
