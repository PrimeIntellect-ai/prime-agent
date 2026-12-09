use super::*;
use std::fmt::Write as FmtWrite;

#[test]
fn review_markdown_escaped_delimiters_keep_their_emphasis() {
    let style = MarkdownStyle::default();
    for (text, shown, modifier) in [
        (r"*a\*b*", "a*b", Modifier::ITALIC),
        (r"**a\*b**", "a*b", Modifier::BOLD),
        (r"***a\*b***", "a*b", Modifier::BOLD | Modifier::ITALIC),
        (r"~~a\~~b~~", "a~~b", Modifier::CROSSED_OUT),
    ] {
        let spans = render_inline(text, &style);
        assert_eq!(
            spans
                .iter()
                .map(|span| span.content.as_str())
                .collect::<String>(),
            shown
        );
        assert!(
            spans
                .iter()
                .all(|span| span.style.add_modifier.contains(modifier)),
            "{text}"
        );
    }
    let spans = render_inline(r"*a\\* tail", &style);
    assert_eq!(
        spans
            .iter()
            .map(|span| span.content.as_str())
            .collect::<String>(),
        "a\\ tail"
    );
    assert!(spans[0].style.add_modifier.contains(Modifier::ITALIC));
    assert_eq!(spans.last().unwrap().style.add_modifier, Modifier::empty());
}

#[test]
fn review_markdown_destinations_balance_before_a_title() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let permissive = "[t](foo(bar \"title\")";
    let spans = super::render_inline(permissive, &style);
    assert_eq!(
        spans,
        vec![
            Span::styled(
                format!(
                    "{}t{}",
                    crate::hyperlinks::osc8_open("foo(bar"),
                    crate::hyperlinks::OSC8_CLOSE
                ),
                style.body.add_modifier(Modifier::UNDERLINED)
            ),
            Span::styled(" (foo(bar)", style.link_url)
        ],
    );
    for capability in [false, true] {
        crate::hyperlinks::set_hyperlinks_override(Some(capability));
        for text in ["[t](foo(bar) \"title\")", r#"[t](foo\(bar\) "a \"b\"")"#] {
            let mut spans = super::render_inline(text, &style);
            let ranges = crate::hyperlinks::frame_link_ranges(&[spans.clone()]);
            assert_eq!(ranges.len(), 1);
            assert_eq!(ranges[0].url, "foo(bar)");
            crate::hyperlinks::strip_osc8(&mut spans);
            let mut expected = vec![Span::styled(
                "t",
                style.body.add_modifier(Modifier::UNDERLINED),
            )];
            if !capability {
                expected.push(Span::styled(" (foo(bar))", style.link_url));
            }
            assert_eq!(spans, expected);
        }
    }
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn review_markdown_unmatched_single_in_strong_matches_ts_emphasis_pairing() {
    let style = MarkdownStyle::default();
    let spans = render_inline(r"**a\**b**", &style);
    assert_eq!(
        spans
            .iter()
            .map(|span| span.content.as_str())
            .collect::<String>(),
        "*a*b"
    );
    assert_eq!(spans[0], Span::styled("*", style.body));
    assert!(spans
        .iter()
        .skip(1)
        .all(|span| span.style.add_modifier == Modifier::ITALIC));
    let complete = render_inline("**outer *inner* tail**", &style);
    assert_eq!(
        complete
            .iter()
            .map(|span| span.content.as_str())
            .collect::<String>(),
        "outer inner tail"
    );
    assert!(complete
        .iter()
        .all(|span| span.style.add_modifier.contains(Modifier::BOLD)));
    let intraword = render_inline("**a*b**", &style);
    assert_eq!(
        intraword,
        vec![Span::styled("a*b", style.body.add_modifier(Modifier::BOLD))]
    );
    let ordinary = render_inline("**a *b**", &style);
    assert_eq!(
        ordinary,
        vec![
            Span::styled("*", style.body),
            Span::styled("a ", style.body.add_modifier(Modifier::ITALIC)),
            Span::styled("b", style.body.add_modifier(Modifier::ITALIC)),
        ]
    );
}

fn render_inline(text: &str, style: &MarkdownStyle) -> Line {
    let mut line = super::render_inline(text, style);
    if !crate::hyperlinks::hyperlinks_enabled() {
        crate::hyperlinks::strip_osc8(&mut line);
    }
    line
}

fn render_markdown(text: &str, width: usize, style: &MarkdownStyle) -> Vec<Line> {
    let mut rows = super::render_markdown(text, width, style);
    if !crate::hyperlinks::hyperlinks_enabled() {
        for row in &mut rows {
            crate::hyperlinks::strip_osc8(row);
        }
    }
    rows
}

#[test]
fn review_markdown_legacy_links_keep_metadata_and_session_base() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let mut style = MarkdownStyle {
        link_base_url: Some(url::Url::parse("file:///workspace/project/").unwrap()),
        ..MarkdownStyle::default()
    };
    let line = super::render_inline("[link](url)", &style);
    assert_eq!(
        line,
        vec![
            Span::styled(
                format!(
                    "{}link{}",
                    crate::hyperlinks::osc8_open("file:///workspace/project/url"),
                    crate::hyperlinks::OSC8_CLOSE
                ),
                style.body.add_modifier(Modifier::UNDERLINED)
            ),
            Span::styled(" (url)", style.link_url),
        ]
    );
    let mut cache = MarkdownBlockCache::default();
    let text = "[link](url)\n\ntail";
    let before = super::render_markdown_tagged(text, 80, &style, "", &mut cache);
    style.link_base_url = Some(url::Url::parse("file:///workspace/other/").unwrap());
    let after = super::render_markdown_tagged(text, 80, &style, "", &mut cache);
    assert_ne!(before, after);
    assert_eq!(after, super::render_markdown(text, 80, &style));
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn review_markdown_outdented_nested_text_matches_captured_ts_frame() {
    let text = "1. parent\n   - child\n     - leaf\n   continuation\n2. sibling";
    let style = MarkdownStyle::default();
    let rows = render_markdown(text, 80, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|row| row.iter().map(|span| span.content.as_str()).collect())
        .collect();
    assert_eq!(
        flat,
        vec![
            "1. parent",
            "    - child",
            "          - leaf",
            "continuation",
            "2. sibling"
        ]
    );
    for width in [40, 80, 120] {
        assert_eq!(
            markdown_row_count(text, width, &style),
            render_markdown(text, width, &style).len()
        );
    }
}

#[test]
fn review_markdown_adjacent_emphasis_keeps_the_next_opener() {
    let style = MarkdownStyle::default();
    let spans = render_inline("**bold***italic*", &style);
    let actual: Vec<_> = spans
        .iter()
        .map(|s| (s.content.as_str(), s.style.add_modifier))
        .collect();
    assert_eq!(
        actual,
        vec![("bold", Modifier::BOLD), ("italic", Modifier::ITALIC)]
    );
    let spans = render_inline("**outer *inner***", &style);
    assert_eq!(
        spans.iter().map(|s| s.content.as_str()).collect::<String>(),
        "outer inner"
    );
    assert!(spans
        .last()
        .unwrap()
        .style
        .add_modifier
        .contains(Modifier::BOLD | Modifier::ITALIC));
    for text in ["**outer *inner* tail***next*", "**outer `*` tail***next*"] {
        let spans = render_inline(text, &style);
        let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
        let expected = if text.contains('`') {
            "outer * tailnext"
        } else {
            "outer inner tailnext"
        };
        assert_eq!(joined, expected);
        let next = spans.last().unwrap();
        assert_eq!(next.content, "next");
        assert_eq!(next.style.add_modifier, Modifier::ITALIC);
    }
}

