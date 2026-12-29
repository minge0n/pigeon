//! What happens to the main window when a notification brings someone to Pigeon, and when they
//! leave again. A recording desktop stands in for macOS.

mod support;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gpui::{
    AnyWindowHandle, SystemNotificationResponse, TestAppContext, VisualTestContext, Window,
};
use pigeon_core::model::{CalendarId, EventId};
use pigeon_ui::actions::ShowMainWindow;
use pigeon_ui::{
    CameFrom, ComposerWindow, Desktop, DesktopHost, EventViewerWindow, LaunchOptions,
    NotificationStyle, NotificationToast, PigeonWorkspace, SqliteMailUiBackend, ThreadViewerWindow,
    open_launch_window, reopen_main_window,
};
use support::{
    DesktopRecorder, Letter, Mailbox, click, eventually, front, ics_time, only_window, prefer,
    start_notifications, windows_of,
};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    KeptBack(AnyWindowHandle, CameFrom),
    WentBack(Option<AnyWindowHandle>, CameFrom),
}

struct FakeDesktop {
    came_from: Cell<Option<CameFrom>>,
    steps: RefCell<Vec<Step>>,
}

impl Desktop for FakeDesktop {
    fn came_from(&self) -> Option<CameFrom> {
        self.came_from.get()
    }

    fn keep_back(&self, main_window: &Window, came_from: CameFrom) {
        let step = Step::KeptBack(main_window.window_handle(), came_from);
        self.steps.borrow_mut().push(step);
    }

    fn go_back(&self, main_window: Option<&Window>, came_from: CameFrom) {
        let main_window = main_window.map(Window::window_handle);
        let step = Step::WentBack(main_window, came_from);
        self.steps.borrow_mut().push(step);
    }
}

#[derive(Debug, Clone, Copy)]
enum About {
    Mail,
    Reminder,
}

#[derive(Debug, Clone, Copy)]
enum Shown {
    AsToast,
    AsBanner,
}

/// Windows has no banners to click. Pigeon shows a toast there instead.
const EVERY_CLICK: &[(About, Shown)] = &[
    (About::Mail, Shown::AsToast),
    #[cfg(not(target_os = "windows"))]
    (About::Mail, Shown::AsBanner),
    (About::Reminder, Shown::AsToast),
    #[cfg(not(target_os = "windows"))]
    (About::Reminder, Shown::AsBanner),
];

struct App {
    mailbox: Mailbox,
    calendar: CalendarId,
    recorder: Arc<DesktopRecorder>,
    desktop: Rc<FakeDesktop>,
    _backend: Arc<SqliteMailUiBackend>,
}

impl App {
    fn start(came_from: Option<CameFrom>, cx: &mut TestAppContext) -> Self {
        let mailbox = Mailbox::open();
        let calendar = mailbox.add_calendar();
        let backend = mailbox.backend(cx);
        let recorder = start_notifications(backend.clone(), cx);
        let desktop = Rc::new(FakeDesktop {
            came_from: Cell::new(came_from),
            steps: RefCell::default(),
        });
        let shared = backend.clone();
        cx.update(|cx| {
            DesktopHost::configure(desktop.clone(), cx);
            open_launch_window(shared, LaunchOptions::default(), cx).detach();
        });
        cx.run_until_parked();
        Self {
            mailbox,
            calendar,
            recorder,
            desktop,
            _backend: backend,
        }
    }

