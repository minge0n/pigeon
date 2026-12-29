use std::path::Path;
use std::sync::Arc;

use gpui::{
    AnyWindowHandle, App, Bounds, Context, DisplayId, Global, Pixels, PlatformDisplay,
    SharedString, Size, Task, TitlebarOptions, Window, WindowBounds, WindowHandle, WindowOptions,
    point, prelude::*, px, size,
};
use pigeon_core::model::{Account, AccountId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::LaunchOptions;
use crate::alert_window::{AlertContent, AlertWindow};
use crate::bridge::MailUiBackend;
use crate::chrome::{TOOLBAR_HEIGHT, traffic_light_position};
use crate::env_file::PigeonEnv;
use crate::event_viewer::{find_occurrence, open_event_viewer};
use crate::notifications::NotificationTarget;
use crate::onboarding::OnboardingWindow;
use crate::preferences::{NotificationClick, Preferences};
use crate::recovery_window::{RecoveryWindow, RetryLaunch, StartupFailure};
use crate::secondary_windows::close_secondary_windows;
use crate::settings::{SettingsTab, SettingsWindow};
use crate::theme::follow_system_appearance;
use crate::thread_viewer::open_thread_viewer;
use crate::visit;
use crate::workspace::PigeonWorkspace;

const MAIN_WINDOW_SIZE: Size<Pixels> = size(px(1440.0), px(900.0));
const MAIN_WINDOW_MIN_SIZE: Size<Pixels> = size(px(1040.0), px(600.0));
const ONBOARDING_WINDOW_SIZE: Size<Pixels> = size(px(540.0), px(640.0));
const SETTINGS_WINDOW_SIZE: Size<Pixels> = size(px(920.0), px(680.0));
const RECOVERY_WINDOW_SIZE: Size<Pixels> = size(px(720.0), px(720.0));
const RECOVERY_WINDOW_MIN_SIZE: Size<Pixels> = size(px(640.0), px(480.0));
const ALERT_WINDOW_SIZE: Size<Pixels> = size(px(560.0), px(268.0));
/// How far a new window sits from the one before it, so that none hides another.
const CASCADE_STEP: f32 = 24.0;
const CASCADE_LENGTH: usize = 8;
const MIN_REACHABLE_TOOLBAR_WIDTH: f32 = 160.0;
/// On macOS the toolbars take the place of the title bar.
const DRAWS_INTO_TITLE_BAR: bool = cfg!(target_os = "macos");
/// The name of the desktop entry, which gives the windows their icon on Linux.
const LINUX_APP_ID: &str = "pigeon";

/// Where a window was. The position is relative to its display.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedWindowBounds {
    pub display: Option<Uuid>,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub is_fullscreen: bool,
}

impl SavedWindowBounds {
    pub fn of(window: &Window, cx: &App) -> Self {
        let window_bounds = window.window_bounds();
        let bounds = window_bounds.get_bounds();
        Self {
            display: window.display(cx).and_then(|display| display.uuid().ok()),
            x: bounds.origin.x.into(),
            y: bounds.origin.y.into(),
            width: bounds.size.width.into(),
            height: bounds.size.height.into(),
            is_fullscreen: matches!(window_bounds, WindowBounds::Fullscreen(_)),
        }
    }

