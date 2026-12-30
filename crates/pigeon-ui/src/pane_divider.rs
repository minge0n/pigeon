use gpui::{
    App, Context, CursorStyle, DispatchPhase, Div, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Role, Window, canvas, div, prelude::*, px,
};
use noon::NoonAppExt;

use crate::workspace::PigeonWorkspace;

const HIT_WIDTH_PX: f32 = 8.0;
const LINE_WIDTH_PX: f32 = 2.0;
/// A hand that only clicks can move the pointer less than this.
const DRAG_START_PX: f32 = 2.0;

/// The edge of the pane that the divider lies on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneEdge {
    Left,
    Right,
}

/// The divider while it is held down.
#[derive(Debug)]
pub(crate) struct PaneResize {
    pressed_at: Pixels,
    pressed_width: f32,
    /// What the pointer asks for, which can be more than fits. `None` until it moves.
    pub(crate) width: Option<f32>,
}

/// Lets the pointer change the width of a pane. A double click goes back to the default.
pub(crate) struct PaneDivider {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    pub(crate) edge: PaneEdge,
    pub(crate) resize: fn(&mut PigeonWorkspace) -> &mut Option<PaneResize>,
    /// The width that the pane has now, also during a drag.
    pub(crate) width: fn(&PigeonWorkspace, &Window, &App) -> f32,
    /// Remembers a width, or forgets it to go back to the default.
    pub(crate) save:
        fn(&mut PigeonWorkspace, Option<f32>, &mut Window, &mut Context<PigeonWorkspace>),
}

impl PaneDivider {
    fn press(
        &self,
        workspace: &mut PigeonWorkspace,
        press: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<PigeonWorkspace>,
    ) {
        cx.stop_propagation();
        cx.notify();
        if press.click_count == 2 {
            (self.save)(workspace, None, window, cx);
            return;
        }
        let width = (self.width)(workspace, window, cx);
        *(self.resize)(workspace) = Some(PaneResize {
            pressed_at: press.position.x,
            pressed_width: width,
            width: None,
        });
    }

    fn drag(
        &self,
        workspace: &mut PigeonWorkspace,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<PigeonWorkspace>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.release(workspace, window, cx);
            return;
        }
        if let Some(resize) = (self.resize)(workspace) {
            let distance = (event.position.x - resize.pressed_at) / px(1.0);
            if resize.width.is_none() && distance.abs() < DRAG_START_PX {
                return;
            }
            resize.width = Some(match self.edge {
                PaneEdge::Left => resize.pressed_width - distance,
                PaneEdge::Right => resize.pressed_width + distance,
            });
            cx.notify();
        }
    }

    fn release(
        &self,
        workspace: &mut PigeonWorkspace,
        window: &mut Window,
        cx: &mut Context<PigeonWorkspace>,
    ) {
        let width = (self.width)(workspace, window, cx);
        let Some(resize) = (self.resize)(workspace).take() else {
            return;
        };
        if resize.width.is_some() && width != resize.pressed_width {
            (self.save)(workspace, Some(width.round()), window, cx);
        }
        cx.notify();
    }

    /// Lies over the edge of a pane that is `width` wide. It goes after both panes, or the web view
    /// of the reader would take the presses on its half.
    pub(crate) fn render(
        &'static self,
        width: f32,
        is_held: bool,
        cx: &mut Context<PigeonWorkspace>,
    ) -> Div {
        let colors = cx.noon().colors;
        let line = div()
            .w(px(LINE_WIDTH_PX))
            .h_full()
            .when(is_held, |el| el.bg(colors.border_strong))
            .group_hover(self.id, |style| style.bg(colors.border_strong));
        let place = px(width - HIT_WIDTH_PX / 2.0);
        let handle = div()
            .id(self.id)
            .debug_selector(|| self.id.to_string())
            .group(self.id)
            .role(Role::Splitter)
            .aria_label(self.label)
            .absolute()
            .top_0()
            .bottom_0()
            .map(|el| match self.edge {
                PaneEdge::Left => el.right(place),
                PaneEdge::Right => el.left(place),
            })
            .w(px(HIT_WIDTH_PX))
            .flex()
            .justify_center()
            .occlude()
            .cursor(CursorStyle::ResizeLeftRight)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event, window, cx| self.press(this, event, window, cx)),
            )
            .child(line);
        // Keeps the cursor and stops the rows and the page below from reacting during a drag.
        let cover = is_held.then(|| {
            div()
                .absolute()
                .inset_0()
                .occlude()
                .cursor(CursorStyle::ResizeLeftRight)
                .child(self.follow_pointer(cx).size_0())
        });
        div().absolute().inset_0().child(handle).children(cover)
    }

    /// Follows the pointer everywhere, also outside of the window.
    fn follow_pointer(
        &'static self,
        cx: &mut Context<PigeonWorkspace>,
    ) -> impl IntoElement + Styled + use<> {
        let workspace = cx.entity();
        canvas(
            |_, _, _| (),
            move |_, (), window, _| {
                let on_move = workspace.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        on_move.update(cx, |this, cx| self.drag(this, event, window, cx));
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        workspace.update(cx, |this, cx| self.release(this, window, cx));
                    }
                });
            },
        )
    }
}
