//! Regression guard for the pa-agent -> pa-ai message boundary: `UserPart`
//! must stay `type`-tagged like the TS wire format; an untagged variant
//! silently dropped every `AgentPromptInput::Text` prompt, leaving the
//! provider with a system prompt only.

use super::*;
use crate::models::ResolvedRequestAuth;

#[tokio::test]
async fn live_target_service_tier_reaches_provider_and_reset() {
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("restored-service-tier-test".to_owned()),
            ..Default::default()
        });
    let received = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = received.clone();
    let factory = pa_ai::faux::FauxResponseStep::Factory(Arc::new(move |_, options, _, model| {
        captured.lock().unwrap().push((
            model.id.clone(),
            options.and_then(|options| options.service_tier),
        ));
        Ok(pa_ai::faux::faux_assistant_text_message(
            "ok",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ))
    }));
    registration.set_responses(vec![factory.clone(), factory]);
    let model = registration.get_model();
    let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        api_key: None,
        model: model.clone(),
        service_tier: Some(pa_types::ai::ServiceTier::Priority),
        headers: None,
    })));
    let stream_fn = switchable_stream_fn(target.clone());
    for tier in [Some(pa_types::ai::ServiceTier::Priority), None] {
        target.write().unwrap().as_mut().unwrap().service_tier = tier;
        let mut stream = stream_fn(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions::default(),
        )
        .await
        .unwrap();
        stream.result().await.unwrap();
    }
    assert_eq!(
        *received.lock().unwrap(),
        vec![
            (model.id.clone(), Some(pa_types::ai::ServiceTier::Priority)),
            (model.id, None),
        ]
    );
    registration.unregister();
}

#[tokio::test]
async fn a_panicking_live_auth_resolution_fails_only_its_call() {
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("live-auth-panic-test".to_owned()),
            ..Default::default()
        });
    registration.set_repeat_last_response(true);
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
        pa_ai::faux::faux_assistant_text_message(
            "ok",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        api_key: None,
        model: registration.get_model(),
        service_tier: None,
        headers: None,
    })));
    let resolutions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let live_auth: LiveAuthResolver = Arc::new(move |_: &Model| {
        assert_ne!(
            resolutions.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            0,
            "the first resolution panics"
        );
        ResolvedRequestAuth {
            ok: true,
            api_key: Some("live-key".to_string()),
            ..Default::default()
        }
    });
    let stream_fn = switchable_stream_fn_with_live_auth(target, live_auth);
    let call = || {
        stream_fn(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions::default(),
        )
    };
    assert!(
        call().await.is_err(),
        "the panicked resolution fails its call"
    );
    let mut stream = call().await.expect("the next call resolves afresh");
    stream.result().await.unwrap();
    assert_eq!(
        registration.received_api_keys(),
        vec![Some("live-key".to_string())]
    );
    registration.unregister();
}

