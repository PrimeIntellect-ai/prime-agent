use super::super::expansion::tests::finished_tool_card;
use super::super::layout::{EntryLayout, ENTRY_RENDERS};
use super::super::AgentView;
use super::*;
use crate::chat::{ChatEntry, StatusKind};
use crate::theme::{ColorMode, Theme};

static HANDOFF_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn view() -> AgentView {
    AgentView::new(Theme::builtin("prime", ColorMode::TrueColor))
}

fn fill(view: &mut AgentView) {
    for text in [
        "one",
        "two",
        "three",
        "a settled tail entry that wraps across a couple of rows to fill the visible window the way the resumed transcripts do",
    ] {
        view.push_entry(ChatEntry::Status {
            text: text.to_string(),
            kind: StatusKind::Info,
        });
    }
}

fn stash(left: &mut AgentView, sequence: u64) -> (String, String, u64) {
    left.visible_transcript_window(80, 6);
    let session_id = "sess".to_string();
    let generation = "gen-1".to_string();
    left.stash_layout_handoff(&session_id, &generation, sequence);
    (session_id, generation, sequence)
}

#[test]
fn a_changed_link_base_rejects_the_held_layout() {
    let first_path = std::env::temp_dir().join("markdown-first");
    let second_path = std::env::temp_dir().join("markdown-second");
    let first_url = url::Url::from_directory_path(&first_path)
        .unwrap()
        .join("url")
        .unwrap()
        .to_string();
    let second_url = url::Url::from_directory_path(&second_path)
        .unwrap()
        .join("url")
        .unwrap()
        .to_string();
    let _guard = HANDOFF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    let entry = || ChatEntry::User {
        text: "[link](url)".to_string(),
    };
    let mut left = view();
    left.chrome.cwd = first_path.to_string_lossy().into_owned();
    left.push_entry(entry());
    let (session_id, generation, sequence) = stash(&mut left, 7);
    let mut reentry = view();
    reentry.chrome.cwd = second_path.to_string_lossy().into_owned();
    reentry.push_entry(entry());
    reentry.adopt_layout_handoff(&session_id, &generation, sequence);
    assert!(
        reentry.pending_handoff.is_some(),
        "attach key matches before render-shape validation"
    );
    ENTRY_RENDERS.with(|count| count.set(0));
    let rows = reentry.visible_transcript_window(80, 6).0;
    assert_eq!(reentry.handoff_seeds, 0);
    assert!(ENTRY_RENDERS.with(std::cell::Cell::get) > 0);
    let links = crate::hyperlinks::frame_link_ranges(&rows);
    assert!(links.iter().any(|link| link.url == second_url));
    assert!(links.iter().all(|link| link.url != first_url));
    reset();
}

#[test]
fn the_reentry_window_serves_the_held_packs_byte_identically() {
    let _guard = HANDOFF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    let mut left = view();
    fill(&mut left);
    let left_rows = left.visible_transcript_window(80, 6).0;
    assert!(
        !left_rows.is_empty(),
        "the fixture window renders content rows"
    );
    let (session_id, generation, sequence) = stash(&mut left, 7);

    let mut reentry = view();
    fill(&mut reentry);
    reentry.adopt_layout_handoff(&session_id, &generation, sequence);
    ENTRY_RENDERS.with(|count| count.set(0));
    let reentry_rows = reentry.visible_transcript_window(80, 6).0;
    assert_eq!(
        ENTRY_RENDERS.with(std::cell::Cell::get),
        0,
        "the held packs served the re-entry's window: no render_entry call"
    );
    assert_eq!(
        reentry_rows, left_rows,
        "the served rows are byte-identical"
    );
    assert_eq!(
        reentry.handoff_seeds, 1,
        "the served-path observable counts the window the packs served"
    );

    assert_eq!(reentry.render_frame(80, 24), left.render_frame(80, 24));
}

#[test]
fn a_changed_transcript_misses_and_re_renders() {
    let _guard = HANDOFF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    let mut left = view();
    fill(&mut left);
    let _ = left.visible_transcript_window(80, 6);
    let (session_id, generation, sequence) = stash(&mut left, 7);

    let mut reentry = view();
    fill(&mut reentry);
    reentry.push_entry(ChatEntry::Status {
        text: "a new message that landed while the view was away".to_string(),
        kind: StatusKind::Info,
    });
    reentry.adopt_layout_handoff(&session_id, &generation, sequence);
    assert!(reentry.pending_handoff.is_none());

    let mut reentry_same_count = view();
    fill(&mut reentry_same_count);
    reentry_same_count.adopt_layout_handoff(&session_id, &generation, sequence + 1);
    assert!(reentry_same_count.pending_handoff.is_none());
    let mut regen = view();
    fill(&mut regen);
    stash(&mut regen, sequence);
    regen.adopt_layout_handoff(&session_id, "gen-2", sequence);
    assert!(regen.pending_handoff.is_none());
    let mut others = view();
    fill(&mut others);
    stash(&mut others, sequence);
    others.adopt_layout_handoff("other", &generation, sequence);
    assert!(others.pending_handoff.is_none());

    ENTRY_RENDERS.with(|count| count.set(0));
    let _ = reentry_same_count.visible_transcript_window(80, 6);
    assert!(
        ENTRY_RENDERS.with(std::cell::Cell::get) > 0,
        "a missed handoff re-renders exactly as before the cut"
    );
}

