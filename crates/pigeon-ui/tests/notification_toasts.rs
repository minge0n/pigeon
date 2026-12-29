//! Notifications in the bottom right corner of the screen, and toasts in the same corner of a
//! window.

mod support;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gpui::{Entity, TestAppContext, VisualTestContext, WindowHandle, px};
use pigeon_core::model::ThreadId;
use pigeon_ui::notifications::{DesktopNotification, NotificationHost, NotificationSink};
use pigeon_ui::{
    BackgroundQa, EventViewerWindow, InMemoryDemoBackend, LaunchOptions, NotificationClick,
    NotificationStyle, NotificationToast, PigeonWorkspace, SqliteMailUiBackend, ThreadViewerWindow,
    WorkspaceMode, open_launch_window,
};
use support::{
    DesktopRecorder, Letter, Mailbox, click, eventually, ics_time, only_window, open_demo, prefer,
    start_notifications, windows_of,
};

struct App {
    mailbox: Mailbox,
    desktop: Arc<DesktopRecorder>,
    _backend: Arc<SqliteMailUiBackend>,
}

/// The app in a background check, with toasts.
fn start(mailbox: Mailbox, cx: &mut TestAppContext) -> App {
    let backend = mailbox.backend(cx);
    cx.update(|cx| cx.set_global(BackgroundQa));
    let desktop = start_notifications(backend.clone(), cx);
    prefer(cx, |it| it.notification_style = NotificationStyle::Toast);
    let shared = backend.clone();
    cx.update(|cx| open_launch_window(shared, LaunchOptions::default(), cx).detach());
    cx.run_until_parked();
    App {
        mailbox,
        desktop,
        _backend: backend,
    }
}

impl App {
    fn receive(&self, subject: &str) -> ThreadId {
        self.mailbox.deliver(Letter {
            subject,
            is_unread: true,
            sent_at: Utc::now() + chrono::Duration::seconds(1),
            ..Letter::default()
        })
    }
}

fn toast(cx: &mut TestAppContext) -> (Entity<NotificationToast>, VisualTestContext) {
    eventually(cx, "a toast", |cx| {
        windows_of::<NotificationToast>(cx).pop()
    });
    only_window::<NotificationToast>(cx)
}

#[gpui::test]
fn new_mail_opens_a_toast_that_leads_to_the_conversation(cx: &mut TestAppContext) {
    let app = start(Mailbox::open(), cx);
    let active = cx.update(|cx| cx.active_window());
    let thread = app.receive("News");
    let (view, mut window) = toast(cx);
    assert!(
        app.desktop.take_delivered().is_empty(),
        "only one of the two"
    );
    assert_eq!(
        cx.update(|cx| cx.active_window()),
        active,
        "the focus stays"
    );
    let subject = view.read_with(cx, |it, _| it.notification().subtitle().to_string());
    assert_eq!(subject, "News");

    click(&mut window, "notification-toast");
    assert!(windows_of::<NotificationToast>(cx).is_empty());
    let (viewer, _) = only_window::<ThreadViewerWindow>(cx);
    assert_eq!(viewer.read_with(cx, |it, _| it.thread_id()), thread);

    prefer(cx, |it| {
        it.notification_click = NotificationClick::MainWindow
    });
    let second = app.receive("More news");
    let (_, mut window) = toast(cx);
    click(&mut window, "notification-toast");
    assert_eq!(windows_of::<ThreadViewerWindow>(cx).len(), 1);
    let (workspace, _) = only_window::<PigeonWorkspace>(cx);
    let shown = workspace.read_with(cx, |it, _| it.selected_thread_id());
    assert_eq!(shown, Some(second));
}

#[gpui::test]
fn a_click_in_a_stack_opens_that_conversation_and_keeps_the_other_toasts(cx: &mut TestAppContext) {
    let app = start(Mailbox::open(), cx);
    let subjects = ["First", "Second", "Third"];
    let threads = subjects.map(|subject| app.receive(subject));
    let toasts = eventually(cx, "three toasts", |cx| {
        Some(windows_of::<NotificationToast>(cx)).filter(|toasts| toasts.len() == 3)
    });
    let subject_of = |toast: &WindowHandle<NotificationToast>, cx: &mut TestAppContext| {
        let read = toast.read_with(cx, |it, _| it.notification().subtitle().to_string());
        read.expect("an open toast")
    };
    let second = toasts
        .iter()
        .find(|toast| subject_of(toast, cx) == "Second")
        .expect("a toast for the second mail");
    let mut window = VisualTestContext::from_window((*second).into(), cx);
    click(&mut window, "notification-toast");

    let (viewer, _) = only_window::<ThreadViewerWindow>(cx);
    assert_eq!(viewer.read_with(cx, |it, _| it.thread_id()), threads[1]);
    let mut left: Vec<_> = windows_of::<NotificationToast>(cx)
        .iter()
        .map(|toast| subject_of(toast, cx))
        .collect();
    left.sort();
    assert_eq!(left, ["First", "Third"]);
}