#[tokio::test]
async fn live_auth_serves_the_resolution_per_call_and_never_resends_a_captured_pair() {
    // One served (api key, headers) pair per provider call.
    type ServedAuth = (
        Option<String>,
        Option<std::collections::HashMap<String, String>>,
    );
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("live-auth-seam-test".to_owned()),
            ..Default::default()
        });
    let received: Arc<std::sync::Mutex<Vec<ServedAuth>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&received);
    let factory = pa_ai::faux::FauxResponseStep::Factory(Arc::new(move |_, options, _, _| {
        captured.lock().unwrap().push((
            options.and_then(|options| options.api_key.clone()),
            options.and_then(|options| options.headers.clone()),
        ));
        Ok(pa_ai::faux::faux_assistant_text_message(
            "ok",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ))
    }));
    registration.set_repeat_last_response(true);
    registration.set_responses(vec![factory]);
    let model = registration.get_model();
    let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        api_key: Some("stale-access".to_string()),
        model: model.clone(),
        service_tier: None,
        // The captured pair carries a team header: a fresh
        // credential WITHOUT one must clear it, not keep serving it
        // on the new key (a re-login from a team key to a personal
        // key leaves no X-Prime-Team-ID behind).
        headers: Some(std::collections::BTreeMap::from([(
            "X-Prime-Team-ID".to_string(),
            "team-old".to_string(),
        )])),
    })));
    // The scripted resolutions, served one per provider call: a
    // resolution that serves no key (a logout with no configured
    // fallback), a fresh rotated credential (with a team header), a
    // fresh credential carrying NO header (the captured header must
    // clear, not linger on the new key), and the `models.json`
    // fallback key (a key that is not a credential, but it IS the
    // resolution's answer — TS serves it when no credential serves).
    // Each entry is a shape the registry produces.
    let queue: Arc<std::sync::Mutex<std::collections::VecDeque<ResolvedRequestAuth>>> = Arc::new(
        std::sync::Mutex::new(std::collections::VecDeque::from(vec![
            ResolvedRequestAuth {
                ok: true,
                api_key: None,
                headers: None,
                error: None,
                request_model: None,
            },
            ResolvedRequestAuth {
                ok: true,
                api_key: Some("fresh-access".to_string()),
                headers: Some(std::collections::BTreeMap::from([(
                    "X-Prime-Team-ID".to_string(),
                    "team-1".to_string(),
                )])),
                error: None,
                request_model: None,
            },
            ResolvedRequestAuth {
                ok: true,
                api_key: Some("fresh-access-2".to_string()),
                headers: None,
                error: None,
                request_model: None,
            },
            ResolvedRequestAuth {
                ok: true,
                api_key: Some("sk-config-fallback".to_string()),
                headers: None,
                error: None,
                request_model: None,
            },
        ])),
    );
    let consulted: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let resolver_queue = Arc::clone(&queue);
    let resolver_consulted = Arc::clone(&consulted);
    let live_auth: LiveAuthResolver = Arc::new(move |model: &Model| {
        resolver_consulted.lock().unwrap().push(model.id.clone());
        resolver_queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default()
    });
    let stream_fn = switchable_stream_fn_with_live_auth(target, live_auth);
    for (expected_key, expected_header) in [
        // No key resolves: the call streams keyless — the captured
        // pair (its key and its team header) never resends.
        (None, None),
        (Some("fresh-access"), Some("team-1")),
        // The fresh credential carries no header: the captured team
        // header clears — it must not linger on the new key.
        (Some("fresh-access-2"), None),
        // The configured `models.json` fallback key is the
        // resolution's answer: it serves per call, never the
        // captured pair.
        (Some("sk-config-fallback"), None),
    ] {
        let mut stream = stream_fn(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions::default(),
        )
        .await
        .expect("the stream call succeeds");
        stream.result().await.expect("the stream settles");
        let (api_key, headers) = received
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the factory ran");
        assert_eq!(api_key.as_deref(), expected_key, "the served api key");
        assert_eq!(
            headers
                .as_ref()
                .and_then(|headers| headers.get("X-Prime-Team-ID").map(String::as_str)),
            expected_header,
            "the served headers: {headers:?}"
        );
    }
    // A resolution that fails (no usable credential, an unreadable
    // store) fails the call with its auth error — the TS streamFn
    // throws it (v0.9.8 sdk.ts:303-305) — and the captured pair never
    // rescues the call.
    queue.lock().unwrap().push_back(ResolvedRequestAuth {
        ok: false,
        api_key: None,
        headers: None,
        error: Some("No API key found for \"battery\"".to_string()),
        request_model: None,
    });
    let Err(error) = stream_fn(
        AgentModel::unknown(),
        LlmContext::default(),
        StreamRequestOptions::default(),
    )
    .await
    else {
        panic!("a failed resolution fails the call")
    };
    assert!(
        error.to_string().contains("No API key found"),
        "the call carries the resolution's auth error: {error}"
    );
    assert_eq!(
        received.lock().unwrap().len(),
        4,
        "the failed call admits no provider request"
    );
    // Every consultation was for the slot's serving model.
    assert_eq!(*consulted.lock().unwrap(), vec![model.id.clone(); 5]);
    registration.unregister();
}

/// A resolution that carries a request model (TS `requestModel`: the
/// xAI request shape follows the credential the resolution serves)
/// adopts it on the provider call — a live credential or the fallback
/// key alike; a resolution without one keeps the target's model.
#[tokio::test]
async fn live_auth_adopts_a_serving_request_model() {
    // The adapted request model rides a test-only api registered for
    // this test alone: a unique registration is never replaced by
    // `resolve_provider`'s one-time `ensure_builtins` (which
    // re-registers the built-in api names) and no other test's
    // dispatch shares it; the faux records its calls without any
    // network, exactly like the daemon's xai-shape test.
    let adapted_api = "live-auth-adapted-request-model-test".to_string();
    let adapted_registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some(adapted_api.clone()),
            ..Default::default()
        });
    let received: Arc<std::sync::Mutex<Vec<(String, String)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured_adapted = Arc::clone(&received);
    adapted_registration.set_repeat_last_response(true);
    adapted_registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(Arc::new(
        move |_, _options, _, model| {
            captured_adapted
                .lock()
                .unwrap()
                .push((model.id.clone(), model.api.clone()));
            Ok(pa_ai::faux::faux_assistant_text_message(
                "ok",
                pa_ai::faux::FauxAssistantMessageOptions::default(),
            ))
        },
    ))]);
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("live-auth-request-model-test".to_owned()),
            ..Default::default()
        });
    let captured = Arc::clone(&received);
    let factory = pa_ai::faux::FauxResponseStep::Factory(Arc::new(move |_, _options, _, model| {
        captured
            .lock()
            .unwrap()
            .push((model.id.clone(), model.api.clone()));
        Ok(pa_ai::faux::faux_assistant_text_message(
            "ok",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ))
    }));
    registration.set_repeat_last_response(true);
    registration.set_responses(vec![factory]);
    let slot_model = registration.get_model();
    let mut adapted_model = slot_model.clone();
    adapted_model.id = "adapted-grok".to_string();
    adapted_model.api = adapted_api.clone();
    let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        api_key: Some("stale-access".to_string()),
        model: slot_model.clone(),
        service_tier: None,
        headers: None,
    })));
    let queue: Arc<std::sync::Mutex<std::collections::VecDeque<ResolvedRequestAuth>>> = Arc::new(
        std::sync::Mutex::new(std::collections::VecDeque::from(vec![
            ResolvedRequestAuth {
                ok: true,
                api_key: Some("fresh-access".to_string()),
                headers: None,
                error: None,
                request_model: Some(adapted_model.clone()),
            },
            ResolvedRequestAuth {
                ok: true,
                api_key: Some("fresh-access".to_string()),
                headers: None,
                error: None,
                request_model: None,
            },
            // A logged-out xAI store resolves no live credential
            // WITH an API-key-shaped request model (the registry
            // computes it regardless of the lookup): the resolution's
            // answer serves per call — the fallback key rides the
            // API-key shape, and a captured subscription token never
            // does.
            ResolvedRequestAuth {
                ok: true,
                api_key: Some("sk-config-fallback".to_string()),
                headers: None,
                error: None,
                request_model: Some(adapted_model.clone()),
            },
        ])),
    );
    let resolver_queue = Arc::clone(&queue);
    let live_auth: LiveAuthResolver = Arc::new(move |_model: &Model| {
        resolver_queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default()
    });
    let stream_fn = switchable_stream_fn_with_live_auth(target, live_auth);
    for _ in 0..3 {
        let mut stream = stream_fn(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions::default(),
        )
        .await
        .expect("the stream call succeeds");
        stream.result().await.expect("the stream settles");
    }
    // Call 1 adopted the served request model; call 2 (no request
    // model) kept the target's model; call 3's resolution carried no
    // live credential but a request model, and the resolution's
    // answer served — the fallback key on the API-key shape, never a
    // captured subscription token.
    assert_eq!(
        *received.lock().unwrap(),
        vec![
            ("adapted-grok".to_string(), adapted_api.clone()),
            (slot_model.id.clone(), slot_model.api.clone()),
            ("adapted-grok".to_string(), adapted_api.clone()),
        ]
    );
    registration.unregister();
    adapted_registration.unregister();
}