#[test]
fn review_markdown_link_titles_skip_escaped_quotes() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    for text in [r#"[t](url "a \"b\"")"#, r"[t](url 'a \'b\'')"] {
        let mut spans = render_inline(text, &style);
        crate::hyperlinks::strip_osc8(&mut spans);
        assert_eq!(
            spans.iter().map(|s| s.content.as_str()).collect::<String>(),
            "t (url)"
        );
        assert!(spans[0].style.add_modifier.contains(Modifier::UNDERLINED));
    }
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn review_markdown_deep_lists_keep_text_with_a_bounded_tree() {
    let text = (0..96).fold(String::new(), |mut text, n| {
        writeln!(text, "{}- item{n}", "  ".repeat(n)).expect("writing a String cannot fail");
        text
    });
    let blocks = parse_blocks(&text);
    let mut pending = Vec::new();
    for block in &blocks {
        if let BlockKind::List(list) = &block.kind {
            pending.push((list, 0));
        }
    }
    let mut deepest = 0;
    let mut literal_tail = false;
    while let Some((list, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        for item in &list.items {
            for part in &item.parts {
                match part {
                    ListPart::List(child) => pending.push((child, depth + 1)),
                    ListPart::Text(text) | ListPart::LazyText(text) => {
                        literal_tail |= text == "- item95";
                    }
                }
            }
        }
    }
    assert!(deepest <= 64, "nested tree depth was {deepest}");
    assert!(
        literal_tail,
        "overflow nesting must preserve literal content"
    );
    let style = MarkdownStyle::default();
    assert_eq!(
        markdown_row_count(&text, 16_000, &style),
        render_markdown(&text, 16_000, &style).len()
    );
}

fn legacy_wrap_spans_into(spans: &[Span], width: usize, out: &mut geometry::WrapOutput<'_>) {
    if width == 0 {
        for span in spans {
            out.push(&span.content, span.style);
        }
        out.finish_row(false);
        return;
    }
    let joined_width: usize = spans.iter().map(|s| str_width(&s.content)).sum();
    if joined_width <= width {
        for span in spans {
            out.push(&span.content, span.style);
        }
        out.finish_row(false);
        return;
    }
    let mut tokens: Vec<(String, Style)> = Vec::new();
    for span in spans {
        let mut word = String::new();
        for ch in span.content.chars() {
            if ch == ' ' {
                if !word.is_empty() {
                    tokens.push((std::mem::take(&mut word), span.style));
                }
                match tokens.last_mut() {
                    Some((text, _)) if text.chars().all(|c| c == ' ') => text.push(' '),
                    _ => tokens.push((" ".to_string(), span.style)),
                }
            } else {
                word.push(ch);
            }
        }
        if !word.is_empty() {
            tokens.push((word, span.style));
        }
    }

    let mut col = 0usize;
    let mut i = 0usize;
    while i < tokens.len() {
        let (text, style) = &tokens[i];
        let w = str_width(text);
        if col + w > width && out.has_content {
            out.finish_row(true);
            col = 0;
            if text.trim().is_empty() {
                i += 1;
                continue;
            }
        }
        let mut rest = text.clone();
        let style = *style;
        while str_width(&rest) + col > width {
            let mut take = String::new();
            let mut tw = 0usize;
            let mut taken = 0usize;
            while taken < rest.len() {
                if let Some(len) = crate::width::escape_len(&rest[taken..]) {
                    take.push_str(&rest[taken..taken + len]);
                    taken += len;
                    continue;
                }
                let c = rest[taken..].chars().next().expect("char at boundary");
                let cw = crate::width::char_width(c);
                if tw + cw + col > width {
                    break;
                }
                take.push(c);
                tw += cw;
                taken += c.len_utf8();
            }
            if take.is_empty() {
                break;
            }
            out.push(&take, style);
            out.finish_row(false);
            col = 0;
            rest = rest[taken..].to_string();
        }
        col += str_width(&rest);
        out.push(&rest, style);
        i += 1;
    }
    out.finish_row(false);
}

fn legacy_wrap_spans(spans: &[Span], width: usize, out: &mut Vec<Line>) {
    legacy_wrap_spans_into(spans, width, &mut geometry::WrapOutput::render(out));
}

fn assert_wrap_parity(spans: &[Span], widths: &[usize]) {
    for &width in widths {
        let mut legacy: Vec<Line> = Vec::new();
        legacy_wrap_spans(spans, width, &mut legacy);
        let mut current: Vec<Line> = Vec::new();
        wrap_spans(spans, width, &mut current);
        assert_eq!(
            legacy, current,
            "wrap parity (styled spans) broke at width {width}: spans={spans:?}"
        );
        let mut counter = geometry::WrapOutput::count();
        wrap_spans_into(spans, width, &mut counter);
        assert_eq!(
            counter.rows,
            current.len(),
            "row count vs render broke at width {width}: spans={spans:?}"
        );
    }
}

#[test]
fn wrap_parity_ascii_monowords_bounded() {
    for len in [81usize, 160, 1024, 4096] {
        let spans = vec![Span::styled("x".repeat(len), Style::default())];
        assert_wrap_parity(&spans, &[1, 2, 3, 7, 79, 80, 81, 200]);
    }
    let spans = vec![Span::styled(
        format!("lead {}", "b".repeat(4000)),
        Style::default(),
    )];
    assert_wrap_parity(&spans, &[3, 7, 20, 80, 81]);
}

#[test]
fn wrap_parity_zwj_family_and_affixes() {
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
    for token in [
        format!("aa{family}aaa"),
        family.to_string(),
        format!("a{family}"),
        format!("{family}a"),
        format!("aa{family}aa"),
        format!("\u{200D}{family}"),
        format!("{family}\u{200D}"),
        format!("aaa {family} aaa"),
    ] {
        let spans = vec![Span::styled(token, Style::default())];
        assert_wrap_parity(&spans, &[1, 2, 3, 4, 5, 6, 7, 8, 12, 40]);
    }
}

#[test]
fn wrap_parity_mixed_unicode_escapes_tabs() {
    let bodies = [
        format!("{}  ", "\u{1F468}\u{1F3FD}\u{200D}\u{1F33E}".repeat(64)),
        format!("{} ", "\u{1F1FA}\u{1F1F8}\u{1F1EB}\u{1F1F7}".repeat(64)),
        format!("{} ", "e\u{0301}".repeat(300)),
        format!("{} a", "\u{0605}".repeat(120)),
        "a\tb c\t\td ".repeat(64),
        format!("\u{1b} lone {}", "y".repeat(300)),
        format!("\u{1b}[31 unterminated {}", "m".repeat(300)),
        format!(
            "\u{1b}]8;;http://x\u{1b}\\link\u{1b}]8;;\u{1b}\\ {}",
            "z".repeat(300)
        ),
    ];
    for body in bodies {
        let spans = vec![Span::styled(body, Style::default())];
        assert_wrap_parity(&spans, &[1, 2, 3, 4, 5, 7, 9, 12, 40, 80]);
    }
    let spans = vec![
        Span::styled(
            "intro ".to_string(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "q".repeat(2000),
            Style::default().add_modifier(Modifier::ITALIC),
        ),
        Span::styled(" tail words here".to_string(), Style::default()),
    ];
    assert_wrap_parity(&spans, &[1, 2, 4, 9, 17, 60, 80]);
}

#[test]
fn wrap_parity_fits_exactly_and_edges() {
    let spans = vec![Span::styled("abcdefgh".to_string(), Style::default())];
    assert_wrap_parity(&spans, &[0, 1, 7, 8, 9, 100]);
    let spans = vec![Span::styled(String::new(), Style::default())];
    assert_wrap_parity(&spans, &[0, 1, 80]);
}

#[test]
fn wrap_stress_megabyte_monoword_candidate_only() {
    let token = "x".repeat(1 << 20);
    let spans = vec![Span::styled(token.clone(), Style::default())];
    let width = 80usize;
    let mut current: Vec<Line> = Vec::new();
    wrap_spans(&spans, width, &mut current);
    assert_eq!(
        current.len(),
        token.len().div_ceil(width),
        "exact ASCII row count"
    );
    let joined: String = current
        .iter()
        .flat_map(|line| line.iter().map(|span| span.content.as_str()))
        .collect();
    assert_eq!(joined, token, "hard-broken rows round-trip");
}

#[test]
fn heading_and_paragraph() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("# Title\n\nBody text here", 40, &style);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0][0].content, "Title");
    assert!(lines[1].is_empty(), "the space row is empty");
    let joined: String = lines[2].iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "Body text here");
    let adjacent = render_markdown("# Title\nBody text here", 40, &style);
    assert_eq!(adjacent.len(), 3);
}

