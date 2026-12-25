use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    App, ClickEvent, CursorStyle, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::button::IconButton;
use crate::components::scroll_container::ScrollContainer;
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{ControlHeight, FontWeight, Radius, TypeScale, tabular_nums};
use crate::utils::dates::{
    DAY_MINUTES, add_days, format_duration_en, from_day, from_minutes, start_of_week, to_day,
    to_minutes, weekday,
};

type PickHandler = Rc<dyn Fn(&str, &mut Window, &mut App) + 'static>;
type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

const WEEKDAY_LABELS: [&str; 7] = ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"];
const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

pub fn shift_year_month(year: i32, month: u32, delta_months: i32) -> (i32, u32) {
    let zero_based = year * 12 + (month.clamp(1, 12) as i32 - 1) + delta_months;
    let next_year = zero_based.div_euclid(12);
    let next_month = zero_based.rem_euclid(12) as u32 + 1;
    (next_year, next_month)
}

/// Six weeks around a month. `first_weekday` counts from Sunday, which is 0.
pub fn month_grid_dates(year: i32, month: u32, first_weekday: u32) -> [String; 42] {
    let first = format!("{year:04}-{:02}-01", month.clamp(1, 12));
    let lead = i64::from((weekday(&first).unwrap_or(0) + 7 - first_weekday % 7) % 7);
    let start_day = to_day(&first).unwrap_or(0) - lead;
    std::array::from_fn(|i| from_day(start_day + i as i64))
}

fn parse_year_month(date: &str) -> (i32, u32) {
    let y = date.get(0..4).and_then(|s| s.parse().ok()).unwrap_or(2026);
    let m = date.get(5..7).and_then(|s| s.parse().ok()).unwrap_or(1);
    (y, m.clamp(1, 12))
}

#[derive(IntoElement)]
pub struct DatePickerPanel {
    id: ElementId,
    value: Option<String>,
    today: String,
    year: i32,
    month: u32,
    range_start: Option<String>,
    range_end: Option<String>,
    min_date: Option<String>,
    first_weekday: u32,
    event_dates: HashSet<String>,
    show_quick_picks: bool,
    clearable: bool,
    on_pick: Option<PickHandler>,
    on_clear: Option<ClickHandler>,
    on_prev_month: Option<ClickHandler>,
    on_next_month: Option<ClickHandler>,
    on_today_month: Option<ClickHandler>,
}

impl DatePickerPanel {
    pub fn new(id: impl Into<ElementId>, today: impl Into<String>) -> Self {
        let today = today.into();
        let (year, month) = parse_year_month(&today);
        Self {
            id: id.into(),
            value: None,
            today,
            year,
            month,
            range_start: None,
            range_end: None,
            min_date: None,
            first_weekday: 0,
            event_dates: HashSet::new(),
            show_quick_picks: true,
            clearable: true,
            on_pick: None,
            on_clear: None,
            on_prev_month: None,
            on_next_month: None,
            on_today_month: None,
        }
    }

    pub fn value(mut self, value: Option<String>) -> Self {
        if let Some(ref v) = value {
            let (y, m) = parse_year_month(v);
            self.year = y;
            self.month = m;
        }
        self.value = value;
        self
    }

    pub fn visible_month(mut self, year: i32, month: u32) -> Self {
        self.year = year;
        self.month = month.clamp(1, 12);
        self
    }

    pub fn range(mut self, start: Option<String>, end: Option<String>) -> Self {
        self.range_start = start;
        self.range_end = end;
        self
    }

    pub fn min_date(mut self, min_date: Option<String>) -> Self {
        self.min_date = min_date;
        self
    }

    /// The day weeks start on, counted from Sunday, which is 0.
    pub fn first_weekday(mut self, first_weekday: u32) -> Self {
        self.first_weekday = first_weekday % 7;
        self
    }

    pub fn event_dates(mut self, dates: impl IntoIterator<Item = String>) -> Self {
        self.event_dates = dates.into_iter().collect();
        self
    }

    pub fn show_quick_picks(mut self, show: bool) -> Self {
        self.show_quick_picks = show;
        self
    }

    pub fn clearable(mut self, clearable: bool) -> Self {
        self.clearable = clearable;
        self
    }

    pub fn on_pick(mut self, handler: impl Fn(&str, &mut Window, &mut App) + 'static) -> Self {
        self.on_pick = Some(Rc::new(handler));
        self
    }

    pub fn on_clear(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_clear = Some(Box::new(handler));
        self
    }

    pub fn on_prev_month(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_prev_month = Some(Box::new(handler));
        self
    }

