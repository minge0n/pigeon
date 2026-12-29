mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{Duration, Utc, Weekday};
use gpui::{
    ClipboardItem, KeyUpEvent, Keystroke, SystemNotificationResponse, TestAppContext,
    VisualTestContext, WindowHandle, px, size,
};
use noon::ThemePreference;
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::model::{
    InboxFilterMode, RecurrenceScope, SignatureTemplate, ThreadId, WorkSchedule,
};
use pigeon_ui::preferences::PREFERENCES_FILE_NAME;
use pigeon_ui::{
    CalendarEventUpsertRequest, InMemoryDemoBackend, LaunchOptions, MailUiBackend, MailboxScope,
    MessageView, PigeonWorkspace, Preferences, ReminderChoice, SettingsTab, SettingsWindow,
    ThreadListDensity, ThreadListQuery, open_main_window, show_settings,
};
use pigeon_updater::UpdateChannel;
use support::{DesktopRecorder, Letter, Mailbox, ics_time};
use tempfile::TempDir;
use unicode_normalization::UnicodeNormalization;

fn register(cx: &mut TestAppContext, data_dir: &Path) {
    cx.update(|cx| {
        pigeon_ui::register_ui(cx).expect("register UI");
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

    let file = std::fs::metadata(dir.path().join(PREFERENCES_FILE_NAME));
    let permissions = file.expect("preferences are saved").permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(permissions.mode() & 0o777, 0o600);
    }
    #[cfg(not(unix))]
    assert!(!permissions.readonly());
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
    window.simulate_keystrokes("secondary-\\ secondary-shift-d");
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
        pigeon_ui::SavedWindowBounds {
            display: None,
            ..on_screen
        },
        pigeon_ui::SavedWindowBounds {
            x: 5000.0,
            ..on_screen
        },
        pigeon_ui::SavedWindowBounds {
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

fn settings_window(cx: &mut TestAppContext) -> gpui::WindowHandle<SettingsWindow> {
    cx.run_until_parked();
    cx.update(|cx| {
        cx.windows()
            .into_iter()
            .find_map(|window| window.downcast::<SettingsWindow>())
    })
    .expect("Settings opens")
}

fn click(cx: &mut VisualTestContext, selector: &str) {
    let selector: &'static str = Box::leak(selector.to_string().into_boxed_str());
    let bounds = cx.debug_bounds(selector).expect(selector);
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();
}

#[gpui::test]
async fn a_signature_made_in_settings_reaches_new_messages(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let account_id = backend.accounts()[0].id;
    let workspace = open_workspace(cx, &backend).await;
    cx.update(|cx| show_settings(backend.clone(), SettingsTab::Signatures, cx));
    let settings = settings_window(cx);
    let mut settings_cx = VisualTestContext::from_window(settings.into(), cx);
    settings_cx.simulate_resize(size(px(920.0), px(900.0)));

    click(&mut settings_cx, "signature-add");
    settings_cx.simulate_keystrokes("secondary-a");
    settings_cx.simulate_input("Work");
    settings_cx.simulate_keystrokes("tab");
    settings_cx.simulate_input("Best, Min");
    settings_cx.run_until_parked();
    click(&mut settings_cx, &format!("signature-new-{account_id}"));
    settings_cx.simulate_keystrokes("down enter");
    settings_cx.run_until_parked();
    let id = backend.signature_templates()[0].id.clone();
    let chosen = &backend.accounts()[0].settings;
    assert_eq!(chosen.default_new_signature_id.as_ref(), Some(&id));
    assert_eq!(chosen.default_reply_signature_id, None);

    let body = |keys: &'static str, cx: &mut TestAppContext| {
        VisualTestContext::from_window(workspace.into(), cx).simulate_keystrokes(keys);
        let composer = support::composer(cx).expect("the composer opens");
        let body = composer.read_with(cx, |composer, cx| composer.body_text(cx));
        support::front(cx).simulate_keystrokes("escape");
        body
    };
    assert_eq!(body("secondary-n", cx), "\n\nBest, Min");
    assert_eq!(body("r", cx), "", "replies have a default of their own");
    assert_eq!(
        reload(cx, dir.path()).signature_templates[0].body,
        "Best, Min",
        "Composer reads the templates from the preferences"
    );

    let mut settings_cx = VisualTestContext::from_window(settings.into(), cx);
    click(&mut settings_cx, "signature-delete");
    click(&mut settings_cx, "signature-delete-confirm");
    assert!(backend.signature_templates().is_empty());
    let settings = &backend.accounts()[0].settings;
    assert_eq!(settings.default_new_signature_id, None);
    assert!(reload(cx, dir.path()).signature_templates.is_empty());
}

#[gpui::test]
async fn a_signature_of_an_earlier_version_becomes_a_template(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let account = backend.accounts()[0].clone();
    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            let signatures = &mut preferences.account_signatures;
            signatures.insert(account.id, "Min Kim\nAcme".to_string());
        })
    });
    open_workspace(cx, &backend).await;

    let templates = backend.signature_templates();
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].body, "Min Kim\nAcme");
    assert!(!templates[0].is_html);
    let settings = &backend.accounts()[0].settings;
    for chosen in [
        &settings.default_new_signature_id,
        &settings.default_reply_signature_id,
    ] {
        assert_eq!(chosen.as_ref(), Some(&templates[0].id));
    }
    assert!(reload(cx, dir.path()).account_signatures.is_empty());
}

