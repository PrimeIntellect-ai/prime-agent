use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::crossterm::event as ct;

pub type KeyId = String;

#[must_use]
pub fn key_event_to_id(key: &KeyEvent) -> Option<KeyId> {
    if key.kind == ct::KeyEventKind::Release || key.kind == ct::KeyEventKind::Repeat {
        // Release events are filtered (TS wantsKeyRelease opt-in); repeats behave as presses.
        if key.kind == ct::KeyEventKind::Release {
            return None;
        }
    }
    // The kitty protocol delivers macOS Cmd as the SUPER modifier; the prompt-editor keybind
    // lane binds those ids. HYPER/META stay undecoded: terminals never deliver the bits.
    if key
        .modifiers
        .intersects(KeyModifiers::HYPER | KeyModifiers::META)
    {
        return None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);
    let base = match key.code {
        KeyCode::Char(c) => {
            if ctrl {
                return Some(ctrl_char_id(c, alt, shift, super_key));
            }
            if super_key {
                // The plain-super identity (macOS Cmd with kitty delivering it): `super+a`
                // select-all and `super+z` undo style bindings.
                let shift_prefix = if shift || c.is_ascii_uppercase() {
                    "shift+"
                } else {
                    ""
                };
                let alt_prefix = if alt { "alt+" } else { "" };
                return Some(format!(
                    "{alt_prefix}{shift_prefix}super+{}",
                    c.to_ascii_lowercase()
                ));
            }
            if alt {
                if c == '\r' || c == '\n' {
                    return Some("alt+enter".into());
                }
                if c == ' ' {
                    return Some("alt+space".into());
                }
                // rxvt-family alt+arrow encodings (TS `LEGACY_SEQUENCE_KEY_IDS`): those terminals
                // send ESC p/n/b/f for Option+Up/Down/Left/Right, and TS parseKey maps the byte
                // sequence before its alt+letter fallback. crossterm folds the bytes into the same
                // Char+ALT event a real alt+letter press produces, so the mapping is mode-aware:
                if !crate::enhanced_keys::kitty_active() {
                    match c {
                        'p' => return Some("alt+up".into()),
                        'n' => return Some("alt+down".into()),
                        'b' => return Some("alt+left".into()),
                        'f' => return Some("alt+right".into()),
                        'B' if shift => return Some("alt+left".into()),
                        'F' if shift => return Some("alt+right".into()),
                        _ => {}
                    }
                }
                let prefix = if shift || c.is_ascii_uppercase() {
                    "shift+alt+"
                } else {
                    "alt+"
                };
                return Some(format!("{prefix}{}", c.to_ascii_lowercase()));
            }
            if c == '\r' || c == '\n' {
                if shift {
                    return Some("shift+enter".into());
                }
                return Some("enter".into());
            }
            if c == '\t' {
                return Some(if shift {
                    "shift+tab".into()
                } else {
                    "tab".into()
                });
            }
            if c == ' ' {
                if shift {
                    return Some("shift+space".into());
                }
                return Some("space".into());
            }
            return Some(c.to_string());
        }
        KeyCode::Enter => {
            if super_key {
                let mut s = String::new();
                if shift {
                    s.push_str("shift+");
                }
                if alt {
                    s.push_str("alt+");
                }
                s.push_str("super+enter");
                return Some(s);
            }
            if alt {
                "alt+enter"
            } else if shift {
                "shift+enter"
            } else {
                "enter"
            }
        }
        KeyCode::Tab => {
            if super_key {
                return Some(if shift {
                    "shift+super+tab".into()
                } else {
                    "super+tab".into()
                });
            }
            if shift {
                "shift+tab"
            } else {
                "tab"
            }
        }
        KeyCode::Backspace => {
            if super_key {
                return Some(match (ctrl, alt) {
                    (true, true) => "ctrl+alt+super+backspace".into(),
                    (true, false) => "ctrl+super+backspace".into(),
                    (false, true) => "alt+super+backspace".into(),
                    (false, false) => "super+backspace".into(),
                });
            }
            if alt {
                "alt+backspace"
            } else if ctrl {
                // ctrl+backspace: TS maps raw 0x08 to backspace except Windows Terminal.
                return Some("ctrl+backspace".into());
            } else {
                "backspace"
            }
        }
        KeyCode::Esc => {
            if super_key {
                return Some("super+escape".into());
            }
            "escape"
        }
        KeyCode::Left => return Some(modified_name("left", ctrl, alt, shift, super_key)),
        KeyCode::Right => return Some(modified_name("right", ctrl, alt, shift, super_key)),
        KeyCode::Up => return Some(modified_name("up", ctrl, alt, shift, super_key)),
        KeyCode::Down => return Some(modified_name("down", ctrl, alt, shift, super_key)),
        KeyCode::Home => return Some(modified_name("home", ctrl, alt, shift, super_key)),
        KeyCode::End => return Some(modified_name("end", ctrl, alt, shift, super_key)),
        KeyCode::PageUp => return Some(modified_name("pageUp", ctrl, alt, shift, super_key)),
        KeyCode::PageDown => return Some(modified_name("pageDown", ctrl, alt, shift, super_key)),
        KeyCode::Delete => return Some(modified_name("delete", ctrl, alt, shift, super_key)),
        KeyCode::Insert => return Some(modified_name("insert", ctrl, alt, shift, super_key)),
        KeyCode::F(n) => return Some(modified_name(&format!("f{n}"), ctrl, alt, shift, super_key)),
        KeyCode::BackTab => {
            if super_key {
                return Some(if alt {
                    "shift+alt+super+tab".into()
                } else {
                    "shift+super+tab".into()
                });
            }
            if alt {
                return Some("shift+alt+tab".into());
            }
            return Some("shift+tab".into());
        }
        KeyCode::Null
        | KeyCode::CapsLock
        | KeyCode::ScrollLock
        | KeyCode::NumLock
        | KeyCode::PrintScreen
        | KeyCode::Pause
        | KeyCode::Menu
        | KeyCode::KeypadBegin
        | KeyCode::Modifier(_)
        | KeyCode::Media(_) => {
            return None;
        }
    };
    Some(base.to_string())
}

