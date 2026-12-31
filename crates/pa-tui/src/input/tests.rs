use super::*;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

#[test]
fn printable_text_reconstructs_the_pasted_bytes() {
    use KeyModifiers as M;
    assert_eq!(
        printable_text(&key(KeyCode::Char('a'), M::NONE)),
        Some("a".into())
    );
    assert_eq!(
        printable_text(&key(KeyCode::Char('A'), M::SHIFT)),
        Some("A".into())
    );
    // Enter is CR and Tab is TAB: the editor's paste filter folds them.
    assert_eq!(
        printable_text(&key(KeyCode::Enter, M::NONE)),
        Some("\r".into())
    );
    assert_eq!(
        printable_text(&key(KeyCode::Tab, M::NONE)),
        Some("\t".into())
    );
    assert_eq!(
        printable_text(&key(KeyCode::Char('j'), M::CONTROL)),
        Some("\n".into())
    );
    assert_eq!(
        printable_text(&key(KeyCode::Char('I'), M::CONTROL)),
        Some("\t".into())
    );
    // The Windows console's synthesized paste keys: a shifted symbol, an AltGr character,
    // and a bare LF.
    assert_eq!(
        printable_text(&key(KeyCode::Char('!'), M::SHIFT)),
        Some("!".into())
    );
    assert_eq!(
        printable_text(&key(KeyCode::Char('@'), M::CONTROL | M::ALT)),
        Some("@".into())
    );
    assert_eq!(
        printable_text(&key(KeyCode::Enter, M::CONTROL)),
        Some("\n".into())
    );
}

#[test]
fn printable_text_rejects_non_paste_keys() {
    use KeyModifiers as M;
    assert_eq!(printable_text(&key(KeyCode::Enter, M::SHIFT)), None);
    assert_eq!(printable_text(&key(KeyCode::Char('a'), M::ALT)), None);
    assert_eq!(printable_text(&key(KeyCode::Char('a'), M::SHIFT)), None);
    assert_eq!(printable_text(&key(KeyCode::Left, M::CONTROL)), None);
    assert_eq!(printable_text(&key(KeyCode::Esc, M::NONE)), None);
    // A Ctrl+Alt letter is a binding, never AltGr text.
    assert_eq!(
        printable_text(&key(KeyCode::Char('a'), M::CONTROL | M::ALT)),
        None
    );
    // Mouse and resize events break the burst (TS bails on any ESC).
    assert_eq!(printable_text(&Event::Resize(80, 24)), None);
}

fn press(c: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
}

fn key_with_kind(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
    Event::Key(KeyEvent::new_with_kind(code, modifiers, kind))
}