#[gpui::test]
async fn switching_the_format_of_a_signature_keeps_what_it_says(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    cx.update(|cx| show_settings(backend.clone(), SettingsTab::Signatures, cx));
    let settings = settings_window(cx);
    let mut cx = VisualTestContext::from_window(settings.into(), cx);
    click(&mut cx, "signature-add");
    cx.simulate_keystrokes("tab");
    cx.simulate_input("Min & Co");
    let saved = || {
        let template = backend.signature_templates().remove(0);
        (template.is_html, template.body)
    };

    click(&mut cx, "signature-HTML");
    let (is_html, html) = saved();
    assert!(is_html && html.contains("Min &amp; Co"), "{html}");
    let custom = "<b>Min</b> <script>run()</script><a href=\"https://acme.dev\">Acme</a>";
    settings
        .update(&mut cx, |settings, window, cx| {
            let (_, body) = settings.signature_inputs().expect("an open signature");
            gpui::Focusable::focus_handle(body, cx).focus(window, cx);
        })
        .expect("Settings is open");
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input(custom);
    assert!(cx.debug_bounds("signature-preview").is_some());

    click(&mut cx, "signature-Plain text");
    assert_eq!(saved(), (false, "Min Acme".to_string()));
    click(&mut cx, "signature-HTML");
    assert_eq!(saved(), (true, custom.to_string()), "the tags come back");
    let sent = backend.signature_templates()[0].sanitized_html_body();
    assert!(!sent.contains("script"), "{sent}");
}

#[gpui::test]
async fn hangul_copied_in_finder_is_composed_in_a_signature(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    cx.update(|cx| show_settings(backend.clone(), SettingsTab::Signatures, cx));
    let settings = settings_window(cx);
    let mut cx = VisualTestContext::from_window(settings.into(), cx);
    click(&mut cx, "signature-add");
    cx.write_to_clipboard(ClipboardItem::new_string("김민지 드림".nfd().collect()));
    cx.simulate_keystrokes("secondary-a secondary-v tab secondary-v");
    let template = backend.signature_templates().remove(0);
    assert_eq!(
        (template.name.as_str(), template.body.as_str()),
        ("김민지 드림", "김민지 드림")
    );
}

