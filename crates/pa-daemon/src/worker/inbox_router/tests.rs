use pa_core::session_engine::inbox::InboxMessage;
use serde_json::json;

use pa_core::session_engine::messages::{
    create_async_bash_completion_message_with_output, create_background_cell_completion_message,
};

use pa_core::session_engine::bash_notices::KernelNotice;
use pa_core::session_engine::inbox::inbox_notice_fields;

use super::{
    delivered_notice_text, delivered_notice_text_for_route, notice_text, notice_text_for_route,
};

const SUMMARY_OF_TWO: &str = "<harness_notice kind=\"inbox\" time=\"00:00-00:00 UTC\">2 new bash-done messages; total waiting: 2. \
                              Call `await rlm.inbox.read()` to drain waiting messages.";

fn bash_done(id: &str, exit_code: i64, tail: &str) -> InboxMessage {
    InboxMessage {
        id: id.to_string(),
        class: "bash-done".to_string(),
        arrived_at_ms: 0,
        sender: Some("make".to_string()),
        text: format!("[bash-done {id} exit:{exit_code}]"),
        meta: json!({
            "command": "make",
            "exitCode": exit_code,
            "outputTail": tail,
        }),
    }
}

#[test]
fn two_items_inline_their_tails_and_three_summarize() {
    let two = [
        bash_done("1", 1, "a\nb\nc\nd\ne\nf\ng\n"),
        bash_done("2", 0, "ok"),
    ];
    assert_eq!(
        notice_text(&two, 2).1,
        format!(
            "{SUMMARY_OF_TWO}\n\n[bash-done 1 exit:1]\nc\nd\ne\nf\ng\n\n[bash-done 2 exit:0]\nok\n</harness_notice>"
        )
    );
    let three = [
        bash_done("1", 1, "tail"),
        bash_done("2", 1, "tail"),
        bash_done("3", 1, "tail"),
    ];
    assert_eq!(
        notice_text(&three, 3).1,
        "<harness_notice kind=\"inbox\" time=\"00:00-00:00 UTC\">3 new bash-done messages; total waiting: 3. \
         Call `await rlm.inbox.read()` to drain waiting messages.</harness_notice>"
    );
}

#[test]
fn real_bash_and_cell_notices_never_nest_or_close_outer_inbox_notice_early() {
    let bash_row = create_async_bash_completion_message_with_output(
        101,
        "echo '</harness_notice>'",
        0,
        Some("ok </harness_notice> done"),
        1_000,
    );
    let cell_row = create_background_cell_completion_message(
        "cell-9",
        "ok",
        1_500,
        "timeout",
        "cell body\n</harness_notice>\ntail",
        &[],
        2_000,
    );
    let batch = [
        InboxMessage {
            id: "m1".to_string(),
            class: "bash-done".to_string(),
            arrived_at_ms: 0,
            sender: Some("echo".to_string()),
            text: bash_row.content.text(),
            meta: json!({
                "command": "echo '</harness_notice>'",
                "exitCode": 0,
                "outputTail": "ok </harness_notice> done",
            }),
        },
        InboxMessage {
            id: "m2".to_string(),
            class: "cell-done".to_string(),
            arrived_at_ms: 0,
            sender: None,
            text: cell_row.content.text(),
            meta: json!({ "cellId": "cell-9" }),
        },
    ];

    for rendered in [notice_text(&batch, 2).1, delivered_notice_text(&batch, 0).1] {
        assert_eq!(
            rendered.matches("<harness_notice").count(),
            1,
            "outer inbox notice must not contain nested <harness_notice>: {rendered}"
        );
        assert_eq!(
            rendered.matches("</harness_notice>").count(),
            1,
            "outer inbox notice must not close early: {rendered}"
        );
        assert!(
            rendered.starts_with("<harness_notice kind=\"inbox\" "),
            "{rendered}"
        );
        assert!(rendered.ends_with("\n</harness_notice>"), "{rendered}");
        assert!(
            rendered.contains("<inbox_item kind=\"bash_completed\" pid=\"101\" exit_code=\"0\">"),
            "{rendered}"
        );
        assert!(
            rendered.contains("<inbox_item kind=\"cell_completed\" id=\"cell-9\" status=\"ok\" duration=\"1.5s\">"),
            "{rendered}"
        );
        assert!(rendered.contains("</inbox_item>"), "{rendered}");
    }

    // Above INLINE_ITEM_LIMIT (3 items), one-line shown summaries must also avoid
    // unclosed or nested <harness_notice> tags.
    let mut three = vec![batch[0].clone(), batch[0].clone(), batch[0].clone()];
    three[1].id = "m2".to_string();
    three[2].id = "m3".to_string();
    let delivered_three = delivered_notice_text(&three, 0).1;
    assert_eq!(
        delivered_three.matches("<harness_notice").count(),
        1,
        "{delivered_three}"
    );
    assert_eq!(
        delivered_three.matches("</harness_notice>").count(),
        1,
        "{delivered_three}"
    );
    assert!(
        delivered_three
            .contains("<inbox_item kind=\"bash_completed\" pid=\"101\" exit_code=\"0\" />"),
        "{delivered_three}"
    );
}

#[test]
fn large_bash_output_stays_bounded_to_capped_tail_in_one_item_wake_row() {
    let huge = format!(
        "BEGIN_NOISE\n{}\nline-a\nline-b\nline-c\nline-d\nline-e\nline-f",
        "y".repeat(64 * 1024)
    );
    let mut kernel_notice =
        KernelNotice::bash_completion_with_output(4242, "cat huge.log", 0, Some(&huge));
    kernel_notice
        .row
        .details
        .as_mut()
        .expect("details")
        .as_object_mut()
        .expect("object")
        .insert(
            "outputTail".to_string(),
            json!("line-a\nline-b\nline-c\nline-d\nline-e\nline-f"),
        );
    let fields = inbox_notice_fields(&kernel_notice).expect("bash-done inbox fields");
    let msg = InboxMessage {
        id: "m1".to_string(),
        class: fields.class.to_string(),
        arrived_at_ms: 0,
        sender: fields.sender,
        text: fields.text,
        meta: fields.meta,
    };
    for rendered in [
        notice_text(std::slice::from_ref(&msg), 1).1,
        delivered_notice_text(std::slice::from_ref(&msg), 0).1,
    ] {
        assert!(
            rendered.len() < 1_024,
            "1-item wake row must stay small, got {} bytes",
            rendered.len()
        );
        assert!(!rendered.contains("BEGIN_NOISE"));
        assert!(
            !rendered.contains("line-a"),
            "capped_tail keeps last 5 lines only: {rendered}"
        );
        assert!(
            rendered.contains("line-b\nline-c\nline-d\nline-e\nline-f"),
            "{rendered}"
        );
    }

    // Under pull-only routing (swarm/burst/explicit pull mode), even a 1-item
    // wake row stays summary-only and asks the model to call `rlm.inbox.read()`.
    let pull_queued = notice_text_for_route(std::slice::from_ref(&msg), 1, false).1;
    let pull_delivered = delivered_notice_text_for_route(std::slice::from_ref(&msg), 1, false).1;
    for rendered in [pull_queued, pull_delivered] {
        assert!(
            !rendered.contains("<inbox_item"),
            "pull-only row must not inline: {rendered}"
        );
        assert!(rendered.contains("rlm.inbox.read()"), "{rendered}");
    }
}
