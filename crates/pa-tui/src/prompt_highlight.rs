use crate::path_token;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};
use pa_types::slash_commands::{parse_slash_command, SlashCommandRegistry};
use ratatui::style::{Modifier, Style};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgTokenSpan {
    pub start: usize,
    pub end: usize,
    pub color: ThemeColor,
}

/// TS `ARG_TOKEN_PATTERN`'s `--flag` half (the `@` paths are [`path_token`]'s), or its
/// separator variant when the command line takes arguments (a bare `--` separator also
/// highlights).
fn flag_pattern(include_bare_separator: bool) -> &'static fancy_regex::Regex {
    static PLAIN: OnceLock<fancy_regex::Regex> = OnceLock::new();
    static WITH_SEPARATOR: OnceLock<fancy_regex::Regex> = OnceLock::new();
    if include_bare_separator {
        WITH_SEPARATOR.get_or_init(|| {
            fancy_regex::Regex::new(r"--[A-Za-z0-9][A-Za-z0-9-]*|--(?=\s|$)")
                .expect("flag pattern compiles")
        })
    } else {
        PLAIN.get_or_init(|| {
            fancy_regex::Regex::new(r"--[A-Za-z0-9][A-Za-z0-9-]*").expect("flag pattern compiles")
        })
    }
}

/// A flag must start at index 0 or after whitespace.
fn has_token_boundary(text: &str, byte_start: usize) -> bool {
    byte_start == 0
        || text[..byte_start]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace)
}

fn char_at_index(text: &str, byte_index: usize) -> usize {
    text[..byte_index].chars().count()
}

fn byte_at_char(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map_or(text.len(), |(byte, _)| byte)
}

pub(crate) fn char_slice(text: &str, start: usize, end: usize) -> &str {
    &text[byte_at_char(text, start)..byte_at_char(text, end)]
}

/// The token spans of `text` at or after `from_index` (char offsets): the `@` path tokens
/// (`success`; a lone `@` is no path) and the flags outside them (`mdLink`), each flag needing
/// a whitespace boundary before it.
pub fn find_arg_tokens(
    text: &str,
    from_index: usize,
    include_bare_separator: bool,
) -> Vec<ArgTokenSpan> {
    let chars: Vec<char> = text.chars().collect();
    let paths = path_token::at_tokens(&chars);
    let mut spans: Vec<ArgTokenSpan> = paths
        .iter()
        .filter(|token| token.start >= from_index && token.text != "@")
        .map(|token| ArgTokenSpan {
            start: token.start,
            end: token.end,
            color: ThemeColor::Success,
        })
        .collect();
    for result in flag_pattern(include_bare_separator).find_iter(text) {
        let Ok(m) = result else { continue };
        let start = char_at_index(text, m.start());
        if start < from_index
            || !has_token_boundary(text, m.start())
            || paths
                .iter()
                .any(|token| (token.start..token.end).contains(&start))
        {
            continue;
        }
        spans.push(ArgTokenSpan {
            start,
            end: char_at_index(text, m.end()),
            color: ThemeColor::MdLink,
        });
    }
    spans.sort_by_key(|span| span.start);
    spans
}

pub fn style_argument_tokens(
    theme: &Theme,
    text: &str,
    base: ThemeColor,
    from_index: usize,
    include_bare_separator: bool,
) -> Line {
    let mut line = Vec::new();
    let mut offset = 0usize;
    for token in find_arg_tokens(text, from_index, include_bare_separator) {
        if token.start > offset {
            line.push(theme.fg(base, char_slice(text, offset, token.start)));
        }
        line.push(theme.fg(token.color, char_slice(text, token.start, token.end)));
        offset = token.end;
    }
    if offset < text.chars().count() {
        line.push(theme.fg(base, char_slice(text, offset, text.chars().count())));
    }
    line
}

