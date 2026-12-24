mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{Duration, Utc};
use gpui::{
    KeyUpEvent, Keystroke, SystemNotificationResponse, TestAppContext, VisualTestContext,
    WindowHandle, px, size,
};
use noon::ThemePreference;
use pim_core::model::{InboxFilterMode, RecurrenceScope, ThreadId};
use pim_ui::preferences::PREFERENCES_FILE_NAME;
use pim_ui::{
    CalendarEventUpsertRequest, InMemoryDemoBackend, LaunchOptions, MailUiBackend, MailboxScope,
    PigeonWorkspace, Preferences, SettingsTab, SettingsWindow, ThreadListDensity, ThreadListQuery,
    open_main_window, show_settings,
};
use pim_updater::UpdateChannel;
use support::{DesktopRecorder, Letter, Mailbox, ics_time};
use tempfile::TempDir;

fn register(cx: &mut TestAppContext, data_dir: &Path) {
    cx.update(|cx| {
        pim_ui::register_ui(cx).expect("register UI");
        Preferences::load_from(data_dir.to_path_buf(), cx);
    });
}

fn reload(cx: &mut TestAppContext, data_dir: &Path) -> Preferences {
    cx.update(|cx| {
        Preferences::load_from(data_dir.to_path_buf(), cx);
        Preferences::get(cx)
    })
}

async fn open_workspace(
    cx: &mut TestAppContext,
    backend: &Arc<InMemoryDemoBackend>,
) -> WindowHandle<PigeonWorkspace> {
    let backend: Arc<dyn MailUiBackend> = backend.clone();
    let opened = cx.update(|cx| open_main_window(backend, LaunchOptions::default(), cx));
    cx.run_until_parked();
    opened.await.expect("the workspace opens")
}

#[gpui::test]
fn every_choice_survives_a_restart_in_a_private_file(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let account_id = InMemoryDemoBackend::seeded().accounts()[0].id;
    let saved = cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.appearance = ThemePreference::Dark;
            preferences.density = ThreadListDensity::UltraDense;
            preferences.inbox_filter = InboxFilterMode::All;
            preferences.show_dock_badge = false;
            preferences.enable_calendar_notifications = false;
            preferences.default_reminder_mins = None;
            preferences.play_notification_sound = false;
            preferences.undo_send_delay_secs = 30;
            preferences.update_channel = Some(UpdateChannel::Alpha);
            preferences.closed_folders.insert("work/2026".to_string());
            preferences
                .account_signatures
                .insert(account_id, "Min Kim\nAcme\n".to_string());
        });
        Preferences::get(cx)
    });

    let reloaded = reload(cx, dir.path());
    assert_eq!(reloaded, saved);
    assert_eq!(reloaded.signature_for(account_id), Some("Min Kim\nAcme"));

    let mode = std::fs::metadata(dir.path().join(PREFERENCES_FILE_NAME))
        .expect("preferences are saved")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let files = std::fs::read_dir(dir.path()).expect("read dir").count();
    assert_eq!(files, 1, "no draft file is left behind");
}

#[gpui::test]
fn a_launch_flag_never_reaches_the_file(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    cx.update(|cx| {
        Preferences::override_for_session(cx, |preferences| {
            preferences.appearance = ThemePreference::Dark
        });
        Preferences::update(cx, |preferences| preferences.my_day_open = true);
        assert_eq!(Preferences::get(cx).appearance, ThemePreference::Dark);
    });

    let reloaded = reload(cx, dir.path());
    assert_eq!(reloaded.appearance, ThemePreference::System);
    assert!(reloaded.my_day_open);
}

#[gpui::test]
fn an_unreadable_file_is_kept_next_to_the_defaults(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(dir.path().join(PREFERENCES_FILE_NAME), "not json").expect("write file");
    register(cx, dir.path());
    assert_eq!(cx.update(|cx| Preferences::get(cx)), Preferences::default());

    let kept = std::fs::read_to_string(dir.path().join("preferences.unreadable.json"))
        .expect("the old file is kept");
    assert_eq!(kept, "not json");
}

#[gpui::test]
async fn the_workspace_reopens_with_its_size_and_panels(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let workspace = open_workspace(cx, &backend).await;
    let resized = size(px(1200.0), px(700.0));

    let mut window = VisualTestContext::from_window(workspace.into(), cx);
    window.simulate_keystrokes("cmd-\\ cmd-shift-d");
    window.simulate_resize(resized);
    cx.executor().advance_clock(StdDuration::from_secs(1));
    cx.run_until_parked();

    reload(cx, dir.path());
    let reopened = open_workspace(cx, &backend).await;
    reopened
        .update(cx, |workspace, window, _| {
            assert!(!workspace.is_sidebar_open());
            assert!(workspace.is_my_day_open());
            assert_eq!(window.window_bounds().get_bounds().size, resized);
        })
        .expect("the workspace is open");
}

