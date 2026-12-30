use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, ClickEvent, Context, Entity, EntityId, Global, MouseMoveEvent, Pixels, Render,
    Size, Subscription, Task, WeakEntity, Window, WindowBackgroundAppearance, WindowBounds,
    WindowDecorations, WindowHandle, WindowKind, WindowOptions, div, point, prelude::*, px, size,
};
use noon::{
    FontWeight, Icon, IconButton, IconName, MotionDuration, MotionExt, NoonAppExt, OVERLAY_RISE_PX,
    Radius, TypeScale, tabular_nums,
};
#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2_app_kit::NSWindow;

use pigeon_core::model::ThreadId;

use crate::notifications::{DesktopNotification, NotificationTarget};
use crate::theme::follow_system_appearance;
use crate::windows::{is_background_qa, show_notification_target};

const TOAST_SIZE: Size<Pixels> = size(px(348.0), px(88.0));
/// The room between a toast and the edges of the screen or the Dock.
const SCREEN_INSET: f32 = 16.0;
const TOAST_GAP: f32 = 8.0;
const MAX_TOASTS: usize = 3;
const LIFETIME: Duration = Duration::from_secs(6);
/// What a toast still gets after the pointer left the stack.
const MIN_REMAINING: Duration = Duration::from_secs(2);
/// How long the pointer may take from one toast to the next.
const LEAVE_GRACE: Duration = Duration::from_millis(300);

/// The toasts on the screen from the bottom up, which is also from the oldest to the newest.
#[derive(Default)]
struct ToastStack {
    toasts: Vec<WeakEntity<NotificationToast>>,
    pointer: Pointer,
    /// The newest notifications that found a full stack while it stood still. They take the places
    /// that become free after that.
    waiting: Vec<DesktopNotification>,
}

/// The stack stands still unless the pointer is away. No toast expires, moves or makes room then,
/// so a click opens what the user reads.
#[derive(Default)]
enum Pointer {
    #[default]
    Away,
    On(EntityId),
    Leaving {
        _resume: Task<()>,
    },
}

impl Global for ToastStack {}

impl ToastStack {
    fn place_of(&self, toast: EntityId) -> Option<usize> {
        self.toasts.iter().position(|it| it.entity_id() == toast)
    }

    fn remove(&mut self, toast: EntityId) {
        self.toasts.retain(|it| it.entity_id() != toast);
    }

    fn stands_still(&self) -> bool {
        !matches!(self.pointer, Pointer::Away)
    }

    fn is_under_pointer(&self, toast: EntityId) -> bool {
        matches!(self.pointer, Pointer::On(it) if it == toast)
    }

    fn open_toasts(&self) -> Vec<Entity<NotificationToast>> {
        self.toasts.iter().filter_map(WeakEntity::upgrade).collect()
    }

    fn keep_for_later(&mut self, notification: DesktopNotification) {
        self.waiting.retain(|it| it.tag() != notification.tag());
        if self.waiting.len() == MAX_TOASTS {
            self.waiting.remove(0);
        }
        self.waiting.push(notification);
    }
}

/// A notification in the bottom right corner of the screen, on top of every app. It never takes
/// the keyboard, so nobody is interrupted while they type.
pub struct NotificationToast {
    /// How many toasts fit below it.
    place: usize,
    notification: DesktopNotification,
    remaining: Duration,
    /// `None` while the stack stands still.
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

/// On macOS the window opens hidden, because AppKit brings a hidden app back when GPUI shows a
/// window of it. [`float_above_apps`] shows it without that.
fn toast_options(place: usize, cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(toast_bounds(place, cx))),
        titlebar: None,
        kind: WindowKind::PopUp,
        focus: false,
        show: !cfg!(target_os = "macos") && !is_background_qa(cx),
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        display_id: cx.primary_display().map(|display| display.id()),
        window_background: WindowBackgroundAppearance::Transparent,
        window_decorations: Some(WindowDecorations::Client),
        ..WindowOptions::default()
    }
}