pub fn style_queued_message_preview(theme: &Theme, message: &str, label: &str) -> Line {
    let registry = SlashCommandRegistry::builtin_cached();
    let preview = crate::queued::format_queued_message_preview(message, label);
    let leading = parse_slash_command(message).filter(|(name, _)| registry.is_builtin(name));
    let Some((name, _)) = leading else {
        return style_argument_tokens(theme, &preview, ThemeColor::Dim, 0, false);
    };
    let mut line = Vec::new();
    let prefix_end = preview.chars().count() - message.chars().count();
    if prefix_end > 0 {
        line.push(theme.fg(ThemeColor::Dim, char_slice(&preview, 0, prefix_end)));
    }
    let command_end = name.chars().count() + 1;
    line.push(theme.fg(ThemeColor::Accent, char_slice(message, 0, command_end)));
    let include_bare_separator = registry.takes_argument(&name);
    line.extend(style_argument_tokens(
        theme,
        char_slice(message, command_end, message.chars().count()),
        ThemeColor::Dim,
        0,
        include_bare_separator,
    ));
    line
}

pub fn leading_slash_command(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix('/')?;
    let name_end = rest
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map_or(rest.len(), |(index, _)| index);
    if name_end == 0 {
        return None;
    }
    Some((&rest[..name_end], rest[name_end..].trim()))
}

