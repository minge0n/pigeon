//! A click on a banner arrives through GPUI's notification delegate, as it does in the app.

mod support;

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use gpui::{SystemNotificationResponse, TestAppContext, VisualTestContext, WindowHandle};
use pigeon_core::model::{InboxFilterMode, ThreadId};
use pigeon_ui::notifications::DesktopNotification;
use pigeon_ui::{
    LaunchOptions, MailFolder, MailUiBackend, NotificationClick, PigeonWorkspace, Preferences,
    SqliteMailUiBackend, WorkspaceMode, open_launch_window,
};
use support::{DesktopRecorder, Letter, Mailbox, eventually, ics_time, start_notifications};

struct App {
    mailbox: Mailbox,
    backend: Arc<SqliteMailUiBackend>,
    desktop: Arc<DesktopRecorder>,
}

impl App {
    /// The app of someone who reads what a banner is about in the main window.
    fn start(mailbox: Mailbox, cx: &mut TestAppContext) -> Self {
        let backend = mailbox.backend(cx);
        cx.update(|cx| {
            Preferences::update(cx, |preferences| {
                preferences.notification_click = NotificationClick::MainWindow
            })
        });
        let desktop = start_notifications(backend.clone(), cx);
        let app = Self {
            mailbox,
            backend,
            desktop,
        };
        app.open_window(cx);
        app
    }

    fn open_window(&self, cx: &mut TestAppContext) {
        let backend = self.backend.clone();
        cx.update(|cx| open_launch_window(backend, LaunchOptions::default(), cx).detach());
        cx.run_until_parked();
    }
}

fn main_window(cx: &mut TestAppContext) -> Option<WindowHandle<PigeonWorkspace>> {
    cx.run_until_parked();
    cx.update(|cx| {
        cx.windows()
            .into_iter()
            .find_map(|window| window.downcast::<PigeonWorkspace>())
    })
}

fn read<R>(cx: &mut TestAppContext, read: impl FnOnce(&PigeonWorkspace) -> R) -> R {
    main_window(cx)
        .expect("the main window is open")
        .read_with(cx, |workspace, _| read(workspace))
        .expect("the main window is open")
}

fn keys(keystrokes: &str, cx: &mut TestAppContext) {
    let window = main_window(cx).expect("the main window is open");
    VisualTestContext::from_window(window.into(), cx).simulate_keystrokes(keystrokes);
}

fn close_main_window(cx: &mut TestAppContext) {
    main_window(cx)
        .expect("the main window is open")
        .update(cx, |_, window, _| window.remove_window())
        .expect("the main window is open");
    assert!(main_window(cx).is_none());
}

fn click(tag: &str, cx: &mut TestAppContext) {
    cx.simulate_system_notification_response(SystemNotificationResponse {
        tag: tag.to_string().into(),
        action_id: None,
    });
    cx.run_until_parked();
}

fn mail_tag(thread_id: ThreadId) -> String {
    format!("mail-thread:{thread_id}:0")
}

fn selected(cx: &mut TestAppContext) -> Option<ThreadId> {
    read(cx, |workspace| workspace.selected_thread_id())
}

#[gpui::test]
fn a_new_mail_banner_opens_its_thread_where_it_is_now(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let projects = mailbox.folder(&["Projects", "Atlas"], None);
    let letter = |subject, minutes_ago| Letter {
        subject,
        sent_at: Utc::now() - Duration::minutes(minutes_ago),
        ..Letter::default()
    };
    mailbox.deliver(letter("Other", 2));
    let filed = mailbox.deliver_to(projects, letter("Filed", 3));
    let app = App::start(mailbox, cx);

    let news = app.mailbox.deliver(Letter {
        subject: "News",
        is_unread: true,
        sent_at: Utc::now() + Duration::seconds(1),
        ..Letter::default()
    });
    let banner = app.desktop.wait_for(1, cx).remove(0);
    app.backend.set_thread_done(news, true).expect("mark done");
    keys("secondary-2", cx);
    click(banner.tag(), cx);
    assert_eq!(selected(cx), Some(news));
    assert_eq!(read(cx, |ws| ws.mode()), WorkspaceMode::Mail);
    assert_eq!(read(cx, |ws| ws.mail_folder()), MailFolder::Archive);

    click(&mail_tag(filed), cx);
    assert_eq!(selected(cx), Some(filed));
    let home = MailFolder::Collection(app.mailbox.account_id, projects);
    assert_eq!(read(cx, |ws| ws.mail_folder()), home);
}

