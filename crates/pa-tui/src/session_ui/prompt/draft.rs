use super::super::{
    collect_marked_images, evict_images_to_budget, format_image_marker, image_marker_ids,
    AgentView, LoadedImage, PromptStash, SessionUi,
};

impl SessionUi {
    const MAX_PASTED_IMAGE_BYTES: usize = 64 * 1024 * 1024;

    /// Read the clipboard image and register it behind a new editor marker.
    pub(in crate::session_ui) async fn handle_clipboard_image_paste(
        &mut self,
        view: &mut AgentView,
    ) {
        let Some(attachment) = crate::clipboard_image::read_clipboard_image().await else {
            return;
        };
        let marker_id = self.next_image_marker_id;
        self.next_image_marker_id += 1;
        let mime_type = attachment.mime_type.clone();
        self.remember_pasted_image(marker_id, attachment, view);
        view.editor
            .insert_text_at_cursor(&format_image_marker(marker_id));
        if let Some(telemetry) = self.telemetry.clone() {
            tokio::spawn(async move {
                telemetry.image_pasted(&mime_type).await;
            });
        }
        if !self.model_supports_images(view) {
            // The attachment is never silently omitted: the routed note or the refusal
            // names the fix; host-blocked images surface the block.
            let settings = self.client_settings.as_ref();
            let blocked = settings.is_some_and(|settings| settings.block_images());
            let routed = settings.is_some_and(|settings| settings.image_model().is_some());
            if blocked {
                self.note("Images are blocked (settings: block images).", view);
            } else if routed {
                self.note(
                    "Current model does not support images; the attachment routes to the configured image model.",
                    view,
                );
            } else {
                self.note(
                    "Current model does not support images. Set settings.imageModel to route image turns.",
                    view,
                );
            }
        }
        self.dirty = true;
    }

    /// Record a pasted image, evicting the oldest entries once the retained bytes exceed
    /// [`Self::MAX_PASTED_IMAGE_BYTES`]; reachable markers are never evicted.
    fn remember_pasted_image(&mut self, id: u64, image: LoadedImage, view: &AgentView) {
        self.pasted_images.insert(id, image);
        let mut keep = Self::live_image_marker_ids(&view.editor);
        keep.insert(id);
        let mut images = std::mem::take(&mut self.pasted_images);
        evict_images_to_budget(
            &mut images,
            |image: &LoadedImage| image.data.len(),
            Self::MAX_PASTED_IMAGE_BYTES,
            &keep,
        );
        self.pasted_images = images;
    }

    /// Marker ids still reachable — current editor text and prompt history — never evicted (the TS
    /// version also scans the compaction/connection queues, daemon-side here).
    fn live_image_marker_ids(editor: &crate::editor::Editor) -> std::collections::BTreeSet<u64> {
        let mut ids = std::collections::BTreeSet::new();
        ids.extend(image_marker_ids(&editor.get_text()));
        ids.extend(
            editor
                .get_history()
                .iter()
                .flat_map(|text| image_marker_ids(text)),
        );
        ids
    }

    // Prompt stash: one client-owned store; the draft follows the session across switches.

    /// The chat's stash state follows the connected session's stable id; the new binding's stashed
    /// images re-enter the paste registry with their marker ids reserved.
    pub(in crate::session_ui) fn bind_prompt_stash_session(&mut self, session_id: &str) {
        if self.stash_session_id == session_id {
            return;
        }
        let mut store = self
            .prompt_stash
            .lock()
            .expect("prompt stash store poisoned");
        if !self.stash_session_id.is_empty() {
            store.release(&self.stash_session_id);
        }
        let state = store.for_session(session_id);
        for stash in state.stash.iter().chain(state.queued_stashes.iter()) {
            for (id, image) in &stash.images {
                self.pasted_images.insert(*id, image.clone());
                self.next_image_marker_id = self.next_image_marker_id.max(id + 1);
            }
            for id in image_marker_ids(&stash.text) {
                self.next_image_marker_id = self.next_image_marker_id.max(id + 1);
            }
        }
        self.stash_session_id = session_id.to_string();
    }

    pub(crate) fn release_prompt_stash_session(&mut self) {
        if self.stash_session_id.is_empty() {
            return;
        }
        let mut store = self
            .prompt_stash
            .lock()
            .expect("prompt stash store poisoned");
        store.release(&self.stash_session_id);
    }

    /// The editor draft plus the pasted images its markers still reference;
    /// `None` for a whitespace-only draft. The auto capture paths stash a
    /// restore-on-open head; the manual `app.prompt.stash` capture does not.
    pub(in crate::session_ui) fn snapshot_prompt_stash(
        &self,
        view: &AgentView,
        restore_on_open: bool,
    ) -> Option<PromptStash> {
        let text = view.editor.get_text();
        if text.trim().is_empty() {
            return None;
        }
        let images: Vec<(u64, LoadedImage)> = collect_marked_images(&self.pasted_images, &text)
            .into_iter()
            .map(|(id, image)| (id, image.clone()))
            .collect();
        // A collapsed paste's content lives in the editor's registry, not the text, so the registry
        // must travel with the draft or the restored marker stays literal.
        let snapshot = view.editor.get_paste_snapshot();
        let paste_snapshot = (!snapshot.pastes.is_empty()).then_some(snapshot);
        Some(PromptStash {
            text,
            paste_snapshot,
            images,
            restore_on_open,
        })
    }

