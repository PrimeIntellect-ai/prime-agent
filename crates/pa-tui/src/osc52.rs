pub(crate) const MAX_ENCODED_LENGTH: usize = 100_000;

pub(crate) fn carries(text: &str) -> bool {
    text.len().div_ceil(3) * 4 <= MAX_ENCODED_LENGTH
}

pub(crate) fn sequence(text: &str) -> Option<String> {
    use base64::Engine;
    if !carries(text) {
        return None;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    Some(format!("\x1b]52;c;{encoded}\x07"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_texts_get_the_ts_sequence_shape() {
        assert_eq!(sequence("hello").as_deref(), Some("\x1b]52;c;aGVsbG8=\x07"));
    }

    #[test]
    fn empty_text_still_emits() {
        assert_eq!(sequence("").as_deref(), Some("\x1b]52;c;\x07"));
    }

    #[test]
    fn the_length_gate_agrees_with_the_encoded_cap() {
        let at_cap = "a".repeat(75_000);
        assert!(carries(&at_cap));
        assert!(sequence(&at_cap).is_some());
        let over = "a".repeat(75_001);
        assert!(!carries(&over));
        assert!(sequence(&over).is_none());
        for size in [0, 1, 2, 3, 6, 70_000, 74_999, 75_000, 75_001, 200_001] {
            let text = "a".repeat(size);
            assert_eq!(carries(&text), sequence(&text).is_some(), "size {size}");
        }
    }

    #[test]
    fn oversized_payloads_are_refused() {
        let big = "a".repeat(80_001);
        assert!(sequence(&big).is_none());
        let fit = "a".repeat(70_000);
        assert!(sequence(&fit).is_some());
    }
}