pub fn user_message_command_span(text: &str) -> (usize, bool) {
    let registry = SlashCommandRegistry::builtin_cached();
    let Some((name, _)) = leading_slash_command(text) else {
        return (0, false);
    };
    if !registry.is_builtin(name) {
        return (0, false);
    }
    (name.chars().count() + 1, registry.takes_argument(name))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceSpan {
    pub start: usize,
    pub end: usize,
    pub color: ThemeColor,
}

pub fn slash_command_source_spans(text: &str) -> Vec<SourceSpan> {
    let registry = SlashCommandRegistry::builtin_cached();
    match leading_slash_command(text) {
        Some((name, _)) => {
            let command_end = name.chars().count() + 1;
            let mut spans = vec![SourceSpan {
                start: 0,
                end: command_end,
                color: ThemeColor::Accent,
            }];
            let include_bare_separator = registry.takes_argument(name);
            for token in find_arg_tokens(text, command_end, include_bare_separator) {
                spans.push(SourceSpan {
                    start: token.start,
                    end: token.end,
                    color: token.color,
                });
            }
            spans
        }
        None => vec![SourceSpan {
            start: 0,
            end: text.chars().count(),
            color: ThemeColor::Accent,
        }],
    }
}

const MASK_BASE_START: u32 = 0xE000;
const MASK_CAPACITY: usize = 0xF8FF - 0xE000 + 1;
const MASK_EXTRA_WIDTH: char = '\u{FF9E}';

fn is_mask_base(c: char) -> bool {
    ('\u{E000}'..='\u{F8FF}').contains(&c)
}

#[derive(Debug, Clone)]
pub struct PromptTokenMask {
    pub text: String,
    graphemes: Vec<(String, ThemeColor)>,
}

impl PromptTokenMask {
    pub fn new(source: &str, command_end: usize, include_bare_separator: bool) -> Self {
        use unicode_segmentation::UnicodeSegmentation;
        let source = source.replace('\t', "   ");
        let mut mask = PromptTokenMask {
            text: source.clone(),
            graphemes: Vec::new(),
        };
        if source
            .chars()
            .any(|c| is_mask_base(c) || c == MASK_EXTRA_WIDTH)
        {
            return mask;
        }
        let mut tokens: Vec<(usize, usize, ThemeColor)> = Vec::new();
        if command_end > 0 {
            tokens.push((0, command_end, ThemeColor::Accent));
        }
        for token in find_arg_tokens(&source, command_end, include_bare_separator) {
            tokens.push((token.start, token.end, token.color));
        }
        let total = source.chars().count();
        let mut text = String::new();
        let mut cursor = 0usize;
        for (start, end, color) in tokens {
            text.push_str(char_slice(&source, cursor, start));
            let token_text = char_slice(&source, start, end);
            for segment in token_text.graphemes(true) {
                let width = crate::width::str_width(segment);
                if width == 0 {
                    text.push_str(segment);
                    continue;
                }
                if mask.graphemes.len() == MASK_CAPACITY {
                    return PromptTokenMask {
                        text: source,
                        graphemes: Vec::new(),
                    };
                }
                let base = char::from_u32(MASK_BASE_START + mask.graphemes.len() as u32)
                    .expect("private-use range start is a char");
                text.push(base);
                text.push_str(&MASK_EXTRA_WIDTH.to_string().repeat(width - 1));
                mask.graphemes.push((segment.to_string(), color));
            }
            cursor = end;
        }
        text.push_str(char_slice(&source, cursor, total));
        mask.text = text;
        mask
    }

    fn grapheme_at(&self, base: char) -> Option<&(String, ThemeColor)> {
        let index = base as u32 - MASK_BASE_START;
        self.graphemes.get(index as usize)
    }

    pub fn restore_line(&self, theme: &Theme, line: &Line) -> Line {
        let push = |out: &mut Line, content: &str, style: Style| {
            if let Some(last) = out.last_mut() {
                if last.style == style {
                    last.content.push_str(content);
                    return;
                }
            }
            out.push(Span::styled(content.to_string(), style));
        };
        let mut out: Line = Vec::new();
        for span in line {
            let mut plain = String::new();
            let mut chars = span.content.chars().peekable();
            while let Some(c) = chars.next() {
                if !is_mask_base(c) {
                    plain.push(c);
                    continue;
                }
                let mut extras = String::new();
                while chars.peek() == Some(&MASK_EXTRA_WIDTH) {
                    extras.push(chars.next().expect("peeked char"));
                }
                let Some((segment, color)) = self.grapheme_at(c) else {
                    plain.push(c);
                    plain.push_str(&extras);
                    continue;
                };
                if !plain.is_empty() {
                    push(&mut out, &std::mem::take(&mut plain), span.style);
                }
                push(&mut out, segment, span.style.patch(theme.fg_style(*color)));
            }
            if !plain.is_empty() {
                push(&mut out, &plain, span.style);
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandToken {
    pub start: usize,
    pub end: usize,
    pub name: String,
}

pub fn command_token(line: &str) -> Option<CommandToken> {
    let leading = line.chars().take_while(|c| c.is_whitespace()).count();
    let mut rest = line.chars().skip(leading);
    if rest.next()? != '/' {
        return None;
    }
    let name: String = rest.take_while(|c| !c.is_whitespace()).collect();
    if name.is_empty() {
        return None;
    }
    Some(CommandToken {
        start: leading,
        end: leading + 1 + name.chars().count(),
        name,
    })
}

pub fn editor_chunk_highlights(
    chunk: &str,
    line_spans: &[ArgTokenSpan],
    source_start: usize,
    command: Option<&CommandToken>,
    cursor_col: Option<usize>,
) -> Vec<(usize, usize, ThemeColor)> {
    let chunk_chars = chunk.chars().count();
    let range_end = source_start + chunk_chars;
    let mut out = Vec::new();
    for span in line_spans {
        if span.end <= source_start {
            continue;
        }
        if span.start >= range_end {
            break;
        }
        out.push((
            span.start.max(source_start) - source_start,
            span.end.min(range_end) - source_start,
            span.color,
        ));
    }
    if let Some(command) = command {
        if SlashCommandRegistry::builtin_cached().is_builtin(&command.name)
            && cursor_col.is_none_or(|cursor| cursor >= command.end)
        {
            out.push((command.start, command.end, ThemeColor::Accent));
        }
    }
    out
}

pub fn editor_text_spans(
    theme: &Theme,
    chunk: &str,
    highlights: &[(usize, usize, ThemeColor)],
    selection: Option<(usize, usize)>,
    cursor_col: Option<usize>,
    bg: Style,
) -> Vec<Span> {
    let chars: Vec<char> = chunk.chars().collect();
    let len = chars.len();
    let selection = selection.filter(|(start, end)| *start < *end && *start < len);
    let mut boundaries = vec![0usize, len];
    for (start, end, _) in highlights {
        boundaries.push(*start);
        boundaries.push(*end);
    }
    if let Some((start, end)) = selection {
        boundaries.push(start.min(len));
        boundaries.push(end.min(len));
    }
    let cursor_on_chunk = cursor_col.filter(|cursor| *cursor <= len);
    if let Some(cursor) = cursor_on_chunk {
        boundaries.push(cursor);
        if cursor < len {
            boundaries.push(cursor + 1);
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut out = Vec::new();
    for pair in boundaries.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end {
            continue;
        }
        let mut style = bg;
        if let Some((_, _, color)) = highlights
            .iter()
            .find(|(s, e, _)| *s <= start && start < *e)
        {
            style = bg.patch(theme.fg_style(*color));
        }
        if selection.is_some_and(|(s, e)| s <= start && start < e) {
            style = style.add_modifier(Modifier::REVERSED);
        }
        if cursor_on_chunk == Some(start) && end == start + 1 {
            style = style.add_modifier(Modifier::REVERSED);
        }
        out.push(Span::styled(
            chars[start..end].iter().collect::<String>(),
            style,
        ));
    }
    if cursor_on_chunk == Some(len) {
        out.push(Span::styled(
            " ".to_string(),
            bg.add_modifier(Modifier::REVERSED),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ColorMode;

    fn theme() -> Theme {
        Theme::builtin("prime", ColorMode::TrueColor)
    }

    fn dim() -> Style {
        theme().fg_style(ThemeColor::Dim)
    }

    fn accent() -> Style {
        theme().fg_style(ThemeColor::Accent)
    }

    fn success() -> Style {
        theme().fg_style(ThemeColor::Success)
    }

    fn md_link() -> Style {
        theme().fg_style(ThemeColor::MdLink)
    }

    fn spans(line: &Line) -> Vec<(String, Style)> {
        line.iter()
            .map(|span| (span.content.clone(), span.style))
            .collect()
    }

    #[test]
    fn arg_tokens_cover_paths_flags_and_separators() {
        let tokens = find_arg_tokens("fix @Cargo.toml --quiet now", 0, false);
        assert_eq!(
            tokens,
            vec![
                ArgTokenSpan {
                    start: 4,
                    end: 15,
                    color: ThemeColor::Success
                },
                ArgTokenSpan {
                    start: 16,
                    end: 23,
                    color: ThemeColor::MdLink
                },
            ]
        );
        assert!(find_arg_tokens("x -- y", 0, false).is_empty());
        assert_eq!(
            find_arg_tokens("x -- y", 0, true),
            vec![ArgTokenSpan {
                start: 2,
                end: 4,
                color: ThemeColor::MdLink
            }]
        );
        assert_eq!(
            find_arg_tokens(r#"a @"my file" b"#, 0, false),
            vec![ArgTokenSpan {
                start: 2,
                end: 12,
                color: ThemeColor::Success
            }]
        );
        // An unterminated quote runs to the end of the line; a single-quoted path is one token
        // too, a flag inside it no flag; `=` starts an `@` token too.
        assert_eq!(
            find_arg_tokens(r#"a @"open b"#, 0, false),
            vec![ArgTokenSpan {
                start: 2,
                end: 10,
                color: ThemeColor::Success
            }]
        );
        assert_eq!(
            find_arg_tokens("a @'my --file' b", 0, false),
            vec![ArgTokenSpan {
                start: 2,
                end: 14,
                color: ThemeColor::Success
            }]
        );
        assert_eq!(
            find_arg_tokens("cfg=@a.rs", 0, false),
            vec![ArgTokenSpan {
                start: 4,
                end: 9,
                color: ThemeColor::Success
            }]
        );
        assert_eq!(
            find_arg_tokens(r"a @pa\th b", 0, false),
            vec![ArgTokenSpan {
                start: 2,
                end: 8,
                color: ThemeColor::Success
            }]
        );
    }

    #[test]
    fn arg_tokens_need_a_whitespace_boundary() {
        assert!(find_arg_tokens("a@b", 0, false).is_empty());
        assert_eq!(
            find_arg_tokens("a @b", 0, false),
            vec![ArgTokenSpan {
                start: 2,
                end: 4,
                color: ThemeColor::Success
            }]
        );
        assert_eq!(find_arg_tokens("@a --b", 2, false).len(), 1);
        assert_eq!(
            find_arg_tokens("@a --b", 2, false)[0].start,
            3,
            "the early @-token is skipped, the flag still highlights"
        );
    }

    #[test]
    fn plain_previews_render_dim_with_colored_tokens() {
        let line = style_queued_message_preview(&theme(), "fix @Cargo.toml --quiet", "Follow-up");
        assert_eq!(
            spans(&line),
            vec![
                ("Follow-up: fix ".to_string(), dim()),
                ("@Cargo.toml".to_string(), success()),
                (" ".to_string(), dim()),
                ("--quiet".to_string(), md_link()),
            ]
        );
    }

    #[test]
    fn slash_previews_render_the_command_segment_in_accent() {
        let line = style_queued_message_preview(&theme(), "/new @docs/plan.md --draft", "Steering");
        assert_eq!(
            spans(&line),
            vec![
                ("Steering: ".to_string(), dim()),
                ("/new".to_string(), accent()),
                (" ".to_string(), dim()),
                ("@docs/plan.md".to_string(), success()),
                (" ".to_string(), dim()),
                ("--draft".to_string(), md_link()),
            ]
        );
        let line = style_queued_message_preview(&theme(), "/clear now", "Follow-up");
        assert_eq!(
            spans(&line),
            vec![
                ("Follow-up: ".to_string(), dim()),
                ("/clear".to_string(), accent()),
                (" now".to_string(), dim()),
            ]
        );
        let line = style_queued_message_preview(&theme(), "/new x -- y", "Steering");
        assert!(spans(&line)
            .iter()
            .any(|(text, style)| { text == "--" && *style == md_link() }));
        let line = style_queued_message_preview(&theme(), "/hotkeys x -- y", "Steering");
        assert!(
            !spans(&line).iter().any(|(text, _)| text == "--"),
            "a no-argument command does not get the separator pattern"
        );
    }

    #[test]
    fn unrecognized_commands_render_uniformly_dim() {
        let line = style_queued_message_preview(&theme(), "/definitely-not-builtin x", "Steering");
        assert_eq!(
            spans(&line),
            vec![("Steering: /definitely-not-builtin x".to_string(), dim())]
        );
        let line =
            style_queued_message_preview(&theme(), "Heartbeat prompt: run @check", "Steering");
        assert_eq!(
            spans(&line),
            vec![
                ("Heartbeat prompt: run ".to_string(), dim()),
                ("@check".to_string(), success()),
            ]
        );
    }

    #[test]
    fn leading_slash_command_parses_the_ts_shape() {
        assert_eq!(
            leading_slash_command("/new foo bar"),
            Some(("new", "foo bar"))
        );
        assert_eq!(leading_slash_command("/new"), Some(("new", "")));
        assert_eq!(leading_slash_command("new"), None);
        assert_eq!(leading_slash_command("/ foo"), None);
        assert_eq!(leading_slash_command("/"), None);
        assert_eq!(leading_slash_command("a /new"), None);
    }

    #[test]
    fn user_message_command_span_needs_a_recognized_builtin() {
        assert_eq!(user_message_command_span("/hotkeys"), (8, false));
        assert_eq!(
            user_message_command_span("/new draft @docs -- x"),
            (4, true)
        );
        assert_eq!(user_message_command_span("/clear"), (6, false));
        assert_eq!(user_message_command_span("/nope x"), (0, false));
        assert_eq!(user_message_command_span("fix @Cargo.toml"), (0, false));
    }

    #[test]
    fn slash_command_source_spans_cover_the_ts_echo_shape() {
        assert_eq!(
            slash_command_source_spans("/compact fix @Cargo.toml --quiet"),
            vec![
                SourceSpan {
                    start: 0,
                    end: 8,
                    color: ThemeColor::Accent
                },
                SourceSpan {
                    start: 13,
                    end: 24,
                    color: ThemeColor::Success
                },
                SourceSpan {
                    start: 25,
                    end: 32,
                    color: ThemeColor::MdLink
                },
            ]
        );

        assert_eq!(
            slash_command_source_spans("plain text"),
            vec![SourceSpan {
                start: 0,
                end: 10,
                color: ThemeColor::Accent
            }]
        );
        assert_eq!(
            slash_command_source_spans("/new x -- y")[1],
            SourceSpan {
                start: 7,
                end: 9,
                color: ThemeColor::MdLink
            }
        );
        assert_eq!(
            slash_command_source_spans("/nope x -- y"),
            vec![SourceSpan {
                start: 0,
                end: 5,
                color: ThemeColor::Accent
            }]
        );
    }

    #[test]
    fn mask_replaces_token_graphemes_with_same_width_placeholders() {
        let mask = PromptTokenMask::new("fix @Cargo.toml now", 0, false);

        assert_eq!(mask.text, "fix \u{E000}\u{E001}\u{E002}\u{E003}\u{E004}\u{E005}\u{E006}\u{E007}\u{E008}\u{E009}\u{E00A} now");
        let mask = PromptTokenMask::new("@\u{65E5}", 0, false);
        assert_eq!(mask.text, "\u{E000}\u{E001}\u{FF9E}");
        assert_eq!(
            crate::width::str_width(&mask.text),
            crate::width::str_width("@\u{65E5}"),
            "the placeholder keeps the grapheme's width for the layout"
        );
        let mask = PromptTokenMask::new("@a\u{200B}b", 0, false);
        assert_eq!(mask.text, "\u{E000}\u{E001}\u{200B}\u{E002}");
        let mask = PromptTokenMask::new("a\t@b", 0, false);
        assert_eq!(mask.text, "a   \u{E000}\u{E001}");
        let mask = PromptTokenMask::new("/hotkeys", 8, false);
        assert_eq!(
            mask.text,
            "\u{E000}\u{E001}\u{E002}\u{E003}\u{E004}\u{E005}\u{E006}\u{E007}"
        );
    }

    #[test]
    fn mask_restore_recolors_placeholders_in_place() {
        let theme = theme();
        let mask = PromptTokenMask::new("fix @Cargo.toml now", 0, false);

        let line: Line = vec![
            Span::styled("fix ".to_string(), Style::default()),
            Span::styled("\u{E000}\u{E001}".to_string(), Style::default()),
            Span::styled(" now".to_string(), Style::default()),
        ];
        let restored = mask.restore_line(&theme, &line);
        assert_eq!(
            restored
                .iter()
                .map(|s| (s.content.clone(), s.style))
                .collect::<Vec<_>>(),
            vec![
                ("fix ".to_string(), Style::default()),
                ("@C".to_string(), theme.fg_style(ThemeColor::Success)),
                (" now".to_string(), Style::default()),
            ]
        );

        let mask = PromptTokenMask::new("plain \u{E123} text", 0, false);
        let line: Line = vec![Span::raw("plain \u{E123} text")];
        let restored = mask.restore_line(&theme, &line);
        assert_eq!(
            restored
                .iter()
                .map(|s| s.content.clone())
                .collect::<Vec<_>>(),
            vec!["plain \u{E123} text".to_string()]
        );
    }

    #[test]
    fn command_token_matches_leading_slash_runs() {
        assert_eq!(
            command_token("  /new foo"),
            Some(CommandToken {
                start: 2,
                end: 6,
                name: "new".to_string()
            })
        );
        assert_eq!(
            command_token("/x"),
            Some(CommandToken {
                start: 0,
                end: 2,
                name: "x".to_string()
            })
        );
        assert_eq!(command_token("a /new"), None);
        assert_eq!(command_token("see a/b/c"), None);
        assert_eq!(command_token("/"), None);
        assert_eq!(command_token("  / foo"), None);
    }

    #[test]
    fn editor_highlights_clip_to_the_chunk() {
        let source = "/new @docs/plan.md --draft";
        let spans = find_arg_tokens(source, 0, true);
        let chunk = " --draft";
        let highlights = editor_chunk_highlights(chunk, &spans, 18, None, None);
        assert_eq!(
            highlights,
            vec![(1, 8, ThemeColor::MdLink)],
            "the @-token ends at the chunk start and is skipped; the flag clips in"
        );

        let source = "/model @a.rs --flag";
        let command = command_token(source).unwrap();
        let spans = find_arg_tokens(source, 0, false);
        let highlights = editor_chunk_highlights(source, &spans, 0, Some(&command), Some(7));
        assert_eq!(
            highlights,
            vec![
                (7, 12, ThemeColor::Success),
                (13, 19, ThemeColor::MdLink),
                (0, 6, ThemeColor::Accent)
            ]
        );
        let highlights = editor_chunk_highlights("/model", &[], 0, Some(&command), Some(3));
        assert!(highlights.is_empty());
        let command = command_token("/nope").unwrap();
        assert!(editor_chunk_highlights("/nope", &[], 0, Some(&command), None).is_empty());
    }

    #[test]
    fn editor_text_spans_render_the_selection_reversed() {
        let styled = editor_text_spans(
            &theme(),
            "hello world",
            &[],
            Some((0, 5)),
            Some(7),
            Style::default(),
        );
        let reversed: Vec<(String, bool)> = styled
            .iter()
            .map(|span| {
                (
                    span.content.clone(),
                    span.style.add_modifier.contains(Modifier::REVERSED),
                )
            })
            .collect();
        assert_eq!(
            reversed,
            vec![
                ("hello".to_string(), true),
                (" w".to_string(), false),
                ("o".to_string(), true),
                ("rld".to_string(), false),
            ]
        );
        let none = editor_text_spans(&theme(), "hi", &[], Some((9, 12)), None, Style::default());
        assert!(none.len() == 1 && !none[0].style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn editor_text_spans_carry_the_cursor_reverse() {
        let theme = theme();
        let bg = Style::default();
        let styled = editor_text_spans(
            &theme,
            "/new",
            &[(0, 4, ThemeColor::Accent)],
            None,
            Some(2),
            bg,
        );
        assert_eq!(
            styled
                .iter()
                .map(|span| (span.content.clone(), span.style))
                .collect::<Vec<_>>(),
            vec![
                ("/n".to_string(), accent()),
                ("e".to_string(), accent().add_modifier(Modifier::REVERSED)),
                ("w".to_string(), accent()),
            ]
        );
        let styled = editor_text_spans(
            &theme,
            "/new",
            &[(0, 4, ThemeColor::Accent)],
            None,
            Some(4),
            bg,
        );
        assert_eq!(
            styled
                .iter()
                .map(|span| (span.content.clone(), span.style))
                .collect::<Vec<_>>(),
            vec![
                ("/new".to_string(), accent()),
                (" ".to_string(), bg.add_modifier(Modifier::REVERSED)),
            ]
        );
        let styled = editor_text_spans(&theme, "hello", &[], None, Some(2), bg);
        assert_eq!(
            styled
                .iter()
                .map(|span| (span.content.clone(), span.style))
                .collect::<Vec<_>>(),
            vec![
                ("he".to_string(), bg),
                ("l".to_string(), bg.add_modifier(Modifier::REVERSED)),
                ("lo".to_string(), bg),
            ]
        );
    }
}