#[gpui::test]
async fn a_window_from_a_missing_display_opens_centered(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let default_bounds = open_workspace(cx, &backend)
        .await
        .update(cx, |_, window, _| window.window_bounds().get_bounds())
        .expect("the workspace is open");

    let first = open_workspace(cx, &backend).await;
    VisualTestContext::from_window(first.into(), cx).simulate_resize(size(px(1100.0), px(650.0)));
    cx.executor().advance_clock(StdDuration::from_secs(1));
    cx.run_until_parked();
    let on_screen = cx
        .update(|cx| Preferences::get(cx).main_window)
        .expect("bounds are saved");

    for lost in [
        pim_ui::SavedWindowBounds {
            display: None,
            ..on_screen
        },
        pim_ui::SavedWindowBounds {
            x: 5000.0,
            ..on_screen
        },
        pim_ui::SavedWindowBounds {
            y: -400.0,
            ..on_screen
        },
    ] {
        cx.update(|cx| Preferences::update(cx, |preferences| preferences.main_window = Some(lost)));
        let bounds = open_workspace(cx, &backend)
            .await
            .update(cx, |_, window, _| window.window_bounds().get_bounds())
            .expect("the workspace is open");
        assert_eq!(bounds, default_bounds, "{lost:?}");
    }
}

#[gpui::test]
async fn a_signature_typed_in_settings_reaches_new_messages(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let account_id = backend.accounts()[0].id;
    let workspace = open_workspace(cx, &backend).await;
    cx.update(|cx| show_settings(backend.clone(), SettingsTab::Accounts, cx));
    cx.run_until_parked();
    let settings = cx
        .update(|cx| {
            cx.windows()
                .into_iter()
                .find_map(|window| window.downcast::<SettingsWindow>())
        })
        .expect("Settings opens");

    settings
        .update(cx, |settings, window, cx| {
            let input = settings
                .signature_input(account_id)
                .expect("each account has a signature");
            gpui::Focusable::focus_handle(input, cx).focus(window, cx);
        })
        .expect("Settings is open");
    VisualTestContext::from_window(settings.into(), cx).simulate_input("Best, Min");
    cx.run_until_parked();

    VisualTestContext::from_window(workspace.into(), cx).simulate_keystrokes("cmd-n");
    let body = workspace
        .read_with(cx, |workspace, cx| {
            let composer = workspace.composer().expect("the composer opens");
            composer.read(cx).body_text(cx)
        })
        .expect("the workspace is open");
    assert!(body.contains("Best, Min"), "{body:?}");

    settings
        .update(cx, |settings, window, cx| {
            settings.remove_account(account_id, window, cx)
        })
        .expect("Settings is open");
    assert_eq!(
        reload(cx, dir.path()).signature_for(account_id),
        None,
        "a removed account leaves nothing behind"
    );
}

fn start_notifications(
    cx: &mut TestAppContext,
) -> (Arc<InMemoryDemoBackend>, Arc<DesktopRecorder>) {
    cx.update(|cx| pim_ui::register_ui(cx).expect("register UI"));
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let desktop = support::start_notifications(backend.clone(), cx);
    (backend, desktop)
}

fn unread_threads(backend: &InMemoryDemoBackend) -> Vec<ThreadId> {
    backend
        .list_threads(&ThreadListQuery {
            scope: MailboxScope::UnifiedInbox,
            ..ThreadListQuery::default()
        })
        .into_iter()
        .filter(|thread| thread.unread_count > 0)
        .map(|thread| thread.id)
        .collect()
}

#[gpui::test]
async fn the_dock_badge_counts_unread_threads_until_it_is_turned_off(cx: &mut TestAppContext) {
    let (backend, desktop) = start_notifications(cx);
    let unread = unread_threads(&backend);
    assert_eq!(desktop.badge(), Some(unread.len().to_string()));

    backend
        .set_thread_unread(unread[0], false)
        .expect("mark read");
    backend.emit_dirty_event(pim_core::model::DirtyEvent::CollectionsChanged {
        account_id: backend.accounts()[0].id,
    });
    cx.run_until_parked();
    assert_eq!(desktop.badge(), Some((unread.len() - 1).to_string()));

    cx.update(|cx| Preferences::update(cx, |preferences| preferences.show_dock_badge = false));
    cx.run_until_parked();
    assert_eq!(desktop.badge(), None);
}

