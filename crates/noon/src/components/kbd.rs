use gpui::{App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px};

use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, Radius, TypeScale, mix_srgb, tabular_nums};

#[derive(IntoElement)]
pub struct Kbd {
    label: SharedString,
    inverted: bool,
}

impl Kbd {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            inverted: false,
        }
    }

    pub fn inverted(mut self, inverted: bool) -> Self {
        self.inverted = inverted;
        self
    }
}

impl RenderOnce for Kbd {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let (bg, border, fg, h_px) = if self.inverted {
            (
                mix_srgb(colors.accent_fg, 0.14, colors.input_bg),
                colors.input_bg,
                colors.accent_fg,
                18.0,
            )
        } else {
            (colors.surface_2, colors.border, colors.text_3, 20.0)
        };

        let mut el = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .h(px(h_px))
            .min_w(px(h_px))
            .px(px(if self.inverted { 4.0 } else { 6.0 }))
            .rounded(px(Radius::XS))
            .bg(bg)
            .border_1()
            .border_color(border)
            .text_color(fg)
            .text_size(px(TypeScale::XS2))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .child(self.label);
        el.style().text.font_features = Some(tabular_nums());
        el
    }
}

#[derive(IntoElement)]
pub struct KbdGroup {
    keys: Vec<Kbd>,
}

impl KbdGroup {
    pub fn new(keys: Vec<Kbd>) -> Self {
        Self { keys }
    }
}

impl RenderOnce for KbdGroup {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div().flex().items_center().gap(px(4.0)).children(self.keys)
    }
}
