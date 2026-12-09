use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::sequence_guard::{GuardOutput, SequenceGuard};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

struct Reader {
    handle: std::thread::JoinHandle<()>,
    stop: Arc<AtomicBool>,
    waker: Option<crossterm::event::Waker>,
}

static PREVIOUS_READER: Mutex<Option<Reader>> = Mutex::new(None);

const POLL_TIMEOUT_MS: u64 = 10;

const BURST_CONTINUATION: Duration = if cfg!(windows) {
    Duration::from_millis(30)
} else {
    Duration::ZERO
};

pub(crate) fn stop_reader() {
    request_reader_stop();
    let reader = PREVIOUS_READER
        .lock()
        .expect("the input-reader registry lock is poisoned")
        .take();
    if let Some(reader) = reader {
        let _ = reader.handle.join();
    }
}

pub(crate) fn request_reader_stop() {
    let guard = PREVIOUS_READER
        .lock()
        .expect("the input-reader registry lock is poisoned");
    if let Some(reader) = guard.as_ref() {
        reader.stop.store(true, Ordering::Release);
        if let Some(waker) = reader.waker.as_ref() {
            let _ = waker.wake();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReaderInput {
    Event(Event),
    Mouse(crate::mouse::MouseEvent),
    BurstPaste(String),
    ChunkEnd,
}

pub(crate) fn spawn_paste_aware_reader<F>(on_input: F)
where
    F: FnMut(ReaderInput) -> bool + Send + 'static,
{
    spawn_reader(on_input);
}

fn spawn_reader<F>(mut on_input: F)
where
    F: FnMut(ReaderInput) -> bool + Send + 'static,
{
    let mut previous = PREVIOUS_READER
        .lock()
        .expect("the input-reader registry lock is poisoned");
    if let Some(reader) = previous.take() {
        reader.stop.store(true, Ordering::Release);
        if let Some(waker) = reader.waker.as_ref() {
            let _ = waker.wake();
        }
        let _ = reader.handle.join();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let waker = crossterm::event::waker();
    let thread_waker = waker.clone();
    let handle = std::thread::spawn(move || {
        let mut guard = SequenceGuard::default();
        let mut coalescer = BurstCoalescer::new(BURST_CONTINUATION);
        loop {
            if thread_stop.load(Ordering::Acquire) {
                let held = coalescer.take_held();
                let whole = !crate::enhanced_keys::kitty_probe_pending();
                let _ = forward_rounds(held, whole, &mut on_input);
                break;
            }
            let probe_pending = crate::enhanced_keys::kitty_probe_pending();
            let now = Instant::now();
            let held_deadline = match (guard.poll_deadline(now), coalescer.poll_deadline(now)) {
                (Some(sequence), Some(burst)) => Some(sequence.min(burst)),
                (sequence, burst) => sequence.or(burst),
            };
            let timeout = held_deadline.or_else(|| {
                if thread_waker.is_none() || probe_pending {
                    Some(Duration::from_millis(POLL_TIMEOUT_MS))
                } else {
                    None
                }
            });
            match crossterm::event::poll_opt(timeout) {
                Ok(false) => {
                    let now = Instant::now();
                    let rounds = coalescer.push_round(guard.flush_expired(now), now);
                    let whole = !probe_pending && !crate::enhanced_keys::kitty_probe_pending();
                    if !forward_rounds(rounds, whole, &mut on_input) {
                        return;
                    }
                }
                Ok(true) => {
                    let mut events = Vec::new();
                    loop {
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        match crossterm::event::read() {
                            Ok(event) => {
                                events.push(event);
                                match crossterm::event::poll(Duration::ZERO) {
                                    Ok(true) => {}
                                    _ => break,
                                }
                            }
                            Err(_) => return,
                        }
                    }
                    let events = merge_legacy_meta_escapes(events);
                    let mut outputs = Vec::new();
                    for event in events {
                        outputs.extend(guard.feed(event, Instant::now()));
                    }
                    let rounds = coalescer.push_round(outputs, Instant::now());
                    let whole = !probe_pending && !crate::enhanced_keys::kitty_probe_pending();
                    if !forward_rounds(rounds, whole, &mut on_input) {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
    });
    *previous = Some(Reader {
        handle,
        stop,
        waker,
    });
}

fn forward_chunk(
    outputs: Vec<GuardOutput>,
    whole: bool,
    on_input: &mut dyn FnMut(ReaderInput) -> bool,
) -> bool {
    if outputs.is_empty() {
        return true;
    }
    forward(outputs, on_input) && (!whole || on_input(ReaderInput::ChunkEnd))
}

struct BurstCoalescer {
    window: Duration,
    held: Vec<GuardOutput>,
    deadline: Option<Instant>,
}

impl BurstCoalescer {
    fn new(window: Duration) -> Self {
        Self {
            window,
            held: Vec::new(),
            deadline: None,
        }
    }

    fn poll_deadline(&self, now: Instant) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(now))
    }

    fn flush_expired(&mut self, now: Instant) -> Vec<Vec<GuardOutput>> {
        match self.deadline {
            Some(deadline) if now >= deadline => {
                self.deadline = None;
                vec![std::mem::take(&mut self.held)]
            }
            Some(_) | None => Vec::new(),
        }
    }

    fn take_held(&mut self) -> Vec<Vec<GuardOutput>> {
        match self.deadline.take() {
            Some(_) => vec![std::mem::take(&mut self.held)],
            None => Vec::new(),
        }
    }

    fn push_round(&mut self, outputs: Vec<GuardOutput>, now: Instant) -> Vec<Vec<GuardOutput>> {
        let mut ready = self.flush_expired(now);
        if outputs.is_empty() {
            return ready;
        }
        let text_presses = burst_text(&outputs)
            .filter(|(text, _)| !text.chars().any(is_control_shortcut))
            .map(|(_, presses)| presses);
        if self.deadline.is_some() {
            if text_presses.is_some() {
                self.held.extend(outputs);
                self.deadline = Some(now + self.window);
            } else {
                self.deadline = None;
                ready.push(std::mem::take(&mut self.held));
                ready.push(outputs);
            }
        } else if !self.window.is_zero() && text_presses.is_some_and(|presses| presses >= 2) {
            self.held = outputs;
            self.deadline = Some(now + self.window);
        } else {
            ready.push(outputs);
        }
        ready
    }
}

fn is_control_shortcut(c: char) -> bool {
    c.is_control() && !matches!(c, '\r' | '\n' | '\t')
}

fn forward_rounds(
    rounds: Vec<Vec<GuardOutput>>,
    whole: bool,
    on_input: &mut dyn FnMut(ReaderInput) -> bool,
) -> bool {
    rounds
        .into_iter()
        .all(|round| forward_chunk(round, whole, on_input))
}

fn burst_text(outputs: &[GuardOutput]) -> Option<(String, usize)> {
    let mut text = String::new();
    let mut presses = 0;
    for output in outputs {
        match output {
            GuardOutput::Event(event) if is_key_release(event) => {}
            GuardOutput::Event(event) => {
                text.push_str(&printable_text(event)?);
                presses += 1;
            }
            GuardOutput::Mouse(_) => return None,
        }
    }
    Some((text, presses))
}

fn forward(outputs: Vec<GuardOutput>, on_input: &mut dyn FnMut(ReaderInput) -> bool) -> bool {
    if let Some((text, _)) = burst_text(&outputs).filter(|(text, _)| is_raw_multiline_paste(text)) {
        return on_input(ReaderInput::BurstPaste(text));
    }
    let mut inputs = Vec::with_capacity(outputs.len());
    let mut key_run: Vec<Event> = Vec::new();
    for output in outputs {
        match output {
            GuardOutput::Event(event) => key_run.push(event),
            GuardOutput::Mouse(report) => {
                inputs.extend(
                    filter_enhanced_key_events(std::mem::take(&mut key_run))
                        .into_iter()
                        .map(ReaderInput::Event),
                );
                inputs.push(ReaderInput::Mouse(report));
            }
        }
    }
    inputs.extend(
        filter_enhanced_key_events(key_run)
            .into_iter()
            .map(ReaderInput::Event),
    );
    for input in inputs {
        if !on_input(input) {
            return false;
        }
    }
    true
}

fn filter_enhanced_key_events(events: Vec<Event>) -> Vec<Event> {
    events
        .into_iter()
        .filter(|event| !is_key_release(event))
        .collect()
}

fn merge_legacy_meta_escapes(events: Vec<Event>) -> Vec<Event> {
    if crate::enhanced_keys::kitty_active() {
        return events;
    }
    let mut out: Vec<Event> = Vec::with_capacity(events.len());
    let mut index = 0;
    while index < events.len() {
        if !is_meta_escape_head(&events[index]) {
            out.push(events[index].clone());
            index += 1;
            continue;
        }
        let (consumed, repaired) = decode_meta_escape_body(&events[index + 1..]);
        if let Some(mut key) = repaired {
            key.modifiers |= KeyModifiers::ALT;
            out.push(Event::Key(key));
            index += 1 + consumed;
        } else {
            out.push(events[index].clone());
            index += 1;
        }
    }
    out
}

fn is_meta_escape_head(event: &Event) -> bool {
    matches!(event, Event::Key(key) if key.code == KeyCode::Esc
        && key.kind == KeyEventKind::Press
        && key.modifiers.is_empty())
}

fn decode_meta_escape_body(rest: &[Event]) -> (usize, Option<KeyEvent>) {
    let mut body: Vec<char> = Vec::new();
    let mut consumed = 0;
    for event in rest {
        let Event::Key(key) = event else { break };
        if key.kind != KeyEventKind::Press {
            break;
        }
        let KeyCode::Char(c) = key.code else { break };
        if !key.modifiers.is_empty() && !key.modifiers.contains(KeyModifiers::SHIFT) {
            break;
        }
        body.push(c);
        consumed += 1;
        if body[0] == 'O' && body.len() == 2 {
            break;
        }
        if body[0] == '['
            && body.len() >= 2
            && (c == '~' || c == '$' || c == '^' || c.is_ascii_alphabetic())
        {
            break;
        }
        if body.len() >= 16 {
            break;
        }
    }
    (consumed, decode_legacy_meta_sequence(&body))
}

fn decode_legacy_meta_sequence(body: &[char]) -> Option<KeyEvent> {
    let inner: String = std::iter::once('\x1b')
        .chain(body.iter().copied())
        .collect();
    let (code, modifiers) = match inner.as_str() {
        "\x1bOA" | "\x1b[A" => (KeyCode::Up, KeyModifiers::NONE),
        "\x1bOB" | "\x1b[B" => (KeyCode::Down, KeyModifiers::NONE),
        "\x1bOC" | "\x1b[C" => (KeyCode::Right, KeyModifiers::NONE),
        "\x1bOD" | "\x1b[D" => (KeyCode::Left, KeyModifiers::NONE),
        "\x1bOH" | "\x1b[H" | "\x1b[7~" => (KeyCode::Home, KeyModifiers::NONE),
        "\x1bOF" | "\x1b[F" | "\x1b[8~" => (KeyCode::End, KeyModifiers::NONE),
        "\x1bOa" => (KeyCode::Up, KeyModifiers::CONTROL),
        "\x1bOb" => (KeyCode::Down, KeyModifiers::CONTROL),
        "\x1bOc" => (KeyCode::Right, KeyModifiers::CONTROL),
        "\x1bOd" => (KeyCode::Left, KeyModifiers::CONTROL),
        "\x1bOP" => (KeyCode::F(1), KeyModifiers::NONE),
        "\x1bOQ" => (KeyCode::F(2), KeyModifiers::NONE),
        "\x1bOR" => (KeyCode::F(3), KeyModifiers::NONE),
        "\x1bOS" => (KeyCode::F(4), KeyModifiers::NONE),
        "\x1b[Z" => (KeyCode::BackTab, KeyModifiers::NONE),
        "\x1b[2~" => (KeyCode::Insert, KeyModifiers::NONE),
        "\x1b[3~" => (KeyCode::Delete, KeyModifiers::NONE),
        "\x1b[5~" => (KeyCode::PageUp, KeyModifiers::NONE),
        "\x1b[6~" => (KeyCode::PageDown, KeyModifiers::NONE),
        "\x1b[a" => (KeyCode::Up, KeyModifiers::SHIFT),
        "\x1b[b" => (KeyCode::Down, KeyModifiers::SHIFT),
        "\x1b[c" => (KeyCode::Right, KeyModifiers::SHIFT),
        "\x1b[d" => (KeyCode::Left, KeyModifiers::SHIFT),
        "\x1b[2$" => (KeyCode::Insert, KeyModifiers::SHIFT),
        "\x1b[3$" => (KeyCode::Delete, KeyModifiers::SHIFT),
        "\x1b[5$" => (KeyCode::PageUp, KeyModifiers::SHIFT),
        "\x1b[6$" => (KeyCode::PageDown, KeyModifiers::SHIFT),
        "\x1b[7$" => (KeyCode::Home, KeyModifiers::SHIFT),
        "\x1b[8$" => (KeyCode::End, KeyModifiers::SHIFT),
        "\x1b[2^" => (KeyCode::Insert, KeyModifiers::CONTROL),
        "\x1b[3^" => (KeyCode::Delete, KeyModifiers::CONTROL),
        "\x1b[5^" => (KeyCode::PageUp, KeyModifiers::CONTROL),
        "\x1b[6^" => (KeyCode::PageDown, KeyModifiers::CONTROL),
        "\x1b[7^" => (KeyCode::Home, KeyModifiers::CONTROL),
        "\x1b[8^" => (KeyCode::End, KeyModifiers::CONTROL),
        _ => decode_csi_with_modifier(inner.strip_prefix("\x1b[")?)?,
    };
    Some(KeyEvent::new_with_kind(
        code,
        modifiers,
        KeyEventKind::Press,
    ))
}

fn decode_csi_with_modifier(rest: &str) -> Option<(KeyCode, KeyModifiers)> {
    let (params, last) = rest.split_once(';')?;
    let (final_index, _) = last.char_indices().next_back()?;
    let (modifier, final_char) = last.split_at(final_index);
    let modifiers = match modifier.parse::<u8>().ok()? {
        1 => KeyModifiers::NONE,
        2 => KeyModifiers::SHIFT,
        5 => KeyModifiers::CONTROL,
        6 => KeyModifiers::SHIFT | KeyModifiers::CONTROL,
        _ => return None,
    };
    let code = match final_char {
        "A" => KeyCode::Up,
        "B" => KeyCode::Down,
        "C" => KeyCode::Right,
        "D" => KeyCode::Left,
        "H" => KeyCode::Home,
        "F" => KeyCode::End,
        "~" => match params {
            "2" => KeyCode::Insert,
            "3" => KeyCode::Delete,
            "5" => KeyCode::PageUp,
            "6" => KeyCode::PageDown,
            _ => return None,
        },
        _ => return None,
    };
    Some((code, modifiers))
}

fn is_key_release(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key) if key.kind == KeyEventKind::Release
    )
}

fn printable_text(event: &Event) -> Option<String> {
    let Event::Key(key) = event else {
        return None;
    };
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if key
        .modifiers
        .intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
    {
        return None;
    }
    if alt {
        // AltGr is CONTROL+ALT on Windows; the character it produced is the text. A letter under
        // the same chord is a real Ctrl+Alt binding.
        return match key.code {
            KeyCode::Char(c) if ctrl && !c.is_ascii_alphabetic() && !c.is_control() => {
                Some(c.to_string())
            }
            _ => None,
        };
    }
    match key.code {
        KeyCode::Char(c) => {
            if ctrl {
                if c.is_ascii_lowercase() {
                    char::from_u32(u32::from(c) - 96).map(String::from)
                } else if c.is_ascii_uppercase() {
                    char::from_u32(u32::from(c) - 64).map(String::from)
                } else {
                    None
                }
            } else if !shift || !c.is_lowercase() {
                Some(c.to_string())
            } else {
                None
            }
        }
        KeyCode::Enter if !ctrl && !shift => Some("\r".to_string()),
        KeyCode::Enter if ctrl && !shift => Some("\n".to_string()),
        KeyCode::Tab if !ctrl && !shift => Some("\t".to_string()),
        _ => None,
    }
}

fn is_raw_multiline_paste(text: &str) -> bool {
    let is_newline = |c: char| c == '\n' || c == '\r';
    let chars: Vec<char> = text.chars().collect();
    let mut newline_run_start: Option<usize> = None;
    for (index, &c) in chars.iter().enumerate() {
        if is_newline(c) {
            if newline_run_start.is_none() {
                newline_run_start = Some(index);
            }
        } else {
            // A non-newline after a run that follows a non-newline closes the match.
            if let Some(run) = newline_run_start {
                if run > 0 {
                    return true;
                }
                newline_run_start = None;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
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
        assert_eq!(
            printable_text(&key(KeyCode::Char('a'), M::CONTROL | M::ALT)),
            None
        );
        assert_eq!(printable_text(&Event::Resize(80, 24)), None);
    }

    fn press(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    fn key_with_kind(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, modifiers, kind))
    }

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
        let chunk = vec![press('a'), release, up_release, ctrl_c_release, press('b')];
        let filtered = filter_enhanced_key_events(chunk);
        let ids: Vec<String> = filtered
            .iter()
            .map(|event| {
                let Event::Key(key) = event else {
                    unreachable!()
                };
                crate::keys::key_event_to_id(key).unwrap()
            })
            .collect();
        assert_eq!(ids, vec!["a", "b"]);
    }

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
            let release = key_with_kind(
                KeyCode::Char('a'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            );
            let filtered = filter_enhanced_key_events(vec![press('a'), release, press('a')]);
            assert_eq!(filtered.len(), 2, "kitty={kitty}: key release must drop");
        }
        crate::enhanced_keys::set_kitty_active_for_tests(false);
    }

    #[test]
    fn a_reassembled_report_breaks_the_burst_like_a_parsed_mouse_event() {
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
        assert!(is_raw_multiline_paste("alpha\rbeta"));
        assert!(is_raw_multiline_paste("alpha\r\nbeta"));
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
        let untouched = wrapped(&['[', '1', ';', '3', 'A']);
        assert_eq!(untouched.len(), 6);
        assert!(matches!(untouched[0], Event::Key(ref k) if k.code == KeyCode::Esc));
    }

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
        assert!(guard
            .flush_expired(now + crate::sequence_guard::HOLD)
            .is_empty());
    }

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

    #[test]
    fn a_windows_console_paste_in_one_round_is_one_paste() {
        let text = "Fix the bug!\rThen run: cargo test\rDone.";
        assert_eq!(
            collect_forwarded(windows_paste(text)),
            vec![ReaderInput::BurstPaste(text.into())]
        );
    }

    #[test]
    fn a_windows_paste_split_across_rounds_is_one_paste() {
        let text = "first line\rSecond line\rthird";
        let records = windows_paste(text);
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
}
