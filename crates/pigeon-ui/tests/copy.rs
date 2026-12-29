//! Words the owner chose, on the screens where they belong.

use std::path::Path;
use std::sync::Arc;

use gpui::{TestAppContext, VisualTestContext, WindowHandle};
use pigeon_ui::webview::supports_embedded_webview;
use pigeon_ui::{
    InMemoryDemoBackend, LaunchOptions, MailUiBackend, OnboardingWindow, SettingsTab,
    SettingsWindow, open_launch_window, show_settings,
};

fn window<T: 'static>(cx: &mut TestAppContext) -> WindowHandle<T> {
    cx.run_until_parked();
    cx.update(|cx| {
        let mut windows = cx.windows().into_iter();
        windows.find_map(|window| window.downcast::<T>())
    })
    .expect("the window is open")
}

#[gpui::test]
fn onboarding_starts_with_the_words_of_the_owner(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    let options = LaunchOptions {
        force_onboarding: true,
        ..LaunchOptions::default()
    };
    cx.update(|cx| {
        open_launch_window(Arc::new(InMemoryDemoBackend::seeded()), options, cx).detach()
    });
    let onboarding = window::<OnboardingWindow>(cx);
    let mut cx = VisualTestContext::from_window(onboarding.into(), cx);
    let help = "Pigeon automatically tries to find the servers for your email.";
    let subtitle = cx
        .debug_bounds("Enter your email address to start.")
        .expect("the subtitle");
    assert!(cx.debug_bounds(help).is_none(), "one sentence at a time");

    cx.simulate_input("ceo@acme.example");
    let help = cx
        .debug_bounds(help)
        .expect("the help below the email field, while an unknown domain is typed");
    assert!(subtitle.bottom() < help.top());
}

/// A title that says it all needs no sentence below it.
#[gpui::test]
fn settings_describe_only_what_their_title_leaves_open(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    let backend: Arc<dyn MailUiBackend> = Arc::new(InMemoryDemoBackend::seeded());
    cx.update(|cx| show_settings(backend, SettingsTab::Mail, cx));
    let settings = window::<SettingsWindow>(cx);
    let mut cx = VisualTestContext::from_window(settings.into(), cx);
    let mut describes = |tab: SettingsTab, control: &'static str, row: &str| {
        settings
            .update(&mut cx, |settings, window, cx| {
                settings.select_tab(tab, window, cx)
            })
            .expect("Settings is open");
        cx.run_until_parked();
        assert!(cx.debug_bounds(control).is_some(), "{control}");
        let description: &'static str = Box::leak(format!("{row}-description").into_boxed_str());
        cx.debug_bounds(description).is_some()
    };

    use SettingsTab::{Calendar, General, Mail, Notifications, Privacy};
    for (tab, control, row) in [
        (General, "density-Compact", "List density"),
        (
            Notifications,
            "setting-mail-notifications",
            "Mail notifications",
        ),
        (Mail, "undo-send-5s", "Undo send"),
        (
            Mail,
            "recent-bodies-50",
            "Messages kept offline per account",
        ),
        (Calendar, "work-starts", "Work hours"),
        (Privacy, "setting-block-images", "Block remote images"),
        (
            Privacy,
            "setting-strip-tracking",
            "Remove tracking from links",
        ),
    ] {
        assert!(!describes(tab, control, row), "{row}");
    }
    assert!(describes(Calendar, "reminder-None", "Default reminder"));
    let has_choice = supports_embedded_webview();
    let is_explained = describes(Mail, "setting-simplified-text", "Simplified view");
    assert_eq!(is_explained, !has_choice, "a switch that is stuck says why");
}

#[test]
fn the_about_panel_names_the_owner_and_no_license() {
    let plist = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bundle/Info.plist");
    let plist = std::fs::read_to_string(plist).expect("read Info.plist");
    let (_, copyright) = plist
        .split_once("<key>NSHumanReadableCopyright</key>")
        .expect("a copyright line");
    let copyright = copyright.trim_start().lines().next().unwrap_or("");
    assert_eq!(copyright, "<string>Copyright © 2026 Mingeon Kim</string>");
}
