use super::{
    mpsc, AgentView, Duration, ExitGuard, Future, Instant, KeybindingsManager, Pin, Renderer,
    Result, SessionUi, UiInput,
};

pub trait OnboardingSink: Send + Sync {
    fn onboarding_shown(&self) -> bool;
    fn agent_traces_choice_written(&self) -> bool;
    /// # Errors
    ///
    /// Returns `Err` when persisting the choice to the settings store fails.
    fn set_agent_traces_enabled(&self, enabled: bool) -> anyhow::Result<()>;
    /// # Errors
    ///
    /// Returns `Err` when persisting the completion marker fails.
    fn mark_onboarding_complete(&self) -> anyhow::Result<()>;
    fn onboarding_incomplete(
        &self,
        outcome: &'static str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

pub type ModelReadiness = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
pub struct OnboardingTask {
    pub sink: std::sync::Arc<dyn OnboardingSink>,
    pub model_ready: ModelReadiness,
    pub current_model: Option<pa_types::ai::Model>,
    pub provider_auth: Option<crate::provider_auth::ProviderAuthCommandsHandle>,
}

impl std::fmt::Debug for OnboardingTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnboardingTask").finish()
    }
}

struct OnboardingFlowTask {
    join: tokio::task::JoinHandle<crate::provider_auth::ProviderAuthOutcome>,
    cancel: crate::auth_panel::FlowCancel,
}

impl OnboardingFlowTask {
    fn spawn<F>(future: F, cancel: crate::auth_panel::FlowCancel) -> Self
    where
        F: std::future::Future<Output = crate::provider_auth::ProviderAuthOutcome> + Send + 'static,
    {
        OnboardingFlowTask {
            join: tokio::spawn(future),
            cancel,
        }
    }

    fn settle(
        &mut self,
    ) -> &mut tokio::task::JoinHandle<crate::provider_auth::ProviderAuthOutcome> {
        &mut self.join
    }

    async fn end(self) {
        self.cancel.mark();
        let _ = self.join.await;
    }
}

enum PaneOutcome {
    Decision(crate::onboarding::OnboardingDecision),
    InputClosed,
    Flow(Result<crate::provider_auth::ProviderAuthOutcome, tokio::task::JoinError>),
}

pub(super) struct PaneDrive<'a> {
    pub(super) ui_rx: &'a mut mpsc::UnboundedReceiver<UiInput>,
    pub(super) renderer: &'a mut Renderer,
    pub(super) exit_guard: &'a ExitGuard,
    pub(super) keybindings: KeybindingsManager,
    pub(super) auth_panel_rx: &'a mut mpsc::UnboundedReceiver<crate::auth_panel::AuthPanelRequest>,
    pub(super) headless_done: &'a mut bool,
}

enum PaneBarrier {
    Render {
        needle: String,
        baseline: usize,
        deadline: Instant,
    },
    Gone {
        needle: String,
        deadline: Instant,
    },
}

