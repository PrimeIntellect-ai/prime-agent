//! Anthropic Messages request params assembly.

use serde_json::{json, Map, Value};

use crate::providers::anthropic::convert::{convert_messages, convert_tools};
use crate::providers::anthropic::{
    get_anthropic_compat, is_always_on_adaptive_thinking_model, supports_adaptive_thinking,
    thinking_disabled_payload, AnthropicOptions, AnthropicThinkingDisplay, CacheControl,
    ThinkingBlockBinding,
};
use crate::types::{Context, Model};
use crate::utils_inner::sanitize_unicode::sanitize_surrogates;

// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
pub(crate) fn build_params(
    model: &Model,
    context: &Context,
    is_oauth_token: bool,
    options: Option<&AnthropicOptions>,
    cache_control: Option<&CacheControl>,
    block_binding: ThinkingBlockBinding,
) -> Value {
    let base = options
        .map(|options| options.base.clone())
        .unwrap_or_default();
    let mut params = Map::new();
    params.insert("model".into(), json!(model.id));
    params.insert(
        "messages".into(),
        json!(convert_messages(
            context,
            model,
            is_oauth_token,
            cache_control
        )),
    );
    params.insert(
        "max_tokens".into(),
        json!(base.max_tokens.unwrap_or(model.max_tokens / 3)),
    );
    params.insert("stream".into(), json!(true));

    // For OAuth tokens, we MUST include Claude Code identity.
    if is_oauth_token {
        let mut system = vec![json!({
            "type": "text",
            "text": "You are Claude Code, Anthropic's official CLI for Claude.",
        })];
        if let Some(cache_control) = cache_control {
            system[0]
                .as_object_mut()
                .expect("system entry is an object")
                .insert("cache_control".into(), cache_control.to_json());
        }
        if let Some(system_prompt) = &context.system_prompt {
            let mut entry = json!({
                "type": "text",
                "text": sanitize_surrogates(system_prompt),
            });
            if let Some(cache_control) = cache_control {
                entry
                    .as_object_mut()
                    .expect("system entry is an object")
                    .insert("cache_control".into(), cache_control.to_json());
            }
            system.push(entry);
        }
        params.insert("system".into(), json!(system));
    } else if let Some(system_prompt) = &context.system_prompt {
        let mut entry = json!({
            "type": "text",
            "text": sanitize_surrogates(system_prompt),
        });
        if let Some(cache_control) = cache_control {
            entry
                .as_object_mut()
                .expect("system entry is an object")
                .insert("cache_control".into(), cache_control.to_json());
        }
        params.insert("system".into(), json!([entry]));
    }

    // Temperature is incompatible with extended thinking (adaptive or budget-based), and always-on
    // models reject sampling params outright.
    if let Some(temperature) = base.temperature {
        if options.map(|options| options.thinking_enabled) != Some(Some(true))
            && !is_always_on_adaptive_thinking_model(&model.id)
        {
            params.insert("temperature".into(), json!(temperature));
        }
    }

    if let Some(tools) = &context.tools {
        if !tools.is_empty() {
            params.insert(
                "tools".into(),
                json!(convert_tools(
                    tools,
                    is_oauth_token,
                    get_anthropic_compat(model).supports_eager_tool_input_streaming,
                    cache_control,
                )),
            );
        }
    }

    // Configure thinking mode: adaptive, budget-based, or explicitly disabled.
    if model.reasoning {
        if options.map(|options| options.thinking_enabled) == Some(Some(true)) {
            let display = options
                .and_then(|options| options.thinking_display)
                .unwrap_or(AnthropicThinkingDisplay::Summarized);
            let mut thinking = if supports_adaptive_thinking(&model.id) {
                if let Some(effort) = options.and_then(|options| options.effort) {
                    params.insert("output_config".into(), json!({ "effort": effort.as_str() }));
                }
                json!({ "type": "adaptive", "display": display.as_str() })
            } else {
                json!({
                    "type": "enabled",
                    "budget_tokens": options.and_then(|options| options.thinking_budget_tokens).unwrap_or(1024),
                    "display": display.as_str(),
                })
            };
            if block_binding == ThinkingBlockBinding::DropOnPrefixMismatch {
                thinking["block_binding"] = json!({ "prefix_mismatch_behavior": "drop_block" });
            }
            params.insert("thinking".into(), thinking);
        } else if let Some(disabled) = options
            .filter(|options| options.thinking_enabled == Some(false))
            .and_then(|_| thinking_disabled_payload(&model.id))
        {
            // Each family names "off" differently: Fable/Mythos/Opus 5.5 cannot
            // turn it off at all (no field), Sonnet 5.5 rejects `disabled` and
            // wants `between_tools`, and the rest take `disabled`.
            params.insert("thinking".into(), disabled);
        } else if block_binding == ThinkingBlockBinding::DropOnPrefixMismatch
            && is_always_on_adaptive_thinking_model(&model.id)
        {
            params.insert(
                "thinking".into(),
                json!({
                    "type": "adaptive",
                    "block_binding": { "prefix_mismatch_behavior": "drop_block" },
                }),
            );
        }
    }

    if let Some(metadata) = &base.metadata {
        if let Some(user_id) = metadata.get("user_id").and_then(|value| value.as_str()) {
            params.insert("metadata".into(), json!({ "user_id": user_id }));
        }
    }

    if let Some(tool_choice) = options.and_then(|options| options.tool_choice.as_ref()) {
        params.insert("tool_choice".into(), tool_choice.to_json());
    }

    Value::Object(params)
}