#[gpui::test]
fn a_banner_beats_the_search_and_the_filter_of_the_list(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let start = Utc::now() - Duration::hours(12);
    let letters = (0..600)
        .map(|minute| Letter {
            sent_at: start + Duration::minutes(minute),
            ..Letter::default()
        })
        .collect();
    let oldest = mailbox.deliver_all(mailbox.inbox, letters)[0];
    let app = App::start(mailbox, cx);
    keys("d", cx);
    assert_eq!(read(cx, |ws| ws.inbox_filter()), InboxFilterMode::DoneOnly);
    keys("/ n o p e", cx);
    cx.run_until_parked();
    assert!(read(cx, |ws| ws.threads().is_empty()));

    click(&mail_tag(oldest), cx);
    eventually(cx, "the oldest thread", |cx| {
        (selected(cx) == Some(oldest)).then_some(())
    });
    assert!(read(cx, |ws| ws.threads().iter().any(|it| it.id == oldest)));
    drop(app);
}

fn half_hour(start: DateTime<Utc>, repeats: bool) -> Vec<String> {
    let mut lines = vec![
        format!("DTSTART:{}", ics_time(start)),
        format!("DTEND:{}", ics_time(start + Duration::minutes(30))),
    ];
    if repeats {
        lines.push("RRULE:FREQ=DAILY;COUNT=9".to_string());
    }
    lines
}

#[gpui::test]
fn a_reminder_opens_exactly_that_occurrence(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let calendar = mailbox.add_calendar();
    let today = Utc::now() + Duration::minutes(5);
    let standup = mailbox.add_event(calendar, "Standup", &half_hour(today, true));
    let app = App::start(mailbox, cx);
    let banner = app.desktop.wait_for(1, cx).remove(0);
    let DesktopNotification::UpcomingMeeting { start_utc, .. } = banner else {
        panic!("a reminder, not {banner:?}");
    };
    let opened = |cx: &mut TestAppContext| {
        read(cx, |ws| {
            let event = ws.calendar().selected_event();
            event.map(|event| (event.event_id, event.start_utc))
        })
    };

    click(banner.tag(), cx);
    assert_eq!(read(cx, |ws| ws.mode()), WorkspaceMode::Calendar);
    assert_eq!(opened(cx), Some((standup, start_utc)));

    let next_week = start_utc + Duration::days(8);
    click(
        &format!("meeting:{standup}:{}", next_week.timestamp_millis()),
        cx,
    );
    assert_eq!(opened(cx), Some((standup, next_week)));

    keys("secondary-1", cx);
    close_main_window(cx);
    click(banner.tag(), cx);
    assert_eq!(opened(cx), Some((standup, start_utc)));
}

#[gpui::test]
fn a_click_opens_the_closed_window_even_when_its_mail_is_gone(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let thread = mailbox.deliver(Letter::default());
    let _app = App::start(mailbox, cx);
    close_main_window(cx);
    click(&format!("snooze:{thread}:0"), cx);
    assert_eq!(selected(cx), Some(thread));

    for gone in [
        mail_tag(ThreadId::new_v7()),
        format!("meeting:{}:0", pigeon_core::model::EventId::new_v7()),
        "meeting:x".to_string(),
        "something else".to_string(),
    ] {
        click(&gone, cx);
    }
    assert!(main_window(cx).is_some());
    close_main_window(cx);
    click(&mail_tag(ThreadId::new_v7()), cx);
    assert!(main_window(cx).is_some(), "Pigeon still comes forward");
    let toasts = read(cx, |ws| ws.toast_messages());
    assert!(toasts.is_empty(), "{toasts:?}");
}

#[gpui::test]
fn turning_mail_notifications_on_does_not_announce_old_mail(cx: &mut TestAppContext) {
    let app = App::start(Mailbox::open(), cx);
    let switch = |is_on: bool, cx: &mut TestAppContext| {
        cx.update(|cx| {
            Preferences::update(cx, |preferences| {
                preferences.enable_mail_notifications = is_on
            })
        });
        cx.run_until_parked();
    };
    switch(false, cx);
    app.mailbox.deliver(Letter {
        is_unread: true,
        sent_at: Utc::now() + Duration::seconds(1),
        ..Letter::default()
    });
    app.desktop.wait_for_badge(Some("1"), cx);
    switch(true, cx);
    assert!(app.desktop.take_delivered().is_empty());
}
