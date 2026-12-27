//! Words the owner chose, on the screens where they belong.

use std::path::Path;
use std::sync::Arc;

use gpui::{TestAppContext, VisualTestContext, WindowHandle};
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
    let subtitle = cx
        .debug_bounds("Enter your email address to start.")
        .expect("the subtitle");
    let help = cx
        .debug_bounds("Pigeon automatically tries to find the servers for your email.")
        .expect("the help below the email field");
    assert!(subtitle.bottom() < help.top());

    cx.simulate_input("ceo@acme.example");
    assert!(
        cx.debug_bounds("Pigeon automatically tries to find the servers for your email.")
            .is_some(),
        "it stays while an unknown domain is typed"
    );
}

#[gpui::test]
fn the_thread_list_setting_has_no_description(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    let backend: Arc<dyn MailUiBackend> = Arc::new(InMemoryDemoBackend::seeded());
    cx.update(|cx| show_settings(backend, SettingsTab::General, cx));
    let settings = window::<SettingsWindow>(cx);
    let mut cx = VisualTestContext::from_window(settings.into(), cx);
    assert!(cx.debug_bounds("density-Compact").is_some());
    assert!(cx.debug_bounds("Thread list-description").is_none());
    assert!(cx.debug_bounds("Mail Notifications-description").is_some());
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
