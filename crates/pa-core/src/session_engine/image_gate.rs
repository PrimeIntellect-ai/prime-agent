//! The `images.blockImages` privacy gate at the provider boundary (TS
//! `convertToLlmWithBlockImages`): with the setting on, no image leaves the
//! machine from any path into the context (a prompt, a batched row, an
//! injected row, a tool result, or inherited history). Durable history is
//! untouched.

use pa_agent::types::{Message, TextContent, ToolResultContent, UserContent, UserPart};

/// The text an image becomes while images are blocked (TS wording).
const IMAGE_PLACEHOLDER: &str = "Image reading is disabled.";

/// The refusal an image-carrying prompt or decision request gets while
/// images are blocked: it names the setting so the user can find the switch.
pub(crate) const IMAGES_BLOCKED_MESSAGE: &str =
    "images are disabled by settings (images.blockImages); send text only, or set images.blockImages=false";

/// Gate a stream fn the session hands to a run that does not use the
/// session's `convert_to_llm` (the side question clones the parent
/// transcript onto an agent with the default conversion): the request's
/// messages pass through [`without_images`] while the block is set.
pub(crate) fn gate_stream_fn(
    settings: crate::settings::SettingsManager,
    stream_fn: pa_agent::stream::StreamFn,
) -> pa_agent::stream::StreamFn {
    let settings = std::sync::Arc::new(settings);
    std::sync::Arc::new(move |model, mut context, options| {
        let settings = std::sync::Arc::clone(&settings);
        let stream_fn = std::sync::Arc::clone(&stream_fn);
        Box::pin(async move {
            if tokio::task::spawn_blocking(move || settings.reopen().get_block_images()).await? {
                context.messages = without_images(std::mem::take(&mut context.messages));
            }
            stream_fn(model, context, options).await
        })
    })
}

fn placeholder() -> TextContent {
    TextContent {
        text: IMAGE_PLACEHOLDER.to_string(),
        text_signature: None,
    }
}

/// Replace every user and tool-result image with the placeholder text;
/// consecutive placeholders collapse to one.
pub(crate) fn without_images(messages: Vec<Message>) -> Vec<Message> {
    messages
        .into_iter()
        .map(|message| match message {
            Message::User(mut user) => {
                if let UserContent::Parts(parts) = &mut user.content {
                    if parts.iter().any(|part| matches!(part, UserPart::Image(_))) {
                        let mut kept: Vec<UserPart> = Vec::with_capacity(parts.len());
                        for part in parts.drain(..) {
                            let part = match part {
                                UserPart::Image(_) => UserPart::Text(placeholder()),
                                part @ (UserPart::Text(_) | UserPart::Video(_)) => part,
                            };
                            let repeated = matches!((&part, kept.last()),
                                (UserPart::Text(text), Some(UserPart::Text(previous)))
                                    if text.text == IMAGE_PLACEHOLDER && previous.text == IMAGE_PLACEHOLDER);
                            if !repeated {
                                kept.push(part);
                            }
                        }
                        *parts = kept;
                    }
                }
                Message::User(user)
            }
            Message::ToolResult(mut result) => {
                if result
                    .content
                    .iter()
                    .any(|part| matches!(part, ToolResultContent::Image(_)))
                {
                    let mut kept: Vec<ToolResultContent> = Vec::with_capacity(result.content.len());
                    for part in result.content.drain(..) {
                        let part = match part {
                            ToolResultContent::Image(_) => ToolResultContent::Text(placeholder()),
                            part @ (ToolResultContent::Text(_) | ToolResultContent::Video(_)) => {
                                part
                            }
                        };
                        let repeated = matches!((&part, kept.last()),
                            (ToolResultContent::Text(text), Some(ToolResultContent::Text(previous)))
                                if text.text == IMAGE_PLACEHOLDER && previous.text == IMAGE_PLACEHOLDER);
                        if !repeated {
                            kept.push(part);
                        }
                    }
                    result.content = kept;
                }
                Message::ToolResult(result)
            }
            message @ Message::Assistant(_) => message,
        })
        .collect()
}

fn ai_placeholder() -> pa_types::ai::TextContent {
    pa_types::ai::TextContent {
        text: IMAGE_PLACEHOLDER.to_string(),
        text_signature: None,
        rest: serde_json::Map::default(),
    }
}

fn replace_ai_image_blocks(
    blocks: Vec<pa_types::ai::UserContentBlock>,
) -> Vec<pa_types::ai::UserContentBlock> {
    let mut kept: Vec<pa_types::ai::UserContentBlock> = Vec::with_capacity(blocks.len());
    for block in blocks {
        let block = match block {
            pa_types::ai::UserContentBlock::Image(_) => {
                pa_types::ai::UserContentBlock::Text(ai_placeholder())
            }
            other => other,
        };
        let repeated = matches!(
            (&block, kept.last()),
            (
                pa_types::ai::UserContentBlock::Text(text),
                Some(pa_types::ai::UserContentBlock::Text(previous)),
            ) if text.text == IMAGE_PLACEHOLDER && previous.text == IMAGE_PLACEHOLDER
        );
        if !repeated {
            kept.push(block);
        }
    }
    kept
}

