//! One crossterm input reader per process: surfaces hand the terminal to each other
//! inside one process, so [`spawn_terminal_reader`] joins the previous surface's
//! reader before starting the next one. Readers run the TS paste heuristic,
//! [`SequenceGuard`], and the enhanced-key dispatch filters.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::sequence_guard::{GuardOutput, SequenceGuard};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

struct Reader {
    handle: std::thread::JoinHandle<()>,
    stop: Arc<AtomicBool>,
    /// The event source's wake handle: `None` only when the source failed to initialize (no
    /// controlling tty) — the reader keeps a bounded poll then.
    waker: Option<crossterm::event::Waker>,
}

static PREVIOUS_READER: Mutex<Option<Reader>> = Mutex::new(None);

#[cfg(all(test, unix))]
pub(crate) fn with_reader_registry_locked_for_test<T>(operation: impl FnOnce() -> T) -> T {
    let _guard = PREVIOUS_READER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    operation()
}

/// The bounded-poll cadence for the windows where the reader must share crossterm's
/// process-global event-reader lock with another bounded poller (the kitty probe's answer window
/// — an indefinite park would starve its slices), and the fallback when no wake handle exists.
const POLL_TIMEOUT_MS: u64 = 10;

/// How long a held keystroke burst waits for its next drain round before it is classified
/// ([`BurstCoalescer`]). Windows only: crossterm reads the console's input records there, never the
/// VT byte stream, so bracketed paste never reaches the app and a paste arrives as one key press
/// and release per character, delivered over as many rounds as the console's input pipe splits it
/// into. Elsewhere one round is one terminal write and the TS per-chunk heuristic stands alone.
const BURST_CONTINUATION: Duration = if cfg!(windows) {
    Duration::from_millis(30)
} else {
    Duration::ZERO
};

/// Stop the running reader and join it (the external-editor handoff): the reader must be GONE
/// before the child editor runs — it keeps polling the tty and would steal the editor's
/// keystrokes. The stop goes through [`request_reader_stop`] (the #3126 reader parks edge-driven,
/// so the flag's release store plus the wake is the one stop sequence).
pub(crate) fn stop_reader() {
    request_reader_stop();
    let reader = PREVIOUS_READER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(reader) = reader {
        let _ = reader.handle.join();
    }
}

/// Flag the previous surface's reader for stop and break its park: the wake turns a
/// parked poll into a prompt exit (the reader observes the flag at its loop top).
/// Teardown calls this BEFORE any drain that polls crossterm directly (the drain
/// must own the reader lock).
pub(crate) fn request_reader_stop() {
    let guard = PREVIOUS_READER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(reader) = guard.as_ref() {
        // The flag is released before the wake: the reader's drain of the wake pipe is a kernel
        // round-trip whose completion orders the reader's (acquire) flag load after this store.
        reader.stop.store(true, Ordering::Release);
        if let Some(waker) = reader.waker.as_ref() {
            let _ = waker.wake();
        }
    }
}

/// One input unit for the paste-aware reader: a parsed terminal event, a mouse report decoded from
/// a reassembled escape sequence, or a coalesced marker-less keystroke burst.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReaderInput {
    Event(Event),
    Mouse(crate::mouse::MouseEvent),
    BurstPaste(String),
    /// The end of one terminal write: every input of the chunk was delivered before it. Not sent
    /// while the kitty probe shares crossterm's reader lock (the write boundary is unknown then).
    ChunkEnd,
}

/// Start the terminal input reader: whole terminal writes that look like
/// multi-line pastes (a marker-less burst with text on both sides of a newline)
/// arrive as one [`ReaderInput::BurstPaste`]; everything else arrives event by
/// event. `on_input` returning `false` stops the reader.
pub(crate) fn spawn_paste_aware_reader<F>(on_input: F)
where
    F: FnMut(ReaderInput) -> bool + Send + 'static,
{
    spawn_reader(on_input);
}