#[test]
fn heading_link_wraps_keeps_the_affordance_and_counts() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let lines = render_markdown("# [docs](https://x.dev/a)", 40, &style);
    assert_eq!(lines.len(), 1);
    let label = &lines[0][0];
    assert!(label.style.add_modifier.contains(Modifier::UNDERLINED));
    assert_eq!(label.style.fg, style.heading.fg);
    let bracket = lines[0].last().expect("bracket span");
    assert_eq!(bracket.style.fg, style.link_url.fg);
    let visible: String = lines[0]
        .iter()
        .map(|s| crate::hyperlinks::strip_osc8_content(&s.content))
        .collect();
    assert_eq!(visible, "docs (https://x.dev/a)");
    let rows = super::render_markdown("# [docs](https://x.dev/a)", 20, &style);
    assert_eq!(rows.len(), 2, "rows: {rows:?}");
    let visible: Vec<String> = rows
        .iter()
        .map(|l| {
            l.iter()
                .map(|s| crate::hyperlinks::strip_osc8_content(&s.content))
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        visible,
        vec!["docs".to_string(), "(https://x.dev/a)".to_string()]
    );
    for width in 1..40 {
        assert_eq!(
            markdown_row_count("# [docs](https://x.dev/a)", width, &style),
            render_markdown("# [docs](https://x.dev/a)", width, &style).len(),
            "count==paint at width {width}"
        );
    }
    let ranges = crate::hyperlinks::frame_link_ranges(&rows);
    assert_eq!(ranges.len(), 1, "one clickable region: {ranges:?}");
    assert_eq!(
        (ranges[0].row, ranges[0].start_col, ranges[0].end_col),
        (0, 0, 4)
    );
    assert_eq!(ranges[0].url, "https://x.dev/a");
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn heading_keeps_code_and_bracket_spans_by_origin() {
    let mut style = MarkdownStyle::default();
    style.code = style.link_url;
    style.body = style.link_url;
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let lines = render_markdown("# `c` [d](https://x.dev/a)", 40, &style);
    let taper = style
        .heading
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    assert_eq!(
        lines,
        vec![vec![
            Span::styled("c", style.code),
            Span::styled(" ", taper),
            Span::styled("d", taper),
            Span::styled(" (https://x.dev/a)", style.link_url),
        ]]
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn paragraph_keeps_final_line_trailing_whitespace() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("the story\ntail end ", 40, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|line| line.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(flat, vec!["the story".to_string(), "tail end ".to_string()]);
    let joined = render_markdown("a\nb ", 40, &style);
    let last: String = joined[1].iter().map(|s| s.content.as_str()).collect();
    assert_eq!(last, "b ");
}

#[test]
fn paragraph_blank_lines_render_space_rows() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("a\n\nb", 40, &style);
    let flat: Vec<String> = lines
        .iter()
        .map(|line| line.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(flat, vec!["a".to_string(), String::new(), "b".to_string()]);
}

#[test]
fn consecutive_blank_lines_render_one_space_row() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("a\n\n\n\nb", 40, &style);
    assert_eq!(lines.len(), 3);
    assert!(lines[1].is_empty());
}

#[test]
fn soft_breaks_render_one_row_per_line() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("one\ntwo", 40, &style);
    assert_eq!(lines.len(), 2);
    let joined: String = lines[0].iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "one");
    let joined: String = lines[1].iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "two");
}

#[test]
fn code_block_keeps_space_rows_around_it() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("para\n\n```rust\nfn a() {}\n```\n\nafter", 40, &style);
    let flat: Vec<String> = lines
        .iter()
        .map(|line| line.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(
        flat,
        vec![
            "para".to_string(),
            String::new(),
            "  fn a() {}".to_string(),
            String::new(),
            "after".to_string(),
        ]
    );
}

#[test]
fn code_block_indented_no_borders() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("```rust\nfn main() {}\n```", 40, &style);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0][0].content, "  ");
    assert_eq!(lines[0][1].content, "fn main() {}");
    let empty = render_markdown("```\n```", 40, &style);
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0][0].content, "  ");
}

#[test]
fn python_fence_renders_the_ts_token_colors() {
    let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let style = MarkdownStyle::from_theme(&theme);
    let keyword = theme.fg_style(crate::theme::ThemeColor::SyntaxKeyword);
    let number = theme.fg_style(crate::theme::ThemeColor::SyntaxNumber);
    let string = theme.fg_style(crate::theme::ThemeColor::SyntaxString);
    let lines = render_markdown("```python\nx = 1\nflag = 'yes'\n```", 40, &style);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0][0].content, "  ");
    assert_eq!(lines[0][1].content, "x = ");
    assert_eq!(lines[0][1].style, Style::default());
    assert_eq!(lines[0][2].content, "1");
    assert_eq!(lines[0][2].style, number);
    assert_eq!(lines[1][2].content, "'yes'");
    assert_eq!(lines[1][2].style, string);
    let keyword_lines = render_markdown("```python\nreturn x\n```", 40, &style);
    assert_eq!(keyword_lines[0][1].content, "return");
    assert_eq!(keyword_lines[0][1].style, keyword);
}

#[test]
fn python_fence_lang_matches_the_hljs_aliases() {
    let style = MarkdownStyle::default();
    for fence in ["py", "PYTHON", "ipython"] {
        let lines = render_markdown(&format!("```{fence}\nx = 'y'\n```"), 40, &style);
        assert!(
            lines[0].iter().any(|s| s.style != Style::default()),
            "{fence} must highlight"
        );
    }
    let uniform = render_markdown("```python foo=1\nx = 'y'\n```", 40, &style);
    assert!(uniform[0]
        .iter()
        .skip(1)
        .all(|s| s.style == style.code_block));
}

