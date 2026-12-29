use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
    Styled, Window, div, px,
};

use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, TypeScale};

#[derive(IntoElement)]
pub struct SettingRow {
    title: SharedString,
    badge: Option<AnyElement>,
    description: Option<SharedString>,
    control: Option<AnyElement>,
    hairline_top: bool,
}

impl SettingRow {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            badge: None,
            description: None,
            control: None,
            hairline_top: false,
        }
    }

    /// Sits right after the title.
    pub fn badge(mut self, badge: impl IntoElement) -> Self {
        self.badge = Some(badge.into_any_element());
        self
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn control(mut self, control: impl IntoElement) -> Self {
        self.control = Some(control.into_any_element());
        self
    }

    pub fn hairline_top(mut self, show: bool) -> Self {
        self.hairline_top = show;
        self
    }
}

impl RenderOnce for SettingRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let title = self.title.clone();
        let mut text_col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(8.0))
                    .gap_y(px(2.0))
                    .text_size(px(TypeScale::BASE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.text_1)
                    .child(self.title)
                    .children(self.badge),
            );
        if let Some(desc) = self.description {
            text_col = text_col.child(
                div()
                    .debug_selector(move || format!("{title}-description"))
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .child(desc),
            );
        }

        let mut row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(16.0))
            .py(px(12.0))
            .child(text_col);

        if self.hairline_top {
            row = row.border_t_1().border_color(colors.border);
        }

        if let Some(control) = self.control {
            row = row.child(div().flex_shrink_0().child(control));
        }

        row
    }
}
