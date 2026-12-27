use chrono::Weekday;
use gpui::{AnyElement, Context, Entity, Subscription, Window, div, prelude::*, px};
use noon::{NoonAppExt, SettingRow, ToggleChip, TypeScale};
use pigeon_core::model::WorkSchedule;

use crate::preferences::Preferences;
use crate::select::{Select, SelectEvent, SelectOption};
use crate::settings::SettingsWindow;

const HOUR_FIELD_WIDTH: f32 = 92.0;
const WEEK: [Weekday; 7] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
    Weekday::Sat,
    Weekday::Sun,
];

/// The drop-downs for the first and the last working hour. A day starts at 23:00 at the latest and
/// ends at 1:00 at the earliest.
pub(crate) struct WorkHourFields {
    start: Entity<Select>,
    end: Entity<Select>,
    _subscriptions: [Subscription; 2],
}

fn hour_options(hours: impl Iterator<Item = u8>) -> Vec<SelectOption> {
    hours
        .map(|hour| SelectOption::new(format!("{hour:02}:00")))
        .collect()
}

impl WorkHourFields {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let start = cx.new(|cx| {
            Select::new("work-starts", "Work starts", hour_options(0..=23), 0, cx)
                .width(HOUR_FIELD_WIDTH)
        });
        let end = cx.new(|cx| {
            Select::new("work-ends", "Work ends", hour_options(1..=24), 0, cx)
                .width(HOUR_FIELD_WIDTH)
        });
        let subscriptions = [
            cx.subscribe_in(&start, window, |_, _, event, _, cx| {
                let SelectEvent::Picked(index) = *event;
                change_schedule(cx, |schedule| {
                    schedule.set_work_day_start_hour(index as u8);
                });
            }),
            cx.subscribe_in(&end, window, |_, _, event, _, cx| {
                let SelectEvent::Picked(index) = *event;
                change_schedule(cx, |schedule| {
                    schedule.set_work_day_end_hour(index as u8 + 1);
                });
            }),
        ];
        let fields = Self {
            start,
            end,
            _subscriptions: subscriptions,
        };
        fields.refresh(cx);
        fields
    }

    /// Moving one end can move the other, so both follow the saved schedule.
    pub(crate) fn refresh(&self, cx: &mut Context<SettingsWindow>) {
        let schedule = Preferences::global(cx).work_schedule;
        let start = usize::from(schedule.work_day_start_hour);
        let end = usize::from(schedule.work_day_end_hour).saturating_sub(1);
        self.start.update(cx, |field, cx| {
            field.set_options(hour_options(0..=23), start, cx)
        });
        self.end.update(cx, |field, cx| {
            field.set_options(hour_options(1..=24), end, cx)
        });
    }
}

fn change_schedule(cx: &mut gpui::App, change: impl Fn(&mut WorkSchedule)) {
    Preferences::update(cx, |preferences| change(&mut preferences.work_schedule));
}

impl SettingsWindow {
    pub(crate) fn work_schedule_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.noon().colors;
        let schedule = Preferences::global(cx).work_schedule;
        let days = WEEK.map(|weekday| {
            let is_on = schedule.is_work_day(weekday);
            let is_last = is_on && schedule.count() == 1;
            ToggleChip::new(format!("work-day-{weekday}"), weekday.to_string())
                .on(is_on)
                .locked_because(is_last.then_some("Keep at least one work day"))
                .on_click(move |_, _, cx| {
                    change_schedule(cx, |schedule| {
                        schedule.toggle_work_day(weekday);
                    })
                })
        });
        vec![
            div()
                .pb(px(14.0))
                .flex()
                .flex_col()
                .child(
                    SettingRow::new("Work days")
                        .description("Work Week shows these days. The other days are shaded."),
                )
                .child(div().flex().flex_wrap().gap(px(6.0)).children(days))
                .into_any_element(),
            SettingRow::new("Working hours")
                .description("Hours before and after are shaded.")
                .control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(self.work_hours.start.clone())
                        .child(
                            div()
                                .text_size(px(TypeScale::SM))
                                .text_color(colors.text_2)
                                .child("to"),
                        )
                        .child(self.work_hours.end.clone()),
                )
                .hairline_top(true)
                .into_any_element(),
        ]
    }
}