#[gpui::test]
async fn an_account_has_a_label_for_the_user_and_a_name_for_recipients(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let account = backend.accounts()[0].clone();
    let workspace = open_workspace(cx, &backend).await;
    cx.update(|cx| show_settings(backend.clone(), SettingsTab::Accounts, cx));
    let settings = settings_window(cx);
    let mut settings_cx = VisualTestContext::from_window(settings.into(), cx);
    settings
        .update(&mut settings_cx, |settings, window, cx| {
            let (label, _) = settings
                .identity_inputs(account.id)
                .expect("an account card");
            gpui::Focusable::focus_handle(label, cx).focus(window, cx);
        })
        .expect("Settings is open");
    settings_cx.simulate_keystrokes("secondary-a");
    settings_cx.simulate_input("Work");
    settings_cx.simulate_keystrokes("tab secondary-a");
    settings_cx.simulate_input("Min Kim");
    settings_cx.run_until_parked();
    assert_eq!(backend.accounts()[0].display_name, account.display_name);
    click(&mut settings_cx, "identity-save-0");

    let saved = backend.accounts()[0].clone();
    assert_eq!(saved.display_name, "Work");
    assert_eq!(saved.outbound_sender_name(), Some("Min Kim"));
    VisualTestContext::from_window(workspace.into(), cx).simulate_keystrokes("secondary-n");
    let mut mail = support::front(cx);
    assert!(mail.debug_bounds("composer-sender").is_some());
    assert!(
        mail.debug_bounds("composer-sender-label").is_some(),
        "the label tells accounts apart when recipients see another name"
    );

    let mut settings_cx = VisualTestContext::from_window(settings.into(), cx);
    settings
        .update(&mut settings_cx, |settings, window, cx| {
            let (_, send_as) = settings
                .identity_inputs(account.id)
                .expect("an account card");
            gpui::Focusable::focus_handle(send_as, cx).focus(window, cx);
        })
        .expect("Settings is open");
    settings_cx.simulate_keystrokes("secondary-a backspace enter");
    settings_cx.run_until_parked();
    let saved = backend.accounts()[0].clone();
    assert_eq!(saved.settings.send_as_name.as_deref(), Some(""));
    assert_eq!(
        saved.outbound_sender_name(),
        None,
        "only the address is sent"
    );
    assert_eq!(saved.display_name, "Work");
}

#[gpui::test]
async fn work_days_and_hours_are_set_in_settings_and_one_day_always_stays(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    cx.update(|cx| show_settings(backend, SettingsTab::Calendar, cx));
    let settings = settings_window(cx);
    let mut cx = VisualTestContext::from_window(settings.into(), cx);
    cx.simulate_resize(size(px(680.0), px(1400.0)));
    cx.run_until_parked();
    let schedule =
        |cx: &mut VisualTestContext| cx.update(|_, cx| Preferences::global(cx).work_schedule);

    click(&mut cx, "work-day-Sat");
    assert!(schedule(&mut cx).work_days[5]);
    for day in ["Mon", "Tue", "Wed", "Thu", "Fri"] {
        click(&mut cx, &format!("work-day-{day}"));
    }
    assert_eq!(schedule(&mut cx).count(), 1);
    click(&mut cx, "work-day-Sat");
    assert_eq!(
        schedule(&mut cx).work_days,
        [false, false, false, false, false, true, false]
    );

    click(&mut cx, "work-starts");
    cx.simulate_keystrokes("down down enter");
    cx.run_until_parked();
    assert_eq!(schedule(&mut cx).work_day_start_hour, 11);
    click(&mut cx, "work-ends");
    cx.simulate_keystrokes("up up up up up up up up up enter");
    cx.run_until_parked();
    let schedule = schedule(&mut cx);
    assert_eq!(
        (schedule.work_day_start_hour, schedule.work_day_end_hour),
        (8, 9),
        "an end before the start takes the start along"
    );
}

fn start_notifications(
    cx: &mut TestAppContext,
) -> (Arc<InMemoryDemoBackend>, Arc<DesktopRecorder>) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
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
    desktop.wait_for_badge(Some(&unread.len().to_string()), cx);

    backend
        .set_thread_unread(unread[0], false)
        .expect("mark read");
    backend.emit_dirty_event(pigeon_core::model::DirtyEvent::CollectionsChanged {
        account_id: backend.accounts()[0].id,
    });
    desktop.wait_for_badge(Some(&(unread.len() - 1).to_string()), cx);

    cx.update(|cx| Preferences::update(cx, |preferences| preferences.show_dock_badge = false));
    desktop.wait_for_badge(None, cx);
}

fn schedule_meeting(backend: &InMemoryDemoBackend, summary: &str) {
    schedule_meeting_in(backend, summary, Duration::minutes(5));
}

