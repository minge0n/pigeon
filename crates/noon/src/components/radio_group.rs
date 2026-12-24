use gpui::{
    App, ClickEvent, CursorStyle, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, Radius, TypeScale};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct Radio {
    id: ElementId,
    label: SharedString,
    description: Option<SharedString>,
    checked: bool,
    disabled: bool,
    on_click: Option<ClickHandler>,
}

impl Radio {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            description: None,
            checked: false,
            disabled: false,
            on_click: None,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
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

impl RenderOnce for Radio {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mark = if self.checked {
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(18.0))
                .rounded(px(Radius::FULL))
                .bg(colors.accent)
                .child(div().size(px(7.0)).rounded(px(Radius::FULL)).bg(colors.bg))
        } else {
            div()
                .flex_shrink_0()
                .size(px(18.0))
                .rounded(px(Radius::FULL))
                .border_2()
                .border_color(colors.border_strong)
        };

        let mut text_col = div().flex().flex_col().min_w_0().gap(px(2.0)).child(
            div()
                .text_size(px(TypeScale::BASE))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.text_1)
                .child(self.label),
        );
        if let Some(desc) = self.description {
            text_col = text_col.child(
                div()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .child(desc),
            );
        }

        let mut row = div()
            .id(self.id)
            .flex()
            .items_start()
            .gap(px(10.0))
            .child(div().pt(px(1.0)).child(mark))
            .child(text_col);

        if self.disabled {
            row = row.opacity(0.5).cursor(CursorStyle::OperationNotAllowed);
        } else {
            row = row.cursor_pointer();
            if let Some(handler) = self.on_click {
                row = row.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        row
    }
}

#[derive(IntoElement)]
pub struct RadioGroup {
    inline: bool,
    options: Vec<Radio>,
}

impl RadioGroup {
    pub fn new() -> Self {
        Self {
            inline: false,
            options: Vec::new(),
        }
    }

    pub fn inline(mut self, inline: bool) -> Self {
        self.inline = inline;
        self
    }

    pub fn option(mut self, option: Radio) -> Self {
        self.options.push(option);
        self
    }
}

impl Default for RadioGroup {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for RadioGroup {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let base = div().flex().gap(px(if self.inline { 16.0 } else { 10.0 }));
        if self.inline {
            base.flex_row().items_center().children(self.options)
        } else {
            base.flex_col().children(self.options)
        }
    }
}