async fn drive_onboarding_pane(
    view: &mut AgentView,
    drive: &mut PaneDrive<'_>,
    mut screen: crate::onboarding::OnboardingScreen,
    mut flow: Option<OnboardingFlowTask>,
    osc_sink: &mut crate::clipboard::OscSink,
) -> Result<(crate::onboarding::OnboardingScreen, PaneOutcome)> {
    let mut barrier: Option<PaneBarrier> = None;
    loop {
        if let Some(armed) = barrier.take() {
            let satisfied = drive
                .renderer
                .headless_frames()
                .is_some_and(|frames| match &armed {
                    PaneBarrier::Render {
                        needle, baseline, ..
                    } => frames
                        .get(*baseline..)
                        .unwrap_or_default()
                        .iter()
                        .any(|frame| frame.contains(needle.as_str())),
                    PaneBarrier::Gone { needle, .. } => !frames
                        .last()
                        .is_some_and(|frame| frame.contains(needle.as_str())),
                });
            let expired = match &armed {
                PaneBarrier::Render { deadline, .. } | PaneBarrier::Gone { deadline, .. } => {
                    Instant::now() > *deadline
                }
            };
            if !satisfied && !expired {
                barrier = Some(armed);
            }
        }
        view.overlay = Some(crate::view::Overlay::Onboarding(screen));
        match drive.renderer {
            Renderer::Terminal { .. } => {
                if let Some(renderer) = drive.renderer.is_terminal_mut() {
                    if let Err(error) = crate::app::draw(renderer, view) {
                        if let Some(task) = flow.take() {
                            task.end().await;
                        }
                        return Err(error);
                    }
                }
            }
            Renderer::Headless { .. } => drive.renderer.render_headless_pane(view),
        }
        let Some(crate::view::Overlay::Onboarding(mut pane)) = view.overlay.take() else {
            unreachable!("the pane mounts at the top of every iteration");
        };
        tokio::select! {
            maybe_input = drive.ui_rx.recv(), if barrier.is_none() => {
                let Some(input) = maybe_input else {
                    if let Some(task) = flow.take() {
                        task.end().await;
                    }
                    return Ok((pane, PaneOutcome::InputClosed));
                };
                match input {
                UiInput::Key(key) => {
                    let Some(key_id) = crate::keys::key_event_to_id(&key) else {
                        screen = pane;
                        continue;
                    };
                    drive.exit_guard.note_key_handled(&key_id);
                    if let Some(decision) = pane.handle_key(&key_id, &drive.keybindings, osc_sink) {
                        if let Some(task) = flow.take() {
                            task.end().await;
                        }
                        return Ok((pane, PaneOutcome::Decision(decision)));
                    }
                }
                UiInput::Paste(text) => {
                    pane.handle_paste(&text);
                }
                UiInput::HeadlessDone => *drive.headless_done = true,
                UiInput::Timestamp(_) => {
                    if let Some(task) = flow.take() {
                        task.end().await;
                    }
                    anyhow::bail!("headless timing markers require an attached session");
                }
                UiInput::WaitRender { needle, timeout_ms } => {
                    let holds_now = drive.renderer.headless_frames().is_some_and(|frames| {
                        frames.last().is_some_and(|frame| frame.contains(needle.as_str()))
                    });
                    if !holds_now {
                        if let Some(frames) = drive.renderer.headless_frames() {
                            barrier = Some(PaneBarrier::Render {
                                needle,
                                baseline: frames.len(),
                                deadline: Instant::now()
                                    + Duration::from_millis(timeout_ms),
                            });
                        }
                    }
                }
                UiInput::WaitGone { needle, timeout_ms } => {
                    let holds_now = drive.renderer.headless_frames().is_some_and(|frames| {
                        !frames.last().is_some_and(|frame| frame.contains(needle.as_str()))
                    });
                    if !holds_now {
                        barrier = Some(PaneBarrier::Gone {
                            needle,
                            deadline: Instant::now()
                                + Duration::from_millis(timeout_ms),
                        });
                    }
                }
                UiInput::Submit(_)
                | UiInput::SubmitAndSettle { .. }
                | UiInput::SettleIdle
                | UiInput::InputChunkEnd
                | UiInput::Mouse(_)
                | UiInput::WaitIdle { .. }
                | UiInput::ScrollTop
                | UiInput::Resize => {}
                }
            }
            maybe_request = drive.auth_panel_rx.recv() => {
                if let Some(request) = maybe_request {
                    pane.apply_auth_request(request);
                }
            }
            settled = async {
                match flow.as_mut() {
                    Some(task) => task.settle().await,
                    None => std::future::pending().await,
                }
            } => {
                return Ok((pane, PaneOutcome::Flow(settled)));
            }
            () = tokio::time::sleep(Duration::from_millis(120)) => {
                pane.tick();
            }
        }
        screen = pane;
    }
}

pub(super) async fn run_onboarding_phase(
    task: &OnboardingTask,
    session: &mut SessionUi,
    view: &mut AgentView,
    drive: &mut PaneDrive<'_>,
) -> Result<bool> {
    if task.sink.onboarding_shown() {
        return Ok(false);
    }
    let result = run_onboarding_flow(task, session, view, drive).await;
    if !task.sink.onboarding_shown() {
        task.sink
            .onboarding_incomplete(if result.is_err() { "error" } else { "aborted" })
            .await;
    }
    result
}