    /// `None` when the display is gone or the window would open where nobody can grab it.
    pub fn restore(&self, cx: &App) -> Option<(DisplayId, WindowBounds)> {
        let display = cx
            .displays()
            .into_iter()
            .find(|display| self.display.is_some() && display.uuid().ok() == self.display)?;
        let bounds = Bounds::new(
            point(px(self.x), px(self.y)),
            size(px(self.width), px(self.height)).max(&MAIN_WINDOW_MIN_SIZE),
        );
        if !is_reachable(bounds, display.as_ref()) {
            return None;
        }
        let bounds = if self.is_fullscreen {
            WindowBounds::Fullscreen(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        };
        Some((display.id(), bounds))
    }
}

/// A window can be moved while enough of its toolbar is on the screen.
fn is_reachable(bounds: Bounds<Pixels>, display: &dyn PlatformDisplay) -> bool {
    let toolbar = Bounds::new(bounds.origin, size(bounds.size.width, px(TOOLBAR_HEIGHT)));
    let visible = toolbar.intersect(&display.visible_bounds());
    visible.size.width >= px(MIN_REACHABLE_TOOLBAR_WIDTH)
        && visible.size.height >= px(TOOLBAR_HEIGHT / 2.0)
}

/// For checks that run while someone works on this Mac. Windows stay hidden, never take the focus,
/// and leave the saved window position alone.
pub struct BackgroundQa;

impl Global for BackgroundQa {}

/// Lets [`BackgroundQa`] show its windows on a secondary display, where a script takes pictures of
/// them. On a Mac with one display they stay hidden.
pub struct ScreenshotQa;

impl Global for ScreenshotQa {}

pub(crate) fn is_background_qa(cx: &App) -> bool {
    cx.has_global::<BackgroundQa>()
}

/// Shows a file in Finder, which comes to the front.
pub fn reveal_in_finder(path: &Path, cx: &App) {
    if !is_background_qa(cx) {
        cx.reveal_path(path);
    }
}

/// GPUI reports every macOS display at the origin, so only its ID tells the main one apart.
fn secondary_display(cx: &App) -> Option<DisplayId> {
    let main = cx.primary_display()?.id();
    cx.displays()
        .into_iter()
        .map(|display| display.id())
        .find(|display| *display != main)
}

pub fn activate_app(cx: &App) {
    if !is_background_qa(cx) {
        cx.activate(true);
    }
}

pub(crate) fn bring_forward(window: &Window, cx: &App) {
    if !is_background_qa(cx) {
        window.activate_window();
    }
}

pub(crate) fn window_options(
    title: impl Into<SharedString>,
    window_size: Size<Pixels>,
    is_resizable: bool,
    cx: &App,
) -> WindowOptions {
    let in_background = is_background_qa(cx);
    let display_id = in_background.then(|| secondary_display(cx)).flatten();
    let is_for_pictures = cx.has_global::<ScreenshotQa>() && display_id.is_some();
    WindowOptions {
        display_id,
        show: !in_background || is_for_pictures,
        focus: !in_background,
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            display_id,
            window_size,
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            appears_transparent: DRAWS_INTO_TITLE_BAR,
            traffic_light_position: DRAWS_INTO_TITLE_BAR.then(traffic_light_position),
        }),
        is_resizable,
        app_id: Some(LINUX_APP_ID.to_string()),
        ..WindowOptions::default()
    }
}

/// The options of a composer, editor or viewer window. Each one opens a little lower and further
/// right than the one before it.
pub(crate) fn secondary_window_options(
    title: impl Into<SharedString>,
    window_size: Size<Pixels>,
    min_size: Size<Pixels>,
    cx: &App,
) -> WindowOptions {
    let options = window_options(title, window_size, true, cx);
    let steps = cx.windows().len().saturating_sub(1) % CASCADE_LENGTH;
    let shift = px(steps as f32 * CASCADE_STEP);
    WindowOptions {
        window_min_size: Some(min_size),
        window_bounds: options.window_bounds.map(|bounds| {
            let mut bounds = bounds.get_bounds();
            bounds.origin += point(shift, shift);
            WindowBounds::Windowed(bounds)
        }),
        ..options
    }
}

type WorkspaceCommand =
    Box<dyn FnOnce(&mut PigeonWorkspace, &mut Window, &mut Context<PigeonWorkspace>)>;

/// Opens the main window again when something outside it needs it, and holds what has to happen
/// there until it is ready.
#[derive(Default)]
struct MainWindowHost {
    /// `None` until the mailbox is open.
    backend: Option<Arc<dyn MailUiBackend>>,
    is_opening: bool,
    waiting: Vec<WorkspaceCommand>,
}

impl Global for MainWindowHost {}

/// What was asked of the main window before it was open.
pub(crate) fn take_waiting_commands(cx: &mut App) -> Vec<WorkspaceCommand> {
    std::mem::take(&mut cx.default_global::<MainWindowHost>().waiting)
}

pub(crate) fn open_alert_window(
    content: AlertContent,
    cx: &mut App,
) -> Task<gpui::Result<WindowHandle<AlertWindow>>> {
    activate_app(cx);
    let window_options = WindowOptions {
        is_minimizable: false,
        ..window_options("Pigeon", ALERT_WINDOW_SIZE, false, cx)
    };
    cx.open_window(window_options, move |window, cx| {
        follow_system_appearance(window, cx);
        cx.new(|cx| AlertWindow::new(content, window, cx))
    })
}

/// Opens the advanced settings after a launch with `env` failed. `retry` launches again.
pub fn open_recovery_window(
    env: PigeonEnv,
    failure: StartupFailure,
    retry: RetryLaunch,
    cx: &mut App,
) -> Task<gpui::Result<WindowHandle<RecoveryWindow>>> {
    activate_app(cx);
    let window_options = WindowOptions {
        window_min_size: Some(RECOVERY_WINDOW_MIN_SIZE),
        ..window_options("Advanced Settings", RECOVERY_WINDOW_SIZE, true, cx)
    };
    cx.open_window(window_options, move |window, cx| {
        follow_system_appearance(window, cx);
        cx.new(|cx| RecoveryWindow::new(env, failure, retry, window, cx))
    })
}

