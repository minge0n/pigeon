use gpui::{
    AnyElement, App, ClickEvent, Context, EventEmitter, FocusHandle, Focusable, MouseDownEvent,
    Pixels, Point, Render, Role, ScrollHandle, SharedString, Window, anchored, deferred, div,
    point, prelude::*, px,
};
use noon::{
    ControlHeight, Dot, Icon, IconName, MenuHint, MenuItem, NoonAppExt, PopoverSurface, ProjectHue,
    Radius, TypeScale, composite_over, tabular_nums,
};

use crate::actions::{CTX_POPOVER, ConfirmItem, Dismiss, SelectNextItem, SelectPrevItem};

const LIST_MIN_WIDTH: f32 = 160.0;
const LIST_MAX_HEIGHT: f32 = 272.0;
/// How many rows stay visible above the current one when the list opens.
const ROWS_ABOVE_CURRENT: usize = 3;
/// Above modals and below tooltips.
const LIST_LAYER: usize = 70;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectOption {
    label: SharedString,
    hint: Option<SharedString>,
    hue: Option<ProjectHue>,
}

impl SelectOption {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            hint: None,
            hue: None,
        }
    }

    pub fn hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn hue(mut self, hue: ProjectHue) -> Self {
        self.hue = Some(hue);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectEvent {
    Picked(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SelectLook {
    #[default]
    Field,
    Quiet,
}

struct OpenList {
    highlighted: usize,
    scroll: ScrollHandle,
}

/// A button that shows the chosen option and opens the others below it, with the keys of a macOS
/// pop-up button.
pub struct Select {
    id: SharedString,
    name: SharedString,
    focus: FocusHandle,
    options: Vec<SelectOption>,
    selected: usize,
    look: SelectLook,
    prefix: Option<SharedString>,
    width: Option<f32>,
    list: Option<OpenList>,
    /// The press that closed the list. Its click may still land on the button.
    closed_by_press: Option<Point<Pixels>>,
}

impl EventEmitter<SelectEvent> for Select {}

impl Select {
    /// `name` says what is chosen here, for assistive technology.
    pub fn new(
        id: impl Into<SharedString>,
        name: impl Into<SharedString>,
        options: Vec<SelectOption>,
        selected: usize,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            focus: cx.focus_handle(),
            options,
            selected,
            look: SelectLook::default(),
            prefix: None,
            width: None,
            list: None,
            closed_by_press: None,
        }
    }

    /// Without this the button is as wide as its place allows.
    pub fn width(mut self, width: f32) -> Self {
        self.width = Some(width);
        self
    }

    /// No outline, for a place that already looks like a control.
    pub fn quiet(mut self) -> Self {
        self.look = SelectLook::Quiet;
        self
    }

    /// Says what is chosen, in front of the choice, where no label stands next to the button.
    pub fn prefix(mut self, prefix: impl Into<SharedString>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn labels(&self) -> Vec<SharedString> {
        let options = self.options.iter();
        options.map(|option| option.label.clone()).collect()
    }

    pub fn set_options(
        &mut self,
        options: Vec<SelectOption>,
        selected: usize,
        cx: &mut Context<Self>,
    ) {
        if self.options == options && self.selected == selected {
            return;
        }
        self.options = options;
        self.selected = selected;
        self.list = None;
        cx.notify();
    }

    pub fn is_open(&self) -> bool {
        self.list.is_some()
    }

    /// Returns whether a list was open.
    pub fn close(&mut self, cx: &mut Context<Self>) -> bool {
        let was_open = self.list.take().is_some();
        if was_open {
            cx.notify();
        }
        was_open
    }

    /// Whether the press behind `click` already closed the list.
    pub fn was_closed_by(&self, click: &ClickEvent) -> bool {
        match click {
            ClickEvent::Mouse(click) => self.closed_by_press == Some(click.down.position),
            _ => false,
        }
    }

    fn open(&mut self, cx: &mut Context<Self>) {
        if self.options.is_empty() {
            return;
        }
        let scroll = ScrollHandle::new();
        scroll.scroll_to_top_of_item(self.selected.saturating_sub(ROWS_ABOVE_CURRENT));
        self.list = Some(OpenList {
            highlighted: self.selected,
            scroll,
        });
        cx.notify();
    }

    pub fn pick(&mut self, index: usize, cx: &mut Context<Self>) {
        self.list = None;
        if index < self.options.len() {
            self.selected = index;
            cx.emit(SelectEvent::Picked(index));
        }
        cx.notify();
    }

    fn step(&mut self, step: isize, cx: &mut Context<Self>) {
        let Some(list) = &mut self.list else {
            self.open(cx);
            return;
        };
        let last = self.options.len() - 1;
        list.highlighted = list.highlighted.saturating_add_signed(step).min(last);
        list.scroll.scroll_to_item(list.highlighted);
        cx.notify();
    }

    /// Return belongs to the form while the list is closed. Space and the arrow keys open it.
    fn confirm(&mut self, cx: &mut Context<Self>) {
        match &self.list {
            Some(list) => self.pick(list.highlighted, cx),
            None => cx.propagate(),
        }
    }

    fn on_click(&mut self, click: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.focus.focus(window, cx);
        if self.was_closed_by(click) || self.close(cx) {
            return;
        }
        self.open(cx);
    }

    fn render_list(&self, list: &OpenList, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let rows = self.options.iter().enumerate().map(|(index, option)| {
            let is_selected = index == self.selected;
            let selector = format!("{}-{index}", self.id);
            let mut item = MenuItem::new(("select-option", index), option.label.clone())
                .dense(true)
                .active(index == list.highlighted)
                .selected(is_selected)
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.pick(index, cx);
                    this.focus.focus(window, cx);
                }));
            if let Some(hue) = option.hue {
                item = item.leading(Dot::project(hue).size(8.0));
            }
            if let Some(hint) = option.hint.clone() {
                item = item.hint(MenuHint::new(hint));
            }
            if is_selected {
                let check = Icon::new(IconName::Check).size(14.0).color(colors.text_1);
                item = item.trailing(check);
            }
            div()
                .flex_shrink_0()
                .debug_selector(move || selector)
                .child(item)
        });
        let close = cx.listener(|this, press: &MouseDownEvent, _, cx| {
            this.closed_by_press = Some(press.position);
            this.close(cx);
        });
        deferred(
            anchored()
                .offset(point(px(0.0), px(4.0)))
                .snap_to_window_with_margin(px(8.0))
                .child(
                    div().occlude().on_mouse_down_out(close).child(
                        PopoverSurface::new()
                            .min_width(self.width.unwrap_or(0.0).max(LIST_MIN_WIDTH))
                            .child(
                                div()
                                    .id("select-list")
                                    .max_h(px(LIST_MAX_HEIGHT))
                                    .overflow_y_scroll()
                                    .track_scroll(&list.scroll)
                                    .flex()
                                    .flex_col()
                                    .children(rows),
                            ),
                    ),
                ),
        )
        .with_priority(LIST_LAYER)
        .into_any_element()
    }
}

