use gpui::{
    App, ClickEvent, CursorStyle, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{Radius, mix_srgb};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CheckboxState {
    #[default]
    Todo,
    Doing,
    Done,
    Canceled,
}

#[derive(IntoElement)]
pub struct Checkbox {
    id: ElementId,
    state: CheckboxState,
    priority: u8,
    size_px: f32,
    disabled: bool,
    on_click: Option<ClickHandler>,
}

impl Checkbox {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            state: CheckboxState::Todo,
            priority: 0,
            size_px: 18.0,
            disabled: false,
            on_click: None,
        }
    }

    pub fn state(mut self, state: CheckboxState) -> Self {
        self.state = state;
        self
    }

    pub fn checked(self, checked: bool) -> Self {
        self.state(if checked {
            CheckboxState::Done
        } else {
            CheckboxState::Todo
        })
    }

    pub fn priority(mut self, priority: u8) -> Self {
        self.priority = priority.min(3);
        self
    }

    pub fn size(mut self, size_px: f32) -> Self {
        self.size_px = size_px.clamp(14.0, 24.0);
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

impl RenderOnce for Checkbox {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let ring = match (self.state, self.priority) {
            (CheckboxState::Done, _) => colors.accent,
            (CheckboxState::Canceled, _) => colors.text_4,
            (_, 3) => colors.danger.base,
            (_, 2) => colors.warn.base,
            (_, 1) => colors.info.base,
            (CheckboxState::Doing, 0) => colors.info.base,
            _ => colors.border_strong,
        };

        let bg = match self.state {
            CheckboxState::Done => colors.accent,
            CheckboxState::Todo | CheckboxState::Doing if self.priority == 3 => colors.danger.soft,
            _ => colors.input_bg,
        };

        let hover_bg = match self.state {
            CheckboxState::Done => colors.accent_hover,
            _ if self.priority == 0 && self.state != CheckboxState::Doing => colors.surface_2,
            _ => mix_srgb(ring, 0.12, colors.input_bg),
        };

        let mut el = div()
            .id(self.id)
            .relative()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(self.size_px))
            .rounded(px(Radius::FULL))
            .border_2()
            .border_color(ring)
            .bg(bg);

        if self.disabled {
            el = el.opacity(0.45).cursor(CursorStyle::OperationNotAllowed);
        } else {
            el = el.cursor_pointer().hover(move |s| s.bg(hover_bg));
            if let Some(handler) = self.on_click {
                el = el.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        match self.state {
            CheckboxState::Done => {
                el = el.child(
                    Icon::new(IconName::Check)
                        .size((self.size_px - 6.0).max(12.0))
                        .color(colors.accent_fg),
                );
            }
            CheckboxState::Doing => {
                let inner = (self.size_px - 8.0).max(6.0);
                el = el.child(
                    div()
                        .w(px(inner / 2.0))
                        .h(px(inner))
                        .ml(px(inner / 2.0))
                        .rounded_r(px(Radius::FULL))
                        .bg(ring),
                );
            }
            CheckboxState::Canceled => {
                el = el.child(Icon::new(IconName::Minus).size(12.0).color(colors.text_3));
            }
            CheckboxState::Todo => {}
        }

        el
    }
}