/// A turn abort during a held OAuth refresh settles the stream
/// immediately — the abort error, never the refresh's completion —
/// and the provider request is never admitted after the abort. The
/// offloaded resolution still lands the refreshed credential, so the
/// next call serves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_a_held_refresh_returns_the_abort_error_and_serves_nothing() {
    struct HeldRefresh {
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        completed: std::sync::Arc<std::sync::Mutex<bool>>,
    }
    impl pa_ai::oauth::ProviderHttp for HeldRefresh {
        fn request(
            &self,
            request: pa_ai::oauth::ProviderHttpRequest,
            _timeout_ms: u64,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<pa_ai::oauth::ProviderHttpResponse, String>>
                    + Send
                    + '_,
            >,
        > {
            assert_eq!(
                request.url, "https://platform.claude.com/v1/oauth/token",
                "the held transport serves the Anthropic token endpoint"
            );
            Box::pin(async move {
                self.entered.send(()).expect("the abort observer lives");
                self.release
                    .lock()
                    .expect("release channel")
                    .recv()
                    .expect("the test releases the refresh");
                *self.completed.lock().expect("completed flag") = true;
                Ok(pa_ai::oauth::ProviderHttpResponse {
                        status: 200,
                        body: r#"{"access_token":"fresh-access","refresh_token":"fresh-refresh","expires_in":3600}"#
                            .to_owned(),
                    })
            })
        }
    }
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let completed = std::sync::Arc::new(std::sync::Mutex::new(false));
    let http = std::sync::Arc::new(HeldRefresh {
        entered: entered_tx,
        release: std::sync::Mutex::new(release_rx),
        completed: std::sync::Arc::clone(&completed),
    });
    let integration: std::sync::Arc<dyn crate::auth::OAuthIntegration> =
        std::sync::Arc::new(crate::auth::ProviderOAuth::with_transports(
            std::sync::Arc::new(pa_ai::oauth::ReqwestCodexHttp::new()),
            http,
        ));
    let data = crate::auth::AuthStorageData(
        serde_json::json!({
            "anthropic": {
                "type": "oauth", "access": "expired-access",
                "refresh": "expired-refresh", "expires": 1
            }
        })
        .as_object()
        .expect("an object")
        .clone(),
    );
    let auth = crate::auth::AuthStorage::in_memory_without_env(&data, integration);
    let registry = std::sync::Arc::new(std::sync::Mutex::new(
        crate::models::ModelRegistry::in_memory(auth),
    ));
    let mut model = registry
        .lock()
        .expect("registry")
        .get_all()
        .iter()
        .find(|candidate| candidate.provider == crate::auth::ANTHROPIC_PROVIDER_ID)
        .expect("the catalog carries an Anthropic model")
        .clone();
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("live-auth-abort-test".to_owned()),
            ..Default::default()
        });
    registration.set_repeat_last_response(true);
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
        pa_ai::faux::faux_assistant_text_message(
            "ok",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    model.api = "live-auth-abort-test".to_string();
    let resolver_registry = std::sync::Arc::clone(&registry);
    let live_auth: LiveAuthResolver = Arc::new(move |model: &Model| {
        resolver_registry
            .lock()
            .expect("registry")
            .get_api_key_and_headers(model, model.headers.as_ref())
    });
    let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        model,
        api_key: Some("expired-access".to_string()),
        service_tier: None,
        headers: None,
    })));
    let stream_fn = switchable_stream_fn_with_live_auth(target, live_auth);
    let controller = pa_agent::abort::AbortController::new();
    let signal = controller.signal();
    let (ack_tx, ack_rx) = std::sync::mpsc::channel::<()>();
    let aborter = std::thread::spawn(move || {
        entered_rx
            .recv()
            .expect("the held refresh entered the token endpoint");
        controller.abort();
        // The test thread releases the held refresh right after its
        // still-held assertion, so nothing races the assertion. The
        // timeout covers a resolution that runs on the stream's own
        // thread (the abort cannot settle the call there before the
        // refresh completes): the release lands anyway, so the
        // assertions below fail instead of the suite hanging on the
        // held fetch.
        let _ = ack_rx.recv_timeout(std::time::Duration::from_secs(30));
        release_tx.send(()).expect("the release channel is open");
    });
    let outcome = pa_agent::abort::race_with_abort(
        stream_fn(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions {
                signal: signal.clone(),
                ..Default::default()
            },
        ),
        &signal,
    )
    .await;
    // The refresh is STILL HELD here: the abort settled the stream
    // without waiting for it. The release follows this assertion in
    // causal order — the observer releases on the ack below, or on
    // its timeout escape — so a slow runner can never flip the flag
    // underneath the assertion.
    assert!(
        !*completed.lock().expect("completed flag"),
        "the abort settled the stream before the refresh completed"
    );
    ack_tx
        .send(())
        .expect("the ack channel is open; the assertion above ran first");
    aborter.join().expect("the abort observer");
    // Flatten the double Result like the production loop's race
    // (`agent_loop::abort::race_with_abort`): the seam's abort error
    // rides the stream future's own Result.
    let Err(error) = outcome.and_then(std::convert::identity) else {
        panic!("the turn abort must win over the held refresh")
    };
    assert!(pa_agent::abort::is_abort_error(&error));
    assert!(
        registration.received_api_keys().is_empty(),
        "no provider request is admitted after the abort"
    );
    // The offloaded resolution completed in the background and landed
    // the refreshed credential: the next provider call serves it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let stored = registry
            .lock()
            .expect("registry")
            .auth
            .get_all()
            .credential(crate::auth::ANTHROPIC_PROVIDER_ID)
            .map(|credential| match credential {
                crate::auth::AuthCredential::Oauth { access, .. } => access,
                _ => String::new(),
            });
        if stored.as_deref() == Some("fresh-access") {
            break;
        }
        assert!(
            deadline > std::time::Instant::now(),
            "the offloaded refresh never landed: {stored:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    registration.unregister();
}

