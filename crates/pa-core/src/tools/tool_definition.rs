use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use pa_types::ai::Tool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Sequential,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Video {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

impl ToolContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        ToolContentBlock::Text { text: text.into() }
    }

    /// The text of a text block, or `None` for images and videos.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            ToolContentBlock::Text { text } => Some(text),
            ToolContentBlock::Image { .. } | ToolContentBlock::Video { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolUpdate {
    pub content: Vec<ToolContentBlock>,
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolExecutionResult {
    pub content: Vec<ToolContentBlock>,
    pub details: Option<serde_json::Value>,
    pub is_error: bool,
    pub terminate: Option<bool>,
}

impl ToolExecutionResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContentBlock::text(text)],
            details: None,
            is_error: false,
            terminate: None,
        }
    }
}

pub type AbortSignal = tokio_util::sync::CancellationToken;

pub type OnUpdate = Arc<dyn Fn(ToolUpdate) + Send + Sync>;

pub type ExecuteFuture = Pin<Box<dyn Future<Output = anyhow::Result<ToolExecutionResult>> + Send>>;

pub type ExecuteFn = Arc<
    dyn Fn(&str, serde_json::Value, Option<AbortSignal>, Option<OnUpdate>) -> ExecuteFuture
        + Send
        + Sync,
>;

pub type PrepareArgumentsFn = fn(serde_json::Value) -> serde_json::Value;

#[derive(Clone)]
pub struct ToolDefinition {
    pub name: String,
    pub label: String,
    pub description: String,
    pub prompt_snippet: String,
    pub parameters: serde_json::Value,
    pub execution_mode: Option<ExecutionMode>,
    pub prepare_arguments: Option<PrepareArgumentsFn>,
    pub execute: ExecuteFn,
}

impl ToolDefinition {
    #[must_use]
    pub fn to_tool(&self) -> Tool {
        Tool {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }
}