/// Key releases never reach a surface (the focused component must opt in; none does).
#[test]
fn key_releases_are_dropped_in_both_kitty_modes() {
    let release = key_with_kind(
        KeyCode::Char('a'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    );
    let up_release = key_with_kind(KeyCode::Up, KeyModifiers::NONE, KeyEventKind::Release);
    let ctrl_c_release = key_with_kind(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
        KeyEventKind::Release,
    );
    let outputs = [press('a'), release, up_release, ctrl_c_release, press('b')]
        .into_iter()
        .map(GuardOutput::Event)
        .collect();
    let ids: Vec<String> = collect_forwarded(outputs)
        .iter()
        .map(|input| {
            let ReaderInput::Event(Event::Key(key)) = input else {
                unreachable!()
            };
            crate::keys::key_event_to_id(key).unwrap()
        })
        .collect();
    assert_eq!(ids, vec!["a", "b"]);
}

/// Identical plain presses arriving in one chunk (dictation, IME commits, batched repeats,
/// or multiplexer writes) must survive intact in both kitty and legacy modes (#3250).
/// Kitty-printable twin dedup runs at the byte layer in vendored crossterm instead.
#[test]
fn doubled_characters_survive_in_both_kitty_modes() {
    let _guard = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for kitty in [true, false] {
        crate::enhanced_keys::set_kitty_active_for_tests(kitty);
        for sample in [
            "--version",
            "~/a//b",
            "will",
            "coffee",
            "aaaa",
            "1,000,000",
            "session",
        ] {
            let outputs: Vec<GuardOutput> = sample
                .chars()
                .map(|c| GuardOutput::Event(press(c)))
                .collect();
            let got: String = collect_forwarded(outputs)
                .into_iter()
                .map(|input| match input {
                    ReaderInput::Event(Event::Key(KeyEvent {
                        code: KeyCode::Char(c),
                        ..
                    })) => c,
                    other => panic!("unexpected input: {other:?}"),
                })
                .collect();
            assert_eq!(got, sample, "kitty={kitty}: sample {sample:?} lost chars");
        }
    }
    crate::enhanced_keys::set_kitty_active_for_tests(false);
}

#[test]
fn a_reassembled_report_breaks_the_burst_like_a_parsed_mouse_event() {
    // The guard's decoded reports are terminal noise, never paste evidence.
    let report = crate::mouse::parse_sgr_mouse_event("\x1b[<32;14;2M").expect("valid report");
    let outputs = vec![
        GuardOutput::Event(key(KeyCode::Char('a'), KeyModifiers::NONE)),
        GuardOutput::Mouse(report),
        GuardOutput::Event(key(KeyCode::Enter, KeyModifiers::NONE)),
        GuardOutput::Event(key(KeyCode::Char('b'), KeyModifiers::NONE)),
    ];
    let inputs = collect_forwarded(outputs);
    assert_eq!(
        inputs,
        vec![
            ReaderInput::Event(key(KeyCode::Char('a'), KeyModifiers::NONE)),
            ReaderInput::Mouse(report),
            ReaderInput::Event(key(KeyCode::Enter, KeyModifiers::NONE)),
            ReaderInput::Event(key(KeyCode::Char('b'), KeyModifiers::NONE)),
        ]
    );
}

#[test]
fn a_plain_multiline_char_burst_still_coalesces_into_a_paste() {
    let outputs = vec![
        GuardOutput::Event(key(KeyCode::Char('x'), KeyModifiers::NONE)),
        GuardOutput::Event(key(KeyCode::Enter, KeyModifiers::NONE)),
        GuardOutput::Event(key(KeyCode::Char('y'), KeyModifiers::NONE)),
    ];
    assert_eq!(
        collect_forwarded(outputs),
        vec![ReaderInput::BurstPaste("x\ry".into())]
    );
}

#[test]
fn a_forwarded_chunk_ends_with_its_marker() {
    let outputs = vec![
        GuardOutput::Event(key(KeyCode::Char('/'), KeyModifiers::NONE)),
        GuardOutput::Event(key(KeyCode::Char('l'), KeyModifiers::NONE)),
        GuardOutput::Event(key(KeyCode::Enter, KeyModifiers::NONE)),
    ];
    let mut inputs = Vec::new();
    assert!(forward_chunk(outputs, true, &mut |input| {
        inputs.push(input);
        true
    }));
    assert_eq!(
        inputs,
        vec![
            ReaderInput::Event(key(KeyCode::Char('/'), KeyModifiers::NONE)),
            ReaderInput::Event(key(KeyCode::Char('l'), KeyModifiers::NONE)),
            ReaderInput::Event(key(KeyCode::Enter, KeyModifiers::NONE)),
            ReaderInput::ChunkEnd,
        ]
    );
}

/// `forward` against a capturing sink (the paste-aware surface).
fn collect_forwarded(outputs: Vec<GuardOutput>) -> Vec<ReaderInput> {
    let mut inputs = Vec::new();
    let ok = forward(outputs, &mut |input| {
        inputs.push(input);
        true
    });
    assert!(ok);
    inputs
}

#[test]
fn multiline_shape_needs_text_on_both_sides() {
    assert!(is_raw_multiline_paste("alpha\nbeta\ngamma"));
    assert!(is_raw_multiline_paste("alpha\n\n\nbeta"));
    assert!(is_raw_multiline_paste("a\nb\n"));
    // CR from the terminal and CRLF chunks fold the same way.
    assert!(is_raw_multiline_paste("alpha\rbeta"));
    assert!(is_raw_multiline_paste("alpha\r\nbeta"));
    // A lone Enter — even several — is ordinary key input.
    assert!(!is_raw_multiline_paste("\n"));
    assert!(!is_raw_multiline_paste("alpha\n"));
    assert!(!is_raw_multiline_paste("\nalpha"));
    assert!(!is_raw_multiline_paste("alpha"));
    assert!(!is_raw_multiline_paste(""));
}

fn shift_press(c: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT))
}

