//! Opens a real toast while Pigeon is hidden, as it is after its main window closes. Only AppKit
//! decides whether that brings the hidden windows back, and it needs the main thread, so this
//! target has no test harness. Nothing shows on the screen: the main window is fully transparent,
//! and the toast closes before it is drawn.

#[cfg(target_os = "macos")]
mod support;

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use chrono::Utc;
    use gpui::{ActivationPolicy, Application, AsyncApp, WindowHandle};
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2_app_kit::{NSApplication, NSWindow};
    use pigeon_ui::notifications::{
        DesktopNotification, NotificationHost, NotificationManager, NotificationSink,
    };
    use pigeon_ui::{
        BackgroundQa, LaunchOptions, NotificationToast, SqliteMailUiBackend, TokioRuntime,
        open_launch_window,
    };

    use super::support::{Letter, Mailbox};

    struct Silent;

    impl NotificationSink for Silent {
        fn deliver(&self, _: &DesktopNotification, _: bool) -> Result<(), String> {
            Ok(())
        }

        fn set_dock_badge(&self, _: Option<&str>) {}
    }

    pub fn run() {
        let platform = gpui_platform::current_platform(false);
        platform.set_activation_policy(ActivationPolicy::Accessory);
        let app = Application::with_platform(platform).with_assets(noon::NoonAssetSource);
        app.run(|cx| {
            cx.spawn(async move |cx| {
                a_toast_leaves_a_hidden_main_window_hidden(cx).await;
                println!("hidden_app_toast: a toast leaves a hidden main window hidden");
                std::process::exit(0);
            })
            .detach();
        });
    }

    async fn eventually<T>(
        cx: &mut AsyncApp,
        what: &str,
        mut check: impl FnMut(&mut AsyncApp) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(value) = check(cx) {
                return value;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            let pause = Duration::from_millis(5);
            cx.background_executor().timer(pause).await;
        }
    }

    fn open_toast(cx: &mut AsyncApp) -> Option<WindowHandle<NotificationToast>> {
        let windows = cx.update(|cx| cx.windows());
        windows.into_iter().find_map(|window| window.downcast())
    }

    fn close(toast: WindowHandle<NotificationToast>, cx: &mut AsyncApp) {
        toast
            .update(cx, |_, window, _| window.remove_window())
            .expect("close the toast");
    }

    fn receive_mail(mailbox: &Mailbox) {
        mailbox.deliver(Letter {
            subject: "News",
            is_unread: true,
            sent_at: Utc::now() + chrono::Duration::seconds(1),
            ..Letter::default()
        });
    }

    async fn a_toast_leaves_a_hidden_main_window_hidden(cx: &mut AsyncApp) {
        let main_thread = MainThreadMarker::new().expect("GPUI runs on the main thread");
        let app = NSApplication::sharedApplication(main_thread);
        let mailbox = Mailbox::open();
        cx.update(|cx| {
            pigeon_ui::register_ui(cx).expect("register Pigeon UI");
            cx.set_global(BackgroundQa);
            let runtime = cx.global::<TokioRuntime>().handle();
            let backend = Arc::new(SqliteMailUiBackend::new(mailbox.store.clone(), runtime));
            NotificationHost::configure(Arc::new(Silent), cx);
            NotificationManager::start(backend.clone(), cx);
            open_launch_window(backend, LaunchOptions::default(), cx)
        })
        .await
        .expect("open the main window");

        let main_window: Retained<NSWindow> = app.windows().firstObject().expect("the main window");
        main_window.setAlphaValue(0.0);
        main_window.setIgnoresMouseEvents(true);
        main_window.orderFrontRegardless();
        app.hide(None);
        eventually(cx, "Pigeon to hide", |_| {
            (app.isHidden() && !main_window.isVisible()).then_some(())
        })
        .await;

        let visible_windows = || app.windows().iter().filter(|it| it.isVisible()).count();
        receive_mail(&mailbox);
        let toast = eventually(cx, "a toast", open_toast).await;
        assert_eq!(visible_windows(), 0, "a background check shows nothing");
        close(toast, cx);

        cx.update(|cx| cx.remove_global::<BackgroundQa>());
        receive_mail(&mailbox);
        let toast = eventually(cx, "a toast", open_toast).await;
        let visible = visible_windows();
        let is_hidden = app.isHidden();
        let is_main_window_back = main_window.isVisible();
        close(toast, cx);

        assert!(!is_main_window_back, "the toast brought the main window up");
        assert!(is_hidden, "the toast brought Pigeon back");
        assert_eq!(visible, 1, "only the toast shows");
        assert!(!app.isActive());
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}

/// Answers `cargo nextest`, which lists the tests of a target before it runs them.
#[cfg(target_os = "macos")]
fn main() {
    let asks = |flag: &str| std::env::args().any(|argument| argument == flag);
    if asks("--list") {
        if !asks("--ignored") {
            println!("a_toast_leaves_a_hidden_main_window_hidden: test");
        }
        return;
    }
    macos::run();
}
