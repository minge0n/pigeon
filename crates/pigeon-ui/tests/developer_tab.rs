//! Settings → Developer: who sees it, what it reports, and what its commands do.

#[path = "support/windows.rs"]
mod windows;

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::TestAppContext;
use pigeon_core::model::{ProviderKind, PushTransportMode, SyncState};
use pigeon_ui::account_setup::SetupStep;
use pigeon_ui::{
    AccountTransportDiagnostic, ComposerWindow, DeveloperDiagnostics, EventEditorWindow,
    InMemoryDemoBackend, MailUiBackend, OnboardingWindow, PigeonWorkspace, Preferences,
    SettingsTab, SettingsWindow, ThreadViewerWindow, WorkspaceMode,
};
use pigeon_updater::UpdateChannel;
use windows::{click, front, only_window, open_demo, open_settings, prefer, shows, windows_of};

fn diagnostics(backend: &InMemoryDemoBackend, is_alpha_build: bool) -> DeveloperDiagnostics {
    let modes = [
        PushTransportMode::ImapIdleActive,
        PushTransportMode::ImapIdleConnecting,
        PushTransportMode::PollingFallback,
    ];
    let accounts = backend.accounts();
    let transports = modes.into_iter().zip(accounts.iter().cycle());
    DeveloperDiagnostics {
        is_alpha_build,
        app_version: "0.0.2".to_string(),
        data_dir: Some(std::env::temp_dir()),
        sqlite_bytes: 5 * 1024 * 1024,
        blobs_bytes: 0,
        total_messages: 12_480,
        hydrated_messages: 200,
        header_only_messages: 12_280,
        pending_outbox_mutations: 3,
        accounts: transports
            .map(|(push_mode, account)| AccountTransportDiagnostic {
                account_id: account.id,
                provider: ProviderKind::ImapSmtpCalDav,
                push_mode,
                sync_state: SyncState::Idle,
            })
            .collect(),
    }
}

fn backend(is_alpha_build: bool) -> InMemoryDemoBackend {
    let backend = InMemoryDemoBackend::seeded();
    let diagnostics = diagnostics(&backend, is_alpha_build);
    backend.with_diagnostics(diagnostics)
}

/// The jobs run on Tokio threads, so the test waits for real time to pass.
fn eventually(
    cx: &mut TestAppContext,
    what: &str,
    mut is_done: impl FnMut(&mut TestAppContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !is_done(cx) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
        cx.run_until_parked();
    }
}

#[gpui::test]
fn only_alpha_builds_and_the_alpha_channel_have_the_tab(cx: &mut TestAppContext) {
    let stable = backend(false);
    let (_, cx) = open_demo(stable.clone(), WorkspaceMode::Mail, cx);
    let (settings, mut window) = open_settings(Arc::new(stable), SettingsTab::General, cx);
    assert!(!shows(&mut window, "tab-Developer"));

    prefer(cx, |it| it.update_channel = Some(UpdateChannel::Alpha));
    click(&mut window, "tab-Developer");
    assert!(shows(&mut window, "developer-tab"));

    prefer(cx, |it| it.update_channel = Some(UpdateChannel::Stable));
    assert_eq!(
        settings.read_with(cx, |settings, _| settings.tab()),
        SettingsTab::General,
        "leaving Alpha leaves the tab"
    );
    assert!(!shows(&mut window, "tab-Developer"));
    window.update(|window, _| window.remove_window());

    let alpha = backend(true);
    let (_, mut window) = open_settings(Arc::new(alpha), SettingsTab::General, cx);
    assert!(
        shows(&mut window, "tab-Developer"),
        "on the Stable channel too"
    );
}

#[gpui::test]
fn an_unchosen_update_channel_follows_the_app_version(cx: &mut TestAppContext) {
    let (_, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Mail, cx);
    for (app_version, has_tab) in [("0.0.2-alpha.2", true), ("0.0.1", false)] {
        let backend = InMemoryDemoBackend::seeded();
        let diagnostics = DeveloperDiagnostics {
            app_version: app_version.to_string(),
            ..diagnostics(&backend, false)
        };
        let backend = backend.with_diagnostics(diagnostics);
        let (_, mut window) = open_settings(Arc::new(backend), SettingsTab::General, cx);
        assert_eq!(
            shows(&mut window, "tab-Developer"),
            has_tab,
            "{app_version}"
        );
        window.update(|window, _| window.remove_window());
    }
}

