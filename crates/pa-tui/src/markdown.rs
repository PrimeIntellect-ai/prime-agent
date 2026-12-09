mod geometry;
pub(crate) use geometry::{markdown_row_count, markdown_row_count_tagged};
mod inline;
#[cfg(test)]
mod tests;

pub use inline::render_inline;

use crate::tool_card::highlight::{highlight_bash, highlight_python, SyntaxPalette};
use crate::width::str_width;
use crate::{Line, Span};
use ratatui::style::{Modifier, Style};
use ratatui::text as rt;

#[derive(Debug, Clone)]
pub struct MarkdownStyle {
    pub body: Style,
    pub heading: Style,
    pub link: Style,
    pub link_url: Style,
    pub code: Style,
    pub code_block: Style,
    pub code_block_border: Style,
    pub quote: Style,
    pub quote_border: Style,
    pub hr: Style,
    pub list_bullet: Style,
    pub bold: Modifier,
    pub italic: Modifier,
    pub strikethrough: Modifier,
    pub code_block_indent: String,
    pub(crate) syntax: Option<SyntaxPalette>,
    pub(crate) link_base_url: Option<url::Url>,
}

impl Default for MarkdownStyle {
    fn default() -> Self {
        Self::from_theme(&crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ))
    }
}

impl MarkdownStyle {
    #[must_use]
    pub fn from_theme(theme: &crate::theme::Theme) -> Self {
        use crate::theme::ThemeColor as C;
        Self {
            body: theme.fg_style(C::MdBody),
            heading: theme.fg_style(C::MdHeading),
            link: theme.fg_style(C::MdLink),
            link_url: theme.fg_style(C::MdLinkUrl),
            code: theme.fg_style(C::MdCode),
            code_block: theme.fg_style(C::MdCodeBlock),
            code_block_border: theme.fg_style(C::MdCodeBlockBorder),
            quote: theme.fg_style(C::MdQuote),
            quote_border: theme.fg_style(C::MdQuoteBorder),
            hr: theme.fg_style(C::MdHr),
            list_bullet: theme.fg_style(C::MdListBullet),
            bold: Modifier::BOLD,
            italic: Modifier::ITALIC,
            strikethrough: Modifier::CROSSED_OUT,
            code_block_indent: "  ".to_string(),
            syntax: Some(SyntaxPalette::from_theme(theme)),
            link_base_url: None,
        }
    }
}

#[must_use]
pub fn render_markdown(text: &str, width: usize, style: &MarkdownStyle) -> Vec<Line> {
    render_markdown_tagged(text, width, style, "", &mut MarkdownBlockCache::default())
}

pub fn render_markdown_tagged(
    text: &str,
    width: usize,
    style: &MarkdownStyle,
    style_tag: &str,
    cache: &mut MarkdownBlockCache,
) -> Vec<Line> {
    let content_width = width.max(1);
    if text.trim().is_empty() {
        return Vec::new();
    }
    let normalized = normalize_source(text);
    let mut lines: Vec<Line> = Vec::new();
    let blocks = parse_blocks(&normalized);
    for (i, block) in blocks.iter().enumerate() {
        let next = blocks.get(i + 1);
        if block.sep_blank {
            lines.push(Vec::new());
        }
        let key = block_cache_key(
            style_tag,
            &blocks,
            i,
            content_width,
            style.link_base_url.as_ref(),
        );
        if let Some(cached) = key.as_ref().and_then(|key| cache.0.get(key)) {
            lines.extend_from_slice(cached);
            continue;
        }
        match key {
            Some(key) => {
                let mut rendered = Vec::new();
                render_block(block, next, content_width, style, &mut rendered);
                lines.extend_from_slice(&rendered);
                rendered.shrink_to_fit();
                cache.0.insert(key, rendered);
            }
            None => render_block(block, next, content_width, style, &mut lines),
        }
    }
    lines
}

fn normalize_source(text: &str) -> String {
    crate::ansi::strip_ansi(text).replace('\t', "   ")
}

#[derive(Default)]
pub struct MarkdownBlockCache(std::collections::HashMap<BlockKey, Vec<Line>>);

