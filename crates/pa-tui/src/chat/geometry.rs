//! Shared chat framing decisions and count-only geometry.
use super::{AssistantMessage, Detail, MessageBlock};
use crate::markdown::{
    markdown_row_count, markdown_row_count_tagged, MarkdownBlockCache, MarkdownStyle,
};
use crate::theme::{Theme, ThemeColor};

pub(super) fn user_mask(text: &str) -> crate::prompt_highlight::PromptTokenMask {
    let (command_end, include_bare_separator) =
        crate::prompt_highlight::user_message_command_span(text);
    crate::prompt_highlight::PromptTokenMask::new(text, command_end, include_bare_separator)
}

pub(super) fn visible_blocks(message: &AssistantMessage, detail: Detail) -> Vec<&MessageBlock> {
    message
        .blocks
        .iter()
        .filter(|block| match block {
            MessageBlock::Thinking(text) => detail.show_thinking() && !text.trim().is_empty(),
            MessageBlock::Text(text) => !text.trim().is_empty(),
        })
        .collect()
}

pub(super) fn trailing_space(
    message: &AssistantMessage,
    has_visible_content: bool,
    preceded_by_tool_activity: bool,
) -> bool {
    message.has_tool_calls && (has_visible_content || message.aborted || !preceded_by_tool_activity)
}

/// The cache tag the dim thinking block renders and counts under: one
/// definition for `chat.rs`'s render call and the count below, so the
/// rows the paint caches are exactly the rows the count replays.
pub(super) const THINKING_CACHE_TAG: &str = "dim";

pub(super) fn thinking_style(md: &MarkdownStyle, theme: &Theme) -> MarkdownStyle {
    let mut md = md.clone();
    // Thinking blocks never render inline Markdown images: they fall
    // back to the normal inline text just like user messages.
    md.enable_image_blocks = false;
    let dim = theme.fg_style(ThemeColor::Dim);
    // TS `getThinkingMarkdownTheme` replaces `highlightCode` with uniform
    // dim lines: the thinking code blocks never highlight.
    md.syntax = None;
    md.body = dim;
    md.heading = dim;
    md.link = dim;
    md.link_url = dim;
    md.code = dim;
    md.code_block = dim;
    md.code_block_border = dim;
    md.quote = dim;
    md.quote_border = dim;
    md.hr = dim;
    md.list_bullet = dim;
    // Thinking blocks never render mermaid as a diagram: a `` ```mermaid ``
    // fence inside thinking stays a raw (dim) code block.
    md.mermaid_mode = crate::markdown::MermaidMode::Off;
    md
}

pub(crate) fn user_block_row_count(
    text: &str,
    theme: &Theme,
    code_block_indent: &str,
    width: usize,
) -> usize {
    let mut md = MarkdownStyle::from_theme(theme);
    code_block_indent.clone_into(&mut md.code_block_indent);
    let mask = user_mask(text);
    markdown_row_count(&mask.text, width.saturating_sub(4).max(1), &md).max(1) + 2
}

#[cfg(test)]
#[allow(
    clippy::too_many_arguments,
    reason = "every input the markdown style assembly needs: theme + indent, width, surrounding tool activity, image settings, and the block cache"
)]
pub(crate) fn assistant_row_count(
    message: &AssistantMessage,
    detail: Detail,
    theme: &Theme,
    code_block_indent: &str,
    width: usize,
    preceded_by_tool_activity: bool,
    show_images: bool,
    image_protocol: crate::terminal_image::ImageProtocol,
    image_cell_px: (u16, u16),
    image_max_rows: u16,
    link_base_url: Option<&url::Url>,
    cache: &MarkdownBlockCache,
    show_metadata: bool,
    context_window: Option<u64>,
) -> usize {
    let mut md = MarkdownStyle::from_theme(theme);
    code_block_indent.clone_into(&mut md.code_block_indent);
    md.show_images = show_images;
    md.image_protocol = Some(image_protocol);
    md.image_cell_px = image_cell_px;
    md.image_max_rows = image_max_rows;
    md.link_base_url = link_base_url.cloned();
    md.enable_image_blocks = true;
    assistant_row_count_with_style(
        message,
        detail,
        theme,
        &md,
        width,
        preceded_by_tool_activity,
        cache,
        show_metadata,
        context_window,
    )
}

/// Count with the owning view's session-local Markdown context (mirrors
/// `render_assistant_with_style`): the mermaid-mode / streaming / image state on
/// `md` drives the same block branching the paint uses.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors render_assistant_with_style layout parameters so row counts stay in parity"
)]
pub(crate) fn assistant_row_count_with_style(
    message: &AssistantMessage,
    detail: Detail,
    theme: &Theme,
    md: &MarkdownStyle,
    width: usize,
    preceded_by_tool_activity: bool,
    cache: &MarkdownBlockCache,
    show_metadata: bool,
    context_window: Option<u64>,
) -> usize {
    let blocks = visible_blocks(message, detail);
    let mut count = usize::from(!blocks.is_empty());
    let md = md.clone();
    let content_width = width.saturating_sub(2).max(1);
    for (index, block) in blocks.iter().enumerate() {
        match block {
            MessageBlock::Text(text) => {
                count += markdown_row_count_tagged(text.trim(), content_width, &md, "", cache);
            }
            MessageBlock::Thinking(text) => {
                count += markdown_row_count_tagged(
                    text.trim(),
                    content_width,
                    &thinking_style(&md, theme),
                    THINKING_CACHE_TAG,
                    cache,
                );
                count += usize::from(index + 1 < blocks.len());
            }
        }
    }
    if let Some(error) = &message.error {
        // Mirrors the render site: eligible login-recovery errors count as
        // the merged inline line (TS `createErrorComponent`).
        let merged = crate::error_summary::format_inline_login_recovery_message(error);
        count += 1 + crate::error_summary::collapsible_error_row_count(
            merged.as_deref().unwrap_or(error),
            None,
            detail.tool_output_expanded(),
            width,
        );
    }
    let metadata_rows = if show_metadata && super::metadata::eligible(message) {
        super::metadata::metadata_text(message, context_window).map_or(0, |text| {
            crate::width::wrapped_text_count(&text, crate::branch::branch_content_width(width))
                .max(1)
        })
    } else {
        0
    };
    count
        + metadata_rows
        + usize::from(trailing_space(
            message,
            !blocks.is_empty(),
            preceded_by_tool_activity,
        ))
}
