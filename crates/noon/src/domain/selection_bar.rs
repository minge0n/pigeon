use gpui::{
    AnyElement, App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, deferred, div, px,
};

use crate::components::button::{Button, ButtonSize, ButtonVariant, IconButton};
use crate::components::kbd::Kbd;
use crate::components::tooltip::tooltip_view;
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{ControlHeight, FontWeight, Radius, TypeScale, tabular_nums};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionBarVariant {
    Inline,
    #[default]
    Floating,
}

#[derive(IntoElement)]
pub struct SelectionBarButton {
    id: ElementId,
    icon: IconName,
    label: SharedString,
    danger: bool,
    disabled: bool,
    menu_open: Option<bool>,
    compact: bool,
    shortcut: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl SelectionBarButton {
    pub fn new(id: impl Into<ElementId>, icon: IconName, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            icon,
            label: label.into(),
            danger: false,
            disabled: false,
            menu_open: None,
            compact: false,
            shortcut: None,
            on_click: None,
        }
    }

    pub fn danger(mut self, danger: bool) -> Self {
        self.danger = danger;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn menu_open(mut self, open: bool) -> Self {
        self.menu_open = Some(open);
        self
    }

    /// Shows the icon alone and moves the label into the tooltip, for narrow panes.
    pub fn compact(mut self, compact: bool) -> Self {
        self.compact = compact;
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

impl RenderOnce for SelectionBarButton {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        if self.compact {
            let mut button = IconButton::new(self.id, self.icon)
                .icon_size(15.0)
                .disabled(self.disabled)
                .tooltip(self.label);
            if let Some(keys) = self.shortcut {
                button = button.shortcut(keys);
            }
            if let Some(handler) = self.on_click {
                button = button.on_click(move |event, window, cx| handler(event, window, cx));
            }
            return button.into_any_element();
        }

        let variant = if self.danger {
            ButtonVariant::DangerGhost
        } else {
            ButtonVariant::Outline
        };
        let tip = self.label.clone();
        let tip_id = self.id.clone();
        let mut btn = Button::new(self.id, self.label)
            .variant(variant)
            .size(ButtonSize::Sm)
            .leading_icon(self.icon)
            .disabled(self.disabled);
        if self.menu_open.is_some() {
            btn = btn.trailing_icon(IconName::ChevronDown);
        }
        if let Some(handler) = self.on_click {
            btn = btn.on_click(move |event, window, cx| handler(event, window, cx));
        }
        let Some(keys) = self.shortcut else {
            return btn.into_any_element();
        };
        div()
            .id((tip_id, "tip"))
            .tooltip(move |_, cx| tooltip_view(tip.clone(), Some(keys.clone()), cx))
            .child(btn)
            .into_any_element()
    }
}

#[derive(IntoElement)]
pub struct SelectionBar {
    variant: SelectionBarVariant,
    count: usize,
    clear_id: ElementId,
    clear_label: SharedString,
    actions: Vec<AnyElement>,
    on_clear: Option<ClickHandler>,
}

impl SelectionBar {
    pub fn new(count: usize) -> Self {
        Self {
            variant: SelectionBarVariant::Floating,
            count,
            clear_id: "selection-clear".into(),
            clear_label: "Clear".into(),
            actions: Vec::new(),
            on_clear: None,
        }
    }

    pub fn variant(mut self, variant: SelectionBarVariant) -> Self {
        self.variant = variant;
        self
    }

    pub fn clear_id(mut self, id: impl Into<ElementId>) -> Self {
        self.clear_id = id.into();
        self
    }

    pub fn clear_label(mut self, label: impl Into<SharedString>) -> Self {
        self.clear_label = label.into();
        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());
        self
    }

    pub fn on_clear(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_clear = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for SelectionBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;

        let mut count_num = div()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(colors.text_1)
            .child(self.count.to_string());
        count_num.style().text.font_features = Some(tabular_nums());

        let count_block = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(4.0))
            .text_size(px(TypeScale::SM))
            .text_color(colors.text_2)
            .whitespace_nowrap()
            .child(count_num)
            .child("selected");

        let hover_bg = colors.surface_2;
        let hover_fg = colors.text_1;
        let mut clear_btn = div()
            .id(self.clear_id)
            .ml_auto()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .h(px(ControlHeight::SM))
            .px(px(10.0))
            .rounded(px(Radius::FULL))
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_2)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
            .child(self.clear_label)
            .child(Kbd::new("Esc"))
            .child(Icon::new(IconName::X).size(14.0).color(colors.text_3));
        if let Some(handler) = self.on_clear {
            clear_btn = clear_btn.on_click(move |event, window, cx| handler(event, window, cx));
        }

        let actions_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .children(self.actions);

        let base = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(count_block)
            .child(actions_row)
            .child(clear_btn);

        match self.variant {
            SelectionBarVariant::Inline => base
                .w_full()
                .flex_wrap()
                .py(px(8.0))
                .pl(px(14.0))
                .pr(px(10.0))
                .border_t_1()
                .border_color(colors.border)
                .bg(colors.surface),
            SelectionBarVariant::Floating => base
                .py(px(6.0))
                .pl(px(16.0))
                .pr(px(6.0))
                .rounded(px(Radius::FULL))
                .bg(colors.surface)
                .shadow(tokens.shadows.popover),
        }
    }
}

#[derive(IntoElement)]
pub struct SelectionBarDock {
    bar: SelectionBar,
}

impl SelectionBarDock {
    pub fn new(bar: SelectionBar) -> Self {
        Self { bar }
    }

    pub fn into_deferred(self) -> impl IntoElement {
        deferred(self).with_priority(30)
    }
}

impl RenderOnce for SelectionBarDock {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(20.0))
            .flex()
            .justify_center()
            .px(px(16.0))
            .child(self.bar.variant(SelectionBarVariant::Floating))
    }
}
