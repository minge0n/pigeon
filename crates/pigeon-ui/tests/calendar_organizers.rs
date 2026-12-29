//! Whose event it is when a synced calendar names the organizer, and who can invite guests to it.

mod support;

use std::sync::Arc;

use chrono::{Duration, NaiveTime, TimeZone, Utc};
use gpui::{Modifiers, TestAppContext, VisualTestContext, point, px, size};
use pigeon_core::model::{Calendar, CalendarId, EventId};
use pigeon_store::CalendarSyncBatch;
use pigeon_ui::{
    EventEditorWindow, EventViewerWindow, LaunchOptions, MailUiBackend, PigeonWorkspace,
    WorkspaceMode,
};
use support::{Mailbox, click, ics_time, only_window, shows, windows_of};

const PIXELS_PER_HOUR: f32 = 52.0;
const COMPANY_ADDRESS: &str = "c_company@group.calendar.google.com";
const HOLIDAYS_ADDRESS: &str = "ko.south_korea#holiday@group.v.calendar.google.com";

struct SyncedCalendars {
    mailbox: Mailbox,
    primary: CalendarId,
    company: CalendarId,
}

impl SyncedCalendars {
    /// The calendars of `me@acme.dev`, as Google lists them.
    fn sync() -> Self {
        let mailbox = Mailbox::open();
        let calendar = |address: &str, name: &str, is_primary, is_writable| Calendar {
            id: CalendarId::new_v7(),
            account_id: mailbox.account_id,
            remote_id_or_href: address.to_string(),
            display_name: name.to_string(),
            color_hex: 0x3b82f6,
            timezone_iana: "UTC".to_string(),
            is_primary,
            is_writable,
            is_visible: true,
            sync_token_or_ctag: None,
        };
        let primary = calendar("me@acme.dev", "Me", true, true);
        let company = calendar(COMPANY_ADDRESS, "Company Calendar", false, true);
        let holidays = calendar(HOLIDAYS_ADDRESS, "Holidays in South Korea", false, false);
        let ids = (primary.id, company.id);
        let batch = CalendarSyncBatch {
            calendars: vec![holidays, primary, company],
            ..CalendarSyncBatch::default()
        };
        mailbox
            .store
            .apply_calendar_sync_batch(mailbox.account_id, batch)
            .expect("sync the calendars");
        Self {
            mailbox,
            primary: ids.0,
            company: ids.1,
        }
    }

    /// Syncs an event without guests for tomorrow, and opens it in the editor.
    fn edit_event_organized_by(
        &self,
        organizer: &str,
        calendar_id: CalendarId,
        cx: &mut TestAppContext,
    ) -> (EventId, VisualTestContext) {
        let backend = self.mailbox.backend(cx);
        let tz = backend.display_timezone();
        let tomorrow = Utc::now().with_timezone(&tz).date_naive() + Duration::days(1);
        let noon = NaiveTime::from_hms_opt(12, 0, 0).expect("a valid time");
        let start = tz
            .from_local_datetime(&tomorrow.and_time(noon))
            .earliest()
            .expect("a valid local time")
            .with_timezone(&Utc);
        let lines = [
            format!("DTSTART:{}", ics_time(start)),
            format!("DTEND:{}", ics_time(start + Duration::hours(1))),
            format!("ORGANIZER:mailto:{organizer}"),
        ];
        let event_id = self.mailbox.add_event(calendar_id, "Vacation", &lines);

        let calendar = open_calendar(backend, cx);
        calendar.simulate_keystrokes("1 ]");
        let column = format!("day-column-{tomorrow}");
        let column = calendar
            .debug_bounds(Box::leak(column.into_boxed_str()))
            .expect("tomorrow is on screen");
        let card = point(column.center().x, column.top() + px(12.5 * PIXELS_PER_HOUR));
        calendar.simulate_click(card, Modifiers::none());
        click(calendar, "event-popover-open");
        let (_, mut viewer) = only_window::<EventViewerWindow>(calendar);
        click(&mut viewer, "event-viewer-edit");
        (event_id, only_window::<EventEditorWindow>(calendar).1)
    }