/// The post-resolution abort re-check: the abort can land in the same
/// instant the resolution completes — here the resolver itself fires
/// the abort, then returns a serving pair — so the unbiased select
/// sees both arms ready. Whichever arm wins, the seam must settle the
/// call with the abort error and admit no provider request; the
/// re-check is the only guard when the resolution arm wins. The loop
/// runs the race a fixed 40 times (a single fair poll can hand either
/// arm the win on each run), so the resolution arm gets many chances
/// to win; the empty received-keys assertion fails a seam that admits
/// the request on any resolution-arm win.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abort_landing_with_the_resolution_never_admits_the_request() {
    const RUNS: usize = 40;
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("live-auth-recheck-test".to_owned()),
            ..Default::default()
        });
    registration.set_repeat_last_response(true);
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
        pa_ai::faux::faux_assistant_text_message(
            "ok",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    for _ in 0..RUNS {
        let controller = Arc::new(std::sync::Mutex::new(
            pa_agent::abort::AbortController::new(),
        ));
        let signal = controller.lock().unwrap().signal();
        let resolver_controller = Arc::clone(&controller);
        let resolver: LiveAuthResolver = Arc::new(move |_model| {
            resolver_controller.lock().unwrap().abort();
            ResolvedRequestAuth {
                ok: true,
                api_key: Some("fresh-after-abort".to_string()),
                headers: None,
                error: None,
                request_model: None,
            }
        });
        let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
            api_key: Some("captured-key".to_string()),
            model: registration.get_model(),
            service_tier: None,
            headers: None,
        })));
        let stream_fn = switchable_stream_fn_with_live_auth(target, resolver);
        let outcome = stream_fn(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions {
                signal: signal.clone(),
                ..Default::default()
            },
        )
        .await;
        assert!(
            pa_agent::abort::is_abort_error(&outcome.err().expect("the abort error")),
            "the abort landing with the resolution settles the call"
        );
    }
    assert!(
        registration.received_api_keys().is_empty(),
        "no provider request is admitted after the abort"
    );
    registration.unregister();
}

