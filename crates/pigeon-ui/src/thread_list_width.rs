use gpui::{
    Context, CursorStyle, DispatchPhase, Entity, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Role, Window, canvas, div, prelude::*, px,
};
use noon::NoonAppExt;

use crate::preferences::Preferences;
use crate::workspace::PigeonWorkspace;

/// The narrowest list that has room for its filter and its buttons.
const LIST_MIN_WIDTH_PX: f32 = 300.0;
const LIST_MAX_WIDTH_PX: f32 = 680.0;
/// Leaves the reader enough room for its toolbar when the window or its panels are tight.
const READER_MIN_WIDTH_PX: f32 = 360.0;
const DIVIDER_HIT_WIDTH_PX: f32 = 8.0;
const DIVIDER_LINE_WIDTH_PX: f32 = 2.0;

/// The divider while it is held down.
#[derive(Debug)]
pub(crate) struct ListResize {
    pressed_at: Pixels,
    pressed_width: f32,
    width: f32,
}

/// The last change of the width that was not a drag. Each one plays its own transition.
#[derive(Debug, Default)]
pub(crate) struct ListWidthChange {
    pub(crate) generation: u64,
    from: Option<f32>,
}

impl ListWidthChange {
    pub(crate) fn start(&mut self, from: f32) {
        self.generation += 1;
        self.from = Some(from);
    }

    pub(crate) fn starting_width(&self, width: f32) -> f32 {
        self.from.unwrap_or(width)
    }
}

fn fitted(width: f32, content_width: f32) -> f32 {
    width
        .min(LIST_MAX_WIDTH_PX)
        .min(content_width - READER_MIN_WIDTH_PX)
        .max(LIST_MIN_WIDTH_PX)
}

impl PigeonWorkspace {
    pub(crate) fn list_width(&self, window: &Window, cx: &Context<Self>) -> f32 {
        let content_width = self.content_width(window);
        let width = match &self.mail.resize {
            Some(resize) => resize.width,
            None => {
                let chosen = Preferences::global(cx).thread_list_width;
                chosen.unwrap_or_else(|| self.density.list_width())
            }
        };
        fitted(width, content_width)
    }

    fn reset_list_width(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mail.width_change.start(self.list_width(window, cx));
        self.mail.resize = None;
        Preferences::update(cx, |preferences| preferences.thread_list_width = None);
        cx.notify();
    }

    fn press_list_divider(
        &mut self,
        press: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        if press.click_count == 2 {
            self.reset_list_width(window, cx);
            return;
        }
        let width = self.list_width(window, cx);
        self.mail.resize = Some(ListResize {
            pressed_at: press.position.x,
            pressed_width: width,
            width,
        });
        cx.notify();
    }

    fn drag_list_divider(
        &mut self,
        event: &MouseMoveEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.release_list_divider(window, cx);
            return;
        }
        if let Some(resize) = &mut self.mail.resize {
            let distance = (event.position.x - resize.pressed_at) / px(1.0);
            resize.width = resize.pressed_width + distance;
            cx.notify();
        }
    }

    fn release_list_divider(&mut self, window: &Window, cx: &mut Context<Self>) {
        let width = self.list_width(window, cx);
        let Some(resize) = self.mail.resize.take() else {
            return;
        };
        if width != resize.pressed_width {
            Preferences::update(cx, |preferences| {
                preferences.thread_list_width = Some(width.round())
            });
        }
        cx.notify();
    }

    /// Lies over the edge between the list and the reader. It goes after both, or the web view of
    /// the reader would take the presses on its half.
    pub(crate) fn render_list_divider(
        &self,
        list_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let is_held = self.mail.resize.is_some();
        let line = div()
            .w(px(DIVIDER_LINE_WIDTH_PX))
            .h_full()
            .when(is_held, |el| el.bg(colors.border_strong))
            .group_hover("thread-list-divider", |style| {
                style.bg(colors.border_strong)
            });
        let handle = div()
            .id("thread-list-divider")
            .debug_selector(|| "thread-list-divider".to_string())
            .group("thread-list-divider")
            .role(Role::Splitter)
            .aria_label("Conversation list width")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(list_width - DIVIDER_HIT_WIDTH_PX / 2.0))
            .w(px(DIVIDER_HIT_WIDTH_PX))
            .flex()
            .justify_center()
            .occlude()
            .cursor(CursorStyle::ResizeLeftRight)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::press_list_divider))
            .child(line);
        let workspace = cx.entity();
        // Keeps the cursor and stops the rows and the page below from reacting during a drag.
        let cover = is_held.then(|| {
            div()
                .absolute()
                .inset_0()
                .occlude()
                .cursor(CursorStyle::ResizeLeftRight)
                .child(
                    canvas(
                        |_, _, _| (),
                        move |_, (), window, _| follow_divider(workspace, window),
                    )
                    .size_0(),
                )
        });
        div().absolute().inset_0().child(handle).children(cover)
    }
}

/// Follows the pointer everywhere, also outside of the window.
fn follow_divider(workspace: Entity<PigeonWorkspace>, window: &mut Window) {
    let on_move = workspace.clone();
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
        if phase == DispatchPhase::Capture {
            on_move.update(cx, |this, cx| this.drag_list_divider(event, window, cx));
        }
    });
    window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
        if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
            workspace.update(cx, |this, cx| this.release_list_divider(window, cx));
        }
    });
}