pub(crate) fn without_ai_images(
    messages: Vec<pa_types::ai::Message>,
) -> Vec<pa_types::ai::Message> {
    messages
        .into_iter()
        .map(|message| match message {
            pa_types::ai::Message::User(mut user) => {
                if let pa_types::ai::UserContent::Blocks(blocks) = &mut user.content {
                    if blocks
                        .iter()
                        .any(|block| matches!(block, pa_types::ai::UserContentBlock::Image(_)))
                    {
                        *blocks = replace_ai_image_blocks(std::mem::take(blocks));
                    }
                }
                pa_types::ai::Message::User(user)
            }
            pa_types::ai::Message::ToolResult(mut result) => {
                if result
                    .content
                    .iter()
                    .any(|block| matches!(block, pa_types::ai::UserContentBlock::Image(_)))
                {
                    result.content = replace_ai_image_blocks(std::mem::take(&mut result.content));
                }
                pa_types::ai::Message::ToolResult(result)
            }
            other @ pa_types::ai::Message::Assistant(_) => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_agent::types::{ImageContent, ToolResultMessage, UserMessage};

    fn image() -> ImageContent {
        ImageContent {
            data: "aGk=".to_string(),
            mime_type: "image/png".to_string(),
        }
    }

    fn text(text: &str) -> TextContent {
        TextContent {
            text: text.to_string(),
            text_signature: None,
        }
    }

    #[test]
    fn images_become_one_placeholder_in_user_and_tool_result_rows() {
        let user = Message::User(UserMessage {
            content: UserContent::Parts(vec![
                UserPart::Text(text("look")),
                UserPart::Image(image()),
                UserPart::Image(image()),
            ]),
            timestamp: 1,
        });
        let tool_result = Message::ToolResult(ToolResultMessage {
            tool_call_id: "call".to_string(),
            tool_name: "python_repl".to_string(),
            content: vec![
                ToolResultContent::Image(image()),
                ToolResultContent::text("done"),
            ],
            details: None,
            is_error: false,
            timestamp: 2,
        });
        let expected = vec![
            Message::User(UserMessage {
                content: UserContent::Parts(vec![
                    UserPart::Text(text("look")),
                    UserPart::Text(placeholder()),
                ]),
                timestamp: 1,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "call".to_string(),
                tool_name: "python_repl".to_string(),
                content: vec![
                    ToolResultContent::Text(placeholder()),
                    ToolResultContent::text("done"),
                ],
                details: None,
                is_error: false,
                timestamp: 2,
            }),
        ];
        assert_eq!(without_images(vec![user, tool_result]), expected);
    }

    #[test]
    fn user_videos_survive_image_blocking_and_placeholder_coalescing() {
        for mime_type in ["video/mp4", "video/webm"] {
            let video = pa_agent::types::VideoContent {
                data: "bWVkaWE=".to_string(),
                mime_type: mime_type.to_string(),
            };
            let user = Message::User(UserMessage {
                content: UserContent::Parts(vec![
                    UserPart::Text(text("look")),
                    UserPart::Image(image()),
                    UserPart::Image(image()),
                    UserPart::Video(video.clone()),
                    UserPart::Image(image()),
                ]),
                timestamp: 3,
            });
            assert_eq!(
                without_images(vec![user]),
                vec![Message::User(UserMessage {
                    content: UserContent::Parts(vec![
                        UserPart::Text(text("look")),
                        UserPart::Text(placeholder()),
                        UserPart::Video(video),
                        UserPart::Text(placeholder()),
                    ]),
                    timestamp: 3,
                })]
            );
        }
    }

    #[tokio::test]
    async fn a_gated_stream_fn_sends_no_image_while_images_are_blocked() {
        let tmp = tempfile::tempdir().unwrap();
        let mut settings =
            crate::settings::SettingsManager::create(tmp.path(), tmp.path().join("agent"));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder: pa_agent::stream::StreamFn = {
            let seen = std::sync::Arc::clone(&seen);
            std::sync::Arc::new(
                move |_model, context: pa_agent::stream::LlmContext, _options| {
                    seen.lock().unwrap().push(context.messages);
                    Box::pin(async { Err(anyhow::anyhow!("recorded")) })
                },
            )
        };
        let gated = gate_stream_fn(settings.reopen(), recorder);
        let with_image = Message::User(UserMessage {
            content: UserContent::Parts(vec![UserPart::Image(image())]),
            timestamp: 0,
        });
        let send = |gated: &pa_agent::stream::StreamFn| {
            gated(
                pa_agent::types::Model::unknown(),
                pa_agent::stream::LlmContext {
                    system_prompt: None,
                    messages: vec![with_image.clone()],
                    tools: Vec::new(),
                },
                pa_agent::stream::StreamRequestOptions::default(),
            )
        };
        assert!(send(&gated).await.is_err());
        settings.set_block_images(true).unwrap();
        assert!(send(&gated).await.is_err());
        let placeholder_row = Message::User(UserMessage {
            content: UserContent::Parts(vec![UserPart::Text(placeholder())]),
            timestamp: 0,
        });
        assert_eq!(
            *seen.lock().unwrap(),
            vec![vec![with_image.clone()], vec![placeholder_row]]
        );
    }
}
