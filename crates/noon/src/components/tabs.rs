use gpui::{
    AnyElement, App, ClickEvent, ElementId, IntoElement, ParentElement, RenderOnce, SharedString,
    Styled, Window, div, px,
};

use crate::components::segmented::{Segment, SegmentedControl, SegmentedSize};
use crate::icons::IconName;

pub struct Tab {
    segment: Segment,
}

impl Tab {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            segment: Segment::new(id, label),
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.segment = self.segment.icon(icon);
        self
    }

    pub fn count(mut self, count: usize) -> Self {
        self.segment = self.segment.count(count);
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.segment = self.segment.active(active);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.segment = self.segment.disabled(disabled);
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.segment = self.segment.on_click(handler);
        self
    }
}

#[derive(IntoElement)]
pub struct TabList {
    control: SegmentedControl,
}

impl TabList {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            control: SegmentedControl::new(id),
        }
    }

    pub fn size(mut self, size: SegmentedSize) -> Self {
        self.control = self.control.size(size);
        self
    }

    pub fn full_width(mut self, full: bool) -> Self {
        self.control = self.control.full_width(full);
        self
    }

    pub fn tab(mut self, tab: Tab) -> Self {
        self.control = self.control.segment(tab.segment);
        self
    }
}

impl RenderOnce for TabList {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        self.control
    }
}

#[derive(IntoElement)]
pub struct TabPanel {
    children: Vec<AnyElement>,
}

impl TabPanel {
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }
}

impl Default for TabPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for TabPanel {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div().flex().flex_col().min_w_0().children(self.children)
    }
}

#[derive(IntoElement)]
pub struct Tabs {
    list: TabList,
    panel: TabPanel,
}

impl Tabs {
    pub fn new(list: TabList, panel: TabPanel) -> Self {
        Self { list, panel }
    }
}

impl RenderOnce for Tabs {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .min_w_0()
            .child(self.list)
            .child(self.panel)
    }
}
