use gpui::{
    AnyElement, App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, Inset, Radius, TypeScale};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AlertTone {
    #[default]
    Neutral,
    Info,
    Ok,
    Warn,
    Danger,
}

#[derive(IntoElement)]
pub struct Alert {
    tone: AlertTone,
    icon: Option<IconName>,
    title: Option<SharedString>,
    description: Option<SharedString>,
    action: Option<AnyElement>,
}

pub type Callout = Alert;
pub type Banner = Alert;

impl Alert {
    pub fn new(tone: AlertTone) -> Self {
        let default_icon = match tone {
            AlertTone::Neutral => None,
            AlertTone::Info => Some(IconName::Info),
            AlertTone::Ok => Some(IconName::CheckCircle),
            AlertTone::Warn => Some(IconName::Alert),
            AlertTone::Danger => Some(IconName::AlertCircle),
        };
        Self {
            tone,
            icon: default_icon,
            title: None,
            description: None,
            action: None,
        }
    }

    pub fn icon(mut self, icon: Option<IconName>) -> Self {
        self.icon = icon;
        self
    }

    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());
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

impl RenderOnce for Alert {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let (bg, title_fg, icon_fg) = match self.tone {
            AlertTone::Neutral => (colors.callout, colors.text_1, colors.text_2),
            AlertTone::Info => (colors.info.soft, colors.info.text, colors.info.text),
            AlertTone::Ok => (colors.ok.soft, colors.ok.text, colors.ok.text),
            AlertTone::Warn => (colors.warn.soft, colors.warn.text, colors.warn.text),
            AlertTone::Danger => (colors.danger.soft, colors.danger.text, colors.danger.text),
        };

        let mut text_col = div().flex().flex_col().flex_1().min_w_0().gap(px(2.0));
        if let Some(title) = self.title {
            text_col = text_col.child(
                div()
                    .text_size(px(TypeScale::BASE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(title_fg)
                    .child(title),
            );
        }
        if let Some(desc) = self.description {
            text_col = text_col.child(
                div()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .child(desc),
            );
        }

        let mut row = div()
            .flex()
            .items_start()
            .gap(px(12.0))
            .px(px(Inset::SM_X))
            .py(px(Inset::SM_Y))
            .rounded(px(Radius::LG))
            .bg(bg);

        if let Some(icon) = self.icon {
            row = row.child(
                div()
                    .pt(px(2.0))
                    .child(Icon::new(icon).size(16.0).color(icon_fg)),
            );
        }

        row = row.child(text_col);

        if let Some(action) = self.action {
            row = row.child(div().flex_shrink_0().child(action));
        }

        row
    }
}
