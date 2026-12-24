use gpui::{
    AnyElement, App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::theme::NoonAppExt;
use crate::tokens::Radius;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct ListRow {
    id: ElementId,
    selected: bool,
    active: bool,
    hairline_bottom: bool,
    leading: Option<AnyElement>,
    trailing: Option<AnyElement>,
    children: Vec<AnyElement>,
    on_click: Option<ClickHandler>,
}

impl ListRow {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            selected: false,
            active: false,
            hairline_bottom: false,
            leading: None,
            trailing: None,
            children: Vec::new(),
            on_click: None,
        }
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn hairline_bottom(mut self, show: bool) -> Self {
        self.hairline_bottom = show;
        self
    }

    pub fn leading(mut self, leading: impl IntoElement) -> Self {
        self.leading = Some(leading.into_any_element());
        self
    }

    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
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

impl RenderOnce for ListRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let bg = if self.selected {
            colors.surface_3
        } else if self.active {
            colors.surface_2
        } else {
            colors.input_bg
        };
        let hover_bg = if self.selected {
            colors.surface_3
        } else {
            colors.surface_2
        };

        let mut row = div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(10.0))
            .w_full()
            .min_w_0()
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(Radius::MD))
            .bg(bg)
            .text_color(colors.text_1)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg));

        if let Some(handler) = self.on_click {
            row = row.on_click(move |event, window, cx| handler(event, window, cx));
        }

        if let Some(leading) = self.leading {
            row = row.child(div().flex_shrink_0().child(leading));
        }

        row = row.child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .children(self.children),
        );

        if let Some(trailing) = self.trailing {
            row = row.child(div().flex_shrink_0().child(trailing));
        }

        if self.hairline_bottom {
            div()
                .flex()
                .flex_col()
                .w_full()
                .child(row)
                .child(div().mx(px(12.0)).h(px(1.0)).bg(colors.border))
                .into_any_element()
        } else {
            row.into_any_element()
        }
    }
}
