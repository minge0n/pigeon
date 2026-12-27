use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, ClickEvent, Context, Global, Pixels, Render, SharedString, Size, Subscription,
    Task, Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div, point,
    prelude::*, px, size,
};
use noon::{
    FontWeight, Icon, IconButton, IconName, MotionDuration, MotionExt, NoonAppExt, OVERLAY_RISE_PX,
    Radius, TypeScale, tabular_nums,
};

use crate::notifications::{DesktopNotification, NotificationTarget};
use crate::theme::follow_system_appearance;
use crate::windows::{is_background_qa, show_notification_target};

const TOAST_SIZE: Size<Pixels> = size(px(348.0), px(88.0));
/// The room between a toast and the edges of the screen or the Dock.
const SCREEN_INSET: f32 = 16.0;
const TOAST_GAP: f32 = 8.0;
const MAX_TOASTS: usize = 3;
const LIFETIME: Duration = Duration::from_secs(6);
/// What a toast still gets after the pointer left it.
const MIN_REMAINING: Duration = Duration::from_secs(2);

/// Which toast is in each place, counted from the bottom of the screen.
#[derive(Default)]
struct ToastPlaces {
    taken: [Option<u64>; MAX_TOASTS],
    last_id: u64,
}

impl Global for ToastPlaces {}

impl ToastPlaces {
    /// Takes the lowest free place. When all are taken the oldest toast has to leave, and its ID
    /// comes back too.
    fn take(&mut self) -> (usize, u64, Option<u64>) {
        self.last_id += 1;
        let id = self.last_id;
        let free = self.taken.iter().position(Option::is_none);
        let place = free.unwrap_or_else(|| {
            let ids = self.taken.iter().enumerate();
            ids.min_by_key(|(_, id)| **id).map_or(0, |(place, _)| place)
        });
        let replaced = self.taken[place].replace(id);
        (place, id, replaced)
    }

    fn release(&mut self, id: u64) {
        for place in self.taken.iter_mut().filter(|place| **place == Some(id)) {
            *place = None;
        }
    }
}

/// A notification in the bottom right corner of the screen, on top of every app. It never takes
/// the keyboard, so nobody is interrupted while they type.
pub struct NotificationToast {
    id: u64,
    notification: DesktopNotification,
    remaining: Duration,
    /// `None` while the pointer rests on the toast.
    countdown: Option<(Instant, Task<()>)>,
    _release: Subscription,
}

fn toast_bounds(place: usize, cx: &App) -> Bounds<Pixels> {
    let screen = cx
        .primary_display()
        .map(|display| display.visible_bounds())
        .unwrap_or_default();
    let above = place as f32 * (TOAST_SIZE.height + px(TOAST_GAP));
    let origin = point(
        screen.right() - px(SCREEN_INSET) - TOAST_SIZE.width,
        screen.bottom() - px(SCREEN_INSET) - TOAST_SIZE.height - above,
    );
    Bounds::new(origin, TOAST_SIZE)
}

fn toast_options(place: usize, cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(toast_bounds(place, cx))),
        titlebar: None,
        kind: WindowKind::PopUp,
        focus: false,
        show: !is_background_qa(cx),
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        display_id: cx.primary_display().map(|display| display.id()),
        window_background: WindowBackgroundAppearance::Transparent,
        ..WindowOptions::default()
    }
}

/// Shows a notification in the corner of the screen for a few seconds.
pub(crate) fn show_notification_toast(notification: DesktopNotification, cx: &mut App) {
    cx.defer(move |cx| {
        let (place, id, replaced) = cx.default_global::<ToastPlaces>().take();
        if let Some(replaced) = replaced {
            close_toast(replaced, cx);
        }
        let options = toast_options(place, cx);
        let opened = cx.open_window(options, move |window, cx| {
            follow_system_appearance(window, cx);
            if !is_background_qa(cx) {
                float_above_apps(window);
            }
            cx.new(|cx| NotificationToast::new(id, notification, window, cx))
        });
        cx.spawn(async move |cx| {
            if let Err(err) = opened.await {
                tracing::warn!(error = %err, "could not show a notification toast");
                cx.update(|cx| cx.default_global::<ToastPlaces>().release(id));
            }
        })
        .detach();
    });
}

fn close_toast(id: u64, cx: &mut App) {
    let toasts = cx
        .windows()
        .into_iter()
        .filter_map(|window| window.downcast::<NotificationToast>());
    for toast in toasts.collect::<Vec<_>>() {
        toast
            .update(cx, |toast, window, _| {
                if toast.id == id {
                    window.remove_window();
                }
            })
            .ok();
    }
}

/// Lets the toast show while Pigeon is hidden or another app is in front, still without the focus.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn float_above_apps(window: &Window) {
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: GPUI keeps the NSView of a window alive for as long as the window exists, and windows
    // are only opened and read on the main thread.
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    if let Some(panel) = view.window() {
        panel.setCanHide(false);
        panel.setHidesOnDeactivate(false);
        panel.orderFrontRegardless();
    }
}