    pub fn on_next_month(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_next_month = Some(Box::new(handler));
        self
    }

    pub fn on_today_month(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_today_month = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for DatePickerPanel {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let cursor_prefix = format!("{:04}-{:02}", self.year, self.month);
        let today_prefix = self.today.get(0..7).unwrap_or("");
        let away_from_today = cursor_prefix != today_prefix;
        let grid = month_grid_dates(self.year, self.month, self.first_weekday);

        let mut panel = div()
            .id(self.id.clone())
            .flex()
            .flex_col()
            .w(px(268.0))
            .p(px(4.0))
            .text_color(colors.text_1);

        if self.show_quick_picks {
            let tomorrow = add_days(&self.today, 1).unwrap_or_else(|| self.today.clone());
            let today_wd = weekday(&self.today).unwrap_or(0);
            let weekend = if today_wd == 0 || today_wd == 6 {
                self.today.clone()
            } else {
                add_days(&self.today, i64::from(6 - today_wd)).unwrap_or_else(|| self.today.clone())
            };
            let next_monday = start_of_week(&self.today)
                .and_then(|s| add_days(&s, 7))
                .unwrap_or_else(|| self.today.clone());

            let quick_items = [
                ("Today", self.today.clone(), IconName::Sun),
                ("Tomorrow", tomorrow, IconName::ArrowRight),
                ("Weekend", weekend, IconName::Calendar),
                ("Next week", next_monday, IconName::Calendar),
            ];

            let mut quick_wrap = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .pb(px(10.0))
                .mb(px(8.0))
                .border_b_1()
                .border_color(colors.border);

            for pair in quick_items.chunks(2) {
                let mut row = div().flex().gap(px(6.0));
                for (label, date, icon) in pair {
                    let is_selected = self.value.as_deref() == Some(date.as_str());
                    let is_disabled = self.min_date.as_deref().is_some_and(|m| date.as_str() < m);
                    let q_id = ElementId::Name(format!("{}-q-{}", self.id, label).into());
                    let wd_hint = WEEKDAY_LABELS[weekday(date).unwrap_or(0) as usize];

                    let mut btn = div()
                        .id(q_id)
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(px(6.0))
                        .h(px(ControlHeight::SM))
                        .px(px(8.0))
                        .rounded(px(Radius::SM))
                        .border_1()
                        .border_color(if is_selected {
                            colors.accent
                        } else {
                            colors.border
                        })
                        .bg(colors.bg)
                        .text_size(px(TypeScale::SM))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.text_1)
                        .child(Icon::new(*icon).size(14.0).color(if is_selected {
                            colors.text_1
                        } else {
                            colors.text_3
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(*label),
                        )
                        .child(
                            div()
                                .text_size(px(TypeScale::XS))
                                .font_weight(FontWeight::REGULAR)
                                .text_color(colors.text_3)
                                .child(wd_hint),
                        );

                    if is_disabled {
                        btn = btn.opacity(0.45).cursor(CursorStyle::OperationNotAllowed);
                    } else {
                        let hover_bg = colors.surface_2;
                        btn = btn.cursor_pointer().hover(move |s| s.bg(hover_bg));
                        if let Some(ref on_pick) = self.on_pick {
                            let on_pick = Rc::clone(on_pick);
                            let picked_date = date.clone();
                            btn = btn.on_click(move |_, window, cx| {
                                on_pick(&picked_date, window, cx);
                            });
                        }
                    }

                    row = row.child(btn);
                }
                quick_wrap = quick_wrap.child(row);
            }

            panel = panel.child(quick_wrap);
        }

        let month_label = format!(
            "{} {}",
            MONTH_NAMES[(self.month.clamp(1, 12) - 1) as usize],
            self.year
        );
        let mut month_title = div()
            .mr_auto()
            .text_size(px(TypeScale::SM))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(colors.text_1)
            .child(month_label);
        month_title.style().text.font_features = Some(tabular_nums());

        let prev_id = ElementId::Name(format!("{}-prev", self.id).into());
        let next_id = ElementId::Name(format!("{}-next", self.id).into());
        let this_month_id = ElementId::Name(format!("{}-this-month", self.id).into());

        let mut prev_btn = IconButton::new(prev_id, IconName::ChevronLeft)
            .size(28.0)
            .icon_size(15.0);
        if let Some(handler) = self.on_prev_month {
            prev_btn = prev_btn.on_click(move |e, w, cx| handler(e, w, cx));
        }
        let mut next_btn = IconButton::new(next_id, IconName::ChevronRight)
            .size(28.0)
            .icon_size(15.0);
        if let Some(handler) = self.on_next_month {
            next_btn = next_btn.on_click(move |e, w, cx| handler(e, w, cx));
        }

        let mut cal_header = div()
            .flex()
            .items_center()
            .gap(px(2.0))
            .h(px(32.0))
            .pl(px(6.0))
            .mb(px(4.0))
            .child(month_title);

        if away_from_today {
            let hover_bg = colors.surface_2;
            let mut jump = div()
                .id(this_month_id)
                .flex()
                .items_center()
                .h(px(26.0))
                .px(px(8.0))
                .mr(px(2.0))
                .rounded(px(Radius::SM))
                .text_size(px(TypeScale::XS))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.text_2)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .child("Today");
            if let Some(handler) = self.on_today_month {
                jump = jump.on_click(move |e, w, cx| handler(e, w, cx));
            }
            cal_header = cal_header.child(jump);
        }

        cal_header = cal_header.child(prev_btn).child(next_btn);
        panel = panel.child(cal_header);

        let mut wd_row = div().flex().w_full();
        for offset in 0..7 {
            let wd = WEEKDAY_LABELS[(self.first_weekday as usize + offset) % 7];
            wd_row = wd_row.child(
                div()
                    .flex_1()
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .child(wd),
            );
        }
        panel = panel.child(wd_row);

        let mut grid_el = div().flex().flex_col().gap(px(2.0)).w_full();
        for week in grid.chunks(7) {
            let mut week_row = div().flex().w_full();
            for date in week {
                let in_month = date.get(0..7) == Some(cursor_prefix.as_str());
                let is_today = date.as_str() == self.today.as_str();
                let is_selected = self.value.as_deref() == Some(date.as_str());
                let in_range = match (&self.range_start, &self.range_end) {
                    (Some(rs), Some(re)) => {
                        date.as_str() >= rs.as_str() && date.as_str() <= re.as_str()
                    }
                    _ => false,
                };
                let is_disabled = self.min_date.as_deref().is_some_and(|m| date.as_str() < m);
                let has_event = self.event_dates.contains(date);
                let day_num: u32 = date.get(8..10).and_then(|s| s.parse().ok()).unwrap_or(1);
                let cell_id = ElementId::Name(format!("{}-d-{date}", self.id).into());

                let (bg, fg, weight) = if is_selected {
                    (colors.accent, colors.accent_fg, FontWeight::SEMIBOLD)
                } else if in_range {
                    (colors.surface_2, colors.text_1, FontWeight::REGULAR)
                } else if is_today {
                    (colors.input_bg, colors.text_1, FontWeight::SEMIBOLD)
                } else if !in_month {
                    (colors.input_bg, colors.text_3, FontWeight::REGULAR)
                } else {
                    (colors.input_bg, colors.text_1, FontWeight::REGULAR)
                };

                let mut cell = div()
                    .id(cell_id)
                    .relative()
                    .flex_1()
                    .h(px(34.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .rounded(px(if in_range && !is_selected {
                        0.0
                    } else {
                        Radius::SM
                    }))
                    .bg(bg)
                    .text_size(px(TypeScale::SM))
                    .font_weight(weight)
                    .text_color(fg)
                    .child(day_num.to_string());
                cell.style().text.font_features = Some(tabular_nums());

                if is_today && !is_selected {
                    cell = cell.border_1().border_color(colors.border_strong);
                }

                if !in_month && !is_selected && !in_range {
                    cell = cell.opacity(0.55);
                }

                if has_event {
                    let dot_color = if is_selected {
                        colors.accent_fg
                    } else {
                        colors.info.base
                    };
                    cell = cell.child(div().size(px(4.0)).rounded(px(Radius::FULL)).bg(dot_color));
                }

                if is_disabled {
                    cell = cell.opacity(0.3).cursor(CursorStyle::OperationNotAllowed);
                } else {
                    let hover_bg = if is_selected {
                        colors.accent_hover
                    } else if in_range {
                        colors.surface_3
                    } else {
                        colors.surface_2
                    };
                    cell = cell.cursor_pointer().hover(move |s| s.bg(hover_bg));
                    if let Some(ref on_pick) = self.on_pick {
                        let on_pick = Rc::clone(on_pick);
                        let picked_date = date.clone();
                        cell = cell.on_click(move |_, window, cx| {
                            on_pick(&picked_date, window, cx);
                        });
                    }
                }

                week_row = week_row.child(cell);
            }
            grid_el = grid_el.child(week_row);
        }
        panel = panel.child(grid_el);

        if self.clearable && self.value.is_some() {
            let clear_id = ElementId::Name(format!("{}-clear", self.id).into());
            let hover_bg = colors.danger.soft;
            let hover_fg = colors.danger.text;
            let mut clear_btn = div()
                .id(clear_id)
                .mt(px(8.0))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .w_full()
                .h(px(32.0))
                .rounded(px(Radius::MD))
                .text_size(px(TypeScale::XS))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.text_2)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                .child(Icon::new(IconName::X).size(14.0).color(colors.text_3))
                .child("Clear date");
            if let Some(handler) = self.on_clear {
                clear_btn = clear_btn.on_click(move |e, w, cx| handler(e, w, cx));
            }
            panel = panel.child(clear_btn);
        }

        panel
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeSlotStep {
    Min15,
    #[default]
    Min30,
}

impl TimeSlotStep {
    pub const fn minutes(self) -> i64 {
        match self {
            Self::Min15 => 15,
            Self::Min30 => 30,
        }
    }
}

pub fn suggested_time(now_minutes: i64, min_time: Option<&str>) -> String {
    if let Some(min_m) = min_time.and_then(to_minutes) {
        return from_minutes((min_m + 60).min(DAY_MINUTES - 1));
    }
    let next_hour = ((now_minutes + 59) / 60) * 60;
    from_minutes(next_hour.min(DAY_MINUTES - 30))
}

pub fn time_slots(step: TimeSlotStep, value: Option<&str>, min_time: Option<&str>) -> Vec<String> {
    let step_m = step.minutes();
    let count = DAY_MINUTES / step_m;
    let mut slots: Vec<String> = (0..count).map(|i| from_minutes(i * step_m)).collect();
    for extra in [value, min_time].into_iter().flatten() {
        if !slots.iter().any(|s| s == extra) {
            slots.push(extra.to_string());
        }
    }
    slots.sort();
    slots
}

/// Keeps the picked slot in view, and leaves the list alone while the user looks around.
#[derive(Default)]
struct SlotScroll {
    handle: ScrollHandle,
    shown: Option<String>,
}

impl SlotScroll {
    const SLOTS_ABOVE: usize = 2;

    fn follow(&mut self, picked: Option<&str>, slots: &[String]) {
        if picked == self.shown.as_deref() {
            return;
        }
        let is_first = self.shown.is_none();
        self.shown = picked.map(str::to_string);
        let Some(index) = picked.and_then(|picked| slots.iter().position(|slot| slot == picked))
        else {
            return;
        };
        if is_first {
            let top = index.saturating_sub(Self::SLOTS_ABOVE);
            self.handle.scroll_to_top_of_item(top);
        } else {
            self.handle.scroll_to_item(index);
        }
    }
}

#[derive(IntoElement)]
pub struct TimePickerPanel {
    id: ElementId,
    value: Option<String>,
    min_time: Option<String>,
    step: TimeSlotStep,
    now_minutes: i64,
    clearable: bool,
    show_header: bool,
    show_durations: bool,
    on_pick: Option<PickHandler>,
    on_clear: Option<ClickHandler>,
}

impl TimePickerPanel {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            value: None,
            min_time: None,
            step: TimeSlotStep::Min30,
            now_minutes: 9 * 60,
            clearable: true,
            show_header: true,
            show_durations: true,
            on_pick: None,
            on_clear: None,
        }
    }

    pub fn value(mut self, value: Option<String>) -> Self {
        self.value = value;
        self
    }

    pub fn min_time(mut self, min_time: Option<String>) -> Self {
        self.min_time = min_time;
        self
    }

    pub fn step(mut self, step: TimeSlotStep) -> Self {
        self.step = step;
        self
    }

    pub fn now_minutes(mut self, minutes: i64) -> Self {
        self.now_minutes = minutes.clamp(0, DAY_MINUTES - 1);
        self
    }

    pub fn clearable(mut self, clearable: bool) -> Self {
        self.clearable = clearable;
        self
    }

    /// Hide the read-out of the picked time when a text field next to the panel already shows it.
    pub fn show_header(mut self, show: bool) -> Self {
        self.show_header = show;
        self
    }

    /// Hide how long after `min_time` each slot is.
    pub fn show_durations(mut self, show: bool) -> Self {
        self.show_durations = show;
        self
    }

    pub fn on_pick(mut self, handler: impl Fn(&str, &mut Window, &mut App) + 'static) -> Self {
        self.on_pick = Some(Rc::new(handler));
        self
    }

    pub fn on_clear(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_clear = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for TimePickerPanel {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let active_display: SharedString = self
            .value
            .clone()
            .unwrap_or_else(|| suggested_time(self.now_minutes, self.min_time.as_deref()))
            .into();
        let slots = time_slots(self.step, self.value.as_deref(), self.min_time.as_deref());
        let min_mins = self
            .min_time
            .as_deref()
            .filter(|_| self.show_durations)
            .and_then(to_minutes);

        let mut header_val = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(34.0))
            .px(px(10.0))
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(colors.input)
            .bg(colors.input_bg)
            .text_size(px(TypeScale::BASE))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_1)
            .child(Icon::new(IconName::Clock).size(14.0).color(colors.text_3))
            .child(active_display);
        header_val.style().text.font_features = Some(tabular_nums());

        let scroll_id = ElementId::Name(format!("{}-slots", self.id).into());
        let scroll = window.use_keyed_state(
            ElementId::Name(format!("{}-scroll", self.id).into()),
            cx,
            |_, _| SlotScroll::default(),
        );
        let handle = scroll.update(cx, |scroll, _| {
            scroll.follow(self.value.as_deref(), &slots);
            scroll.handle.clone()
        });
        let mut list = ScrollContainer::vertical(scroll_id).track_scroll(&handle);

        for slot in slots {
            let is_selected = self.value.as_deref() == Some(slot.as_str());
            let is_early = self.min_time.as_deref().is_some_and(|m| slot.as_str() < m);
            let slot_id = ElementId::Name(format!("{}-t-{slot}", self.id).into());

            let mut time_el = div()
                .text_size(px(TypeScale::SM))
                .font_weight(if is_selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::REGULAR
                })
                .text_color(if is_early {
                    colors.text_3
                } else {
                    colors.text_1
                })
                .child(slot.clone());
            time_el.style().text.font_features = Some(tabular_nums());

            let mut row = div()
                .id(slot_id)
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(8.0))
                .h(px(ControlHeight::SM))
                .px(px(10.0))
                .rounded(px(Radius::SM))
                .bg(if is_selected {
                    colors.surface_2
                } else {
                    colors.input_bg
                })
                .child(time_el);

            if let Some(min_m) = min_mins
                && !is_early
                && let Some(slot_m) = to_minutes(&slot)
            {
                let hint = if slot_m == min_m {
                    "Start".to_string()
                } else {
                    format_duration_en(slot_m - min_m)
                };
                let mut hint_el = div()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .child(hint);
                hint_el.style().text.font_features = Some(tabular_nums());
                row = row.child(hint_el);
            }

            if is_selected {
                row = row.child(
                    div()
                        .ml_auto()
                        .child(Icon::new(IconName::Check).size(14.0).color(colors.text_1)),
                );
            }

            if is_early {
                row = row.opacity(0.5).cursor(CursorStyle::OperationNotAllowed);
            } else {
                let hover_bg = colors.surface_2;
                row = row.cursor_pointer().hover(move |s| s.bg(hover_bg));
                if let Some(ref on_pick) = self.on_pick {
                    let on_pick = Rc::clone(on_pick);
                    let picked = slot.clone();
                    row = row.on_click(move |_, window, cx| {
                        on_pick(&picked, window, cx);
                    });
                }
            }

            list = list.child(row);
        }

        let mut panel = div()
            .id(self.id.clone())
            .flex()
            .flex_col()
            .w(px(232.0))
            .p(px(4.0))
            .text_color(colors.text_1);
        let mut slots = div();
        if self.show_header {
            panel = panel.child(header_val);
            slots = slots
                .mt(px(8.0))
                .pt(px(8.0))
                .border_t_1()
                .border_color(colors.border);
        }
        panel = panel.child(slots.h(px(248.0)).flex().flex_col().child(list));

        if self.clearable && self.value.is_some() {
            let clear_id = ElementId::Name(format!("{}-clear", self.id).into());
            let hover_bg = colors.danger.soft;
            let hover_fg = colors.danger.text;
            let mut clear_btn = div()
                .id(clear_id)
                .mt(px(8.0))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .w_full()
                .h(px(32.0))
                .rounded(px(Radius::MD))
                .text_size(px(TypeScale::XS))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.text_2)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                .child(Icon::new(IconName::X).size(14.0).color(colors.text_3))
                .child("Clear time");
            if let Some(handler) = self.on_clear {
                clear_btn = clear_btn.on_click(move |e, w, cx| handler(e, w, cx));
            }
            panel = panel.child(clear_btn);
        }

        panel
    }
}