fn ctrl_char_id(c: char, alt: bool, shift: bool, super_key: bool) -> String {
    let lower = c.to_ascii_lowercase();
    let shifted = shift || c.is_ascii_uppercase();
    let super_prefix = if super_key { "super+" } else { "" };
    if shifted {
        return if alt {
            format!("shift+ctrl+alt+{super_prefix}{lower}")
        } else {
            format!("shift+ctrl+{super_prefix}{lower}")
        };
    }
    if !alt && lower == 'j' {
        return if super_key {
            if crate::enhanced_keys::kitty_active() {
                "shift+super+enter".to_string()
            } else {
                "super+enter".to_string()
            }
        } else if crate::enhanced_keys::kitty_active() {
            "shift+enter".to_string()
        } else {
            "enter".to_string()
        };
    }
    if alt {
        return format!("ctrl+alt+{super_prefix}{lower}");
    }
    if !crate::enhanced_keys::kitty_active() {
        match lower {
            '4' => return "ctrl+\\".to_string(),
            '5' => return "ctrl+]".to_string(),
            '7' => return "ctrl+-".to_string(),
            _ => {}
        }
    }
    format!("ctrl+{super_prefix}{lower}")
}

fn modified_name(name: &str, ctrl: bool, alt: bool, shift: bool, super_key: bool) -> String {
    let mut s = String::new();
    if shift {
        s.push_str("shift+");
    }
    if ctrl {
        s.push_str("ctrl+");
    }
    if alt {
        s.push_str("alt+");
    }
    if super_key {
        s.push_str("super+");
    }
    s.push_str(name);
    s
}