#[test]
fn a_shape_mismatch_drops_the_held_packs() {
    let _guard = HANDOFF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    let mut left = view();
    fill(&mut left);
    let (session_id, generation, sequence) = stash(&mut left, 7);

    let mut reentry = view();
    fill(&mut reentry);
    reentry.adopt_layout_handoff(&session_id, &generation, sequence);
    assert!(reentry.pending_handoff.is_some());
    ENTRY_RENDERS.with(|count| count.set(0));
    let _ = reentry.visible_transcript_window(100, 6);
    assert!(
        ENTRY_RENDERS.with(std::cell::Cell::get) > 0,
        "a width-mismatched handoff never serves: the window re-rendered"
    );
    assert_eq!(
        reentry.handoff_seeds, 0,
        "a shape-mismatched handoff drops its packs WITHOUT burning a seed: the observable counts only served windows"
    );
}

#[test]
fn a_post_adopt_mutation_retires_the_held_packs() {
    let _guard = HANDOFF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    let mut left = view();
    fill(&mut left);
    let (session_id, generation, sequence) = stash(&mut left, 7);

    let mut reentry = view();
    fill(&mut reentry);
    reentry.adopt_layout_handoff(&session_id, &generation, sequence);
    assert!(reentry.pending_handoff.is_some());
    reentry.push_entry(ChatEntry::Status {
        text: "a late notice after the adopt".to_string(),
        kind: StatusKind::Info,
    });
    assert!(reentry.pending_handoff.is_none());
    ENTRY_RENDERS.with(|count| count.set(0));
    let _ = reentry.visible_transcript_window(80, 6);
    assert!(
        ENTRY_RENDERS.with(std::cell::Cell::get) > 0,
        "the transcript changed after the adopt: the window re-rendered"
    );
}

#[test]
fn a_stale_spacing_self_guards_to_a_re_render() {
    let _guard = HANDOFF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    let mut left = view();
    fill(&mut left);
    let (session_id, generation, sequence) = stash(&mut left, 7);
    {
        let mut guard = slot().lock().expect("the handoff slot");
        let handoff = guard.as_mut().expect("the stashed handoff");
        let (_, slots) = handoff
            .packs
            .iter_mut()
            .find(|(_, slots)| slots.iter().any(Option::is_some))
            .expect("the handoff holds a pack");
        let held = slots
            .iter_mut()
            .find_map(std::mem::take)
            .expect("the held pack");
        *slots.first_mut().expect("the detail slot") = Some(EntryLayout {
            spacing: !held.spacing,
            rows: held.rows,
        });
    }

    let mut reentry = view();
    fill(&mut reentry);
    reentry.adopt_layout_handoff(&session_id, &generation, sequence);
    assert!(reentry.pending_handoff.is_some());
    ENTRY_RENDERS.with(|count| count.set(0));
    let _ = reentry.visible_transcript_window(80, 6);
    assert!(
        ENTRY_RENDERS.with(std::cell::Cell::get) > 0,
        "a spacing-mismatched pack is discarded at read, never served"
    );
}

#[test]
fn the_slot_is_one_shot_and_a_second_store_wins() {
    let _guard = HANDOFF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    let mut left = view();
    fill(&mut left);
    let (session_id, generation, sequence) = stash(&mut left, 7);
    let mut reentry = view();
    fill(&mut reentry);
    reentry.adopt_layout_handoff(&session_id, &generation, sequence);
    let mut second = view();
    fill(&mut second);
    second.adopt_layout_handoff(&session_id, &generation, sequence);
    assert!(second.pending_handoff.is_none());

    let mut other = view();
    fill(&mut other);
    let _ = other.visible_transcript_window(80, 6);
    other.stash_layout_handoff("other", "gen-1", 9);
    let mut third = view();
    fill(&mut third);
    third.adopt_layout_handoff(&session_id, &generation, sequence);
    assert!(
        third.pending_handoff.is_none(),
        "the overwritten session's key never serves"
    );
    let _ = other.visible_transcript_window(80, 6);
    other.stash_layout_handoff("other", "gen-1", 9);
    third.adopt_layout_handoff("other", "gen-1", 9);
    assert!(
        third.pending_handoff.is_some(),
        "a fresh store serves its own key"
    );
}

