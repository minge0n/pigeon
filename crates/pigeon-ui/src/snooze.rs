use chrono::{DateTime, Datelike, Duration, NaiveTime, TimeZone, Timelike, Utc, Weekday};
use gpui::{
    AnyElement, ClickEvent, Context, Entity, SharedString, Window, deferred, div, prelude::*, px,
};
use noon::{
    Icon, IconName, MotionDuration, MotionExt, NoonAppExt, OVERLAY_RISE_PX, PopoverSurface,
    TypeScale, tabular_nums,
};
use pigeon_core::ical::Tz;
use pigeon_core::model::{ThreadId, ThreadSummary};

use crate::actions::{CTX_POPOVER, ConfirmItem, SelectNextItem, SelectPrevItem};
use crate::snooze_schedule::{SnoozeSchedule, SnoozeScheduleEvent};
use crate::thread_list_triage::conversations;
use crate::workspace::{Overlay, PigeonWorkspace, WorkspaceMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnoozePreset {
    LaterToday,
    Tomorrow,
    ThisWeekend,
    NextWeek,
}

impl SnoozePreset {
    pub const ALL: [Self; 4] = [
        Self::LaterToday,
        Self::Tomorrow,
        Self::ThisWeekend,
        Self::NextWeek,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::LaterToday => "Later today",
            Self::Tomorrow => "Tomorrow",
            Self::ThisWeekend => "This weekend",
            Self::NextWeek => "Next week",
        }
    }
}

fn at_local(tz: Tz, date: chrono::NaiveDate, hour: u32) -> DateTime<Utc> {
    let time = NaiveTime::from_hms_opt(hour, 0, 0).unwrap_or(NaiveTime::MIN);
    tz.from_local_datetime(&date.and_time(time))
        .earliest()
        .map(|local| local.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&date.and_time(time)))
}

/// Wake time for `preset` in the user's display time zone: later today is three hours out
/// (rounded up to the hour, or 08:00 tomorrow when that lands after 20:00), mornings are 08:00, the weekend
/// starts Saturday 09:00, and next week starts Monday 08:00.
pub fn compute_snooze_wake_time(preset: SnoozePreset, now: DateTime<Utc>, tz: Tz) -> DateTime<Utc> {
    let local_now = now.with_timezone(&tz);
    let today = local_now.date_naive();
    match preset {
        SnoozePreset::LaterToday => {
            let rounds_up = u32::from(local_now.minute() > 0);
            let target_hour = local_now.hour() + 3 + rounds_up;
            if target_hour >= 21 {
                at_local(tz, today + Duration::days(1), 8)
            } else {
                at_local(tz, today, target_hour)
            }
        }
        SnoozePreset::Tomorrow => at_local(tz, today + Duration::days(1), 8),
        SnoozePreset::ThisWeekend => {
            let days_until_saturday = (Weekday::Sat.num_days_from_monday() + 7
                - today.weekday().num_days_from_monday())
                % 7;
            let days = if days_until_saturday == 0 {
                7
            } else {
                days_until_saturday
            };
            at_local(tz, today + Duration::days(i64::from(days)), 9)
        }
        SnoozePreset::NextWeek => {
            let days_until_monday = 7 - today.weekday().num_days_from_monday();
            at_local(tz, today + Duration::days(i64::from(days_until_monday)), 8)
        }
    }
}

/// The presets to offer. In the evening "Later today" would already be tomorrow morning.
fn snooze_presets(now: DateTime<Utc>, tz: Tz) -> Vec<SnoozePreset> {
    let wake = |preset| compute_snooze_wake_time(preset, now, tz);
    let is_tomorrow = wake(SnoozePreset::LaterToday) == wake(SnoozePreset::Tomorrow);
    SnoozePreset::ALL
        .into_iter()
        .filter(|preset| *preset != SnoozePreset::LaterToday || !is_tomorrow)
        .collect()
}

