use super::*;
use base64::Engine as _;
use rsa::pkcs8::DecodePublicKey;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

type PrimeHttpResponse = pa_core::auth::PrimeHttpResponse;

/// A scripted transport: exact URL -> response, in call order; the served
/// requests land in the log. The status poll answers pending once, then the
/// fixture key.
struct ScriptedHttp {
    queue: Mutex<VecDeque<(String, u16, String)>>,
    dynamic_generate: bool,
    dynamic_status: Mutex<Option<String>>,
    status_pending_once: AtomicBool,
    served: Mutex<Vec<String>>,
}

impl ScriptedHttp {
    fn new(responses: Vec<(&str, u16, &str)>) -> Self {
        ScriptedHttp {
            queue: Mutex::new(
                responses
                    .into_iter()
                    .map(|(url, status, body)| (url.to_string(), status, body.to_string()))
                    .collect(),
            ),
            dynamic_generate: true,
            dynamic_status: Mutex::new(None),
            status_pending_once: AtomicBool::new(true),
            served: Mutex::new(Vec::new()),
        }
    }

    fn without_dynamic(responses: Vec<(&str, u16, &str)>) -> Self {
        let mut scripted = Self::new(responses);
        scripted.dynamic_generate = false;
        scripted
    }

    fn requests(&self) -> Vec<String> {
        self.served.lock().unwrap().clone()
    }

    fn pop(&self, url: &str) -> Option<(u16, String)> {
        let mut queue = self.queue.lock().unwrap();
        let position = queue.iter().position(|(expected, _, _)| expected == url)?;
        let (_, status, body) = queue
            .remove(position)
            .expect("the scripted response was queued");
        Some((status, body))
    }
}

