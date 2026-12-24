use gpui::{
    AnyElement, App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::icons::{ICON_MAX_SIZE_PX, Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, TypeScale};

#[derive(IntoElement)]
pub struct EmptyBlock {
    icon: Option<IconName>,
    icon_size_px: f32,
    title: SharedString,
    description: Option<SharedString>,
    action: Option<AnyElement>,
}

impl EmptyBlock {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            icon: None,
            icon_size_px: 22.0,
            title: title.into(),
            description: None,
            action: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn icon_size(mut self, size_px: f32) -> Self {
        self.icon_size_px = size_px.clamp(14.0, ICON_MAX_SIZE_PX);
        self
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.action = Some(action.into_any_element());
        self
    }
}

impl RenderOnce for EmptyBlock {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .py(px(32.0))
            .px(px(20.0))
            .text_center();

        if let Some(icon) = self.icon {
            col = col.child(Icon::new(icon).size(self.icon_size_px).color(colors.text_3));
        }

        col = col.child(
            div()
                .text_size(px(TypeScale::MD))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.text_1)
                .child(self.title),
        );

        if let Some(desc) = self.description {
            col = col.child(
                div()
                    .max_w(px(320.0))
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .child(desc),
            );
        }

        if let Some(action) = self.action {
            col = col.child(div().pt(px(8.0)).child(action));
        }

        col
    }
}