impl Focusable for Select {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Select {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let is_field = self.look == SelectLook::Field;
        let current = self.options.get(self.selected).cloned();
        let label = current
            .as_ref()
            .map(|option| option.label.clone())
            .unwrap_or_default();
        let list = self.list.as_ref().map(|list| self.render_list(list, cx));
        let focus_bg = composite_over(colors.surface_2, colors.bg);
        let focus_ring = tokens.shadows.focus_ring;
        let selector = self.id.clone();

        div()
            .key_context(CTX_POPOVER)
            .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &ConfirmItem, _, cx| this.confirm(cx)))
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| {
                if !this.close(cx) {
                    cx.propagate();
                }
            }))
            .min_w_0()
            .child(
                div()
                    .id(self.id.clone())
                    .debug_selector(move || selector.to_string())
                    .track_focus(&self.focus)
                    .tab_index(0)
                    .role(Role::ComboBox)
                    .aria_label(self.name.clone())
                    .aria_value(label.clone())
                    .aria_expanded(list.is_some())
                    .h(px(if is_field {
                        ControlHeight::SM
                    } else {
                        ControlHeight::XS
                    }))
                    .when_some(self.width, |el, width| el.w(px(width)))
                    .min_w_0()
                    .px(px(if is_field { 10.0 } else { 8.0 }))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .rounded(px(if is_field { Radius::MD } else { Radius::XS }))
                    .text_size(px(if is_field {
                        TypeScale::SM
                    } else {
                        TypeScale::XS
                    }))
                    .text_color(colors.text_1)
                    .font_features(tabular_nums())
                    .cursor_pointer()
                    .when(is_field, |el| {
                        el.border_1()
                            .border_color(if list.is_some() {
                                colors.ring_color
                            } else {
                                colors.input
                            })
                            .bg(colors.field)
                            .hover(|style| style.border_color(colors.border_strong))
                    })
                    .when(!is_field, |el| {
                        el.when(list.is_some(), |el| el.bg(colors.surface_2))
                            .hover(|style| style.bg(colors.surface_2))
                    })
                    .focus_visible(move |style| style.bg(focus_bg).shadow(focus_ring))
                    .on_click(cx.listener(Self::on_click))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .children(self.prefix.clone().map(|prefix| {
                                div()
                                    .flex_shrink_0()
                                    .text_color(colors.text_3)
                                    .child(prefix)
                            }))
                            .children(
                                current
                                    .and_then(|option| option.hue)
                                    .map(|hue| Dot::project(hue).size(8.0)),
                            )
                            .child(div().min_w_0().truncate().child(label)),
                    )
                    .child(
                        Icon::new(IconName::ChevronsUpDown)
                            .size(12.0)
                            .color(colors.text_3),
                    ),
            )
            .children(list)
    }
}
