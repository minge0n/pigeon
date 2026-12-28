use gpui::{
    App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement, RenderOnce, Role,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::text::FileName;
use crate::components::tooltip::tooltip_view;
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, ProjectHue, Radius, TypeScale, tabular_nums};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BadgeTone {
    #[default]
    Secondary,
    Default,
    Outline,
    Info,
    Ok,
    Warn,
    Danger,
    Project(ProjectHue),
}

#[derive(IntoElement)]
pub struct Badge {
    label: SharedString,
    tone: BadgeTone,
    icon: Option<IconName>,
}

impl Badge {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            tone: BadgeTone::Secondary,
            icon: None,
        }
    }

    pub fn project(label: impl Into<SharedString>, hue: ProjectHue) -> Self {
        Self::new(label).tone(BadgeTone::Project(hue))
    }

    pub fn tone(mut self, tone: BadgeTone) -> Self {
        self.tone = tone;
        self
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
}

impl RenderOnce for Badge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let (bg, fg, border) = match self.tone {
            BadgeTone::Default => (colors.accent, colors.accent_fg, colors.input_bg),
            BadgeTone::Secondary => {
                let slate = colors.project(ProjectHue::Slate);
                (slate.bg, slate.fg, colors.input_bg)
            }
            BadgeTone::Outline => (colors.input_bg, colors.text_1, colors.border),
            BadgeTone::Info => {
                let blue = colors.project(ProjectHue::Blue);
                (blue.bg, blue.fg, colors.input_bg)
            }
            BadgeTone::Ok => {
                let green = colors.project(ProjectHue::Green);
                (green.bg, green.fg, colors.input_bg)
            }
            BadgeTone::Warn => {
                let orange = colors.project(ProjectHue::Orange);
                (orange.bg, orange.fg, colors.input_bg)
            }
            BadgeTone::Danger => {
                let red = colors.project(ProjectHue::Red);
                (red.bg, red.fg, colors.input_bg)
            }
            BadgeTone::Project(hue) => {
                let pair = colors.project(hue);
                (pair.bg, pair.fg, colors.input_bg)
            }
        };

        let mut el = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap(px(4.0))
            .h(px(20.0))
            .px(px(6.0))
            .rounded(px(Radius::XS))
            .border_1()
            .border_color(border)
            .bg(bg)
            .text_color(fg)
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap();
        el.style().text.font_features = Some(tabular_nums());

        if let Some(icon) = self.icon {
            el = el.child(Icon::new(icon).size(12.0).color(fg));
        }

        el.child(self.label)
    }
}

pub type Tag = Badge;

#[derive(IntoElement)]
pub struct Pill {
    label: SharedString,
    tone: BadgeTone,
}

impl Pill {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            tone: BadgeTone::Secondary,
        }
    }

    pub fn count(value: usize) -> Self {
        Self::new(value.to_string())
    }

    pub fn tone(mut self, tone: BadgeTone) -> Self {
        self.tone = tone;
        self
    }
}

impl RenderOnce for Pill {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let (bg, fg) = match self.tone {
            BadgeTone::Default => (colors.accent, colors.accent_fg),
            BadgeTone::Info => (colors.info.soft, colors.info.text),
            BadgeTone::Ok => (colors.ok.soft, colors.ok.text),
            BadgeTone::Warn => (colors.warn.soft, colors.warn.text),
            BadgeTone::Danger => (colors.danger.soft, colors.danger.text),
            BadgeTone::Project(hue) => {
                let p = colors.project(hue);
                (p.bg, p.fg)
            }
            BadgeTone::Secondary | BadgeTone::Outline => (colors.surface_2, colors.text_2),
        };

        let mut el = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .h(px(20.0))
            .min_w(px(20.0))
            .px(px(6.0))
            .rounded(px(Radius::FULL))
            .bg(bg)
            .text_color(fg)
            .text_size(px(TypeScale::XS2))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .child(self.label);
        el.style().text.font_features = Some(tabular_nums());
        el
    }
}

#[derive(IntoElement)]
pub struct Chip {
    label: SharedString,
    file: Option<ChipFile>,
    remove_id: Option<ElementId>,
    on_remove: Option<ClickHandler>,
}

struct ChipFile {
    id: ElementId,
    size: SharedString,
}

impl Chip {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            file: None,
            remove_id: None,
            on_remove: None,
        }
    }

    /// A file and its size. The chip gives way in a narrow row, and its tooltip has the full name.
    pub fn file(
        id: impl Into<ElementId>,
        name: impl Into<SharedString>,
        size: impl Into<SharedString>,
    ) -> Self {
        let file = ChipFile {
            id: id.into(),
            size: size.into(),
        };
        Self {
            file: Some(file),
            ..Self::new(name)
        }
    }

    pub fn removable(mut self, remove_id: impl Into<ElementId>) -> Self {
        self.remove_id = Some(remove_id.into());
        self
    }

    pub fn on_remove(
        mut self,
        remove_id: impl Into<ElementId>,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.remove_id = Some(remove_id.into());
        self.on_remove = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Chip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let slate = colors.project(ProjectHue::Slate);
        let chip = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .h(px(24.0))
            .px(px(8.0))
            .rounded(px(Radius::XS))
            .bg(slate.bg)
            .text_color(slate.fg)
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap();

        let on_remove = self.on_remove;
        let remove = self.remove_id.map(|remove_id| {
            let mut button = div()
                .id(remove_id)
                .role(Role::Button)
                .aria_label(format!("Remove {}", self.label))
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(16.0))
                .rounded(px(Radius::XS))
                .cursor_pointer()
                .hover(move |s| s.bg(colors.surface_3))
                .child(Icon::new(IconName::X).size(12.0).color(slate.fg));
            if let Some(handler) = on_remove {
                button = button.on_click(move |event, window, cx| handler(event, window, cx));
            }
            button
        });

        let Some(file) = self.file else {
            return chip
                .flex_shrink_0()
                .child(self.label)
                .children(remove)
                .into_any_element();
        };
        let full_name = self.label.clone();
        chip.id(file.id)
            .role(Role::Group)
            .aria_label(format!("{}, {}", self.label, file.size))
            .tooltip(move |_, cx| tooltip_view(full_name.clone(), None, cx))
            .min_w_0()
            .max_w_full()
            .child(FileName::new(self.label))
            .child(div().flex_shrink_0().child(format!("· {}", file.size)))
            .children(remove)
            .into_any_element()
    }
}
