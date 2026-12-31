use super::*;

#[test]
fn timeout_arg_is_clamped_to_the_allowed_range() {
    assert_eq!(timeout_arg_ms(&json!({ "code": "" })), None);
    assert_eq!(timeout_arg_ms(&json!({ "timeout": 5 })), Some(5_000));
    assert_eq!(timeout_arg_ms(&json!({ "timeout": 0 })), Some(1_000));
    assert_eq!(
        timeout_arg_ms(&json!({ "timeout": 3600 })),
        Some(PYTHON_REPL_TIMEOUT_MAX_S * 1000)
    );
}

#[test]
fn video_blocks_keep_only_video_attachments() {
    let attachment = |mime_type: &str| KernelAttachment {
        mime_type: mime_type.to_string(),
        data: "QQ==".to_string(),
        path: None,
    };
    assert_eq!(
        video_blocks_from_attachments(&[
            attachment("image/png"),
            attachment("video/mp4"),
            attachment("application/pdf"),
            attachment("video/webm"),
        ]),
        vec![
            ToolContentBlock::Video {
                data: "QQ==".to_string(),
                mime_type: "video/mp4".to_string(),
            },
            ToolContentBlock::Video {
                data: "QQ==".to_string(),
                mime_type: "video/webm".to_string(),
            },
        ]
    );
}

#[test]
fn humanize_ms_pads_the_millisecond_remainder() {
    assert_eq!(humanize_ms(500), "500ms");
    assert_eq!(humanize_ms(2000), "2s");
    assert_eq!(humanize_ms(60_000), "60s");
    assert_eq!(humanize_ms(1500), "1.500s");
    // A sub-100ms remainder must not read as tenths: 60.005s, not 60.5s.
    assert_eq!(humanize_ms(60_005), "60.005s");
}

#[test]
fn sent_agent_message_json_matches_ts_wire_shape() {
    let sent = crate::kernel::shared::KernelSentAgentMessage {
        id: "agentmsg_1".to_string(),
        message: "Ping.\nThen report back.".to_string(),
        delivery_status: crate::kernel::shared::SentDeliveryStatus::Delivered,
        receiver_role: Some(crate::kernel::shared::ReceiverRole::Parent),
        target: crate::kernel::shared::SentAgentMessageTarget {
            active_session_id: "worker-active".to_string(),
            session_id: "worker-session".to_string(),
            session_name: Some("Worker".to_string()),
        },
    };
    assert_eq!(
        sent_agent_message_json(&sent),
        json!({
            "id": "agentmsg_1",
            "message": "Ping.\nThen report back.",
            "deliveryStatus": "delivered",
            "receiverRole": "parent",
            "target": {
                "activeSessionId": "worker-active",
                "sessionId": "worker-session",
                "sessionName": "Worker",
            },
        })
    );
    // The queued receipt without a role or session name omits both.
    let queued = crate::kernel::shared::KernelSentAgentMessage {
        id: "agentmsg_2".to_string(),
        message: "Ping.".to_string(),
        delivery_status: crate::kernel::shared::SentDeliveryStatus::Queued,
        receiver_role: None,
        target: crate::kernel::shared::SentAgentMessageTarget {
            active_session_id: "a1".to_string(),
            session_id: "s1".to_string(),
            session_name: None,
        },
    };
    assert_eq!(
        sent_agent_message_json(&queued),
        json!({
            "id": "agentmsg_2",
            "message": "Ping.",
            "deliveryStatus": "queued",
            "target": { "activeSessionId": "a1", "sessionId": "s1" },
        })
    );
}

#[test]
fn settled_cell_details_records_image_and_video_attachments() {
    let mut details = json!({ "status": "ok" });
    let result = ExecuteResult {
        attachments: vec![
            KernelAttachment {
                mime_type: "image/png".to_string(),
                data: "AAAA".to_string(),
                path: Some("/tmp/plot.png".to_string()),
            },
            KernelAttachment {
                mime_type: "video/mp4".to_string(),
                data: "BBBBBBBB".to_string(),
                path: None,
            },
        ],
        ..ExecuteResult::default()
    };
    settled_cell_details(&mut details, &result);
    assert_eq!(
        details["attachments"],
        json!([
            { "mimeType": "image/png", "path": "/tmp/plot.png", "bytes": 3 },
            { "mimeType": "video/mp4", "bytes": 6 },
        ])
    );
}