/// The shared schedule for the detached-refresh store-change pins: a
/// Stop during an OAuth refresh settles the stream immediately, but
/// the offloaded resolution keeps
/// running to completion. When a credential change lands meanwhile,
/// the detached refresh's commit must keep it — the current entry,
/// including deletion, stays authoritative and the fetched grant is
/// discarded. Returns the agent dir (its tempdir kept alive) for the
/// caller's store assertions.
async fn an_aborted_refresh_keeps_a_concurrent_store_change(
    store_change: impl FnOnce(&std::path::Path) + Send + 'static,
) -> (tempfile::TempDir, std::path::PathBuf) {
    struct HeldRefresh {
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl pa_ai::oauth::ProviderHttp for HeldRefresh {
        fn request(
            &self,
            request: pa_ai::oauth::ProviderHttpRequest,
            _timeout_ms: u64,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<pa_ai::oauth::ProviderHttpResponse, String>>
                    + Send
                    + '_,
            >,
        > {
            assert_eq!(
                request.url, "https://platform.claude.com/v1/oauth/token",
                "the held transport serves the Anthropic token endpoint"
            );
            Box::pin(async move {
                self.entered.send(()).expect("the abort observer lives");
                self.release
                    .lock()
                    .expect("release channel")
                    .recv()
                    .expect("the test releases the refresh");
                Ok(pa_ai::oauth::ProviderHttpResponse {
                        status: 200,
                        body: r#"{"access_token":"refreshed-access","refresh_token":"rotated-refresh","expires_in":3600}"#
                            .to_owned(),
                    })
            })
        }
    }
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let integration: std::sync::Arc<dyn crate::auth::OAuthIntegration> =
        std::sync::Arc::new(crate::auth::ProviderOAuth::with_transports(
            std::sync::Arc::new(pa_ai::oauth::ReqwestCodexHttp::new()),
            std::sync::Arc::new(HeldRefresh {
                entered: entered_tx,
                release: std::sync::Mutex::new(release_rx),
            }),
        ));
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
            dir.path().join("auth.json"),
            r#"{"anthropic":{"type":"oauth","access":"expired-access","refresh":"old-refresh","expires":1}}"#,
        )
        .unwrap();
    let agent_dir = dir.path().to_path_buf();
    // A fresh store and registry per provider call, over the file the
    // test mutates.
    let resolver_dir = agent_dir.clone();
    let resolver_integration = std::sync::Arc::clone(&integration);
    let live_auth: LiveAuthResolver = Arc::new(move |model: &Model| {
        let auth = crate::auth::AuthStorage::create_with_oauth(
            &resolver_dir,
            std::sync::Arc::clone(&resolver_integration),
        );
        let mut registry =
            crate::models::ModelRegistry::create(auth, resolver_dir.join("models.json"));
        let resolved = registry.get_api_key_and_headers(model, model.headers.as_ref());
        finished_tx.send(()).expect("the finished observer lives");
        resolved
    });
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("live-auth-resurrection-test".to_owned()),
            ..Default::default()
        });
    registration.set_repeat_last_response(true);
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
        pa_ai::faux::faux_assistant_text_message(
            "ok",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    let mut model = registration.get_model();
    model.provider = crate::auth::ANTHROPIC_PROVIDER_ID.to_string();
    let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        model,
        api_key: Some("expired-access".to_string()),
        service_tier: None,
        headers: None,
    })));
    let stream_fn = switchable_stream_fn_with_live_auth(target, live_auth);
    let controller = pa_agent::abort::AbortController::new();
    let signal = controller.signal();
    let aborter_dir = agent_dir.clone();
    let aborter = std::thread::spawn(move || {
        entered_rx
            .recv()
            .expect("the held refresh entered the token endpoint");
        controller.abort();
        // The credential change lands while the detached fetch is
        // held: the store is authoritative when it completes.
        store_change(&aborter_dir);
        release_tx.send(()).expect("the release channel is open");
    });
    let outcome = pa_agent::abort::race_with_abort(
        stream_fn(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions {
                signal: signal.clone(),
                ..Default::default()
            },
        ),
        &signal,
    )
    .await;
    aborter.join().expect("the abort observer");
    let Err(error) = outcome.and_then(std::convert::identity) else {
        panic!("the turn abort must win over the held refresh")
    };
    assert!(pa_agent::abort::is_abort_error(&error));
    assert!(
        registration.received_api_keys().is_empty(),
        "no provider request is admitted after the abort"
    );
    // The detached resolution completed: its commit either kept the
    // store change (the guard) or overwrote it (the defect).
    finished_rx
        .recv()
        .expect("the detached resolution completes");
    registration.unregister();
    (dir, agent_dir)
}

/// A completed logout survives an aborted refresh that completes
/// detached: the logged-out grant is never resurrected by the fetched
/// token's commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aborted_refresh_never_resurrects_a_logout() {
    let (_dir, agent_dir) = an_aborted_refresh_keeps_a_concurrent_store_change(|agent_dir| {
        crate::auth::AuthStorage::create(agent_dir).logout(crate::auth::ANTHROPIC_PROVIDER_ID);
    })
    .await;
    assert!(
        !crate::auth::AuthStorage::create(&agent_dir).has(crate::auth::ANTHROPIC_PROVIDER_ID),
        "logout must stay logged out after the aborted refresh completes: {}",
        std::fs::read_to_string(agent_dir.join("auth.json")).unwrap()
    );
}

/// A new API-key login survives an aborted refresh that completes
/// detached: the stored key is never overwritten with the old grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aborted_refresh_never_overwrites_a_new_api_key_login() {
    let (_dir, agent_dir) = an_aborted_refresh_keeps_a_concurrent_store_change(|agent_dir| {
        crate::auth::AuthStorage::create(agent_dir).set(
            crate::auth::ANTHROPIC_PROVIDER_ID,
            crate::auth::AuthCredential::ApiKey {
                key: "new-login-key".to_string(),
                prime_team: None,
            },
        );
    })
    .await;
    assert_eq!(
        crate::auth::AuthStorage::create(&agent_dir)
            .get_api_key(crate::auth::ANTHROPIC_PROVIDER_ID)
            .as_deref(),
        Some("new-login-key"),
        "the new API-key login must survive the aborted refresh: {}",
        std::fs::read_to_string(agent_dir.join("auth.json")).unwrap()
    );
}

