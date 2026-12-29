//! GNOME draws no title bar for Wayland windows and leaves moving, resizing, and closing to the
//! app. Every other system decorates the windows of Pigeon itself.

use gpui::{
    AnyElement, App, CursorStyle, Decorations, Div, IntoElement, MouseButton, MouseDownEvent,
    Pixels, ResizeEdge, Size, Tiling, Window, WindowButton, WindowButtonLayout, div, prelude::*,
    px, size,
};
use noon::{IconButton, IconName, NoonAppExt};

use crate::actions::CloseWindow;

const TITLE_BAR_HEIGHT: f32 = 36.0;
const BUTTON_SIZE: f32 = 24.0;
const EDGE_WIDTH: f32 = 5.0;
const CORNER_SIZE: f32 = 12.0;

/// The buttons of a desktop that does not say which ones it wants.
const BUTTONS: WindowButtonLayout = WindowButtonLayout {
    left: [None; 3],
    right: [
        Some(WindowButton::Minimize),
        Some(WindowButton::Maximize),
        Some(WindowButton::Close),
    ],
};

/// The room for the content of a window, below a title bar that Pigeon draws.
pub(crate) fn content_size(window: &Window) -> Size<Pixels> {
    let viewport = window.viewport_size();
    match window.window_decorations() {
        Decorations::Server => viewport,
        Decorations::Client { .. } => size(viewport.width, viewport.height - px(TITLE_BAR_HEIGHT)),
    }
}

/// The root of a window. Adds a title bar and edges to `content` when the system draws none.
pub(crate) fn window_frame(content: impl IntoElement, window: &Window, cx: &App) -> AnyElement {
    let content = div().size_full().font(cx.noon_fonts().ui).child(content);
    let Decorations::Client { tiling } = window.window_decorations() else {
        return content.into_any_element();
    };
    let can_resize = window.is_resizable() && !window.is_maximized() && !window.is_fullscreen();
    div()
        .relative()
        .size_full()
        .flex()
        .flex_col()
        .child(title_bar(window, cx))
        .child(div().flex_1().min_h_0().child(content))
        .child(
            div()
                .absolute()
                .inset_0()
                .border_1()
                .border_color(cx.noon().colors.border_strong),
        )
        .when(can_resize, |el| el.children(resize_edges(tiling)))
        .into_any_element()
}

fn title_bar(window: &Window, cx: &App) -> impl IntoElement {
    let colors = cx.noon().colors;
    let layout = cx.button_layout().unwrap_or(BUTTONS);
    let buttons = |side: [Option<WindowButton>; 3]| {
        let offered = side.into_iter().flatten().filter(|button| match button {
            WindowButton::Minimize => window.window_controls().minimize && window.is_minimizable(),
            WindowButton::Maximize => window.window_controls().maximize && window.is_resizable(),
            WindowButton::Close => true,
        });
        div()
            .flex()
            .gap(px(4.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .children(offered.map(window_button))
    };
    div()
        .id("window-title-bar")
        .debug_selector(|| "window-title-bar".to_string())
        .h(px(TITLE_BAR_HEIGHT))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .px(px((TITLE_BAR_HEIGHT - BUTTON_SIZE) / 2.0))
        .bg(colors.bg_sidebar)
        .border_b_1()
        .border_color(colors.border)
        .on_mouse_down(MouseButton::Left, |event, window, _| {
            if event.click_count == 2 && window.is_resizable() {
                window.zoom_window();
            } else {
                window.start_window_move();
            }
        })
        .on_mouse_down(MouseButton::Right, |event: &MouseDownEvent, window, _| {
            window.show_window_menu(event.position)
        })
        .child(buttons(layout.left))
        .child(buttons(layout.right))
}

fn window_button(button: WindowButton) -> impl IntoElement {
    let (id, icon, tooltip) = match button {
        WindowButton::Minimize => ("window-minimize", IconName::Minus, "Minimize"),
        WindowButton::Maximize => ("window-maximize", IconName::Maximize, "Maximize or restore"),
        WindowButton::Close => ("window-close", IconName::X, "Close"),
    };
    div().debug_selector(move || id.to_string()).child(
        IconButton::new(id, icon)
            .size(BUTTON_SIZE)
            .icon_size(14.0)
            .tooltip(tooltip)
            .on_click(move |_, window, cx| match button {
                WindowButton::Minimize => window.minimize_window(),
                WindowButton::Maximize => window.zoom_window(),
                WindowButton::Close => window.dispatch_action(Box::new(CloseWindow), cx),
            }),
    )
}

/// The edges that are free to move, and above them the corners.
fn resize_edges(tiling: Tiling) -> impl Iterator<Item = Div> {
    let edge = |cursor| div().absolute().cursor(cursor);
    let (width, corner) = (px(EDGE_WIDTH), px(CORNER_SIZE));
    let rows = || edge(CursorStyle::ResizeUpDown).left_0().right_0().h(width);
    let columns = || {
        edge(CursorStyle::ResizeLeftRight)
            .top_0()
            .bottom_0()
            .w(width)
    };
    let falling = || edge(CursorStyle::ResizeUpLeftDownRight).size(corner);
    let rising = || edge(CursorStyle::ResizeUpRightDownLeft).size(corner);
    let Tiling {
        top,
        left,
        right,
        bottom,
    } = tiling;
    [
        (top, ResizeEdge::Top, rows().top_0()),
        (bottom, ResizeEdge::Bottom, rows().bottom_0()),
        (left, ResizeEdge::Left, columns().left_0()),
        (right, ResizeEdge::Right, columns().right_0()),
        (top || left, ResizeEdge::TopLeft, falling().top_0().left_0()),
        (
            bottom || right,
            ResizeEdge::BottomRight,
            falling().bottom_0().right_0(),
        ),
        (
            top || right,
            ResizeEdge::TopRight,
            rising().top_0().right_0(),
        ),
        (
            bottom || left,
            ResizeEdge::BottomLeft,
            rising().bottom_0().left_0(),
        ),
    ]
    .into_iter()
    .filter(|(is_tiled, ..)| !is_tiled)
    .map(|(_, edge, area)| {
        area.on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            window.start_window_resize(edge);
        })
    })
}
