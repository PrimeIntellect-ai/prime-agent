use super::layout::EntryLayout;
use super::AgentView;
use std::sync::{Mutex, OnceLock};

pub(super) type LayoutShape = (usize, super::layout::LayoutOptions);

pub(super) type HeldSlots = [Option<EntryLayout>; 3];

pub(super) struct LayoutHandoff {
    pub(super) session_id: String,
    pub(super) generation: String,
    pub(super) sequence: u64,
    pub(super) entry_count: usize,
    pub(super) shape: LayoutShape,
    pub(super) packs: Vec<(usize, HeldSlots)>,
}

static HANDOFF: OnceLock<Mutex<Option<LayoutHandoff>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<LayoutHandoff>> {
    HANDOFF.get_or_init(|| Mutex::new(None))
}

fn store(handoff: LayoutHandoff) {
    *slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handoff);
}

fn take_if_match(
    session_id: &str,
    generation: &str,
    sequence: u64,
    entry_count: usize,
) -> Option<LayoutHandoff> {
    let mut guard = slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let matches = guard.as_ref().is_some_and(|held| {
        held.session_id == session_id
            && held.generation == generation
            && held.sequence == sequence
            && held.entry_count == entry_count
    });
    if matches {
        guard.take()
    } else {
        *guard = None;
        None
    }
}

#[cfg(test)]
pub(super) fn reset() {
    *slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

impl AgentView {
    pub fn stash_layout_handoff(&self, session_id: &str, generation: &str, sequence: u64) {
        if self.layout_width == 0 {
            return;
        }
        let mut packs: std::collections::BTreeMap<usize, HeldSlots> =
            std::collections::BTreeMap::new();
        for section in &self.click.window_sections {
            if self.toggled_cards.contains(&section.entry)
                || self.toggled_diffs.contains(&section.entry)
            {
                continue;
            }
            if let Some(slots) = self.entry_layout.get(section.entry) {
                if slots.iter().any(Option::is_some) {
                    packs.insert(section.entry, slots.clone());
                }
            }
        }
        if packs.is_empty() {
            return;
        }
        let Some(options) = self.layout_options.clone() else {
            return;
        };
        let shape = (self.layout_width, options);
        store(LayoutHandoff {
            session_id: session_id.to_string(),
            generation: generation.to_string(),
            sequence,
            entry_count: self.chat.len(),
            shape,
            packs: packs.into_iter().collect(),
        });
    }

    pub fn adopt_layout_handoff(&mut self, session_id: &str, generation: &str, sequence: u64) {
        if let Some(handoff) = take_if_match(session_id, generation, sequence, self.chat.len()) {
            self.pending_handoff = Some(handoff);
        }
    }
}

#[cfg(test)]
#[path = "handoff_tests.rs"]
mod tests;
