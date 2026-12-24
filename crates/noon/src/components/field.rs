use gpui::{
    AnyElement, App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, TypeScale};

#[derive(IntoElement)]
pub struct Label {
    text: SharedString,
}

impl Label {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into() }
    }
}

impl RenderOnce for Label {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .text_size(px(TypeScale::SM))
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.noon().colors.text_1)
            .child(self.text)
    }
}

#[derive(IntoElement)]
pub struct HelpText {
    text: SharedString,
    danger: bool,
}

impl HelpText {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            danger: false,
        }
    }

    pub fn danger(mut self, danger: bool) -> Self {
        self.danger = danger;
        self
    }
}

impl RenderOnce for HelpText {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        div()
            .text_size(px(TypeScale::XS))
            .text_color(if self.danger {
                colors.danger.text
            } else {
                colors.text_3
            })
            .child(self.text)
    }
}

#[derive(IntoElement)]
pub struct Field {
    label: Option<Label>,
    control: Option<AnyElement>,
    help: Option<HelpText>,
}

impl Field {
    pub fn new() -> Self {
        Self {
            label: None,
            control: None,
            help: None,
        }
    }

    pub fn label(mut self, label: Label) -> Self {
        self.label = Some(label);
        self
    }

    pub fn control(mut self, control: impl IntoElement) -> Self {
        self.control = Some(control.into_any_element());
        self
    }

    pub fn help(mut self, help: HelpText) -> Self {
        self.help = Some(help);
        self
    }
}

impl Default for Field {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Field {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut col = div().flex().flex_col().min_w_0().gap(px(8.0));
        if let Some(label) = self.label {
            col = col.child(label);
        }
        if let Some(control) = self.control {
            col = col.child(control);
        }
        if let Some(help) = self.help {
            col = col.child(help);
        }
        col
    }
}