#[test]
fn quiet_style_renders_python_fences_uniform() {
    let style = MarkdownStyle {
        syntax: None,
        ..MarkdownStyle::default()
    };
    let lines = render_markdown("```python\nx = 1\n```", 40, &style);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0][1].content, "x = 1");
    assert_eq!(lines[0][1].style, style.code_block);
}

#[test]
fn streaming_frames_cache_only_settled_blocks() {
    let style = MarkdownStyle::default();
    let mut cache = MarkdownBlockCache::default();
    render_markdown_tagged("alpha\n\nbe", 40, &style, "", &mut cache);
    let frame = render_markdown_tagged("alpha\n\nbeta", 40, &style, "", &mut cache);
    assert_eq!(frame, render_markdown("alpha\n\nbeta", 40, &style));
    let cached: Vec<_> = cache.0.into_values().collect();
    assert_eq!(cached, vec![render_markdown("alpha", 40, &style)]);
}

#[test]
fn block_cache_key_covers_every_render_input() {
    let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let style = MarkdownStyle::from_theme(&theme);
    let mut cache = MarkdownBlockCache::default();
    for doc in [
        "- a\n- b\n\nend",
        "1. a\n2. b\n\nend",
        "3. a\n4. b\n\nend",
        "```python\nx = 1\n```\n\nend",
        "```json\nx = 1\n```\n\nend",
        "a\n# h",
        "a\n- h",
    ] {
        assert_eq!(
            render_markdown_tagged(doc, 40, &style, "", &mut cache),
            render_markdown(doc, 40, &style),
            "{doc:?}"
        );
    }
}

#[test]
fn python_fence_multiline_string_carries_across_rows() {
    let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let style = MarkdownStyle::from_theme(&theme);
    let string = theme.fg_style(crate::theme::ThemeColor::SyntaxString);
    let lines = render_markdown("```python\ns = '''a\nb'''\n```", 40, &style);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0][2].content, "'''a");
    assert_eq!(lines[0][2].style, string);
    assert_eq!(lines[1][1].content, "b'''");
    assert_eq!(lines[1][1].style, string);
}

#[test]
fn shell_fences_render_the_token_colors() {
    use crate::theme::ThemeColor as C;
    let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let style = MarkdownStyle::from_theme(&theme);
    let color = |c| theme.fg_style(c);
    for fence in ["bash", "sh", "shell", "ZSH"] {
        let lines = render_markdown(
            &format!("```{fence}\nif true; then echo 'hi' # greet\nfi\n```"),
            60,
            &style,
        );
        let styled: Vec<(&str, Style)> = lines[0]
            .iter()
            .map(|span| (span.content.as_str(), span.style))
            .collect();
        for (text, expected) in [
            ("if", C::SyntaxKeyword),
            ("echo", C::SyntaxType),
            ("'hi'", C::SyntaxString),
            ("# greet", C::SyntaxComment),
        ] {
            assert!(
                styled.contains(&(text, color(expected))),
                "{fence}: {styled:?}"
            );
        }
    }
}

#[test]
fn shell_fence_string_carries_across_rows() {
    let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let style = MarkdownStyle::from_theme(&theme);
    let string = theme.fg_style(crate::theme::ThemeColor::SyntaxString);
    let lines = render_markdown("```bash\necho 'a\nb'\n```", 40, &style);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1][1].content, "b'");
    assert_eq!(lines[1][1].style, string);
}

#[test]
fn unknown_or_quiet_shell_fences_stay_uniform() {
    let quiet = MarkdownStyle {
        syntax: None,
        ..MarkdownStyle::default()
    };
    for (doc, style) in [
        ("```console\necho 'hi'\n```", MarkdownStyle::default()),
        ("```bash\necho 'hi'\n```", quiet),
    ] {
        let lines = render_markdown(doc, 40, &style);
        assert_eq!(lines[0][1].content, "echo 'hi'", "{doc}");
        assert_eq!(lines[0][1].style, style.code_block, "{doc}");
    }
}

#[test]
fn long_code_rows_wrap_at_the_width() {
    let style = MarkdownStyle::default();
    let code = (0..50)
        .map(|i| format!("f({i}, 'x')"))
        .collect::<Vec<_>>()
        .join(" ");
    for fence in ["```", "```python"] {
        let text = format!("intro\n\n{fence}\n{code}\n```\n\nafter");
        let rows: Vec<String> = render_markdown(&text, 40, &style)
            .iter()
            .map(|row| row.iter().map(|s| s.content.as_str()).collect())
            .collect();
        let code_rows = &rows[2..rows.len() - 2];
        assert!(
            code_rows[0].starts_with("  f(0,") && !code_rows[1].starts_with(' '),
            "{rows:?}"
        );
        assert!(code_rows.iter().all(|row| str_width(row) <= 40), "{rows:?}");
        assert_eq!(code_rows.concat().replace(' ', ""), code.replace(' ', ""));
        assert_eq!(markdown_row_count(&text, 40, &style), rows.len());
    }
}

#[test]
fn list_render() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("- one\n- two", 40, &style);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0][0].content, "- ");
    assert_eq!(lines[0][1].content, "one");
}

