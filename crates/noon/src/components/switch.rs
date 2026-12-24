use gpui::{
    App, ClickEvent, CursorStyle, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::theme::{NoonAppExt, ThemeScheme};
use crate::tokens::Radius;
use crate::utils::motion::MotionExt;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct Switch {
    id: ElementId,
    checked: bool,
    disabled: bool,
    tab_stop: bool,
    on_click: Option<ClickHandler>,
}

impl Switch {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            checked: false,
            disabled: false,
            tab_stop: false,
            on_click: None,
        }
    }

    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Lets Tab reach the switch, and Space or Enter flip it.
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

impl RenderOnce for Switch {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let track_bg = if self.checked {
            colors.accent
        } else {
            colors.border_strong
        };
        let thumb_bg = if self.checked {
            colors.accent_fg
        } else if tokens.scheme == ThemeScheme::Dark {
            colors.text_1
        } else {
            colors.bg
        };

        let thumb = div()
            .size(px(16.0))
            .rounded(px(Radius::FULL))
            .bg(thumb_bg)
            .spring_to(
                "switch-thumb",
                if self.checked { 14.0 } else { 0.0 },
                |thumb, offset| thumb.ml(px(offset)),
            );

        let mut el = div()
            .id(self.id)
            .flex()
            .flex_shrink_0()
            .items_center()
            .w(px(34.0))
            .h(px(20.0))
            .p(px(2.0))
            .rounded(px(Radius::FULL))
            .bg(track_bg)
            .child(thumb);

        if self.disabled {
            el = el.opacity(0.5).cursor(CursorStyle::OperationNotAllowed);
        } else {
            el = el.cursor_pointer();
            if self.tab_stop {
                let focus_ring = tokens.shadows.focus_ring;
                el = el
                    .tab_index(0)
                    .focus_visible(move |style| style.shadow(focus_ring));
            }
            if let Some(handler) = self.on_click {
                el = el.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        el
    }
}
