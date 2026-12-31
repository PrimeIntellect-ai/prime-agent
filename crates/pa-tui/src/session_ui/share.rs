//! The `/update`, `/traces`, `/copy`, `/export`, and `/share` runs — the
//! spawned one-way tasks and their note outcomes.
use super::off_loop::CommandFold;
use super::{
    export_share, key_event_to_id, AgentView, DaemonClient, DaemonCommand, GhAuthStatus,
    GistOutcome, InfoContent, KeyEvent, Map, Overlay, Result, SessionUi, ShareLoader, StatusKind,
    Value,
};

/// The `/share` upload task's report: the created gist or the failure
/// message.
pub(crate) type ShareNote = Result<GistOutcome, String>;

/// The background `/update` run's report: the new build's version line, or
/// the failure message.
pub(crate) type UpdateNote = std::result::Result<String, String>;

/// The `/traces upload-all` sweep's reports: the live progress counter and
/// the settled summary.
pub(crate) type TracesUploadNote = crate::traces::TraceUploadAllNote;

/// A `/share` upload in flight: the abortable task and the temp export.
pub(crate) struct ShareRun {
    /// The upload task; aborting it kills `gh` (`kill_on_drop`).
    task: tokio::task::JoinHandle<()>,
    /// The run's own temp dir holding the HTML export `gh gist create`
    /// uploads (removed on settle).
    tmp_dir: std::path::PathBuf,
}

/// A `/traces upload-all` run in flight.
pub(super) struct TraceUploadAllRun {
    /// The sweep task; aborting it drops the engine's requests mid-flight.
    task: tokio::task::JoinHandle<()>,
    /// The cancel handle the clear key fires.
    pub(super) cancel: crate::traces::TraceUploadCancel,
}

/// Why the parked traces login runs: the `login` arm, or the `on` arm's
/// credential-less entry.
pub(super) enum TracesLoginIntent {
    Login,
    Enable,
}

impl SessionUi {
    // Update (/update)

    /// The confirmed update: spawn the download+install OUT-OF-BAND. The run replaces only the
    /// on-disk binary (the running binary is in-memory), so the TUI stays mounted, the daemon keeps
    /// running, and the outcome lands as a row through [`Self::update_notes`].
    pub(super) fn spawn_update(&mut self, view: &mut AgentView) {
        let Some(update) = self.update_commands.clone() else {
            self.note("/update is not available in this client yet", view);
            return;
        };
        let notes = self.update_notes.clone();
        if view
            .transition_update_progress(crate::update_progress::UpdateProgressEvent::Start)
            .is_err()
        {
            self.note_as(
                "An update is already running; its outcome lands here when it finishes.",
                StatusKind::Warning,
                view,
            );
            return;
        }
        self.dirty = true;
        tokio::spawn(async move {
            let outcome = update.0.run_update().await;
            let _ = notes.send(outcome);
        });
    }

    /// The landed outcome: the success row names the new build (restart runs
    /// it), else the error row carries the installer's failure.
    pub(crate) fn apply_update_note(
        &mut self,
        outcome: UpdateNote,
        view: &mut AgentView,
    ) -> Result<()> {
        let transition = view.transition_update_progress(
            crate::update_progress::UpdateProgressEvent::Outcome(outcome),
        )?;
        self.dirty |= transition.changed;
        if let Some(outcome) = transition.settled {
            self.emit_update_note(outcome, view);
        }
        Ok(())
    }

    pub(crate) fn emit_update_note(&mut self, outcome: UpdateNote, view: &mut AgentView) {
        match outcome {
            Ok(version) => self.note(
                &format!("Updated to {version} — restart prime-agent to run it"),
                view,
            ),
            Err(message) => self.error_row(&message, view),
        }
    }

    // Trace sharing (/traces)