async fn run_onboarding_flow(
    task: &OnboardingTask,
    session: &mut SessionUi,
    view: &mut AgentView,
    drive: &mut PaneDrive<'_>,
) -> Result<bool> {
    if (task.model_ready)() {
        if task.sink.agent_traces_choice_written() {
            if let Err(error) = task.sink.mark_onboarding_complete() {
                warn_onboarding_persist_failure(session, view, &error);
            }
            return Ok(false);
        }
        let screen = crate::onboarding::OnboardingScreen::new();
        let (_screen, outcome) =
            drive_onboarding_pane(view, &mut *drive, screen, None, &mut session.osc_sink).await?;
        match outcome {
            PaneOutcome::InputClosed => return Ok(false),
            PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Exit) => return Ok(true),
            PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Selected(index)) => {
                if let Err(error) = task.sink.set_agent_traces_enabled(index == 0) {
                    warn_onboarding_persist_failure(session, view, &error);
                }
            }
            PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Cancelled) => {}
            PaneOutcome::Decision(
                crate::onboarding::OnboardingDecision::Begin
                | crate::onboarding::OnboardingDecision::Pick(_),
            )
            | PaneOutcome::Flow(_) => {
                unreachable!("the question panel yields Selected or Cancelled only")
            }
        }
        if let Err(error) = task.sink.mark_onboarding_complete() {
            warn_onboarding_persist_failure(session, view, &error);
        }
        return Ok(false);
    }

    let screen = crate::onboarding::OnboardingScreen::welcome();
    let (mut screen, outcome) =
        drive_onboarding_pane(view, &mut *drive, screen, None, &mut session.osc_sink).await?;
    match outcome {
        PaneOutcome::InputClosed => return Ok(false),
        PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Exit) => return Ok(true),
        PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Begin) => {}
        PaneOutcome::Decision(
            crate::onboarding::OnboardingDecision::Selected(_)
            | crate::onboarding::OnboardingDecision::Cancelled
            | crate::onboarding::OnboardingDecision::Pick(_),
        )
        | PaneOutcome::Flow(_) => {
            unreachable!("the welcome screen yields Begin or Exit only")
        }
    }

    let Some(provider_auth) = task.provider_auth.clone() else {
        return Ok(false);
    };
    let prime_row = provider_auth
        .0
        .login_options()
        .await
        .into_iter()
        .find(|row| row.id == crate::provider_auth::PRIME_INFERENCE_PROVIDER_ID);
    let Some(prime_row) = prime_row else {
        return Ok(false);
    };
    let prime_panel = session.auth_panel_handle();
    let prime_cancel = prime_panel.cancel_signal();
    let mut prime_dialog =
        crate::auth_panel::AuthPanel::onboarding(format!("Login to {}", prime_row.name));
    prime_dialog.set_cancel_signal(prime_cancel.clone());
    screen.mount_panel(crate::onboarding_flow::OnboardingPanel::Auth {
        panel: std::boxed::Box::new(prime_dialog),
        heading: Some(crate::onboarding_flow::PRIME_LOGIN_HEADING.to_string()),
    });
    let prime_row_for_flow = prime_row.clone();
    let prime_auth = provider_auth.clone();
    let prime_flow = OnboardingFlowTask::spawn(
        async move {
            prime_auth
                .0
                .login_on_panel(&prime_row_for_flow, prime_panel)
                .await
        },
        prime_cancel,
    );
    let (mut screen, outcome) = drive_onboarding_pane(
        view,
        &mut *drive,
        screen,
        Some(prime_flow),
        &mut session.osc_sink,
    )
    .await?;
    let login = match outcome {
        PaneOutcome::InputClosed => return Ok(false),
        PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Exit) => return Ok(true),
        PaneOutcome::Flow(result) => result.unwrap_or_else(|_| {
            crate::provider_auth::ProviderAuthOutcome::Error(
                "the Prime Inference login task failed".to_string(),
            )
        }),
        PaneOutcome::Decision(_) => {
            unreachable!("the login dialog yields no decisions")
        }
    };
    match login {
        crate::provider_auth::ProviderAuthOutcome::Status(message) => {
            session
                .apply_auth_outcome(
                    crate::provider_auth::ProviderAuthOutcome::Status(message),
                    crate::provider_auth::PRIME_INFERENCE_PROVIDER_ID,
                    view,
                )
                .await;
        }
        outcome => {
            session
                .apply_auth_outcome(
                    outcome,
                    crate::provider_auth::PRIME_INFERENCE_PROVIDER_ID,
                    view,
                )
                .await;
            return Ok(false);
        }
    }

    let prime_default = task.current_model.is_none();
    if prime_default {
        session.apply_prime_inference_default_model(view).await;
    }

    loop {
        let rows = provider_auth.0.login_options().await;
        let mut seen = std::collections::HashSet::new();
        let options: Vec<crate::onboarding_flow::ProviderPickerOption> = rows
            .iter()
            .filter(|row| {
                row.id != crate::provider_auth::PRIME_INFERENCE_PROVIDER_ID
                    && !row.id.starts_with("mcp:")
            })
            .filter(|row| seen.insert(row.id.clone()))
            .map(|row| crate::onboarding_flow::ProviderPickerOption {
                id: row.id.clone(),
                name: crate::menu_panel::scrub_controls(&row.name),
                connected: row.configured,
                available: row.available,
            })
            .collect();
        if options.is_empty() {
            break;
        }
        screen.mount_panel(crate::onboarding_flow::OnboardingPanel::Providers(
            crate::onboarding_flow::ProviderPicker::new(options, prime_default),
        ));
        let (picked_screen, outcome) =
            drive_onboarding_pane(view, &mut *drive, screen, None, &mut session.osc_sink).await?;
        screen = picked_screen;
        let pick = match outcome {
            PaneOutcome::InputClosed => return Ok(false),
            PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Exit) => return Ok(true),
            PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Pick(
                crate::onboarding_flow::ProviderPick::Continue
                | crate::onboarding_flow::ProviderPick::Cancelled,
            )) => break,
            PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Pick(
                crate::onboarding_flow::ProviderPick::Provider(id),
            )) => id,
            PaneOutcome::Decision(
                crate::onboarding::OnboardingDecision::Selected(_)
                | crate::onboarding::OnboardingDecision::Cancelled
                | crate::onboarding::OnboardingDecision::Begin,
            )
            | PaneOutcome::Flow(_) => unreachable!("the picker yields Pick only"),
        };
        let row = rows
            .iter()
            .find(|row| row.id == pick)
            .expect("the picked row came from the same options list");
        if row.flow == crate::provider_auth::AuthFlow::ApiKeyPrompt {
            let panel = session.auth_panel_handle();
            let prompt_cancel = panel.cancel_signal();
            let mut api_key_dialog =
                crate::auth_panel::AuthPanel::onboarding(format!("Login to {}", row.name));
            api_key_dialog.set_cancel_signal(prompt_cancel.clone());
            screen.mount_panel(crate::onboarding_flow::OnboardingPanel::Auth {
                panel: std::boxed::Box::new(api_key_dialog),
                heading: None,
            });
            let prompt_cancel_body = prompt_cancel.clone();
            let provider_id = row.id.clone();
            let row = row.clone();
            let prompt_auth = provider_auth.clone();
            let prompt_flow = OnboardingFlowTask::spawn(
                async move {
                    match panel
                        .paste_prompt(
                            crate::onboarding_flow::API_KEY_PROMPT,
                            crate::auth_panel::PastePromptTone::Text,
                            crate::auth_panel::PasteStyle::Masked,
                        )
                        .await
                    {
                        Some(api_key) if !prompt_cancel_body.cancelled() => {
                            prompt_auth.0.login(&row, Some(&api_key)).await
                        }
                        _ => crate::provider_auth::ProviderAuthOutcome::Cancelled,
                    }
                },
                prompt_cancel,
            );
            let (prompted_screen, outcome) = drive_onboarding_pane(
                view,
                &mut *drive,
                screen,
                Some(prompt_flow),
                &mut session.osc_sink,
            )
            .await?;
            screen = prompted_screen;
            match outcome {
                PaneOutcome::InputClosed => return Ok(false),
                PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Exit) => {
                    return Ok(true);
                }
                PaneOutcome::Flow(result) => {
                    let outcome = result.unwrap_or_else(|_| {
                        crate::provider_auth::ProviderAuthOutcome::Error(
                            "the provider login task failed".to_string(),
                        )
                    });
                    session
                        .apply_auth_outcome(outcome, &provider_id, view)
                        .await;
                }
                PaneOutcome::Decision(_) => {
                    unreachable!("the key prompt dialog yields no decisions")
                }
            }
        } else {
            let panel = session.auth_panel_handle();
            let service_cancel = panel.cancel_signal();
            let mut service_dialog =
                crate::auth_panel::AuthPanel::onboarding(format!("Login to {}", row.name));
            service_dialog.set_cancel_signal(service_cancel.clone());
            screen.mount_panel(crate::onboarding_flow::OnboardingPanel::Auth {
                panel: std::boxed::Box::new(service_dialog),
                heading: None,
            });
            let provider_id = row.id.clone();
            let row = row.clone();
            let service_auth = provider_auth.clone();
            let provider_login = OnboardingFlowTask::spawn(
                async move { service_auth.0.login_on_panel(&row, panel).await },
                service_cancel,
            );
            let (login_screen, outcome) = drive_onboarding_pane(
                view,
                &mut *drive,
                screen,
                Some(provider_login),
                &mut session.osc_sink,
            )
            .await?;
            screen = login_screen;
            match outcome {
                PaneOutcome::InputClosed => return Ok(false),
                PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Exit) => {
                    return Ok(true);
                }
                PaneOutcome::Flow(result) => {
                    let outcome = result.unwrap_or_else(|_| {
                        crate::provider_auth::ProviderAuthOutcome::Error(
                            "the provider login task failed".to_string(),
                        )
                    });
                    session
                        .apply_auth_outcome(outcome, &provider_id, view)
                        .await;
                }
                PaneOutcome::Decision(_) => {
                    unreachable!("the login dialog yields no decisions")
                }
            }
        }
    }

    if !task.sink.agent_traces_choice_written() {
        screen.mount_panel(crate::onboarding_flow::OnboardingPanel::Question(
            crate::onboarding_choice::OnboardingChoice::new(
                crate::onboarding::trace_question_options(),
                None,
                crate::onboarding::trace_question_config(),
            ),
        ));
        let (_screen, outcome) =
            drive_onboarding_pane(view, &mut *drive, screen, None, &mut session.osc_sink).await?;
        match outcome {
            PaneOutcome::InputClosed => return Ok(false),
            PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Exit) => return Ok(true),
            PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Selected(index)) => {
                if let Err(error) = task.sink.set_agent_traces_enabled(index == 0) {
                    warn_onboarding_persist_failure(session, view, &error);
                }
            }
            PaneOutcome::Decision(crate::onboarding::OnboardingDecision::Cancelled) => {}
            PaneOutcome::Decision(
                crate::onboarding::OnboardingDecision::Begin
                | crate::onboarding::OnboardingDecision::Pick(_),
            )
            | PaneOutcome::Flow(_) => {
                unreachable!("the question panel yields Selected or Cancelled only")
            }
        }
    }
    if (task.model_ready)() {
        if let Err(error) = task.sink.mark_onboarding_complete() {
            warn_onboarding_persist_failure(session, view, &error);
        }
    }
    Ok(false)
}

