//! The sidebar of Settings, by mouse and by keyboard.

mod support;

use std::sync::Arc;

use gpui::{Entity, TestAppContext, VisualTestContext, px, size};
use pigeon_core::model::{SenderPreference, SignatureTemplate};
use pigeon_ui::{
    InMemoryDemoBackend, MailUiBackend, PigeonEnv, SettingsTab, SettingsWindow, WorkspaceMode,
};
use pigeon_updater::UpdateChannel;
use support::{click, open_demo, open_settings, prefer, shows, windows_of};

/// The first nine keep the numbers that they had before there was AI or Advanced.
const EVERY_TAB: [(&str, SettingsTab); 11] = [
    ("General", SettingsTab::General),
    ("Accounts", SettingsTab::Accounts),
    ("Mail", SettingsTab::Mail),
    ("Calendar", SettingsTab::Calendar),
    ("Notifications", SettingsTab::Notifications),
    ("Signatures", SettingsTab::Signatures),
    ("Privacy", SettingsTab::Privacy),
    ("Shortcuts", SettingsTab::Shortcuts),
    ("Developer", SettingsTab::Developer),
    ("AI", SettingsTab::Ai),
    ("Advanced", SettingsTab::Advanced),
];

fn open(cx: &mut TestAppContext) -> (Entity<SettingsWindow>, VisualTestContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (_, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    prefer(cx, |it| it.update_channel = Some(UpdateChannel::Alpha));
    cx.set_global(PigeonEnv::from_pairs([("HOME", "/nobody")]));
    open_settings(Arc::new(backend), SettingsTab::General, cx)
}

fn tab(settings: &Entity<SettingsWindow>, cx: &mut VisualTestContext) -> SettingsTab {
    settings.read_with(cx, |settings, _| settings.tab())
}

#[gpui::test]
fn every_tab_opens_by_click_by_arrow_and_by_number(cx: &mut TestAppContext) {
    let (settings, mut cx) = open(cx);
    for (label, expected) in EVERY_TAB.into_iter().rev() {
        click(&mut cx, &format!("tab-{label}"));
        assert_eq!(tab(&settings, &mut cx), expected);
    }
    for (label, expected) in EVERY_TAB {
        assert_eq!(tab(&settings, &mut cx), expected, "{label}");
        cx.simulate_keystrokes("down");
    }
    assert_eq!(
        tab(&settings, &mut cx),
        SettingsTab::General,
        "it goes round"
    );
    cx.simulate_keystrokes("up up up");
    assert_eq!(tab(&settings, &mut cx), SettingsTab::Developer);
    for ((_, expected), number) in EVERY_TAB.into_iter().zip(1..=9) {
        cx.simulate_keystrokes(&format!("secondary-{number}"));
        assert_eq!(tab(&settings, &mut cx), expected);
    }
}

/// Arrow keys belong to a text field while someone types in it.
#[gpui::test]
fn arrows_in_a_text_field_stay_there(cx: &mut TestAppContext) {
    let (settings, mut cx) = open(cx);
    click(&mut cx, "tab-Privacy");
    let field = settings.read_with(&cx, |it, _| it.trusted_sender_field().clone());
    cx.update(|window, cx| gpui::Focusable::focus_handle(&field, cx).focus(window, cx));
    cx.simulate_keystrokes("down");
    assert_eq!(tab(&settings, &mut cx), SettingsTab::Privacy);
}

/// Escape closes Settings, but not while it asks whether to remove something.
#[gpui::test]
fn escape_takes_back_a_question_first(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (_, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    prefer(cx, |it| it.update_channel = Some(UpdateChannel::Alpha));
    let trusted = SenderPreference {
        allow_remote_images: true,
        ..backend.sender_preference("news@example.com")
    };
    backend.set_sender_preference(trusted).expect("trust");
    let signature = SignatureTemplate::new("Work", "Best, Min", false);
    backend.upsert_signature_template(signature).expect("save");

    for (tab, ask, asked) in [
        ("Accounts", "account-menu-0", "account-confirm-0"),
        ("Signatures", "signature-delete", "signature-delete-confirm"),
        (
            "Privacy",
            "trusted-senders-clear",
            "trusted-senders-confirm",
        ),
        ("Developer", "developer-clear-cache", "clear-cache-question"),
    ] {
        let backend = Arc::new(backend.clone());
        let (_, mut window) = open_settings(backend, SettingsTab::General, cx);
        click(&mut window, &format!("tab-{tab}"));
        click(&mut window, ask);
        if tab == "Accounts" {
            window.simulate_keystrokes("up enter");
        }
        assert!(shows(&mut window, asked), "{tab}");
        window.simulate_keystrokes("escape");
        assert!(!shows(&mut window, asked), "{tab}");
        window.simulate_keystrokes("escape");
        assert!(windows_of::<SettingsWindow>(cx).is_empty(), "{tab}");
    }
}

#[gpui::test]
fn the_content_sits_beside_the_sidebar_and_fits(cx: &mut TestAppContext) {
    let (_, mut cx) = open(cx);
    let window_size = size(px(920.0), px(680.0));
    cx.simulate_resize(window_size);
    for (label, _) in EVERY_TAB {
        click(&mut cx, &format!("tab-{label}"));
        let sidebar = cx.debug_bounds("settings-sidebar").expect("the sidebar");
        let body = cx.debug_bounds("settings-body").expect("the content");
        assert_eq!(sidebar.left(), px(0.0));
        assert_eq!(body.left(), sidebar.right(), "{label}");
        assert_eq!(body.right(), window_size.width, "{label}");
        let last_tab = cx.debug_bounds("tab-Advanced").expect("the last tab");
        assert!(last_tab.bottom() < sidebar.bottom());
        assert_eq!(shows(&mut cx, "developer-tab"), label == "Developer");
    }
}
