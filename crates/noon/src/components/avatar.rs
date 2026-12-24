use gpui::{App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px};

use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, ProjectHue, Radius, TypeScale, tabular_nums};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AvatarSize {
    Xs,
    Sm,
    #[default]
    Md,
    Lg,
    Xl,
}

impl AvatarSize {
    pub const fn size_px(self) -> f32 {
        match self {
            Self::Xs => 16.0,
            Self::Sm => 24.0,
            Self::Md => 32.0,
            Self::Lg => 40.0,
            Self::Xl => 64.0,
        }
    }

    pub const fn font_size_px(self) -> f32 {
        match self {
            Self::Xs => 11.0,
            Self::Sm => TypeScale::XS2,
            Self::Md => TypeScale::SM,
            Self::Lg => TypeScale::MD,
            Self::Xl => TypeScale::XL2,
        }
    }
}

pub fn initials_for_name(name: &str) -> String {
    let parts: Vec<&str> = name.split_whitespace().filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        [] => "?".to_string(),
        [single] => single
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "?".to_string()),
        [first, .., last] => {
            let a = first.chars().next().unwrap_or('?');
            let b = last.chars().next().unwrap_or('?');
            if !a.is_ascii() {
                a.to_string()
            } else {
                format!("{}{}", a.to_uppercase(), b.to_uppercase())
            }
        }
    }
}

#[derive(IntoElement)]
pub struct Avatar {
    name: SharedString,
    size: AvatarSize,
    hue: Option<ProjectHue>,
}

impl Avatar {
    pub fn new(name: impl Into<SharedString>) -> Self {
        Self {
            name: name.into(),
            size: AvatarSize::Md,
            hue: None,
        }
    }

    pub fn size(mut self, size: AvatarSize) -> Self {
        self.size = size;
        self
    }

    pub fn hue(mut self, hue: ProjectHue) -> Self {
        self.hue = Some(hue);
        self
    }
}

impl RenderOnce for Avatar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let (bg, fg) = match self.hue {
            Some(hue) => {
                let pair = colors.project(hue);
                (pair.bg, pair.fg)
            }
            None => (colors.surface_3, colors.text_1),
        };

        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(self.size.size_px()))
            .rounded(px(Radius::FULL))
            .bg(bg)
            .border_1()
            .border_color(colors.border)
            .text_color(fg)
            .text_size(px(self.size.font_size_px()))
            .font_weight(FontWeight::SEMIBOLD)
            .child(initials_for_name(&self.name))
    }
}

#[derive(IntoElement)]
pub struct AvatarStack {
    avatars: Vec<Avatar>,
    overflow_count: Option<usize>,
}

impl AvatarStack {
    pub fn new(avatars: Vec<Avatar>) -> Self {
        Self {
            avatars,
            overflow_count: None,
        }
    }

    pub fn overflow_count(mut self, count: usize) -> Self {
        self.overflow_count = (count > 0).then_some(count);
        self
    }
}

impl RenderOnce for AvatarStack {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut row = div().flex().items_center();

        for (index, avatar) in self.avatars.into_iter().enumerate() {
            let mut slot = div()
                .rounded(px(Radius::FULL))
                .border_2()
                .border_color(colors.bg)
                .child(avatar);
            if index > 0 {
                slot = slot.ml(px(-6.0));
            }
            row = row.child(slot);
        }

        if let Some(extra) = self.overflow_count {
            let mut badge = div()
                .ml(px(-6.0))
                .flex()
                .items_center()
                .justify_center()
                .size(px(24.0))
                .rounded(px(Radius::FULL))
                .bg(colors.surface_2)
                .border_2()
                .border_color(colors.bg)
                .text_size(px(TypeScale::XS2))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.text_2)
                .child(format!("+{extra}"));
            badge.style().text.font_features = Some(tabular_nums());
            row = row.child(badge);
        }

        row
    }
}
