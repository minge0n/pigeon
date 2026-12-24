use gpui::{
    AnyElement, App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::toolbar::MAX_PRIMARY_TOOLBAR_SLOTS;
use crate::icons::{ICON_MAX_SIZE_PX, Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, Layout, Radius, TypeScale, tabular_nums};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct Page {
    wide: bool,
    pad_x_px: f32,
    children: Vec<AnyElement>,
}

impl Page {
    pub fn new() -> Self {
        Self {
            wide: false,
            pad_x_px: 40.0,
            children: Vec::new(),
        }
    }

    pub fn wide(mut self, wide: bool) -> Self {
        self.wide = wide;
        self
    }

    pub fn pad_x(mut self, pad_x_px: f32) -> Self {
        self.pad_x_px = pad_x_px.max(16.0);
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }

    pub fn max_width_px(&self) -> f32 {
        if self.wide {
            Layout::PAGE_WIDE_MAX_W
        } else {
            Layout::PAGE_MAX_W
        }
    }
}

impl Default for Page {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Page {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let max_w = self.max_width_px() + self.pad_x_px * 2.0;
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .max_w(px(max_w))
            .mx_auto()
            .px(px(self.pad_x_px))
            .pb(px(96.0))
            .bg(cx.noon().colors.bg)
            .text_color(cx.noon().colors.text_1)
            .children(self.children)
    }
}

#[derive(IntoElement)]
pub struct PageHeader {
    title: SharedString,
    description: Option<SharedString>,
    primary_actions: Vec<AnyElement>,
    overflow_action: Option<AnyElement>,
    children: Vec<AnyElement>,
}

impl PageHeader {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            description: None,
            primary_actions: Vec::with_capacity(MAX_PRIMARY_TOOLBAR_SLOTS),
            overflow_action: None,
            children: Vec::new(),
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        if self.primary_actions.len() < MAX_PRIMARY_TOOLBAR_SLOTS {
            self.primary_actions.push(action.into_any_element());
        }
        self
    }

    pub fn overflow(mut self, overflow: impl IntoElement) -> Self {
        self.overflow_action = Some(overflow.into_any_element());
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }

    pub fn primary_action_count(&self) -> usize {
        self.primary_actions.len()
    }
}

impl RenderOnce for PageHeader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut title_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(TypeScale::DISPLAY))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(colors.text_1)
                    .child(self.title),
            );

        if !self.primary_actions.is_empty() || self.overflow_action.is_some() {
            let mut actions = div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(6.0))
                .children(self.primary_actions);
            if let Some(overflow) = self.overflow_action {
                actions = actions.child(overflow);
            }
            title_row = title_row.child(actions);
        }

        let mut header = div()
            .flex()
            .flex_col()
            .pt(px(32.0))
            .mb(px(28.0))
            .child(title_row);

        if let Some(desc) = self.description {
            header = header.child(
                div()
                    .mt(px(6.0))
                    .text_size(px(TypeScale::MD))
                    .text_color(colors.text_2)
                    .child(desc),
            );
        }

        if !self.children.is_empty() {
            header = header.child(
                div()
                    .mt(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .children(self.children),
            );
        }

        header
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskGroupTone {
    #[default]
    Default,
    Danger,
    Accent,
    Muted,
}

#[derive(IntoElement)]
pub struct TaskGroup {
    id: ElementId,
    title: Option<SharedString>,
    count: usize,
    tone: TaskGroupTone,
    collapsible: bool,
    collapsed: bool,
    hint: Option<SharedString>,
    aside: Option<AnyElement>,
    empty: Option<AnyElement>,
    on_toggle: Option<ClickHandler>,
    children: Vec<AnyElement>,
}

impl TaskGroup {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            title: None,
            count: 0,
            tone: TaskGroupTone::Default,
            collapsible: false,
            collapsed: false,
            hint: None,
            aside: None,
            empty: None,
            on_toggle: None,
            children: Vec::new(),
        }
    }

    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn count(mut self, count: usize) -> Self {
        self.count = count;
        self
    }

    pub fn tone(mut self, tone: TaskGroupTone) -> Self {
        self.tone = tone;
        self
    }

    pub fn collapsible(mut self, collapsible: bool) -> Self {
        self.collapsible = collapsible;
        self
    }

    pub fn collapsed(mut self, collapsed: bool) -> Self {
        self.collapsed = collapsed;
        self
    }

    pub fn hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn aside(mut self, aside: impl IntoElement) -> Self {
        self.aside = Some(aside.into_any_element());
        self
    }

    pub fn empty(mut self, empty: impl IntoElement) -> Self {
        self.empty = Some(empty.into_any_element());
        self
    }

    pub fn on_toggle(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.collapsible = true;
        self.on_toggle = Some(Box::new(handler));
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }
}