fn ids_of(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .map(|event| match event {
            Event::Key(key) => {
                crate::keys::key_event_to_id(key).unwrap_or_else(|| "<unmapped>".to_string())
            }
            other => format!("<{other:?}>"),
        })
        .collect()
}

/// macOS Terminal with "use option as meta key": Option+Up arrives as `ESC ESC [ A`, and the
/// repair rebuilds the Alt+Up identity.
#[test]
fn wrapped_meta_escape_rebuilds_alt_arrows() {
    let _guard = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
    let merged = merge_legacy_meta_escapes(vec![
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        press('['),
        shift_press('A'),
    ]);
    assert_eq!(ids_of(&merged), vec!["alt+up".to_string()]);

    let merged = merge_legacy_meta_escapes(vec![
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        press('O'),
        shift_press('B'),
    ]);
    assert_eq!(ids_of(&merged), vec!["alt+down".to_string()]);
}

/// The xterm modifier parameter inside the wrapper: 1 plain, 2 shift, 5 ctrl, 6 shift+ctrl
/// decode; 3/4/7/8 carry the alt bit IN the parameter, which TS's stripped key id can never
/// match.
#[test]
fn wrapped_modifier_parameters_decode_like_ts() {
    let _guard = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
    let wrapped = |body: &[char]| {
        let mut events = vec![Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))];
        for (index, c) in body.iter().enumerate() {
            let uppercase_last = index == body.len() - 1 && c.is_ascii_uppercase();
            events.push(if uppercase_last {
                shift_press(*c)
            } else {
                press(*c)
            });
        }
        merge_legacy_meta_escapes(events)
    };
    assert_eq!(ids_of(&wrapped(&['[', '1', ';', '1', 'A']))[0], "alt+up");
    assert_eq!(
        ids_of(&wrapped(&['[', '1', ';', '2', 'A']))[0],
        "shift+alt+up"
    );
    assert_eq!(
        ids_of(&wrapped(&['[', '1', ';', '5', 'A']))[0],
        "ctrl+alt+up"
    );
    assert_eq!(
        ids_of(&wrapped(&['[', '1', ';', '6', 'A']))[0],
        "shift+ctrl+alt+up"
    );
    // Alt-bit parameter values: TS matches nothing either - the escape and the folded
    // characters survive.
    let untouched = wrapped(&['[', '1', ';', '3', 'A']);
    assert_eq!(untouched.len(), 6);
    assert!(matches!(untouched[0], Event::Key(ref k) if k.code == KeyCode::Esc));
}

/// rxvt-family rows inside the wrapper: shift+arrows (`\x1b[a`), ctrl+arrows over SS3
/// (`\x1bOa`), the `$`/`^` tilde complements, and the home/end alternates.
#[test]
fn wrapped_rxvt_modifier_rows_decode() {
    let _guard = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
    let wrapped = |body: &[char]| {
        let mut events = vec![Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))];
        for (index, c) in body.iter().enumerate() {
            let uppercase_last = index == body.len() - 1 && c.is_ascii_uppercase();
            events.push(if uppercase_last {
                shift_press(*c)
            } else {
                press(*c)
            });
        }
        merge_legacy_meta_escapes(events)
    };
    assert_eq!(ids_of(&wrapped(&['[', 'a']))[0], "shift+alt+up");
    assert_eq!(ids_of(&wrapped(&['[', 'd']))[0], "shift+alt+left");
    assert_eq!(ids_of(&wrapped(&['O', 'a']))[0], "ctrl+alt+up");
    assert_eq!(ids_of(&wrapped(&['[', '5', '$']))[0], "shift+alt+pageUp");
    assert_eq!(ids_of(&wrapped(&['[', '3', '^']))[0], "ctrl+alt+delete");
    assert_eq!(ids_of(&wrapped(&['[', '7', '~']))[0], "alt+home");
}