impl PrimeHttp for ScriptedHttp {
    fn get(
        &self,
        url: &str,
        _api_key: &str,
        _timeout_ms: u64,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<PrimeHttpResponse, String>> + Send>> {
        // The trait's boxed answer is 'static, so the whole read
        // resolves before the future arms.
        let url = url.to_string();
        self.served.lock().unwrap().push(url.clone());
        // The cipher stays until the pending answer has been served:
        // only the result response consumes it.
        let dynamic = self.dynamic_status.lock().unwrap().clone();
        let answer = if url.contains("/api/v1/auth_challenge/status") && dynamic.is_some() {
            if self.status_pending_once.swap(false, Ordering::SeqCst) {
                Ok(PrimeHttpResponse {
                    status: 200,
                    body: r#"{"pending":true}"#.to_string(),
                })
            } else {
                let cipher = self.dynamic_status.lock().unwrap().take();
                Ok(PrimeHttpResponse {
                    status: 200,
                    body: format!(r#"{{"result":"{}"}}"#, cipher.unwrap_or_default()),
                })
            }
        } else {
            match self.pop(&url) {
                Some((status, body)) => Ok(PrimeHttpResponse { status, body }),
                None => panic!("no scripted response for {url}"),
            }
        };
        Box::pin(async move { answer })
    }

    fn post_json<'a>(
        &'a self,
        url: &'a str,
        body: &'a str,
        _bearer: Option<&'a str>,
        _timeout_ms: u64,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<PrimeHttpResponse, String>> + Send + 'a>>
    {
        let url = url.to_string();
        let body = body.to_string();
        self.served.lock().unwrap().push(url.clone());
        Box::pin(async move {
            if self.dynamic_generate && url.ends_with("/api/v1/auth_challenge/generate") {
                // Capture the flow's public key so the status poll can
                // encrypt the fixture key with it.
                let parsed: serde_json::Value = serde_json::from_str(&body).expect("generate body");
                let public_pem = parsed
                    .get("encryptionPublicKey")
                    .and_then(serde_json::Value::as_str)
                    .expect("public key")
                    .to_string();
                let public_key =
                    rsa::PublicKey::from_public_key_pem(&public_pem).expect("public pem");
                let cipher = public_key
                    .oaep_encrypt::<sha2::Sha256>(b"fixture-browser-key")
                    .expect("encrypt");
                let encoded = base64::engine::general_purpose::STANDARD.encode(cipher);
                *self.dynamic_status.lock().unwrap() = Some(encoded);
                return Ok(PrimeHttpResponse {
                    status: 200,
                    body: r#"{"challenge":"ch-1","status_auth_token":"tok"}"#.to_string(),
                });
            }
            match self.pop(&url) {
                Some((status, body)) => Ok(PrimeHttpResponse { status, body }),
                None => panic!("no scripted response for {url}"),
            }
        })
    }
}

/// The scripted login surface: the prompts and pastes land in their
/// logs; the `wait_forever` flag holds the paste unanswered.
struct ScriptedUi {
    progress: Arc<Mutex<Vec<String>>>,
    auth: Mutex<Vec<String>>,
    prompt_seen: Mutex<Vec<String>>,
    pastes: Mutex<VecDeque<Option<String>>>,
    choices: Mutex<VecDeque<TeamChoice>>,
    wait_forever: AtomicBool,
}

impl ScriptedUi {
    fn new(pastes: Vec<Option<String>>, choices: Vec<TeamChoice>) -> Self {
        ScriptedUi {
            progress: Arc::new(Mutex::new(Vec::new())),
            auth: Mutex::new(Vec::new()),
            prompt_seen: Mutex::new(Vec::new()),
            pastes: Mutex::new(pastes.into_iter().collect()),
            choices: Mutex::new(choices.into_iter().collect()),
            wait_forever: AtomicBool::new(false),
        }
    }

    fn logs(&self) -> (Vec<String>, Vec<String>, Vec<String>) {
        (
            self.progress.lock().unwrap().clone(),
            self.auth.lock().unwrap().clone(),
            self.prompt_seen.lock().unwrap().clone(),
        )
    }

    fn progress_log(&self) -> Vec<String> {
        self.progress.lock().unwrap().clone()
    }
}

impl PrimeLoginUi for ScriptedUi {
    fn progress(&self, message: &str) {
        self.progress.lock().unwrap().push(message.to_string());
    }

    fn on_auth(&self, url: &str, instructions: &str) {
        self.auth
            .lock()
            .unwrap()
            .push(format!("{instructions}\n{url}"));
    }

    fn prompt_line(
        &self,
        prompt: &str,
    ) -> Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + '_>> {
        self.prompt_seen.lock().unwrap().push(prompt.to_string());
        // The answer pops synchronously (a Mutex is not clonable into
        // the future).
        let answer = self
            .pastes
            .lock()
            .unwrap()
            .pop_front()
            .expect("a scripted paste is queued");
        let wait_forever = self.wait_forever.load(Ordering::SeqCst);
        Box::pin(async move {
            if wait_forever {
                std::future::pending::<Option<String>>().await;
                unreachable!("a pending paste never answers");
            }
            answer
        })
    }

    fn select_team(
        &self,
        _teams: &[PrimeTeamCredential],
        _current: Option<&str>,
    ) -> Pin<Box<dyn std::future::Future<Output = TeamChoice> + Send + '_>> {
        let next = self.choices.lock().unwrap().pop_front();
        Box::pin(async move { next.unwrap_or(TeamChoice::Cancelled) })
    }
}

/// The production challenge config (requests stay hermetic).
fn production_config() -> PrimeInferenceAuthConfig {
    PrimeInferenceAuthConfig {
        base_url: pa_core::auth::DEFAULT_PRIME_API_BASE_URL.to_string(),
        frontend_url: pa_core::auth::DEFAULT_PRIME_FRONTEND_URL.to_string(),
    }
}

fn team(id: &str, name: &str) -> PrimeTeamCredential {
    PrimeTeamCredential {
        team_id: id.to_string(),
        name: name.to_string(),
        slug: None,
        role: None,
        created_at: None,
    }
}

fn whoami_ok() -> (&'static str, u16, &'static str) {
    (
        "https://api.primeintellect.ai/api/v1/user/whoami",
        200,
        r#"{"data":{"scope":{"inference":{"write":true}}}}"#,
    )
}

fn teams_request() -> &'static str {
    "https://api.primeintellect.ai/api/v1/user/teams?offset=0&limit=100"
}

async fn login(
    agent_dir: &std::path::Path,
    ui: &ScriptedUi,
    http: &ScriptedHttp,
    prime_cli_config_path: Option<&std::path::Path>,
    prime_team_id: Option<&str>,
) -> ProviderAuthOutcome {
    run_prime_inference_login(
        PrimeLoginInputs {
            agent_dir,
            provider_name: "Prime Inference",
            config: &production_config(),
            http,
            prime_cli_config_path,
            prime_team_id,
            // A short poll keeps the browser arm's pending round
            // deterministically slower than the armed paste.
            poll_interval_ms: Some(10),
        },
        ui,
    )
    .await
}

