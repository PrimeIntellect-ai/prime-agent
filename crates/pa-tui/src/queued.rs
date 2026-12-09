use crate::theme::{Theme, ThemeColor};
use crate::width::{pad_line, truncate_line};
use crate::Line;

#[cfg(test)]
mod tests;

pub const STEERING_LABEL: &str = "Steering";
pub const FOLLOW_UP_LABEL: &str = "Follow-up";
pub const STARTING_LABEL: &str = "Starting";

#[derive(Debug, Clone, Copy)]
enum InternalPromptOrigin {
    AgentMessage,
    Heartbeat,
    ChildStatus,
    InboxNotice,
    Other,
}

const LABELED_PREVIEW_PREFIXES: [(&str, InternalPromptOrigin); 4] = [
    ("Heartbeat prompt: ", InternalPromptOrigin::Heartbeat),
    ("Goal context: ", InternalPromptOrigin::Other),
    (
        "Agent message received: ",
        InternalPromptOrigin::AgentMessage,
    ),
    ("Background command finished: ", InternalPromptOrigin::Other),
];

fn internal_prompt_origin(message: &str) -> Option<InternalPromptOrigin> {
    LABELED_PREVIEW_PREFIXES
        .iter()
        .find(|(prefix, _)| message.starts_with(prefix))
        .map(|(_, origin)| *origin)
}

#[derive(Debug, Default)]
struct CondensedCounts {
    agent_messages: usize,
    heartbeats: usize,
    child_status: usize,
    inbox_notices: usize,
    other: usize,
}

impl CondensedCounts {
    fn total(&self) -> usize {
        self.agent_messages + self.heartbeats + self.child_status + self.inbox_notices + self.other
    }

    fn row_text(&self) -> String {
        let mut parts = [
            (self.agent_messages, InternalPromptOrigin::AgentMessage),
            (self.heartbeats, InternalPromptOrigin::Heartbeat),
            (self.child_status, InternalPromptOrigin::ChildStatus),
            (self.inbox_notices, InternalPromptOrigin::InboxNotice),
            (self.other, InternalPromptOrigin::Other),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, origin)| {
            let name = match origin {
                InternalPromptOrigin::AgentMessage => "agent message",
                InternalPromptOrigin::Heartbeat => "heartbeat",
                InternalPromptOrigin::ChildStatus => "child status notice",
                InternalPromptOrigin::InboxNotice => "inbox notice",
                InternalPromptOrigin::Other => "other internal prompt",
            };
            let plural = if count == 1 { "" } else { "s" };
            format!("{count} {name}{plural}")
        })
        .collect::<Vec<_>>();
        let last = parts.len() - 1;
        if last > 0 {
            parts[last] = format!("and {}", parts[last]);
        }
        let list_separator = if parts.len() == 2 { " " } else { ", " };
        format!("{} queued", parts.join(list_separator))
    }
}

fn condensed_counts(queue: &QueuedMessages) -> Option<CondensedCounts> {
    let mut counts = CondensedCounts::default();
    for (lane, index, message) in queued_items(queue) {
        if let Some(origin) = queued_item_origin(message, queue, lane, index) {
            match origin {
                InternalPromptOrigin::AgentMessage => counts.agent_messages += 1,
                InternalPromptOrigin::Heartbeat => counts.heartbeats += 1,
                InternalPromptOrigin::ChildStatus => counts.child_status += 1,
                InternalPromptOrigin::InboxNotice => counts.inbox_notices += 1,
                InternalPromptOrigin::Other => counts.other += 1,
            }
        }
    }
    (counts.total() > 0).then_some(counts)
}

fn queued_items(queue: &QueuedMessages) -> impl Iterator<Item = (QueueLane, usize, &str)> {
    queue
        .steering
        .iter()
        .enumerate()
        .map(|(index, message)| (QueueLane::Steering, index, message.as_str()))
        .chain(
            queue
                .follow_ups
                .iter()
                .enumerate()
                .map(|(index, message)| (QueueLane::FollowUp, index, message.as_str())),
        )
}

fn queued_item_origin(
    message: &str,
    queue: &QueuedMessages,
    lane: QueueLane,
    index: usize,
) -> Option<InternalPromptOrigin> {
    if queue.rlm_child_status.is_marked(lane, index) {
        return Some(InternalPromptOrigin::ChildStatus);
    }
    if queue.inbox_notice.is_marked(lane, index) {
        return Some(InternalPromptOrigin::InboxNotice);
    }
    if let Some(origin) = internal_prompt_origin(message) {
        return Some(origin);
    }
    if queue.injected_prompts.is_marked(lane, index) {
        return Some(InternalPromptOrigin::Other);
    }
    None
}