/// A real escape press is never stolen (the wrapped shape never comes from typing).
#[test]
fn typed_escapes_survive_the_repair() {
    let _guard = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
    let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(merge_legacy_meta_escapes(vec![esc.clone()]).len(), 1);
    let mixed = merge_legacy_meta_escapes(vec![esc.clone(), press('x')]);
    assert_eq!(ids_of(&mixed), vec!["escape".to_string(), "x".to_string()]);
    let incomplete = merge_legacy_meta_escapes(vec![esc, press('[')]);
    assert_eq!(incomplete.len(), 2);
    assert!(matches!(incomplete[0], Event::Key(ref k) if k.code == KeyCode::Esc));
}

/// A malformed wrapped tail with a multi-byte character before its last
/// char is rejected, not a panic: the chunk passes through untouched.
#[test]
fn malformed_non_ascii_wrapped_tail_stays_untouched() {
    let _guard = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
    let chunk = vec![
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        press('['),
        press(';'),
        press('я'),
        press(';'),
    ];
    assert_eq!(merge_legacy_meta_escapes(chunk.clone()), chunk);
}

/// Inactive under the kitty protocol: those terminals report
/// option-modified keys natively and never send the double-ESC form.
#[test]
fn kitty_mode_disables_the_meta_repair() {
    let _guard = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(true);
    let chunk = vec![
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        press('['),
        shift_press('A'),
    ];
    assert_eq!(merge_legacy_meta_escapes(chunk).len(), 3);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
}

/// The wrapped Option+Up chunk is repaired BEFORE the guard sees it, keeping the option
/// identity.
#[test]
fn the_wrapped_meta_form_passes_the_guard_with_alt_kept() {
    let _state = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
    let write = vec![
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        press('['),
        shift_press('A'),
    ];
    let mut guard = SequenceGuard::default();
    let now = Instant::now();
    let outputs: Vec<GuardOutput> = merge_legacy_meta_escapes(write)
        .into_iter()
        .flat_map(|event| guard.feed(event, now))
        .collect();
    assert_eq!(outputs.len(), 1, "one key, not a held head: {outputs:?}");
    let GuardOutput::Event(Event::Key(key)) = &outputs[0] else {
        panic!("the repaired form must deliver as a key event");
    };
    assert_eq!(key.code, KeyCode::Up);
    assert_eq!(key.modifiers, KeyModifiers::ALT);
    // The repaired Alt+Up is not a bare Esc press, so nothing is held.
    assert!(guard
        .flush_expired(now + crate::sequence_guard::HOLD)
        .is_empty());
}

/// The repair never steals the guard's held sequence: a real partial read ends its write on
/// the lone `Esc`, so the repair passes it through and the next write's continuation
/// reassembles through the guard — a split `ESC [ A` is the Up key, never `[A` typed.
#[test]
fn a_split_sequence_survives_the_repair_for_the_guard() {
    let _state = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
    let mut guard = SequenceGuard::default();
    let now = Instant::now();
    let feed_write = |guard: &mut SequenceGuard, events: Vec<Event>| -> Vec<GuardOutput> {
        merge_legacy_meta_escapes(events)
            .into_iter()
            .flat_map(|event| guard.feed(event, now))
            .collect()
    };
    // Write one ends right after the ESC byte: crossterm commits the
    // lone `Esc`, the repair leaves it, the guard holds it.
    let held = feed_write(
        &mut guard,
        vec![Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))],
    );
    assert!(held.is_empty());
    // The next write carries the rest of the sequence as folded chars.
    let outputs = feed_write(&mut guard, vec![press('['), shift_press('A')]);
    assert_eq!(outputs.len(), 1, "{outputs:?}");
    let GuardOutput::Event(Event::Key(key)) = &outputs[0] else {
        panic!("the split sequence must decode to a key event");
    };
    assert_eq!(key.code, KeyCode::Up);
    assert_eq!(key.modifiers, KeyModifiers::NONE);
    assert!(guard
        .flush_expired(now + crate::sequence_guard::HOLD)
        .is_empty());
}

