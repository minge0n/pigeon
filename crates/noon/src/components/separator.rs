use gpui::{App, IntoElement, RenderOnce, Styled, Window, div, px};

use crate::theme::NoonAppExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeparatorOrientation {
    Horizontal,
    Vertical,
}

#[derive(IntoElement)]
pub struct Separator {
    orientation: SeparatorOrientation,
    length_px: Option<f32>,
}

impl Separator {
    pub fn horizontal() -> Self {
        Self {
            orientation: SeparatorOrientation::Horizontal,
            length_px: None,
        }
    }

    pub fn vertical() -> Self {
        Self {
            orientation: SeparatorOrientation::Vertical,
            length_px: Some(16.0),
        }
    }

    pub fn length(mut self, px_val: f32) -> Self {
        self.length_px = Some(px_val);
        self
    }
}

impl RenderOnce for Separator {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = cx.noon().colors.border;
        match self.orientation {
            SeparatorOrientation::Horizontal => {
                let el = div().flex_shrink_0().h(px(1.0)).bg(color);
                match self.length_px {
                    Some(w) => el.w(px(w)),
                    None => el.w_full(),
                }
            }
            SeparatorOrientation::Vertical => {
                let h = self.length_px.unwrap_or(16.0);
                div().flex_shrink_0().w(px(1.0)).h(px(h)).bg(color)
            }
        }
    }
}
