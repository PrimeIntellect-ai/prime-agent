use crate::width::{is_whitespace_char, str_width};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutLine {
    pub text: String,
    pub has_cursor: bool,
    pub cursor_pos: usize,
    pub source_line: usize,
    pub source_start: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualLine {
    pub logical_line: usize,
    pub start_col: usize,
    pub length: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextChunk {
    pub text: String,
    pub start_index: usize,
    pub end_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub segment: String,
    pub index: usize,
}

pub(crate) fn graphemes(text: &str) -> Vec<Segment> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut index = 0usize;
    text.graphemes(true)
        .map(|g| {
            let seg = Segment {
                segment: g.to_string(),
                index,
            };
            index += g.chars().count();
            seg
        })
        .collect()
}

fn is_paste_marker(seg: &str) -> bool {
    if !seg.starts_with("[paste #") || !seg.ends_with(']') {
        return false;
    }
    let body = &seg[8..seg.len() - 1];
    let Some((num, rest)) = body.split_once(' ') else {
        return rest_is_empty(body);
    };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let rest = rest.strip_prefix('+').unwrap_or(rest);
    match rest.split_once(' ') {
        Some((n, "lines")) => !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()),
        Some((n, "chars")) => !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()),
        _ => false,
    }
}

fn rest_is_empty(body: &str) -> bool {
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit())
}

fn is_image_marker(seg: &str) -> bool {
    if !seg.starts_with("[image #") || !seg.ends_with(']') {
        return false;
    }
    let body = &seg[8..seg.len() - 1];
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit())
}

#[must_use]
pub fn is_atomic_marker(seg: &str) -> bool {
    seg.len() >= 10 && (is_paste_marker(seg) || is_image_marker(seg))
}

pub(crate) fn parse_paste_marker(s: &str) -> Option<(usize, usize)> {
    let rest = s.strip_prefix("[paste #")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let id: usize = rest[..digits].parse().ok()?;
    let bare = "[paste #".len() + digits + 1;
    if rest[digits..].starts_with(']') {
        return Some((id, bare));
    }
    let suffix = rest[digits..].strip_prefix(' ')?;
    let suffix_len = if let Some(tail) = suffix.strip_prefix('+') {
        let n = tail.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 || !tail[n..].starts_with(" lines]") {
            return None;
        }
        2 + n + " lines]".len()
    } else {
        let n = suffix.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 || !suffix[n..].starts_with(" chars]") {
            return None;
        }
        1 + n + " chars]".len()
    };
    Some((id, "[paste #".len() + digits + suffix_len))
}

pub(crate) fn segment_with_markers(
    text: &str,
    valid_paste_ids: &dyn Fn(usize) -> bool,
) -> Vec<Segment> {
    let has_paste = text.contains("[paste #");
    let has_image = text.contains("[image #");
    let base = graphemes(text);
    if !has_paste && !has_image {
        return base;
    }

    let mut markers: Vec<MarkerSpan> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < text.len() {
        if bytes[i] == b'[' {
            let rest = &text[i..];
            if let Some((id, len)) = parse_paste_marker(rest) {
                if has_paste && valid_paste_ids(id) {
                    markers.push(marker_span(text, i, len));
                }
                i += len;
                continue;
            }
            if let Some(len) = parse_image_marker(rest) {
                if has_image {
                    markers.push(marker_span(text, i, len));
                }
                i += len;
                continue;
            }
        }
        i += 1;
    }
    if markers.is_empty() {
        return base;
    }

    let mut result: Vec<Segment> = Vec::new();
    let mut marker_idx = 0usize;
    for seg in base {
        while marker_idx < markers.len() && markers[marker_idx].char.1 <= seg.index {
            marker_idx += 1;
        }
        let in_marker = marker_idx < markers.len()
            && seg.index >= markers[marker_idx].char.0
            && seg.index < markers[marker_idx].char.1;
        if in_marker {
            if seg.index == markers[marker_idx].char.0 {
                let (start, end) = markers[marker_idx].byte;
                result.push(Segment {
                    segment: text[start..end].to_string(),
                    index: markers[marker_idx].char.0,
                });
            }
        } else {
            result.push(seg);
        }
    }
    result
}

fn parse_image_marker(s: &str) -> Option<usize> {
    let rest = s.strip_prefix("[image #")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || !rest[digits..].starts_with(']') {
        return None;
    }
    Some("[image #".len() + digits + 1)
}