#[test]
fn cumulative_stream_handler_accumulates_and_tail_caps_utf8_snapshots() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let on_update: OnUpdate = Arc::new({
        let seen = Arc::clone(&seen);
        move |update: ToolUpdate| {
            let text = update
                .content
                .into_iter()
                .find_map(|block| match block {
                    ToolContentBlock::Text { text } => Some(text),
                    _ => None,
                })
                .unwrap_or_default();
            seen.lock().unwrap().push(text);
        }
    });

    let handler = cumulative_stream_handler(on_update, 8);
    handler("ab", "stdout");
    handler("cdé", "stdout");
    handler("12345", "stderr");

    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "ab".to_string(),
            "abcdé".to_string(),
            "cdé12345".to_string()
        ]
    );
}

#[tokio::test]
async fn stop_cell_empty_whitespace_or_null_is_ignored_while_non_empty_unknown_and_non_string_fail()
{
    use std::sync::{Arc, Mutex};

    struct RecordingKernel {
        events: Arc<Mutex<Vec<String>>>,
    }
    impl KernelExecutor for RecordingKernel {
        fn execute(&self, code: &str, _options: KernelExecuteOptions) -> ExecuteCellFuture {
            self.events.lock().unwrap().push(format!("execute:{code}"));
            Box::pin(async {
                Ok(ExecuteResult {
                    stdout: "ok".to_string(),
                    ..Default::default()
                })
            })
        }
    }
    struct IdleRecordingProvisioner {
        events: Arc<Mutex<Vec<String>>>,
    }
    impl IpythonKernelProvisioner for IdleRecordingProvisioner {
        fn ensure(
            &self,
            _on_progress: Option<BootstrapProgressHandler>,
            _signal: Option<crate::tools::tool_definition::AbortSignal>,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>> {
            let kernel: Box<dyn KernelExecutor> = Box::new(RecordingKernel {
                events: Arc::clone(&self.events),
            });
            Box::pin(async move { Ok(kernel) })
        }
        fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async {})
        }
        fn stop_cell(&self, cell_id: &str) -> Pin<Box<dyn Future<Output = CellStop> + Send>> {
            self.events.lock().unwrap().push(format!("stop:{cell_id}"));
            Box::pin(async { CellStop::NotRunning })
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let options = IpythonToolOptions {
        provisioner: Arc::new(IdleRecordingProvisioner {
            events: Arc::clone(&events),
        }),
        on_late_sent_agent_message: None,
        spin_detector: None,
    };
    let definition = create_ipython_tool_definition("", options);

    for (label, value) in [
        ("empty", json!("")),
        ("whitespace", json!("   \t ")),
        ("null", serde_json::Value::Null),
    ] {
        let result = (definition.execute)(
            label,
            json!({ "code": format!("print('{label}')"), "stop_cell": value }),
            None,
            None,
        )
        .await
        .unwrap_or_else(|err| panic!("{label} stop_cell should be ignored: {err}"));
        assert_eq!(
            result.details.as_ref().expect("details")["status"],
            json!("ok"),
            "{label}"
        );
    }
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "execute:print('empty')".to_string(),
            "execute:print('whitespace')".to_string(),
            "execute:print('null')".to_string(),
        ]
    );

    let err = (definition.execute)(
        "bad-id",
        json!({ "code": "1 + 1", "stop_cell": "bad-id" }),
        None,
        None,
    )
    .await
    .expect_err("unknown non-empty stop_cell must still fail");
    assert_eq!(
        err.to_string(),
        "No running backgrounded cell 'bad-id', so this cell did not run."
    );

    let non_str = (definition.execute)(
        "non-str",
        json!({ "code": "1 + 1", "stop_cell": 42 }),
        None,
        None,
    )
    .await
    .expect_err("non-string stop_cell must fail");
    assert_eq!(
        non_str.to_string(),
        "python_repl stop_cell must be a string"
    );
}

