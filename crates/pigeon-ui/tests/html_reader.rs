//! Mail in the design of its sender, with the controls of the reader around it.

mod support;

use std::collections::HashMap;
use std::sync::Arc;

use gpui::TestAppContext;
use pigeon_core::email_ast::OriginalHtml;
use pigeon_core::model::MessageId;
use pigeon_ui::webview::{InlineCidResource, SandboxedMessageDocument, WindowWebViewRegistry};
use pigeon_ui::{InMemoryDemoBackend, ThemeMode, WorkspaceMode};
use support::open_demo;

#[gpui::test]
fn a_page_loads_again_only_when_something_in_it_changed(cx: &mut TestAppContext) {
    let (_, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Calendar, cx);
    let slot = cx
        .update(WindowWebViewRegistry::get_or_create_for_window)
        .expect("a web view");
    let first = SandboxedMessageDocument {
        message_id: MessageId::new_v7(),
        page: Arc::new(OriginalHtml::read(
            "<style>p{color:red}</style><p>Room 4F</p>",
        )),
        cid_resources: Arc::default(),
        remote_images_allowed: false,
        strips_link_tracking: true,
        theme: ThemeMode::Dark,
        is_dark_aware: false,
        chosen_page: None,
    };
    let with_page = |html: &str| SandboxedMessageDocument {
        page: Arc::new(OriginalHtml::read(html)),
        ..first.clone()
    };
    let with_image = |name: &str| {
        let image = InlineCidResource {
            mime_type: "image/png".to_string(),
            bytes: Vec::new(),
        };
        SandboxedMessageDocument {
            cid_resources: Arc::new(HashMap::from([(name.to_string(), image)])),
            ..first.clone()
        }
    };
    let mut loads = |document: SandboxedMessageDocument| {
        slot.update(cx, |slot, cx| {
            slot.sync_document(document, cx);
            slot.load_count()
        })
    };
    assert_eq!(loads(first.clone()), 1);
    let same = with_page("<style>p{color:red}</style><p>Room 4F</p>");
    assert_eq!(loads(same), 1, "drawing the window again changes nothing");
    let moved = with_page("<style>p{color:red}</style><p>Room 5F</p>");
    assert_eq!(loads(moved), 2, "the text changed and is just as long");
    let restyled = with_page("<style>p{color:tan}</style><p>Room 5F</p>");
    assert_eq!(loads(restyled), 3, "only the style changed");
    assert_eq!(loads(with_image("logo@a")), 4);
    assert_eq!(
        loads(with_image("logo@b")),
        5,
        "another inline image arrived"
    );
    let black = SandboxedMessageDocument {
        theme: ThemeMode::TrueBlack,
        ..with_image("logo@b")
    };
    assert_eq!(loads(black), 6, "the theme changed");
}