#[tokio::test]
async fn requested_transport_reaches_the_provider() {
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("requested-transport-test".to_owned()),
            ..Default::default()
        });
    let received = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = received.clone();
    let factory = pa_ai::faux::FauxResponseStep::Factory(Arc::new(move |_, options, _, _| {
        captured
            .lock()
            .unwrap()
            .push(options.and_then(|options| options.transport));
        Ok(pa_ai::faux::faux_assistant_text_message(
            "ok",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ))
    }));
    registration.set_responses(vec![factory.clone(), factory]);
    let model = registration.get_model();
    for transport in [Some(pa_agent::types::Transport::Sse), None] {
        let mut stream = stream_once(
            &model,
            None,
            None,
            None,
            LlmContext::default(),
            StreamRequestOptions {
                transport,
                ..Default::default()
            },
        )
        .unwrap();
        stream.result().await.unwrap();
    }
    assert_eq!(
        *received.lock().unwrap(),
        vec![Some(pa_types::ai::Transport::Sse), None]
    );
    registration.unregister();
}

#[test]
fn prompt_text_message_round_trips() {
    let message = pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::User(
        pa_agent::types::UserMessage {
            content: pa_agent::types::UserContent::Parts(vec![pa_agent::types::UserPart::Text(
                pa_agent::types::TextContent {
                    text: "reply with ok".into(),
                    text_signature: None,
                },
            )]),
            timestamp: 1,
        },
    ));
    let converted: Option<pa_types::ai::Message> = json_round_trip(&message);
    assert_eq!(
        converted,
        Some(pa_types::ai::Message::User(pa_types::ai::UserMessage {
            content: pa_types::ai::UserContent::Blocks(vec![pa_types::ai::UserContentBlock::Text(
                pa_types::ai::TextContent {
                    text: "reply with ok".into(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                }
            ),]),
            timestamp: 1,
            rest: serde_json::Map::default(),
        }))
    );
}

/// Regression guard: provider signatures must survive the round-trip. pa-agent has no
/// catch-all field, so a key-casing mismatch silently dropped them — a Rust-written
/// session lost the signature TS-written ones carry.
#[test]
fn provider_signatures_round_trip_both_directions() {
    let thinking = pa_types::ai::ThinkingContent {
        thinking: "trace".into(),
        thinking_signature: Some("sig-1".into()),
        redacted: None,
        rest: serde_json::Map::default(),
    };
    let wire = serde_json::to_value(&thinking).unwrap();
    assert_eq!(
        wire.get("thinkingSignature").and_then(|v| v.as_str()),
        Some("sig-1"),
        "the TS wire key is camelCase: {wire}"
    );
    // pa-ai stream output -> the pa-agent loop's message form.
    let agent_thinking: pa_agent::types::ThinkingContent = serde_json::from_value(wire).unwrap();
    assert_eq!(agent_thinking.thinking_signature.as_deref(), Some("sig-1"));
    // The loop's message -> the provider-facing pa-ai form again.
    let back: pa_types::ai::ThinkingContent =
        serde_json::from_value(serde_json::to_value(&agent_thinking).unwrap()).unwrap();
    assert_eq!(back.thinking_signature.as_deref(), Some("sig-1"));
    // The tool-call thought signature (Google) rides the same boundary.
    let tool_call = pa_types::ai::ToolCall {
        id: "toolu_1".into(),
        name: "bash".into(),
        arguments: serde_json::Map::new(),
        thought_signature: Some("sig-2".into()),
        rest: serde_json::Map::default(),
    };
    let wire = serde_json::to_value(&tool_call).unwrap();
    assert_eq!(
        wire.get("thoughtSignature").and_then(|v| v.as_str()),
        Some("sig-2"),
        "the TS wire key is camelCase: {wire}"
    );
    let agent_tool_call: pa_agent::types::ToolCall = serde_json::from_value(wire).unwrap();
    assert_eq!(agent_tool_call.thought_signature.as_deref(), Some("sig-2"));
}

/// A delayed faux response holds the request mid-wait; `ModelStream::close` cancels the fetch
/// NOW, so the stream settles on the aborted message instead of waiting out the hold.
#[tokio::test]
async fn closing_the_stream_cancels_a_held_fetch_immediately() {
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("held-fetch-close-test".to_string()),
            ..Default::default()
        });
    let model = registration.get_model();
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Delayed {
        message: pa_ai::faux::faux_assistant_text_message(
            "held reply",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
        delay_ms: 60_000,
    }]);
    let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        api_key: None,
        model: model.clone(),
        service_tier: None,
        headers: None,
    })));
    let stream_fn = switchable_stream_fn(target);
    let mut stream = stream_fn(
        pa_agent::types::Model::unknown(),
        LlmContext::default(),
        StreamRequestOptions::default(),
    )
    .await
    .expect("stream start");
    // Abort the turn mid-wait.
    stream.close();
    let settled = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
        .await
        .expect("the closed stream settles immediately, not after the 60s hold")
        .expect("stream result");
    assert_eq!(settled.stop_reason, pa_agent::types::StopReason::Aborted);
    assert_eq!(
        settled.error_message.as_deref(),
        Some("Request was aborted")
    );
    // No usage on a mid-wait abort (TS `EMPTY_USAGE`: no partial
    // message ever streamed).
    let usage = settled.usage;
    assert_eq!(usage.total_tokens, 0);
    assert_eq!(usage.input, 0);
    assert_eq!(usage.output, 0);
    assert_eq!(usage.cost.total, 0.0);
    registration.unregister();
}