/// The shared reader body: one reader per process, joined across surfaces. Each
/// chunk — one terminal write — is repaired ([`merge_legacy_meta_escapes`], then
/// the [`SequenceGuard`]) and filtered ([`forward`]) before any of it reaches the
/// surface.
fn spawn_reader<F>(mut on_input: F)
where
    F: FnMut(ReaderInput) -> bool + Send + 'static,
{
    let mut previous = PREVIOUS_READER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(reader) = previous.take() {
        // The same release-before-wake protocol as [`request_reader_stop`]: the join below returns
        // within one loop-top check of the drained wake.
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
                // A held burst was read before the stop: deliver it like a drained round.
                let held = coalescer.take_held();
                let whole = !crate::enhanced_keys::kitty_probe_pending();
                let _ = forward_rounds(held, whole, &mut on_input);
                break;
            }
            // The wait never runs past a held escape sequence's deadline (the guard flushes on the
            // next wake); otherwise the reader parks edge-driven on real input, so an idle surface
            // costs no wakeups. Two bounded exceptions: a held sequence's flush deadline, and the
            // Kitty setup and its answer window: an indefinite park before the first draw
            // would hold crossterm's reader lock and prevent the deferred probe from reading replies.
            // While the probe shares the lock, a zero-timeout poll can miss it and end the drain
            // mid-write: a round marks its chunk end only when no probe ran around it. A held
            // burst's continuation deadline bounds the wait like a held sequence's.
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
                    // Drain every event of this terminal write: a zero-timeout poll serves the rest
                    // of the same OS read without blocking, so the drain stops at the chunk
                    // boundary. The drain must also observe the stop flag on every iteration: a
                    // readable stream keeps the poll `true` forever, and a handoff would block
                    // forever in `join()`.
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
                    // The meta repair runs on the raw chunk, BEFORE the guard: a wrapped `ESC ESC [
                    // A` folds to `Esc` + `[` + SHIFT-ed letter, and the guard would hold the
                    // wrapper's `Esc` head and reassemble the inner `ESC [ A` as plain Up, losing
                    // the option identity.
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

/// [`forward`] one drained round, then mark its end with [`ReaderInput::ChunkEnd`] when the round
/// is a `whole` terminal write (an empty round delivers nothing). Returns `false` when the surface
/// stopped the reader.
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

/// Holds a marker-less keystroke burst open across drain rounds for [`BURST_CONTINUATION`], so a
/// paste the input source splits into several rounds is classified as one burst. A round opens a
/// hold only when it carries two or more text presses and nothing a paste cannot carry: a typed key
/// is one press per round and passes straight through. Every following plain round within the
/// window joins the hold and extends it; any other round, or the window expiring, releases the held
/// rounds as one round, in stream order. A zero window disables the hold.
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

    /// The time left before a held burst must be released; `None` when nothing is held.
    fn poll_deadline(&self, now: Instant) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(now))
    }

    /// The held burst as one round once its window has passed.
    fn flush_expired(&mut self, now: Instant) -> Vec<Vec<GuardOutput>> {
        match self.deadline {
            Some(deadline) if now >= deadline => {
                self.deadline = None;
                vec![std::mem::take(&mut self.held)]
            }
            Some(_) | None => Vec::new(),
        }
    }

    /// The held burst as one round regardless of its window (the reader is stopping).
    fn take_held(&mut self) -> Vec<Vec<GuardOutput>> {
        match self.deadline.take() {
            Some(_) => vec![std::mem::take(&mut self.held)],
            None => Vec::new(),
        }
    }

    /// Take one drained round; returns the rounds now ready to forward, in stream order.
    fn push_round(&mut self, outputs: Vec<GuardOutput>, now: Instant) -> Vec<Vec<GuardOutput>> {
        let mut ready = self.flush_expired(now);
        if outputs.is_empty() {
            return ready;
        }
        // A control shortcut (Ctrl+C) is never paste continuation: it must reach dispatch and the
        // exit guard as a key, so its round releases the hold.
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

/// A control byte other than the line breaks and tab a paste carries.
fn is_control_shortcut(c: char) -> bool {
    c.is_control() && !matches!(c, '\r' | '\n' | '\t')
}

/// [`forward_chunk`] each ready round in order; `false` when the surface stopped the reader.
fn forward_rounds(
    rounds: Vec<Vec<GuardOutput>>,
    whole: bool,
    on_input: &mut dyn FnMut(ReaderInput) -> bool,
) -> bool {
    rounds
        .into_iter()
        .all(|round| forward_chunk(round, whole, on_input))
}

/// The burst reading of one round: the text a paste would carry and its count of text presses, or
/// `None` when the round holds anything a paste cannot carry. Key releases are transparent: the
/// Windows console reports a release for every pasted key, and dispatch drops them anyway.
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
            // A reassembled report breaks the burst like a parsed mouse event.
            GuardOutput::Mouse(_) => return None,
        }
    }
    Some((text, presses))
}

