use super::*;
use crate::factory_view::{FactoryView, LibraryMachine, LibraryView};
use crate::mouse::{MouseEvent, WHEEL_DOWN, WHEEL_UP};
use crate::session::TranscriptItem;
use crate::theme::{ColorMode, Theme};
use serde_json::json;

struct RestoreTracking(bool);

impl Drop for RestoreTracking {
    fn drop(&mut self) {
        if crate::mouse_tracking::active() != self.0 {
            let mut stdout = std::io::stdout();
            if self.0 {
                crate::mouse_tracking::enable(&mut stdout).expect("restore mouse tracking");
            } else {
                crate::mouse_tracking::disable(&mut stdout).expect("restore mouse tracking");
            }
        }
    }
}

fn wheel(button: u8) -> MouseEvent {
    MouseEvent {
        button,
        x: 10,
        y: 10,
        press: true,
        motion: false,
        shift: false,
        alt: false,
        ctrl: false,
    }
}

fn library_page() -> LibraryView {
    let mut page = LibraryView::new(Vec::new(), Vec::new(), 12);
    page.apply_machines(
        (0..12)
            .map(|index| LibraryMachine {
                name: format!("machine-{index}"),
                description: String::new(),
                source: "user".to_string(),
                kind: "directory".to_string(),
            })
            .collect(),
        Vec::new(),
    );
    page
}

fn node_view() -> crate::factory_view::node::NodeView {
    let reply = json!({
        "state": {"instances": [{"entry": 0, "index": 0, "status": "running"}]},
        "entry": {"index": 0, "status": "running"},
        "instance": {
            "index": 0,
            "status": "running",
            "prompt": format!("{}NODE_TAIL", "node document row\n".repeat(80)),
        },
    });
    crate::factory_view::node::NodeView::parse_reply("run", "worker", &reply).unwrap()
}

#[tokio::test]
async fn wheel_routes_to_the_visible_library_and_factory_without_scrolling_chat() {
    let directory = tempfile::tempdir().expect("temporary socket directory");
    let socket = directory.path().join("wheel.sock");
    let (mut session, server) = super::super::lifecycle::mock_session_with_handler(
        &socket,
        tokio::sync::mpsc::unbounded_channel().0,
        &[],
        |_, _| None,
    )
    .await;
    let theme = Theme::builtin("prime", ColorMode::TrueColor);
    let mut view = AgentView::new(theme);
    for index in 0..50 {
        view.push(TranscriptItem::UserMessage {
            text: format!("transcript user {index}"),
        });
        view.push(TranscriptItem::Assistant {
            blocks: vec![crate::chat::MessageBlock::Text(format!(
                "transcript answer {index}"
            ))],
            has_tool_calls: false,
        });
    }
    let _ = view.render_frame(80, 24);
    view.scroll_to_top();

    let lock = match crate::mouse_tracking::STATE_TEST_LOCK.lock() {
        Ok(lock) => lock,
        Err(poisoned) => poisoned.into_inner(),
    };
    let restore = RestoreTracking(crate::mouse_tracking::active());
    let mut stdout = std::io::stdout();
    crate::mouse_tracking::enable(&mut stdout).expect("enable mouse tracking");

    let page = library_page();
    view.overlay = Some(Overlay::Library(page));
    let _ = view.render_frame(80, 24);
    let chat_before = view.scroll_info();
    session.handle_mouse(wheel(WHEEL_DOWN), &mut view);
    let Some(Overlay::Library(page)) = view.overlay.as_ref() else {
        panic!("the library page remains open");
    };
    assert_eq!(
        page.selected_machine().map(|machine| machine.name.as_str()),
        Some("machine-3")
    );
    assert_eq!(
        view.scroll_info(),
        chat_before,
        "the overlay owns the wheel"
    );
    session.handle_mouse(wheel(WHEEL_UP), &mut view);
    let Some(Overlay::Library(page)) = view.overlay.as_ref() else {
        panic!("the library page remains open");
    };
    assert_eq!(
        page.selected_machine().map(|machine| machine.name.as_str()),
        Some("machine-0")
    );
    assert_eq!(
        view.scroll_info(),
        chat_before,
        "wheel-up stays off the transcript"
    );

    let Some(Overlay::Library(hidden_page)) = view.overlay.take() else {
        panic!("the library page remains open");
    };
    let mut run = FactoryView::new(Vec::new(), 12);
    run.node = Some(node_view());
    view.overlay = Some(Overlay::Factory {
        run,
        page: Some(Box::new(hidden_page)),
    });
    let _ = view.render_frame(80, 24);
    let chat_before = view.scroll_info();
    session.handle_mouse(wheel(WHEEL_DOWN), &mut view);
    let run = view.run_page().expect("the factory page owns the overlay");
    let node = run.node.as_ref().expect("the node document remains open");
    assert!(node.scroll > 0, "the Factory overlay receives wheel-down");
    let offset = node.scroll;
    assert_eq!(
        view.scroll_info(),
        chat_before,
        "Factory wheel does not reach chat"
    );
    let hidden = view
        .machines_page()
        .expect("the hidden library page remains mounted");
    assert_eq!(
        hidden
            .selected_machine()
            .map(|machine| machine.name.as_str()),
        Some("machine-0")
    );

    session.handle_mouse(wheel(WHEEL_UP), &mut view);
    let node = view.run_page().and_then(|run| run.node.as_ref()).unwrap();
    assert!(
        node.scroll < offset,
        "wheel-up reverses the Factory document"
    );
    assert_eq!(
        view.scroll_info(),
        chat_before,
        "Factory wheel-up does not reach chat"
    );

    drop(session);
    drop(restore);
    drop(lock);
    server
        .await
        .expect("mock daemon exits after the session closes");
}