#[tokio::test]
async fn switchable_stream_fn_downgrades_target_after_multimodal_400() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&hits);
    let server = tokio::spawn(async move {
        for expected_idx in 0..3 {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(&mut socket);
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.expect("header");
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut buf = vec![0u8; content_length];
            reader.read_exact(&mut buf).await.expect("body");
            let body = String::from_utf8_lossy(&buf).to_string();
            let idx = server_hits.fetch_add(1, Ordering::SeqCst);
            assert_eq!(idx, expected_idx);
            if idx == 0 {
                assert!(body.contains("image_url"));
                let err_body = r#"{"error":{"message":"not a multimodal model"}}"#;
                let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    );
                socket.write_all(resp.as_bytes()).await.expect("write 400");
            } else {
                assert!(
                    !body.contains("image_url"),
                    "request {idx} must not carry image_url after downgrade: {body}"
                );
                let sse = concat!(
                    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":null}]}"#,
                    "\n\n",
                    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
                    "\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                socket.write_all(resp.as_bytes()).await.expect("write 200");
            }
        }
    });

    let model: Model = serde_json::from_value(serde_json::json!({
        "id": "INTELLECT-4-RL-v2-860-bf16",
        "name": "INTELLECT 4",
        "api": "openai-completions",
        "provider": "prime-inference",
        "baseUrl": format!("http://{addr}/v1"),
        "reasoning": false,
        "input": ["text", "image"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 128_000,
        "maxTokens": 4096,
    }))
    .expect("model");
    let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        api_key: Some("sk-test".to_string()),
        model,
        service_tier: None,
        headers: None,
    })));
    let stream_fn = switchable_stream_fn(Arc::clone(&target));

    let user_msg: pa_agent::types::Message = serde_json::from_value(serde_json::json!({
        "role": "user",
        "content": [{
            "type": "image",
            "data": "iVBORw0KGgo=",
            "mimeType": "image/png"
        }],
        "timestamp": 1
    }))
    .expect("user image message");
    let image_context = LlmContext {
        system_prompt: None,
        messages: vec![user_msg],
        tools: Vec::new(),
    };

    let mut s1 = stream_fn(
        pa_agent::types::Model::unknown(),
        image_context.clone(),
        StreamRequestOptions::default(),
    )
    .await
    .expect("turn 1 start");
    let r1 = s1.result().await.expect("turn 1 settled");
    assert_eq!(r1.stop_reason, pa_agent::types::StopReason::Stop);
    assert!(
        !target
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .model
            .input
            .contains(&pa_types::ai::ModelInput::Image),
        "live ProviderTarget must strip ModelInput::Image after downgrade"
    );

    let mut s2 = stream_fn(
        pa_agent::types::Model::unknown(),
        image_context,
        StreamRequestOptions::default(),
    )
    .await
    .expect("turn 2 start");
    let r2 = s2.result().await.expect("turn 2 settled");
    assert_eq!(r2.stop_reason, pa_agent::types::StopReason::Stop);

    server.await.expect("server done");
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

/// Root/daemon live-auth streams (`switchable_stream_fn_with_live_auth`)
/// also persist `ModelInput::Image` removal on the live `ProviderTarget`
/// after an upstream multimodal HTTP 400 rejection so later turns avoid
/// paying another HTTP 400.
#[tokio::test]
async fn switchable_stream_fn_with_live_auth_downgrades_target_after_multimodal_400() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&hits);
    let server = tokio::spawn(async move {
        for expected_idx in 0..3 {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(&mut socket);
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.expect("header");
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut buf = vec![0u8; content_length];
            reader.read_exact(&mut buf).await.expect("body");
            let body = String::from_utf8_lossy(&buf).to_string();
            let idx = server_hits.fetch_add(1, Ordering::SeqCst);
            assert_eq!(idx, expected_idx);
            if idx == 0 {
                assert!(body.contains("image_url"));
                let err_body = r#"{"error":{"message":"not a multimodal model"}}"#;
                let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    );
                socket.write_all(resp.as_bytes()).await.expect("write 400");
            } else {
                assert!(!body.contains("image_url"), "req {idx}: {body}");
                let sse = concat!(
                    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":null}]}"#,
                    "\n\n",
                    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
                    "\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                socket.write_all(resp.as_bytes()).await.expect("write 200");
            }
        }
    });

    let model: Model = serde_json::from_value(serde_json::json!({
        "id": "INTELLECT-4-RL-v2-860-bf16",
        "name": "INTELLECT 4",
        "api": "openai-completions",
        "provider": "prime-inference",
        "baseUrl": format!("http://{addr}/v1"),
        "reasoning": false,
        "input": ["text", "image"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 128_000,
        "maxTokens": 4_096,
    }))
    .expect("model");
    let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        api_key: Some("sk-test".to_string()),
        model,
        service_tier: None,
        headers: None,
    })));
    let live_auth: LiveAuthResolver = Arc::new(|_model| crate::models::ResolvedRequestAuth {
        ok: true,
        api_key: Some("sk-live".to_string()),
        headers: None,
        request_model: None,
        error: None,
    });
    let stream_fn = switchable_stream_fn_with_live_auth(Arc::clone(&target), live_auth);

    let user_msg: pa_agent::types::Message = serde_json::from_value(serde_json::json!({
        "role": "user",
        "content": [{ "type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png" }],
        "timestamp": 1
    }))
    .expect("user image message");
    let image_context = LlmContext {
        system_prompt: None,
        messages: vec![user_msg],
        tools: Vec::new(),
    };

    let mut s1 = stream_fn(
        pa_agent::types::Model::unknown(),
        image_context.clone(),
        StreamRequestOptions::default(),
    )
    .await
    .expect("turn 1 start");
    assert_eq!(
        s1.result().await.expect("turn 1 settled").stop_reason,
        pa_agent::types::StopReason::Stop
    );
    assert!(
        !target
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .model
            .input
            .contains(&pa_types::ai::ModelInput::Image),
        "live-auth ProviderTarget must strip ModelInput::Image after downgrade"
    );

    let mut s2 = stream_fn(
        pa_agent::types::Model::unknown(),
        image_context,
        StreamRequestOptions::default(),
    )
    .await
    .expect("turn 2 start");
    assert_eq!(
        s2.result().await.expect("turn 2 settled").stop_reason,
        pa_agent::types::StopReason::Stop
    );

    server.await.expect("server done");
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