fn schedule_meeting_in(backend: &InMemoryDemoBackend, summary: &str, starts_in: Duration) {
    let calendar = backend
        .calendars()
        .into_iter()
        .find(|calendar| calendar.is_writable)
        .expect("a writable calendar");
    let start = Utc::now() + starts_in;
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
    assert_eq!(desktop.wait_for_titles(1, cx), ["Standup"]);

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
async fn the_reminder_chosen_for_one_event_replaces_the_default(cx: &mut TestAppContext) {
    let (backend, desktop) = start_notifications(cx);
    desktop.take_delivered();
    for (summary, starts_in, choice) in [
        ("Soon", 5, ReminderChoice::Default),
        ("Soon, but quiet", 5, ReminderChoice::Never),
        ("Later", 40, ReminderChoice::Default),
        (
            "Later, with a head start",
            40,
            ReminderChoice::MinutesBefore(60),
        ),
    ] {
        schedule_meeting_in(&backend, summary, Duration::minutes(starts_in));
        let (from, to) = (Utc::now(), Utc::now() + Duration::hours(1));
        let mut events = backend
            .list_calendar_occurrences(from, to, false)
            .into_iter();
        let event = events.find(|event| event.summary == summary);
        let uid = event.expect("the new event").ical_uid;
        cx.update(|cx| {
            Preferences::update(cx, |preferences| {
                preferences.event_reminders.choose(&uid, choice)
            })
        });
    }
    cx.run_until_parked();
    cx.executor().advance_clock(StdDuration::from_secs(60));
    cx.run_until_parked();
    assert_eq!(
        desktop.wait_for_titles(2, cx),
        ["Later, with a head start", "Soon"]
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

    VisualTestContext::from_window(workspace.into(), cx).simulate_keystrokes("secondary-2");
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

#[gpui::test]
fn mail_opens_in_its_original_design_until_the_user_chooses_otherwise(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join(PREFERENCES_FILE_NAME);
    register(cx, dir.path());
    assert_eq!(MessageView::default(), MessageView::OriginalHtml);
    for (json, expected) in [
        ("{}", MessageView::OriginalHtml),
        (r#"{"message_view": "clean"}"#, MessageView::OriginalHtml),
        (
            r#"{"message_view": "original_html"}"#,
            MessageView::OriginalHtml,
        ),
        (r#"{"open_messages_as": "clean"}"#, MessageView::Clean),
        (
            r#"{"open_messages_as": "original_html"}"#,
            MessageView::OriginalHtml,
        ),
    ] {
        std::fs::write(&file, json).expect("write preferences");
        assert_eq!(reload(cx, dir.path()).message_view, expected, "{json}");
    }

    cx.update(|cx| Preferences::update(cx, |it| it.message_view = MessageView::Clean));
    assert_eq!(reload(cx, dir.path()).message_view, MessageView::Clean);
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
        // It has a switch of its own, so it always tells when the app is done with the new mail.
        desktop.wait_for_badge(Some("1"), cx);
        let mut titles = desktop.take_titles();
        titles.sort();
        assert_eq!(titles, expected, "mail {mail}, calendar {calendar}");
    }
}

#[gpui::test]
async fn the_default_reminder_only_speaks_for_events_without_an_alarm(cx: &mut TestAppContext) {
    let mailbox = mailbox_with_news();
    let backend = mailbox.backend(cx);
    cx.update(|cx| Preferences::update(cx, |preferences| preferences.default_reminder_mins = None));
    let desktop = support::start_notifications(backend, cx);
    assert_eq!(desktop.wait_for_titles(1, cx), ["Review"]);

    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.default_reminder_mins = Some(15)
        })
    });
    let delivered = desktop.wait_for(1, cx);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].title(), "Standup");
    assert!(delivered[0].subtitle().starts_with("Starts in 5m · "));
}

#[gpui::test]
async fn the_sound_switch_covers_every_notification(cx: &mut TestAppContext) {
    let mailbox = mailbox_with_news();
    let backend = mailbox.backend(cx);
    let desktop = support::start_notifications(backend, cx);
    desktop.wait_for(2, cx);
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
    desktop.wait_for(1, cx);
    assert_eq!(desktop.take_sounds(), [false]);
}

#[gpui::test]
async fn a_restart_does_not_repeat_reminders(cx: &mut TestAppContext) {
    let mailbox = mailbox_with_news();
    let backend = mailbox.backend(cx);
    let first_run = support::start_notifications(backend.clone(), cx);
    assert_eq!(first_run.wait_for_titles(2, cx), ["Review", "Standup"]);
    let second_run = support::start_notifications(backend, cx);
    mailbox.deliver(Letter {
        is_unread: true,
        sent_at: Utc::now() + Duration::seconds(1),
        ..Letter::default()
    });
    assert_eq!(second_run.wait_for_titles(1, cx), ["Alice"]);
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
    cx.update(|cx| show_settings(backend, SettingsTab::Notifications, cx));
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
    choose_until("Mail notifications", |it| !it.enable_mail_notifications);
    choose_until("Calendar reminders", |it| !it.enable_calendar_notifications);
    #[cfg(target_os = "macos")]
    choose_until("the Dock badge", |it| !it.show_dock_badge);
    let saved = reload(cx, dir.path());
    assert!(!saved.enable_mail_notifications);
    assert!(!saved.enable_calendar_notifications);
    assert_eq!(saved.show_dock_badge, cfg!(not(target_os = "macos")));
}