#[tokio::test]
async fn ipython_busy_wait_streak_warns_at_four_and_ends_the_turn_at_six() {
    use crate::tools::busy_wait::{
        BusyWaitSpinDetector, SpinAction, SPIN_END_TURN_MESSAGE, SPIN_WARNING_MESSAGE,
    };
    use std::sync::{Arc, Mutex};

    struct EchoKernel;
    impl KernelExecutor for EchoKernel {
        fn execute(&self, code: &str, _options: KernelExecuteOptions) -> ExecuteCellFuture {
            let code = code.to_string();
            Box::pin(async move {
                Ok(ExecuteResult {
                    stdout: code,
                    ..Default::default()
                })
            })
        }
    }
    struct BusyProvisioner;
    impl IpythonKernelProvisioner for BusyProvisioner {
        fn ensure(
            &self,
            _on_progress: Option<BootstrapProgressHandler>,
            _signal: Option<crate::tools::tool_definition::AbortSignal>,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>> {
            let kernel: Box<dyn KernelExecutor> = Box::new(EchoKernel);
            Box::pin(async move { Ok(kernel) })
        }
        fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async {})
        }
        fn stop_cell(&self, _cell_id: &str) -> Pin<Box<dyn Future<Output = CellStop> + Send>> {
            Box::pin(async { CellStop::NotRunning })
        }
        fn has_background_work(&self) -> bool {
            true
        }
    }

    let detector = Arc::new(Mutex::new(BusyWaitSpinDetector::new()));
    let provisioner: Arc<BusyProvisioner> = Arc::new(BusyProvisioner);
    let options = IpythonToolOptions {
        provisioner: Arc::clone(&provisioner) as Arc<dyn IpythonKernelProvisioner>,
        on_late_sent_agent_message: None,
        spin_detector: Some(Arc::clone(&detector)),
    };
    let definition = create_ipython_tool_definition("", options);

    let run_cell = |code: &'static str| {
        let definition = definition.clone();
        async move {
            (definition.execute)("call", json!({ "code": code }), None, None)
                .await
                .expect("the tool call settles")
        }
    };

    for expects_warning in [false, false, false, true, false] {
        let result = run_cell("print('idle-a')").await;
        let text = result
            .content
            .first()
            .and_then(ToolContentBlock::as_text)
            .expect("the result carries text");
        assert_eq!(result.terminate, None);
        if expects_warning {
            assert!(text.contains(SPIN_WARNING_MESSAGE), "text: {text:?}");
        } else {
            assert!(!text.contains(SPIN_WARNING_MESSAGE), "text: {text:?}");
        }
    }

    let result = run_cell("print('idle-b')").await;
    let text = result
        .content
        .first()
        .and_then(ToolContentBlock::as_text)
        .expect("the result carries text");
    assert!(text.contains(SPIN_END_TURN_MESSAGE), "text: {text:?}");
    assert_eq!(result.terminate, Some(true));
    assert!(provisioner.has_background_work());
    assert_eq!(detector.lock().unwrap().streak(), 0);
    assert_eq!(
        detector
            .lock()
            .unwrap()
            .observe("msgs = await rlm.inbox.read()", true),
        SpinAction::None
    );
}

#[test]
fn image_blocks_from_attachments_labels_each_image_with_its_source_path() {
    let mixed = vec![
        KernelAttachment {
            mime_type: "image/webp".to_string(),
            data: "CCC=".to_string(),
            path: None,
        },
        KernelAttachment {
            mime_type: "image/png".to_string(),
            data: "AAA=".to_string(),
            path: Some("/tmp/before.png".to_string()),
        },
        KernelAttachment {
            mime_type: "image/jpeg".to_string(),
            data: "BBB=".to_string(),
            path: Some("/tmp/after.jpg".to_string()),
        },
    ];
    let blocks = image_blocks_from_attachments(&mixed);
    assert_eq!(blocks.len(), 6);
    assert_eq!(blocks[0], ToolContentBlock::text("[Image 1]"));
    assert!(matches!(blocks[1], ToolContentBlock::Image { ref data, .. } if data == "CCC="));
    assert_eq!(
        blocks[2],
        ToolContentBlock::text("[Image 2: /tmp/before.png]")
    );
    assert!(matches!(blocks[3], ToolContentBlock::Image { ref data, .. } if data == "AAA="));
    assert_eq!(
        blocks[4],
        ToolContentBlock::text("[Image 3: /tmp/after.jpg]")
    );
    assert!(matches!(blocks[5], ToolContentBlock::Image { ref data, .. } if data == "BBB="));

    let anon_only = vec![KernelAttachment {
        mime_type: "image/png".to_string(),
        data: "DDD=".to_string(),
        path: None,
    }];
    let anon_blocks = image_blocks_from_attachments(&anon_only);
    assert_eq!(anon_blocks.len(), 1);
    assert!(matches!(anon_blocks[0], ToolContentBlock::Image { ref data, .. } if data == "DDD="));
}