#[cfg(test)]
mod tests {
    use super::build_params;
    use crate::providers::anthropic::{AnthropicEffort, AnthropicOptions, ThinkingBlockBinding};
    use crate::types::{
        zero_model_cost, Context, Message, Model, ModelInput, UserMessage, UserMessageContent,
    };
    use serde_json::{json, Map};

    fn thinking_fixture(model_id: &str) -> (Model, Context) {
        let model = Model {
            id: model_id.into(),
            name: model_id.into(),
            api: "anthropic-messages".into(),
            provider: "anthropic".into(),
            base_url: "https://api.anthropic.com".into(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![ModelInput::Text],
            cost: zero_model_cost(),
            context_window: 200_000,
            max_tokens: 64_000,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
            serving: None,
        };
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserMessageContent::Text("Hi".into()),
                timestamp: 1,
                rest: Map::default(),
            })],
            tools: None,
        };
        (model, context)
    }

    fn thinking_params_with(
        model_id: &str,
        thinking_enabled: Option<bool>,
        block_binding: ThinkingBlockBinding,
    ) -> (serde_json::Value, serde_json::Value) {
        let (model, context) = thinking_fixture(model_id);
        let options = AnthropicOptions {
            thinking_enabled,
            thinking_budget_tokens: Some(2048),
            effort: Some(AnthropicEffort::Medium),
            ..Default::default()
        };
        let params = build_params(&model, &context, false, Some(&options), None, block_binding);
        (params["thinking"].clone(), params["output_config"].clone())
    }

    fn thinking_params(model_id: &str) -> (serde_json::Value, serde_json::Value) {
        thinking_params_with(model_id, Some(true), ThinkingBlockBinding::Default)
    }

    /// The same model fixture with thinking explicitly OFF: what each family
    /// needs to send (or not send) to keep it off.
    fn thinking_off_params(model_id: &str) -> serde_json::Value {
        // Reuse the enabled-path fixture but request OFF: the family gates
        // decide what the request carries.
        let options = AnthropicOptions {
            thinking_enabled: Some(false),
            ..Default::default()
        };
        let (model, context) = thinking_fixture(model_id);
        let params = build_params(
            &model,
            &context,
            false,
            Some(&options),
            None,
            ThinkingBlockBinding::Default,
        );
        params["thinking"].clone()
    }

    /// Sonnet 5.5 rejects `disabled` and names `between_tools` instead; the
    /// always-on families take no field at all; the rest keep `disabled`
    /// (discussion #4324).
    #[test]
    fn thinking_off_names_the_value_each_family_wants() {
        // Sonnet 5.5 rejects `disabled` and names `between_tools` instead;
        // the always-on families take no field at all; the rest keep `disabled`.
        let sonnet = thinking_off_params("claude-sonnet-5-5");
        assert_eq!(sonnet, json!({ "type": "between_tools" }), "{sonnet}");
        let opus = thinking_off_params("claude-opus-5-5");
        assert!(opus.is_null(), "{opus}");
        let fable = thinking_off_params("claude-fable-5");
        assert!(fable.is_null(), "{fable}");
        let older = thinking_off_params("claude-sonnet-4-5");
        assert_eq!(older, json!({ "type": "disabled" }), "{older}");
    }

    /// Discussion #3710: Haiku 5.x rejects `thinking.type: "enabled"` with a 400 and needs
    /// adaptive thinking with an effort, in both the dashed and dotted id spellings. Haiku 4.5
    /// still takes budget-based thinking.
    #[test]
    fn haiku_thinking_follows_the_model_generation() {
        let adaptive = (
            json!({ "type": "adaptive", "display": "summarized" }),
            json!({ "effort": "medium" }),
        );
        let budget = (
            json!({ "type": "enabled", "budget_tokens": 2048, "display": "summarized" }),
            serde_json::Value::Null,
        );
        for (model_id, expected) in [
            ("claude-haiku-5-5", &adaptive),
            ("claude-haiku-5.5", &adaptive),
            ("claude-haiku-4-5", &budget),
        ] {
            assert_eq!(&thinking_params(model_id), expected, "{model_id}");
        }
    }

    #[test]
    fn drop_on_prefix_mismatch_attaches_block_binding_even_when_thinking_disabled_on_always_on_model(
    ) {
        assert_eq!(
            thinking_params_with(
                "fable-5.2",
                Some(true),
                ThinkingBlockBinding::DropOnPrefixMismatch,
            ),
            (
                json!({
                    "type": "adaptive",
                    "display": "summarized",
                    "block_binding": { "prefix_mismatch_behavior": "drop_block" },
                }),
                json!({ "effort": "medium" }),
            )
        );
        assert_eq!(
            thinking_params_with(
                "fable-5.2",
                Some(false),
                ThinkingBlockBinding::DropOnPrefixMismatch,
            ),
            (
                json!({
                    "type": "adaptive",
                    "block_binding": { "prefix_mismatch_behavior": "drop_block" },
                }),
                serde_json::Value::Null,
            )
        );
    }
}
