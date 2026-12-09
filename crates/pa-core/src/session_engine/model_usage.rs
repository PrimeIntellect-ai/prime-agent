use pa_types::ai::{AssistantMessage, Usage};
use serde::{Deserialize, Serialize};

pub const MODEL_USAGE_CUSTOM_TYPE: &str = "model_usage";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsage {
    pub source: String,
    pub provider: String,
    pub model_id: String,
    pub usage: Usage,
}

impl ModelUsage {
    /// `None` when the call billed no tokens (a request that failed before
    /// the provider counted anything).
    #[must_use]
    pub fn new(source: &str, provider: &str, model_id: &str, usage: Usage) -> Option<Self> {
        (usage.total_tokens > 0).then(|| Self {
            source: source.to_string(),
            provider: provider.to_string(),
            model_id: model_id.to_string(),
            usage,
        })
    }

    #[must_use]
    pub fn of_reply(source: &str, reply: &AssistantMessage) -> Option<Self> {
        Self::new(source, &reply.provider, &reply.model, reply.usage)
    }
}