#[must_use]
pub fn format_queued_message_preview(message: &str, label: &str) -> String {
    if internal_prompt_origin(message).is_some() {
        message.to_string()
    } else {
        format!("{label}: {message}")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueuedMessages {
    pub steering: Vec<String>,
    pub follow_ups: Vec<String>,
    pub starting: Option<String>,
    pub rlm_child_status: QueueLaneIndices,
    pub inbox_notice: QueueLaneIndices,
    pub injected_prompts: QueueLaneIndices,
    pub suspended: bool,
}

impl QueuedMessages {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steering.is_empty() && self.follow_ups.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueLaneIndices {
    pub steering: Vec<usize>,
    pub follow_up: Vec<usize>,
}

impl QueueLaneIndices {
    #[must_use]
    pub fn is_marked(&self, lane: QueueLane, index: usize) -> bool {
        match lane {
            QueueLane::Steering => self.steering.contains(&index),
            QueueLane::FollowUp => self.follow_up.contains(&index),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueLane {
    Steering,
    FollowUp,
}

impl QueueLane {
    #[must_use]
    pub fn wire_name(&self) -> &'static str {
        match self {
            QueueLane::Steering => "steering",
            QueueLane::FollowUp => "followUp",
        }
    }

    #[must_use]
    pub fn display_name(&self) -> &'static str {
        match self {
            QueueLane::Steering => "steering",
            QueueLane::FollowUp => "follow-up",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueSelectionItem {
    pub lane: QueueLane,
    pub index: usize,
    pub position: usize,
    pub text: String,
}

#[must_use]
pub fn render_queue(
    theme: &Theme,
    queue: &QueuedMessages,
    browse_key: &str,
    width: usize,
) -> Vec<Line> {
    let default_follow_up = crate::keybindings::format_key_text("alt+enter");
    render_queue_with_follow_up(
        theme,
        queue,
        browse_key,
        Some(default_follow_up.as_str()),
        width,
    )
}

#[must_use]
pub fn render_queue_with_follow_up(
    theme: &Theme,
    queue: &QueuedMessages,
    browse_key: &str,
    follow_up_key: Option<&str>,
    width: usize,
) -> Vec<Line> {
    if queue.is_empty() && queue.starting.is_none() && !queue.suspended {
        return Vec::new();
    }
    let mut rows = vec![Vec::new()];
    if let Some(starting) = queue.starting.as_deref() {
        rows.push(preview_row(theme, STARTING_LABEL, starting, width));
    }
    let user_items = flatten(queue);
    for item in &user_items {
        let label = match item.lane {
            QueueLane::Steering => STEERING_LABEL,
            QueueLane::FollowUp => FOLLOW_UP_LABEL,
        };
        rows.push(preview_row(theme, label, &item.text, width));
    }
    if let Some(counts) = condensed_counts(queue) {
        rows.push(condensed_row(theme, &counts, width));
    }
    if queue.suspended {
        let note = match follow_up_key.filter(|key| !key.is_empty()) {
            Some(key) => {
                format!("\u{26a0} Queued input suspended · send a follow-up ({key}) to resume")
            }
            None => "\u{26a0} Queued input suspended · resume queued input to continue".to_string(),
        };
        let line: crate::Line = vec![
            crate::Span::raw(" ".repeat(width.min(1))),
            crate::Span::styled(note, theme.fg_style(ThemeColor::Warning)),
        ];
        rows.push(pad_line(
            truncate_line(&line, width.saturating_sub(1), "..."),
            width,
        ));
    }
    if user_items.is_empty() {
        return rows;
    }
    let hint = format!("\u{2570}\u{2500} {browse_key} to browse and edit queued messages");
    let hint_line: crate::Line = vec![
        crate::Span::raw(" ".repeat(width.min(1))),
        crate::Span::styled(hint, theme.fg_style(ThemeColor::Dim)),
    ];
    rows.push(pad_line(
        truncate_line(&hint_line, width.saturating_sub(1), "..."),
        width,
    ));
    rows
}

#[must_use]
pub fn browse_header_text(selected: &QueueSelectionItem, key_display: &QueueBrowseKeys) -> String {
    format!(
        "{} {} \u{00b7} {}/{} browse \u{00b7} {}/{} reorder \u{00b7} enter steers \u{00b7} {} queues \u{00b7} empty deletes",
        selected.lane.display_name(),
        selected.position + 1,
        key_display.navigate_older,
        key_display.navigate_newer,
        key_display.move_earlier,
        key_display.move_later,
        key_display.follow_up,
    )
}

#[derive(Debug, Clone)]
pub struct QueueBrowseKeys {
    pub navigate_older: String,
    pub navigate_newer: String,
    pub move_earlier: String,
    pub move_later: String,
    pub follow_up: String,
}

fn preview_row(theme: &Theme, label: &str, message: &str, width: usize) -> Line {
    let text = match message.split_once('\n') {
        Some((first_line, _)) => first_line,
        None => message,
    };
    let padding_x = width.min(1);
    let mut line: crate::Line = vec![crate::Span::raw(" ".repeat(padding_x))];
    line.extend(crate::prompt_highlight::style_queued_message_preview(
        theme, text, label,
    ));
    pad_line(truncate_line(&line, width.saturating_sub(1), "..."), width)
}

fn condensed_row(theme: &Theme, counts: &CondensedCounts, width: usize) -> Line {
    let line: crate::Line = vec![
        crate::Span::raw(" ".repeat(width.min(1))),
        crate::Span::styled(counts.row_text(), theme.fg_style(ThemeColor::Dim)),
    ];
    pad_line(truncate_line(&line, width.saturating_sub(1), "..."), width)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueBrowseDirection {
    Older,
    Newer,
}

#[derive(Debug, Default)]
pub struct QueueSelection {
    items: Vec<QueueSelectionItem>,
    cursor: Option<usize>,
    draft: String,
    has_stashed_draft: bool,
}

impl QueueSelection {
    #[must_use]
    pub fn selected(&self) -> Option<&QueueSelectionItem> {
        self.cursor.and_then(|cursor| self.items.get(cursor))
    }

    #[must_use]
    pub fn is_browsing(&self) -> bool {
        self.cursor.is_some()
    }

    #[must_use]
    pub fn has_draft(&self) -> bool {
        self.has_stashed_draft
    }

    pub fn replace_draft(&mut self, draft: String) {
        self.draft = draft;
        self.has_stashed_draft = true;
    }

    pub fn browse(
        &mut self,
        queue: &QueuedMessages,
        draft: &str,
        direction: QueueBrowseDirection,
    ) -> Option<String> {
        match (self.cursor, direction) {
            (None, QueueBrowseDirection::Newer) => None,
            (None, QueueBrowseDirection::Older) => {
                self.items = flatten(queue);
                if self.items.is_empty() {
                    return None;
                }
                if !self.has_stashed_draft {
                    self.draft = draft.to_string();
                    self.has_stashed_draft = true;
                }
                let last = self.items.len() - 1;
                self.cursor = Some(last);
                self.items.get(last).map(|item| item.text.clone())
            }
            (Some(cursor), direction) => {
                let next = match direction {
                    QueueBrowseDirection::Older => cursor.checked_sub(1),
                    QueueBrowseDirection::Newer => Some(cursor + 1),
                };
                match next {
                    None => None,
                    Some(next) if next > self.items.len() - 1 => Some(self.reset()),
                    Some(next) => {
                        self.cursor = Some(next);
                        self.items.get(next).map(|item| item.text.clone())
                    }
                }
            }
        }
    }

    #[must_use]
    pub fn reorder_target(&self, direction: i64) -> Option<usize> {
        let cursor = self.cursor?;
        let lane = self.items[cursor].lane;
        let neighbor = if direction < 0 {
            cursor.checked_sub(1)?
        } else {
            cursor + 1
        };
        self.items
            .get(neighbor)
            .filter(|item| item.lane == lane)
            .map(|item| item.index)
    }

    pub fn refresh_at(
        &mut self,
        queue: &QueuedMessages,
        lane: QueueLane,
        index: usize,
        expected_text: &str,
    ) -> Option<String> {
        self.items = flatten(queue);
        let cursor = self
            .items
            .iter()
            .position(|item| item.lane == lane && item.index == index);
        if cursor.is_some_and(|cursor| self.items[cursor].text == expected_text) {
            self.cursor = cursor;
            None
        } else {
            Some(self.reset())
        }
    }

    pub fn reset(&mut self) -> String {
        self.cursor = None;
        self.has_stashed_draft = false;
        std::mem::take(&mut self.draft)
    }
}

pub fn mirror_lane_move(queue: &mut QueuedMessages, lane: QueueLane, index: usize, target: usize) {
    let lane_items = match lane {
        QueueLane::Steering => &mut queue.steering,
        QueueLane::FollowUp => &mut queue.follow_ups,
    };
    if index < lane_items.len() && target < lane_items.len() && index != target {
        lane_items.swap(index, target);
        let (lane_child, lane_inbox, lane_injected) = match lane {
            QueueLane::Steering => (
                &mut queue.rlm_child_status.steering,
                &mut queue.inbox_notice.steering,
                &mut queue.injected_prompts.steering,
            ),
            QueueLane::FollowUp => (
                &mut queue.rlm_child_status.follow_up,
                &mut queue.inbox_notice.follow_up,
                &mut queue.injected_prompts.follow_up,
            ),
        };
        for indices in [lane_child, lane_inbox, lane_injected] {
            for marked in indices.iter_mut() {
                if *marked == index {
                    *marked = target;
                } else if *marked == target {
                    *marked = index;
                }
            }
        }
    }
}

fn flatten(queue: &QueuedMessages) -> Vec<QueueSelectionItem> {
    let mut items: Vec<QueueSelectionItem> = Vec::new();
    for (lane, index, text) in queued_items(queue) {
        if queued_item_origin(text, queue, lane, index).is_none() {
            let position = items.iter().filter(|item| item.lane == lane).count();
            items.push(QueueSelectionItem {
                lane,
                index,
                position,
                text: text.to_string(),
            });
        }
    }
    items
}