#[derive(PartialEq, Eq, Hash)]
struct BlockKey {
    link_base_url: Option<url::Url>,
    style_tag: String,
    width: usize,
    kind: BlockKind,
    lines: Vec<String>,
    blank_after: [bool; 2],
}

fn block_cache_key(
    style_tag: &str,
    blocks: &[Block],
    index: usize,
    width: usize,
    link_base_url: Option<&url::Url>,
) -> Option<BlockKey> {
    if index + 1 == blocks.len() {
        return None;
    }
    let next = blocks.get(index + 1);
    let block = &blocks[index];
    Some(BlockKey {
        link_base_url: link_base_url.cloned(),
        style_tag: style_tag.to_string(),
        width,
        kind: block.kind.clone(),
        lines: block.lines.clone(),
        blank_after: [
            geometry::blank_after(next, false),
            geometry::blank_after(next, true),
        ],
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ListBlock {
    ordered: bool,
    start: usize,
    items: Vec<ListItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ListPart {
    Text(String),
    LazyText(String),
    List(ListBlock),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ListItem {
    parts: Vec<ListPart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum BlockKind {
    Heading {
        depth: usize,
    },
    Paragraph,
    Code {
        lang: Option<String>,
    },
    List(ListBlock),
    Quote,
    Hr,
    Table {
        header: Vec<String>,
        rows: Vec<Vec<String>>,
    },
}

#[derive(Debug, Clone)]
struct Block {
    kind: BlockKind,
    sep_blank: bool,
    lines: Vec<String>,
}

fn parse_blocks(text: &str) -> Vec<Block> {
    parse_blocks_with_starts(text).0
}

pub(crate) fn fenced_code_blocks(text: &str, lang: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let (blocks, starts) = parse_blocks_with_starts(&normalize_source(text));
    let line_count = text.lines().count();
    blocks
        .iter()
        .enumerate()
        .filter_map(|(index, block)| {
            let BlockKind::Code { lang: Some(info) } = &block.kind else {
                return None;
            };
            if info.split_whitespace().next() != Some(lang) {
                return None;
            }
            let end = starts.get(index + 1).copied().unwrap_or(line_count);
            let mut code = String::new();
            for line in &block.lines {
                code.push_str(line);
                code.push('\n');
            }
            Some((starts[index]..end, code))
        })
        .collect()
}

fn parse_blocks_with_starts(text: &str) -> (Vec<Block>, Vec<usize>) {
    let src_lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i < src_lines.len() {
        let line = src_lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        starts.push(i);
        let sep_blank = i > 0
            && src_lines[..i]
                .iter()
                .rev()
                .take_while(|l| l.trim().is_empty())
                .count()
                > 0;
        if let Some(fence) = trimmed
            .strip_prefix("```")
            .map(|rest| (rest, "```"))
            .or_else(|| trimmed.strip_prefix("~~~").map(|rest| (rest, "~~~")))
        {
            let (fence, closer) = fence;
            let lang = if fence.is_empty() {
                None
            } else {
                Some(fence.trim().to_string())
            };
            let mut code = Vec::new();
            i += 1;
            while i < src_lines.len() && !src_lines[i].trim().starts_with(closer) {
                code.push(src_lines[i].to_string());
                i += 1;
            }
            i += 1;
            blocks.push(Block {
                kind: BlockKind::Code { lang },
                sep_blank,
                lines: code,
            });
            continue;
        }
        let hashes = trimmed.chars().take_while(|&c| c == '#').count();
        if heading_marker(trimmed) && hashes <= 6 {
            let content = trimmed
                .get(hashes + 1..)
                .map_or_else(String::new, std::string::ToString::to_string);
            blocks.push(Block {
                kind: BlockKind::Heading { depth: hashes },
                sep_blank,
                lines: vec![content],
            });
            i += 1;
            continue;
        }
        if is_hr(trimmed) {
            blocks.push(Block {
                kind: BlockKind::Hr,
                sep_blank,
                lines: Vec::new(),
            });
            i += 1;
            continue;
        }
        if trimmed.starts_with('>') {
            let mut qlines = Vec::new();
            while i < src_lines.len() {
                let t = src_lines[i].trim();
                if t.is_empty() {
                    break;
                }
                if let Some(q) = t.strip_prefix('>') {
                    qlines.push(q.trim_start().to_string());
                    i += 1;
                    continue;
                }
                if interrupts_paragraph(t, src_lines.get(i + 1)) {
                    break;
                }
                qlines.push(t.to_string());
                i += 1;
            }
            blocks.push(Block {
                kind: BlockKind::Quote,
                sep_blank,
                lines: qlines,
            });
            continue;
        }
        if let Some((ordered, start)) = list_marker(trimmed) {
            let indent = line.len() - line.trim_start().len();
            let first = ListItem {
                parts: vec![ListPart::Text(trimmed[marker_width(trimmed)..].to_string())],
            };
            let content_col = indent + marker_width(trimmed);
            i += 1;
            let list = parse_list_level(
                &src_lines,
                &mut i,
                first,
                ordered,
                start,
                ListNesting { indent, depth: 0 },
                content_col,
            );
            blocks.push(Block {
                kind: BlockKind::List(list),
                sep_blank,
                lines: Vec::new(),
            });
            continue;
        }
        if crate::markdown_table::is_table_start(trimmed, src_lines.get(i + 1)) {
            let table = crate::markdown_table::parse_table_block(&src_lines, &mut i);
            blocks.push(Block {
                kind: BlockKind::Table {
                    header: table.header,
                    rows: table.rows,
                },
                sep_blank,
                lines: table.raw,
            });
            continue;
        }
        let mut para_lines = vec![trimmed.to_string()];
        let mut last_raw = line;
        i += 1;
        while i < src_lines.len() {
            let l = src_lines[i];
            let t = l.trim();
            if t.is_empty() || interrupts_paragraph(t, src_lines.get(i + 1)) {
                break;
            }
            para_lines.push(t.to_string());
            last_raw = l;
            i += 1;
        }
        let hard_break_count = para_lines.len().saturating_sub(1);
        for line in para_lines.iter_mut().take(hard_break_count) {
            let backslashes = line.chars().rev().take_while(|&c| c == '\\').count();
            if backslashes % 2 == 1 {
                line.pop();
            }
        }
        let last = para_lines.last_mut().expect("paragraph has a line");
        last.push_str(&last_raw[last_raw.trim_end().len()..]);
        blocks.push(Block {
            kind: BlockKind::Paragraph,
            sep_blank,
            lines: para_lines,
        });
    }
    (blocks, starts)
}

/// A heading line start: `#`s followed by a space (the depth cap lives where the
/// heading is parsed).
pub(crate) fn heading_marker(t: &str) -> bool {
    let hashes = t.chars().take_while(|&c| c == '#').count();
    hashes > 0 && (t.len() == hashes || t.as_bytes()[hashes] == b' ')
}

pub(crate) fn is_hr(t: &str) -> bool {
    let chars: Vec<char> = t.chars().filter(|&c| c != ' ').collect();
    (chars.len() >= 3)
        && chars.iter().all(|&c| c == '-' || c == '*' || c == '_')
        && (chars[0] == '-' || chars[0] == '*' || chars[0] == '_')
}

fn interrupts_paragraph(t: &str, next: Option<&&str>) -> bool {
    t.starts_with("```")
        || t.starts_with("~~~")
        || t.starts_with('>')
        || t.starts_with('#')
        || list_marker(t).is_some()
        || is_hr(t)
        || crate::markdown_table::is_table_start(t, next)
}

pub(crate) fn list_marker(t: &str) -> Option<(bool, usize)> {
    if let Some(rest) = t.strip_prefix("- ") {
        let _ = rest;
        return Some((false, 0));
    }
    if let Some(rest) = t.strip_prefix("* ") {
        let _ = rest;
        return Some((false, 0));
    }
    let digits: String = t.chars().take_while(char::is_ascii_digit).collect();
    if !digits.is_empty() {
        let after = &t[digits.len()..];
        if let Some(rest) = after.strip_prefix(". ") {
            let _ = rest;
            let n: usize = digits.parse().ok()?;
            return Some((true, n));
        }
    }
    None
}

fn marker_width(t: &str) -> usize {
    if t.starts_with("- ") || t.starts_with("* ") {
        2
    } else {
        t.find(". ").map_or(t.len(), |p| p + 2)
    }
}

fn list_bullet(ordered: bool, start: usize, index: usize) -> String {
    if ordered {
        format!("{}. ", start + index)
    } else {
        "- ".to_string()
    }
}

fn list_level_geometry(depth: usize, outer: usize) -> (usize, usize) {
    (outer + 2 * depth, outer + 2 * depth + 2)
}

fn list_line_budget(
    width: usize,
    indent_len: usize,
    bullet_width: usize,
    first_line: bool,
) -> usize {
    let used = if first_line {
        indent_len + bullet_width
    } else {
        indent_len + 2
    };
    width.saturating_sub(used).max(1)
}

#[derive(Clone, Copy)]
struct ListNesting {
    indent: usize,
    depth: usize,
}

fn parse_list_level(
    src_lines: &[&str],
    i: &mut usize,
    first: ListItem,
    ordered: bool,
    start: usize,
    nesting: ListNesting,
    first_content_col: usize,
) -> ListBlock {
    let ListNesting { indent, depth } = nesting;
    let mut items = vec![first];
    let mut content_col = first_content_col;
    let mut pending_blank: Option<usize> = None;
    while *i < src_lines.len() {
        let line = src_lines[*i];
        let t = line.trim();
        let line_indent = line.len() - line.trim_start().len();
        if t.is_empty() {
            pending_blank.get_or_insert(*i);
            *i += 1;
            continue;
        }
        if let Some((child_ordered, child_start)) = list_marker(t) {
            let marker_w = marker_width(t);
            if line_indent >= content_col {
                if depth >= 64 {
                    items
                        .last_mut()
                        .expect("the level has its first item")
                        .parts
                        .push(ListPart::Text(t.to_string()));
                    pending_blank = None;
                    *i += 1;
                    continue;
                }
                let child_first = ListItem {
                    parts: vec![ListPart::Text(t[marker_w..].to_string())],
                };
                *i += 1;
                let child = parse_list_level(
                    src_lines,
                    i,
                    child_first,
                    child_ordered,
                    child_start,
                    ListNesting {
                        indent: line_indent,
                        depth: depth + 1,
                    },
                    line_indent + marker_w,
                );
                items
                    .last_mut()
                    .expect("the level has its first item")
                    .parts
                    .push(ListPart::List(child));
                pending_blank = None;
                continue;
            }
            if child_ordered == ordered
                && (line_indent == indent || (line_indent > indent && line_indent < content_col))
            {
                items.push(ListItem {
                    parts: vec![ListPart::Text(t[marker_w..].to_string())],
                });
                content_col = line_indent + marker_w;
                pending_blank = None;
                *i += 1;
                continue;
            }
            break;
        }
        if line_indent >= content_col {
            items
                .last_mut()
                .expect("the level has its first item")
                .parts
                .push(ListPart::Text(t.to_string()));
            pending_blank = None;
            *i += 1;
            continue;
        }
        if depth > 0 && pending_blank.is_none() && !interrupts_paragraph(t, src_lines.get(*i + 1)) {
            items
                .last_mut()
                .expect("the level has its first item")
                .parts
                .push(ListPart::LazyText(t.to_string()));
            *i += 1;
            continue;
        }
        break;
    }
    if let Some(blank) = pending_blank {
        *i = blank;
    }
    ListBlock {
        ordered,
        start,
        items,
    }
}

/// The fence language's highlighter. TS `highlightCode` validates through highlight.js
/// `getLanguage(name)`, which lowercases and matches the grammar's registered names and aliases
/// (python registers `python` with `py`, `gyp`, `ipython`; bash registers `bash` with `sh`,
/// `zsh`; `shell` maps to bash here too). `lang` here is marked's whole trimmed info string, so
/// ```` ```python foo=1 ```` stays uniform; only these exact spellings highlight.
fn highlighter(lang: &str) -> Option<fn(&str, &SyntaxPalette) -> Vec<Line>> {
    match lang.to_ascii_lowercase().as_str() {
        "python" | "py" | "gyp" | "ipython" => Some(highlight_python),
        "bash" | "sh" | "shell" | "zsh" => Some(highlight_bash),
        _ => None,
    }
}

fn highlighted_code_lines(
    block: &Block,
    lang: Option<&str>,
    style: &MarkdownStyle,
) -> Option<Vec<Line>> {
    let palette = style.syntax.as_ref()?;
    let highlight = lang.and_then(highlighter)?;
    if block.lines.is_empty() {
        return None;
    }
    Some(highlight(&block.lines.join("\n"), palette))
}

fn code_rows(block: &Block, lang: Option<&str>, style: &MarkdownStyle) -> Vec<Line> {
    let indent = style.code_block_indent.as_str();
    let lines = highlighted_code_lines(block, lang, style).unwrap_or_else(|| {
        block
            .lines
            .iter()
            .map(|line| vec![Span::styled(line.clone(), style.code_block)])
            .collect()
    });
    if lines.is_empty() {
        return vec![vec![Span::raw(indent)]];
    }
    lines
        .into_iter()
        .map(|line| {
            let mut row: Line = vec![Span::raw(indent)];
            row.extend(line);
            row
        })
        .collect()
}

fn heading_spans(text: &str, depth: usize, style: &MarkdownStyle) -> Vec<Span> {
    let (mut spans, url_slots, code_slots) = inline::render_inline_tracked(text, style);
    let taper = style.heading.add_modifier(match depth {
        1 => Modifier::BOLD | Modifier::UNDERLINED,
        2 | 3 => Modifier::BOLD,
        4 => Modifier::BOLD | Modifier::ITALIC,
        _ => Modifier::ITALIC,
    });
    let mut url_slot = 0;
    let mut code_slot = 0;
    for (i, s) in spans.iter_mut().enumerate() {
        if url_slots.get(url_slot) == Some(&i) {
            url_slot += 1;
            continue;
        }
        if code_slots.get(code_slot) == Some(&i) {
            code_slot += 1;
            continue;
        }
        let underlined = s.style.add_modifier.contains(Modifier::UNDERLINED);
        s.style = taper;
        if underlined {
            s.style = s.style.add_modifier(Modifier::UNDERLINED);
        }
    }
    spans
}

fn render_block(
    block: &Block,
    next: Option<&Block>,
    width: usize,
    style: &MarkdownStyle,
    out: &mut Vec<Line>,
) {
    let blank_after = |exclude_lists| geometry::blank_after(next, exclude_lists);
    match &block.kind {
        BlockKind::Heading { depth } => {
            let text = block.lines.first().cloned().unwrap_or_default();
            let spans = heading_spans(&text, *depth, style);
            wrap_spans(&spans, width, out);
            if blank_after(false) {
                out.push(Vec::new());
            }
        }
        BlockKind::Paragraph => {
            for text in &block.lines {
                let spans = inline::render_inline_tracked(text, style).0;
                wrap_spans(&spans, width, out);
            }
            if blank_after(true) {
                out.push(Vec::new());
            }
        }
        BlockKind::Code { lang } => {
            for row in code_rows(block, lang.as_deref(), style) {
                wrap_spans(&row, width, out);
            }
            if blank_after(false) {
                out.push(Vec::new());
            }
        }
        BlockKind::List(list) => {
            render_list_level(list, 0, 0, width, style, out);
            if blank_after(true) {
                out.push(Vec::new());
            }
        }
        BlockKind::Quote => {
            for line in &block.lines {
                let (spans, url_slots, code_slots) = inline::render_inline_tracked(line, style);
                let mut quote_spans: Vec<Span> = Vec::new();
                for (i, mut s) in spans.into_iter().enumerate() {
                    if s.content.is_empty() {
                        continue;
                    }
                    s.style = s.style.add_modifier(Modifier::ITALIC);
                    if !url_slots.contains(&i) && !code_slots.contains(&i) {
                        s.style.fg = style.quote.fg;
                    }
                    quote_spans.push(s);
                }
                wrap_quote(&quote_spans, width, style, out);
            }
        }
        BlockKind::Hr => {
            let bar: String = "─".repeat(width.min(80));
            out.push(vec![Span::styled(bar, style.hr)]);
        }
        BlockKind::Table { header, rows } => {
            crate::markdown_table::render_table(header, rows, &block.lines, width, style, out);
            if blank_after(false) {
                out.push(Vec::new());
            }
        }
    }
}

#[derive(Debug)]
pub(super) enum WrapToken {
    Gap(String, Style),
    Word(Vec<(String, Style)>),
}

#[must_use]
pub(super) fn tokenize_spans(spans: &[Span]) -> Vec<WrapToken> {
    let mut tokens: Vec<WrapToken> = Vec::new();
    for span in spans {
        let mut word = String::new();
        for ch in span.content.chars() {
            if ch == ' ' {
                if !word.is_empty() {
                    push_word(&mut tokens, std::mem::take(&mut word), span.style);
                }
                match tokens.last_mut() {
                    Some(WrapToken::Gap(text, _)) => text.push(' '),
                    _ => tokens.push(WrapToken::Gap(" ".to_string(), span.style)),
                }
            } else {
                word.push(ch);
            }
        }
        if !word.is_empty() {
            push_word(&mut tokens, word, span.style);
        }
    }
    tokens
}

fn push_word_piece(
    text: &str,
    style: Style,
    width: usize,
    col: &mut usize,
    out: &mut geometry::WrapOutput<'_>,
) {
    let mut rest: &str = text;
    let mut rest_width = str_width(rest);
    loop {
        if rest_width + *col <= width {
            if str_width(rest) + *col <= width {
                break;
            }
            rest_width = str_width(rest);
        }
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
            if tw + cw + *col > width {
                break;
            }
            take.push(c);
            tw += cw;
            taken += c.len_utf8();
        }
        if take.is_empty() {
            if *col > 0 {
                out.finish_row(false);
                *col = 0;
                continue;
            }
            break;
        }
        out.push(&take, style);
        out.finish_row(false);
        *col = 0;
        rest = &rest[taken..];
        rest_width -= tw;
    }
    *col += str_width(rest);
    out.push(rest, style);
}

fn push_word(tokens: &mut Vec<WrapToken>, text: String, style: Style) {
    match tokens.last_mut() {
        Some(WrapToken::Word(pieces)) => pieces.push((text, style)),
        _ => tokens.push(WrapToken::Word(vec![(text, style)])),
    }
}

pub fn wrap_spans(spans: &[Span], width: usize, out: &mut Vec<Line>) {
    wrap_spans_into(spans, width, &mut geometry::WrapOutput::render(out));
}

pub(crate) fn wrapped_span_count(spans: &[Span], width: usize) -> usize {
    let mut output = geometry::WrapOutput::count();
    wrap_spans_into(spans, width, &mut output);
    output.rows
}

fn wrap_spans_into(spans: &[Span], width: usize, out: &mut geometry::WrapOutput<'_>) {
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
    let tokens = tokenize_spans(spans);

    let mut col = 0usize;
    let mut i = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            WrapToken::Word(pieces) => {
                let w: usize = pieces.iter().map(|(t, _)| str_width(t)).sum();
                if col + w > width && out.has_content {
                    out.finish_row(true);
                    col = 0;
                }
                for (piece, style) in pieces {
                    push_word_piece(piece, *style, width, &mut col, out);
                }
            }
            WrapToken::Gap(text, style) => {
                let w = str_width(text);
                if col + w > width && out.has_content {
                    out.finish_row(true);
                    col = 0;
                    if text.trim().is_empty() {
                        i += 1;
                        continue;
                    }
                }
                push_word_piece(text, *style, width, &mut col, out);
            }
        }
        i += 1;
    }
    out.finish_row(false);
}

fn list_row_count(
    list: &ListBlock,
    depth: usize,
    outer: usize,
    width: usize,
    style: &MarkdownStyle,
) -> usize {
    let (indent_len, child_outer) = list_level_geometry(depth, outer);
    let mut count = 0;
    for (index, item) in list.items.iter().enumerate() {
        let bullet_width = str_width(&list_bullet(list.ordered, list.start, index));
        let mut item_count = 0;
        let mut first_part = true;
        for part in &item.parts {
            match part {
                ListPart::Text(text) => {
                    let budget = list_line_budget(width, indent_len, bullet_width, first_part);
                    item_count += wrapped_span_count(&render_inline(text, style), budget);
                    first_part = false;
                }
                ListPart::List(child) => {
                    item_count += list_row_count(child, depth + 1, child_outer, width, style);
                    first_part = false;
                }
                ListPart::LazyText(text) => {
                    item_count += wrapped_span_count(&render_inline(text, style), width);
                    first_part = false;
                }
            }
        }
        count += item_count.max(1);
    }
    count
}

fn render_list_level(
    list: &ListBlock,
    depth: usize,
    outer: usize,
    width: usize,
    style: &MarkdownStyle,
    out: &mut Vec<Line>,
) {
    let (indent_len, child_outer) = list_level_geometry(depth, outer);
    let indent = " ".repeat(indent_len);
    for (index, item) in list.items.iter().enumerate() {
        let bullet = list_bullet(list.ordered, list.start, index);
        let bullet_width = str_width(&bullet);
        let mut item_rows: Vec<Line> = Vec::new();
        let mut first_part = true;
        for part in &item.parts {
            match part {
                ListPart::Text(text) => {
                    let spans = inline::render_inline_tracked(text, style).0;
                    let mut wrapped: Vec<Line> = Vec::new();
                    if first_part {
                        let budget = list_line_budget(width, indent_len, bullet_width, true);
                        wrap_spans(&spans, budget, &mut wrapped);
                        for (k, line) in wrapped.into_iter().enumerate() {
                            let mut row: Line = Vec::new();
                            if !indent.is_empty() {
                                row.push(Span::raw(indent.clone()));
                            }
                            if k == 0 {
                                row.push(Span::styled(bullet.clone(), style.list_bullet));
                            } else {
                                row.push(Span::raw(" ".repeat(bullet_width)));
                            }
                            row.extend(line);
                            item_rows.push(row);
                        }
                    } else {
                        let sub_indent = format!("{indent}  ");
                        let budget = list_line_budget(width, indent_len, bullet_width, false);
                        wrap_spans(&spans, budget, &mut wrapped);
                        for line in wrapped {
                            let mut row = vec![Span::raw(sub_indent.clone())];
                            row.extend(line);
                            item_rows.push(row);
                        }
                    }
                    first_part = false;
                }
                ListPart::List(child) => {
                    render_list_level(child, depth + 1, child_outer, width, style, &mut item_rows);
                    first_part = false;
                }
                ListPart::LazyText(text) => {
                    wrap_spans(&render_inline(text, style), width, &mut item_rows);
                    first_part = false;
                }
            }
        }
        if item_rows.is_empty() {
            let mut row: Line = Vec::new();
            if !indent.is_empty() {
                row.push(Span::raw(indent.clone()));
            }
            row.push(Span::styled(bullet, style.list_bullet));
            out.push(row);
        } else {
            out.extend(item_rows);
        }
    }
}

fn wrap_quote(spans: &[Span], width: usize, style: &MarkdownStyle, out: &mut Vec<Line>) {
    let quote_width = width.saturating_sub(2).max(1);
    let mut wrapped: Vec<Line> = Vec::new();
    wrap_spans(spans, quote_width, &mut wrapped);
    for line in wrapped {
        let mut l = vec![Span::styled("│ ", style.quote_border)];
        l.extend(line);
        out.push(l);
    }
}

#[must_use]
pub fn to_ratatui_line(line: &Line) -> rt::Line<'static> {
    let spans: Vec<rt::Span<'static>> = line
        .iter()
        .map(|s| rt::Span::styled(crate::width::normalize_terminal_output(&s.content), s.style))
        .collect();
    rt::Line::from(spans)
}
