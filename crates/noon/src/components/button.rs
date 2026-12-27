use gpui::{
    App, ClickEvent, CursorStyle, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, Role, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::kbd::Kbd;
use crate::components::spinner::Spinner;
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{ControlHeight, FontWeight, Radius, TypeScale, composite_over, mix_srgb};
use crate::utils::motion::HoverFade;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ButtonVariant {
    #[default]
    Primary,
    Secondary,
    Outline,
    Ghost,
    Danger,
    DangerGhost,
    Link,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ButtonSize {
    Xs,
    Sm,
    #[default]
    Md,
    Lg,
}

impl ButtonSize {
    pub const fn height_px(self) -> f32 {
        match self {
            Self::Xs => ControlHeight::XS,
            Self::Sm => ControlHeight::SM,
            Self::Md => ControlHeight::MD,
            Self::Lg => ControlHeight::LG,
        }
    }

    pub const fn padding_x_px(self) -> f32 {
        match self {
            Self::Xs => 10.0,
            Self::Sm => 12.0,
            Self::Md => 14.0,
            Self::Lg => 18.0,
        }
    }

    pub const fn font_size_px(self) -> f32 {
        match self {
            Self::Xs => TypeScale::XS,
            Self::Sm => TypeScale::SM,
            Self::Md => TypeScale::BASE,
            Self::Lg => TypeScale::MD,
        }
    }

    pub const fn icon_size_px(self) -> f32 {
        match self {
            Self::Xs => 13.0,
            Self::Sm => 14.0,
            Self::Md => 16.0,
            Self::Lg => 18.0,
        }
    }
}

#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    variant: ButtonVariant,
    size: ButtonSize,
    leading_icon: Option<IconName>,
    trailing_icon: Option<IconName>,
    kbd: Option<SharedString>,
    loading: bool,
    disabled: bool,
    block: bool,
    tab_stop: bool,
    on_click: Option<ClickHandler>,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            variant: ButtonVariant::Primary,
            size: ButtonSize::Md,
            leading_icon: None,
            trailing_icon: None,
            kbd: None,
            loading: false,
            disabled: false,
            block: false,
            tab_stop: false,
            on_click: None,
        }
    }

    pub fn primary(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::Primary)
    }

    pub fn secondary(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::Secondary)
    }

    pub fn outline(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::Outline)
    }

    pub fn ghost(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::Ghost)
    }

    pub fn danger(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::Danger)
    }

    pub fn danger_ghost(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::DangerGhost)
    }

    pub fn link(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::Link)
    }

    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    pub fn size(mut self, size: ButtonSize) -> Self {
        self.size = size;
        self
    }

    pub fn leading_icon(mut self, icon: IconName) -> Self {
        self.leading_icon = Some(icon);
        self
    }

    pub fn trailing_icon(mut self, icon: IconName) -> Self {
        self.trailing_icon = Some(icon);
        self
    }

    pub fn kbd(mut self, keys: impl Into<SharedString>) -> Self {
        self.kbd = Some(keys.into());
        self
    }

    pub fn loading(mut self, loading: bool) -> Self {
        self.loading = loading;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn block(mut self, block: bool) -> Self {
        self.block = block;
        self
    }

    /// Lets Tab reach the button, and Space or Enter press it.
    pub fn tab_stop(mut self, tab_stop: bool) -> Self {
        self.tab_stop = tab_stop;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let is_disabled = self.disabled || self.loading;

        let (bg, hover_bg, fg, border) = match self.variant {
            ButtonVariant::Primary => (
                colors.accent,
                colors.accent_hover,
                colors.accent_fg,
                colors.input_bg,
            ),
            ButtonVariant::Secondary => (
                colors.surface_2,
                colors.surface_3,
                colors.text_1,
                colors.input_bg,
            ),
            ButtonVariant::Outline => (
                colors.input_bg,
                colors.surface_2,
                colors.text_1,
                colors.input,
            ),
            ButtonVariant::Ghost => (
                colors.input_bg,
                colors.surface_2,
                colors.text_1,
                colors.input_bg,
            ),
            ButtonVariant::Danger => (
                colors.danger_solid,
                colors.danger_solid_hover,
                colors.danger_solid_fg,
                colors.input_bg,
            ),
            ButtonVariant::DangerGhost => (
                colors.input_bg,
                colors.danger.soft,
                colors.danger.text,
                colors.input_bg,
            ),
            ButtonVariant::Link => (
                colors.input_bg,
                colors.input_bg,
                colors.text_1,
                colors.input_bg,
            ),
        };

        let gap_px = if self.size == ButtonSize::Xs {
            4.0
        } else {
            6.0
        };
        let icon_size = self.size.icon_size_px();
        let pad_left = if self.leading_icon.is_some() || self.loading {
            (self.size.padding_x_px() - 2.0).max(6.0)
        } else {
            self.size.padding_x_px()
        };
        let pad_right = if self.trailing_icon.is_some() {
            (self.size.padding_x_px() - 2.0).max(6.0)
        } else {
            self.size.padding_x_px()
        };

        let mut el = div()
            .id(self.id)
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap(px(gap_px))
            .text_size(px(self.size.font_size_px()))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .bg(bg)
            .whitespace_nowrap();

        if self.variant == ButtonVariant::Link {
            el = el.hover(|style| style.underline());
        } else {
            el = el
                .h(px(self.size.height_px()))
                .pl(px(pad_left))
                .pr(px(pad_right))
                .rounded(px(Radius::FULL))
                .border_1()
                .border_color(border);
        }

        if self.block {
            el = el.w_full();
        }

        if self.tab_stop && !is_disabled {
            let focus_ring = tokens.shadows.focus_ring;
            // A shadow shows through a button that has no background of its own.
            let focus_bg = composite_over(bg, colors.bg);
            el = el
                .tab_index(0)
                .focus_visible(move |style| style.bg(focus_bg).shadow(focus_ring));
        }

        if is_disabled {
            el = el.opacity(0.5).cursor(CursorStyle::OperationNotAllowed);
        } else {
            // One step past the hover fill, so a press shows before its result does.
            let pressed_bg = mix_srgb(fg, 0.12, hover_bg);
            el = el
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .active(move |style| style.bg(pressed_bg));
            if let Some(handler) = self.on_click {
                el = el.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        if self.loading {
            el = el.child(Spinner::new().size(icon_size).color(fg));
        } else if let Some(icon) = self.leading_icon {
            el = el.child(Icon::new(icon).size(icon_size).color(fg));
        }

        el = el.child(self.label);

        if let Some(icon) = self.trailing_icon {
            el = el.child(Icon::new(icon).size(icon_size).color(fg));
        }

        if let Some(keys) = self.kbd {
            let inverted = matches!(self.variant, ButtonVariant::Primary | ButtonVariant::Danger);
            el = el.child(Kbd::new(keys).inverted(inverted));
        }

        el
    }
}

#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: IconName,
    size_px: f32,
    icon_size_px: f32,
    active: bool,
    disabled: bool,
    tab_stop: bool,
    tooltip: Option<SharedString>,
    shortcut: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl IconButton {
    pub fn new(id: impl Into<ElementId>, icon: IconName) -> Self {
        Self {
            id: id.into(),
            icon,
            size_px: ControlHeight::SM,
            icon_size_px: 16.0,
            active: false,
            disabled: false,
            tab_stop: false,
            tooltip: None,
            shortcut: None,
            on_click: None,
        }
    }

    pub fn size(mut self, size_px: f32) -> Self {
        self.size_px = size_px;
        self
    }

    pub fn icon_size(mut self, icon_size_px: f32) -> Self {
        self.icon_size_px = icon_size_px;
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Lets Tab reach the button, and Space or Enter press it.
    pub fn tab_stop(mut self, tab_stop: bool) -> Self {
        self.tab_stop = tab_stop;
        self
    }

    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    pub fn shortcut(mut self, keys: impl Into<SharedString>) -> Self {
        self.shortcut = Some(keys.into());
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let focus_ring = tokens.shadows.focus_ring;
        let Self {
            id,
            icon,
            icon_size_px,
            active,
            disabled,
            ..
        } = self;

        let mut el = div()
            .id(id.clone())
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(self.size_px))
            .rounded(px(Radius::MD));

        if disabled {
            el = el.opacity(0.5).cursor(CursorStyle::OperationNotAllowed);
        } else {
            el = el.cursor_pointer();
            if self.tab_stop {
                el = el
                    .tab_index(0)
                    .focus_visible(move |style| style.shadow(focus_ring));
            }
            if let Some(handler) = self.on_click {
                el = el.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        if let Some(tip_text) = self.tooltip {
            let shortcut = self.shortcut;
            el = el.role(Role::Button).aria_label(tip_text.clone());
            el = el.tooltip(move |_window, cx| {
                crate::components::tooltip::tooltip_view(tip_text.clone(), shortcut.clone(), cx)
            });
        }

        HoverFade::new((id, "fade"), el, active, move |el, emphasis| {
            let strength = if disabled {
                emphasis.selected
            } else {
                emphasis.strongest()
            };
            el.bg(colors.surface_2.opacity(strength)).child(
                Icon::new(icon).size(icon_size_px).color(mix_srgb(
                    colors.text_1,
                    strength,
                    colors.text_2,
                )),
            )
        })
    }
}

#[derive(IntoElement)]
pub struct TextLink {
    id: ElementId,
    label: SharedString,
    on_click: Option<ClickHandler>,
}

impl TextLink {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            on_click: None,
        }
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for TextLink {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut el = div()
            .id(self.id)
            .text_size(px(TypeScale::BASE))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.info.text)
            .cursor_pointer()
            .hover(|style| style.underline())
            .child(self.label);

        if let Some(handler) = self.on_click {
            el = el.on_click(move |event, window, cx| handler(event, window, cx));
        }

        el
    }
}