#[cfg(not(target_os = "macos"))]
fn float_above_apps(_: &Window) {}

impl NotificationToast {
    fn new(
        id: u64,
        notification: DesktopNotification,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let release = cx.on_release(move |_, cx| cx.default_global::<ToastPlaces>().release(id));
        let mut toast = Self {
            id,
            notification,
            remaining: LIFETIME,
            countdown: None,
            _release: release,
        };
        toast.count_down(window, cx);
        toast
    }

    pub fn notification(&self) -> &DesktopNotification {
        &self.notification
    }

    fn count_down(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let remaining = self.remaining;
        let close = cx.spawn_in(window, async move |_, cx| {
            cx.background_executor().timer(remaining).await;
            cx.update(|window, _| window.remove_window()).ok();
        });
        self.countdown = Some((cx.background_executor().now(), close));
    }

    fn on_hover(&mut self, is_hovered: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !is_hovered {
            self.count_down(window, cx);
        } else if let Some((started_at, _)) = self.countdown.take() {
            let shown = cx.background_executor().now() - started_at;
            self.remaining = self.remaining.saturating_sub(shown).max(MIN_REMAINING);
        }
    }

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = NotificationTarget::of(&self.notification);
        window.remove_window();
        show_notification_target(target, cx);
    }
}

impl Render for NotificationToast {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let icon = match &self.notification {
            DesktopNotification::NewActiveMail { .. } => IconName::Mail,
            DesktopNotification::SnoozeEnded { .. } => IconName::Clock,
            DesktopNotification::UpcomingMeeting { .. } => IconName::Calendar,
        };
        let line = |text: &str| div().w_full().truncate().child(text.to_string());
        let label = format!(
            "{}, {}",
            self.notification.title(),
            self.notification.subtitle()
        );
        let close = div()
            .debug_selector(|| "notification-toast-close".to_string())
            .absolute()
            .top(px(6.0))
            .right(px(6.0))
            .child(
                IconButton::new("notification-toast-close", IconName::X)
                    .size(22.0)
                    .icon_size(12.0)
                    .tooltip("Dismiss")
                    .on_click(cx.listener(|_, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        window.remove_window();
                    })),
            );
        div()
            .id("notification-toast")
            .debug_selector(|| "notification-toast".to_string())
            .role(gpui::Role::Button)
            .aria_label(label)
            .relative()
            .size_full()
            .flex()
            .items_center()
            .gap(px(12.0))
            .pl(px(14.0))
            .pr(px(34.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(colors.border_strong)
            .bg(colors.surface)
            .text_color(colors.text_1)
            .overflow_hidden()
            .cursor_pointer()
            .on_hover(cx.listener(|this, is_hovered: &bool, window, cx| {
                this.on_hover(*is_hovered, window, cx)
            }))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.open(window, cx)))
            .child(
                div()
                    .flex_shrink_0()
                    .size(px(36.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(Radius::MD))
                    .bg(colors.accent)
                    .child(Icon::new(icon).size(18.0).color(colors.accent_fg)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .text_size(px(TypeScale::SM))
                    .line_height(px(18.0))
                    .child(line(self.notification.title()).font_weight(FontWeight::SEMIBOLD))
                    .child(line(self.notification.subtitle()).font_features(tabular_nums()))
                    .child(
                        line(self.notification.body())
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_2),
                    ),
            )
            .child(close)
            .rise_in(
                SharedString::from(format!("notification-toast-{}", self.id)),
                OVERLAY_RISE_PX,
                MotionDuration::TOAST,
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{DisplayId, TestAppContext};

    use super::*;
    use crate::windows::BackgroundQa;

    #[test]
    fn toasts_stack_upward_and_the_oldest_makes_room() {
        let mut places = ToastPlaces::default();
        let taken: Vec<_> = (0..4).map(|_| places.take()).collect();
        assert_eq!(
            taken,
            [(0, 1, None), (1, 2, None), (2, 3, None), (0, 4, Some(1))]
        );
        places.release(1);
        assert_eq!(places.taken, [Some(4), Some(2), Some(3)]);
        places.release(2);
        assert_eq!(places.take(), (1, 5, None));
    }

    #[gpui::test]
    fn a_toast_sits_in_the_bottom_right_corner_and_never_takes_the_focus(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let screen = cx.primary_display().expect("a display").visible_bounds();
            let options = toast_options(0, cx);
            let bounds = options.window_bounds.expect("bounds").get_bounds();
            assert_eq!(screen.right() - bounds.right(), px(SCREEN_INSET));
            assert_eq!(screen.bottom() - bounds.bottom(), px(SCREEN_INSET));
            let above = toast_bounds(1, cx);
            assert_eq!(bounds.top() - above.bottom(), px(TOAST_GAP));
            assert!(options.show && !options.focus);
            assert!(matches!(options.kind, WindowKind::PopUp));
        });
        cx.simulate_display_added(DisplayId::new(2), None);
        cx.update(|cx| {
            cx.set_global(BackgroundQa);
            let hidden = toast_options(0, cx);
            assert!(!hidden.show && !hidden.focus);
        });
    }
}