#[gpui::test]
fn work_schedule_persists_upgrades_legacy_json_and_normalizes_invalid_values(
    cx: &mut TestAppContext,
) {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join(PREFERENCES_FILE_NAME);
    register(cx, dir.path());

    std::fs::write(&file, "{}").expect("write legacy json");
    let legacy = reload(cx, dir.path());
    assert_eq!(legacy.work_schedule, WorkSchedule::default());

    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.work_schedule.work_days = [true, true, true, true, false, false, true];
            assert!(preferences.work_schedule.set_work_hours(8, 17));
        });
    });
    let reloaded = reload(cx, dir.path());
    assert_eq!(
        reloaded.work_schedule.ordered_weekdays(Weekday::Sun),
        vec![
            Weekday::Sun,
            Weekday::Mon,
            Weekday::Tue,
            Weekday::Wed,
            Weekday::Thu,
        ]
    );
    assert_eq!(
        (
            reloaded.work_schedule.work_day_start_hour,
            reloaded.work_schedule.work_day_end_hour
        ),
        (8, 17)
    );

    std::fs::write(
        &file,
        r#"{"work_schedule":{"work_days":[false,false,false,false,false,false,false],"work_day_start_hour":20,"work_day_end_hour":10}}"#,
    )
    .expect("write invalid work schedule");
    let repaired = reload(cx, dir.path());
    assert_eq!(repaired.work_schedule.count(), 1);
    assert!(repaired.work_schedule.is_work_day(Weekday::Mon));
    assert_eq!(
        (
            repaired.work_schedule.work_day_start_hour,
            repaired.work_schedule.work_day_end_hour
        ),
        (20, 21)
    );

    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.work_schedule.work_days = [false; 7];
            preferences.work_schedule.work_day_start_hour = 18;
            preferences.work_schedule.work_day_end_hour = 18;
        });
    });
    let normalized_on_save = reload(cx, dir.path());
    assert_eq!(normalized_on_save.work_schedule.count(), 1);
    assert!(normalized_on_save.work_schedule.is_work_day(Weekday::Mon));
    assert_eq!(
        (
            normalized_on_save.work_schedule.work_day_start_hour,
            normalized_on_save.work_schedule.work_day_end_hour
        ),
        (18, 19)
    );
}

#[gpui::test]
fn signature_template_resolution_uses_account_defaults_and_falls_back_to_legacy_signature(
    cx: &mut TestAppContext,
) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let mut account = InMemoryDemoBackend::seeded().accounts().remove(0);

    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences
                .account_signatures
                .insert(account.id, "Legacy Plain Sig".to_string());
        });
    });
    let prefs = reload(cx, dir.path());
    let legacy_new = prefs
        .resolve_signature_for(&account, ComposeMode::New)
        .expect("legacy fallback");
    assert!(!legacy_new.is_html);
    assert_eq!(legacy_new.body, "Legacy Plain Sig");

    let html_tpl = SignatureTemplate::new("Rich", "<b>Mingeon</b>", true);
    let reply_tpl = SignatureTemplate::new("Short", "Thanks,\nMin", false);
    account.settings.default_new_signature_id = Some(html_tpl.id.clone());
    account.settings.default_reply_signature_id = Some(reply_tpl.id.clone());

    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.upsert_signature_template(html_tpl.clone());
            preferences.upsert_signature_template(reply_tpl.clone());
        });
    });
    let reloaded = reload(cx, dir.path());
    let resolved_new = reloaded
        .resolve_signature_for(&account, ComposeMode::New)
        .expect("html default");
    assert!(resolved_new.is_html);
    assert_eq!(resolved_new.id, html_tpl.id);
    let resolved_reply = reloaded
        .resolve_signature_for(&account, ComposeMode::Reply)
        .expect("reply default");
    assert!(!resolved_reply.is_html);
    assert_eq!(resolved_reply.id, reply_tpl.id);
}