pub fn open_main_window(
    backend: Arc<dyn MailUiBackend>,
    options: LaunchOptions,
    cx: &mut App,
) -> Task<gpui::Result<WindowHandle<PigeonWorkspace>>> {
    let mut window_options = WindowOptions {
        window_min_size: Some(MAIN_WINDOW_MIN_SIZE),
        ..window_options("Pigeon", MAIN_WINDOW_SIZE, true, cx)
    };
    let saved = Preferences::global(cx)
        .main_window
        .filter(|_| !is_background_qa(cx));
    if let Some((display_id, bounds)) = saved.and_then(|saved| saved.restore(cx)) {
        window_options.display_id = Some(display_id);
        window_options.window_bounds = Some(bounds);
    }
    cx.open_window(window_options, move |window, cx| {
        follow_system_appearance(window, cx);
        cx.new(|cx| PigeonWorkspace::new(backend, options, window, cx))
    })
}

pub fn open_onboarding_window(
    backend: Arc<dyn MailUiBackend>,
    options: LaunchOptions,
    cx: &mut App,
) -> Task<gpui::Result<WindowHandle<OnboardingWindow>>> {
    let window_options = window_options("Welcome to Pigeon", ONBOARDING_WINDOW_SIZE, false, cx);
    cx.open_window(window_options, move |window, cx| {
        follow_system_appearance(window, cx);
        cx.new(|cx| OnboardingWindow::new(backend, options, window, cx))
    })
}

/// Opens onboarding when there is no account to show, and the workspace otherwise.
pub fn open_launch_window(
    backend: Arc<dyn MailUiBackend>,
    options: LaunchOptions,
    cx: &mut App,
) -> Task<gpui::Result<()>> {
    let settings_tab = options.open_settings;
    let host = cx.default_global::<MainWindowHost>();
    host.backend = Some(backend.clone());
    host.is_opening = true;
    if options.force_onboarding || backend.accounts().is_empty() {
        let opened = open_onboarding_window(backend.clone(), options, cx);
        return cx.spawn(async move |cx| {
            let opened = opened.await;
            cx.update(finish_opening);
            opened?;
            if let Some(tab) = settings_tab {
                cx.update(|cx| show_settings(backend, tab, cx));
            }
            Ok(())
        });
    }
    let opened = open_main_window(backend.clone(), options, cx);
    cx.spawn(async move |cx| {
        let opened = opened.await;
        cx.update(finish_opening);
        opened?;
        if let Some(tab) = settings_tab {
            cx.update(|cx| show_settings(backend, tab, cx));
        }
        Ok(())
    })
}

fn finish_opening(cx: &mut App) {
    cx.default_global::<MainWindowHost>().is_opening = false;
}

pub(crate) fn open_main_window_replacing<T: 'static>(
    backend: Arc<dyn MailUiBackend>,
    options: LaunchOptions,
    window: &mut Window,
    cx: &mut Context<T>,
) {
    let options = LaunchOptions {
        force_onboarding: false,
        ..options
    };
    let opened = open_main_window(backend, options, cx);
    close_after_opening(opened, window, cx);
}

pub(crate) fn open_onboarding_replacing<T: 'static>(
    backend: Arc<dyn MailUiBackend>,
    window: &mut Window,
    cx: &mut Context<T>,
) {
    // The Settings window may be the one that is asking.
    cx.defer(|cx| {
        close_secondary_windows(cx);
        if let Some(settings) = find_window::<SettingsWindow>(cx) {
            settings
                .update(cx, |_, window, _| window.remove_window())
                .ok();
        }
    });
    let opened = open_onboarding_window(backend, LaunchOptions::default(), cx);
    close_after_opening(opened, window, cx);
}

/// Starts over after everything on this Mac was erased. The main window makes room for onboarding,
/// which opens at its first step.
pub(crate) fn restart_from_onboarding(backend: Arc<dyn MailUiBackend>, cx: &mut App) {
    cx.defer(move |cx| {
        cx.default_global::<MainWindowHost>().waiting.clear();
        if let Some(workspace) = find_window::<PigeonWorkspace>(cx) {
            workspace
                .update(cx, |workspace, window, cx| {
                    workspace.return_to_onboarding(window, cx)
                })
                .ok();
            return;
        }
        close_secondary_windows(cx);
        if find_window::<OnboardingWindow>(cx).is_none() {
            open_onboarding_window(backend, LaunchOptions::default(), cx).detach_and_log_err(cx);
        }
    });
}