    fn guests(&self, event_id: EventId) -> Vec<String> {
        let store = &self.mailbox.store;
        let event = store.get_calendar_event(event_id).expect("read the event");
        let event = event.expect("the event is stored");
        let series = store
            .calendar_series(event.calendar_id, &event.ical_uid)
            .expect("read the series");
        series
            .members()
            .flat_map(|member| &member.attendees)
            .map(|attendee| attendee.email.clone())
            .collect()
    }
}

fn open_calendar(
    backend: Arc<dyn MailUiBackend>,
    cx: &mut TestAppContext,
) -> &mut VisualTestContext {
    let (_, cx) = cx.add_window_view(|window, cx| {
        let options = LaunchOptions {
            initial_mode: WorkspaceMode::Calendar,
            ..LaunchOptions::default()
        };
        PigeonWorkspace::new(backend, options, window, cx)
    });
    cx.simulate_resize(size(px(1500.0), px(1420.0)));
    cx.run_until_parked();
    cx
}

#[gpui::test]
fn guests_can_be_invited_from_a_writable_company_calendar(cx: &mut TestAppContext) {
    let calendars = SyncedCalendars::sync();
    let (event_id, mut editor) =
        calendars.edit_event_organized_by(COMPANY_ADDRESS, calendars.company, cx);
    assert!(!shows(&mut editor, "event-only-own-copy"));

    click(&mut editor, "event-guests-field");
    editor.simulate_input("colleague@algorix.io");
    click(&mut editor, "event-save");
    assert!(windows_of::<EventEditorWindow>(cx).is_empty());
    assert_eq!(calendars.guests(event_id), ["colleague@algorix.io"]);
}

#[gpui::test]
fn picking_another_calendar_keeps_an_own_event_open_to_guests(cx: &mut TestAppContext) {
    let calendars = SyncedCalendars::sync();
    let (_, mut editor) = calendars.edit_event_organized_by(COMPANY_ADDRESS, calendars.company, cx);
    click(&mut editor, "event-calendar");
    click(&mut editor, "event-calendar-0");
    assert!(shows(&mut editor, "event-guests-field"));
    assert!(!shows(&mut editor, "event-only-own-copy"));
}

#[gpui::test]
fn an_event_of_another_organizer_keeps_its_guest_list(cx: &mut TestAppContext) {
    let calendars = SyncedCalendars::sync();
    let (_, mut editor) =
        calendars.edit_event_organized_by("ryankwon@algorix.io", calendars.company, cx);
    assert!(shows(&mut editor, "event-only-own-copy"));
    assert!(!shows(&mut editor, "event-guests-field"));
}

#[gpui::test]
fn the_company_calendar_does_not_own_events_on_the_primary_one(cx: &mut TestAppContext) {
    let calendars = SyncedCalendars::sync();
    let (_, mut editor) = calendars.edit_event_organized_by(COMPANY_ADDRESS, calendars.primary, cx);
    assert!(shows(&mut editor, "event-only-own-copy"));
    assert!(!shows(&mut editor, "event-guests-field"));
}

#[gpui::test]
fn events_cannot_be_put_on_a_read_only_calendar(cx: &mut TestAppContext) {
    let calendars = SyncedCalendars::sync();
    let (_, mut existing) = calendars.edit_event_organized_by("me@acme.dev", calendars.primary, cx);
    assert_eq!(offered_calendars(&mut existing), 2);
    existing.simulate_keystrokes("escape escape");
    assert!(windows_of::<EventEditorWindow>(cx).is_empty());

    let (_, mut calendar) = only_window::<PigeonWorkspace>(cx);
    calendar.simulate_keystrokes("secondary-shift-n");
    let (_, mut new) = only_window::<EventEditorWindow>(cx);
    assert_eq!(offered_calendars(&mut new), 2);
}

/// Opens the calendar list and counts its rows.
fn offered_calendars(editor: &mut VisualTestContext) -> usize {
    click(editor, "event-calendar");
    (0..)
        .take_while(|index| shows(editor, &format!("event-calendar-{index}")))
        .count()
}
