use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, Utc};
use gpui::{
    App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, Render, SharedString,
    Subscription, Window, div, prelude::*, px,
};
use noon::utils::dates::{format_iso_date, parse_iso_date};
use noon::{
    Button, ButtonSize, DatePickerPanel, Field, FontWeight, HelpText, Label, ModalSurface,
    NoonAppExt, Radius, TimePickerPanel, TimeSlotStep, TypeScale, shift_year_month, tabular_nums,
};
use pigeon_core::ical::{Tz, local_date_time_to_utc};

use crate::actions::{
    CTX_POPOVER, CTX_SNOOZE_SCHEDULE, ConfirmItem, NextControl, PrevControl, SelectNextItem,
    SelectPrevItem, SnoozeNextDay, SnoozePrevDay,
};
use crate::calendar_editor::parse_clock_time;
use crate::text_input::{TextInput, TextInputEvent};

const DEFAULT_TIME: &str = "09:00";
const DAYS_PER_WEEK: i64 = 7;

pub(crate) enum SnoozeScheduleEvent {
    Cancelled,
    Picked(DateTime<Utc>),
}

/// Picks any date and time for snoozed mail to come back.
pub struct SnoozeSchedule {
    title: SharedString,
    tz: Tz,
    date: NaiveDate,
    /// The month on screen, which can differ from the one of `date`.
    month: (i32, u32),
    time: Entity<TextInput>,
    date_focus: FocusHandle,
    problem: Option<&'static str>,
    _subscription: Subscription,
}

impl EventEmitter<SnoozeScheduleEvent> for SnoozeSchedule {}

impl SnoozeSchedule {
    pub(crate) fn new(
        title: SharedString,
        tz: Tz,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let time = cx.new(|cx| {
            let mut input = TextInput::new(DEFAULT_TIME, window, cx);
            input.set_text(DEFAULT_TIME, window, cx);
            input
        });
        let subscription = cx.subscribe_in(&time, window, Self::on_time_event);
        let tomorrow = Utc::now().with_timezone(&tz).date_naive() + Duration::days(1);
        Self {
            title,
            tz,
            date: tomorrow,
            month: (tomorrow.year(), tomorrow.month()),
            time,
            date_focus: cx.focus_handle(),
            problem: None,
            _subscription: subscription,
        }
    }

    pub fn date(&self) -> NaiveDate {
        self.date
    }

    pub fn time_input(&self) -> &Entity<TextInput> {
        &self.time
    }

    pub fn problem(&self) -> Option<&'static str> {
        self.problem
    }

    pub fn set_date(&mut self, date: NaiveDate, cx: &mut Context<Self>) {
        self.date = date;
        self.month = (date.year(), date.month());
        self.problem = None;
        cx.notify();
    }

    fn typed_time(&self, cx: &App) -> Option<NaiveTime> {
        parse_clock_time(self.time.read(cx).text())
    }

    fn wake_at(&self, cx: &App) -> Option<DateTime<Utc>> {
        let time = self.typed_time(cx)?;
        Some(local_date_time_to_utc(self.date, time, self.tz))
    }

    fn move_date(&mut self, days: i64, cx: &mut Context<Self>) {
        if let Some(date) = self.date.checked_add_signed(Duration::days(days)) {
            self.set_date(date, cx);
        }
    }

    fn page_month(&mut self, delta: i32, cx: &mut Context<Self>) {
        self.month = shift_year_month(self.month.0, self.month.1, delta);
        cx.notify();
    }

    fn on_time_event(
        &mut self,
        _: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(_) => {
                self.problem = None;
                cx.notify();
            }
            TextInputEvent::Submitted(_) => self.confirm(cx),
            TextInputEvent::Cancelled => cx.emit(SnoozeScheduleEvent::Cancelled),
            TextInputEvent::TabPressed | TextInputEvent::BackTabPressed => {
                self.date_focus.focus(window, cx)
            }
            TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    pub fn confirm(&mut self, cx: &mut Context<Self>) {
        match self.wake_at(cx) {
            None => self.problem = Some("Enter a time such as 14:30 or 2:30pm"),
            Some(wake_at) if wake_at <= Utc::now() => {
                self.problem = Some("Pick a time that is still ahead")
            }
            Some(wake_at) => cx.emit(SnoozeScheduleEvent::Picked(wake_at)),
        }
        cx.notify();
    }

    fn focus_time(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.time.focus_handle(cx).focus(window, cx);
    }

    fn render_date_panel(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let today = Utc::now().with_timezone(&self.tz).date_naive();
        let picked = cx.entity();
        let panel = DatePickerPanel::new("snooze-date", format_iso_date(today))
            .value(Some(format_iso_date(self.date)))
            .visible_month(self.month.0, self.month.1)
            .min_date(Some(format_iso_date(today)))
            .show_quick_picks(false)
            .clearable(false)
            .on_pick(move |date, _, cx| {
                if let Some(date) = parse_iso_date(date) {
                    picked.update(cx, |this, cx| this.set_date(date, cx));
                }
            })
            .on_prev_month(cx.listener(|this, _: &ClickEvent, _, cx| this.page_month(-1, cx)))
            .on_next_month(cx.listener(|this, _: &ClickEvent, _, cx| this.page_month(1, cx)))
            .on_today_month(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.month = (today.year(), today.month());
                cx.notify();
            }));
        let is_focused = self.date_focus.is_focused(window);
        div()
            .debug_selector(|| "snooze-date".to_string())
            .track_focus(&self.date_focus)
            .p(px(4.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(if is_focused {
                colors.ring_color
            } else {
                colors.border
            })
            .child(panel)
    }

    fn render_time_panel(&self, cx: &mut Context<Self>) -> gpui::Div {
        let now = Utc::now().with_timezone(&self.tz);
        let is_today = self.date == now.date_naive();
        let typed = self
            .typed_time(cx)
            .map(|time| time.format("%H:%M").to_string());
        let picked = cx.entity();
        let slots = TimePickerPanel::new("snooze-time")
            .value(typed)
            .min_time(is_today.then(|| now.format("%H:%M").to_string()))
            .step(TimeSlotStep::Min30)
            .show_header(false)
            .show_durations(false)
            .clearable(false)
            .on_pick(move |time, window, cx| {
                let time = time.to_string();
                picked.update(cx, |this, cx| {
                    this.time
                        .update(cx, |input, cx| input.set_text(time, window, cx));
                    this.problem = None;
                    cx.notify();
                });
            });
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                Field::new()
                    .label(Label::new("Time"))
                    .control(self.time.clone()),
            )
            .child(slots)
    }
}