    /// Notifies someone who works in another app, and clicks it.
    fn click_notification(&self, about: About, shown: Shown, cx: &mut TestAppContext) {
        if let Some(window) = cx.update(|cx| cx.active_window()) {
            VisualTestContext::from_window(window, cx).deactivate_window();
        }
        let style = match shown {
            Shown::AsToast => NotificationStyle::Toast,
            Shown::AsBanner => NotificationStyle::NotificationCenter,
        };
        prefer(cx, |it| it.notification_style = style);
        match about {
            About::Mail => {
                self.mailbox.deliver(Letter {
                    subject: "News",
                    is_unread: true,
                    sent_at: Utc::now() + chrono::Duration::seconds(1),
                    ..Letter::default()
                });
            }
            About::Reminder => {
                let start = Utc::now() + chrono::Duration::minutes(5);
                let end = start + chrono::Duration::minutes(30);
                let lines = [
                    format!("DTSTART:{}", ics_time(start)),
                    format!("DTEND:{}", ics_time(end)),
                ];
                let uid = EventId::new_v7().to_string();
                self.mailbox.add_event(self.calendar, &uid, &lines);
            }
        }
        match shown {
            Shown::AsToast => {
                eventually(cx, "a toast", |cx| {
                    windows_of::<NotificationToast>(cx).pop()
                });
                let (_, mut toast) = only_window::<NotificationToast>(cx);
                click(&mut toast, "notification-toast");
            }
            Shown::AsBanner => {
                let banner = self.recorder.wait_for(1, cx).remove(0);
                click_banner(banner.tag(), cx);
            }
        }
        cx.run_until_parked();
    }

    fn times_back(&self) -> usize {
        let steps = self.desktop.steps.borrow();
        let back = steps
            .iter()
            .filter(|step| matches!(step, Step::WentBack(..)));
        back.count()
    }

    fn last_step(&self) -> Option<Step> {
        self.desktop.steps.borrow().last().copied()
    }
}

fn click_banner(tag: &str, cx: &mut TestAppContext) {
    cx.simulate_system_notification_response(SystemNotificationResponse {
        tag: tag.to_string().into(),
        action_id: None,
    });
    cx.run_until_parked();
}

fn main_window(cx: &mut TestAppContext) -> Option<AnyWindowHandle> {
    windows_of::<PigeonWorkspace>(cx).pop().map(Into::into)
}

fn close_main_window(cx: &mut TestAppContext) {
    let window = main_window(cx).expect("the main window is open");
    window
        .update(cx, |_, window, _| window.remove_window())
        .expect("the main window is open");
}

fn viewers(cx: &mut TestAppContext) -> Vec<AnyWindowHandle> {
    let threads = windows_of::<ThreadViewerWindow>(cx).into_iter();
    let threads: Vec<AnyWindowHandle> = threads.map(Into::into).collect();
    let events = windows_of::<EventViewerWindow>(cx).into_iter();
    threads.into_iter().chain(events.map(Into::into)).collect()
}

fn active(cx: &mut TestAppContext) -> Option<AnyWindowHandle> {
    cx.run_until_parked();
    cx.update(|cx| cx.active_window())
}

#[gpui::test]
fn a_viewer_opens_and_closes_without_a_closed_main_window(cx: &mut TestAppContext) {
    let app = App::start(Some(CameFrom::OtherApp), cx);
    close_main_window(cx);
    for (count, (about, shown)) in EVERY_CLICK.iter().copied().enumerate() {
        app.click_notification(about, shown, cx);
        assert_eq!(viewers(cx).len(), 1, "{about:?} {shown:?}");
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        let mut viewer = front(cx);
        viewer.simulate_keystrokes("secondary-w");
        viewer.deactivate_window();
        assert!(cx.update(|cx| cx.windows().is_empty()));
        let back = Step::WentBack(None, CameFrom::OtherApp);
        assert_eq!(app.last_step(), Some(back));
        assert_eq!(app.times_back(), count + 1);
    }
}