    /// `/traces [status|on|off|preview|upload|upload-current|upload-all|login]`:
    /// the full TS command family over the composition root's trace engine. The engine reads,
    /// writes, and uploads run off the UI loop.
    pub(crate) fn handle_traces_command(
        &mut self,
        resolved: &pa_types::slash_commands::ResolvedSlashCommand,
        view: &mut AgentView,
    ) {
        let Some(traces) = self.traces.clone() else {
            self.note("/traces is not available in this client yet", view);
            return;
        };
        let (read, status) = match resolved.args.trim().to_lowercase().as_str() {
            "" | "status" => (TraceRead::Status, "Loading trace sharing status…"),
            "on" | "enable" => (TraceRead::Enable, "Enabling trace sharing…"),
            "preview" => (TraceRead::Preview, "Preparing the trace preview…"),
            "upload" | "upload-current" => (TraceRead::UploadCurrent, "Uploading the trace…"),
            "upload-all" => (TraceRead::UploadAll, "Starting the trace upload…"),
            "off" | "disable" => {
                self.run_off_loop("Disabling trace sharing…", async move {
                    let written = traces.0.set_enabled(false).await;
                    move |ui: &mut SessionUi, view: &mut AgentView| match written {
                        Ok(()) => ui.note("Trace sharing disabled.", view),
                        Err(error) => ui.error_row(
                            &format!("Trace sharing disabled write failed: {error:#}"),
                            view,
                        ),
                    }
                });
                return;
            }
            "login" => {
                // The terminal port parks the flow against the inline auth panel (the run
                // loop mounts it right after this key).
                self.pending_traces_login = Some(TracesLoginIntent::Login);
                return;
            }
            _ => {
                self.note_as(
                    "Usage: /traces [status|on|off|preview|upload|upload-current|upload-all|login]",
                    StatusKind::Warning,
                    view,
                );
                return;
            }
        };
        let client = self.client.clone();
        let state_request = self.connection_state_command();
        self.run_off_loop(status, read_traces(read, traces, client, state_request));
    }

