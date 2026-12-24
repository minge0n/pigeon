use gpui::{
    AnyElement, App, IntoElement, ParentElement, Pixels, Point, RenderOnce, Styled, Window,
    anchored, deferred, div, px,
};

use crate::theme::NoonAppExt;
use crate::tokens::Radius;

#[derive(IntoElement)]
pub struct PopoverSurface {
    width_px: Option<f32>,
    min_width_px: f32,
    max_height_px: Option<f32>,
    padding_px: f32,
    children: Vec<AnyElement>,
}

impl PopoverSurface {
    pub fn new() -> Self {
        Self {
            width_px: None,
            min_width_px: 200.0,
            max_height_px: Some(460.0),
            padding_px: 6.0,
            children: Vec::new(),
        }
    }

    pub fn width(mut self, width_px: f32) -> Self {
        self.width_px = Some(width_px);
        self
    }

    pub fn min_width(mut self, min_width_px: f32) -> Self {
        self.min_width_px = min_width_px;
        self
    }

    pub fn max_height(mut self, max_height_px: Option<f32>) -> Self {
        self.max_height_px = max_height_px;
        self
    }

    pub fn padding(mut self, padding_px: f32) -> Self {
        self.padding_px = padding_px;
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }

    pub fn anchored_at(self, position: Point<Pixels>) -> impl IntoElement {
        deferred(
            anchored()
                .position(position)
                .snap_to_window_with_margin(px(8.0))
                .child(self),
        )
        .with_priority(60)
    }
}

impl Default for PopoverSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for PopoverSurface {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let mut el = div()
            .flex()
            .flex_col()
            .min_w(px(self.min_width_px))
            .p(px(self.padding_px))
            .rounded(px(Radius::LG))
            .bg(tokens.colors.surface)
            .text_color(tokens.colors.text_1)
            .shadow(tokens.shadows.popover)
            .children(self.children);

        if let Some(w) = self.width_px {
            el = el.w(px(w));
        }
        if let Some(max_h) = self.max_height_px {
            el = el.max_h(px(max_h));
        }
        el
    }
}
