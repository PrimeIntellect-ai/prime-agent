use super::super::{AgentView, DaemonCommand, Map, SessionUi, StatusKind, Value};

impl SessionUi {
    // Side questions (/btw, /side)

    /// One client-local notice turn: rendered like a turn, never sent to the
    /// daemon, never seeding a follow-up.
    pub(super) fn add_side_notice(&mut self, question: &str, answer: &str, view: &mut AgentView) {
        self.side_question_counter += 1;
        let id = format!(
            "side-notice-{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_millis())
                .unwrap_or_default(),
            self.side_question_counter
        );
        let turn = crate::side_question::SideQuestionTurn {
            id,
            question: question.to_string(),
            answer: answer.to_string(),
            status: "complete".to_string(),
            error_message: None,
            local: true,
        };
        view.side_pane
            .get_or_insert_with(crate::side_question::SideQuestionPane::default)
            .upsert(turn);
        self.dirty = true;
    }

    /// Start a side question: the answered turns seed the follow-up's context.
    pub(in crate::session_ui) fn start_side_question(
        &mut self,
        question: &str,
        view: &mut AgentView,
    ) {
        if self.active_side_question_id.is_some() {
            self.note_as(
                "Wait for the current side question to finish or cancel it first.",
                StatusKind::Warning,
                view,
            );
            return;
        }
        let previous_turns: Vec<serde_json::Value> = view
            .side_pane
            .as_ref()
            .map(|pane| {
                pane.seed_turns()
                    .into_iter()
                    .map(|(question, answer)| {
                        serde_json::json!({ "question": question, "answer": answer })
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.side_question_counter += 1;
        let id = format!(
            "side-{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_millis())
                .unwrap_or_default(),
            self.side_question_counter
        );
        let turn = crate::side_question::SideQuestionTurn {
            id: id.clone(),
            question: question.to_string(),
            answer: String::new(),
            status: "running".to_string(),
            error_message: None,
            local: false,
        };
        view.side_pane
            .get_or_insert_with(crate::side_question::SideQuestionPane::default)
            .upsert(turn);
        self.active_side_question_id = Some(id.clone());
        self.dirty = true;
        let previous_turns =
            (!previous_turns.is_empty()).then_some(serde_json::Value::Array(previous_turns));
        let client = self.client.clone();
        let request = DaemonCommand::StartSideQuestion {
            id: None,
            active_session_id: self.active_session_id.clone(),
            side_question_id: id.clone(),
            question: question.to_string(),
            previous_turns,
            rest: Map::default(),
        };
        let question = question.to_string();
        self.run_off_loop("Starting the side question…", async move {
            let started = super::ui_request(&client, request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| {
                let Err(error) = started else {
                    return;
                };
                ui.active_side_question_id = None;
                if let Some(pane) = view.side_pane.as_mut() {
                    pane.upsert(crate::side_question::SideQuestionTurn {
                        id,
                        question,
                        answer: String::new(),
                        status: "error".to_string(),
                        error_message: Some(format!("{error:#}")),
                        local: false,
                    });
                }
                ui.dirty = true;
            }
        });
    }

    /// Close the pane; the active run aborts fire-and-forget (the daemon's
    /// cancelled event finds the pane already gone).
    pub(in crate::session_ui) fn clear_side_question(&mut self, abort: bool, view: &mut AgentView) {
        // A side-conversation bash run dies with its pane: in-flight `bash_*`
        // events are swallowed until its bash_end, and only a run whose bash_start
        // we saw aborts (abort_bash is session-scoped).
        if let Some(run) = self.side_bash.take() {
            let started = view
                .side_pane
                .as_ref()
                .is_some_and(|pane| pane.bash.is_some());
            self.side_bash_discarded = Some(run.run_id);
            if started {
                self.abort_user_bash();
            }
        }
        let active = self.active_side_question_id.take();
        if abort {
            if let Some(side_question_id) = active {
                let client = self.client.clone();
                let active_session_id = self.active_session_id.clone();
                tokio::spawn(async move {
                    let _ = client
                        .request_ok(DaemonCommand::AbortSideQuestion {
                            id: None,
                            active_session_id,
                            side_question_id,
                            rest: Map::default(),
                        })
                        .await;
                });
            }
        }
        view.side_pane = None;
        self.dirty = true;
    }

    pub(in crate::session_ui) fn apply_side_question_event(
        &mut self,
        event: &Value,
        view: &mut AgentView,
    ) {
        let id = event
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let status = event
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if self.active_side_question_id.as_deref() == Some(id.as_str()) && status != "running" {
            self.active_side_question_id = None;
        }
        let Some(pane) = view.side_pane.as_mut() else {
            return;
        };
        // The render update is gated on the tracked turn (the latest one the
        // daemon started; client-local notices never join it), so a late terminal
        // event for a closed run cannot ghost into a newer pane as a second turn.
        let tracked = pane
            .turns
            .iter()
            .rev()
            .find(|turn| !turn.local)
            .map(|turn| turn.id.as_str());
        if tracked != Some(id.as_str()) {
            return;
        }
        pane.upsert(crate::side_question::SideQuestionTurn {
            id,
            question: event
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            answer: event
                .get("answer")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            status,
            error_message: event
                .get("errorMessage")
                .and_then(Value::as_str)
                .map(str::to_string),
            local: false,
        });
        self.dirty = true;
    }
}