    /// On the way to the agents view, the live draft becomes the session's restore-on-open head;
    /// the editor dies with this view, so the draft lives on only in the store.
    pub(crate) fn stash_draft_for_agents_view(&mut self, view: &AgentView) {
        let Some(draft) = self.snapshot_prompt_stash(view, true) else {
            return;
        };
        if let Some(telemetry) = self.telemetry.clone() {
            let had_images = !draft.images.is_empty();
            tokio::spawn(async move {
                telemetry.prompt_stash("agents_view", had_images).await;
            });
        }
        let mut store = self
            .prompt_stash
            .lock()
            .expect("prompt stash store poisoned");
        store
            .for_session(&self.stash_session_id)
            .stash_draft_head(draft);
    }

    /// The in-place `/switch` capture: the draft is stashed as the left
    /// session's restore head; it returns on a switch back.
    pub(in crate::session_ui) fn stash_draft_for_switch(&mut self, view: &mut AgentView) {
        let Some(draft) = self.snapshot_prompt_stash(view, true) else {
            return;
        };
        if let Some(telemetry) = self.telemetry.clone() {
            let had_images = !draft.images.is_empty();
            tokio::spawn(async move {
                telemetry.prompt_stash("session_switch", had_images).await;
            });
        }
        let mut store = self
            .prompt_stash
            .lock()
            .expect("prompt stash store poisoned");
        store
            .for_session(&self.stash_session_id)
            .stash_draft_head(draft);
        view.editor.set_text("");
        self.dirty = true;
    }

    /// The opening restore of the session's auto-stashed draft. The notice lands in its own status
    /// block: init may have posted a notice that a back-to-back status rewrite would replace.
    pub(crate) fn restore_prompt_stash_on_open(&mut self, view: &mut AgentView) {
        self.last_status_index = None;
        self.restore_prompt_stash_if_editor_empty(view, true);
    }

    /// TS `restorePromptStashIfEditorEmpty`: the head draft returns to the
    /// editor only when the editor is empty; the next queued draft (if
    /// any) becomes the head. Returns whether a draft landed.
    /// `auto_head_only` mirrors the two TS call shapes: the opening
    /// restore (and this port's `/switch` landing, TS
    /// `restorePromptStashOnOpen`'s gate) restores only an auto
    /// restore-on-open head, while the manual `app.prompt.stash` key
    /// restores whatever draft the session holds — a manual stash never
    /// lands on an open or a switch, only on its own key or after the
    /// next admitted send (TS `promptStashToRestore`).
    pub(in crate::session_ui) fn restore_prompt_stash_if_editor_empty(
        &mut self,
        view: &mut AgentView,
        auto_head_only: bool,
    ) -> bool {
        if !view.editor.get_text().trim().is_empty() {
            return false;
        }
        let stash = {
            let mut store = self
                .prompt_stash
                .lock()
                .expect("prompt stash store poisoned");
            let state = store.for_session(&self.stash_session_id);
            if auto_head_only {
                state.take_head_restore_on_open()
            } else {
                state.take_head()
            }
        };
        let Some(stash) = stash else {
            return false;
        };
        for (id, image) in &stash.images {
            self.pasted_images.insert(*id, image.clone());
        }
        for id in image_marker_ids(&stash.text) {
            self.next_image_marker_id = self.next_image_marker_id.max(id + 1);
        }
        view.editor.set_text(&stash.text);
        // The collapsed pastes re-enter the editor's registry so the restored
        // markers stay atomic and expand on submit.
        if let Some(snapshot) = &stash.paste_snapshot {
            view.editor.restore_paste_snapshot(snapshot.clone());
        }
        if let Some(telemetry) = self.telemetry.clone() {
            let had_images = !stash.images.is_empty();
            tokio::spawn(async move {
                telemetry.prompt_stash("restored", had_images).await;
            });
        }
        self.note("Restored stashed prompt", view);
        true
    }

    /// Whether the session's stash already holds a draft (the manual key never clobbers one).
    pub(in crate::session_ui) fn prompt_stash_holds_draft(&self) -> bool {
        self.prompt_stash
            .lock()
            .expect("prompt stash store poisoned")
            .for_session(&self.stash_session_id)
            .stash
            .is_some()
    }

    /// The `app.prompt.stash` action (default ctrl+s): with a draft the key stashes it and clears
    /// the editor; with an empty editor it restores the stashed draft. A session that already holds
    /// a draft keeps it — the manual key never clobbers one.
    pub(in crate::session_ui) fn handle_prompt_stash(&mut self, view: &mut AgentView) {
        if view.editor.get_text().trim().is_empty() {
            if !self.restore_prompt_stash_if_editor_empty(view, false) {
                self.note("No prompt to stash", view);
            }
            return;
        }
        if self.prompt_stash_holds_draft() {
            self.note("Prompt stash already has a draft", view);
            return;
        }
        let Some(draft) = self.snapshot_prompt_stash(view, false) else {
            return;
        };
        {
            let mut store = self
                .prompt_stash
                .lock()
                .expect("prompt stash store poisoned");
            store
                .for_session(&self.stash_session_id)
                .stash_draft_head(draft);
        }
        view.editor.set_text("");
        self.dirty = true;
        self.note("Stashed prompt", view);
    }

    /// Whether the current model takes image input; unknown models are assumed
    /// capable (the daemon re-checks). The catalog lookup is provider-aware: a
    /// same-id entry under another provider is a different model.
    pub(in crate::session_ui) fn model_supports_images(&self, view: &AgentView) -> bool {
        let Some(model) = self.current_model_entry(view) else {
            return true;
        };
        model.input.contains(&pa_types::ai::ModelInput::Image)
    }
}