fn snooze_title(count: usize) -> SharedString {
    match count {
        1 => "Snooze until".into(),
        count => format!("Snooze {} until", conversations(count)).into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnoozePickerState {
    pub thread_ids: Vec<ThreadId>,
    pub presets: Vec<SnoozePreset>,
    pub highlighted: usize,
}

impl PigeonWorkspace {
    pub(crate) fn open_snooze_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != WorkspaceMode::Mail {
            return;
        }
        let selected = self.without_drafts(self.selected_threads(), cx);
        let thread_ids = selected.iter().map(|thread| thread.id).collect();
        self.open_snooze_picker_for(thread_ids, window, cx);
    }

    pub(crate) fn open_snooze_picker_for(
        &mut self,
        thread_ids: Vec<ThreadId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if thread_ids.is_empty() {
            return;
        }
        self.overlay = Some(Overlay::Snooze(SnoozePickerState {
            thread_ids,
            presets: snooze_presets(Utc::now(), self.backend.display_timezone()),
            highlighted: 0,
        }));
        self.focus_primary(window, cx);
        cx.notify();
    }

    pub fn snooze_schedule(&self) -> Option<&Entity<SnoozeSchedule>> {
        match &self.overlay {
            Some(Overlay::SnoozeSchedule(schedule)) => Some(schedule),
            _ => None,
        }
    }

    /// The presets, then the entry for any other time.
    fn move_snooze_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(Overlay::Snooze(state)) = &mut self.overlay {
            let last = state.presets.len();
            state.highlighted = state.highlighted.saturating_add_signed(delta).min(last);
            cx.notify();
        }
    }

    /// Runs the entry at `index`: a preset, or the one that opens the date and time panel.
    fn choose_snooze_entry(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Overlay::Snooze(state)) = &self.overlay else {
            return;
        };
        let thread_ids = state.thread_ids.clone();
        match state.presets.get(index) {
            Some(preset) => {
                let tz = self.backend.display_timezone();
                let wake_at = compute_snooze_wake_time(*preset, Utc::now(), tz);
                self.snooze_until(&thread_ids, wake_at, window, cx);
            }
            None => self.open_snooze_schedule(thread_ids, window, cx),
        }
    }

    fn open_snooze_schedule(
        &mut self,
        thread_ids: Vec<ThreadId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = snooze_title(thread_ids.len());
        let tz = self.backend.display_timezone();
        let schedule = cx.new(|cx| SnoozeSchedule::new(title, tz, window, cx));
        let subscription = cx.subscribe_in(
            &schedule,
            window,
            move |this, _: &Entity<SnoozeSchedule>, event, window, cx| match event {
                SnoozeScheduleEvent::Cancelled => this.close_overlay(window, cx),
                SnoozeScheduleEvent::Picked(wake_at) => {
                    this.snooze_until(&thread_ids, *wake_at, window, cx)
                }
            },
        );
        self.subscriptions.push(subscription);
        self.overlay = Some(Overlay::SnoozeSchedule(schedule));
        self.focus_primary(window, cx);
        cx.notify();
    }

    pub(crate) fn snooze_until(
        &mut self,
        thread_ids: &[ThreadId],
        wake_at: DateTime<Utc>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overlay = None;
        let results: Vec<_> = thread_ids
            .iter()
            .map(|thread_id| self.backend.snooze_thread(*thread_id, wake_at))
            .collect();
        let leaving: Vec<ThreadSummary> = self
            .mail
            .threads
            .iter()
            .filter(|thread| thread_ids.contains(&thread.id))
            .cloned()
            .collect();
        self.advance_past(&leaving, window, cx);
        let label = format!("{} snoozed", conversations(thread_ids.len()));
        self.record_results(results, label.into(), cx);
        self.reload_snapshot(cx);
        self.focus_primary(window, cx);
        cx.notify();
    }

    pub(crate) fn render_snooze_picker(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(Overlay::Snooze(state)) = &self.overlay else {
            return div().into_any_element();
        };
        let highlighted = state.highlighted;
        let colors = cx.noon().colors;
        let tz = self.backend.display_timezone();
        let now = Utc::now();

        let presets = state.presets.iter().map(|preset| {
            let wake = compute_snooze_wake_time(*preset, now, tz).with_timezone(&tz);
            let when = wake.format("%a %H:%M").to_string();
            (IconName::Clock, preset.label(), Some(when))
        });
        let items = presets
            .chain([(IconName::CalendarClock, "Pick date & time…", None)])
            .enumerate()
            .map(|(index, (icon, label, when))| {
                let active = index == highlighted;
                div()
                    .id(SharedString::from(format!("snooze-{index}")))
                    .debug_selector(move || format!("snooze-{index}"))
                    .h(px(34.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .rounded(px(noon::Radius::SM))
                    .text_size(px(TypeScale::SM))
                    .when(active, |el| el.bg(colors.surface_2))
                    .hover(|style| style.bg(colors.surface_2))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.choose_snooze_entry(index, window, cx)
                    }))
                    .child(Icon::new(icon).size(14.0).color(colors.text_3))
                    .child(div().flex_1().child(label))
                    .children(when.map(|when| {
                        div()
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_3)
                            .font_features(tabular_nums())
                            .child(when)
                    }))
            });

        let picker = div()
            .id("snooze-picker")
            .key_context(CTX_POPOVER)
            .track_focus(&self.popover_focus)
            .on_action(
                cx.listener(|this, _: &SelectPrevItem, _, cx| this.move_snooze_highlight(-1, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectNextItem, _, cx| this.move_snooze_highlight(1, cx)),
            )
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                if let Some(Overlay::Snooze(state)) = &this.overlay {
                    this.choose_snooze_entry(state.highlighted, window, cx);
                }
            }))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                PopoverSurface::new()
                    .width(260.0)
                    .padding(6.0)
                    .child(
                        div()
                            .px(px(10.0))
                            .pt(px(6.0))
                            .pb(px(4.0))
                            .text_size(px(TypeScale::XS))
                            .font_weight(noon::FontWeight::MEDIUM)
                            .text_color(colors.text_3)
                            .child(snooze_title(state.thread_ids.len())),
                    )
                    .child(div().flex().flex_col().children(items)),
            )
            .rise_in(
                "snooze-picker-rise",
                OVERLAY_RISE_PX,
                MotionDuration::OVERLAY,
            );

        deferred(
            div()
                .id("snooze-scrim")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .justify_center()
                .pt(px(140.0))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_overlay(window, cx)),
                )
                .child(div().track_focus(&self.overlay_focus).child(picker)),
        )
        .with_priority(60)
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_today_is_only_offered_while_it_is_today() {
        let offers = |hour, minute| {
            let now = Utc.with_ymd_and_hms(2026, 3, 4, hour, minute, 0);
            snooze_presets(now.single().expect("a time"), Tz::UTC)
        };
        assert_eq!(offers(9, 0), SnoozePreset::ALL);
        assert_eq!(offers(17, 0), SnoozePreset::ALL, "it wakes at 20:00");
        assert_eq!(offers(17, 1), SnoozePreset::ALL[1..]);
        assert_eq!(offers(23, 59), SnoozePreset::ALL[1..]);
    }
}
