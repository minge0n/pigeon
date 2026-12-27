use gpui::{
    AnyElement, App, ClickEvent, CursorStyle, ElementId, InteractiveElement, IntoElement,
    ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{ControlHeight, FontWeight, Radius, TypeScale, tabular_nums};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct MenuHint {
    text: SharedString,
}

impl MenuHint {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into() }
    }
}

impl RenderOnce for MenuHint {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut el = div()
            .ml_auto()
            .pl(px(12.0))
            .text_size(px(TypeScale::XS))
            .text_color(cx.noon().colors.text_3)
            .whitespace_nowrap()
            .child(self.text);
        el.style().text.font_features = Some(tabular_nums());
        el
    }
}

#[derive(IntoElement)]
pub struct MenuSeparator;

impl MenuSeparator {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MenuSeparator {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for MenuSeparator {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .h(px(1.0))
            .my(px(6.0))
            .mx(px(10.0))
            .bg(cx.noon().colors.border)
    }
}

#[derive(IntoElement)]
pub struct MenuLabel {
    text: SharedString,
}

impl MenuLabel {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into() }
    }
}

impl RenderOnce for MenuLabel {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .px(px(10.0))
            .pt(px(8.0))
            .pb(px(4.0))
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.noon().colors.text_3)
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(self.text)
    }
}

#[derive(IntoElement)]
pub struct MenuItem {
    id: ElementId,
    label: SharedString,
    icon: Option<IconName>,
    leading: Option<AnyElement>,
    hint: Option<AnyElement>,
    trailing: Option<AnyElement>,
    active: bool,
    selected: bool,
    danger: bool,
    disabled: bool,
    dense: bool,
    on_click: Option<ClickHandler>,
}

impl MenuItem {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            leading: None,
            hint: None,
            trailing: None,
            active: false,
            selected: false,
            danger: false,
            disabled: false,
            dense: false,
            on_click: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn leading(mut self, element: impl IntoElement) -> Self {
        self.leading = Some(element.into_any_element());
        self
    }

    pub fn hint(mut self, hint: impl IntoElement) -> Self {
        self.hint = Some(hint.into_any_element());
        self
    }

    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn danger(mut self, danger: bool) -> Self {
        self.danger = danger;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Row height of a native macOS menu, for menus with many commands.
    pub fn dense(mut self, dense: bool) -> Self {
        self.dense = dense;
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

impl RenderOnce for MenuItem {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let fg = if self.danger {
            colors.danger.text
        } else {
            colors.text_1
        };
        let icon_fg = if self.danger {
            colors.danger.text
        } else if self.selected {
            colors.text_1
        } else {
            colors.text_2
        };
        let hover_bg = if self.danger {
            colors.danger.soft
        } else {
            colors.surface_2
        };

        let (min_height, padding_y, font_size) = if self.dense {
            (ControlHeight::SM, 4.0, TypeScale::SM)
        } else {
            (ControlHeight::MD, 6.0, TypeScale::BASE)
        };
        let selector = format!("menu-item-{}", self.label);
        let mut el = div()
            .id(self.id)
            .debug_selector(move || selector)
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(10.0))
            .w_full()
            .min_h(px(min_height))
            .px(px(10.0))
            .py(px(padding_y))
            .rounded(px(Radius::MD))
            .text_size(px(font_size))
            .font_weight(if self.selected {
                FontWeight::MEDIUM
            } else {
                FontWeight::REGULAR
            })
            .text_color(fg);

        if self.active {
            el = el.bg(hover_bg);
        }

        if self.disabled {
            el = el.opacity(0.5).cursor(CursorStyle::OperationNotAllowed);
        } else {
            el = el.cursor_pointer().hover(move |s| s.bg(hover_bg));
            if let Some(handler) = self.on_click {
                el = el.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        if let Some(leading) = self.leading {
            el = el.child(leading);
        } else if let Some(icon) = self.icon {
            el = el.child(Icon::new(icon).size(16.0).color(icon_fg));
        }

        el = el.child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(self.label),
        );

        if let Some(hint) = self.hint {
            el = el.child(hint);
        }
        if let Some(trailing) = self.trailing {
            el = el.child(trailing);
        }

        el
    }
}
