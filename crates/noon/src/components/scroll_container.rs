use gpui::{
    AnyElement, App, ElementId, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    ScrollHandle, StatefulInteractiveElement, Styled, Window, div,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollAxis {
    Vertical,
    Horizontal,
    Both,
}

#[derive(IntoElement)]
pub struct ScrollContainer {
    id: ElementId,
    axis: ScrollAxis,
    handle: Option<ScrollHandle>,
    children: Vec<AnyElement>,
}

impl ScrollContainer {
    pub fn vertical(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            axis: ScrollAxis::Vertical,
            handle: None,
            children: Vec::new(),
        }
    }

    pub fn horizontal(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            axis: ScrollAxis::Horizontal,
            handle: None,
            children: Vec::new(),
        }
    }

    pub fn both(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            axis: ScrollAxis::Both,
            handle: None,
            children: Vec::new(),
        }
    }

    pub fn track_scroll(mut self, handle: &ScrollHandle) -> Self {
        self.handle = Some(handle.clone());
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }
}

impl RenderOnce for ScrollContainer {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let base = div()
            .id(self.id)
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0();
        let scrolled = match self.axis {
            ScrollAxis::Vertical => base.overflow_y_scroll(),
            ScrollAxis::Horizontal => base.overflow_x_scroll(),
            ScrollAxis::Both => base.overflow_scroll(),
        };
        match &self.handle {
            Some(handle) => scrolled.track_scroll(handle),
            None => scrolled,
        }
        .children(self.children)
    }
}