fn schedule_meeting(backend: &InMemoryDemoBackend, summary: &str) {
    let calendar = backend
        .calendars()
        .into_iter()
        .find(|calendar| calendar.is_writable)
        .expect("a writable calendar");
    let start = Utc::now() + Duration::minutes(5);
    backend
        .upsert_calendar_event(CalendarEventUpsertRequest {
            account_id: calendar.account_id,
            calendar_id: calendar.id,
            existing: None,
            scope: RecurrenceScope::EntireSeries,
            summary: summary.to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: start,
            end_utc: start + Duration::minutes(30),
            is_all_day: false,
            rrule: None,
            guests: Vec::new(),
        })
        .expect("create the event");
}

#[gpui::test]
async fn upcoming_events_notify_once_and_only_while_enabled(cx: &mut TestAppContext) {
    let (backend, desktop) = start_notifications(cx);
    desktop.take_delivered();
    schedule_meeting(&backend, "Standup");
    cx.run_until_parked();
    cx.executor().advance_clock(StdDuration::from_secs(60));
    cx.run_until_parked();
    let titles: Vec<String> = desktop
        .take_delivered()
        .iter()
        .map(|alert| alert.title().to_string())
        .collect();
    assert_eq!(titles, ["Standup"]);

    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.enable_calendar_notifications = false
        })
    });
    schedule_meeting(&backend, "Retro");
    cx.run_until_parked();
    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.enable_calendar_notifications = true
        })
    });
    cx.run_until_parked();
    assert!(
        desktop.take_delivered().is_empty(),
        "turning notifications on does not replay old ones"
    );
}

#[gpui::test]
async fn clicking_a_mail_notification_opens_its_thread(cx: &mut TestAppContext) {
    let (backend, _) = start_notifications(cx);
    let workspace = open_workspace(cx, &backend).await;
    let selected = |cx: &mut TestAppContext| {
        workspace
            .read_with(cx, |workspace, _| workspace.selected_thread_id())
            .expect("the workspace is open")
    };
    let thread_id = backend
        .list_threads(&ThreadListQuery::default())
        .last()
        .expect("the demo inbox has threads")
        .id;
    assert_ne!(selected(cx), Some(thread_id));

    VisualTestContext::from_window(workspace.into(), cx).simulate_keystrokes("cmd-2");
    cx.simulate_system_notification_response(SystemNotificationResponse {
        tag: format!("mail-thread:{thread_id}:0").into(),
        action_id: None,
    });
    cx.run_until_parked();
    assert_eq!(selected(cx), Some(thread_id));
}