#[must_use]
pub fn split_repeated(data: &[KeyId], keybinding_id: &str) -> Option<Vec<KeyId>> {
    let hits: Vec<KeyId> = data
        .iter()
        .filter(|k| k.as_str() == keybinding_id)
        .cloned()
        .collect();
    if hits.len() > 1 {
        Some(hits)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn shifted_printables_map_to_the_produced_character() {
        // (produced char, the CSI-u alternate form a kitty terminal sends): shift+1
        // `CSI 49:33;2u`, shift+/ `CSI 47:63;2u`, shift+' `CSI 39:34;2u`, shift+=
        // `CSI 61:43;2u`, shift+; `CSI 59:58;2u`.
        let range = [
            ('!', "49:33"),
            ('?', "47:63"),
            ('"', "39:34"),
            ('+', "61:43"),
            (':', "59:58"),
        ];
        for (produced, sequence) in range {
            let event = KeyEvent::new(KeyCode::Char(produced), KeyModifiers::NONE);
            let id = key_event_to_id(&event);
            assert_eq!(
                id.as_deref(),
                Some(produced.to_string().as_str()),
                "shifted range item `{sequence}`"
            );
        }
    }

    #[test]
    fn shift_modified_base_key_keeps_the_base_character() {
        let event = KeyEvent::new(KeyCode::Char('='), KeyModifiers::SHIFT);
        assert_eq!(key_event_to_id(&event).as_deref(), Some("="));
    }

    #[test]
    fn editor_inserts_the_full_shifted_range() {
        let mut editor = crate::editor::Editor::new();
        for (produced, _) in [
            ('+', "61:43"),
            ('!', "49:33"),
            ('?', "47:63"),
            ('"', "39:34"),
            (':', "59:58"),
        ] {
            let event = KeyEvent::new(KeyCode::Char(produced), KeyModifiers::NONE);
            let Some(id) = key_event_to_id(&event) else {
                panic!("shifted key {produced:?} dropped at the id layer");
            };
            editor.handle_input(&id);
        }
        assert_eq!(editor.get_text(), "+!?\":");
    }

    #[test]
    fn kitty_repeats_press_and_releases_are_dropped() {
        let press = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        let repeat = KeyEvent::new_with_kind(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            ct::KeyEventKind::Repeat,
        );
        let release = KeyEvent::new_with_kind(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            ct::KeyEventKind::Release,
        );
        assert_eq!(key_event_to_id(&press).as_deref(), Some("a"));
        assert_eq!(key_event_to_id(&repeat).as_deref(), Some("a"));
        assert_eq!(key_event_to_id(&release), None);
        let up_release =
            KeyEvent::new_with_kind(KeyCode::Up, KeyModifiers::NONE, ct::KeyEventKind::Release);
        let delete_release = KeyEvent::new_with_kind(
            KeyCode::Delete,
            KeyModifiers::NONE,
            ct::KeyEventKind::Release,
        );
        assert_eq!(key_event_to_id(&up_release), None);
        assert_eq!(key_event_to_id(&delete_release), None);
    }

    #[test]
    fn shift_ctrl_and_alt_letters_report_the_shifted_identity() {
        // `CSI 111:79;5u` (alternate form): SHIFT consumed by crossterm.
        let alternate = KeyEvent::new(KeyCode::Char('O'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_id(&alternate).as_deref(), Some("shift+ctrl+o"));
        let plain = KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_eq!(key_event_to_id(&plain).as_deref(), Some("shift+ctrl+o"));
        let alt_shift = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::ALT | KeyModifiers::SHIFT);
        assert_eq!(key_event_to_id(&alt_shift).as_deref(), Some("shift+alt+o"));
        let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_id(&ctrl_o).as_deref(), Some("ctrl+o"));
        let esc_a = KeyEvent::new(KeyCode::Char('A'), KeyModifiers::ALT | KeyModifiers::SHIFT);
        assert_eq!(key_event_to_id(&esc_a).as_deref(), Some("shift+alt+a"));
    }

    #[test]
    fn legacy_control_byte_complement_keeps_the_literal_ids() {
        let _guard = crate::enhanced_keys::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::enhanced_keys::set_kitty_active_for_tests(false);
        let ctrl_bracket = KeyEvent::new(KeyCode::Char('5'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_id(&ctrl_bracket).as_deref(), Some("ctrl+]"));
        let ctrl_underscore = KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_id(&ctrl_underscore).as_deref(), Some("ctrl+-"));
        let ctrl_backslash = KeyEvent::new(KeyCode::Char('4'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_id(&ctrl_backslash).as_deref(), Some("ctrl+\\"));
        // Under the kitty protocol the same event is the real ctrl+digit (`CSI 53;5u`),
        // which TS leaves on the digit id.
        crate::enhanced_keys::set_kitty_active_for_tests(true);
        assert_eq!(key_event_to_id(&ctrl_bracket).as_deref(), Some("ctrl+5"));
        crate::enhanced_keys::set_kitty_active_for_tests(false);
    }

    #[test]
    fn raw_lf_maps_by_kitty_mode() {
        let _guard = crate::enhanced_keys::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ctrl_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
        crate::enhanced_keys::set_kitty_active_for_tests(true);
        assert_eq!(key_event_to_id(&ctrl_j).as_deref(), Some("shift+enter"));
        crate::enhanced_keys::set_kitty_active_for_tests(false);
        assert_eq!(key_event_to_id(&ctrl_j).as_deref(), Some("enter"));
        let ctrl_alt_j = KeyEvent::new(
            KeyCode::Char('j'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert_eq!(key_event_to_id(&ctrl_alt_j).as_deref(), Some("ctrl+alt+j"));
    }

    #[test]
    fn shift_modified_enter_maps_to_the_newline_id() {
        let shift_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(
            key_event_to_id(&shift_enter).as_deref(),
            Some("shift+enter")
        );
        let kb = crate::keybindings::KeybindingsManager::new();
        assert!(kb.matches("shift+enter", "tui.input.newLine"));
        assert!(!kb.matches("shift+enter", "tui.input.submit"));
    }

    #[test]
    fn super_modified_special_keys_keep_their_identity() {
        let _guard = crate::enhanced_keys::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::enhanced_keys::set_kitty_active_for_tests(false);
        let cases = [
            (KeyCode::Enter, KeyModifiers::SUPER, "super+enter"),
            (
                KeyCode::Enter,
                KeyModifiers::SUPER | KeyModifiers::SHIFT,
                "shift+super+enter",
            ),
            (KeyCode::Backspace, KeyModifiers::SUPER, "super+backspace"),
            (
                KeyCode::Backspace,
                KeyModifiers::SUPER | KeyModifiers::CONTROL,
                "ctrl+super+backspace",
            ),
            (KeyCode::Tab, KeyModifiers::SUPER, "super+tab"),
            (KeyCode::Esc, KeyModifiers::SUPER, "super+escape"),
            (KeyCode::BackTab, KeyModifiers::SUPER, "shift+super+tab"),
            (
                KeyCode::Char('j'),
                KeyModifiers::CONTROL | KeyModifiers::SUPER,
                "super+enter",
            ),
        ];
        for (code, modifiers, expected) in cases {
            let event = KeyEvent::new(code, modifiers);
            assert_eq!(key_event_to_id(&event).as_deref(), Some(expected));
        }
        let kb = crate::keybindings::KeybindingsManager::new();
        for id in ["super+enter", "shift+super+enter", "super+backspace"] {
            assert!(
                !kb.matches(id, "tui.input.submit"),
                "{id} must not submit the prompt"
            );
            assert!(
                !kb.matches(id, "tui.editor.deleteCharBackward"),
                "{id} must not delete"
            );
            assert!(
                !kb.matches(id, "app.input.clear"),
                "{id} must not trigger the escape ladder"
            );
        }
    }

    #[test]
    fn backtab_reports_shift_tab() {
        let backtab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE);
        assert_eq!(key_event_to_id(&backtab).as_deref(), Some("shift+tab"));
    }

    #[test]
    fn rxvt_alt_arrow_folds_map_to_arrows_outside_kitty() {
        let _guard = crate::enhanced_keys::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::enhanced_keys::set_kitty_active_for_tests(false);
        let alt = |c: char, shift: bool| {
            let mut modifiers = KeyModifiers::ALT;
            if shift {
                modifiers |= KeyModifiers::SHIFT;
            }
            KeyEvent::new(KeyCode::Char(c), modifiers)
        };
        assert_eq!(key_event_to_id(&alt('p', false)).as_deref(), Some("alt+up"));
        assert_eq!(
            key_event_to_id(&alt('n', false)).as_deref(),
            Some("alt+down")
        );
        assert_eq!(
            key_event_to_id(&alt('b', false)).as_deref(),
            Some("alt+left")
        );
        assert_eq!(
            key_event_to_id(&alt('f', false)).as_deref(),
            Some("alt+right")
        );
        assert_eq!(
            key_event_to_id(&alt('B', true)).as_deref(),
            Some("alt+left")
        );
        assert_eq!(
            key_event_to_id(&alt('F', true)).as_deref(),
            Some("alt+right")
        );
        assert_eq!(
            key_event_to_id(&alt('D', true)).as_deref(),
            Some("shift+alt+d")
        );

        crate::enhanced_keys::set_kitty_active_for_tests(true);
        // Under the kitty protocol the same events are the real combos.
        assert_eq!(key_event_to_id(&alt('p', false)).as_deref(), Some("alt+p"));
        assert_eq!(
            key_event_to_id(&alt('B', true)).as_deref(),
            Some("shift+alt+b")
        );
        crate::enhanced_keys::set_kitty_active_for_tests(false);
    }

    #[test]
    fn backtab_keeps_the_alt_identity() {
        let plain = KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE);
        let wrapped = KeyEvent::new(KeyCode::BackTab, KeyModifiers::ALT);
        assert_eq!(key_event_to_id(&plain).as_deref(), Some("shift+tab"));
        assert_eq!(key_event_to_id(&wrapped).as_deref(), Some("shift+alt+tab"));
    }

    #[test]
    fn super_modified_keys_decode_to_super_ids() {
        let cases = [
            (
                KeyCode::Char('z'),
                KeyModifiers::SUPER,
                "super+z",
                "Cmd+Z undo",
            ),
            (
                // A kitty terminal reports Cmd+Shift+Z through the shifted alternate: crossterm
                // resolves it to Char('Z') with SHIFT cleared, so the id carries the shift.
                KeyCode::Char('Z'),
                KeyModifiers::SUPER,
                "shift+super+z",
                "Cmd+Shift+Z redo family",
            ),
            (
                KeyCode::Left,
                KeyModifiers::SUPER,
                "super+left",
                "Cmd+Left line start",
            ),
            (
                KeyCode::Up,
                KeyModifiers::SUPER,
                "super+up",
                "Cmd+Up doc start",
            ),
            (
                KeyCode::Home,
                KeyModifiers::CONTROL,
                "ctrl+home",
                "Ctrl+Home doc start",
            ),
            (
                KeyCode::Home,
                KeyModifiers::SUPER,
                "super+home",
                "Cmd+Home doc start",
            ),
            (
                KeyCode::End,
                KeyModifiers::SUPER,
                "super+end",
                "Cmd+End doc end",
            ),
            (
                KeyCode::Down,
                KeyModifiers::SUPER | KeyModifiers::SHIFT,
                "shift+super+down",
                "Cmd+Shift+Down select to doc end",
            ),
        ];
        for (code, modifiers, expected, what) in cases {
            let event = KeyEvent::new(code, modifiers);
            assert_eq!(key_event_to_id(&event).as_deref(), Some(expected), "{what}");
        }
        let kb = crate::keybindings::KeybindingsManager::new();
        assert!(kb.matches("super+z", "tui.editor.undo"));
        assert!(kb.matches("ctrl+shift+z", "tui.editor.redo"));
        assert!(kb.matches("shift+super+z", "tui.editor.redo"));
        assert!(!kb.matches("shift+ctrl+super+z", "tui.editor.redo"));
        assert!(kb.matches("super+a", "tui.editor.selectAll"));
        assert!(kb.matches("super+left", "tui.editor.cursorLineStart"));
        assert!(kb.matches("super+right", "tui.editor.cursorLineEnd"));
        assert!(kb.matches("super+up", "tui.editor.cursorDocStart"));
        assert!(kb.matches("super+down", "tui.editor.cursorDocEnd"));
        assert!(kb.matches("super+home", "tui.editor.cursorDocStart"));
        assert!(kb.matches("super+end", "tui.editor.cursorDocEnd"));
        assert!(kb.matches("home", "tui.select.top"));
        assert!(kb.matches("ctrl+home", "tui.select.top"));
        assert!(kb.matches("end", "tui.select.bottom"));
        assert!(kb.matches("super+down", "tui.select.bottom"));
        assert!(kb.matches("home", "tui.editor.cursorLineStart"));
        assert!(kb.matches("ctrl+up", "tui.editor.cursorParagraphUp"));
        assert!(kb.matches("ctrl+down", "tui.editor.cursorParagraphDown"));
        assert!(kb.matches("shift+super+down", "tui.editor.selectDocEnd"));
        assert!(kb.matches("super+x", "tui.editor.cutSelection"));
        assert!(kb.matches("super+c", "tui.editor.copySelection"));
        assert!(kb.matches("shift+left", "tui.editor.selectLeft"));
        assert!(kb.matches("shift+up", "tui.editor.selectUp"));
        assert!(kb.matches("shift+ctrl+left", "tui.editor.selectWordLeft"));
        assert!(kb.matches("shift+home", "tui.editor.selectLineStart"));
        assert!(kb.matches("shift+ctrl+home", "tui.editor.selectDocStart"));
    }
}
