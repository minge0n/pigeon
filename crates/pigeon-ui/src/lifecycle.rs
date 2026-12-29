use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{App, Context, Global, QuitMode, Task, Window, WindowHandle};
use pigeon_connector::coordinator::PowerFocusState;

use crate::alert_window::{AlertButton, AlertContent, AlertWindow};
use crate::bridge::MailUiBackend;
use crate::visit;
use crate::windows::{bring_forward, open_alert_window, show_main_window};

/// A send that takes no longer than this ends without a word.
const QUIT_NOTICE_DELAY: Duration = Duration::from_millis(700);
/// How long a window that replaces the last one may take to open.
const REPLACEMENT_TIME: Duration = Duration::from_millis(300);

/// Tells the accounts how eagerly to sync: fast while Pigeon is in front, slow behind other apps,
/// and least on a Mac that saves power or sleeps.
struct PowerFocus {
    backend: Arc<dyn MailUiBackend>,
    is_saving_power: bool,
    is_asleep: bool,
    reported: PowerFocusState,
}

impl Global for PowerFocus {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerChange {
    WillSleep,
    DidWake,
    LowPowerMode(bool),
}

impl PowerFocus {
    fn state(&self, is_active: bool) -> PowerFocusState {
        if self.is_asleep {
            PowerFocusState::BatteryLowPower
        } else if is_active {
            PowerFocusState::Focused
        } else if self.is_saving_power {
            PowerFocusState::BatteryLowPower
        } else {
            PowerFocusState::BackgroundAc
        }
    }
}

pub fn track_power_focus(backend: Arc<dyn MailUiBackend>, is_low_power_mode: bool, cx: &mut App) {
    cx.set_global(PowerFocus {
        backend,
        is_saving_power: is_low_power_mode,
        is_asleep: false,
        // Accounts start out this way.
        reported: PowerFocusState::Focused,
    });
}

fn report_power_focus(cx: &mut App) {
    if !cx.has_global::<PowerFocus>() {
        return;
    }
    let is_active = cx.active_window().is_some();
    let focus = cx.global_mut::<PowerFocus>();
    let state = focus.state(is_active);
    if state != focus.reported {
        focus.reported = state;
        focus.backend.set_power_focus(state);
    }
}

pub fn on_power_change(change: PowerChange, cx: &mut App) {
    if !cx.has_global::<PowerFocus>() {
        return;
    }
    let focus = cx.global_mut::<PowerFocus>();
    match change {
        PowerChange::WillSleep => focus.is_asleep = true,
        PowerChange::DidWake => {
            focus.is_asleep = false;
            focus.backend.notify_system_wake();
        }
        PowerChange::LowPowerMode(is_on) => focus.is_saving_power = is_on,
    }
    report_power_focus(cx);
}

/// Follows a window of the app. Moving from one of them to another is not leaving the app.
pub(crate) fn follow_activation<T: 'static>(window: &mut Window, cx: &mut Context<T>) {
    cx.observe_window_activation(window, |_, window, cx| {
        visit::on_activation_change(window, cx);
        cx.defer(report_power_focus);
    })
    .detach();
}

/// Ends the process. Everything unsaved must be stored by then.
pub type ExitHook = Rc<dyn Fn(&mut App)>;

/// Keeps the app open while mail is on its way to the server.
struct QuitGate {
    backend: Arc<dyn MailUiBackend>,
    exit: ExitHook,
    /// The user has seen that mail is unsent, or nothing is.
    may_exit: bool,
    waiting: Option<Task<()>>,
    notice: Option<WindowHandle<AlertWindow>>,
}

impl Global for QuitGate {}

/// Makes Quit wait for mail that is being sent. When macOS itself ends the app, for a log out for
/// example, there is only time for a short last attempt.
pub fn guard_quit(backend: Arc<dyn MailUiBackend>, exit: ExitHook, cx: &mut App) {
    cx.set_global(QuitGate {
        backend,
        exit,
        may_exit: false,
        waiting: None,
        notice: None,
    });
    cx.on_app_quit(|cx| {
        let gate = cx.global::<QuitGate>();
        let backend = gate.backend.clone();
        let may_exit = gate.may_exit;
        async move {
            if may_exit || !backend.has_pending_or_active_sends() {
                return;
            }
            match backend.flush_all_holds_on_quit() {
                Ok(flushed) => tracing::info!(flushed, "sent held mail before quitting"),
                Err(err) => tracing::warn!(error = %err, "could not send held mail on quit"),
            }
        }
    })
    .detach();
}

fn messages(count: usize) -> String {
    if count == 1 {
        "1 message".to_string()
    } else {
        format!("{count} messages")
    }
}