#[tokio::test]
async fn a_pasted_key_validates_persists_and_selects_the_team() {
    let http = ScriptedHttp::new(vec![
        whoami_ok(),
        (
            teams_request(),
            200,
            r#"{"total_count":1,"data":[{"teamId":"t-1","name":"Team One","slug":"one","role":"member"}]}"#,
        ),
    ]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let ui = ScriptedUi::new(
        vec![Some(" sk-new ".to_string())],
        vec![TeamChoice::Team(PrimeTeamCredential {
            slug: Some("one".to_string()),
            role: Some("member".to_string()),
            ..team("t-1", "Team One")
        })],
    );
    assert_eq!(
        login(&agent_dir, &ui, &http, None, None).await,
        ProviderAuthOutcome::Status(format!(
            "Saved API key for Prime Inference. Credentials saved to {}. Using team \"Team One\".",
            agent_dir.join("auth.json").display()
        ))
    );
    assert_eq!(
        ui.progress_log(),
        vec![
            "No eligible production Prime CLI API key found. Starting browser login...".to_string(),
            "Checking Prime Inference access...".to_string(),
            "Loading Prime teams...".to_string(),
        ]
    );
    // The manual key won the race, so the challenge poll never
    // resolved.
    let (progress, auth, prompts) = ui.logs();
    assert_eq!(progress, ui.progress_log());
    assert_eq!(
        auth,
        vec![
            "Code: ch-1\nhttps://app.primeintellect.ai/dashboard/tokens/challenge?code=ch-1"
                .to_string(),
        ]
    );
    assert_eq!(prompts, vec![BROWSER_PROMPT.to_string()]);
    let requests = http.requests();
    assert_eq!(
        requests[..2],
        [
            "https://api.primeintellect.ai/api/v1/auth_challenge/generate".to_string(),
            "https://api.primeintellect.ai/api/v1/auth_challenge/status?challenge=ch-1".to_string(),
        ]
    );
    let auth = AuthStorage::create(&agent_dir);
    assert_eq!(
        auth.get_prime_inference_team_selection(),
        StoredPrimeTeam::Team(PrimeTeamCredential {
            slug: Some("one".to_string()),
            role: Some("member".to_string()),
            ..team("t-1", "Team One")
        })
    );
    assert_eq!(
        auth.get_all()
            .credential("prime-inference")
            .map(|credential| credential.credential_type()),
        Some("api_key")
    );
}

#[tokio::test]
async fn the_prime_cli_candidate_short_circuits_when_it_has_access() {
    let http = ScriptedHttp::new(vec![
        whoami_ok(),
        (
            teams_request(),
            200,
            r#"{"total_count":1,"data":[{"teamId":"t-9","name":"Nine"}]}"#,
        ),
    ]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let cli_config = dir.path().join("config.json");
    std::fs::write(
        &cli_config,
        serde_json::json!({"api_key": "sk-cli", "team_id": "t-9", "team_name": "Nine"}).to_string(),
    )
    .expect("write config");
    let ui = ScriptedUi::new(vec![], vec![]);
    assert_eq!(
        login(&agent_dir, &ui, &http, Some(&cli_config), None).await,
        ProviderAuthOutcome::Status(format!(
            "Saved API key for Prime Inference. Credentials saved to {}. Using team \"Nine\".",
            agent_dir.join("auth.json").display()
        ))
    );
    assert_eq!(
        ui.progress_log(),
        vec![
            "Checking existing Prime CLI credentials...".to_string(),
            "Loading Prime teams...".to_string(),
        ]
    );
    let auth = AuthStorage::create(&agent_dir);
    assert_eq!(
        auth.get_prime_inference_team_selection(),
        StoredPrimeTeam::Team(team("t-9", "Nine"))
    );
}

#[tokio::test]
async fn a_denied_cli_candidate_falls_through_to_the_paste_prompt() {
    let http = ScriptedHttp::new(vec![
        (
            "https://api.primeintellect.ai/api/v1/user/whoami",
            403,
            r#"{"error":{"message":"denied"}}"#,
        ),
        whoami_ok(),
        (
            teams_request(),
            200,
            r#"{"total_count":1,"data":[{"teamId":"t-1","name":"Team One"}]}"#,
        ),
    ]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let cli_config = dir.path().join("config.json");
    std::fs::write(
        &cli_config,
        serde_json::json!({"api_key": "sk-cli"}).to_string(),
    )
    .expect("write config");
    let ui = ScriptedUi::new(
        vec![Some("sk-new".to_string())],
        vec![TeamChoice::PersonalAccount],
    );
    assert_eq!(
        login(&agent_dir, &ui, &http, Some(&cli_config), None).await,
        ProviderAuthOutcome::Status(format!(
            "Saved API key for Prime Inference. Credentials saved to {}. Using personal account.",
            agent_dir.join("auth.json").display()
        ))
    );
    assert_eq!(
            ui.progress_log(),
            vec![
                "Checking existing Prime CLI credentials...".to_string(),
                "Existing Prime CLI key cannot access Prime Inference (HTTP 403: denied). Starting browser login..."
                    .to_string(),
                "Checking Prime Inference access...".to_string(),
                "Loading Prime teams...".to_string(),
            ]
        );
    let (_, auth, prompts) = ui.logs();
    assert_eq!(
        auth,
        vec![
            "Code: ch-1\nhttps://app.primeintellect.ai/dashboard/tokens/challenge?code=ch-1"
                .to_string(),
        ]
    );
    assert_eq!(prompts, vec![BROWSER_PROMPT.to_string()]);
}

#[tokio::test]
async fn a_denied_key_reports_the_ts_error() {
    let http = ScriptedHttp::new(vec![(
        "https://api.primeintellect.ai/api/v1/user/whoami",
        403,
        r#"{"error":{"message":"denied"}}"#,
    )]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let ui = ScriptedUi::new(vec![Some("sk-bad".to_string())], vec![]);
    assert_eq!(
            login(&agent_dir, &ui, &http, None, None).await,
            ProviderAuthOutcome::Error(
                "Failed to login to Prime Inference: Prime API key does not have Prime Inference access (HTTP 403: denied)"
                    .to_string(),
            )
        );
    assert!(AuthStorage::create(&agent_dir)
        .get_all()
        .get("prime-inference")
        .is_none());
    // The core's browser check never ran (the paste won).
    assert_eq!(
        ui.progress_log(),
        vec![
            "No eligible production Prime CLI API key found. Starting browser login...".to_string(),
            "Checking Prime Inference access...".to_string(),
        ]
    );
}

#[tokio::test]
async fn an_empty_paste_reprompts_and_eof_cancels() {
    let http = ScriptedHttp::new(vec![whoami_ok()]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let ui = ScriptedUi::new(vec![Some("   ".to_string()), None], vec![]);
    assert_eq!(
        login(&agent_dir, &ui, &http, None, None).await,
        ProviderAuthOutcome::Cancelled
    );
    assert!(AuthStorage::create(&agent_dir)
        .get_all()
        .get("prime-inference")
        .is_none());
}

#[tokio::test]
async fn a_failed_team_fetch_keeps_the_stored_selection() {
    let http = ScriptedHttp::new(vec![whoami_ok(), (teams_request(), 500, "boom")]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(
        agent_dir.join("auth.json"),
        serde_json::json!({
            "prime-inference": {
                "type": "api_key",
                "key": "sk-same",
                "primeTeam": { "teamId": "t-1", "name": "Team One" }
            }
        })
        .to_string(),
    )
    .expect("write auth");
    let ui = ScriptedUi::new(vec![Some("sk-same".to_string())], vec![]);
    assert_eq!(
        login(&agent_dir, &ui, &http, None, None).await,
        ProviderAuthOutcome::Status(format!(
            "Saved API key for Prime Inference. Credentials saved to {}. Using team \"Team One\".",
            agent_dir.join("auth.json").display()
        ))
    );
    let auth = AuthStorage::create(&agent_dir);
    assert_eq!(
        auth.get_prime_inference_team_selection(),
        StoredPrimeTeam::Team(team("t-1", "Team One"))
    );
}

#[tokio::test]
async fn the_pinned_team_env_skips_the_team_list() {
    let http = ScriptedHttp::new(vec![whoami_ok()]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let ui = ScriptedUi::new(vec![Some("sk-new".to_string())], vec![]);
    assert_eq!(
            login(&agent_dir, &ui, &http, None, Some("env-team")).await,
            ProviderAuthOutcome::Status(format!(
                "Saved API key for Prime Inference. Credentials saved to {}. Using team from PRIME_TEAM_ID.",
                agent_dir.join("auth.json").display()
            ))
        );
    assert!(!http
        .requests()
        .iter()
        .any(|request| request.contains("/api/v1/user/teams")));
}

#[tokio::test]
async fn selecting_personal_account_overrides_the_stored_team() {
    let http = ScriptedHttp::new(vec![
        whoami_ok(),
        (
            teams_request(),
            200,
            r#"{"total_count":1,"data":[{"teamId":"t-2","name":"Two"}]}"#,
        ),
    ]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(
        agent_dir.join("auth.json"),
        serde_json::json!({
            "prime-inference": {
                "type": "api_key",
                "key": "sk-same",
                "primeTeam": { "teamId": "t-1", "name": "Team One" }
            }
        })
        .to_string(),
    )
    .expect("write auth");
    let ui = ScriptedUi::new(
        vec![Some("sk-same".to_string())],
        vec![TeamChoice::PersonalAccount],
    );
    assert_eq!(
        login(&agent_dir, &ui, &http, None, None).await,
        ProviderAuthOutcome::Status(format!(
            "Saved API key for Prime Inference. Credentials saved to {}. Using personal account.",
            agent_dir.join("auth.json").display()
        ))
    );
    let auth = AuthStorage::create(&agent_dir);
    assert_eq!(
        auth.get_prime_inference_team_selection(),
        StoredPrimeTeam::PersonalAccount
    );
}

#[tokio::test]
async fn cancelling_the_team_selection_keeps_the_stored_team() {
    let http = ScriptedHttp::new(vec![
        whoami_ok(),
        (
            teams_request(),
            200,
            r#"{"total_count":1,"data":[{"teamId":"t-2","name":"Two"}]}"#,
        ),
    ]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(
        agent_dir.join("auth.json"),
        serde_json::json!({
            "prime-inference": {
                "type": "api_key",
                "key": "sk-same",
                "primeTeam": { "teamId": "t-1", "name": "Team One" }
            }
        })
        .to_string(),
    )
    .expect("write auth");
    let ui = ScriptedUi::new(
        vec![Some("sk-same".to_string())],
        vec![TeamChoice::Cancelled],
    );
    assert_eq!(
        login(&agent_dir, &ui, &http, None, None).await,
        ProviderAuthOutcome::Status(format!(
            "Saved API key for Prime Inference. Credentials saved to {}. Using team \"Team One\".",
            agent_dir.join("auth.json").display()
        ))
    );
    let auth = AuthStorage::create(&agent_dir);
    assert_eq!(
        auth.get_prime_inference_team_selection(),
        StoredPrimeTeam::Team(team("t-1", "Team One"))
    );
}

#[tokio::test]
async fn the_browser_login_completes_when_the_prompt_never_answers() {
    let http = ScriptedHttp::new(vec![
        whoami_ok(),
        (
            teams_request(),
            200,
            r#"{"total_count":1,"data":[{"teamId":"t-1","name":"Team One"}]}"#,
        ),
    ]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let ui = ScriptedUi::new(
        vec![Some("held".to_string())],
        vec![TeamChoice::Team(team("t-1", "Team One"))],
    );
    // The armed paste never answers: the browser challenge wins the
    // race.
    ui.wait_forever.store(true, Ordering::SeqCst);
    assert_eq!(
        login(&agent_dir, &ui, &http, None, None).await,
        ProviderAuthOutcome::Status(format!(
            "Saved API key for Prime Inference. Credentials saved to {}. Using team \"Team One\".",
            agent_dir.join("auth.json").display()
        ))
    );
    assert_eq!(
        ui.progress_log(),
        vec![
            "No eligible production Prime CLI API key found. Starting browser login...".to_string(),
            "Checking Prime Inference access...".to_string(),
            "Loading Prime teams...".to_string(),
        ]
    );
    let (_, auth, prompts) = ui.logs();
    // The URL keeps only the code, with the code line next to it.
    assert_eq!(
        auth,
        vec![
            "Code: ch-1\nhttps://app.primeintellect.ai/dashboard/tokens/challenge?code=ch-1"
                .to_string(),
        ]
    );
    assert_eq!(prompts, vec![BROWSER_PROMPT.to_string()]);
    assert_eq!(
        http.requests()[..4],
        [
            "https://api.primeintellect.ai/api/v1/auth_challenge/generate".to_string(),
            "https://api.primeintellect.ai/api/v1/auth_challenge/status?challenge=ch-1".to_string(),
            "https://api.primeintellect.ai/api/v1/auth_challenge/status?challenge=ch-1".to_string(),
            "https://api.primeintellect.ai/api/v1/user/whoami".to_string(),
        ]
    );
    let auth = AuthStorage::create(&agent_dir);
    assert!(matches!(
        auth.get_all().credential("prime-inference"),
        Some(pa_core::auth::AuthCredential::ApiKey { key, .. }) if key == "fixture-browser-key"
    ));
    assert_eq!(
        auth.get_prime_inference_team_selection(),
        StoredPrimeTeam::Team(team("t-1", "Team One"))
    );
}

#[tokio::test]
async fn a_failed_browser_falls_back_to_the_paste_prompt() {
    // The challenge generate endpoint is down, so the browser flow
    // fails before its URL shows and the fallback prompt arms.
    let http = ScriptedHttp::without_dynamic(vec![
        (
            "https://api.primeintellect.ai/api/v1/auth_challenge/generate",
            500,
            "Service Unavailable",
        ),
        whoami_ok(),
        (
            teams_request(),
            200,
            r#"{"total_count":1,"data":[{"teamId":"t-1","name":"Team One"}]}"#,
        ),
    ]);
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let ui = ScriptedUi::new(
        vec![Some("sk-new".to_string())],
        vec![TeamChoice::PersonalAccount],
    );
    assert_eq!(
        login(&agent_dir, &ui, &http, None, None).await,
        ProviderAuthOutcome::Status(format!(
            "Saved API key for Prime Inference. Credentials saved to {}. Using personal account.",
            agent_dir.join("auth.json").display()
        ))
    );
    assert_eq!(
            ui.progress_log(),
            vec![
                "No eligible production Prime CLI API key found. Starting browser login..."
                    .to_string(),
                "Browser sign-in unavailable (Failed to generate Prime login challenge: Service Unavailable)."
                    .to_string(),
                "Checking Prime Inference access...".to_string(),
                "Loading Prime teams...".to_string(),
            ]
        );
    let (_, auth, prompts) = ui.logs();
    assert!(auth.is_empty(), "no browser URL on the failed browser");
    assert_eq!(prompts, vec![FALLBACK_PROMPT.to_string()]);
}

/// A loopback catalog server: every request head lands in the log
/// (headers included) and the answer is chosen by request path.
struct CatalogServer {
    port: u16,
    requests: Arc<tokio::sync::watch::Sender<Vec<String>>>,
    _task: tokio::task::JoinHandle<()>,
}

impl CatalogServer {
    async fn start() -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind catalog server");
        let port = listener.local_addr().expect("catalog addr").port();
        let requests: Arc<tokio::sync::watch::Sender<Vec<String>>> =
            Arc::new(tokio::sync::watch::Sender::new(Vec::new()));
        let log = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut buffer = [0u8; 8_192];
                    let mut read = 0usize;
                    loop {
                        let Ok(n) = socket.read(&mut buffer[read..]).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        read += n;
                        if buffer[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                        if read == buffer.len() {
                            break;
                        }
                    }
                    let head = String::from_utf8_lossy(&buffer[..read]).to_string();
                    log.send_modify(|log| log.push(head.clone()));
                    let body = if head.starts_with("GET /api/v1/models") {
                        pi_catalog_payload()
                    } else {
                        provider_catalog_payload()
                    };
                    let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });
        Self {
            port,
            requests,
            _task: task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn recorded(&self) -> Vec<String> {
        self.requests.borrow().clone()
    }

    async fn wait_for(&self, count: usize) {
        self.requests
            .subscribe()
            .wait_for(|log| log.len() >= count)
            .await
            .expect("the server owns the request log");
    }
}

/// The live-shaped Prime Inference `/models` payload: every compiled
/// entry with full specs (enough to pass the catalog coverage gate).
fn pi_catalog_payload() -> String {
    let data: Vec<serde_json::Value> = pa_models::transports::prime_inference_offline_entries()
        .iter()
        .map(|model| {
            serde_json::json!({
                "id": model.id,
                "display_name": model.name,
                "pricing": {
                    "input_usd_per_mtok": model.cost.input.as_f64(),
                    "output_usd_per_mtok": model.cost.output.as_f64(),
                },
                "specs": {
                    "context_window": model.context_window,
                    "max_output_tokens": model.max_tokens,
                    "supports_reasoning": model.reasoning,
                    "modalities": {"input": ["text"], "output": ["text"]},
                },
            })
        })
        .collect();
    serde_json::json!({"data": data}).to_string()
}

/// A minimal valid provider catalog (one pinned anthropic transport).
fn provider_catalog_payload() -> String {
    let anthropic = pa_models::transports::compiled_models()
        .iter()
        .find(|model| model.provider == "anthropic")
        .expect("compiled anthropic")
        .clone();
    serde_json::json!({
        "schemaVersion": 1,
        "models": [{
            "id": anthropic.id,
            "name": anthropic.name,
            "api": anthropic.api,
            "provider": anthropic.provider,
            "baseUrl": anthropic.base_url,
            "reasoning": anthropic.reasoning,
            "input": ["text"],
            "cost": {
                "input": anthropic.cost.input.as_f64(),
                "output": anthropic.cost.output.as_f64(),
                "cacheRead": anthropic.cost.cache_read.as_f64(),
                "cacheWrite": anthropic.cost.cache_write.as_f64(),
            },
            "contextWindow": anthropic.context_window,
            "maxTokens": anthropic.max_tokens,
        }]
    })
    .to_string()
}

#[tokio::test]
async fn the_login_completion_refreshes_the_catalog_with_the_new_credentials() {
    // The fresh-install sequence: no auth.json, the daemon's startup
    // refresh runs without credentials (the Prime Inference layer is
    // skipped, no cache is written), then the login writes auth.json
    // and its completion must refresh under the new credentials.
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(agent_dir.join("models")).expect("models dir");
    let server = CatalogServer::start().await;
    // The hermetic process-shared catalog: both fetch layers point at
    // the loopback server.
    let catalog = Arc::new(pa_models::ModelCatalog::with_urls(
        Some(agent_dir.join("models")),
        Some(dir.path().join("bundled")),
        &server.url("/catalog"),
        &server.url("/api/v1"),
    ));
    pa_core::models::install_catalog(&agent_dir.join("models.json"), catalog);

    // Startup with no credentials: only the public layer fetches.
    let _ = pa_core::models::startup_refresh(&agent_dir);
    server.wait_for(1).await;
    assert!(
        server
            .recorded()
            .iter()
            .all(|head| !head.contains("GET /api/v1/models")),
        "startup without credentials never fetches the Prime Inference catalog"
    );
    assert!(!agent_dir
        .join("models/prime-inference-models-cache.json")
        .exists());

    // The login: a pasted key plus a team pick (the team header lands
    // before the completion refresh fires).
    let http = ScriptedHttp::new(vec![
        whoami_ok(),
        (
            teams_request(),
            200,
            r#"{"total_count":1,"data":[{"teamId":"t-1","name":"Team One","slug":"one","role":"member"}]}"#,
        ),
    ]);
    let ui = ScriptedUi::new(
        vec![Some("sk-new".to_string())],
        vec![TeamChoice::Team(PrimeTeamCredential {
            slug: Some("one".to_string()),
            role: Some("member".to_string()),
            ..team("t-1", "Team One")
        })],
    );
    assert!(matches!(
        login(&agent_dir, &ui, &http, None, None).await,
        ProviderAuthOutcome::Status(_)
    ));

    // The completion refreshed the Prime Inference layer under the new
    // credentials: the credentialed request landed and the cache was
    // written (on the unfixed login path neither happens before a
    // restart or the hourly tick).
    let credentialed = server
        .recorded()
        .into_iter()
        .find(|head| head.contains("GET /api/v1/models"))
        .expect("the login completion refreshed the Prime Inference catalog");
    let lowered = credentialed.to_ascii_lowercase();
    assert!(
        lowered.contains("authorization: bearer sk-new"),
        "the refresh rode the just-written key: {credentialed}"
    );
    assert!(
        lowered.contains("x-prime-team-id: t-1"),
        "the refresh rode the picked team: {credentialed}"
    );
    assert!(agent_dir
        .join("models/prime-inference-models-cache.json")
        .exists());
}