/// One pasted character the way crossterm reads it from the Windows console: the key that
/// types it (SHIFT for capitals and shifted symbols, Enter for a line break), then its release.
fn windows_key_records(c: char) -> [GuardOutput; 2] {
    let (code, modifiers) = match c {
        '\r' | '\n' => (KeyCode::Enter, KeyModifiers::NONE),
        c if c.is_uppercase() || "!@#$%^&*()_+{}|:\"<>?~".contains(c) => {
            (KeyCode::Char(c), KeyModifiers::SHIFT)
        }
        c => (KeyCode::Char(c), KeyModifiers::NONE),
    };
    [
        GuardOutput::Event(key_with_kind(code, modifiers, KeyEventKind::Press)),
        GuardOutput::Event(key_with_kind(code, modifiers, KeyEventKind::Release)),
    ]
}

fn windows_paste(text: &str) -> Vec<GuardOutput> {
    text.chars().flat_map(windows_key_records).collect()
}

/// Drive the coalescer the way the reader does: each round lands at its offset (ms), then the
/// reader idles past every deadline. Returns what reached the surface.
fn drive(window: Duration, rounds: Vec<(u64, Vec<GuardOutput>)>) -> Vec<ReaderInput> {
    let start = Instant::now();
    let mut coalescer = BurstCoalescer::new(window);
    let mut inputs = Vec::new();
    let mut sink = |input: ReaderInput| {
        inputs.push(input);
        true
    };
    for (offset, round) in rounds {
        let ready = coalescer.push_round(round, start + Duration::from_millis(offset));
        assert!(forward_rounds(ready, false, &mut sink));
    }
    let idle = start + Duration::from_secs(60);
    assert!(forward_rounds(
        coalescer.flush_expired(idle),
        false,
        &mut sink
    ));
    assert_eq!(coalescer.poll_deadline(idle), None);
    inputs
}

const WINDOWS_WINDOW: Duration = Duration::from_millis(30);

/// Discussions #3690 / #3465: a Windows paste reaches the reader as press+release pairs with
/// SHIFT on capitals and symbols. The whole paste in one round is one paste, not one message
/// per line.
#[test]
fn a_windows_console_paste_in_one_round_is_one_paste() {
    let text = "Fix the bug!\rThen run: cargo test\rDone.";
    assert_eq!(
        collect_forwarded(windows_paste(text)),
        vec![ReaderInput::BurstPaste(text.into())]
    );
}

/// The console input pipe can split a paste over several drain rounds, including right before
/// a line break; the coalescer joins them so no Enter ever dispatches as a submit.
#[test]
fn a_windows_paste_split_across_rounds_is_one_paste() {
    let text = "first line\rSecond line\rthird";
    let records = windows_paste(text);
    // Split right before the first Enter press and inside the second line.
    let enter_at = 2 * "first line".len();
    let mid_second = enter_at + 2 * 5;
    let rounds = vec![
        (0, records[..enter_at].to_vec()),
        (4, records[enter_at..mid_second].to_vec()),
        (9, records[mid_second..].to_vec()),
    ];
    assert_eq!(
        drive(WINDOWS_WINDOW, rounds),
        vec![ReaderInput::BurstPaste(text.into())]
    );
}

/// Typing on Windows is one key per round: nothing is held, and Enter dispatches as a key.
#[test]
fn typed_windows_keys_pass_straight_through() {
    let mut coalescer = BurstCoalescer::new(WINDOWS_WINDOW);
    let now = Instant::now();
    for c in ['h', 'i', '\r'] {
        let [press, release] = windows_key_records(c);
        for record in [press, release] {
            assert_eq!(
                coalescer.push_round(vec![record.clone()], now),
                vec![vec![record]]
            );
        }
    }
    assert_eq!(coalescer.poll_deadline(now), None);
}