/// Hides Pigeon when its main window closes on macOS, where the Dock brings it back. Returns whether
/// it did. Nothing brings a hidden app back on other systems, so the window has to close there.
pub(crate) fn hide_instead_of_closing(cx: &App) -> bool {
    let has_dock = cx.platform_info().is_mac();
    if has_dock {
        cx.hide();
    }
    has_dock
}

/// Runs the Close Window command of the main window.
pub(crate) fn close_main_window(window: &mut Window, cx: &App) {
    if !hide_instead_of_closing(cx) {
        window.remove_window();
    }
}

/// Quits where nothing brings an app without windows back. GPUI does that too soon by itself: a
/// window that replaces the last one is not there yet when that one closes.
pub(crate) fn quit_after_last_window(cx: &mut App) {
    if cx.platform_info().is_mac() {
        return;
    }
    cx.set_quit_mode(QuitMode::Explicit);
    cx.on_window_closed(|cx, _| {
        cx.spawn(async move |cx| {
            cx.background_executor().timer(REPLACEMENT_TIME).await;
            cx.update(|cx| {
                if cx.windows().is_empty() {
                    request_quit(cx);
                }
            });
        })
        .detach();
    })
    .detach();
}

/// Quits once no message is on its way. Asks when mail has to wait for its server, because it is
/// then only sent the next time the app opens.
pub fn request_quit(cx: &mut App) {
    if !cx.has_global::<QuitGate>() {
        cx.quit();
        return;
    }
    let gate = cx.global::<QuitGate>();
    let backend = gate.backend.clone();
    if gate.waiting.is_some() {
        let notice = gate.notice;
        if let Some(notice) = notice {
            notice
                .update(cx, |_, window, cx| bring_forward(window, cx))
                .ok();
        }
        return;
    }
    if !backend.has_pending_or_active_sends() && backend.unsent_message_count() == 0 {
        exit(cx);
        return;
    }

    let waiting = cx.spawn(async move |cx| {
        let sender = backend.clone();
        let mut sending = cx
            .background_executor()
            .spawn(async move { sender.finish_sending().await });
        let quick = cx.background_executor().timer(QUIT_NOTICE_DELAY);
        let is_slow = matches!(
            futures::future::select(&mut sending, Box::pin(quick)).await,
            futures::future::Either::Right(_)
        );
        if is_slow {
            show_notice(sending_notice(), cx).await;
            sending.await;
        }

        let unsent = cx
            .background_executor()
            .spawn(async move { backend.unsent_message_count() })
            .await;
        if unsent == 0 {
            cx.update(exit);
        } else {
            show_notice(unsent_notice(unsent), cx).await;
        }
    });
    cx.global_mut::<QuitGate>().waiting = Some(waiting);
}

async fn show_notice(content: AlertContent, cx: &mut gpui::AsyncApp) {
    let notice = cx.update(|cx| cx.global::<QuitGate>().notice);
    if let Some(notice) = notice {
        let updated = notice.update(cx, |alert, _, cx| alert.set_content(content.clone(), cx));
        if updated.is_ok() {
            return;
        }
    }
    let opened = cx.update(|cx| open_alert_window(content, cx));
    match opened.await {
        Ok(notice) => cx.update(|cx| cx.global_mut::<QuitGate>().notice = Some(notice)),
        Err(err) => tracing::error!(error = %err, "could not say why Pigeon is still open"),
    }
}

fn sending_notice() -> AlertContent {
    AlertContent {
        title: "Sending your mail…".into(),
        message: "Pigeon will quit when your messages are sent.".into(),
        detail: None,
        is_busy: true,
        buttons: vec![stay_button(), leave_button("Quit Now")],
    }
}

fn unsent_notice(unsent: usize) -> AlertContent {
    let (verb, pronoun) = if unsent == 1 {
        ("is", "it")
    } else {
        ("are", "them")
    };
    AlertContent {
        title: format!("{} {verb} not sent yet", messages(unsent)).into(),
        message: format!(
            "Pigeon can't reach the mail server. It will send {pronoun} the next time you open \
             Pigeon."
        )
        .into(),
        detail: None,
        is_busy: false,
        buttons: vec![stay_button(), leave_button("Quit Anyway")],
    }
}

fn stay_button() -> AlertButton {
    AlertButton::new("Keep Pigeon Open", |window, cx| {
        let gate = cx.global_mut::<QuitGate>();
        gate.waiting = None;
        gate.notice = None;
        if !cx.platform_info().is_mac() && cx.windows().len() == 1 {
            show_main_window(cx);
        }
        window.remove_window();
    })
}

fn leave_button(label: &'static str) -> AlertButton {
    AlertButton::new(label, |_, cx| exit(cx))
}

fn exit(cx: &mut App) {
    let gate = cx.global_mut::<QuitGate>();
    gate.may_exit = true;
    let exit = gate.exit.clone();
    exit(cx);
}