#[gpui::test]
fn it_reports_the_transport_of_each_account_and_rebuilds_the_reader(cx: &mut TestAppContext) {
    let backend = backend(true);
    let (_, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let (settings, mut window) = open_settings(Arc::new(backend), SettingsTab::Developer, cx);
    for reported in [
        "push-idle",
        "push-connecting",
        "push-polling",
        "developer-database-size",
        "developer-hydrated",
        "developer-outbox",
    ] {
        assert!(shows(&mut window, reported), "{reported}");
    }

    click(&mut window, "developer-rebuild");
    let outcome = settings.read_with(cx, |settings, _| settings.developer_outcome());
    let outcome = outcome.expect("the rebuild ends");
    assert!(
        outcome.starts_with("Rebuilt ") && outcome.ends_with(" messages"),
        "{outcome}"
    );
}

#[gpui::test]
fn clearing_the_cache_asks_first_and_keeps_accounts_and_settings(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let backend = backend(true);
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    prefer(cx, |it| it.undo_send_delay_secs = 30);
    let accounts = backend.accounts().len();
    let shared: Arc<dyn MailUiBackend> = Arc::new(backend.clone());
    let (_, mut window) = open_settings(shared, SettingsTab::Developer, cx);
    let is_empty = |cx: &mut TestAppContext| {
        workspace.read_with(cx, |workspace, _| workspace.threads().is_empty())
    };
    click(&mut window, "developer-clear-cache");
    assert!(shows(&mut window, "clear-cache-question"));
    window.simulate_keystrokes("escape");
    assert!(!shows(&mut window, "clear-cache-question"));
    assert!(!is_empty(cx), "Escape clears nothing");

    click(&mut window, "developer-clear-cache");
    click(&mut window, "confirm-ok");
    eventually(cx, "an empty mailbox", is_empty);
    assert_eq!(backend.accounts().len(), accounts);
    assert_eq!(windows::preferences(cx).undo_send_delay_secs, 30);
}

#[gpui::test]
fn a_refused_clear_says_only_what_to_do(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let backend = backend(true);
    let (_, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    cx.simulate_keystrokes("c");
    let mut message = front(cx);
    message.simulate_input("minji@example.com");
    message.simulate_keystrokes("tab");
    message.simulate_input("Lunch?");
    message.simulate_keystrokes("secondary-enter");
    assert!(backend.has_pending_hold_sends());

    let (settings, mut window) = open_settings(Arc::new(backend), SettingsTab::Developer, cx);
    click(&mut window, "developer-clear-cache");
    click(&mut window, "confirm-ok");
    let outcome = |cx: &mut TestAppContext| settings.read_with(cx, |it, _| it.developer_outcome());
    eventually(cx, "an answer", |cx| outcome(cx).is_some());
    assert_eq!(
        outcome(cx).as_deref(),
        Some("Finish sending or syncing pending changes before clearing the local cache.")
    );
}

#[gpui::test]
fn a_reset_asks_first_and_then_starts_over_in_onboarding(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let backend = backend(true);
    let (_, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    prefer(cx, |it| it.undo_send_delay_secs = 30);
    cx.simulate_keystrokes("secondary-n secondary-o secondary-shift-n");
    assert_eq!(windows_of::<ComposerWindow>(cx).len(), 1);
    assert_eq!(windows_of::<ThreadViewerWindow>(cx).len(), 1);
    assert_eq!(windows_of::<EventEditorWindow>(cx).len(), 1);

    let shared: Arc<dyn MailUiBackend> = Arc::new(backend.clone());
    let (settings, mut window) = open_settings(shared, SettingsTab::Developer, cx);
    click(&mut window, "developer-reset");
    assert!(shows(&mut window, "reset-question"));
    window.simulate_keystrokes("escape");
    assert!(!settings.read_with(cx, |settings, _| settings.is_confirming_reset()));
    assert!(!backend.accounts().is_empty(), "Escape resets nothing");

    click(&mut window, "developer-reset");
    click(&mut window, "confirm-ok");
    eventually(cx, "onboarding", |cx| {
        !windows_of::<OnboardingWindow>(cx).is_empty()
            && windows_of::<PigeonWorkspace>(cx).is_empty()
    });
    assert!(backend.accounts().is_empty());
    assert_eq!(windows::preferences(cx), Preferences::default());
    assert!(windows_of::<ComposerWindow>(cx).is_empty());
    assert!(windows_of::<ThreadViewerWindow>(cx).is_empty());
    assert!(windows_of::<EventEditorWindow>(cx).is_empty());
    assert!(windows_of::<SettingsWindow>(cx).is_empty());
    let (onboarding, _) = only_window::<OnboardingWindow>(cx);
    let step = onboarding.read_with(cx, |it, cx| it.setup().read(cx).step());
    assert_eq!(step, SetupStep::Email);
}
