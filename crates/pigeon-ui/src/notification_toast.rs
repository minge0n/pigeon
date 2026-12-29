use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, ClickEvent, Context, Entity, EntityId, Global, Pixels, Render, Size, Subscription,
    Task, WeakEntity, Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind,
    WindowOptions, div, point, prelude::*, px, size,
};
use noon::{
    FontWeight, Icon, IconButton, IconName, MotionDuration, MotionExt, NoonAppExt, OVERLAY_RISE_PX,
    Radius, TypeScale, prefers_reduced_motion, tabular_nums,
};
#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2_app_kit::NSWindow;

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

/// The toasts on the screen from the bottom up, which is also from the oldest to the newest.
#[derive(Default)]
struct ToastStack {
    toasts: Vec<WeakEntity<NotificationToast>>,
}

impl Global for ToastStack {}

impl ToastStack {
    fn place_of(&self, toast: EntityId) -> Option<usize> {
        self.toasts.iter().position(|it| it.entity_id() == toast)
    }

    fn remove(&mut self, toast: EntityId) {
        self.toasts.retain(|it| it.entity_id() != toast);
    }
}

/// A notification in the bottom right corner of the screen, on top of every app. It never takes
/// the keyboard, so nobody is interrupted while they type.
pub struct NotificationToast {
    /// How many toasts it stands on.
    place: usize,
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

/// Shows a notification in the corner of the screen for a few seconds. One that is there already,
/// such as a second reminder of the same meeting, is renewed.
pub(crate) fn show_notification_toast(notification: DesktopNotification, cx: &mut App) {
    cx.defer(move |cx| {
        if let Some(toast) = toast_tagged(notification.tag(), cx) {
            toast.update(cx, |toast, cx| toast.renew(notification, cx));
            return;
        }

        let toast = cx.new(|cx| NotificationToast::new(notification, cx));
        let stack = cx.default_global::<ToastStack>();
        if stack.toasts.len() == MAX_TOASTS {
            stack.toasts.remove(0);
        }
        stack.toasts.push(toast.downgrade());
        settle_toasts(cx);

        cx.spawn(async move |cx| {
            let Some(opened) = cx.update(|cx| open_toast(toast, cx)) else {
                return;
            };
            match opened.await {
                Ok(_) => cx.update(settle_toasts),
                Err(err) => tracing::warn!(error = %err, "could not show a notification toast"),
            }
        })
        .detach();
    });
}

fn toast_tagged(tag: &str, cx: &App) -> Option<Entity<NotificationToast>> {
    let stack = cx.try_global::<ToastStack>()?;
    let mut toasts = stack.toasts.iter().filter_map(WeakEntity::upgrade);
    toasts.find(|toast| toast.read(cx).notification.tag() == tag)
}

/// Does nothing when newer toasts already took the place of this one.
fn open_toast(
    toast: Entity<NotificationToast>,
    cx: &mut App,
) -> Option<Task<gpui::Result<WindowHandle<NotificationToast>>>> {
    let place = cx
        .default_global::<ToastStack>()
        .place_of(toast.entity_id())?;
    toast.update(cx, |toast, _| toast.place = place);
    let options = toast_options(place, cx);
    Some(cx.open_window(options, move |window, cx| {
        follow_system_appearance(window, cx);
        if !is_background_qa(cx) {
            float_above_apps(window);
        }
        toast
    }))
}

/// Closes the toasts that left the stack, and moves the others down onto the one below them.
fn settle_toasts(cx: &mut App) {
    let windows: Vec<_> = cx
        .windows()
        .into_iter()
        .filter_map(|window| window.downcast::<NotificationToast>())
        .collect();
    for window in windows {
        window
            .update(cx, |toast, window, cx| {
                let id = cx.entity_id();
                let Some(place) = cx.default_global::<ToastStack>().place_of(id) else {
                    window.remove_window();
                    return;
                };
                if place != toast.place {
                    toast.place = place;
                    slide_to(toast_bounds(place, cx), window, cx);
                }
            })
            .ok();
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn native_window(window: &Window) -> Option<Retained<NSWindow>> {
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: GPUI keeps the NSView of a window alive for as long as the window exists, and windows
    // are only opened and read on the main thread.
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    view.window()
}

/// Lets the toast show while Pigeon is hidden or another app is in front, still without the focus.
#[cfg(target_os = "macos")]
fn float_above_apps(window: &Window) {
    if let Some(panel) = native_window(window) {
        panel.setCanHide(false);
        panel.setHidesOnDeactivate(false);
        panel.orderFrontRegardless();
    }
}

#[cfg(not(target_os = "macos"))]
fn float_above_apps(_: &Window) {}

/// Moves a toast to `bounds` on the primary display, which GPUI cannot do.
#[cfg(target_os = "macos")]
fn slide_to(bounds: Bounds<Pixels>, window: &Window, cx: &App) {
    use objc2_app_kit::{NSAnimatablePropertyContainer, NSAnimationContext};
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    let (Some(panel), Some(display)) = (native_window(window), cx.primary_display()) else {
        return;
    };
    let from_bottom = display.bounds().size.height - bounds.bottom();
    let frame = NSRect::new(
        NSPoint::new(bounds.left().into(), from_bottom.into()),
        NSSize::new(bounds.size.width.into(), bounds.size.height.into()),
    );
    let duration = MotionDuration::effective(MotionDuration::TOAST, prefers_reduced_motion(cx));
    // AppKit reports the move to GPUI at once, which fails while GPUI updates the window.
    cx.spawn(async move |_| {
        NSAnimationContext::beginGrouping();
        NSAnimationContext::currentContext().setDuration(duration.as_secs_f64());
        panel.animator().setFrame_display(frame, true);
        NSAnimationContext::endGrouping();
    })
    .detach();
}

#[cfg(not(target_os = "macos"))]
fn slide_to(_: Bounds<Pixels>, _: &Window, _: &App) {}

impl NotificationToast {
    fn new(notification: DesktopNotification, cx: &mut Context<Self>) -> Self {
        let id = cx.entity_id();
        let release = cx.on_release(move |_, cx| {
            cx.default_global::<ToastStack>().remove(id);
            cx.defer(settle_toasts);
        });
        let mut toast = Self {
            place: 0,
            notification,
            remaining: LIFETIME,
            countdown: None,
            _release: release,
        };
        toast.count_down(cx);
        toast
    }

    pub fn notification(&self) -> &DesktopNotification {
        &self.notification
    }

    fn renew(&mut self, notification: DesktopNotification, cx: &mut Context<Self>) {
        self.notification = notification;
        self.remaining = LIFETIME;
        if self.countdown.is_some() {
            self.count_down(cx);
        }
        cx.notify();
    }

    fn count_down(&mut self, cx: &mut Context<Self>) {
        let remaining = self.remaining;
        let id = cx.entity_id();
        let close = cx.spawn(async move |_, cx| {
            cx.background_executor().timer(remaining).await;
            cx.update(|cx| {
                cx.default_global::<ToastStack>().remove(id);
                settle_toasts(cx);
            });
        });
        self.countdown = Some((cx.background_executor().now(), close));
    }

    fn on_hover(&mut self, is_hovered: bool, cx: &mut Context<Self>) {
        if !is_hovered {
            self.count_down(cx);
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
            .on_hover(cx.listener(|this, is_hovered: &bool, _, cx| this.on_hover(*is_hovered, cx)))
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
                "notification-toast-rise",
                OVERLAY_RISE_PX,
                MotionDuration::TOAST,
            )
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Reverse;

    use gpui::{DisplayId, TestAppContext};
    use pigeon_core::model::{MessageId, ThreadId};

    use super::*;
    use crate::windows::BackgroundQa;

    fn mail(tag: &str, subject: &str) -> DesktopNotification {
        DesktopNotification::NewActiveMail {
            tag: tag.to_string(),
            title: "Alice Chen".to_string(),
            subtitle: subject.to_string(),
            body: "Ready for merge".to_string(),
            thread_id: ThreadId::new_v7(),
            message_id: MessageId::new_v7(),
        }
    }

    fn notify(subjects: &[&str], cx: &mut TestAppContext) {
        cx.update(|cx| {
            for subject in subjects {
                show_notification_toast(mail(subject, subject), cx);
            }
        });
        cx.run_until_parked();
    }

    fn start(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::register_ui(cx).expect("register Pigeon UI");
            cx.set_global(BackgroundQa);
        });
    }

    /// The subjects of the open toasts from the bottom up, after a check that they stand on each
    /// other without a gap.
    fn stacked(cx: &mut TestAppContext) -> Vec<String> {
        cx.run_until_parked();
        cx.update(|cx| {
            let mut toasts: Vec<_> = windows(cx)
                .into_iter()
                .map(|window| {
                    let toast = window.read(cx).expect("open");
                    let subject = toast.notification.subtitle().to_string();
                    (toast_bounds(toast.place, cx), subject)
                })
                .collect();
            toasts.sort_by_key(|(bounds, _)| Reverse(bounds.top()));
            for (place, (bounds, subject)) in toasts.iter().enumerate() {
                assert_eq!(*bounds, toast_bounds(place, cx), "{subject} in {toasts:?}");
            }
            toasts.into_iter().map(|(_, subject)| subject).collect()
        })
    }

    fn windows(cx: &App) -> Vec<WindowHandle<NotificationToast>> {
        let windows = cx.windows().into_iter();
        windows.filter_map(|window| window.downcast()).collect()
    }

    fn close(subject: &str, cx: &mut TestAppContext) {
        cx.update(|cx| {
            for window in windows(cx) {
                window
                    .update(cx, |toast, window, _| {
                        if toast.notification.subtitle() == subject {
                            window.remove_window();
                        }
                    })
                    .expect("open");
            }
        });
    }

    #[gpui::test]
    fn toasts_close_the_gap_that_one_of_them_leaves(cx: &mut TestAppContext) {
        start(cx);
        notify(&["First", "Second", "Third"], cx);
        assert_eq!(stacked(cx), ["First", "Second", "Third"]);
        close("Second", cx);
        assert_eq!(stacked(cx), ["First", "Third"]);
        notify(&["Fourth"], cx);
        assert_eq!(stacked(cx), ["First", "Third", "Fourth"]);

        cx.executor().advance_clock(LIFETIME / 2);
        close("First", cx);
        notify(&["Fifth"], cx);
        cx.executor().advance_clock(LIFETIME / 2);
        assert_eq!(stacked(cx), ["Fifth"], "the others ran out of time");
    }

    #[gpui::test]
    fn the_oldest_toasts_make_room_even_in_a_burst(cx: &mut TestAppContext) {
        start(cx);
        notify(&["1", "2", "3", "4", "5", "6"], cx);
        assert_eq!(stacked(cx), ["4", "5", "6"]);
        notify(&["7"], cx);
        assert_eq!(stacked(cx), ["5", "6", "7"]);
    }

    #[gpui::test]
    fn a_repeated_notification_renews_its_toast_in_place(cx: &mut TestAppContext) {
        start(cx);
        let repeat = |subject: &str, cx: &mut TestAppContext| {
            cx.update(|cx| show_notification_toast(mail("standup", subject), cx));
        };
        repeat("In 10 minutes", cx);
        repeat("In 9 minutes", cx);
        notify(&["Mail"], cx);
        assert_eq!(stacked(cx), ["In 9 minutes", "Mail"]);

        cx.executor().advance_clock(LIFETIME / 2);
        repeat("In 5 minutes", cx);
        assert_eq!(stacked(cx), ["In 5 minutes", "Mail"]);
        cx.executor().advance_clock(LIFETIME / 2);
        assert_eq!(stacked(cx), ["In 5 minutes"], "it stays for a full turn");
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
