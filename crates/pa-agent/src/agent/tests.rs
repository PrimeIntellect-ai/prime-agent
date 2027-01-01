use std::sync::Arc;

use super::queue::batch_preview;
use super::{
    Agent, AgentInitialState, AgentMessageBatch, AgentModelOverride, AgentOptions,
    AgentPromptInput, PendingMessageQueue, QueueMode,
};
use crate::types::{AgentEvent, AgentMessage, Model, Usage};

#[test]
fn pending_message_queue_all_mode_flattens() {
    let mut queue = PendingMessageQueue::new(QueueMode::All);
    queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("a")));
    queue.enqueue(AgentMessageBatch::Batch(vec![
        AgentMessage::user("b"),
        AgentMessage::user("c"),
    ]));
    let drained = queue.drain();
    assert_eq!(drained.len(), 3);
    assert!(!queue.has_items());
}

#[test]
fn pending_message_queue_one_at_a_time_keeps_batches() {
    let mut queue = PendingMessageQueue::new(QueueMode::OneAtATime);
    queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("a")));
    queue.enqueue(AgentMessageBatch::Batch(vec![
        AgentMessage::user("b"),
        AgentMessage::user("c"),
    ]));
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    assert!(queue.has_items());
    assert_eq!(queue.drain().len(), 2);
}

#[test]
fn remove_where_drops_matching_batches() {
    let mut queue = PendingMessageQueue::new(QueueMode::OneAtATime);
    queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("drop-me")));
    queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("keep-me")));
    let removed = queue.remove_where(&|m| matches!(m, AgentMessage::Standard(crate::types::Message::User(u)) if matches!(&u.content, crate::types::UserContent::Text(t) if t.contains("drop"))));
    assert_eq!(removed.len(), 1);
    assert!(queue.has_items());
}

#[tokio::test]
async fn awaited_listeners_can_read_and_restore_state_before_the_next_listener() {
    let agent = Agent::new(AgentOptions::default());
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let callback_agent = agent.clone();
    let callback_entered = entered.clone();
    let first = agent
        .subscribe(move |_event, _signal| {
            let agent = callback_agent.clone();
            let entered = callback_entered.clone();
            Box::pin(async move {
                entered.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut model = agent.state().await.model;
                model.id = "restored-primary".to_string();
                agent.set_model(model).await;
                Ok(())
            })
        })
        .await;
    let callback_agent = agent.clone();
    let second = agent
        .subscribe(move |_event, _signal| {
            let agent = callback_agent.clone();
            Box::pin(async move {
                assert_eq!(agent.state().await.model.id, "restored-primary");
                Ok(())
            })
        })
        .await;
    let inner = agent.inner.clone();
    let claim = agent.inner.claim_run().await.unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        agent
            .inner
            .run_with_lifecycle(claim, move |_signal, _override| async move {
                inner.process_events(AgentEvent::AgentStart).await
            }),
    )
    .await;
    assert!(entered.load(std::sync::atomic::Ordering::SeqCst));
    result
        .expect("awaited listener deadlocked on agent state")
        .unwrap();
    first.unsubscribe().await;
    second.unsubscribe().await;
}

#[tokio::test]
async fn model_override_serves_the_run_and_keeps_the_session_model() {
    use std::sync::Mutex as StdMutex;

    fn model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: String::new(),
            reasoning: true,
            cost: crate::types::UsageCost::default(),
            context_window: 200_000,
            max_tokens: 8_192,
            max_tokens_explicit: false,
        }
    }

    let stream_requested = std::sync::Arc::new(StdMutex::new(Vec::<(
        String,
        crate::types::ThinkingLevel,
    )>::new()));
    let stream_fn: crate::stream::StreamFn = {
        let stream_requested = std::sync::Arc::clone(&stream_requested);
        std::sync::Arc::new(
            move |requested: Model,
                  _context: crate::stream::LlmContext,
                  options: crate::stream::StreamRequestOptions| {
                stream_requested
                    .lock()
                    .unwrap()
                    .push((requested.id.clone(), options.reasoning));
                let message = crate::types::AssistantMessage {
                    content: vec![crate::types::AssistantContent::Text(
                        crate::types::TextContent {
                            text: "ok".to_string(),
                            text_signature: None,
                        },
                    )],
                    api: requested.api,
                    provider: requested.provider,
                    model: requested.id,
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    usage: Usage::zero(),
                    stop_reason: crate::types::StopReason::Stop,
                    error_message: None,
                    stop_reason_raw: None,
                    timestamp: 0,
                };
                Box::pin(async move {
                    let (handle, consumer) = crate::stream::event_stream();
                    handle.push(crate::stream::AssistantMessageEvent::Done {
                        reason: crate::types::StopReason::Stop,
                        message: message.clone(),
                    });
                    handle.end(Some(message));
                    Ok(Box::new(consumer) as Box<dyn crate::stream::ModelStream>)
                })
            },
        )
    };

    let agent = Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(model("session-model")),
            thinking_level: Some(crate::types::ThinkingLevel::Off),
            system_prompt: Some("s".to_string()),
            ..Default::default()
        },
        stream_fn: Some(stream_fn),
        ..Default::default()
    });

    agent.set_model_override(Some(AgentModelOverride {
        model: model("image-model"),
        thinking_level: crate::types::ThinkingLevel::High,
    }));
    agent
        .prompt(AgentPromptInput::text("hi"))
        .await
        .expect("run");
    agent.wait_for_idle().await;

    let calls = stream_requested.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![("image-model".to_string(), crate::types::ThinkingLevel::High)]
    );
    let state = agent.state().await;
    assert_eq!(state.model.id, "session-model");

    agent.set_model_override(None);
    agent
        .prompt(AgentPromptInput::text("again"))
        .await
        .expect("run");
    agent.wait_for_idle().await;
    let calls = stream_requested.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].0, "session-model");
    assert_eq!(calls[1].1, crate::types::ThinkingLevel::Off);
}