/// When `LiveAuthResolver` returns a fresh `resolved.request_model` (e.g.
/// xAI live auth rewriting model id/baseUrl per call with `input: ["text", "image"]`),
/// an upstream multimodal HTTP 400 still strips `ModelInput::Image` from the
/// live slot on turn 1 and preserves the downgrade on `request_model` on turn 2.
#[tokio::test]
async fn switchable_stream_fn_with_live_auth_preserves_downgrade_across_request_model_override() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&hits);
    let server = tokio::spawn(async move {
        for expected_idx in 0..3 {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(&mut socket);
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.expect("header");
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut buf = vec![0u8; content_length];
            reader.read_exact(&mut buf).await.expect("body");
            let body = String::from_utf8_lossy(&buf).to_string();
            let idx = server_hits.fetch_add(1, Ordering::SeqCst);
            assert_eq!(idx, expected_idx);
            if idx == 0 {
                assert!(body.contains("image_url"));
                let err_body = r#"{"error":{"message":"not a multimodal model"}}"#;
                let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    );
                socket.write_all(resp.as_bytes()).await.expect("write 400");
            } else {
                assert!(!body.contains("image_url"), "req {idx}: {body}");
                let sse = concat!(
                    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":null}]}"#,
                    "\n\n",
                    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
                    "\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                socket.write_all(resp.as_bytes()).await.expect("write 200");
            }
        }
    });

    let slot_model: Model = serde_json::from_value(serde_json::json!({
        "id": "slot-model",
        "name": "Slot Model",
        "api": "openai-completions",
        "provider": "xai",
        "baseUrl": format!("http://{addr}/v1"),
        "reasoning": false,
        "input": ["text", "image"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 128_000,
        "maxTokens": 4_096,
    }))
    .expect("slot model");
    let override_model: Model = serde_json::from_value(serde_json::json!({
        "id": "routed-override-model",
        "name": "Routed Override Model",
        "api": "openai-completions",
        "provider": "xai-live",
        "baseUrl": format!("http://{addr}/v1"),
        "reasoning": false,
        "input": ["text", "image"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 128_000,
        "maxTokens": 4_096,
    }))
    .expect("override model");
    let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        api_key: Some("sk-test".to_string()),
        model: slot_model,
        service_tier: None,
        headers: None,
    })));
    let live_auth: LiveAuthResolver = Arc::new(move |_model| crate::models::ResolvedRequestAuth {
        ok: true,
        api_key: Some("sk-live".to_string()),
        headers: None,
        request_model: Some(override_model.clone()),
        error: None,
    });
    let stream_fn = switchable_stream_fn_with_live_auth(Arc::clone(&target), live_auth);

    let user_msg: pa_agent::types::Message = serde_json::from_value(serde_json::json!({
        "role": "user",
        "content": [{ "type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png" }],
        "timestamp": 1
    }))
    .expect("user image message");
    let image_context = LlmContext {
        system_prompt: None,
        messages: vec![user_msg],
        tools: Vec::new(),
    };

    let mut s1 = stream_fn(
        pa_agent::types::Model::unknown(),
        image_context.clone(),
        StreamRequestOptions::default(),
    )
    .await
    .expect("turn 1 start");
    assert_eq!(
        s1.result().await.expect("turn 1 settled").stop_reason,
        pa_agent::types::StopReason::Stop
    );
    assert!(
        !target
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .model
            .input
            .contains(&pa_types::ai::ModelInput::Image),
        "slot model must strip ModelInput::Image even when request_model overrode id/provider"
    );

    let mut s2 = stream_fn(
        pa_agent::types::Model::unknown(),
        image_context,
        StreamRequestOptions::default(),
    )
    .await
    .expect("turn 2 start");
    assert_eq!(
        s2.result().await.expect("turn 2 settled").stop_reason,
        pa_agent::types::StopReason::Stop
    );

    server.await.expect("server done");
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}