/// Deliver one drained round to the surface: a whole-write burst that reconstructs to marker-less
/// multi-line text coalesces into one [`ReaderInput::BurstPaste`]; everything else passes the TS
/// dispatch filters and forwards input by input. Returns `false` when the surface stopped the
/// reader.
fn forward(outputs: Vec<GuardOutput>, on_input: &mut dyn FnMut(ReaderInput) -> bool) -> bool {
    if let Some((text, _)) = burst_text(&outputs).filter(|(text, _)| is_raw_multiline_paste(text)) {
        return on_input(ReaderInput::BurstPaste(text));
    }
    // The dispatch filter runs after the guard: a reassembled sequence can complete mid-round, and
    // its synthesized form must pass it like a parsed event. Key releases drop (no surface opts
    // in); everything else forwards in stream order.
    for output in outputs {
        let input = match output {
            GuardOutput::Event(event) if is_key_release(&event) => continue,
            GuardOutput::Event(event) => ReaderInput::Event(event),
            GuardOutput::Mouse(report) => ReaderInput::Mouse(report),
        };
        if !on_input(input) {
            return false;
        }
    }
    true
}

/// macOS-Terminal legacy-meta repair (TS `matchesKey`'s double-ESC branch): with "use option as
/// meta key" Option+Up arrives wrapped as `ESC ESC [ A`, which crossterm folds into `Esc` + `[` + a
/// SHIFT-ed letter, losing the option identity. Rebuild it from one write's events: `Esc` +
/// `Char('[')`/`Char('O')` + a body that reassembles into a known legacy CSI/SS3 sequence decodes
/// back to the inner key with ALT added. The shape cannot come from typed input (a keypress never
/// spans writes), so the repair never steals a real escape press; inactive while the kitty protocol
/// is active.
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
            // Not a wrapped sequence: keep the escape (and re-scan the rest).
            out.push(events[index].clone());
            index += 1;
        }
    }
    out
}

/// The repair's head: a bare `Esc` press (the meta wrapper ESC).
fn is_meta_escape_head(event: &Event) -> bool {
    matches!(event, Event::Key(key) if key.code == KeyCode::Esc
        && key.kind == KeyEventKind::Press
        && key.modifiers.is_empty())
}

/// Decode the wrapped body — the remaining bytes crossterm folded into plain and SHIFT-synthesized
/// `Char` presses. Returns the consumed event count and the inner key WITHOUT the meta ALT; `None`
/// when the tail is not a known legacy sequence.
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
        // SS3 closes on its designator; CSI on a letter, `~`, or the rxvt `$`/`^` final byte.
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

/// The inner legacy sequence (`ESC` + the body): the same forms crossterm parses natively.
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
        // rxvt-style ctrl arrows over SS3 (TS `keys.ctrl` map).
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
        // rxvt-style shift+arrows over SS3-lite CSI — Option+Shift+Up arrives meta-wrapped.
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
        // rxvt-style ctrl-modified tilde finals (TS LEGACY_CTRL_SEQUENCES, the `$`/`^`
        // complements).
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

/// `ESC [ 1;<m><final>` and `ESC [ <n>;<m>~` (the xterm modifier parameter, m-1 a bitfield: 1
/// shift, 2 alt, 4 ctrl). The alt bit is the meta wrapper itself, so only values without it decode
/// (1, 2, 5, 6). Kept to the finals the product binds.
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

/// A key release event (kitty event type 3; dropped at dispatch unless the component opts in).
fn is_key_release(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key) if key.kind == KeyEventKind::Release
    )
}

/// The plain-text contribution of one event for a marker-less burst: the bytes a paste carries.
/// Enter is `\r` and Ctrl+letters are their control bytes, so the payload byte-matches the
/// terminal stream. Anything else — mouse reports, resize, escape sequences, modified keys, key
/// releases — marks the burst as not a raw paste (TS bails on any escape byte).
///
/// The Windows console synthesizes each pasted character as the key that types it, modifiers
/// included: a shifted symbol carries SHIFT, an `AltGr` character carries CONTROL and ALT, and a
/// bare LF is Ctrl+Enter. Those shapes carry their text too.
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
                // The Ctrl+letter key IS the control byte a pasted stream carries (LF is Ctrl+J);
                // the paste filter drops the non-newline ones, TS parity.
                if c.is_ascii_lowercase() {
                    char::from_u32(u32::from(c) - 96).map(String::from)
                } else if c.is_ascii_uppercase() {
                    char::from_u32(u32::from(c) - 64).map(String::from)
                } else {
                    None
                }
            } else if !shift || !c.is_lowercase() {
                // A shifted lowercase letter is a modified key, not text; an uppercase letter or
                // a shifted symbol is the character itself.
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

/// TS `isRawMultilinePaste`: the chunk must carry text on both sides of a newline run — a leading
/// or trailing Enter alone is ordinary key input.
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
mod tests;