    /// The upload-all sweep, started on the loop once its credential and session dir landed.
    fn start_trace_upload_all(
        &mut self,
        traces: crate::traces::TracesCommandsHandle,
        session_dir: Option<String>,
        view: &mut AgentView,
    ) {
        if self.trace_upload.is_some() {
            self.note_as(
                "A trace upload is already running. Cancel it before starting another.",
                StatusKind::Warning,
                view,
            );
            return;
        }
        let notes = self.traces_upload_notes.clone();
        let cancel = crate::traces::TraceUploadCancel::new();
        let run_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let report = traces
                .0
                .upload_all(session_dir.as_deref(), notes.clone(), run_cancel.clone())
                .await;
            let _ = notes.send(crate::traces::TraceUploadAllNote::Done {
                result: report,
                cancelled: run_cancel.is_cancelled(),
            });
        });
        self.trace_upload = Some(TraceUploadAllRun { task, cancel });
    }

    /// The preview block, or the fallback status rows.
    fn apply_trace_preview(
        &mut self,
        outcome: crate::traces::TracePreviewOutcome,
        view: &mut AgentView,
    ) {
        match outcome {
            crate::traces::TracePreviewOutcome::Ready(info) => {
                let rows = crate::traces::preview_block(&info);
                self.open_info_panel(view, None, InfoContent::Rows(rows));
                self.track_menu_opened("traces", "command");
            }
            crate::traces::TracePreviewOutcome::NoSessionFile => {
                self.note(
                    "Trace preview is unavailable until the current session has a persisted assistant response.",
                    view,
                );
            }
            crate::traces::TracePreviewOutcome::EmptySession => {
                self.note("The current trace is empty.", view);
            }
            crate::traces::TracePreviewOutcome::Invalid { message }
            | crate::traces::TracePreviewOutcome::Failed { message } => {
                self.note(&format!("Trace preview failed: {message}."), view);
            }
        }
    }

    /// Whether a parked `/traces login` waits for the panel mount.
    pub(crate) fn pending_traces_login(&self) -> bool {
        self.pending_traces_login.is_some()
    }

    /// The parked traces login: mount the inline auth panel and spawn the flow against it; the
    /// settled outcome folds in through the panel channel and continues the enable intent.
    pub(crate) fn run_traces_login(&mut self, view: &mut AgentView) {
        // The park is consumed here: the key-path check spawns the flow exactly
        // once.
        let Some(intent) = self.pending_traces_login.take() else {
            return;
        };
        let Some(traces) = self.traces.clone() else {
            return;
        };
        self.traces_login_run = Some(intent);
        self.traces_login_gen += 1;
        let gen = self.traces_login_gen;
        let panel = crate::auth_panel::AuthPanelHandle::new(self.auth_panel_notes.clone());
        let mut traces_dialog = crate::auth_panel::AuthPanel::new("Login to Prime Agent Traces");
        traces_dialog.set_cancel_signal(panel.cancel_signal());
        view.overlay = Some(Overlay::AuthPanel(traces_dialog));
        tokio::spawn(async move {
            let outcome = traces.0.login(panel.clone()).await;
            panel.send(crate::auth_panel::AuthPanelRequest::TracesSettled { outcome, gen });
        });
    }

    /// A settled traces login: the outcome row lands, and the enable intent
    /// continues off the UI loop.
    pub(crate) fn finish_traces_login(
        &mut self,
        outcome: crate::traces::TraceLoginOutcome,
        view: &mut AgentView,
    ) {
        let intent = self.traces_login_run.take();
        let Some(traces) = self.traces.clone() else {
            return;
        };
        match outcome {
            crate::traces::TraceLoginOutcome::Status(message) => {
                self.note(&message, view);
                if matches!(intent, Some(TracesLoginIntent::Enable)) {
                    let client = self.client.clone();
                    let state_request = self.connection_state_command();
                    self.run_off_loop("Enabling trace sharing…", async move {
                        // A still-missing credential is the error row; a resolved one
                        // continues the enable.
                        if traces.0.credential().await.is_none() {
                            return Box::new(|ui: &mut SessionUi, view: &mut AgentView| {
                                ui.error_row("Trace sharing needs a Prime API key.", view);
                            }) as CommandFold;
                        }
                        enable_traces(&traces, &client, state_request).await
                    });
                }
            }
            crate::traces::TraceLoginOutcome::Error(message) => {
                self.error_row(&message, view);
            }
            // A cancelled login stays silent.
            crate::traces::TraceLoginOutcome::Cancelled => {}
        }
        self.dirty = true;
    }

    /// Whether a `/traces upload-all` sweep is in flight (the run loop
    /// must not end before its outcome row lands).
    pub(crate) fn traces_upload_pending(&self) -> bool {
        self.trace_upload.is_some()
    }

    /// One upload-all note (the run loop folds it in): the live counter rewrites the status row in
    /// place; the settled run reports the summary (or the cancel row).
    pub(crate) fn apply_traces_upload_note(
        &mut self,
        note: crate::traces::TraceUploadAllNote,
        view: &mut AgentView,
    ) {
        match note {
            crate::traces::TraceUploadAllNote::Progress { completed, total } => {
                let key = view.editor.keybindings().key_text("app.clear");
                self.note(
                    &format!("Uploading traces: {completed}/{total} ({key} to cancel)"),
                    view,
                );
            }
            crate::traces::TraceUploadAllNote::Done { result, cancelled } => {
                // A late outcome after the run went away is ignored (the sweep was superseded); the
                // settled run's task is reaped here.
                let Some(run) = self.trace_upload.take() else {
                    return;
                };
                // Aborting the task cancels the engine's sweep the same
                // way the handle does; the outcome note still folds in.
                run.task.abort();
                if cancelled {
                    self.note("Trace upload cancelled.", view);
                    return;
                }
                if result.total == 0 {
                    self.note("No persisted traces were found.", view);
                    return;
                }
                let mut parts = vec![format!(
                    "Uploaded {} of {} traces",
                    crate::traces::thousands(result.uploaded as u64),
                    crate::traces::thousands(result.total as u64)
                )];
                if result.skipped > 0 {
                    parts.push(format!(
                        "{} skipped",
                        crate::traces::thousands(result.skipped as u64)
                    ));
                }
                if result.failed > 0 {
                    parts.push(format!(
                        "{} failed",
                        crate::traces::thousands(result.failed as u64)
                    ));
                }
                parts.push(format!(
                    "{} bytes stored",
                    crate::traces::thousands(result.bytes_stored)
                ));
                let summary = parts.join("; ");
                if result.failed > 0 {
                    self.note_as(
                        &format!("{summary}. See {} for details.", result.log_path),
                        StatusKind::Warning,
                        view,
                    );
                } else {
                    self.note(&format!("{summary}."), view);
                }
            }
        }
    }

    // Clipboard (/copy)

    /// Fetch the last assistant text from the daemon off the UI loop and copy it to the
    /// clipboard on the loop.
    pub(crate) fn handle_copy_command(&mut self) {
        let client = self.client.clone();
        let request = DaemonCommand::GetLastAssistantText {
            id: None,
            active_session_id: self.active_session_id.clone(),
            rest: Map::default(),
        };
        self.run_off_loop("Copying the last agent message…", async move {
            let reply = super::ui_request(&client, request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| match reply {
                Ok(data) => ui.copy_assistant_text(&data, view),
                Err(error) => ui.error_row(&format!("{error:#}"), view),
            }
        });
    }

    fn copy_assistant_text(&mut self, data: &Value, view: &mut AgentView) {
        let text = data
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        let Some(text) = text else {
            self.error_row("No agent messages to copy yet.", view);
            return;
        };
        match crate::clipboard::copy_to_clipboard(&text, &mut self.osc_sink) {
            Ok(crate::clipboard::CopyOutcome::Confirmed) => {
                self.toast("Copied last agent message to clipboard", view);
            }
            Ok(crate::clipboard::CopyOutcome::Requested) => {
                self.toast(crate::clipboard::CLIPBOARD_REQUESTED, view);
            }
            Err(message) => self.error_row(&message, view),
        }
    }

    // Session export and share (/export, /share)

    /// Export the session to HTML — or, for an explicit `.jsonl` path, the
    /// current branch as a JSONL file — off the UI loop, and report the written path.
    pub(crate) fn handle_export_command(
        &mut self,
        resolved: &pa_types::slash_commands::ResolvedSlashCommand,
    ) {
        let command_text = if resolved.args.is_empty() {
            "/export".to_string()
        } else {
            format!("/export {}", resolved.args)
        };
        let output_path = export_share::path_command_argument(&command_text, "/export");
        let request = if output_path.as_deref().is_some_and(|path| {
            std::path::Path::new(path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        }) {
            DaemonCommand::ExportJsonl {
                id: None,
                active_session_id: self.active_session_id.clone(),
                output_path,
                rest: Map::default(),
            }
        } else {
            DaemonCommand::ExportHtml {
                id: None,
                active_session_id: self.active_session_id.clone(),
                output_path,
                rest: Map::default(),
            }
        };
        let client = self.client.clone();
        self.run_off_loop("Exporting the session…", async move {
            let exported = super::ui_request(&client, request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| match exported {
                Ok(data) => {
                    let path = data.get("path").and_then(Value::as_str).unwrap_or_default();
                    ui.note(&format!("Session exported to: {path}"), view);
                }
                Err(error) => {
                    ui.error_row(&format!("Failed to export session: {error:#}"), view);
                }
            }
        });
    }

    /// Gate on the GitHub CLI and export the session to a temp file off the UI loop, then upload
    /// it as a secret gist while the cancellable loader replaces the editor.
    pub(crate) fn handle_share_command(&mut self) {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        self.run_off_loop("Exporting the session…", async move {
            let exported = export_for_share(&client, active_session_id).await;
            move |ui: &mut SessionUi, view: &mut AgentView| match exported {
                Ok((child, tmp_dir)) => ui.start_share_upload(child, tmp_dir, view),
                Err(message) => ui.error_row(&message, view),
            }
        });
    }

    /// The upload runs in the background: the loader keeps the UI live, the run loop folds the
    /// outcome in when it lands.
    fn start_share_upload(
        &mut self,
        child: tokio::process::Child,
        tmp_dir: std::path::PathBuf,
        view: &mut AgentView,
    ) {
        let notes = self.share_notes.clone();
        let task = tokio::spawn(async move {
            let outcome = export_share::gist_outcome(child).await;
            let _ = notes.send(outcome);
        });
        self.share = Some(ShareRun { task, tmp_dir });
        view.overlay = Some(Overlay::ShareLoader(ShareLoader::new()));
        self.dirty = true;
    }

    /// Whether a `/share` upload is in flight (the run loop must not end
    /// before its outcome row lands).
    pub(crate) fn share_pending(&self) -> bool {
        self.share.is_some()
    }

    /// A `/share` upload settled: drop the loader, clean the temp file, and surface the share URL,
    /// or the failure. A late outcome after a cancel is ignored.
    pub(crate) fn apply_share_outcome(&mut self, outcome: ShareNote, view: &mut AgentView) {
        let Some(run) = self.share.take() else {
            return;
        };
        view.close_overlay_if(|overlay| matches!(overlay, Overlay::ShareLoader(_)));
        let _ = std::fs::remove_dir_all(&run.tmp_dir);
        match outcome {
            Ok(gist) => {
                self.note(
                    &format!("Share URL: {}\nGist: {}", gist.preview_url, gist.gist_url),
                    view,
                );
            }
            Err(message) => {
                self.error_row(&format!("Failed to create gist: {message}"), view);
            }
        }
        self.dirty = true;
    }

    /// One key press while the `/share` loader is open: the cancel binding aborts
    /// the upload, every other key is the loader's.
    pub(crate) fn handle_share_loader_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        if let Some(id) = key_event_to_id(&key) {
            let kb = view.editor.keybindings();
            if kb.matches(&id, "tui.select.cancel") {
                if let Some(run) = self.share.take() {
                    // Aborting the task drops the child and kills `gh`
                    // (kill-on-drop); the temp file goes with the run.
                    run.task.abort();
                    let _ = std::fs::remove_dir_all(&run.tmp_dir);
                }
                view.overlay = None;
                self.note("Share cancelled", view);
            }
        }
        self.dirty = true;
        Ok(())
    }
}

/// What a `/traces` subcommand reads off the UI loop.
enum TraceRead {
    Status,
    Enable,
    Preview,
    UploadCurrent,
    UploadAll,
}

/// The off-loop half of a `/traces` read: the engine calls and the connection state's session
/// file (or dir) run here; the fold applies the outcome on the loop.
async fn read_traces(
    read: TraceRead,
    traces: crate::traces::TracesCommandsHandle,
    client: DaemonClient,
    state_request: DaemonCommand,
) -> CommandFold {
    match read {
        TraceRead::Status => {
            let state = super::ui_request(&client, state_request).await;
            // The reads are the reload's post-state.
            let enabled = traces.0.enabled().await;
            let credential = traces.0.credential().await;
            let rows = crate::traces::status_block(
                enabled,
                credential.as_deref(),
                state_field(&state, "sessionFile").as_deref(),
                &crate::traces::traces_base_url(),
            );
            Box::new(move |ui: &mut SessionUi, view: &mut AgentView| {
                ui.apply_connection_state(state, view);
                // In the read-only info panel (the operator's 2026-09-26 directive), never as
                // transcript rows.
                ui.open_info_panel(view, None, InfoContent::Rows(rows));
                ui.track_menu_opened("traces", "command");
            })
        }
        TraceRead::Enable => {
            // A missing credential runs the login flow first; a cancelled or failed login stops
            // there.
            if traces.0.credential().await.is_none() {
                return Box::new(|ui: &mut SessionUi, view: &mut AgentView| {
                    ui.pending_traces_login = Some(TracesLoginIntent::Enable);
                    ui.run_traces_login(view);
                });
            }
            enable_traces(&traces, &client, state_request).await
        }
        TraceRead::Preview => {
            let state = super::ui_request(&client, state_request).await;
            let outcome = traces
                .0
                .preview(state_field(&state, "sessionFile").as_deref())
                .await;
            Box::new(move |ui: &mut SessionUi, view: &mut AgentView| {
                ui.apply_connection_state(state, view);
                ui.apply_trace_preview(outcome, view);
            })
        }
        TraceRead::UploadCurrent => {
            if traces.0.credential().await.is_none() {
                return Box::new(missing_trace_credential);
            }
            let state = super::ui_request(&client, state_request).await;
            let report = traces
                .0
                .upload_current(state_field(&state, "sessionFile").as_deref())
                .await;
            Box::new(move |ui: &mut SessionUi, view: &mut AgentView| {
                ui.apply_connection_state(state, view);
                if report.status == crate::traces::TraceUploadStatus::Failed {
                    ui.error_row(&report.text, view);
                } else {
                    ui.note(&report.text, view);
                }
            })
        }
        TraceRead::UploadAll => {
            if traces.0.credential().await.is_none() {
                return Box::new(missing_trace_credential);
            }
            let state = super::ui_request(&client, state_request).await;
            let session_dir = state_field(&state, "sessionDir");
            Box::new(move |ui: &mut SessionUi, view: &mut AgentView| {
                ui.apply_connection_state(state, view);
                ui.start_trace_upload_all(traces, session_dir, view);
            })
        }
    }
}

/// The enable: the setting write, then the current trace's upload, reported on the status row.
async fn enable_traces(
    traces: &crate::traces::TracesCommandsHandle,
    client: &DaemonClient,
    state_request: DaemonCommand,
) -> CommandFold {
    let state = super::ui_request(client, state_request).await;
    let enabled = match traces.0.set_enabled(true).await {
        Ok(()) => {
            let report = traces
                .0
                .upload_current(state_field(&state, "sessionFile").as_deref())
                .await;
            Ok(format!(
                "Trace sharing enabled. {}",
                report.enable_message()
            ))
        }
        Err(error) => Err(format!("Trace sharing enabled write failed: {error:#}")),
    };
    Box::new(move |ui: &mut SessionUi, view: &mut AgentView| {
        ui.apply_connection_state(state, view);
        match enabled {
            Ok(message) => ui.note(&message, view),
            Err(message) => ui.error_row(&message, view),
        }
    })
}

fn missing_trace_credential(ui: &mut SessionUi, view: &mut AgentView) {
    ui.error_row(
        "Trace sharing needs a Prime API key. Run /traces login.",
        view,
    );
}

/// One string field of a connection-state read; `None` when the read failed (its fold notes
/// why).
fn state_field(state: &Result<Value>, name: &str) -> Option<String> {
    state.as_ref().ok()?.get(name)?.as_str().map(str::to_string)
}

/// The `/share` steps before the upload: the GitHub CLI gate, the temp export `gh` uploads, and
/// the spawned `gh gist create`; `Err` carries the error row.
async fn export_for_share(
    client: &DaemonClient,
    active_session_id: String,
) -> std::result::Result<(tokio::process::Child, std::path::PathBuf), String> {
    match export_share::probe_gh_auth().await {
        GhAuthStatus::NotLoggedIn => {
            return Err("GitHub CLI is not logged in. Run 'gh auth login' first.".to_string());
        }
        GhAuthStatus::NotInstalled => {
            return Err(
                "GitHub CLI (gh) is not installed. Install it from https://cli.github.com/"
                    .to_string(),
            );
        }
        GhAuthStatus::Ok => {}
    }
    // The temp export `gh` uploads, in a dir of its own: concurrent shares must never upload or
    // delete each other's export. The file keeps its `session.html` name (the gist's file name).
    let tmp_dir = std::env::temp_dir().join(format!("prime-agent-share-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir(&tmp_dir)
        .await
        .map_err(|error| format!("Failed to export session: {error}"))?;
    let tmp_file = tmp_dir.join("session.html");
    let request = DaemonCommand::ExportHtml {
        id: None,
        active_session_id,
        output_path: Some(tmp_file.to_string_lossy().into_owned()),
        rest: Map::default(),
    };
    let spawned = match super::ui_request(client, request).await {
        Ok(_) => export_share::spawn_gist_create(&tmp_file)
            .map_err(|error| format!("Failed to create gist: {error}")),
        Err(error) => Err(format!("Failed to export session: {error:#}")),
    };
    match spawned {
        Ok(child) => Ok((child, tmp_dir)),
        Err(message) => {
            let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            Err(message)
        }
    }
}