/// A non-text round releases the held burst first, in stream order; a single-line burst
/// stays keystrokes.
#[test]
fn a_key_round_releases_the_held_burst_in_order() {
    let _guard = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
    let up = GuardOutput::Event(key(KeyCode::Up, KeyModifiers::NONE));
    let inputs = drive(
        WINDOWS_WINDOW,
        vec![(0, windows_paste("ab")), (5, vec![up])],
    );
    assert_eq!(
        inputs,
        vec![
            ReaderInput::Event(key(KeyCode::Char('a'), KeyModifiers::NONE)),
            ReaderInput::Event(key(KeyCode::Char('b'), KeyModifiers::NONE)),
            ReaderInput::Event(key(KeyCode::Up, KeyModifiers::NONE)),
        ]
    );
}

/// A round that lands after the window closed starts fresh: the earlier burst was already
/// complete.
#[test]
fn a_round_after_the_window_is_not_joined() {
    let _guard = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
    let inputs = drive(
        WINDOWS_WINDOW,
        vec![(0, windows_paste("ok")), (500, windows_paste("\rx"))],
    );
    assert_eq!(
        inputs,
        vec![
            ReaderInput::Event(key(KeyCode::Char('o'), KeyModifiers::NONE)),
            ReaderInput::Event(key(KeyCode::Char('k'), KeyModifiers::NONE)),
            ReaderInput::Event(key(KeyCode::Enter, KeyModifiers::NONE)),
            ReaderInput::Event(key(KeyCode::Char('x'), KeyModifiers::NONE)),
        ]
    );
}

/// Off Windows the window is zero: every round is classified alone (TS per-chunk parity).
#[test]
fn a_zero_window_classifies_each_round_alone() {
    let first = vec![
        GuardOutput::Event(key(KeyCode::Char('x'), KeyModifiers::NONE)),
        GuardOutput::Event(key(KeyCode::Char('y'), KeyModifiers::NONE)),
    ];
    let second = vec![
        GuardOutput::Event(key(KeyCode::Enter, KeyModifiers::NONE)),
        GuardOutput::Event(key(KeyCode::Char('z'), KeyModifiers::NONE)),
    ];
    let mut coalescer = BurstCoalescer::new(Duration::ZERO);
    let now = Instant::now();
    assert_eq!(coalescer.push_round(first.clone(), now), vec![first]);
    assert_eq!(coalescer.push_round(second.clone(), now), vec![second]);
    assert_eq!(coalescer.poll_deadline(now), None);
}

/// A Ctrl+C round during a held paste releases the paste and still dispatches as a key (the
/// exit guard and interrupt see it).
#[test]
fn a_ctrl_c_round_is_never_joined_to_a_held_paste() {
    let _guard = crate::enhanced_keys::TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::enhanced_keys::set_kitty_active_for_tests(false);
    let ctrl_c = GuardOutput::Event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
    let inputs = drive(
        WINDOWS_WINDOW,
        vec![(0, windows_paste("a\rb")), (5, vec![ctrl_c])],
    );
    assert_eq!(
        inputs,
        vec![
            ReaderInput::BurstPaste("a\rb".into()),
            ReaderInput::Event(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        ]
    );
}

/// A reader stop inside the window hands the held burst over instead of dropping it.
#[test]
fn a_stop_takes_the_held_burst() {
    let mut coalescer = BurstCoalescer::new(WINDOWS_WINDOW);
    let now = Instant::now();
    let paste = windows_paste("a\rb");
    assert!(coalescer.push_round(paste.clone(), now).is_empty());
    assert_eq!(coalescer.take_held(), vec![paste]);
    assert_eq!(coalescer.poll_deadline(now), None);
    assert!(coalescer.take_held().is_empty());
}