/// The old window closes only once its replacement exists, so the app never loses its last one.
fn close_after_opening<T: 'static, W: 'static>(
    opened: Task<gpui::Result<WindowHandle<W>>>,
    window: &mut Window,
    cx: &mut Context<T>,
) {
    cx.spawn_in(window, async move |_, cx| match opened.await {
        Ok(_) => {
            cx.update(|window, _| window.remove_window()).ok();
        }
        Err(err) => tracing::error!(error = %err, "failed opening the next window"),
    })
    .detach();
}

pub(crate) fn find_window<T: 'static>(cx: &App) -> Option<WindowHandle<T>> {
    cx.windows()
        .into_iter()
        .find_map(|window| window.downcast::<T>())
}

/// Focuses the open Settings window on `tab`, or opens it.
pub fn show_settings(backend: Arc<dyn MailUiBackend>, tab: SettingsTab, cx: &mut App) {
    show_settings_then(backend, tab, |_, _, _| {}, cx);
}

/// Opens Settings on the form that adds an account.
pub fn show_add_account(backend: Arc<dyn MailUiBackend>, cx: &mut App) {
    show_settings_then(
        backend,
        SettingsTab::Accounts,
        |settings, window, cx| settings.start_adding_account(window, cx),
        cx,
    );
}

/// Opens Settings on the form that edits `account_id`, where a new password can be entered.
pub fn show_account_editor(backend: Arc<dyn MailUiBackend>, account_id: AccountId, cx: &mut App) {
    show_settings_then(
        backend,
        SettingsTab::Accounts,
        move |settings, window, cx| settings.start_editing_account(account_id, window, cx),
        cx,
    );
}

/// Opens Settings on `account_id` and Google in the browser, to renew its sign-in.
pub fn show_google_reconnect(backend: Arc<dyn MailUiBackend>, account_id: AccountId, cx: &mut App) {
    show_settings_then(
        backend,
        SettingsTab::Accounts,
        move |settings, window, cx| settings.reconnect_google(account_id, window, cx),
        cx,
    );
}

/// Opens Settings on `account_id` and Microsoft in the browser, to renew its sign-in.
pub fn show_microsoft_reconnect(
    backend: Arc<dyn MailUiBackend>,
    account_id: AccountId,
    cx: &mut App,
) {
    show_settings_then(
        backend,
        SettingsTab::Accounts,
        move |settings, window, cx| settings.reconnect_microsoft(account_id, window, cx),
        cx,
    );
}

fn show_settings_then(
    backend: Arc<dyn MailUiBackend>,
    tab: SettingsTab,
    then: impl FnOnce(&mut SettingsWindow, &mut Window, &mut Context<SettingsWindow>) + 'static,
    cx: &mut App,
) {
    // Finding and updating the window must wait until the caller's own window is released.
    cx.defer(move |cx| {
        if let Some(settings) = find_window::<SettingsWindow>(cx) {
            settings
                .update(cx, |settings, window, cx| {
                    settings.select_tab(tab, window, cx);
                    then(settings, window, cx);
                    bring_forward(window, cx);
                })
                .ok();
            return;
        }
        let window_options = WindowOptions {
            is_minimizable: false,
            ..window_options("Settings", SETTINGS_WINDOW_SIZE, false, cx)
        };
        cx.open_window(window_options, move |window, cx| {
            follow_system_appearance(window, cx);
            window.on_window_should_close(cx, |window, cx| {
                visit::close_window(window, cx);
                false
            });
            cx.new(|cx| {
                let mut settings = SettingsWindow::new(backend, tab, window, cx);
                then(&mut settings, window, cx);
                settings
            })
        })
        .detach_and_log_err(cx);
    });
}

pub fn show_main_window(cx: &mut App) {
    in_main_window(|_, _, _| {}, cx);
}

