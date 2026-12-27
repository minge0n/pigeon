use gpui::{AnyElement, Context, Entity, Subscription, Window, div, prelude::*, px};
use noon::{ProjectHue, SettingRow};
use pigeon_core::model::CalendarId;

use crate::calendar_editor::new_event_calendar;
use crate::preferences::{
    DEFAULT_REMINDER_CHOICES_MINS, EVENT_DURATIONS_MINS, Preferences, WeekStart,
};
use crate::select::{Select, SelectEvent, SelectOption};
use crate::settings::{SettingsWindow, choice_control};

const CALENDAR_FIELD_WIDTH: f32 = 240.0;

/// The drop-down for the calendar that new events go to.
pub(crate) struct CalendarField {
    picker: Entity<Select>,
    choices: Vec<CalendarId>,
    _picked: Subscription,
}

impl CalendarField {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let picker = cx.new(|cx| {
            Select::new("default-calendar", "Default calendar", Vec::new(), 0, cx)
                .width(CALENDAR_FIELD_WIDTH)
        });
        let picked = cx.subscribe_in(&picker, window, |settings, _, event, _, cx| {
            let SelectEvent::Picked(index) = *event;
            let chosen = settings.new_event_calendar.choices.get(index).copied();
            Preferences::update(cx, |preferences| preferences.default_calendar = chosen);
        });
        Self {
            picker,
            choices: Vec::new(),
            _picked: picked,
        }
    }
}

fn reminder_label(minutes: Option<u16>) -> String {
    match minutes {
        None => "None".to_string(),
        Some(0) => "At start".to_string(),
        Some(60) => "1h".to_string(),
        Some(minutes) => format!("{minutes}m"),
    }
}

impl SettingsWindow {
    pub(crate) fn refresh_calendar_field(&mut self, cx: &mut Context<Self>) {
        let calendars = self.backend.calendars();
        let chosen = Preferences::global(cx).default_calendar;
        let current = new_event_calendar(&calendars, chosen).map(|calendar| calendar.id);
        let writable: Vec<_> = calendars
            .iter()
            .filter(|calendar| calendar.is_writable)
            .collect();
        let selected = writable
            .iter()
            .position(|calendar| Some(calendar.id) == current)
            .unwrap_or(0);
        let options = writable
            .iter()
            .map(|calendar| {
                SelectOption::new(calendar.display_name.clone())
                    .hue(ProjectHue::from_hex(calendar.color_hex))
            })
            .collect();
        self.new_event_calendar.choices = writable.iter().map(|calendar| calendar.id).collect();
        self.new_event_calendar
            .picker
            .update(cx, |picker, cx| picker.set_options(options, selected, cx));
    }

    pub fn default_calendar_picker(&self) -> &Entity<Select> {
        &self.new_event_calendar.picker
    }

    fn new_event_rows(&self, preferences: &Preferences) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        if !self.new_event_calendar.choices.is_empty() {
            rows.push(
                SettingRow::new("Default calendar")
                    .control(self.new_event_calendar.picker.clone())
                    .into_any_element(),
            );
        }
        let has_calendars = !rows.is_empty();
        rows.push(
            SettingRow::new("Default length")
                .control(choice_control(
                    "event-length",
                    EVENT_DURATIONS_MINS.map(|minutes| (minutes, format!("{minutes}m"))),
                    preferences.default_event_mins,
                    |preferences, minutes| preferences.default_event_mins = minutes,
                ))
                .hairline_top(has_calendars)
                .into_any_element(),
        );
        rows.push(
            SettingRow::new("Default reminder")
                .description("New events start with it, and events without an alarm use it.")
                .control(choice_control(
                    "reminder",
                    DEFAULT_REMINDER_CHOICES_MINS.map(|minutes| (minutes, reminder_label(minutes))),
                    preferences.default_reminder_mins,
                    |preferences, minutes| preferences.default_reminder_mins = minutes,
                ))
                .hairline_top(true)
                .into_any_element(),
        );
        rows
    }

    pub(crate) fn render_calendar(&self, cx: &mut Context<Self>) -> AnyElement {
        let preferences = Preferences::get(cx);
        let mut week = vec![
            SettingRow::new("Week starts on")
                .control(choice_control(
                    "week-start",
                    [(WeekStart::Sunday, "Sunday"), (WeekStart::Monday, "Monday")],
                    preferences.week_start,
                    |preferences, day| preferences.week_start = day,
                ))
                .into_any_element(),
        ];
        week.extend(self.work_schedule_rows(cx));
        let week = self.render_card(week, cx);
        let new_events = self.render_card(self.new_event_rows(&preferences), cx);
        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(self.render_section("Week", week, cx))
            .child(self.render_section("New Events", new_events, cx))
            .into_any_element()
    }
}