#[gpui::test]
fn the_other_app_is_in_front_before_the_viewer_goes_away(cx: &mut TestAppContext) {
    let app = App::start(Some(CameFrom::OtherApp), cx);
    let main = main_window(cx).expect("the main window is open");
    let mut closed = 0;
    let mut check =
        |how, about, close: &dyn Fn(&mut VisualTestContext), cx: &mut TestAppContext| {
            app.click_notification(about, Shown::AsToast, cx);
            let kept_back = Step::KeptBack(main, CameFrom::OtherApp);
            assert_eq!(app.last_step(), Some(kept_back));
            assert_ne!(active(cx), Some(main));

            let mut viewer = front(cx);
            close(&mut viewer);
            viewer.run_until_parked();
            closed += 1;
            let back = Step::WentBack(Some(main), CameFrom::OtherApp);
            assert_eq!(app.last_step(), Some(back), "{about:?} {how}");
            assert_eq!(app.times_back(), closed);
            assert_eq!(viewers(cx).len(), 1, "Pigeon is still in front");
            viewer.simulate_keystrokes("secondary-w");
            assert_eq!(viewers(cx).len(), 1, "it waits, also when asked again");

            viewer.deactivate_window();
            assert!(viewers(cx).is_empty());
            assert_eq!(app.times_back(), closed);
            assert_eq!(active(cx), None);
            assert_eq!(main_window(cx), Some(main));
        };
    for keys in ["secondary-w", "escape", "#"] {
        check(
            keys,
            About::Mail,
            &|viewer| viewer.simulate_keystrokes(keys),
            cx,
        );
    }
    let close_button = |viewer: &mut VisualTestContext| {
        viewer.simulate_close();
    };
    check("close button", About::Mail, &close_button, cx);
    check("close button", About::Reminder, &close_button, cx);
    for keys in ["secondary-w", "escape", "secondary-backspace"] {
        let close = |viewer: &mut VisualTestContext| viewer.simulate_keystrokes(keys);
        check(keys, About::Reminder, &close, cx);
    }
}

#[gpui::test]
fn a_hidden_app_hides_again(cx: &mut TestAppContext) {
    let app = App::start(Some(CameFrom::HiddenPigeon), cx);
    let main = main_window(cx).expect("the main window is open");
    app.click_notification(About::Mail, Shown::AsToast, cx);
    let kept_back = Step::KeptBack(main, CameFrom::HiddenPigeon);
    assert_eq!(app.desktop.steps.borrow().first(), Some(&kept_back));

    app.desktop.came_from.set(Some(CameFrom::OtherApp));
    app.click_notification(About::Reminder, Shown::AsToast, cx);
    let opened = viewers(cx);
    assert_eq!(opened.len(), 2);
    for (viewer, came_from) in opened
        .into_iter()
        .zip([CameFrom::OtherApp, CameFrom::HiddenPigeon])
    {
        let mut viewer = VisualTestContext::from_window(viewer, cx);
        viewer.update(|window, _| window.activate_window());
        viewer.run_until_parked();
        if came_from == CameFrom::OtherApp {
            viewer.deactivate_window();
            viewer.update(|window, _| window.activate_window());
            viewer.run_until_parked();
        }
        viewer.simulate_keystrokes("secondary-w");
        let back = Step::WentBack(Some(main), came_from);
        assert_eq!(
            app.last_step(),
            Some(back),
            "it hides only with the last window"
        );
        viewer.deactivate_window();
    }
    assert!(viewers(cx).is_empty());
}

#[gpui::test]
fn a_reply_is_part_of_the_visit(cx: &mut TestAppContext) {
    let app = App::start(Some(CameFrom::OtherApp), cx);
    app.click_notification(About::Mail, Shown::AsToast, cx);
    let mut viewer = front(cx);
    viewer.simulate_keystrokes("r");
    let mut composer = front(cx);
    assert_eq!(windows_of::<ComposerWindow>(cx).len(), 1);

    viewer.update(|window, _| window.activate_window());
    viewer.run_until_parked();
    viewer.simulate_keystrokes("secondary-w");
    assert!(viewers(cx).is_empty());
    assert_eq!(app.times_back(), 0, "the reply is still open");

    composer.update(|window, _| window.activate_window());
    composer.run_until_parked();
    composer.simulate_keystrokes("secondary-w");
    assert_eq!(app.times_back(), 1);
    composer.deactivate_window();
    assert!(windows_of::<ComposerWindow>(cx).is_empty());
}

#[gpui::test]
fn a_viewer_left_open_does_not_hold_the_next_one(cx: &mut TestAppContext) {
    let app = App::start(Some(CameFrom::OtherApp), cx);
    app.click_notification(About::Mail, Shown::AsToast, cx);
    front(cx).deactivate_window();
    app.click_notification(About::Reminder, Shown::AsToast, cx);
    let mut reminder = front(cx);
    reminder.simulate_keystrokes("secondary-w");
    assert_eq!(app.times_back(), 1);
    reminder.deactivate_window();

    let mut mail = front(cx);
    mail.simulate_keystrokes("secondary-w");
    assert_eq!(app.times_back(), 2);
    mail.deactivate_window();
    assert!(viewers(cx).is_empty());
}

