use std::time::Duration;

use gpui::{
    App, Hsla, IntoElement, RenderOnce, Styled, TimedTransformation, Transformation, Window, px,
    svg,
};

use crate::icons::ICON_MAX_SIZE_PX;
use crate::theme::NoonAppExt;
use crate::utils::motion::{SPINNER_PERIOD_MS, prefers_reduced_motion};

const SPINNER_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="2.2" stroke-linecap="round"><circle cx="12" cy="12" r="9" stroke-opacity="0.22"/><path d="M12 3a9 9 0 0 1 9 9"/></svg>"##;

#[derive(IntoElement)]
pub struct Spinner {
    size_px: f32,
    color: Option<Hsla>,
}

impl Spinner {
    pub fn new() -> Self {
        Self {
            size_px: 16.0,
            color: None,
        }
    }

    pub fn size(mut self, size_px: f32) -> Self {
        self.size_px = size_px.clamp(12.0, ICON_MAX_SIZE_PX);
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl Default for Spinner {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Spinner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or_else(|| cx.noon().colors.text_2);
        let el = svg()
            .data(SPINNER_SVG)
            .size(px(self.size_px))
            .flex_shrink_0()
            .text_color(color);

        if prefers_reduced_motion(cx) {
            el
        } else {
            el.with_timed_transformation(TimedTransformation::rotation(
                Duration::from_millis(SPINNER_PERIOD_MS),
                Transformation::default(),
            ))
        }
    }
}