/// Brings the main window forward and runs `command` there. Opens the window first when there is
/// none. During onboarding the command waits until an account is connected.
pub(crate) fn in_main_window(
    command: impl FnOnce(&mut PigeonWorkspace, &mut Window, &mut Context<PigeonWorkspace>) + 'static,
    cx: &mut App,
) {
    visit::end_visit(cx);
    activate_app(cx);
    cx.defer(move |cx| {
        if let Some(workspace) = find_window::<PigeonWorkspace>(cx) {
            workspace
                .update(cx, |workspace, window, cx| {
                    bring_forward(window, cx);
                    command(workspace, window, cx);
                })
                .ok();
            return;
        }
        let host = cx.default_global::<MainWindowHost>();
        host.waiting.push(Box::new(command));
        let closed = host.backend.clone().filter(|_| !host.is_opening);
        if let Some(onboarding) = find_window::<OnboardingWindow>(cx) {
            onboarding
                .update(cx, |_, window, cx| bring_forward(window, cx))
                .ok();
        } else if let Some(backend) = closed {
            open_launch_window(backend, LaunchOptions::default(), cx).detach_and_log_err(cx);
        }
    });
}

/// The mailbox, once it is open and has an account to write from.
pub(crate) fn writing_backend(cx: &App) -> Option<Arc<dyn MailUiBackend>> {
    let backend = cx.try_global::<MainWindowHost>()?.backend.clone()?;
    (!backend.mail_accounts().is_empty()).then_some(backend)
}

type OpenViewer = Box<dyn FnOnce(&mut App) -> Task<Option<AnyWindowHandle>>>;

/// How to open the viewer of what a notification is about. `None` when it is gone, or when
/// notifications open in the main window.
fn notification_viewer(target: NotificationTarget, cx: &App) -> Option<OpenViewer> {
    if Preferences::global(cx).notification_click != NotificationClick::ViewerWindow {
        return None;
    }
    let backend = cx.try_global::<MainWindowHost>()?.backend.clone()?;
    match target {
        NotificationTarget::Thread(thread_id) => {
            backend.thread_summary(thread_id)?;
            Some(Box::new(move |cx| {
                open_thread_viewer(backend, thread_id, cx)
            }))
        }
        NotificationTarget::Event {
            event_id,
            start_utc,
        } => {
            let event = find_occurrence(backend.as_ref(), event_id, start_utc)?;
            Some(Box::new(move |cx| open_event_viewer(backend, event, cx)))
        }
    }
}

/// Opens what a notification is about, in a window of its own or in the main one. When it is gone,
/// the main window comes forward.
pub(crate) fn show_notification_target(target: NotificationTarget, cx: &mut App) {
    let Some(open_viewer) = notification_viewer(target, cx) else {
        in_main_window(
            move |workspace, window, cx| workspace.show_notification_target(target, window, cx),
            cx,
        );
        return;
    };
    let came_from = visit::arrive(cx);
    let opened = open_viewer(cx);
    cx.spawn(async move |cx| {
        let viewer = opened.await;
        cx.update(|cx| {
            // macOS raises the key window of an app that comes forward. That is the viewer by now,
            // and was the main window before.
            activate_app(cx);
            if let Some(viewer) = viewer {
                visit::begin_visit(came_from, viewer, cx);
            }
        });
    })
    .detach();
}

pub(crate) enum AccountChange {
    Added(Account),
    Updated(Account),
    Removed(Account),
}

pub(crate) fn announce_account_change(change: AccountChange, cx: &mut App) {
    cx.defer(move |cx| {
        if let Some(workspace) = find_window::<PigeonWorkspace>(cx) {
            workspace
                .update(cx, |workspace, window, cx| {
                    workspace.on_account_change(change, window, cx)
                })
                .ok();
        }
    });
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;

    #[gpui::test]
    fn background_checks_keep_every_window_hidden_and_out_of_focus(cx: &mut TestAppContext) {
        let second = DisplayId::new(2);
        cx.simulate_display_added(second, None);
        cx.update(|cx| {
            let normal = window_options("Pigeon", MAIN_WINDOW_SIZE, true, cx);
            assert!(normal.show && normal.focus);
            assert_eq!(normal.display_id, None);

            cx.set_global(BackgroundQa);
            let main = window_options("Pigeon", MAIN_WINDOW_SIZE, true, cx);
            let small = size(px(400.0), px(400.0));
            let secondary = secondary_window_options("Event", small, small, cx);
            for hidden in [main, secondary] {
                assert!(!hidden.show && !hidden.focus);
                assert_eq!(hidden.display_id, Some(second));
            }

            cx.set_global(ScreenshotQa);
            let pictured = window_options("Pigeon", MAIN_WINDOW_SIZE, true, cx);
            assert!(pictured.show && !pictured.focus);
        });
        cx.simulate_display_removed(second);
        cx.update(|cx| {
            let pictured = window_options("Pigeon", MAIN_WINDOW_SIZE, true, cx);
            assert!(!pictured.show, "the only display belongs to the user");
        });
    }
}
