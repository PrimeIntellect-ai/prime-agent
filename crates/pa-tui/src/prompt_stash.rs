use std::collections::HashMap;

use crate::editor::EditorPasteSnapshot;
use crate::image_load::LoadedImage;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromptStash {
    pub text: String,
    pub paste_snapshot: Option<EditorPasteSnapshot>,
    pub images: Vec<(u64, LoadedImage)>,
    pub restore_on_open: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PromptStashState {
    pub stash: Option<PromptStash>,
    pub queued_stashes: Vec<PromptStash>,
}

impl PromptStashState {
    pub(crate) fn is_empty(&self) -> bool {
        self.stash.is_none() && self.queued_stashes.is_empty()
    }

    pub fn stash_draft_head(&mut self, draft: PromptStash) {
        let mut ordered = Vec::with_capacity(self.queued_stashes.len() + 1);
        if let Some(existing) = self.stash.take() {
            ordered.push(existing);
        }
        ordered.append(&mut self.queued_stashes);
        self.stash = Some(draft);
        self.queued_stashes = ordered;
    }

    pub fn take_head(&mut self) -> Option<PromptStash> {
        let head = self.stash.take();
        self.stash = if self.queued_stashes.is_empty() {
            None
        } else {
            Some(self.queued_stashes.remove(0))
        };
        head
    }

    pub fn take_head_restore_on_open(&mut self) -> Option<PromptStash> {
        if !self
            .stash
            .as_ref()
            .is_some_and(|stash| stash.restore_on_open)
        {
            return None;
        }
        self.take_head()
    }
}

#[derive(Debug, Default)]
pub struct PromptStashStore {
    states: HashMap<String, PromptStashState>,
}

impl PromptStashStore {
    pub(crate) fn for_session(&mut self, session_id: &str) -> &mut PromptStashState {
        self.states.entry(session_id.to_string()).or_default()
    }

    pub(crate) fn release(&mut self, session_id: &str) {
        if self
            .states
            .get(session_id)
            .is_some_and(PromptStashState::is_empty)
        {
            self.states.remove(session_id);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.states.len()
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(tag: &str) -> LoadedImage {
        LoadedImage {
            data: tag.to_string(),
            mime_type: "image/png".to_string(),
        }
    }

    fn draft(text: &str, restore_on_open: bool) -> PromptStash {
        PromptStash {
            text: text.to_string(),
            paste_snapshot: None,
            images: Vec::new(),
            restore_on_open,
        }
    }

    #[test]
    fn for_session_creates_once_and_release_drops_only_empty() {
        let mut store = PromptStashStore::default();
        {
            let state = store.for_session("a");
            assert!(state.is_empty());
        }
        store.release("a");
        assert!(store.is_empty(), "an empty state releases");

        store.for_session("a").stash = Some(draft("typed draft", true));
        store.release("a");
        assert_eq!(store.len(), 1, "a session holding a draft keeps it");

        {
            let state = store.for_session("b");
            state.queued_stashes.push(draft("queued", false));
        }
        store.release("b");
        assert_eq!(
            store.len(),
            2,
            "a session holding only queued drafts keeps them"
        );
    }

    #[test]
    fn stash_draft_head_queues_the_existing_stash_behind_it() {
        let mut store = PromptStashStore::default();
        let state = store.for_session("a");
        state.stash = Some(draft("manual draft", false));
        state.queued_stashes.push(draft("older queued", false));
        state.stash_draft_head(draft("typed draft", true));

        assert_eq!(
            state.stash.as_ref().map(|stash| stash.text.as_str()),
            Some("typed draft")
        );
        assert!(state.stash.as_ref().unwrap().restore_on_open);
        assert_eq!(
            state
                .queued_stashes
                .iter()
                .map(|stash| stash.text.as_str())
                .collect::<Vec<_>>(),
            vec!["manual draft", "older queued"]
        );
    }

    #[test]
    fn take_head_restores_a_manual_stash_and_promotes_the_queue() {
        let mut store = PromptStashStore::default();
        let state = store.for_session("a");
        state.stash = Some(draft("manual draft", false));
        state.queued_stashes.push(draft("queued auto", true));

        assert!(
            state.take_head_restore_on_open().is_none(),
            "the manual head never lands on an open"
        );
        let restored = state.take_head().expect("the key takes any head");
        assert_eq!(restored.text, "manual draft");
        assert!(!restored.restore_on_open);
        assert_eq!(
            state.stash.as_ref().map(|stash| stash.text.as_str()),
            Some("queued auto")
        );
    }

    #[test]
    fn an_auto_head_queues_a_manual_stash_behind_it() {
        let mut store = PromptStashStore::default();
        let state = store.for_session("a");
        state.stash = Some(draft("manual draft", false));
        state.stash_draft_head(draft("agents-view draft", true));

        let auto = state.take_head_restore_on_open().expect("the auto head");
        assert_eq!(auto.text, "agents-view draft");
        let manual = state.take_head().expect("the manual draft follows");
        assert_eq!(manual.text, "manual draft");
        assert!(state.is_empty());
    }

    #[test]
    fn restore_pops_the_head_and_promotes_the_queue() {
        let mut store = PromptStashStore::default();
        let state = store.for_session("a");
        state.stash = Some(draft("second visit draft", true));
        state.queued_stashes.push(draft("first visit draft", true));
        state.queued_stashes.push(draft("oldest", true));

        let restored = state.take_head_restore_on_open().expect("head restores");
        assert_eq!(restored.text, "second visit draft");
        assert_eq!(
            state.stash.as_ref().map(|stash| stash.text.as_str()),
            Some("first visit draft")
        );
        assert_eq!(state.queued_stashes.len(), 1);

        let manual = state.take_head_restore_on_open();
        assert!(manual.is_some(), "the promoted head is also an auto-stash");
        state.stash = Some(draft("manual draft", false));
        assert!(state.take_head_restore_on_open().is_none());
        assert!(state.stash.is_some(), "the manual stash stays");
    }

    #[test]
    fn stashed_images_round_trip_through_the_state() {
        let mut store = PromptStashStore::default();
        let state = store.for_session("a");
        let stash = PromptStash {
            text: "look at [image #7]".to_string(),
            paste_snapshot: None,
            images: vec![(7, image("bytes"))],
            restore_on_open: true,
        };
        state.stash = Some(stash.clone());

        let restored = state.take_head_restore_on_open().expect("head restores");
        assert_eq!(restored, stash, "the whole draft round-trips");
        assert!(state.is_empty(), "the popped draft leaves nothing behind");
    }

    #[test]
    fn stashed_paste_snapshot_round_trips_with_the_text() {
        let mut store = PromptStashStore::default();
        let state = store.for_session("a");
        let content = (0..20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        state.stash = Some(PromptStash {
            text: "[paste #1 +20 lines]".to_string(),
            paste_snapshot: Some(EditorPasteSnapshot {
                pastes: vec![(1, content.clone())],
                paste_counter: 1,
            }),
            images: Vec::new(),
            restore_on_open: true,
        });

        let restored = state.take_head_restore_on_open().expect("head restores");
        let snapshot = restored.paste_snapshot.expect("the registry travels");
        assert_eq!(snapshot.pastes, vec![(1, content)]);
        assert_eq!(snapshot.paste_counter, 1);
    }
}
