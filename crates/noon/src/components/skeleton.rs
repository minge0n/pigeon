use gpui::{App, IntoElement, RenderOnce, Styled, Window, div, px};

use crate::theme::NoonAppExt;
use crate::tokens::Radius;

#[derive(IntoElement)]
pub struct Skeleton {
    width_px: Option<f32>,
    height_px: f32,
    radius_px: f32,
}

impl Skeleton {
    pub fn new() -> Self {
        Self {
            width_px: None,
            height_px: 14.0,
            radius_px: Radius::SM,
        }
    }

    pub fn w(mut self, width_px: f32) -> Self {
        self.width_px = Some(width_px);
        self
    }

    pub fn h(mut self, height_px: f32) -> Self {
        self.height_px = height_px;
        self
    }

    pub fn radius(mut self, radius_px: f32) -> Self {
        self.radius_px = radius_px;
        self
    }
}

impl Default for Skeleton {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Skeleton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut el = div()
            .h(px(self.height_px))
            .rounded(px(self.radius_px))
            .bg(cx.noon().colors.surface_2);
        el = match self.width_px {
            Some(w) => el.w(px(w)),
            None => el.w_full(),
        };
        el
    }
}
