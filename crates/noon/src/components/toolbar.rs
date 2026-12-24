use gpui::{AnyElement, App, IntoElement, ParentElement, RenderOnce, Styled, Window, div, px};

pub const MAX_PRIMARY_TOOLBAR_SLOTS: usize = 3;

#[derive(IntoElement)]
pub struct Toolbar {
    primary_slots: Vec<AnyElement>,
    overflow_slot: Option<AnyElement>,
    gap_px: f32,
}

impl Toolbar {
    pub fn new() -> Self {
        Self {
            primary_slots: Vec::with_capacity(MAX_PRIMARY_TOOLBAR_SLOTS),
            overflow_slot: None,
            gap_px: 6.0,
        }
    }

    pub fn primary(mut self, element: impl IntoElement) -> Self {
        if self.primary_slots.len() < MAX_PRIMARY_TOOLBAR_SLOTS {
            self.primary_slots.push(element.into_any_element());
        }
        self
    }

    pub fn overflow(mut self, element: impl IntoElement) -> Self {
        self.overflow_slot = Some(element.into_any_element());
        self
    }

    pub fn gap(mut self, gap_px: f32) -> Self {
        self.gap_px = gap_px;
        self
    }

    pub fn primary_count(&self) -> usize {
        self.primary_slots.len()
    }
}

impl Default for Toolbar {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Toolbar {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut row = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(self.gap_px))
            .children(self.primary_slots);

        if let Some(overflow) = self.overflow_slot {
            row = row.child(overflow);
        }

        row
    }
}