impl RenderOnce for TaskGroup {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let header_fg = match self.tone {
            TaskGroupTone::Default => colors.text_2,
            TaskGroupTone::Danger => colors.danger.text,
            TaskGroupTone::Accent => colors.text_1,
            TaskGroupTone::Muted => colors.text_3,
        };
        let count_fg = if self.tone == TaskGroupTone::Danger {
            colors.danger.text
        } else {
            colors.text_3
        };

        let mut section = div().flex().flex_col().mb(px(28.0)).min_w_0();

        if let Some(title) = self.title {
            let mut count_el = div()
                .text_size(px(TypeScale::SM))
                .font_weight(FontWeight::REGULAR)
                .text_color(count_fg)
                .px(px(4.0))
                .child(self.count.to_string());
            count_el.style().text.font_features = Some(tabular_nums());

            let title_el = div()
                .text_size(px(TypeScale::BASE))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(header_fg)
                .child(title);

            let mut header = div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .min_h(px(32.0))
                .mb(px(4.0));

            if self.collapsible {
                let chevron = if self.collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                };
                let hover_bg = colors.surface_2;
                let mut toggle = div()
                    .id(self.id)
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(28.0))
                    .ml(px(-6.0))
                    .pl(px(4.0))
                    .pr(px(8.0))
                    .rounded(px(Radius::SM))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .child(Icon::new(chevron).size(14.0).color(colors.text_3))
                    .child(title_el);
                if self.count > 0 {
                    toggle = toggle.child(count_el);
                }
                if let Some(handler) = self.on_toggle {
                    toggle = toggle.on_click(move |event, window, cx| handler(event, window, cx));
                }
                header = header.child(toggle);
            } else {
                header = header.child(title_el);
                if self.count > 0 {
                    header = header.child(count_el);
                }
            }

            if let Some(hint) = self.hint {
                header = header.child(
                    div()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(hint),
                );
            }

            if let Some(aside) = self.aside {
                header = header.child(
                    div()
                        .ml_auto()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(aside),
                );
            }

            section = section.child(header);
        }

        if !self.collapsed {
            let mut rows = div().flex().flex_col().min_w_0().children(self.children);
            if self.count == 0
                && let Some(empty) = self.empty
            {
                rows = rows.child(
                    div()
                        .py(px(12.0))
                        .text_size(px(TypeScale::SM))
                        .text_color(colors.text_3)
                        .child(empty),
                );
            }
            section = section.child(rows);
        }

        section
    }
}

#[derive(IntoElement)]
pub struct EmptyState {
    icon: Option<IconName>,
    icon_size_px: f32,
    mark: Option<AnyElement>,
    title: SharedString,
    body: Option<SharedString>,
    actions: Vec<AnyElement>,
    children: Vec<AnyElement>,
}

impl EmptyState {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            icon: None,
            icon_size_px: 22.0,
            mark: None,
            title: title.into(),
            body: None,
            actions: Vec::new(),
            children: Vec::new(),
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn icon_size(mut self, size_px: f32) -> Self {
        self.icon_size_px = size_px.clamp(14.0, ICON_MAX_SIZE_PX);
        self
    }

    pub fn mark(mut self, mark: impl IntoElement) -> Self {
        self.mark = Some(mark.into_any_element());
        self
    }

    pub fn body(mut self, body: impl Into<SharedString>) -> Self {
        self.body = Some(body.into());
        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }

    pub fn resolved_icon_size_px(&self) -> f32 {
        self.icon_size_px
    }
}

impl RenderOnce for EmptyState {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut root = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .text_center()
            .py(px(48.0))
            .px(px(20.0))
            .text_color(colors.text_2);

        if let Some(mark) = self.mark {
            root = root.child(div().mb(px(16.0)).child(mark));
        } else if let Some(icon) = self.icon {
            root = root.child(
                div()
                    .mb(px(12.0))
                    .child(Icon::new(icon).size(self.icon_size_px).color(colors.text_3)),
            );
        }

        root = root.child(
            div()
                .text_size(px(TypeScale::MD))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.text_1)
                .child(self.title),
        );

        if let Some(body) = self.body {
            root = root.child(
                div()
                    .mt(px(4.0))
                    .max_w(px(360.0))
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .child(body),
            );
        }

        if !self.actions.is_empty() {
            root = root.child(
                div()
                    .mt(px(16.0))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .children(self.actions),
            );
        }

        if !self.children.is_empty() {
            root = root.children(self.children);
        }

        root
    }
}