fn warn_onboarding_persist_failure(
    session: &mut SessionUi,
    view: &mut AgentView,
    error: &anyhow::Error,
) {
    view.push_entry(crate::chat::ChatEntry::Status {
        text: format!(
            "\u{26a0} The onboarding answer could not be saved ({error}); the first-run flow may appear again."
        ),
        kind: crate::chat::StatusKind::Warning,
    });
    session.dirty = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejected_timing_marker_ends_active_login_flow() {
        let (auth_tx, mut auth_rx) = mpsc::unbounded_channel();
        let panel = crate::auth_panel::AuthPanelHandle::new(auth_tx);
        let cancel = panel.cancel_signal();
        let flow_cancel = cancel.clone();
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel();
        let flow = OnboardingFlowTask::spawn(
            async move {
                while !flow_cancel.cancelled() {
                    tokio::task::yield_now().await;
                }
                done_tx.send(()).expect("flow completion receiver");
                crate::provider_auth::ProviderAuthOutcome::Cancelled
            },
            cancel.clone(),
        );
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (timing_tx, _timing_rx) = std::sync::mpsc::channel();
        ui_tx
            .send(UiInput::Timestamp(timing_tx))
            .expect("queued marker");
        let mut view = AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ));
        let mut renderer = Renderer::Headless {
            width: 80,
            height: 24,
            frames: Vec::new(),
            renders: 0,
        };
        let exit_guard = ExitGuard::new();
        let mut headless_done = false;
        let mut drive = PaneDrive {
            ui_rx: &mut ui_rx,
            renderer: &mut renderer,
            exit_guard: &exit_guard,
            keybindings: KeybindingsManager::new(),
            auth_panel_rx: &mut auth_rx,
            headless_done: &mut headless_done,
        };
        let mut osc_sink = crate::clipboard::OscSink::Buffer(Vec::new());
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            drive_onboarding_pane(
                &mut view,
                &mut drive,
                crate::onboarding::OnboardingScreen::new(),
                Some(flow),
                &mut osc_sink,
            ),
        )
        .await
        .expect("pane exits promptly")
        .err()
        .expect("onboarding rejects session timing markers");
        assert_eq!(
            error.to_string(),
            "headless timing markers require an attached session"
        );
        assert!(cancel.cancelled());
        assert_eq!(done_rx.try_recv(), Ok(()));
    }
}