#[tokio::test]
async fn failed_run_tags_the_override_model() {
    fn model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: String::new(),
            reasoning: true,
            cost: crate::types::UsageCost::default(),
            context_window: 200_000,
            max_tokens: 8_192,
            max_tokens_explicit: false,
        }
    }

    let stream_fn: crate::stream::StreamFn = std::sync::Arc::new(
        |_requested: Model,
         _context: crate::stream::LlmContext,
         _options: crate::stream::StreamRequestOptions| {
            Box::pin(async { Err(anyhow::anyhow!("provider exploded")) })
        },
    );
    let agent = Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(model("session-model")),
            thinking_level: Some(crate::types::ThinkingLevel::Off),
            system_prompt: Some("s".to_string()),
            ..Default::default()
        },
        stream_fn: Some(stream_fn),
        ..Default::default()
    });
    agent.set_model_override(Some(AgentModelOverride {
        model: model("image-model"),
        thinking_level: crate::types::ThinkingLevel::Off,
    }));
    let result = agent.prompt(AgentPromptInput::text("hi")).await;
    assert!(result.is_err(), "the failing provider errors the run");
    let state = agent.state().await;
    let failure = state
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            crate::types::AgentMessage::Standard(crate::types::Message::Assistant(a)) => {
                Some(a.clone())
            }
            _ => None,
        })
        .expect("the failure assistant row");
    assert_eq!(failure.model, "image-model");
    assert_eq!(failure.stop_reason, crate::types::StopReason::Error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_switch_updates_the_model_and_level_atomically() {
    fn model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: String::new(),
            reasoning: true,
            cost: crate::types::UsageCost::default(),
            context_window: 200_000,
            max_tokens: 8_192,
            max_tokens_explicit: false,
        }
    }

    // The initial pair matches the writer's first target pair, so a
    // reader that samples before the writer's first update observes
    // a consistent state, not the boot default.
    let agent = Arc::new(Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(model("model-a")),
            thinking_level: Some(crate::types::ThinkingLevel::High),
            ..Default::default()
        },
        ..Default::default()
    }));
    let writer = Arc::clone(&agent);
    let switcher = tokio::spawn(async move {
        for _ in 0..2_000 {
            writer
                .set_model_and_thinking_level(model("model-a"), crate::types::ThinkingLevel::High)
                .await;
            writer
                .set_model_and_thinking_level(model("model-b"), crate::types::ThinkingLevel::Off)
                .await;
        }
    });
    let reader = Arc::clone(&agent);
    let observed = tokio::spawn(async move {
        let mut mixed = 0u64;
        let mut samples = 0u64;
        while samples < 20_000 {
            let state = reader.state().await;
            let mixed_state = (state.model.id == "model-a"
                && state.thinking_level != crate::types::ThinkingLevel::High)
                || (state.model.id == "model-b"
                    && state.thinking_level != crate::types::ThinkingLevel::Off);
            mixed += u64::from(mixed_state);
            samples += 1;
        }
        mixed
    });
    switcher.await.unwrap();
    let mixed = observed.await.unwrap();
    assert_eq!(
        mixed, 0,
        "every snapshot carries a consistent (model, level) pair"
    );
}