#[test]
fn inline_bold_code_link() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let spans = render_inline("a **b** `c` [d](http://e)", &style);
    let texts: Vec<&str> = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(texts, vec!["a ", "b", " ", "c", " ", "d", " (http://e)"]);
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn hyperlink_terminals_show_the_link_label_without_the_url_bracket() {
    crate::hyperlinks::set_hyperlinks_override(Some(true));
    let style = MarkdownStyle::default();
    for (text, label, href) in [
        ("[docs](https://x.dev/a)", "docs", "https://x.dev/a"),
        ("www.x.dev/a", "www.x.dev/a", "http://www.x.dev/a"),
    ] {
        let (spans, url_slots, _) = super::inline::render_inline_tracked(text, &style);
        assert_eq!(
            spans.iter().map(|s| s.content.as_str()).collect::<String>(),
            format!(
                "{}{label}{}",
                crate::hyperlinks::osc8_open(href),
                crate::hyperlinks::OSC8_CLOSE
            )
        );
        assert!(url_slots.is_empty(), "{text}");
    }
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn terminals_without_hyperlinks_keep_the_url_bracket() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    for (text, href) in [
        ("[docs](https://x.dev/a)", "https://x.dev/a"),
        ("www.x.dev/a", "http://www.x.dev/a"),
    ] {
        let (spans, url_slots, _) = super::inline::render_inline_tracked(text, &style);
        assert_eq!(url_slots, vec![1], "{text}");
        assert_eq!(spans[1], Span::styled(format!(" ({href})"), style.link_url));
    }
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn legacy_link_row_is_underlined_and_shows_the_url() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let spans = render_inline("see [docs](https://x.dev/a)", &style);
    let texts: Vec<String> = spans.iter().map(|s| s.content.clone()).collect();
    assert_eq!(
        texts,
        vec![
            "see ".to_string(),
            "docs".to_string(),
            " (https://x.dev/a)".to_string()
        ]
    );
    assert!(spans[1].style.add_modifier.contains(Modifier::UNDERLINED));
    assert_eq!(spans[1].style.fg, style.body.fg);
    assert_eq!(spans[2].style.fg, style.link_url.fg);
    let bare = render_inline("[https://x.dev](https://x.dev)", &style);
    let joined: String = bare.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "https://x.dev");
    let mail = render_inline("[a@b.dev](mailto:a@b.dev)", &style);
    let joined: String = mail.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "a@b.dev");
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn osc8_gated_link_row_wraps_the_label_in_a_hyperlink_and_hides_the_url() {
    crate::hyperlinks::set_hyperlinks_override(Some(true));
    let style = MarkdownStyle::default();
    let spans = render_inline("see [docs](https://x.dev/a)", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(
        joined,
        format!(
            "see {}docs{}",
            crate::hyperlinks::osc8_open("https://x.dev/a"),
            crate::hyperlinks::OSC8_CLOSE
        )
    );
    assert!(
        spans[1].style.add_modifier.contains(Modifier::UNDERLINED),
        "the label underlines: {joined}"
    );
    assert_eq!(str_width(&joined), str_width("see docs"));
    // Windows drive-letter targets classify as file paths; the label is
    // the URL, so no bracket follows it.
    let drive = render_inline("[c:\\src](c:\\src)", &style);
    let joined: String = drive.iter().map(|s| s.content.as_str()).collect();
    assert!(joined.contains("file:///c:/src"), "drive path: {joined}");
    assert!(
        !joined.contains(" ["),
        "no bracket when the label is the url: {joined}"
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn balanced_parens_in_a_link_destination_stay_intact() {
    // CommonMark link destinations keep balanced parentheses: the destination ends
    // at its own `)`, so no stray `)` leaks into the text.
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let url = "https://en.wikipedia.org/wiki/Function_(mathematics)";
    let spans = render_inline(&format!("[math]({url})"), &style);
    assert_eq!(
        spans,
        vec![
            Span::styled("math", style.body.add_modifier(Modifier::UNDERLINED)),
            Span::styled(format!(" ({url})"), style.link_url),
        ]
    );
    crate::hyperlinks::set_hyperlinks_override(None);
    crate::hyperlinks::set_hyperlinks_override(Some(true));
    let spans = render_inline(&format!("[math]({url})"), &style);
    assert_eq!(
        spans,
        vec![Span::styled(
            format!(
                "{}math{}",
                crate::hyperlinks::osc8_open(url),
                crate::hyperlinks::OSC8_CLOSE
            ),
            style.body.add_modifier(Modifier::UNDERLINED),
        ),]
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn escaped_parens_never_open_or_close_the_link_destination() {
    // Marked consumes the escape before publishing token.href. Escaped parens
    // stay literal without affecting balance; the visible URL and OSC8 href
    // both use that unescaped destination. A sole escaped closer is not a link.
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle {
        link_base_url: Some(url::Url::parse("file:///fixture/root/").unwrap()),
        ..MarkdownStyle::default()
    };
    let spans = render_inline("[a](b\\(c)", &style);
    assert_eq!(
        spans,
        vec![
            Span::styled("a", style.body.add_modifier(Modifier::UNDERLINED)),
            Span::styled(" (b(c)", style.link_url),
        ]
    );
    for (text, destination, href) in [
        (r"[a](b\(c)", "b(c", "file:///fixture/root/b(c"),
        (r"[a](b\))", "b)", "file:///fixture/root/b)"),
    ] {
        assert_eq!(
            super::render_inline(text, &style),
            vec![
                Span::styled(
                    format!(
                        "{}a{}",
                        crate::hyperlinks::osc8_open(href),
                        crate::hyperlinks::OSC8_CLOSE
                    ),
                    style.body.add_modifier(Modifier::UNDERLINED)
                ),
                Span::styled(format!(" ({destination})"), style.link_url),
            ]
        );
    }
    let plain = render_inline("[a](b\\)", &style);
    assert_eq!(plain.len(), 1);
    assert_eq!(plain[0].content, "[a](b)");
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn the_url_bracket_scrubs_terminal_control_bytes() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let url = "https://x.dev/\u{1b}]52;c;base64";
    let spans = render_inline(&format!("[a]({url})"), &style);
    let bracket = spans.last().expect("bracket span");
    assert_eq!(bracket.content, " (https://x.dev/%1B]52;c;base64)");
    let www = render_inline("www.x.dev/\u{1b}]52;c=base64", &style);
    let bracket = www.last().expect("bracket span");
    assert_eq!(bracket.content, " (http://www.x.dev/%1B]52;c=base64)");
    assert!(
        !bracket.content.contains('\u{1b}'),
        "no raw escape byte in the visible bracket"
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn link_url_bracket_wraps_and_counts_like_text() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let text = "see [docs](https://x.dev/a) tail";
    for width in 1..48 {
        let rows = markdown_row_count(text, width, &style);
        let painted = render_markdown(text, width, &style);
        assert_eq!(painted.len(), rows, "count==paint at width {width}");
    }
    let rows = render_markdown(text, 18, &style);
    let visible: Vec<String> = rows
        .iter()
        .map(|l| {
            l.iter()
                .map(|s| crate::hyperlinks::strip_osc8_content(&s.content))
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        visible,
        vec![
            "see docs".to_string(),
            "(https://x.dev/a)".to_string(),
            "tail".to_string()
        ],
        "the bracket wraps like normal text"
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn long_link_url_wraps_without_breaking_the_clickable_region() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let url = format!("https://x.dev/{}", "a".repeat(40));
    let rows = super::render_markdown(&format!("[docs]({url})"), 12, &style);
    assert!(rows.len() >= 4, "rows: {rows:?}");
    for row in &rows {
        let joined: String = row.iter().map(|s| s.content.as_str()).collect();
        assert!(str_width(&joined) <= 12, "row over the width: {joined:?}");
    }
    let ranges = crate::hyperlinks::frame_link_ranges(&rows);
    assert_eq!(ranges.len(), 1, "one clickable region: {ranges:?}");
    assert_eq!(ranges[0].row, 0);
    assert_eq!(ranges[0].start_col, 0);
    assert_eq!(ranges[0].end_col, str_width("docs"));
    assert_eq!(ranges[0].url, url);
    let visible: String = rows
        .iter()
        .flat_map(|l| l.iter())
        .map(|s| crate::hyperlinks::strip_osc8_content(&s.content))
        .collect();
    assert_eq!(visible, format!("docs({url})"));
    for width in 1..40 {
        assert_eq!(
            markdown_row_count(&format!("[docs]({url})"), width, &style),
            render_markdown(&format!("[docs]({url})"), width, &style).len(),
            "count==paint at width {width}"
        );
    }
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn bare_url_autolinks_osc8() {
    crate::hyperlinks::set_hyperlinks_override(Some(true));
    let style = MarkdownStyle::default();
    let spans = render_inline("see https://x.dev/a?b=1 now", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(
        joined,
        format!(
            "see {}https://x.dev/a?b=1{} now",
            crate::hyperlinks::osc8_open("https://x.dev/a?b=1"),
            crate::hyperlinks::OSC8_CLOSE
        )
    );
    assert_eq!(str_width(&joined), str_width("see https://x.dev/a?b=1 now"));
    assert!(!joined.contains(" ["), "no bracket on a bare url: {joined}");
    assert!(
        spans[1].style.add_modifier.contains(Modifier::UNDERLINED),
        "the bare autolink label underlines: {joined}"
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn bare_url_autolink_trims_trailing_punctuation() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let spans = render_inline("go to https://x.dev/pull/182. now", &style);
    let texts: Vec<&str> = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(texts, vec!["go to ", "https://x.dev/pull/182", ". now"]);
    let spans = render_inline("(see https://x.dev/a(b)) ok", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "(see https://x.dev/a(b)) ok");
    let spans = render_inline("(visit https://x.dev/page, thanks)", &style);
    let texts: Vec<&str> = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(texts, vec!["(visit ", "https://x.dev/page", ", thanks)"]);
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn bare_url_autolink_forms() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let joined = |md: &str| -> String {
        render_inline(md, &style)
            .iter()
            .map(|s| s.content.as_str())
            .collect()
    };
    assert_eq!(joined("ftp://files.x.io/x"), "ftp://files.x.io/x");
    assert_eq!(joined("HTTPS://UPPER.COM/PATH"), "HTTPS://UPPER.COM/PATH");
    assert_eq!(
        joined("midhttps://word.com/break"),
        "midhttps://word.com/break"
    );
    assert_eq!(joined("https://x.dev/a&#39;b"), "https://x.dev/a&#39;b");
    assert_eq!(joined("[https://x.dev](https://x.dev)"), "https://x.dev");
    assert_eq!(
        joined("https://x.dev, and https://y.dev; done"),
        "https://x.dev, and https://y.dev; done"
    );
    assert_eq!(
        joined("not an email: @host, a@b, x@y.z"),
        "not an email: @host, a@b, x@y.z"
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn www_autolink_gains_scheme_and_shows_the_url_without_hyperlinks() {
    let style = MarkdownStyle::default();
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let spans = render_inline("www.example.com/path", &style);
    let texts: Vec<&str> = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(
        texts,
        vec!["www.example.com/path", " (http://www.example.com/path)"]
    );
    assert!(
        spans[0].style.add_modifier.contains(Modifier::UNDERLINED),
        "the legacy autolink label underlines"
    );
    assert_eq!(spans[1].style.fg, style.link_url.fg);
    crate::hyperlinks::set_hyperlinks_override(None);
    crate::hyperlinks::set_hyperlinks_override(Some(true));
    let spans = render_inline("www.example.com/path", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(
        joined,
        format!(
            "{}www.example.com/path{}",
            crate::hyperlinks::osc8_open("http://www.example.com/path"),
            crate::hyperlinks::OSC8_CLOSE
        )
    );
    assert!(
        spans[0].style.add_modifier.contains(Modifier::UNDERLINED),
        "the OSC 8 autolink label underlines"
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn email_autolinks_with_mailto_href() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let spans = render_inline("mail foo.bar+baz@example.com ok", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "mail foo.bar+baz@example.com ok");
    crate::hyperlinks::set_hyperlinks_override(Some(true));
    let spans = render_inline("mail foo@example.com ok", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(
        joined,
        format!(
            "mail {}foo@example.com{} ok",
            crate::hyperlinks::osc8_open("mailto:foo@example.com"),
            crate::hyperlinks::OSC8_CLOSE
        )
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn angle_autolinks_become_links() {
    crate::hyperlinks::set_hyperlinks_override(Some(true));
    let style = MarkdownStyle::default();
    let spans = render_inline("x <https://angle.dev/a> y", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(
        joined,
        format!(
            "x {}https://angle.dev/a{} y",
            crate::hyperlinks::osc8_open("https://angle.dev/a"),
            crate::hyperlinks::OSC8_CLOSE
        )
    );
    let spans = render_inline("<foo.bar@example.org>", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(
        joined,
        format!(
            "{}foo.bar@example.org{}",
            crate::hyperlinks::osc8_open("mailto:foo.bar@example.org"),
            crate::hyperlinks::OSC8_CLOSE
        )
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn bare_url_is_not_autolinked_inside_a_link_label() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let spans = render_inline("[see https://in.dev/x](https://out.dev/y)", &style);
    let texts: Vec<&str> = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(texts, vec!["see https://in.dev/x", " (https://out.dev/y)"]);
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn angle_autolink_inside_link_label_yields_the_terminal_ranges() {
    // marked tokenizes angle autolinks even inside an explicit link label, so the byte stream
    // carries the outer wrap around a label that embeds an inner OSC 8 pair. Terminals keep no
    // region stack: the inner close ends the active region, so the outer label's tail is NOT
    // linked.
    crate::hyperlinks::set_hyperlinks_override(Some(true));
    let style = MarkdownStyle::default();
    let spans = render_inline("[pre <https://inner.dev> post](https://outer.dev)", &style);
    let ranges = crate::hyperlinks::frame_link_ranges(&[spans]);
    assert_eq!(
        ranges,
        vec![
            crate::hyperlinks::LinkRange {
                row: 0,
                start_col: 0,
                end_col: 4,
                url: "https://outer.dev/".to_string(),
            },
            crate::hyperlinks::LinkRange {
                row: 0,
                start_col: 4,
                end_col: 21,
                url: "https://inner.dev/".to_string(),
            },
        ]
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn table_block_renders_boxed_rows() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("| a | b |\n| --- | --- |\n| 1 | 2 |\n\nafter", 40, &style);
    let flat: Vec<String> = lines
        .iter()
        .map(|line| line.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(
        flat,
        vec![
            "┌───┬───┐".to_string(),
            "│ a │ b │".to_string(),
            "├───┼───┤".to_string(),
            "│ 1 │ 2 │".to_string(),
            "└───┴───┘".to_string(),
            String::new(),
            "after".to_string(),
        ]
    );
}

#[test]
fn styled_span_boundaries_keep_their_spaces() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("**Hello.** I can render", 80, &style);
    let joined: String = lines[0].iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "Hello. I can render");
    let spans = render_inline("a **b**   c", &style);
    let wrapped = wrap_spans_to_text(&spans, 40);
    assert_eq!(wrapped, "a b   c");
}

fn wrap_spans_to_text(spans: &[Span], width: usize) -> String {
    let mut lines: Vec<Line> = Vec::new();
    wrap_spans(spans, width, &mut lines);
    lines
        .iter()
        .flat_map(|l| l.iter().map(|s| s.content.as_str()))
        .collect()
}

#[test]
fn wrapping() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("word ".repeat(10).trim(), 20, &style);
    assert!(lines.len() >= 3);
    for l in &lines {
        let w: usize = l.iter().map(|s| str_width(&s.content)).sum();
        assert!(w <= 20, "line too wide: {w}");
    }
}

#[test]
fn quote_block() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("> wisdom", 40, &style);
    assert_eq!(lines[0][0].content, "│ ");
    assert_eq!(lines[0][1].content, "wisdom");
}

#[test]
fn emphasis_renders_chalk_modifiers() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("**b** *i* ~~s~~", 40, &style);
    assert_eq!(lines.len(), 1);
    let spans = &lines[0];
    let find = |content: &str| {
        spans
            .iter()
            .find(|s| s.content == content)
            .unwrap_or_else(|| panic!("no span {content}: {spans:?}"))
    };
    assert_eq!(find("b").style.add_modifier, Modifier::BOLD);
    assert_eq!(find("i").style.add_modifier, Modifier::ITALIC);
    assert_eq!(find("s").style.add_modifier, Modifier::CROSSED_OUT);
    assert_eq!(find("b").style.fg, style.body.fg);
}

#[test]
fn headings_taper_by_level_like_the_theme_functions() {
    let style = MarkdownStyle::default();
    for (md, expected) in [
        ("# one", Modifier::BOLD | Modifier::UNDERLINED),
        ("## two", Modifier::BOLD),
        ("### three", Modifier::BOLD),
        ("#### four", Modifier::BOLD | Modifier::ITALIC),
        ("##### five", Modifier::ITALIC),
        ("###### six", Modifier::ITALIC),
    ] {
        let lines = render_markdown(md, 40, &style);
        let span = &lines[0][0];
        assert_eq!(span.style.fg, style.heading.fg, "{md}");
        assert_eq!(span.style.add_modifier, expected, "{md}");
    }
    let lines = render_markdown("####### seven", 40, &style);
    assert_eq!(lines[0][0].content, "####### seven");
    assert_eq!(lines[0][0].style.fg, style.body.fg);
}

#[test]
fn heading_keeps_inline_code_color() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("# a `c` b", 40, &style);
    let spans = &lines[0];
    let find = |content: &str| {
        spans
            .iter()
            .find(|s| s.content == content)
            .unwrap_or_else(|| panic!("no span {content}: {spans:?}"))
    };
    let code = find("c");
    assert_eq!(code.style.fg, style.code.fg);
    assert_eq!(code.style.add_modifier, Modifier::empty());
    let text = find("a ");
    assert_eq!(text.style.fg, style.heading.fg);
    assert_eq!(
        text.style.add_modifier,
        Modifier::BOLD | Modifier::UNDERLINED
    );
}

#[test]
fn quote_renders_the_ts_style_and_box_border() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("> q **b** `c`", 40, &style);
    let spans = &lines[0];
    assert_eq!(spans[0].content, "│ ");
    assert_eq!(spans[0].style.fg, style.quote_border.fg);
    let find = |content: &str| {
        spans
            .iter()
            .find(|s| s.content == content)
            .unwrap_or_else(|| panic!("no span {content}: {spans:?}"))
    };
    let q = find("q ");
    assert_eq!(q.style.fg, style.quote.fg);
    assert_eq!(q.style.add_modifier, Modifier::ITALIC);
    let b = find("b");
    assert_eq!(b.style.fg, style.quote.fg);
    assert_eq!(b.style.add_modifier, Modifier::BOLD | Modifier::ITALIC);
    let c = find("c");
    assert_eq!(c.style.fg, style.code.fg);
    assert_eq!(c.style.add_modifier, Modifier::ITALIC);
}

#[test]
fn link_fallback_prints_parens_and_parses_titles() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let style = MarkdownStyle::default();
    let lines = render_markdown("[t](https://x.dev/a)", 40, &style);
    let visible: String = lines[0].iter().map(|s| s.content.as_str()).collect();
    assert_eq!(visible, "t (https://x.dev/a)");
    let lines = render_markdown(r#"[t](https://x.dev/a "Title")"#, 40, &style);
    let visible: String = lines[0].iter().map(|s| s.content.as_str()).collect();
    assert_eq!(visible, "t (https://x.dev/a)");
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn hr_caps_at_eighty_columns() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("---", 120, &style);
    assert_eq!(lines[0][0].content.chars().count(), 80);
    let lines = render_markdown("---", 40, &style);
    assert_eq!(lines[0][0].content.chars().count(), 40);
}

#[test]
fn quote_lazy_continuation_stays_inside_the_quote() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("> quoted\ncontinued", 40, &style);
    assert_eq!(lines.len(), 2, "rows: {lines:?}");
    for row in &lines {
        assert_eq!(row[0].content, "│ ", "border on every quote row");
    }
    let joined: String = lines[1]
        .iter()
        .skip(1)
        .map(|s| s.content.as_str())
        .collect();
    assert_eq!(joined, "continued");
    // A new block still escapes the quote (CommonMark lazy rules).
    let lines = render_markdown("> quoted\n- list", 40, &style);
    assert_eq!(lines[1][0].content, "- ");
    let joined: String = lines[1].iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "- list");
}

#[test]
fn quote_blank_line_renders_a_bare_border_row() {
    let style = MarkdownStyle::default();
    let lines = render_markdown("> a\n>\n> b", 40, &style);
    assert_eq!(lines.len(), 3, "rows: {lines:?}");
    assert_eq!(lines[1], vec![Span::styled("│ ", style.quote_border)]);
    let joined: String = lines[2]
        .iter()
        .skip(1)
        .map(|s| s.content.as_str())
        .collect();
    assert_eq!(joined, "b");
}

#[test]
fn nested_lists_render_indented_and_keep_parent_numbering() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("- alpha\n  - beta\n    - gamma\n- delta", 60, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(
        flat,
        vec![
            "- alpha".to_string(),
            "    - beta".to_string(),
            "          - gamma".to_string(),
            "- delta".to_string(),
        ]
    );
    let rows = render_markdown(
        "1. first\n2. second\n   - nested under second\n3. third",
        60,
        &style,
    );
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(
        flat,
        vec![
            "1. first".to_string(),
            "2. second".to_string(),
            "    - nested under second".to_string(),
            "3. third".to_string(),
        ]
    );
}

#[test]
fn an_ordered_list_after_an_unordered_list_is_its_own_block() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("- bullet\n1. ordered", 60, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(flat, vec!["- bullet".to_string(), "1. ordered".to_string()]);
    assert_eq!(rows[1][0].content, "1. ");
    assert_eq!(rows[1][0].style.fg, style.list_bullet.fg);
}

#[test]
fn loose_lists_keep_blank_lines_internal() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("- item one\n\n- item two\n\n- item three", 60, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(
        flat,
        vec![
            "- item one".to_string(),
            "- item two".to_string(),
            "- item three".to_string(),
        ]
    );
    let rows = render_markdown("- item one\n\nafter", 60, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(
        flat,
        vec!["- item one".to_string(), String::new(), "after".to_string()]
    );
}

#[test]
fn list_item_continuation_lines_render_as_their_own_rows() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("- item\n  continued", 60, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(flat, vec!["- item".to_string(), "  continued".to_string()]);
    let rows = render_markdown(
        "- item\n  continued text that is long enough to wrap here",
        22,
        &style,
    );
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(flat[1].trim(), "continued text that");
    for row in &rows {
        let w: usize = row.iter().map(|s| str_width(&s.content)).sum();
        assert!(w <= 22, "row over the width: {w}");
    }
    for width in 1..60 {
        assert_eq!(
            markdown_row_count("- item\n  continued", width, &style),
            render_markdown("- item\n  continued", width, &style).len(),
            "count==paint at width {width}"
        );
    }
}

#[test]
fn punctuation_after_a_styled_span_never_wraps_alone() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("alpha beta **gamma**.", 16, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(flat, vec!["alpha beta".to_string(), "gamma.".to_string()]);
    let rows = render_markdown("alpha beta `code`.", 12, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(flat, vec!["alpha beta".to_string(), "code.".to_string()]);
    for width in 1..40 {
        for text in ["alpha beta **gamma**.", "alpha beta `code`."] {
            assert_eq!(
                markdown_row_count(text, width, &style),
                render_markdown(text, width, &style).len(),
                "count==paint at width {width}"
            );
        }
    }
}

#[test]
fn backslash_escapes_render_the_punctuation_literally() {
    let style = MarkdownStyle::default();
    let spans = render_inline(
        r"\*not emphasis\* snake\_case \#five no code via \` here",
        &style,
    );
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(
        joined,
        r"*not emphasis* snake_case #five no code via ` here"
    );
    for s in &spans {
        assert_eq!(s.style.add_modifier, Modifier::empty(), "{joined}");
    }
    let rows = render_markdown("tail\\\nnext", 40, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(flat, vec!["tail".to_string(), "next".to_string()]);
}

#[test]
fn intraword_underscores_do_not_emphasize() {
    // CommonMark flanking: `_` between word characters can neither open nor
    // close emphasis, so snake_case prose keeps its underscores.
    let style = MarkdownStyle::default();
    let spans = render_inline("intra_word_underscores and snake_case_name", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "intra_word_underscores and snake_case_name");
    for s in &spans {
        assert_eq!(s.style.add_modifier, Modifier::empty(), "{joined}");
    }
    let spans = render_inline("_real italic_ tail", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "real italic tail");
    assert!(spans[0].style.add_modifier.contains(Modifier::ITALIC));
    let spans = render_inline("__bold__ tail", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "bold tail");
    assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
}

#[test]
fn a_triple_close_pairs_the_inner_single_delimiter() {
    let style = MarkdownStyle::default();
    let spans = render_inline("**bold with *nested italic***", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "bold with nested italic");
    for s in &spans {
        assert!(s.style.add_modifier.contains(Modifier::BOLD), "{joined}");
    }
    let inner = spans
        .iter()
        .find(|s| s.content.contains("nested italic"))
        .expect("inner span");
    assert!(inner.style.add_modifier.contains(Modifier::ITALIC));
}

#[test]
fn tilde_fences_render_as_code_blocks() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("~~~\nplain code\n~~~", 40, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(flat.len(), 1, "rows: {flat:?}");
    assert_eq!(flat[0].trim(), "plain code");
    let code_spans: Vec<&crate::Span> = rows[0]
        .iter()
        .filter(|s| !s.content.trim().is_empty())
        .collect();
    assert!(code_spans.iter().all(|s| s.style.fg == style.code_block.fg));
    for width in 1..40 {
        assert_eq!(
            markdown_row_count("~~~\nplain code\n~~~", width, &style),
            render_markdown("~~~\nplain code\n~~~", width, &style).len(),
            "count==paint at width {width}"
        );
    }
}

#[test]
fn images_render_their_alt_text_only() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("An image ![alt text](https://x.dev/i.png) here", 40, &style);
    let flat: String = rows[0].iter().map(|s| s.content.as_str()).collect();
    assert_eq!(flat, "An image alt text here");
    for s in &rows[0] {
        assert!(
            !s.style.add_modifier.contains(Modifier::UNDERLINED),
            "{flat}"
        );
    }
    let spans = render_markdown("![only](https://x.dev/b.png)", 40, &style);
    let flat: String = spans[0].iter().map(|s| s.content.as_str()).collect();
    assert_eq!(flat, "only");
}

#[test]
fn a_bare_hash_renders_an_empty_heading_row() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("#\n\nafter", 40, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(
        flat,
        vec![String::new(), String::new(), "after".to_string()]
    );
}

#[test]
fn a_glued_word_wider_than_the_row_wraps_to_the_next_row() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("abcd`ef`", 4, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(flat, vec!["abcd".to_string(), "ef".to_string()]);
    for row in &rows {
        let w: usize = row.iter().map(|s| str_width(&s.content)).sum();
        assert!(w <= 4, "row over the width: {w}");
    }
    for width in 1..12 {
        assert_eq!(
            markdown_row_count("abcd`ef`", width, &style),
            render_markdown("abcd`ef`", width, &style).len(),
            "count==paint at width {width}"
        );
    }
}

#[test]
fn continuation_after_a_nested_list_keeps_source_order() {
    let style = MarkdownStyle::default();
    let rows = render_markdown("- parent\n  - child\n  after", 60, &style);
    let flat: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert_eq!(
        flat,
        vec![
            "- parent".to_string(),
            "    - child".to_string(),
            "after".to_string(),
        ]
    );
    for width in 1..60 {
        assert_eq!(
            markdown_row_count("- parent\n  - child\n  after", width, &style),
            render_markdown("- parent\n  - child\n  after", width, &style).len(),
            "count==paint at width {width}"
        );
    }
}

#[test]
fn an_underscore_opener_keeps_searching_for_a_closer() {
    let style = MarkdownStyle::default();
    let spans = render_inline("_foo_bar_", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "foo_bar");
    assert!(spans[0].style.add_modifier.contains(Modifier::ITALIC));
    let spans = render_inline("snake_case_name", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "snake_case_name");
    for s in &spans {
        assert_eq!(s.style.add_modifier, Modifier::empty());
    }
}

#[test]
fn an_escaped_bang_before_a_link_is_not_an_image() {
    let style = MarkdownStyle::default();
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let spans = render_inline(r"Wow\![docs](https://x.dev/a)", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "Wow!docs (https://x.dev/a)");
    assert!(spans
        .iter()
        .any(|s| s.style.add_modifier.contains(Modifier::UNDERLINED)));
    crate::hyperlinks::set_hyperlinks_override(None);
    let spans = render_inline("![alt](https://x.dev/b)", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "alt");
    let spans = render_inline(r"\\![alt](https://x.dev/c)", &style);
    let joined: String = spans.iter().map(|s| s.content.as_str()).collect();
    assert_eq!(joined, "\\alt");
}

#[test]
fn painted_cells_hold_no_control_characters_and_match_the_measured_width() {
    let text = "a\x07b\x08c\x1b[31md\x0be\u{9b}f\x1b[2Jg\x1bch\x1b[?1049li\x1b]0;title\x07j\x1bPq\x1b\\k\x7fl\u{85}m\tn";
    let line: Line = vec![Span::raw(text)];
    let area = ratatui::layout::Rect::new(0, 0, 30, 1);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    ratatui::widgets::Widget::render(to_ratatui_line(&line), area, &mut buffer);
    let cells: Vec<&str> = (0..area.width).map(|x| buffer[(x, 0)].symbol()).collect();
    assert!(
        cells.iter().all(|cell| !cell.chars().any(char::is_control)),
        "{cells:?}"
    );
    assert_eq!(cells.concat().trim_end(), "abcdefgchijklm   n");
    assert_eq!(str_width(text), "abcdefgchijklm   n".len());
}

#[test]
fn screen_clearing_sequences_in_message_text_never_reach_the_terminal() {
    #[derive(Clone, Default)]
    struct Sink(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let text = "keep\x1b[2Jone\x1b[3Jtwo\x1bcthree\x1b[?1049lfour";
    let sink = Sink::default();
    let area = ratatui::layout::Rect::new(0, 0, 40, 1);
    let mut terminal = ratatui::Terminal::with_options(
        ratatui::backend::CrosstermBackend::new(sink.clone()),
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(area),
        },
    )
    .unwrap();
    terminal
        .draw(|frame| frame.render_widget(to_ratatui_line(&vec![Span::raw(text)]), area))
        .unwrap();
    let bytes = String::from_utf8(sink.0.borrow().clone()).unwrap();
    let mut visible = String::new();
    let mut rest = bytes.as_str();
    while let Some(c) = rest.chars().next() {
        if let Some(len) = crate::width::escape_len(rest) {
            let sequence = &rest[..len];
            assert!(
                sequence.ends_with('H')
                    || sequence.ends_with('m')
                    || matches!(sequence, "\x1b[?25l" | "\x1b[?25h"),
                "{sequence:?} reached the terminal"
            );
            rest = &rest[len..];
            continue;
        }
        assert!(!c.is_control(), "{c:?} reached the terminal");
        visible.push(c);
        rest = &rest[c.len_utf8()..];
    }
    assert_eq!(visible.trim_end(), "keeponetwocthreefour");
}
