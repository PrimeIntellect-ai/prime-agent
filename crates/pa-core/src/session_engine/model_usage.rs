//! The `model_usage` row: one billed model call made outside the agent loop
//! (refinement planning and review, side questions). Compactions and branch
//! summaries bill on their own rows; these calls have no row of their own.

use pa_types::ai::{AssistantMessage, Usage};
use serde::{Deserialize, Serialize};

/// The `custom` entry type that records one [`ModelUsage`] in its `data`.
pub const MODEL_USAGE_CUSTOM_TYPE: &str = "model_usage";

/// One billed model call: what made it, the model that served it, and its usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsage {
    pub source: String,
    pub provider: String,
    pub model_id: String,
    pub usage: Usage,
}

impl ModelUsage {
    /// `None` when the call billed nothing at all: no tokens in any bucket, no
    /// reported total, and no cost (a request that failed before the provider
    /// counted anything).
    #[must_use]
    pub fn new(source: &str, provider: &str, model_id: &str, usage: Usage) -> Option<Self> {
        let mut usage = usage;
        // A provider can report token buckets while omitting the total (the Responses
        // parser defaults an absent total to zero); derive it from the buckets so the
        // row keeps the billed token count (#4500).
        if usage.total_tokens == 0 {
            let buckets = usage.input + usage.output + usage.cache_read + usage.cache_write;
            if buckets > 0 {
                usage.total_tokens = buckets;
            }
        }
        let billed = usage.total_tokens > 0 || usage.cost.total.as_f64() > 0.0;
        billed.then(|| Self {
            source: source.to_string(),
            provider: provider.to_string(),
            model_id: model_id.to_string(),
            usage,
        })
    }

    /// The call behind one reply.
    #[must_use]
    pub fn of_reply(source: &str, reply: &AssistantMessage) -> Option<Self> {
        Self::new(source, &reply.provider, &reply.model, reply.usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_types::ai::UsageCost;

    /// Discussion #4500: the provider reports a bucket and a cost while omitting the total;
    /// the call is billed, so the row must persist with the total derived from the buckets.
    #[test]
    fn model_usage_records_bucket_usage_when_the_total_is_zero() {
        let usage = Usage {
            input: 10,
            cost: UsageCost {
                total: 0.00002.into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let recorded =
            ModelUsage::new("side_question", "openai", "gpt-5", usage).expect("billed call");
        assert_eq!(recorded.source, "side_question");
        assert_eq!(recorded.usage.input, 10);
        assert_eq!(
            recorded.usage.total_tokens, 10,
            "total derived from the buckets"
        );
        assert!((recorded.usage.cost.total.as_f64() - 0.00002).abs() < 1e-15);
    }

    /// A nonzero bucket at a zero rate still bills a row (#4500).
    #[test]
    fn model_usage_records_a_bucket_call_at_zero_rates() {
        let usage = Usage {
            output: 5,
            ..Default::default()
        };
        let recorded = ModelUsage::new("refine", "openai", "gpt-5", usage);
        assert!(
            recorded.is_some(),
            "a nonzero bucket bills even at zero rates"
        );
        assert_eq!(recorded.unwrap().usage.total_tokens, 5);
    }

    /// A priced call with no token counts at all still bills a row (#4500).
    #[test]
    fn model_usage_records_a_cost_only_call() {
        let usage = Usage {
            cost: UsageCost {
                total: 0.001.into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let recorded = ModelUsage::new("refine", "openai", "gpt-5", usage)
            .expect("a positive cost bills without token counts");
        assert_eq!(recorded.usage.total_tokens, 0, "no buckets to derive from");
    }

    /// A reported total with all buckets zero keeps recording (regression guard, #4500).
    #[test]
    fn model_usage_records_a_reported_total_without_buckets() {
        let usage = Usage {
            total_tokens: 7,
            ..Default::default()
        };
        assert!(ModelUsage::new("side_question", "openai", "gpt-5", usage).is_some());
    }

    /// A completely empty usage record still returns `None` (#4500).
    #[test]
    fn model_usage_skips_a_completely_empty_call() {
        assert!(ModelUsage::new("refine", "openai", "gpt-5", Usage::default()).is_none());
    }
}