impl Focusable for SnoozeSchedule {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.date_focus.clone()
    }
}

impl Render for SnoozeSchedule {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let summary = match (self.problem, self.wake_at(cx)) {
            (Some(problem), _) => HelpText::new(problem).danger(true).into_any_element(),
            (None, Some(wake_at)) => {
                let wake_at = wake_at.with_timezone(&self.tz);
                div()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .font_features(tabular_nums())
                    .child(wake_at.format("%a, %b %-d at %H:%M").to_string())
                    .into_any_element()
            }
            (None, None) => div().into_any_element(),
        };
        let date_panel = self.render_date_panel(window, cx);
        let time_panel = self.render_time_panel(cx);

        div()
            .debug_selector(|| "snooze-schedule".to_string())
            .key_context(CTX_POPOVER)
            .w_full()
            .flex()
            .justify_center()
            .on_action(cx.listener(|this, _: &ConfirmItem, _, cx| this.confirm(cx)))
            .child(
                div()
                    .key_context(CTX_SNOOZE_SCHEDULE)
                    .on_action(cx.listener(|this, _: &SnoozePrevDay, _, cx| this.move_date(-1, cx)))
                    .on_action(cx.listener(|this, _: &SnoozeNextDay, _, cx| this.move_date(1, cx)))
                    .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| {
                        this.move_date(-DAYS_PER_WEEK, cx)
                    }))
                    .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| {
                        this.move_date(DAYS_PER_WEEK, cx)
                    }))
                    .on_action(
                        cx.listener(|this, _: &NextControl, window, cx| {
                            this.focus_time(window, cx)
                        }),
                    )
                    .on_action(
                        cx.listener(|this, _: &PrevControl, window, cx| {
                            this.focus_time(window, cx)
                        }),
                    )
                    .child(
                        ModalSurface::new()
                            .max_width(560.0)
                            .child(
                                div()
                                    .px(px(20.0))
                                    .pt(px(18.0))
                                    .pb(px(14.0))
                                    .text_size(px(TypeScale::MD))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.title.clone()),
                            )
                            .child(
                                div()
                                    .px(px(20.0))
                                    .flex()
                                    .items_start()
                                    .gap(px(16.0))
                                    .child(date_panel)
                                    .child(time_panel),
                            )
                            .child(
                                div()
                                    .px(px(20.0))
                                    .py(px(14.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(div().flex_1().min_w_0().child(summary))
                                    .child(
                                        Button::ghost("snooze-schedule-cancel", "Cancel")
                                            .size(ButtonSize::Sm)
                                            .kbd("esc")
                                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                                cx.emit(SnoozeScheduleEvent::Cancelled)
                                            })),
                                    )
                                    .child(
                                        Button::primary("snooze-schedule-confirm", "Snooze")
                                            .size(ButtonSize::Sm)
                                            .kbd("↵")
                                            .on_click(cx.listener(
                                                |this, _: &ClickEvent, _, cx| this.confirm(cx),
                                            )),
                                    ),
                            ),
                    ),
            )
    }
}