#[tokio::test]
async fn a_run_claimed_while_continue_run_starts_leaves_the_queue_intact() {
    fn poll_once<F: std::future::Future>(
        future: std::pin::Pin<&mut F>,
    ) -> std::task::Poll<F::Output> {
        future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    }

    let agent = Agent::new(AgentOptions::default());
    agent.steer(AgentMessage::user("queued steer"));

    // The tokio mutex hands the lock to waiters in arrival order, so holding it
    // fixes the interleaving: continue_run parks first, the racing claim parks
    // behind it while holding run admission.
    let shared = agent.inner.shared.lock().await;
    let mut continuing = std::pin::pin!(agent.continue_run());
    assert!(poll_once(continuing.as_mut()).is_pending());
    let mut claiming = std::pin::pin!(agent.inner.claim_run());
    assert!(poll_once(claiming.as_mut()).is_pending());
    drop(shared);

    // continue_run passes its entry check and parks on admission; the racing
    // claim then takes the run slot.
    assert!(poll_once(continuing.as_mut()).is_pending());
    let std::task::Poll::Ready(Ok(_claim)) = poll_once(claiming.as_mut()) else {
        panic!("the racing claim takes the free run slot");
    };

    assert!(
        continuing.await.is_err(),
        "the racing claim owns the run slot"
    );
    assert!(
        agent.has_queued_messages(),
        "a continue_run that loses the run slot must leave the queued steer queued"
    );
}

#[tokio::test]
async fn a_panicking_or_dropped_run_frees_the_slot_for_the_next_prompt() {
    type StreamFuture = crate::BoxFut<'static, anyhow::Result<Box<dyn crate::stream::ModelStream>>>;
    async fn assert_idle(agent: &Agent) {
        assert!(!agent.has_active_run(), "the lost run left the slot taken");
        assert!(
            !agent.state().await.is_streaming,
            "the lost run left is_streaming set"
        );
    }

    // Call 1 panics inside the run, call 2 never answers (its run future
    // is dropped), call 3 answers.
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stream_fn: crate::stream::StreamFn = {
        let calls = Arc::clone(&calls);
        Arc::new(
            move |requested: Model,
                  _context: crate::stream::LlmContext,
                  _options: crate::stream::StreamRequestOptions|
                  -> StreamFuture {
                match calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => panic!("provider panicked mid-run"),
                    1 => Box::pin(std::future::pending()),
                    _ => {
                        let message = crate::types::AssistantMessage {
                            content: vec![crate::types::AssistantContent::Text(
                                crate::types::TextContent {
                                    text: "ok".to_string(),
                                    text_signature: None,
                                },
                            )],
                            api: requested.api,
                            provider: requested.provider,
                            model: requested.id,
                            response_model: None,
                            response_id: None,
                            diagnostics: None,
                            usage: Usage::zero(),
                            stop_reason: crate::types::StopReason::Stop,
                            error_message: None,
                            stop_reason_raw: None,
                            timestamp: 0,
                        };
                        Box::pin(async move {
                            let (handle, consumer) = crate::stream::event_stream();
                            handle.push(crate::stream::AssistantMessageEvent::Done {
                                reason: crate::types::StopReason::Stop,
                                message: message.clone(),
                            });
                            handle.end(Some(message));
                            Ok(Box::new(consumer) as Box<dyn crate::stream::ModelStream>)
                        })
                    }
                }
            },
        )
    };
    let agent = Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(Model {
                id: "m".to_string(),
                name: "m".to_string(),
                api: "anthropic-messages".to_string(),
                provider: "anthropic".to_string(),
                base_url: String::new(),
                reasoning: false,
                cost: crate::types::UsageCost::default(),
                context_window: 200_000,
                max_tokens: 8_192,
                max_tokens_explicit: false,
            }),
            ..Default::default()
        },
        stream_fn: Some(stream_fn),
        ..Default::default()
    });

    let panicked = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.prompt(AgentPromptInput::text("panics")).await })
    };
    assert!(panicked.await.unwrap_err().is_panic());
    assert_idle(&agent).await;

    let mut dropped = Box::pin(agent.prompt(AgentPromptInput::text("dropped")));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(dropped.as_mut(), &mut cx).is_pending());
    assert!(agent.has_active_run() && agent.state().await.is_streaming);
    drop(dropped);
    assert_idle(&agent).await;

    agent
        .prompt(AgentPromptInput::text("runs"))
        .await
        .expect("the next prompt runs");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[test]
fn batch_preview_skips_video_parts_and_preserves_wire_shape() {
    let video = crate::types::UserPart::Video(crate::types::VideoContent {
        data: "bXA0".to_string(),
        mime_type: "video/mp4".to_string(),
    });
    assert_eq!(
        serde_json::to_value(&video).unwrap(),
        serde_json::json!({
            "type": "video",
            "data": "bXA0",
            "mimeType": "video/mp4",
        })
    );
    let round_tripped: crate::types::UserPart =
        serde_json::from_value(serde_json::to_value(&video).unwrap()).unwrap();
    assert_eq!(round_tripped, video);
    let message = AgentMessage::Standard(crate::types::Message::User(crate::types::UserMessage {
        content: crate::types::UserContent::Parts(vec![
            crate::types::UserPart::Text(crate::types::TextContent {
                text: "clip ready".to_string(),
                text_signature: None,
            }),
            video,
        ]),
        timestamp: 1,
    }));
    assert_eq!(batch_preview(&[message]), "clip ready");
}
