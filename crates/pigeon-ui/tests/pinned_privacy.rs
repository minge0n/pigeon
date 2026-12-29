//! Choices about images, links and rendering that are made once in Settings.

mod support;

use std::sync::Arc;

use gpui::{Entity, TestAppContext, VisualTestContext};
use pigeon_core::model::MessageId;
use pigeon_ui::{InMemoryDemoBackend, MailUiBackend, PigeonWorkspace, SettingsTab, WorkspaceMode};
use support::{
    Letter, Mailbox, click, open_demo, open_settings, open_workspace, prefer,
    prefer_simplified_text, shows,
};

/// Opens the first conversation whose newest message has remote images.
fn open_mail_with_images(
    workspace: &Entity<PigeonWorkspace>,
    cx: &mut VisualTestContext,
) -> (MessageId, String) {
    for _ in 0..40 {
        let found = workspace.read_with(cx, |workspace, _| {
            let detail = workspace.selected_detail()?;
            let message = detail
                .messages
                .iter()
                .find(|message| !message.ast.remote_image_urls.is_empty())?;
            let sender = message.message.from.first()?.email.clone();
            Some((message.message.id, sender))
        });
        if let Some(found) = found {
            return found;
        }
        cx.simulate_keystrokes("j");
    }
    panic!("the demo mailbox has mail with remote images");
}

#[gpui::test]
fn images_always_load_once_the_user_says_so_for_all_mail(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let (message, _) = open_mail_with_images(&workspace, cx);
    let allows = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |it, _| it.reader().allows_remote_images(message))
    };
    assert!(!allows(cx));
    assert!(shows(cx, "remote-images-banner"));

    let (_, mut settings) = open_settings(Arc::new(backend), SettingsTab::Privacy, cx);
    click(&mut settings, "setting-block-images");
    assert!(allows(cx), "the open message follows at once");
    assert!(!shows(cx, "remote-images-banner"));
    click(&mut settings, "setting-block-images");
    assert!(!allows(cx));
}

#[gpui::test]
fn trusted_senders_are_added_and_removed_in_settings(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let (message, sender) = open_mail_with_images(&workspace, cx);
    let allows = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |it, _| it.reader().allows_remote_images(message))
    };
    let (view, mut settings) = open_settings(Arc::new(backend.clone()), SettingsTab::Privacy, cx);
    let trusted = |cx: &mut VisualTestContext| {
        view.read_with(cx, |settings, _| {
            settings.trusted_sender_addresses().to_vec()
        })
    };
    let add = |address: &str, settings: &mut VisualTestContext| {
        let field = view.read_with(settings, |view, _| view.trusted_sender_field().clone());
        settings.update(|window, cx| {
            gpui::Focusable::focus_handle(&field, cx).focus(window, cx);
        });
        settings.simulate_keystrokes("secondary-a");
        settings.simulate_input(address);
    };

    add("not an address", &mut settings);
    click(&mut settings, "trusted-sender-add");
    assert!(shows(&mut settings, "trusted-sender-problem"));
    assert!(trusted(cx).is_empty());

    add(&sender.to_uppercase(), &mut settings);
    settings.simulate_keystrokes("enter");
    assert_eq!(trusted(cx), [sender.to_lowercase()]);
    assert!(allows(cx), "the open message loads its images");

    add("news@example.com", &mut settings);
    click(&mut settings, "trusted-sender-add");
    assert_eq!(trusted(cx).len(), 2);
    let index = trusted(cx)
        .iter()
        .position(|it| *it == sender.to_lowercase());
    let index = index.expect("still trusted");
    click(&mut settings, &format!("trusted-sender-remove-{index}"));
    assert_eq!(trusted(cx), ["news@example.com"]);
    assert!(!allows(cx));

    click(&mut settings, "trusted-senders-clear");
    assert_eq!(trusted(cx).len(), 1, "it asks first");
    click(&mut settings, "trusted-senders-confirm");
    assert!(trusted(cx).is_empty());
    assert!(
        !backend
            .sender_preference("news@example.com")
            .allow_remote_images
    );
}

/// Only macOS has a web view, and with it a second way to show mail.
#[cfg(target_os = "macos")]
#[gpui::test]
fn mail_opens_the_way_that_settings_say(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let is_original =
        |cx: &mut VisualTestContext| workspace.read_with(cx, |it, _| it.reader().html_view);
    assert!(is_original(cx), "nobody has to ask for the original design");

    let (_, mut settings) = open_settings(Arc::new(backend), SettingsTab::Mail, cx);
    click(&mut settings, "setting-simplified-text");
    assert!(!is_original(cx), "the open conversation follows at once");
    cx.simulate_keystrokes("secondary-shift-o");
    assert!(is_original(cx), "one conversation can still differ");
    cx.simulate_keystrokes("j");
    assert!(!is_original(cx));
    click(&mut settings, "setting-simplified-text");
    assert!(is_original(cx));

    cx.simulate_keystrokes("secondary-o");
    let (viewer, _) = support::only_window::<pigeon_ui::ThreadViewerWindow>(cx);
    let in_viewer = viewer.read_with(cx, |it, cx| it.reader().read(cx).reader().html_view);
    assert!(in_viewer);
}

#[gpui::test]
fn a_clicked_link_loses_its_tracking_unless_the_user_keeps_it(cx: &mut TestAppContext) {
    const LINK: &str = "https://shop.example/a?id=7&utm_source=mail";
    let mailbox = Mailbox::open();
    mailbox.deliver(Letter {
        html: &format!(
            "<p>Going?</p><table><tr><td><a style=\"background:#1a73e8;color:#fff;\
             padding:8px 16px\" href=\"{LINK}\">Yes</a></td><td><a style=\"background:#1a73e8;\
             color:#fff;padding:8px 16px\" href=\"https://shop.example/no\">No</a></td></tr></table>"
        ),
        ..Letter::default()
    });
    let backend = mailbox.backend(cx);
    prefer_simplified_text(cx);
    let (_, cx) = open_workspace(backend, cx);
    click(cx, "body-button-0");
    assert_eq!(
        cx.cx.opened_url().as_deref(),
        Some("https://shop.example/a?id=7")
    );
    prefer(cx, |it| it.strip_link_tracking = false);
    click(cx, "body-button-0");
    assert_eq!(cx.cx.opened_url().as_deref(), Some(LINK));
}
