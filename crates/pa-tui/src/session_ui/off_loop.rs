//! Slash-command daemon work that runs off the UI loop: a command spawns its round trips on a
//! task over a client clone, and the loop folds the landed result on its next select pass — the
//! frame keeps painting, daemon events keep folding, and the cancel keys stay live while the
//! daemon answers.

use std::future::Future;

use super::{AgentView, DaemonCommand, KeyEvent, SessionUi};
use crate::keys::key_event_to_id;

/// The loop-side half of an off-loop command, applied once its daemon work landed.
pub(crate) type CommandFold = Box<dyn FnOnce(&mut SessionUi, &mut AgentView) + Send>;

/// A landed off-loop command, tagged with the durable session it ran against.
pub(crate) struct CommandOutcome {
    session_id: String,
    fold: CommandFold,
}

/// The off-loop command in flight. At most one runs at a time: while it runs the loop holds the
/// input queue (typed-ahead replays in order once it folds), so a session switch never races
/// another command or a prompt aimed at the session it replaces.
pub(super) struct CommandRun {
    /// The tray's progress text while the command runs.
    status: String,
    /// The request the cancel keys send while the command runs (the branch summary's abort).
    abort: Option<DaemonCommand>,
}

impl SessionUi {
    /// Run `work` off the UI loop; the fold it resolves to applies on the loop. `status` is the
    /// tray's progress text meanwhile.
    pub(super) fn run_off_loop<W, F>(&mut self, status: impl Into<String>, work: W)
    where
        W: Future<Output = F> + Send + 'static,
        F: FnOnce(&mut SessionUi, &mut AgentView) + Send + 'static,
    {
        self.spawn_command(status.into(), None, work);
    }

    /// [`Self::run_off_loop`] for work the cancel keys (Esc, Ctrl+C) can stop: each press sends
    /// `abort`, and the work's own reply reports the cancellation.
    pub(super) fn run_off_loop_abortable<W, F>(
        &mut self,
        status: impl Into<String>,
        abort: DaemonCommand,
        work: W,
    ) where
        W: Future<Output = F> + Send + 'static,
        F: FnOnce(&mut SessionUi, &mut AgentView) + Send + 'static,
    {
        self.spawn_command(status.into(), Some(abort), work);
    }

    fn spawn_command<W, F>(&mut self, status: String, abort: Option<DaemonCommand>, work: W)
    where
        W: Future<Output = F> + Send + 'static,
        F: FnOnce(&mut SessionUi, &mut AgentView) + Send + 'static,
    {
        self.command_run = Some(CommandRun { status, abort });
        self.dirty = true;
        let outcomes = self.command_outcomes.clone();
        let session_id = self.session_id.clone();
        tokio::spawn(async move {
            let fold = work.await;
            let _ = outcomes.send(CommandOutcome {
                session_id,
                fold: Box::new(fold),
            });
        });
    }

    /// Whether an off-loop command is in flight (the loop holds its input queue meanwhile).
    pub(crate) fn command_in_flight(&self) -> bool {
        self.command_run.is_some()
    }

    /// The in-flight command's tray progress text.
    pub(super) fn command_status(&self) -> Option<&str> {
        self.command_run.as_ref().map(|run| run.status.as_str())
    }

    /// Fold a landed off-loop command. A fold may start the next off-loop step (a navigation's
    /// transcript rebuild), which keeps the input queue held until the chain ends. A command
    /// that ran against a session the view no longer shows has nothing left to fold into.
    pub(crate) fn apply_command_outcome(&mut self, outcome: CommandOutcome, view: &mut AgentView) {
        self.command_run = None;
        self.dirty = true;
        if outcome.session_id == self.session_id {
            (outcome.fold)(self, view);
        }
    }

    /// Whether `key` cancels the in-flight command: a cancel key (Esc, Ctrl+C) while the command
    /// carries an abort.
    pub(crate) fn cancels_command(&self, key: &KeyEvent, view: &AgentView) -> bool {
        if self
            .command_run
            .as_ref()
            .is_none_or(|run| run.abort.is_none())
        {
            return false;
        }
        let Some(id) = key_event_to_id(key) else {
            return false;
        };
        let keybindings = view.editor.keybindings();
        ["app.input.clear", "app.interrupt", "app.clear"]
            .into_iter()
            .any(|action| keybindings.matches(&id, action))
    }

    /// Send the in-flight command's abort; its own reply reports the cancellation.
    pub(crate) fn cancel_command(&self) {
        let Some(abort) = self.command_run.as_ref().and_then(|run| run.abort.clone()) else {
            return;
        };
        let client = self.client.clone();
        let notes = self.notes.clone();
        tokio::spawn(async move {
            if let Err(error) = client.request_ok(abort).await {
                let _ = notes.send(format!("the cancel request failed: {error:#}"));
            }
        });
    }
}
