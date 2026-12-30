//! Notifications in the bottom right corner of the screen, and toasts in the same corner of a
//! window.

mod support;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gpui::{Entity, TestAppContext, VisualTestContext, WindowHandle, px};
use pigeon_core::model::{DirtyEvent, SystemRole, ThreadId};
use pigeon_ui::notifications::{DesktopNotification, NotificationHost, NotificationSink};
use pigeon_ui::{
    BackgroundQa, EventViewerWindow, InMemoryDemoBackend, LaunchOptions, MailUiBackend, MarkAsRead,
    NotificationClick, NotificationStyle, NotificationToast, PigeonWorkspace, SqliteMailUiBackend,
    ThreadViewerWindow, WorkspaceMode, open_launch_window,
};
use support::{
    DesktopRecorder, Letter, Mailbox, click, eventually, ics_time, only_window, open_demo, prefer,
    start_notifications, windows_of,
};

struct App {
    mailbox: Mailbox,
    desktop: Arc<DesktopRecorder>,
    backend: Arc<SqliteMailUiBackend>,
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
        backend,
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

fn shown_subjects(cx: &mut TestAppContext) -> Vec<String> {
    let toasts = windows_of::<NotificationToast>(cx).into_iter();
    let mut subjects: Vec<String> = toasts
        .filter_map(|toast| {
            let read = toast.read_with(cx, |it, _| it.notification().subtitle().to_string());
            read.ok()
        })
        .collect();
    subjects.sort();
    subjects
}

/// Whatever the user does with the mail, there is nothing left to tell about it.
#[gpui::test]
fn mail_that_was_seen_to_takes_its_notification_away(cx: &mut TestAppContext) {
    type Handle = fn(&SqliteMailUiBackend, ThreadId);
    let ways: [(&str, Handle); 5] = [
        ("read", |backend, thread| {
            backend.set_thread_unread(thread, false).expect("read");
        }),
        ("done", |backend, thread| {
            backend.set_thread_done(thread, true).expect("file");
        }),
        ("trashed", |backend, thread| {
            backend.trash_thread(thread).expect("trash");
        }),
        ("snoozed", |backend, thread| {
            let later = Utc::now() + chrono::Duration::days(1);
            backend.snooze_thread(thread, later).expect("snooze");
        }),
        ("deleted", |backend, thread| {
            backend.trash_thread(thread).expect("trash");
            backend.delete_thread_forever(thread).expect("delete");
        }),
    ];
    let mailbox = Mailbox::open();
    mailbox.folder(&["Trash"], Some(SystemRole::Trash));
    mailbox.folder(&["Archive"], Some(SystemRole::Archive));
    let app = start(mailbox, cx);
    prefer(cx, |it| it.notification_style = NotificationStyle::Both);
    let other = app.receive("Other");
    for (way, handle) in ways {
        let thread = app.receive(way);
        let expected = ["Other".to_string(), way.to_string()];
        eventually(cx, "both toasts", |cx| {
            let mut shown = shown_subjects(cx);
            shown.sort();
            let mut expected = expected.to_vec();
            expected.sort();
            (shown == expected).then_some(())
        });
        app.backend
            .set_thread_starred(thread, true)
            .expect("a change that says nothing");
        handle(&app.backend, thread);
        eventually(cx, way, |_| {
            app.desktop.retracted().contains(&thread).then_some(())
        });
        assert_eq!(shown_subjects(cx), ["Other"], "{way}");
        assert!(!app.desktop.retracted().contains(&other), "{way}");
    }
}

#[gpui::test]
fn opening_mail_takes_its_notification_away(cx: &mut TestAppContext) {
    let app = start(Mailbox::open(), cx);
    prefer(cx, |it| it.mark_as_read = MarkAsRead::WhenOpened);
    let mails = ["First", "Second"].map(|subject| (subject, app.receive(subject)));
    eventually(cx, "both toasts", |cx| {
        (shown_subjects(cx) == ["First", "Second"]).then_some(())
    });
    let (workspace, mut window) = only_window::<PigeonWorkspace>(cx);
    window.run_until_parked();
    let open = workspace.read_with(cx, |it, _| it.selected_thread_id());
    let closed = mails.iter().position(|(_, id)| Some(*id) != open);
    let closed = closed.expect("one that is not open");
    click(&mut window, &format!("thread-row-{}", mails[closed].1));
    eventually(cx, "its toast to go", |cx| {
        (shown_subjects(cx) == [mails[1 - closed].0]).then_some(())
    });
    assert!(app.desktop.retracted().contains(&mails[closed].1));
}

/// Notification Center still has what an earlier launch put there.
#[gpui::test]
fn mail_of_an_earlier_launch_is_taken_back_too(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let old = mailbox.deliver(Letter {
        subject: "Old",
        is_unread: true,
        ..Letter::default()
    });
    let app = start(mailbox, cx);
    assert!(app.desktop.retracted().is_empty(), "it is still unread");
    app.backend.set_thread_unread(old, false).expect("read");
    eventually(cx, "the retraction", |_| {
        app.desktop.retracted().contains(&old).then_some(())
    });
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

/// Mail that comes back from a snooze was often read before, so reading it changes nothing.
#[gpui::test]
fn opening_mail_that_was_read_takes_its_notification_back(cx: &mut TestAppContext) {
    let app = start(Mailbox::open(), cx);
    prefer(cx, |it| it.notification_style = NotificationStyle::Both);
    let read = |subject| Letter {
        subject,
        sent_at: Utc::now() - chrono::Duration::hours(3),
        ..Letter::default()
    };
    let back = app.mailbox.deliver(read("Back"));
    app.mailbox.deliver(Letter {
        sent_at: Utc::now() - chrono::Duration::hours(1),
        ..read("Newer")
    });
    let now = Utc::now();
    app.backend
        .snooze_thread(back, now + chrono::Duration::hours(1))
        .expect("snooze");
    let woken = app
        .mailbox
        .store
        .wake_due_snoozes(now + chrono::Duration::hours(2));
    let woken = woken.expect("wake");
    assert_eq!(woken, [back]);
    app.mailbox.store.publish_dirty(DirtyEvent::SnoozesEnded {
        account_id: app.mailbox.account_id,
        thread_ids: woken,
    });
    toast(cx);
    app.desktop.wait_for(1, cx);

    let (_, mut window) = only_window::<PigeonWorkspace>(cx);
    click(&mut window, &format!("thread-row-{back}"));
    eventually(cx, "the retraction", |_| {
        app.desktop.retracted().contains(&back).then_some(())
    });
    assert!(windows_of::<NotificationToast>(cx).is_empty());
}

/// Refuses every notification, but only after the test did something in the meantime.
struct SlowRefusal {
    started: std::sync::mpsc::Sender<()>,
    refuses: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl NotificationSink for SlowRefusal {
    fn deliver(&self, _: &DesktopNotification, _: bool) -> Result<(), String> {
        self.started.send(()).expect("the test waits");
        let refuses = self.refuses.lock().expect("one at a time");
        refuses.recv().expect("the test goes on");
        Err("no answer".to_string())
    }
}

/// The toast that stands in for a notification comes late, and the mail can be read by then.
#[gpui::test]
fn no_toast_stands_in_for_mail_that_was_read_meanwhile(cx: &mut TestAppContext) {
    let app = start(Mailbox::open(), cx);
    prefer(cx, |it| {
        it.notification_style = NotificationStyle::NotificationCenter
    });
    let (started, has_started) = std::sync::mpsc::channel();
    let (refuse, refuses) = std::sync::mpsc::channel();
    let sink = Arc::new(SlowRefusal {
        started,
        refuses: std::sync::Mutex::new(refuses),
    });
    cx.update(|cx| NotificationHost::configure(sink, cx));
    cx.executor().allow_parking();
    let read = app.receive("Read");
    app.receive("Unread");
    // Both alerts are on their way before the first one fails.
    let backend = app.backend.clone();
    std::thread::spawn(move || {
        has_started.recv().expect("the first alert");
        backend
            .set_thread_unread(read, false)
            .expect("mark as read");
        std::thread::sleep(Duration::from_millis(300));
        refuse.send(()).expect("refuse the first");
        has_started.recv().expect("the second alert");
        refuse.send(()).expect("refuse the second");
    });
    let subjects = |cx: &mut TestAppContext| -> Vec<String> {
        let toasts = windows_of::<NotificationToast>(cx);
        let subjects = toasts
            .iter()
            .map(|toast| toast.read_with(cx, |it, _| it.notification().subtitle().to_string()));
        subjects.collect::<Result<_, _>>().expect("open toasts")
    };
    eventually(cx, "the toast for the other mail", |cx| {
        subjects(cx).contains(&"Unread".to_string()).then_some(())
    });
    eventually(cx, "no toast for what was read", |cx| {
        (subjects(cx) == ["Unread"]).then_some(())
    });
}

/// The inbox is only read down to a limit, and this conversation lies below it.
#[gpui::test]
fn unread_mail_far_down_the_inbox_keeps_its_notification(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let days_ago = |days| Utc::now() - chrono::Duration::days(days);
    let [starred, read] = ["Starred", "Read"].map(|subject| {
        mailbox.deliver(Letter {
            subject,
            is_unread: true,
            sent_at: days_ago(3),
            ..Letter::default()
        })
    });
    let newer = (0..505).map(|_| Letter {
        sent_at: days_ago(1),
        ..Letter::default()
    });
    mailbox.deliver_all(mailbox.inbox, newer.collect());
    let backend = mailbox.backend(cx);
    let desktop = start_notifications(backend.clone(), cx);
    backend.set_thread_starred(starred, true).expect("star");
    backend.set_thread_unread(read, false).expect("read");
    eventually(cx, "the retraction", |_| {
        desktop.retracted().contains(&read).then_some(())
    });
    assert!(!desktop.retracted().contains(&starred));
}