struct MarkerSpan {
    byte: (usize, usize),
    char: (usize, usize),
}

fn marker_span(text: &str, start: usize, len: usize) -> MarkerSpan {
    let end = start + len;
    MarkerSpan {
        byte: (start, end),
        char: (char_offset(text, start), char_offset(text, end)),
    }
}

fn char_offset(text: &str, byte: usize) -> usize {
    text.char_indices().take_while(|(b, _)| *b < byte).count()
}

pub fn word_wrap_line(
    line: &str,
    max_width: usize,
    segments: Option<Vec<Segment>>,
) -> Vec<TextChunk> {
    if line.is_empty() || max_width == 0 {
        return vec![TextChunk {
            text: String::new(),
            start_index: 0,
            end_index: 0,
        }];
    }
    if str_width(line) <= max_width {
        return vec![TextChunk {
            text: line.to_string(),
            start_index: 0,
            end_index: line.chars().count(),
        }];
    }
    let segments = segments.unwrap_or_else(|| graphemes(line));
    let mut seg_bytes = Vec::with_capacity(segments.len() + 1);
    let mut byte = 0usize;
    for seg in &segments {
        seg_bytes.push(byte);
        byte += seg.segment.len();
    }
    seg_bytes.push(byte);
    let mut chunks: Vec<TextChunk> = Vec::new();
    let mut current_width = 0usize;
    let mut chunk_start = 0usize;
    let mut chunk_start_byte = 0usize;
    let mut wrap_opp_index: isize = -1;
    let mut wrap_opp_width = 0usize;
    let mut wrap_opp_byte = 0usize;

    for i in 0..segments.len() {
        let seg = &segments[i];
        let grapheme = &seg.segment;
        let g_width = str_width(grapheme);
        let char_index = seg.index;
        let byte_index = seg_bytes[i];
        let is_ws = !is_atomic_marker(grapheme)
            && grapheme.chars().all(is_whitespace_char)
            && !grapheme.is_empty();

        if current_width + g_width > max_width {
            if wrap_opp_index >= 0 && current_width - wrap_opp_width + g_width <= max_width {
                let opp = wrap_opp_index as usize;
                chunks.push(TextChunk {
                    text: line[chunk_start_byte..wrap_opp_byte].to_string(),
                    start_index: chunk_start,
                    end_index: opp,
                });
                chunk_start = opp;
                chunk_start_byte = wrap_opp_byte;
                current_width -= wrap_opp_width;
            } else if chunk_start < char_index {
                chunks.push(TextChunk {
                    text: line[chunk_start_byte..byte_index].to_string(),
                    start_index: chunk_start,
                    end_index: char_index,
                });
                chunk_start = char_index;
                chunk_start_byte = byte_index;
                current_width = 0;
            }
            wrap_opp_index = -1;
        }

        if g_width > max_width {
            let sub_chunks = if graphemes(grapheme).len() == 1 {
                vec![TextChunk {
                    text: grapheme.clone(),
                    start_index: 0,
                    end_index: grapheme.chars().count(),
                }]
            } else {
                word_wrap_line(grapheme, max_width, None)
            };
            let mut sub_byte = byte_index;
            for sc in &sub_chunks[..sub_chunks.len() - 1] {
                chunks.push(TextChunk {
                    text: sc.text.clone(),
                    start_index: char_index + sc.start_index,
                    end_index: char_index + sc.end_index,
                });
                sub_byte += sc.text.len();
            }
            let last = &sub_chunks[sub_chunks.len() - 1];
            chunk_start = char_index + last.start_index;
            chunk_start_byte = sub_byte;
            current_width = str_width(&last.text);
            wrap_opp_index = -1;
            continue;
        }

        current_width += g_width;

        let next = segments.get(i + 1);
        let next_starts_word = next.is_some_and(|n| {
            is_atomic_marker(&n.segment) || n.segment.chars().any(|c| !is_whitespace_char(c))
        });
        if is_ws && next_starts_word {
            if let Some(next) = next {
                wrap_opp_index = next.index as isize;
                wrap_opp_width = current_width;
                wrap_opp_byte = seg_bytes[i + 1];
            }
        }
    }

    chunks.push(TextChunk {
        text: line[chunk_start_byte..].to_string(),
        start_index: chunk_start,
        end_index: line.chars().count(),
    });
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_wrap_chunks() {
        let chunks = word_wrap_line("hello world this wraps", 10, None);
        for c in &chunks {
            assert!(str_width(&c.text) <= 10, "chunk too wide: {:?}", c.text);
        }
        let joined: String = chunks.iter().map(|c| c.text.clone()).collect::<String>();
        assert_eq!(joined, "hello world this wraps");
    }

    #[test]
    fn cjk_wider_than_editor_does_not_panic() {
        let line = "你好世界，这是一段很长的中文文本，超过了编辑器的宽度，会触发换行逻辑。";
        let chunks = word_wrap_line(line, 10, None);
        let joined: String = chunks.iter().map(|c| c.text.clone()).collect();
        assert_eq!(joined, line);
        for c in &chunks {
            assert!(str_width(&c.text) <= 10, "chunk too wide: {:?}", c.text);
        }
    }

    #[test]
    fn oversized_lone_grapheme_wraps_without_recursion() {
        let chunks = word_wrap_line("你", 1, None);
        assert_eq!(
            chunks,
            vec![TextChunk {
                text: "你".into(),
                start_index: 0,
                end_index: 1
            }]
        );
        let mixed = word_wrap_line("a你b", 1, None);
        assert_eq!(
            mixed,
            vec![
                TextChunk {
                    text: "a".into(),
                    start_index: 0,
                    end_index: 1
                },
                TextChunk {
                    text: "你".into(),
                    start_index: 1,
                    end_index: 2
                },
                TextChunk {
                    text: "b".into(),
                    start_index: 2,
                    end_index: 3
                },
            ]
        );
        let marker = "[image #12]";
        let chunks = word_wrap_line(
            marker,
            8,
            Some(vec![Segment {
                segment: marker.to_string(),
                index: 0,
            }]),
        );
        assert_eq!(
            chunks,
            vec![
                TextChunk {
                    text: "[image ".into(),
                    start_index: 0,
                    end_index: 7
                },
                TextChunk {
                    text: "#12]".into(),
                    start_index: 7,
                    end_index: 11
                },
            ]
        );
    }

    fn assert_wraps_back_to_source(line: &str, max_width: usize) -> Vec<TextChunk> {
        let chunks = word_wrap_line(line, max_width, None);
        let joined: String = chunks.iter().map(|c| c.text.clone()).collect();
        assert_eq!(
            joined, line,
            "chunks must concatenate to the source line (width {max_width})"
        );
        for c in &chunks {
            assert!(
                str_width(&c.text) <= max_width,
                "chunk too wide ({:?}, width {} > {max_width})",
                c.text,
                str_width(&c.text)
            );
        }
        let line_chars = line.chars().count();
        for c in &chunks {
            assert!(c.start_index <= c.end_index);
            assert!(c.end_index <= line_chars);
            assert_eq!(
                c.text,
                line.chars()
                    .skip(c.start_index)
                    .take(c.end_index - c.start_index)
                    .collect::<String>(),
                "chunk bounds must be char offsets"
            );
        }
        chunks
    }

    #[test]
    fn wide_and_zero_width_graphemes_wrap() {
        assert_wraps_back_to_source("日本語 テキスト は 長い 長い 長い", 6);
        assert_wraps_back_to_source("hello 안녕하세요 world 안녕", 7);
        assert_wraps_back_to_source("word 👨‍👩‍👧‍👦 word 🇯🇵 end", 3);
        assert_wraps_back_to_source("cafe\u{301} cafe\u{301} cafe\u{301} tail", 4);
        assert_wraps_back_to_source("カ\u{ff9e}キ\u{ff9e}ク\u{ff9e}ケ\u{ff9e}", 3);
        let chunks = assert_wraps_back_to_source("👨‍👩‍👧‍👦👨‍👩‍👧‍👦👨‍👩‍👧‍👦", 5);
        assert!(chunks.len() >= 2);
        assert_wraps_back_to_source("aaaaaaaaaa\u{200d}bbbbbbbbbb ccc", 5);
    }

    #[test]
    fn wrap_indices_track_char_offsets_for_cjk() {
        let line = "ab你好 cd";
        let chunks = word_wrap_line(line, 4, None);
        let joined: String = chunks.iter().map(|c| c.text.clone()).collect();
        assert_eq!(joined, line);
        let mut expected_start = 0usize;
        for c in &chunks {
            assert_eq!(c.start_index, expected_start);
            expected_start = c.end_index;
        }
        assert_eq!(expected_start, line.chars().count());
    }

    #[test]
    fn marker_segmentation_with_non_ascii_prefix() {
        let segs = segment_with_markers("前[paste #1 +2 lines]后", &|_| true);
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].segment, "前");
        assert_eq!(segs[0].index, 0);
        assert_eq!(segs[1].segment, "[paste #1 +2 lines]");
        assert_eq!(segs[1].index, 1);
        assert_eq!(segs[2].segment, "后");
        assert_eq!(segs[2].index, 20);

        let line = "(prefix)[image #1](suffix)";
        let chunks = assert_wraps_back_to_source(line, 6);
        assert!(chunks.len() > 1);
    }

    #[test]
    fn fuzz_mixed_width_wrap() {
        let alphabets: [&str; 8] = [
            "ab cd ef gh ",
            "あいうえお、",
            "한국어 텍스트",
            "🎉🎊✨",
            "👨‍👩‍👧‍👦🇺🇸",
            "e\u{301}\u{302}x y\u{301}z ",
            "\u{200b}\u{feff} zw\u{200d}",
            "\r\n ",
        ];
        let mut seed: u64 = 0x2f7f_e921_8843_1a55;
        let mut rng = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        for _case in 0..600 {
            let len = (rng() % 40 + 1) as usize;
            let mut line = String::new();
            for _ in 0..len {
                let alphabet = alphabets[(rng() % alphabets.len() as u64) as usize];
                let bytes = alphabet.as_bytes();
                let cut = (rng() as usize) % bytes.len();
                let next_boundary = alphabet
                    .char_indices()
                    .map(|(b, _)| b)
                    .find(|b| b > &cut)
                    .unwrap_or(alphabet.len());
                line.push_str(&alphabet[..next_boundary]);
            }
            for width in 2..=12 {
                assert_wraps_back_to_source(&line, width);
            }
            let segments = segment_with_markers(&line, &|_| false);
            let chunks = word_wrap_line(&line, 5, Some(segments));
            let joined: String = chunks.iter().map(|c| c.text.clone()).collect();
            assert_eq!(joined, line);
            for c in &chunks {
                assert!(str_width(&c.text) <= 5, "chunk too wide: {:?}", c.text);
            }
        }
    }

    type WrapCase<'a> = (&'a str, usize, Vec<(&'a str, usize, usize)>);

    #[test]
    fn word_wrap_matches_ts_golden_corpus() {
        let cases: Vec<WrapCase> = vec![
            (
                "你好世界，这是一段很长的中文文本，会触发换行逻辑。",
                10,
                vec![
                    ("你好世界，", 0, 5),
                    ("这是一段很", 5, 10),
                    ("长的中文文", 10, 15),
                    ("本，会触发", 15, 20),
                    ("换行逻辑。", 20, 25),
                ],
            ),
            (
                "日本語 テキスト は 長い 長い 長い",
                6,
                vec![
                    ("日本語", 0, 3),
                    (" ", 3, 4),
                    ("テキス", 4, 7),
                    ("ト は ", 7, 11),
                    ("長い ", 11, 14),
                    ("長い ", 14, 17),
                    ("長い", 17, 19),
                ],
            ),
            (
                "hello 안녕하세요 world 안녕",
                7,
                vec![
                    ("hello ", 0, 6),
                    ("안녕하", 6, 9),
                    ("세요 ", 9, 12),
                    ("world ", 12, 18),
                    ("안녕", 18, 20),
                ],
            ),
            (
                "word 👨‍👩‍👧‍👦 word 🇯🇵 end",
                3,
                vec![
                    ("wor", 0, 3),
                    ("d ", 3, 5),
                    ("👨‍👩‍👧‍👦 ", 5, 13),
                    ("wor", 13, 16),
                    ("d ", 16, 18),
                    ("🇯🇵 ", 18, 21),
                    ("end", 21, 24),
                ],
            ),
            (
                "café café café tail",
                4,
                vec![
                    ("café", 0, 4),
                    (" ", 4, 5),
                    ("café", 5, 9),
                    (" ", 9, 10),
                    ("café", 10, 14),
                    (" ", 14, 15),
                    ("tail", 15, 19),
                ],
            ),
            (
                "カﾞキﾞクﾞケﾞ",
                3,
                vec![("カﾞ", 0, 2), ("キﾞ", 2, 4), ("クﾞ", 4, 6), ("ケﾞ", 6, 8)],
            ),
            (
                "aaaaaaaaaa‍bbbbbbbbbb ccc",
                5,
                vec![
                    ("aaaaa", 0, 5),
                    ("aaaaa‍", 5, 11),
                    ("bbbbb", 11, 16),
                    ("bbbbb", 16, 21),
                    (" ccc", 21, 25),
                ],
            ),
            (
                "ab你好 cd",
                4,
                vec![("ab你", 0, 3), ("好 ", 3, 5), ("cd", 5, 7)],
            ),
            (
                "(prefix)[image #1](suffix)",
                6,
                vec![
                    ("(prefi", 0, 6),
                    ("x)[ima", 6, 12),
                    ("ge ", 12, 15),
                    ("#1](su", 15, 21),
                    ("ffix)", 21, 26),
                ],
            ),
            (
                "前[paste #1 +2 lines]后",
                6,
                vec![
                    ("前[pas", 0, 5),
                    ("te #1 ", 5, 11),
                    ("+2 ", 11, 14),
                    ("lines]", 14, 20),
                    ("后", 20, 21),
                ],
            ),
            (
                "plain ascii wrapping sanity check",
                8,
                vec![
                    ("plain ", 0, 6),
                    ("ascii ", 6, 12),
                    ("wrapping", 12, 20),
                    (" sanity ", 20, 28),
                    ("check", 28, 33),
                ],
            ),
        ];
        for (line, max_width, expected) in cases {
            let chunks = word_wrap_line(line, max_width, None);
            let got: Vec<(&str, usize, usize)> = chunks
                .iter()
                .map(|c| (c.text.as_str(), c.start_index, c.end_index))
                .collect();
            assert_eq!(
                got, expected,
                "wrap mismatch for {line:?} at width {max_width}"
            );
        }
    }

    #[test]
    fn marker_scan_matches_the_ts_regex_grammar() {
        let segs = segment_with_markers("[paste #1 junk]", &|_| true);
        assert_eq!(segs.len(), 15, "the loose head must not be atomic");
        let segs = segment_with_markers("[image #1 junk]", &|_| true);
        assert_eq!(segs.len(), 15, "the loose image head must not be atomic");
        let segs = segment_with_markers("[[paste #1]]", &|id| id == 1);
        assert_eq!(segs[0].segment, "[");
        assert_eq!(segs[1].segment, "[paste #1]");
        assert_eq!(segs[1].index, 1);
        assert_eq!(segs[2].segment, "]");
        let segs = segment_with_markers("[[image #1]]", &|_| false);
        assert_eq!(
            segs[1].segment, "[image #1]",
            "inner image marker is atomic"
        );
        let segs = segment_with_markers("x[paste #9]y", &|id| id == 1);
        assert_eq!(segs.len(), 12, "invalid id must not be atomic");
    }
    #[test]
    fn ascii_wrap_matches_ts_golden() {
        let raw = include_str!("../../tests/fixtures/ascii-wrap-golden.json");
        let cases: Vec<serde_json::Value> = serde_json::from_str(raw).expect("fixture parses");
        assert!(cases.len() >= 100, "corpus shrank: {}", cases.len());
        for case in &cases {
            let line = case["line"].as_str().expect("line");
            let width = case["width"].as_u64().expect("width") as usize;
            let chunks = word_wrap_line(line, width, None);
            let expected: Vec<&serde_json::Value> =
                case["chunks"].as_array().expect("chunks").iter().collect();
            assert_eq!(
                chunks.len(),
                expected.len(),
                "chunk count diverges for {line:?} @ {width}"
            );
            for (got, want) in chunks.iter().zip(expected.iter()) {
                assert_eq!(
                    got.text,
                    want["text"].as_str().expect("text"),
                    "{line:?} @ {width}"
                );
                assert_eq!(
                    got.start_index,
                    want["startIndex"].as_u64().expect("start") as usize,
                    "{line:?} @ {width}"
                );
                assert_eq!(
                    got.end_index,
                    want["endIndex"].as_u64().expect("end") as usize,
                    "{line:?} @ {width}"
                );
            }
        }
    }
}