#[gpui::test]
fn a_reminder_leads_to_its_event(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let calendar = mailbox.add_calendar();
    let _app = start(mailbox, cx);
    let start_at = Utc::now() + chrono::Duration::minutes(5);
    let lines = [
        format!("DTSTART:{}", ics_time(start_at)),
        format!(
            "DTEND:{}",
            ics_time(start_at + chrono::Duration::minutes(30))
        ),
    ];
    let event = _app.mailbox.add_event(calendar, "Standup", &lines);
    let (view, mut window) = toast(cx);
    let is_reminder = view.read_with(cx, |it, _| {
        matches!(
            it.notification(),
            DesktopNotification::UpcomingMeeting { .. }
        )
    });
    assert!(is_reminder);
    click(&mut window, "notification-toast");
    let (viewer, _) = only_window::<EventViewerWindow>(cx);
    let shown = viewer.read_with(cx, |it, cx| it.details().read(cx).event().event_id);
    assert_eq!(shown, event);
}

#[gpui::test]
fn a_toast_leaves_on_its_own_unless_the_pointer_rests_on_it(cx: &mut TestAppContext) {
    let app = start(Mailbox::open(), cx);
    app.receive("First");
    toast(cx);
    let wait = |seconds: u64, cx: &mut TestAppContext| {
        cx.executor().advance_clock(Duration::from_secs(seconds));
        cx.run_until_parked();
    };
    let is_open = |cx: &mut TestAppContext| !windows_of::<NotificationToast>(cx).is_empty();
    wait(4, cx);
    let (_, mut window) = toast(cx);
    let card = window.debug_bounds("notification-toast").expect("a card");
    window.simulate_mouse_move(card.center(), None, gpui::Modifiers::none());
    wait(30, cx);
    assert!(is_open(cx), "someone reads it");
    let outside = card.bottom_right() + gpui::point(px(20.0), px(20.0));
    window.simulate_mouse_move(outside, None, gpui::Modifiers::none());
    wait(3, cx);
    assert!(!is_open(cx));

    app.receive("Second");
    let (_, mut window) = toast(cx);
    click(&mut window, "notification-toast-close");
    assert!(!is_open(cx));
    assert!(windows_of::<ThreadViewerWindow>(cx).is_empty());
}

#[gpui::test]
fn the_style_decides_who_shows_a_notification(cx: &mut TestAppContext) {
    let app = start(Mailbox::open(), cx);
    let toasts_in_place_of_banners = usize::from(cfg!(target_os = "windows"));
    for (style, toasts, banners) in [
        (
            NotificationStyle::NotificationCenter,
            toasts_in_place_of_banners,
            1,
        ),
        (NotificationStyle::Both, 1, 1),
        (NotificationStyle::Toast, 1, 0),
    ] {
        prefer(cx, |it| it.notification_style = style);
        app.receive("News");
        let (open, delivered) = eventually(cx, "a notification", |cx| {
            let shown = (
                windows_of::<NotificationToast>(cx),
                app.desktop.take_delivered(),
            );
            (!shown.0.is_empty() || !shown.1.is_empty()).then_some(shown)
        });
        assert_eq!(open.len(), toasts, "{style:?}");
        assert_eq!(delivered.len(), banners, "{style:?}");
        for toast in open {
            toast
                .update(cx, |_, window, _| window.remove_window())
                .expect("close the toast");
        }
    }
}

/// Stands in for a Linux desktop without `notify-send`.
struct NoService;

impl NotificationSink for NoService {
    fn deliver(&self, _: &DesktopNotification, _: bool) -> Result<(), String> {
        Err("no service".to_string())
    }
}

#[gpui::test]
fn what_the_system_cannot_show_appears_as_a_toast(cx: &mut TestAppContext) {
    let app = start(Mailbox::open(), cx);
    cx.update(|cx| NotificationHost::configure(Arc::new(NoService), cx));
    prefer(cx, |it| {
        it.notification_style = NotificationStyle::NotificationCenter
    });
    app.receive("News");
    toast(cx);
    assert_eq!(windows_of::<NotificationToast>(cx).len(), 1);
}

#[gpui::test]
fn toasts_of_a_window_sit_in_its_bottom_right_corner(cx: &mut TestAppContext) {
    let (_, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Mail, cx);
    cx.simulate_keystrokes("s");
    cx.run_until_parked();
    let window = cx.update(|window, _| window.viewport_size());
    let stack = cx.debug_bounds("toast-stack").expect("a toast");
    assert_eq!(window.width - stack.right(), px(16.0));
    assert_eq!(window.height - stack.bottom(), px(16.0));
}