/// Shows a notification in the corner of the screen for a few seconds. One that is there already,
/// such as a second reminder of the same meeting, is renewed. A new one waits while the stack is
/// full and stands still, and behind those that already wait.
pub(crate) fn show_notification_toast(notification: DesktopNotification, cx: &mut App) {
    cx.defer(move |cx| {
        if let Some(toast) = toast_tagged(notification.tag(), cx) {
            toast.update(cx, |toast, cx| toast.renew(notification, cx));
            return;
        }

        let mut place = free_place(cx);
        let stack = cx.default_global::<ToastStack>();
        let is_full = place == MAX_TOASTS;
        if !stack.waiting.is_empty() || (is_full && stack.stands_still()) {
            stack.keep_for_later(notification);
            return;
        }
        if is_full {
            stack.toasts.remove(0);
            place -= 1;
        }
        add_toast(place, notification, cx);
        settle_toasts(cx);
    });
}

/// Closes the toasts about these conversations, and forgets those that wait.
pub(crate) fn retract_toasts(threads: &[ThreadId], cx: &mut App) {
    let threads = threads.to_vec();
    cx.defer(move |cx| {
        let is_settled = |notification: &DesktopNotification| {
            let thread_id = notification.thread_id();
            thread_id.is_some_and(|id| threads.contains(&id))
        };
        let stack = cx.default_global::<ToastStack>();
        stack.waiting.retain(|it| !is_settled(it));
        for toast in stack.open_toasts() {
            if is_settled(&toast.read(cx).notification) {
                let id = toast.entity_id();
                cx.default_global::<ToastStack>().remove(id);
            }
        }
        settle_toasts(cx);
    });
}

fn add_toast(place: usize, notification: DesktopNotification, cx: &mut App) {
    let toast = cx.new(|cx| NotificationToast::new(place, notification, cx));
    let stack = cx.default_global::<ToastStack>();
    stack.toasts.push(toast.downgrade());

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
}

fn show_waiting_toasts(cx: &mut App) {
    loop {
        let place = free_place(cx);
        let stack = cx.default_global::<ToastStack>();
        if stack.stands_still() || place == MAX_TOASTS || stack.waiting.is_empty() {
            return;
        }
        let notification = stack.waiting.remove(0);
        add_toast(place, notification, cx);
    }
}

fn toast_tagged(tag: &str, cx: &App) -> Option<Entity<NotificationToast>> {
    let toasts = cx.try_global::<ToastStack>()?.open_toasts();
    let mut toasts = toasts.into_iter();
    toasts.find(|toast| toast.read(cx).notification.tag() == tag)
}

/// The place on top of the stack. A stack that stands still may have a gap below.
fn free_place(cx: &mut App) -> usize {
    let stack = cx.default_global::<ToastStack>();
    if !stack.stands_still() {
        return stack.toasts.len();
    }
    let top = stack.open_toasts().pop();
    top.map_or(0, |toast| toast.read(cx).place + 1)
}

fn hold_toasts(under_pointer: EntityId, cx: &mut App) {
    let stack = cx.default_global::<ToastStack>();
    if stack.is_under_pointer(under_pointer) || stack.place_of(under_pointer).is_none() {
        return;
    }
    stack.pointer = Pointer::On(under_pointer);
    for toast in stack.open_toasts() {
        toast.update(cx, |toast, cx| toast.pause(cx));
    }
}

/// The pointer may be on its way to another toast, so the stack waits a moment.
fn leave_toast(toast: EntityId, cx: &mut App) {
    if !cx.default_global::<ToastStack>().is_under_pointer(toast) {
        return;
    }
    let resume = cx.spawn(async move |cx| {
        cx.background_executor().timer(LEAVE_GRACE).await;
        cx.update(resume_toasts);
    });
    cx.default_global::<ToastStack>().pointer = Pointer::Leaving { _resume: resume };
}