#[test]
fn a_post_turn_sojourn_reentry_matches_the_live_sequence_key() {
    let _guard = HANDOFF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    let mut left = view();
    fill(&mut left);
    let left_rows = left.visible_transcript_window(80, 6).0;
    let session_id = "sess".to_string();
    let generation = "gen-1".to_string();
    left.stash_layout_handoff(&session_id, &generation, 8);

    let mut reentry = view();
    fill(&mut reentry);
    reentry.adopt_layout_handoff(&session_id, &generation, 8);
    assert!(
        reentry.pending_handoff.is_some(),
        "the live-keyed stash matches the post-turn re-entry's attach"
    );
    ENTRY_RENDERS.with(|count| count.set(0));
    let reentry_rows = reentry.visible_transcript_window(80, 6).0;
    assert_eq!(
        ENTRY_RENDERS.with(std::cell::Cell::get),
        0,
        "the held packs served the post-turn re-entry: no render_entry call"
    );
    assert_eq!(
        reentry_rows, left_rows,
        "the served rows are byte-identical"
    );

    let mut stale_left = view();
    fill(&mut stale_left);
    let _ = stale_left.visible_transcript_window(80, 6);
    stale_left.stash_layout_handoff(&session_id, &generation, 7);
    let mut stale_reentry = view();
    fill(&mut stale_reentry);
    stale_reentry.adopt_layout_handoff(&session_id, &generation, 8);
    assert!(
        stale_reentry.pending_handoff.is_none(),
        "the stale attach-sequence key never serves the post-turn re-entry"
    );
    ENTRY_RENDERS.with(|count| count.set(0));
    let _ = stale_reentry.visible_transcript_window(80, 6);
    assert!(
        ENTRY_RENDERS.with(std::cell::Cell::get) > 0,
        "the stale-keyed handoff missed and the window re-rendered"
    );
}

#[test]
fn a_retry_episode_pop_retires_the_held_handoff() {
    let _guard = HANDOFF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    let mut left = view();
    fill(&mut left);
    let (session_id, generation, sequence) = stash(&mut left, 7);

    let mut reentry = view();
    fill(&mut reentry);
    reentry.adopt_layout_handoff(&session_id, &generation, sequence);
    assert!(reentry.pending_handoff.is_some());
    reentry.pop_chat_entry();
    assert!(
        reentry.pending_handoff.is_none(),
        "the pop retired the held handoff"
    );
    ENTRY_RENDERS.with(|count| count.set(0));
    let _ = reentry.visible_transcript_window(80, 6);
    assert!(
        ENTRY_RENDERS.with(std::cell::Cell::get) > 0,
        "the popped transcript re-renders: the pre-pop packs never served"
    );
}

#[test]
fn a_clicked_card_re_renders_at_the_level_after_the_round_trip() {
    let _guard = HANDOFF_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    let fill_card = |view: &mut AgentView| {
        view.push_entry(ChatEntry::Status {
            text: "one".to_string(),
            kind: StatusKind::Info,
        });
        view.push_entry(finished_tool_card("c0", "alpha"));
    };
    let text = |rows: &[crate::Line]| -> String {
        rows.iter()
            .flatten()
            .map(|span| span.content.as_str())
            .collect()
    };
    let mut left = view();
    fill_card(&mut left);
    left.toggle_card_expansion(1);
    assert!(text(&left.visible_transcript_window(80, 24).0).contains("alpha 1"));
    left.stash_layout_handoff("sess", "gen-1", 7);

    let mut reentry = view();
    fill_card(&mut reentry);
    reentry.adopt_layout_handoff("sess", "gen-1", 7);
    let rows = reentry.visible_transcript_window(80, 24).0;
    assert_eq!(
        reentry.handoff_seeds, 1,
        "the round trip adopted the handoff"
    );
    let mut fresh = view();
    fill_card(&mut fresh);
    assert_eq!(
        rows,
        fresh.visible_transcript_window(80, 24).0,
        "the card renders at the level, like a fresh mount"
    );
    assert_eq!(
        reentry.count_entry_rows(1, 80),
        reentry.sparse_entry_rows(1, 80).len(),
        "the card's row count matches the rows it renders"
    );
    reentry.toggle_card_expansion(1);
    assert!(
        text(&reentry.visible_transcript_window(80, 24).0).contains("alpha 1"),
        "the next click expands the card"
    );
}
