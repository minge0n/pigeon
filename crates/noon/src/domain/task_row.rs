use gpui::{
    AnyElement, App, BoxShadow, ClickEvent, ElementId, InteractiveElement, IntoElement,
    ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div,
    point, px,
};

use crate::components::avatar::{Avatar, AvatarSize, AvatarStack};
use crate::components::button::IconButton;
use crate::components::checkbox::{Checkbox, CheckboxState};
use crate::components::dot::Dot;
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, ProjectHue, Radius, TypeScale, tabular_nums};
use crate::utils::motion::TASK_COMPLETE_MS;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

pub const TASK_ROW_COMPLETE_MS: u64 = TASK_COMPLETE_MS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskRowDateTone {
    #[default]
    Default,
    Overdue,
    Today,
    Soon,
    Imminent,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRowDate {
    pub label: SharedString,
    pub tone: TaskRowDateTone,
    pub full: Option<SharedString>,
}

impl TaskRowDate {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            tone: TaskRowDateTone::Default,
            full: None,
        }
    }

    pub fn tone(mut self, tone: TaskRowDateTone) -> Self {
        self.tone = tone;
        self
    }

    pub fn full(mut self, full: impl Into<SharedString>) -> Self {
        self.full = Some(full.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRowPerson {
    pub id: SharedString,
    pub name: SharedString,
    pub hue: Option<ProjectHue>,
}

impl TaskRowPerson {
    pub fn new(id: impl Into<SharedString>, name: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            hue: None,
        }
    }

    pub fn hue(mut self, hue: ProjectHue) -> Self {
        self.hue = Some(hue);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRowProject {
    pub name: SharedString,
    pub hue: ProjectHue,
}

impl TaskRowProject {
    pub fn new(name: impl Into<SharedString>, hue: ProjectHue) -> Self {
        Self {
            name: name.into(),
            hue,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRowEstimate {
    pub label: SharedString,
    pub tip: Option<SharedString>,
}

impl TaskRowEstimate {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            tip: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskRowMetaTone {
    #[default]
    Default,
    Warn,
    Running,
}

#[derive(IntoElement)]
pub struct TaskRowMetaItem {
    text: SharedString,
    icon: Option<IconName>,
    tone: TaskRowMetaTone,
}

impl TaskRowMetaItem {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            icon: None,
            tone: TaskRowMetaTone::Default,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn tone(mut self, tone: TaskRowMetaTone) -> Self {
        self.tone = tone;
        self
    }
}

impl RenderOnce for TaskRowMetaItem {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let fg = match self.tone {
            TaskRowMetaTone::Default => colors.text_3,
            TaskRowMetaTone::Warn => colors.warn.text,
            TaskRowMetaTone::Running => colors.info.text,
        };
        let mut el = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(4.0))
            .h(px(20.0))
            .text_size(px(TypeScale::SM))
            .text_color(fg)
            .whitespace_nowrap();
        el.style().text.font_features = Some(tabular_nums());

        if let Some(icon) = self.icon {
            el = el.child(Icon::new(icon).size(13.0).color(fg));
        }

        el.child(self.text)
    }
}

#[derive(IntoElement)]
pub struct TaskRow {
    id: ElementId,
    title: SharedString,
    subtitle: Option<SharedString>,
    status: CheckboxState,
    priority: u8,
    completing: bool,
    selected: bool,
    picked: bool,
    context: bool,
    read_only: bool,
    has_notes: bool,
    date: Option<TaskRowDate>,
    fixed: bool,
    waiting_on: usize,
    blocking: usize,
    timer: Option<SharedString>,
    estimate: Option<TaskRowEstimate>,
    postponed: usize,
    project: Option<TaskRowProject>,
    assignees: Vec<TaskRowPerson>,
    leading: Option<AnyElement>,
    meta_start: Vec<AnyElement>,
    meta_end: Vec<AnyElement>,
    actions: Vec<AnyElement>,
    hairline_bottom: bool,
    on_click: Option<ClickHandler>,
    on_toggle: Option<ClickHandler>,
    on_open: Option<ClickHandler>,
    open_icon: IconName,
}

impl TaskRow {
    pub fn new(id: impl Into<ElementId>, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            subtitle: None,
            status: CheckboxState::Todo,
            priority: 0,
            completing: false,
            selected: false,
            picked: false,
            context: false,
            read_only: false,
            has_notes: false,
            date: None,
            fixed: false,
            waiting_on: 0,
            blocking: 0,
            timer: None,
            estimate: None,
            postponed: 0,
            project: None,
            assignees: Vec::new(),
            leading: None,
            meta_start: Vec::new(),
            meta_end: Vec::new(),
            actions: Vec::new(),
            hairline_bottom: true,
            on_click: None,
            on_toggle: None,
            on_open: None,
            open_icon: IconName::ChevronRight,
        }
    }

    pub fn subtitle(mut self, subtitle: impl Into<SharedString>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    pub fn status(mut self, status: CheckboxState) -> Self {
        self.status = status;
        self
    }

    pub fn priority(mut self, priority: u8) -> Self {
        self.priority = priority.min(3);
        self
    }

    pub fn completing(mut self, completing: bool) -> Self {
        self.completing = completing;
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn picked(mut self, picked: bool) -> Self {
        self.picked = picked;
        self
    }

    pub fn context(mut self, context: bool) -> Self {
        self.context = context;
        self
    }

    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    pub fn has_notes(mut self, has_notes: bool) -> Self {
        self.has_notes = has_notes;
        self
    }

    pub fn date(mut self, date: TaskRowDate) -> Self {
        self.date = Some(date);
        self
    }

    pub fn fixed(mut self, fixed: bool) -> Self {
        self.fixed = fixed;
        self
    }

    pub fn waiting_on(mut self, count: usize) -> Self {
        self.waiting_on = count;
        self
    }

    pub fn blocking(mut self, count: usize) -> Self {
        self.blocking = count;
        self
    }

    pub fn timer(mut self, timer: impl Into<SharedString>) -> Self {
        self.timer = Some(timer.into());
        self
    }

    pub fn estimate(mut self, estimate: TaskRowEstimate) -> Self {
        self.estimate = Some(estimate);
        self
    }

    pub fn postponed(mut self, count: usize) -> Self {
        self.postponed = count;
        self
    }

    pub fn project(mut self, project: TaskRowProject) -> Self {
        self.project = Some(project);
        self
    }

    pub fn assignees(mut self, assignees: Vec<TaskRowPerson>) -> Self {
        self.assignees = assignees;
        self
    }

    pub fn leading(mut self, element: impl IntoElement) -> Self {
        self.leading = Some(element.into_any_element());
        self
    }

    pub fn meta_start(mut self, element: impl IntoElement) -> Self {
        self.meta_start.push(element.into_any_element());
        self
    }

    pub fn meta_end(mut self, element: impl IntoElement) -> Self {
        self.meta_end.push(element.into_any_element());
        self
    }

    pub fn action(mut self, element: impl IntoElement) -> Self {
        self.actions.push(element.into_any_element());
        self
    }

    pub fn hairline_bottom(mut self, hairline_bottom: bool) -> Self {
        self.hairline_bottom = hairline_bottom;
        self
    }

    pub fn open_icon(mut self, icon: IconName) -> Self {
        self.open_icon = icon;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }

    pub fn on_toggle(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_toggle = Some(Box::new(handler));
        self
    }

    pub fn on_open(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_open = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for TaskRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let done = self.status == CheckboxState::Done || self.completing;
        let canceled = self.status == CheckboxState::Canceled;
        let muted_state = done || canceled;

        let bg = if self.selected || self.picked {
            colors.surface_3
        } else {
            colors.input_bg
        };
        let hover_bg = if self.selected || self.picked {
            colors.surface_3
        } else {
            colors.surface_2
        };

        let check_id = ElementId::Name(format!("{}-check", self.id).into());
        let open_id = ElementId::Name(format!("{}-open", self.id).into());

        let mut row = div()
            .id(self.id)
            .flex()
            .items_start()
            .gap(px(12.0))
            .w_full()
            .min_w_0()
            .min_h(px(44.0))
            .px(px(12.0))
            .py(px(10.0))
            .rounded(px(Radius::MD))
            .bg(bg)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg));

        if self.hairline_bottom {
            row = row.border_b_1().border_color(colors.border);
        }

        if self.context {
            row = row.shadow(vec![BoxShadow {
                color: colors.ring_color,
                offset: point(px(0.0), px(0.0)),
                blur_radius: px(0.0),
                spread_radius: px(1.5),
                inset: true,
            }]);
        }

        if let Some(handler) = self.on_click {
            row = row.on_click(move |event, window, cx| handler(event, window, cx));
        }

        if let Some(leading) = self.leading {
            row = row.child(div().pt(px(1.0)).child(leading));
        } else {
            let mut checkbox = Checkbox::new(check_id)
                .state(if done {
                    CheckboxState::Done
                } else {
                    self.status
                })
                .priority(self.priority)
                .disabled(self.read_only);
            if let Some(handler) = self.on_toggle {
                checkbox = checkbox.on_click(move |event, window, cx| {
                    cx.stop_propagation();
                    handler(event, window, cx);
                });
            }
            row = row.child(div().pt(px(1.0)).child(checkbox));
        }

        let mut title_el = div()
            .min_w_0()
            .text_size(px(TypeScale::BASE))
            .font_weight(FontWeight::REGULAR)
            .text_color(if muted_state {
                colors.text_3
            } else {
                colors.text_1
            })
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(self.title);
        if muted_state {
            title_el = title_el.line_through();
        }

        let mut title_line = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .min_h(px(20.0))
            .child(title_el);

        if self.has_notes {
            title_line =
                title_line.child(Icon::new(IconName::List).size(13.0).color(colors.text_3));
        }

        let mut content = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(px(4.0))
            .child(title_line);

        if let Some(subtitle) = self.subtitle {
            content = content.child(
                div()
                    .min_w_0()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(subtitle),
            );
        }

        let has_meta = self.date.is_some()
            || self.fixed
            || self.waiting_on > 0
            || self.blocking > 0
            || self.timer.is_some()
            || self.estimate.is_some()
            || self.postponed > 0
            || self.project.is_some()
            || !self.assignees.is_empty()
            || !self.meta_start.is_empty()
            || !self.meta_end.is_empty();

        if has_meta {
            let mut meta = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(10.0))
                .min_w_0();
            if muted_state {
                meta = meta.opacity(0.7);
            }

            if !self.meta_start.is_empty() {
                meta = meta.children(self.meta_start);
            }

            if self.waiting_on > 0 {
                meta = meta.child(
                    TaskRowMetaItem::new(format!("Waiting {}", self.waiting_on))
                        .icon(IconName::Lock),
                );
            }

            if self.blocking > 0 {
                meta = meta.child(
                    TaskRowMetaItem::new(format!("Blocking {}", self.blocking))
                        .icon(IconName::Link),
                );
            }

            if let Some(timer) = self.timer {
                let mut running = div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.info.text)
                    .whitespace_nowrap()
                    .child(Dot::info().size(6.0))
                    .child(timer);
                running.style().text.font_features = Some(tabular_nums());
                meta = meta.child(running);
            } else if let Some(estimate) = self.estimate {
                meta = meta.child(TaskRowMetaItem::new(estimate.label).icon(IconName::Timer));
            }

            if self.postponed > 0 {
                meta = meta.child(
                    TaskRowMetaItem::new(format!("{}x postponed", self.postponed))
                        .icon(IconName::Postpone)
                        .tone(TaskRowMetaTone::Warn),
                );
            }

            if let Some(project) = self.project {
                meta = meta.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .max_w(px(180.0))
                        .text_size(px(TypeScale::SM))
                        .text_color(colors.text_3)
                        .child(Dot::project(project.hue).size(6.0))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(project.name),
                        ),
                );
            }

            if !self.assignees.is_empty() {
                let label: SharedString = if self.assignees.len() == 1 {
                    self.assignees[0].name.clone()
                } else {
                    format!("{} +{}", self.assignees[0].name, self.assignees.len() - 1).into()
                };
                let avatars: Vec<Avatar> = self
                    .assignees
                    .iter()
                    .take(3)
                    .map(|p| {
                        let mut av = Avatar::new(p.name.clone()).size(AvatarSize::Xs);
                        if let Some(hue) = p.hue {
                            av = av.hue(hue);
                        }
                        av
                    })
                    .collect();
                let extra = self.assignees.len().saturating_sub(3);
                meta = meta.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_2)
                        .child(AvatarStack::new(avatars).overflow_count(extra))
                        .child(label),
                );
            }

            if let Some(date) = self.date {
                let (fg, weight) = match date.tone {
                    TaskRowDateTone::Overdue => (colors.danger.text, FontWeight::MEDIUM),
                    TaskRowDateTone::Today => (colors.text_1, FontWeight::MEDIUM),
                    TaskRowDateTone::Soon => (colors.text_2, FontWeight::REGULAR),
                    TaskRowDateTone::Imminent => (colors.warn.text, FontWeight::MEDIUM),
                    TaskRowDateTone::Default | TaskRowDateTone::Done => {
                        (colors.text_3, FontWeight::REGULAR)
                    }
                };
                let mut date_el = div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(px(TypeScale::SM))
                    .font_weight(weight)
                    .text_color(fg)
                    .whitespace_nowrap();
                date_el.style().text.font_features = Some(tabular_nums());
                if self.fixed {
                    date_el = date_el.child(Icon::new(IconName::Pin).size(13.0).color(fg));
                }
                date_el = date_el.child(date.label);
                meta = meta.child(date_el);
            } else if self.fixed {
                meta = meta.child(TaskRowMetaItem::new("Fixed").icon(IconName::Pin));
            }

            if !self.meta_end.is_empty() {
                meta = meta.children(self.meta_end);
            }

            content = content.child(meta);
        }

        row = row.child(content);

        if !self.actions.is_empty() || self.on_open.is_some() {
            let mut trailing = div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(2.0))
                .children(self.actions);
            if let Some(on_open) = self.on_open {
                trailing = trailing.child(
                    IconButton::new(open_id, self.open_icon)
                        .size(28.0)
                        .icon_size(15.0)
                        .on_click(move |event, window, cx| {
                            cx.stop_propagation();
                            on_open(event, window, cx);
                        }),
                );
            }
            row = row.child(trailing);
        }

        row
    }
}