#[gpui::test]
fn someone_who_goes_to_the_main_window_stays_in_pigeon(cx: &mut TestAppContext) {
    let app = App::start(Some(CameFrom::OtherApp), cx);
    let main = main_window(cx).expect("the main window is open");
    let by_command = |viewer: &mut VisualTestContext| viewer.dispatch_action(ShowMainWindow);
    let by_hand = |viewer: &mut VisualTestContext| {
        main.update(viewer, |_, window, _| window.activate_window())
            .expect("the main window is open");
    };
    let ways: [&dyn Fn(&mut VisualTestContext); 2] = [&by_command, &by_hand];
    for go_to_main_window in ways {
        app.click_notification(About::Mail, Shown::AsToast, cx);
        let mut viewer = front(cx);
        go_to_main_window(&mut viewer);
        assert_eq!(active(cx), Some(main));

        let mut viewer = front(cx);
        viewer.simulate_keystrokes("secondary-w");
        assert!(viewers(cx).is_empty());
        assert_eq!(app.times_back(), 0);
    }
}

#[gpui::test]
fn someone_who_was_in_pigeon_stays_there(cx: &mut TestAppContext) {
    let app = App::start(None, cx);
    app.click_notification(About::Mail, Shown::AsToast, cx);
    front(cx).simulate_keystrokes("secondary-w");
    assert!(viewers(cx).is_empty());
    assert!(app.desktop.steps.borrow().is_empty());
}

#[gpui::test]
fn a_viewer_closes_even_when_the_other_app_stays_away(cx: &mut TestAppContext) {
    let app = App::start(Some(CameFrom::OtherApp), cx);
    app.click_notification(About::Mail, Shown::AsToast, cx);
    front(cx).simulate_keystrokes("secondary-w");
    assert_eq!(viewers(cx).len(), 1);
    cx.executor().advance_clock(Duration::from_secs(1));
    assert!(viewers(cx).is_empty());
}

#[gpui::test]
fn only_the_dock_reopens_the_main_window(cx: &mut TestAppContext) {
    let app = App::start(Some(CameFrom::OtherApp), cx);
    close_main_window(cx);
    let pass = |cx: &mut TestAppContext, seconds| {
        cx.executor().advance_clock(Duration::from_secs(seconds));
        cx.run_until_parked();
    };
    cx.update(reopen_main_window);
    app.click_notification(About::Mail, Shown::AsBanner, cx);
    pass(cx, 5);
    assert!(main_window(cx).is_none(), "macOS asked before the click");
    cx.update(reopen_main_window);
    assert!(main_window(cx).is_none(), "nothing before the wait");
    pass(cx, 1);
    assert!(main_window(cx).is_some(), "a click in the Dock");

    close_main_window(cx);
    app.click_notification(About::Reminder, Shown::AsBanner, cx);
    cx.update(reopen_main_window);
    cx.executor().advance_clock(Duration::from_millis(400));
    assert!(main_window(cx).is_none(), "macOS asked after the click");
}

#[gpui::test]
fn the_dock_brings_the_main_window_back_at_once_when_there_are_no_banners(cx: &mut TestAppContext) {
    let _app = App::start(None, cx);
    let main = main_window(cx).expect("the main window is open");
    for (style, is_at_once) in [
        (NotificationStyle::Toast, true),
        (NotificationStyle::NotificationCenter, false),
        (NotificationStyle::Both, false),
    ] {
        prefer(cx, |it| it.notification_style = style);
        VisualTestContext::from_window(main, cx).deactivate_window();
        cx.update(reopen_main_window);
        assert_eq!(active(cx) == Some(main), is_at_once, "{style:?}");
        cx.executor().advance_clock(Duration::from_secs(1));
        assert_eq!(active(cx), Some(main), "{style:?}");
    }
}
