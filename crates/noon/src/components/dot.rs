use gpui::{App, IntoElement, RenderOnce, Styled, Window, div, px};

use crate::theme::NoonAppExt;
use crate::tokens::{ProjectHue, Radius};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DotKind {
    Info,
    Ok,
    Warn,
    Danger,
    Muted,
    Project(ProjectHue),
}

#[derive(IntoElement)]
pub struct Dot {
    kind: DotKind,
    size_px: f32,
}

impl Dot {
    pub fn new(kind: DotKind) -> Self {
        Self { kind, size_px: 8.0 }
    }

    pub fn info() -> Self {
        Self::new(DotKind::Info)
    }

    pub fn ok() -> Self {
        Self::new(DotKind::Ok)
    }

    pub fn warn() -> Self {
        Self::new(DotKind::Warn)
    }

    pub fn danger() -> Self {
        Self::new(DotKind::Danger)
    }

    pub fn muted() -> Self {
        Self::new(DotKind::Muted)
    }

    pub fn project(hue: ProjectHue) -> Self {
        Self::new(DotKind::Project(hue))
    }

    pub fn size(mut self, size_px: f32) -> Self {
        self.size_px = size_px.clamp(4.0, 14.0);
        self
    }
}

impl RenderOnce for Dot {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let (bg, radius) = match self.kind {
            DotKind::Info => (colors.info.base, Radius::FULL),
            DotKind::Ok => (colors.ok.base, Radius::FULL),
            DotKind::Warn => (colors.warn.base, Radius::FULL),
            DotKind::Danger => (colors.danger.base, Radius::FULL),
            DotKind::Muted => (colors.text_4, Radius::FULL),
            DotKind::Project(hue) => (colors.project(hue).dot, 2.0),
        };

        div()
            .flex_shrink_0()
            .size(px(self.size_px))
            .rounded(px(radius))
            .bg(bg)
    }
}
