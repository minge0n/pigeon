use gpui::{
    App, ClickEvent, CursorStyle, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, Role, SharedString, StatefulInteractiveElement, Styled, Toggled, Window, div, px,
};

use crate::components::tooltip::tooltip_view;
use crate::theme::NoonAppExt;
use crate::tokens::{ControlHeight, FontWeight, Radius, TypeScale, composite_over};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// One choice of a set in which several can be on, such as the days of a week.
#[derive(IntoElement)]
pub struct ToggleChip {
    id: ElementId,
    label: SharedString,
    is_on: bool,
    locked_because: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl ToggleChip {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            is_on: false,
            locked_because: None,
            on_click: None,
        }
    }

    pub fn on(mut self, is_on: bool) -> Self {
        self.is_on = is_on;
        self
    }

    /// Keeps the chip as it is and says why in its tooltip.
    pub fn locked_because(mut self, reason: Option<impl Into<SharedString>>) -> Self {
        self.locked_because = reason.map(Into::into);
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

impl RenderOnce for ToggleChip {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let (bg, hover_bg, fg, border) = if self.is_on {
            (
                colors.accent,
                colors.accent_hover,
                colors.accent_fg,
                colors.accent,
            )
        } else {
            (
                colors.input_bg,
                colors.surface_2,
                colors.text_2,
                colors.input,
            )
        };
        let focus_bg = composite_over(bg, colors.bg);
        let focus_ring = tokens.shadows.focus_ring;
        let selector = self.id.clone();
        let chip = div()
            .id(self.id)
            .debug_selector(move || selector.to_string())
            .h(px(ControlHeight::SM))
            .min_w(px(ControlHeight::LG))
            .px(px(10.0))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded(px(Radius::FULL))
            .border_1()
            .border_color(border)
            .bg(bg)
            .text_size(px(TypeScale::SM))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .whitespace_nowrap()
            .role(Role::CheckBox)
            .aria_label(self.label.clone())
            .aria_toggled(if self.is_on {
                Toggled::True
            } else {
                Toggled::False
            })
            .tab_index(0)
            .focus_visible(move |style| style.bg(focus_bg).shadow(focus_ring))
            .child(self.label);
        if let Some(reason) = self.locked_because {
            return chip
                .cursor(CursorStyle::OperationNotAllowed)
                .tooltip(move |_, cx| tooltip_view(reason.clone(), None, cx));
        }
        let chip = chip.cursor_pointer().hover(move |style| style.bg(hover_bg));
        match self.on_click {
            Some(handler) => chip.on_click(move |event, window, cx| handler(event, window, cx)),
            None => chip,
        }
    }
}
