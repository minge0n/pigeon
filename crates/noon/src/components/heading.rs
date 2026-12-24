use gpui::{
    AnyElement, App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, TypeScale, tabular_nums};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadingLevel {
    Page,
    Section,
}

#[derive(IntoElement)]
pub struct Heading {
    level: HeadingLevel,
    text: SharedString,
}

impl Heading {
    pub fn page(text: impl Into<SharedString>) -> Self {
        Self {
            level: HeadingLevel::Page,
            text: text.into(),
        }
    }

    pub fn section(text: impl Into<SharedString>) -> Self {
        Self {
            level: HeadingLevel::Section,
            text: text.into(),
        }
    }
}

impl RenderOnce for Heading {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let size = match self.level {
            HeadingLevel::Page => TypeScale::XL2,
            HeadingLevel::Section => TypeScale::MD,
        };
        div()
            .text_size(px(size))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(cx.noon().colors.text_1)
            .child(self.text)
    }
}

#[derive(IntoElement)]
pub struct SectionHeader {
    label: SharedString,
    trailing: Option<AnyElement>,
}

impl SectionHeader {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            trailing: None,
        }
    }

    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }

    pub fn trailing_text(self, text: impl Into<SharedString>) -> Self {
        let text = text.into();
        self.trailing(SectionHeaderMeta { text })
    }
}

#[derive(IntoElement)]
struct SectionHeaderMeta {
    text: SharedString,
}

impl RenderOnce for SectionHeaderMeta {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut el = div()
            .text_size(px(TypeScale::XS))
            .text_color(cx.noon().colors.text_3)
            .child(self.text);
        el.style().text.font_features = Some(tabular_nums());
        el
    }
}

impl RenderOnce for SectionHeader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .min_w_0()
            .child(
                div()
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.noon().colors.text_3)
                    .child(self.label),
            );

        if let Some(trailing) = self.trailing {
            row = row.child(trailing);
        }

        row
    }
}