#[gpui::test]
fn the_old_notification_switch_carries_over_to_both_new_ones(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join(PREFERENCES_FILE_NAME);
    register(cx, dir.path());
    for (json, mail, calendar) in [
        ("{}", true, true),
        (r#"{"enable_notifications": false}"#, false, false),
        (r#"{"enable_notifications": true}"#, true, true),
        (
            r#"{"enable_notifications": false, "enable_mail_notifications": true}"#,
            true,
            false,
        ),
        (r#"{"enable_calendar_notifications": false}"#, true, false),
    ] {
        std::fs::write(&file, json).expect("write preferences");
        let preferences = reload(cx, dir.path());
        assert_eq!(preferences.enable_mail_notifications, mail, "{json}");
        assert_eq!(
            preferences.enable_calendar_notifications, calendar,
            "{json}"
        );
        assert_eq!(preferences.default_reminder_mins, Some(10), "{json}");
        assert_eq!(preferences.update_channel, None, "{json}");
    }
}

/// One new mail, one event that starts within the default lead, and one that only its own alarm
/// announces.
fn mailbox_with_news() -> Mailbox {
    let mailbox = Mailbox::open();
    let calendar = mailbox.add_calendar();
    let event = |minutes: i64| {
        let start = Utc::now() + Duration::minutes(minutes);
        let end = start + Duration::minutes(30);
        vec![
            format!("DTSTART:{}", ics_time(start)),
            format!("DTEND:{}", ics_time(end)),
        ]
    };
    mailbox.add_event(calendar, "Standup", &event(5));
    let mut review = event(40);
    review.extend(
        [
            "BEGIN:VALARM",
            "ACTION:DISPLAY",
            "TRIGGER:-PT45M",
            "END:VALARM",
        ]
        .map(str::to_string),
    );
    mailbox.add_event(calendar, "Review", &review);
    mailbox
}

#[gpui::test]
async fn mail_and_calendar_notifications_are_independent(cx: &mut TestAppContext) {
    for (mail, calendar, expected) in [
        (true, true, vec!["Alice", "Review", "Standup"]),
        (true, false, vec!["Alice"]),
        (false, true, vec!["Review", "Standup"]),
        (false, false, vec![]),
    ] {
        let mailbox = mailbox_with_news();
        let backend = mailbox.backend(cx);
        cx.update(|cx| {
            Preferences::update(cx, |preferences| {
                preferences.last_reminder_at = None;
                preferences.enable_mail_notifications = mail;
                preferences.enable_calendar_notifications = calendar;
            })
        });
        let desktop = support::start_notifications(backend, cx);
        mailbox.deliver(Letter {
            is_unread: true,
            sent_at: Utc::now() + Duration::seconds(1),
            ..Letter::default()
        });
        cx.run_until_parked();
        let mut titles = desktop.take_titles();
        titles.sort();
        assert_eq!(titles, expected, "mail {mail}, calendar {calendar}");
        assert_eq!(
            desktop.badge().as_deref(),
            Some("1"),
            "the badge has a switch of its own"
        );
    }
}

#[gpui::test]
async fn the_default_reminder_only_speaks_for_events_without_an_alarm(cx: &mut TestAppContext) {
    let mailbox = mailbox_with_news();
    let backend = mailbox.backend(cx);
    cx.update(|cx| Preferences::update(cx, |preferences| preferences.default_reminder_mins = None));
    let desktop = support::start_notifications(backend, cx);
    assert_eq!(desktop.take_titles(), ["Review"]);

    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.default_reminder_mins = Some(15)
        })
    });
    cx.run_until_parked();
    let delivered = desktop.take_delivered();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].title(), "Standup");
    assert!(delivered[0].subtitle().starts_with("Starts in 5m · "));
}

#[gpui::test]
async fn the_sound_switch_covers_every_notification(cx: &mut TestAppContext) {
    let mailbox = mailbox_with_news();
    let backend = mailbox.backend(cx);
    let desktop = support::start_notifications(backend, cx);
    assert_eq!(desktop.take_sounds(), [true, true]);

    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.play_notification_sound = false
        })
    });
    mailbox.deliver(Letter {
        is_unread: true,
        sent_at: Utc::now() + Duration::seconds(1),
        ..Letter::default()
    });
    cx.run_until_parked();
    assert_eq!(desktop.take_sounds(), [false]);
}

#[gpui::test]
async fn a_restart_does_not_repeat_reminders(cx: &mut TestAppContext) {
    let mailbox = mailbox_with_news();
    let backend = mailbox.backend(cx);
    let first_run = support::start_notifications(backend.clone(), cx);
    assert_eq!(first_run.take_titles().len(), 2);
    let second_run = support::start_notifications(backend, cx);
    assert!(second_run.take_titles().is_empty());
}

/// A focused control answers when the key goes up again.
fn press_space(cx: &mut VisualTestContext) {
    cx.simulate_keystrokes("space");
    cx.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse("space").expect("a key"),
    });
}

#[gpui::test]
fn the_new_settings_work_from_the_keyboard(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    cx.update(|cx| show_settings(backend, SettingsTab::General, cx));
    cx.run_until_parked();
    let settings = cx.update(|cx| cx.windows()[0]);
    let mut settings = VisualTestContext::from_window(settings, cx);

    let mut choose_until = |what: &str, is_chosen: fn(&Preferences) -> bool| {
        for _ in 0..40 {
            settings.simulate_keystrokes("tab");
            press_space(&mut settings);
            if settings.update(|_, cx| is_chosen(&Preferences::get(cx))) {
                return;
            }
        }
        panic!("Tab and Space never reached {what}");
    };
    choose_until("Mail Notifications", |it| !it.enable_mail_notifications);
    choose_until("Calendar Reminders", |it| !it.enable_calendar_notifications);
    choose_until("the Dock badge", |it| !it.show_dock_badge);
    choose_until("Undo Send", |it| it.undo_send_delay_secs == 5);
    let saved = reload(cx, dir.path());
    assert!(!saved.enable_mail_notifications);
    assert!(!saved.enable_calendar_notifications);
    assert_eq!(saved.undo_send_delay_secs, 5);
}
