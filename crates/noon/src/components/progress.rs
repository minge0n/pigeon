use gpui::{App, IntoElement, ParentElement, RenderOnce, Styled, Window, div, px, relative};

use crate::theme::NoonAppExt;
use crate::tokens::Radius;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgressSize {
    Sm,
    #[default]
    Md,
    Lg,
}

impl ProgressSize {
    pub const fn height_px(self) -> f32 {
        match self {
            Self::Sm => 3.0,
            Self::Md => 4.0,
            Self::Lg => 6.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgressTone {
    #[default]
    Primary,
    Info,
    Ok,
    Warn,
    Danger,
}

#[derive(IntoElement)]
pub struct ProgressBar {
    value: f32,
    size: ProgressSize,
    tone: ProgressTone,
}

pub type Progress = ProgressBar;

impl ProgressBar {
    pub fn new(value: f32) -> Self {
        Self {
            value: value.clamp(0.0, 1.0),
            size: ProgressSize::Md,
            tone: ProgressTone::Primary,
        }
    }

    pub fn size(mut self, size: ProgressSize) -> Self {
        self.size = size;
        self
    }

    pub fn tone(mut self, tone: ProgressTone) -> Self {
        self.tone = tone;
        self
    }
}

impl RenderOnce for ProgressBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let fill_color = match self.tone {
            ProgressTone::Primary => colors.accent,
            ProgressTone::Info => colors.info.base,
            ProgressTone::Ok => colors.ok.base,
            ProgressTone::Warn => colors.warn.base,
            ProgressTone::Danger => colors.danger.base,
        };

        div()
            .w_full()
            .h(px(self.size.height_px()))
            .rounded(px(Radius::FULL))
            .bg(colors.surface_3)
            .overflow_hidden()
            .child(
                div()
                    .h_full()
                    .w(relative(self.value))
                    .rounded(px(Radius::FULL))
                    .bg(fill_color),
            )
    }
}