fn resume_toasts(cx: &mut App) {
    let stack = cx.default_global::<ToastStack>();
    stack.pointer = Pointer::Away;
    for toast in stack.open_toasts() {
        toast.update(cx, |toast, cx| toast.count_down(cx));
    }
    settle_toasts(cx);
}

/// Does nothing when newer toasts already took the place of this one.
fn open_toast(
    toast: Entity<NotificationToast>,
    cx: &mut App,
) -> Option<Task<gpui::Result<WindowHandle<NotificationToast>>>> {
    let stack = cx.default_global::<ToastStack>();
    let settled = stack.place_of(toast.entity_id())?;
    let place = if stack.stands_still() {
        toast.read(cx).place
    } else {
        settled
    };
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

/// Closes the toasts that left the stack. Unless the stack stands still, it also moves the others
/// down onto the one below them and gives the free places to the notifications that wait.
fn settle_toasts(cx: &mut App) {
    show_waiting_toasts(cx);
    let windows: Vec<_> = cx
        .windows()
        .into_iter()
        .filter_map(|window| window.downcast::<NotificationToast>())
        .collect();
    for window in windows {
        window
            .update(cx, |toast, window, cx| {
                let id = cx.entity_id();
                let stack = cx.default_global::<ToastStack>();
                let Some(place) = stack.place_of(id) else {
                    window.remove_window();
                    return;
                };
                if place != toast.place && !stack.stands_still() {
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

/// Shows the toast, also while Pigeon is hidden or another app is in front, still without the focus.
/// Pigeon stays hidden only when the toast is exempt from hiding before it shows.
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
    use noon::prefers_reduced_motion;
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
    fn new(place: usize, notification: DesktopNotification, cx: &mut Context<Self>) -> Self {
        let id = cx.entity_id();
        let release = cx.on_release(move |_, cx| {
            let stack = cx.default_global::<ToastStack>();
            stack.remove(id);
            if stack.is_under_pointer(id) {
                cx.defer(resume_toasts);
            } else {
                cx.defer(settle_toasts);
            }
        });
        let mut toast = Self {
            place,
            notification,
            remaining: LIFETIME,
            countdown: None,
            _release: release,
        };
        if !cx.default_global::<ToastStack>().stands_still() {
            toast.count_down(cx);
        }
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

    fn pause(&mut self, cx: &mut Context<Self>) {
        if let Some((started_at, _)) = self.countdown.take() {
            let shown = cx.background_executor().now() - started_at;
            self.remaining = self.remaining.saturating_sub(shown).max(MIN_REMAINING);
        }
    }

    /// GPUI ends the hover when a press turns into a drag, and does not report the exit after that.
    /// A drag must not hold the stack again.
    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.pressed_button.is_none() {
            let id = cx.entity_id();
            cx.defer(move |cx| hold_toasts(id, cx));
        }
    }

    /// Only the end of a hover counts. GPUI keeps the last position of a pointer that left the
    /// window, so the next redraw reports a hover again.
    fn on_hover(&mut self, is_hovered: &bool, _: &mut Window, cx: &mut Context<Self>) {
        if !is_hovered {
            let id = cx.entity_id();
            cx.defer(move |cx| leave_toast(id, cx));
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
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_hover(cx.listener(Self::on_hover))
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

    use gpui::{Modifiers, MouseButton, MouseExitEvent, TestAppContext, VisualTestContext};
    use pigeon_core::model::MessageId;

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

    fn with_toast(subject: &str, cx: &mut TestAppContext) -> VisualTestContext {
        let window = cx.update(|cx| {
            let mut toasts = windows(cx).into_iter();
            toasts.find(|window| {
                let toast = window.read(cx).expect("open");
                toast.notification.subtitle() == subject
            })
        });
        VisualTestContext::from_window(window.expect(subject).into(), cx)
    }

    fn enter(subject: &str, cx: &mut TestAppContext) {
        let mut toast = with_toast(subject, cx);
        let card = toast.debug_bounds("notification-toast").expect("a card");
        toast.simulate_mouse_move(card.center(), None, Modifiers::none());
        toast.run_until_parked();
    }

    fn leave(subject: &str, cx: &mut TestAppContext) {
        let mut toast = with_toast(subject, cx);
        let card = toast.debug_bounds("notification-toast").expect("a card");
        let outside = card.bottom_right() + point(px(20.0), px(20.0));
        toast.simulate_mouse_move(outside, None, Modifiers::none());
        toast.run_until_parked();
    }

    /// The pointer leaves the window from `part` without a move outside of it, as on macOS.
    fn exit_from(part: &'static str, subject: &str, cx: &mut TestAppContext) {
        let mut toast = with_toast(subject, cx);
        let part = toast.debug_bounds(part).expect("a part of the toast");
        toast.simulate_mouse_move(part.center(), None, Modifiers::none());
        toast.simulate_event(MouseExitEvent {
            position: point(TOAST_SIZE.width + px(1.0), part.center().y),
            ..MouseExitEvent::default()
        });
    }

    #[gpui::test]
    fn the_whole_stack_stands_still_while_the_pointer_is_on_one_of_them(cx: &mut TestAppContext) {
        start(cx);
        notify(&["First"], cx);
        cx.executor().advance_clock(LIFETIME / 2);
        notify(&["Second", "Third"], cx);
        enter("Second", cx);
        cx.executor().advance_clock(LIFETIME * 5);
        assert_eq!(stacked(cx), ["First", "Second", "Third"], "nobody expires");
        notify(&["4", "5", "6", "7", "6"], cx);
        assert_eq!(
            stacked(cx),
            ["First", "Second", "Third"],
            "nobody is evicted"
        );

        leave("Second", cx);
        assert_eq!(stacked(cx), ["First", "Second", "Third"], "on the way out");
        enter("Third", cx);
        cx.executor().advance_clock(LIFETIME * 5);
        assert_eq!(stacked(cx), ["First", "Second", "Third"], "to the next one");

        leave("Third", cx);
        cx.executor().advance_clock(LEAVE_GRACE);
        cx.executor().advance_clock(MIN_REMAINING);
        assert_eq!(stacked(cx), ["First", "Second", "Third"], "time to read");
        notify(&["8"], cx);
        cx.executor().advance_clock(LIFETIME / 2 - MIN_REMAINING);
        assert_eq!(stacked(cx), ["Second", "Third", "7"], "one place is free");
        cx.executor().advance_clock(LIFETIME / 2);
        assert_eq!(stacked(cx), ["7", "6", "8"], "the newest that waited");
        notify(&["9"], cx);
        assert_eq!(stacked(cx), ["6", "8", "9"], "nobody waits any more");
        cx.executor().advance_clock(LIFETIME);
        assert!(stacked(cx).is_empty(), "time runs again");
    }

    #[gpui::test]
    fn the_stack_goes_on_after_the_pointer_exits_from_the_close_button(cx: &mut TestAppContext) {
        start(cx);
        notify(&["First", "Second"], cx);
        cx.executor().advance_clock(LIFETIME / 2);
        exit_from("notification-toast-close", "Second", cx);
        cx.executor().advance_clock(LEAVE_GRACE);
        assert_eq!(stacked(cx), ["First", "Second"]);
        cx.executor().advance_clock(LIFETIME / 2);
        assert!(stacked(cx).is_empty());
    }

    #[gpui::test]
    fn a_renewal_after_the_pointer_exits_does_not_hold_the_stack(cx: &mut TestAppContext) {
        start(cx);
        notify(&["First", "Second"], cx);
        exit_from("notification-toast", "Second", cx);
        notify(&["Second"], cx);
        cx.executor().advance_clock(LEAVE_GRACE);
        cx.executor().advance_clock(LIFETIME / 2);
        notify(&["Second"], cx);
        cx.executor().advance_clock(LIFETIME / 2);
        assert_eq!(stacked(cx), ["Second"], "the renewed one has a full turn");
        cx.executor().advance_clock(LIFETIME / 2);
        assert!(stacked(cx).is_empty());
    }

    #[gpui::test]
    fn a_press_that_is_dragged_off_a_toast_does_not_hold_the_stack(cx: &mut TestAppContext) {
        start(cx);
        notify(&["First"], cx);
        enter("First", cx);
        let mut toast = with_toast("First", cx);
        let card = toast.debug_bounds("notification-toast").expect("a card");
        let nearby = card.center() + point(px(10.0), px(0.0));
        let outside = card.bottom_right() + point(px(20.0), px(20.0));
        toast.simulate_mouse_down(card.center(), MouseButton::Left, Modifiers::none());
        for position in [nearby, card.center(), outside] {
            toast.simulate_mouse_move(position, MouseButton::Left, Modifiers::none());
        }
        toast.simulate_mouse_up(outside, MouseButton::Left, Modifiers::none());
        cx.executor().advance_clock(LEAVE_GRACE);
        cx.executor().advance_clock(LIFETIME);
        assert!(stacked(cx).is_empty());
    }

    #[gpui::test]
    fn a_held_stack_still_grows_and_keeps_every_place(cx: &mut TestAppContext) {
        start(cx);
        notify(&["First", "Second"], cx);
        enter("Second", cx);
        close("First", cx);
        cx.run_until_parked();
        let place = |subject: &str, cx: &mut TestAppContext| {
            let mut toast = with_toast(subject, cx);
            toast
                .update(|window, _| {
                    let toast = window.root::<NotificationToast>().flatten();
                    toast.expect("a toast")
                })
                .read_with(cx, |toast, _| toast.place)
        };
        assert_eq!(place("Second", cx), 1, "it does not slide away");
        notify(&["Third"], cx);
        assert_eq!(place("Third", cx), 2);

        leave("Second", cx);
        cx.executor().advance_clock(LEAVE_GRACE);
        assert_eq!(stacked(cx), ["Second", "Third"]);
    }

    #[gpui::test]
    fn closing_the_toast_under_the_pointer_lets_the_others_go_on(cx: &mut TestAppContext) {
        start(cx);
        notify(&["First", "Second", "Third"], cx);
        enter("First", cx);
        notify(&["Fourth"], cx);
        close("First", cx);
        assert_eq!(stacked(cx), ["Second", "Third", "Fourth"]);
        cx.executor().advance_clock(LIFETIME);
        assert!(stacked(cx).is_empty());
    }

    #[gpui::test]
    fn settled_mail_leaves_the_screen_and_the_queue(cx: &mut TestAppContext) {
        start(cx);
        let mails = ["First", "Second", "Third", "Fourth", "Fifth"].map(|it| mail(it, it));
        let threads = mails.clone().map(|it| it.thread_id().expect("mail"));
        let show = |mails: &[DesktopNotification], cx: &mut TestAppContext| {
            for mail in mails.iter().cloned() {
                cx.update(|cx| show_notification_toast(mail, cx));
            }
            cx.run_until_parked();
        };
        show(&mails[..3], cx);
        enter("Second", cx);
        show(&mails[3..], cx);
        cx.update(|cx| retract_toasts(&[threads[1], threads[3]], cx));
        assert_eq!(
            stacked(cx),
            ["First", "Third", "Fifth"],
            "the stack goes on although the pointer was on a toast that left"
        );
        cx.executor().advance_clock(LIFETIME);
        assert!(stacked(cx).is_empty());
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
            assert!(!options.focus);
            assert!(matches!(options.kind, WindowKind::PopUp));
        });
    }
}
