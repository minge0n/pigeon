use gpui::{App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px};

use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, TypeScale, tabular_nums};

#[derive(IntoElement)]
pub struct Stat {
    label: SharedString,
    value: SharedString,
    meta: Option<SharedString>,
    icon: Option<IconName>,
}

impl Stat {
    pub fn new(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            meta: None,
            icon: None,
        }
    }

    pub fn meta(mut self, meta: impl Into<SharedString>) -> Self {
        self.meta = Some(meta.into());
        self
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
}

impl RenderOnce for Stat {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut label_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .text_size(px(TypeScale::SM))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_2)
            .child(self.label);
        if let Some(icon) = self.icon {
            label_row = label_row.child(Icon::new(icon).size(15.0).color(colors.text_3));
        }

        let mut value_el = div()
            .text_size(px(TypeScale::XL3))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(colors.text_1)
            .child(self.value);
        value_el.style().text.font_features = Some(tabular_nums());

        let mut col = div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap(px(6.0))
            .child(label_row)
            .child(value_el);

        if let Some(meta) = self.meta {
            col = col.child(
                div()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .child(meta),
            );
        }

        col
    }
}
