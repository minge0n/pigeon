use gpui::{App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px};

use crate::icons::{Icon, IconName, Logo};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, ProjectHue, Radius, TypeScale};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceKind {
    #[default]
    Personal,
    Org,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceMarkSize {
    Sm,
    #[default]
    Md,
    Lg,
    Xl,
}

impl WorkspaceMarkSize {
    pub const fn size_px(self) -> f32 {
        match self {
            Self::Sm => 22.0,
            Self::Md => 24.0,
            Self::Lg => 44.0,
            Self::Xl => 64.0,
        }
    }

    pub const fn glyph_size_px(self) -> f32 {
        match self {
            Self::Sm => 12.0,
            Self::Md => 14.0,
            Self::Lg => 20.0,
            Self::Xl => 24.0,
        }
    }

    pub const fn font_size_px(self) -> f32 {
        match self {
            Self::Sm => TypeScale::XS2,
            Self::Md => TypeScale::XS,
            Self::Lg => TypeScale::LG,
            Self::Xl => TypeScale::XL2,
        }
    }
}

#[derive(IntoElement)]
pub struct WorkspaceMark {
    kind: WorkspaceKind,
    name: SharedString,
    size: WorkspaceMarkSize,
    hue: Option<ProjectHue>,
}

impl WorkspaceMark {
    pub fn new(kind: WorkspaceKind) -> Self {
        Self {
            kind,
            name: "".into(),
            size: WorkspaceMarkSize::Md,
            hue: None,
        }
    }

    pub fn personal() -> Self {
        Self::new(WorkspaceKind::Personal)
    }

    pub fn org(name: impl Into<SharedString>) -> Self {
        Self::new(WorkspaceKind::Org).name(name)
    }

    pub fn all() -> Self {
        Self::new(WorkspaceKind::All)
    }

    pub fn name(mut self, name: impl Into<SharedString>) -> Self {
        self.name = name.into();
        self
    }

    pub fn size(mut self, size: WorkspaceMarkSize) -> Self {
        self.size = size;
        self
    }

    pub fn hue(mut self, hue: ProjectHue) -> Self {
        self.hue = Some(hue);
        self
    }
}

impl RenderOnce for WorkspaceMark {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let dim = self.size.size_px();
        let glyph = self.size.glyph_size_px();

        let base = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(dim))
            .rounded(px(Radius::FULL))
            .text_size(px(self.size.font_size_px()))
            .font_weight(FontWeight::SEMIBOLD);

        match self.kind {
            WorkspaceKind::Personal => {
                let (bg, fg) = match self.hue {
                    Some(hue) => {
                        let pair = colors.project(hue);
                        (pair.bg, pair.fg)
                    }
                    None => (colors.text_1, colors.bg),
                };
                base.bg(bg).child(Logo::new().size(glyph).color(fg))
            }
            WorkspaceKind::Org => {
                let initial: String = self
                    .name
                    .trim()
                    .chars()
                    .next()
                    .map(|c| c.to_uppercase().to_string())
                    .unwrap_or_else(|| "?".to_string());
                match self.hue {
                    Some(hue) => {
                        let pair = colors.project(hue);
                        base.bg(pair.bg)
                            .border_1()
                            .border_color(colors.border)
                            .text_color(pair.fg)
                            .child(initial)
                    }
                    None => base
                        .bg(colors.input_bg)
                        .border_1()
                        .border_color(colors.border_strong)
                        .text_color(colors.text_1)
                        .child(initial),
                }
            }
            WorkspaceKind::All => base
                .bg(colors.surface_3)
                .text_color(colors.text_1)
                .child(Icon::new(IconName::Grid).size(glyph).color(colors.text_1)),
        }
    }
}
